//! AWS SDK configuration, region detection, and role ARN parsing.

use std::time::Duration;

use aws_config::timeout::TimeoutConfig;
use aws_config::{BehaviorVersion, Region, SdkConfig};
use thiserror::Error;

/// Bound on each AWS operation, retries included. The SDK's defaults set a
/// connect timeout (3.1 s) but no operation timeout, so without this a
/// stalled endpoint could block startup or shutdown with no limit.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);

/// Region when neither `AWS_REGION` nor `AWS_DEFAULT_REGION` is set. The
/// same fallback as sagemaker-ssh-helper.
pub const DEFAULT_REGION: &str = "us-west-2";

/// The one `SdkConfig` for a process. Every AWS client is built from it, so
/// all clients share one credential provider (and its cache) and one HTTP
/// client.
///
/// `BehaviorVersion` is pinned, not `latest()`, so that new SDK defaults
/// (retries, timeouts) arrive by a code change, not by `cargo update`.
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
    // tests/scenarios/shared_sdk_config.sh expects this marker once per
    // `start`; twice means a call site builds its own config.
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

/// The role name with its path: the part after `role/`, which is what
/// `CreateActivation` takes as `IamRole`. Any partition.
///
/// `arn:aws:iam::123456789012:role/service-role/Example` gives
/// `service-role/Example`.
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

/// `AWS_REGION`, else `AWS_DEFAULT_REGION`.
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

    // No unit test for detect_region: it reads the process environment,
    // which parallel tests share. The container tests set the environment.

    #[tokio::test]
    async fn load_sdk_config_carries_region() {
        let cfg = load_sdk_config("eu-west-1").await;
        assert_eq!(cfg.region().map(|r| r.as_ref()), Some("eu-west-1"));
    }

    // The ARN comes from a file that Studio writes at runtime, so the
    // parser must accept any input without a panic.
    proptest::proptest! {
        #[test]
        fn role_suffix_never_panics(arn in ".*") {
            let _ = role_suffix_from_arn(&arn);
        }

        /// The suffix excludes `:` because `:` separates ARN fields.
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
