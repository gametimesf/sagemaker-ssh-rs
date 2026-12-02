//! AWS utility functions for the daemon.
//!
//! Region detection from environment, IAM role suffix extraction from ARNs,
//! and the single `SdkConfig` builder shared by every AWS call site.

use std::time::Duration;

use aws_config::timeout::TimeoutConfig;
use aws_config::{BehaviorVersion, Region, SdkConfig};
use thiserror::Error;

/// Whole-operation ceiling for every AWS call (retries included). The SDK's
/// defaults bound connect time but not the operation, so a stalled endpoint
/// could otherwise hang startup or shutdown indefinitely.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);

/// Default region when neither `AWS_REGION` nor `AWS_DEFAULT_REGION` is set.
/// Hard-coded to match the historical sagemaker-ssh-helper fallback so a
/// container migrating from the Python helper sees the same region behavior.
pub const DEFAULT_REGION: &str = "us-west-2";

/// Build the daemon-wide `SdkConfig`. Called once per `start` invocation in
/// `daemon::run_daemon` and threaded into every subsequent AWS call (SSM
/// CreateActivation, SSM DeregisterManagedInstance, SageMaker DescribeDomain,
/// STS GetCallerIdentity).
///
/// `BehaviorVersion` is pinned. The SDK team explicitly recommends pinning over
/// `BehaviorVersion::latest()` for any binary that needs reproducible behavior
/// across SDK upgrades — see the aws-config docs. The pinned version controls
/// retry defaults, connect timeouts, and TLS stack selection; an upstream
/// behavior bump should be a deliberate choice, not an accident of `cargo update`.
pub async fn load_sdk_config(region: &str) -> SdkConfig {
    let cfg = aws_config::defaults(BehaviorVersion::v2026_01_12())
        .region(Region::new(region.to_string()))
        .timeout_config(
            TimeoutConfig::builder()
                .operation_timeout(OPERATION_TIMEOUT)
                .build(),
        )
        .load()
        .await;
    // Marker for the container integration test: each `start` must emit this
    // exactly once. If it appears twice in a single run, an AWS call site has
    // regressed to building its own `SdkConfig` instead of taking the shared
    // reference threaded from `daemon::run_daemon`.
    tracing::info!(
        region = %region,
        marker = "shared_sdk_config_built",
        "AWS SDK config loaded (shared)",
    );
    cfg
}

/// Errors from IAM role ARN parsing.
#[derive(Debug, Error)]
pub enum ArnError {
    #[error("invalid ARN format: {0}")]
    InvalidFormat(String),
    #[error("ARN is not a role or missing role path: {0}")]
    MissingRolePath(String),
}

/// Extract the IAM role suffix from a SageMaker execution role ARN.
///
/// Input:  `arn:aws:iam::123456789012:role/service-role/AmazonSageMaker-ExecutionRole`
/// Output: `service-role/AmazonSageMaker-ExecutionRole`
///
/// Handles aws, aws-cn, and aws-us-gov partitions.
pub fn role_suffix_from_arn(arn: &str) -> Result<String, ArnError> {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if parts.len() < 6 {
        return Err(ArnError::InvalidFormat(arn.to_string()));
    }

    let suffix = parts[5]
        .strip_prefix("role/")
        .ok_or_else(|| ArnError::MissingRolePath(arn.to_string()))?;

    if suffix.is_empty() {
        return Err(ArnError::MissingRolePath(arn.to_string()));
    }

    Ok(suffix.to_string())
}

/// Detect AWS region from environment variables.
///
/// Checks `AWS_REGION` first, then `AWS_DEFAULT_REGION`. Returns `None` if
/// neither is set — caller should fall back to a default and log a warning.
pub fn detect_region() -> Option<String> {
    std::env::var("AWS_REGION")
        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_suffix_standard() {
        let arn = "arn:aws:iam::123456789012:role/service-role/AmazonSageMaker-ExecutionRole";
        assert_eq!(
            role_suffix_from_arn(arn).unwrap(),
            "service-role/AmazonSageMaker-ExecutionRole"
        );
    }

    #[test]
    fn role_suffix_simple() {
        let arn = "arn:aws:iam::123456789012:role/MyRole";
        assert_eq!(role_suffix_from_arn(arn).unwrap(), "MyRole");
    }

    #[test]
    fn role_suffix_china() {
        let arn = "arn:aws-cn:iam::123456789012:role/service-role/SageMakerRole";
        assert_eq!(
            role_suffix_from_arn(arn).unwrap(),
            "service-role/SageMakerRole"
        );
    }

    #[test]
    fn role_suffix_invalid() {
        assert!(role_suffix_from_arn("not-an-arn").is_err());
    }

    #[test]
    fn role_suffix_not_a_role() {
        let arn = "arn:aws:iam::123456789012:user/SomeUser";
        assert!(role_suffix_from_arn(arn).is_err());
    }

    #[test]
    fn role_suffix_empty_after_prefix() {
        let arn = "arn:aws:iam::123456789012:role/";
        assert!(role_suffix_from_arn(arn).is_err());
    }

    #[test]
    fn role_suffix_govcloud() {
        let arn = "arn:aws-us-gov:iam::123456789012:role/GovRole";
        assert_eq!(role_suffix_from_arn(arn).unwrap(), "GovRole");
    }

    // NOTE: detect_region() reads from real env vars (AWS_REGION, AWS_DEFAULT_REGION).
    // Testing it in unit tests is fragile because cargo test runs tests in parallel
    // and env var mutations leak between threads. detect_region is tested via the
    // container integration test (tests/container.sh) which controls the env.

    /// Lock in that the daemon-wide config carries the region it was built with.
    /// Regression guard: if a future refactor swaps the builder for one that
    /// drops the region, every downstream AWS call would silently fall back to
    /// the SDK's profile resolution, which on a SageMaker container with no
    /// `~/.aws/config` would error in a way that's hard to attribute.
    #[tokio::test]
    async fn load_sdk_config_carries_region() {
        let cfg = load_sdk_config("eu-west-1").await;
        assert_eq!(cfg.region().map(|r| r.as_ref()), Some("eu-west-1"));
    }

    // ---------- property tests for role_suffix_from_arn ----------
    //
    // `role_suffix_from_arn` is the only string parser in the daemon and it
    // ingests an ARN that ultimately came from a JSON file the container
    // image produced. The handwritten cases above cover the happy paths and
    // a handful of failures; these properties guard against a regression
    // that would panic, hang, or silently swallow a malformed ARN.
    proptest::proptest! {
        /// Never panics, regardless of the input shape. The function returns
        /// `Result<String, ArnError>` — proptest catches a panic as a test
        /// failure with a shrunken minimal counterexample.
        #[test]
        fn role_suffix_never_panics(arn in ".*") {
            let _ = role_suffix_from_arn(&arn);
        }

        /// Round-trip: a well-formed ARN with an arbitrary non-empty role
        /// suffix parses back to that exact suffix. Partition is one of the
        /// three real values, account is any 12-digit string, suffix is any
        /// non-colon non-empty UTF-8 (the colon constraint matches the ARN
        /// grammar — colons split fields).
        #[test]
        fn role_suffix_roundtrips_for_well_formed_arn(
            partition in proptest::sample::select(vec!["aws", "aws-cn", "aws-us-gov"]),
            account in "[0-9]{12}",
            suffix in "[^:]+",
        ) {
            let arn = format!("arn:{partition}:iam::{account}:role/{suffix}");
            let parsed = role_suffix_from_arn(&arn).expect("well-formed ARN must parse");
            proptest::prop_assert_eq!(parsed, suffix);
        }

    }
}
