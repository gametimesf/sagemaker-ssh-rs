//! AWS utility functions for the daemon.
//!
//! Region detection from environment and IAM role suffix extraction from ARNs.

use thiserror::Error;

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
}
