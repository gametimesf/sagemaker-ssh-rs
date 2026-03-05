//! AWS utility functions shared between proxy and daemon.
//!
//! ARN parsing, cross-account role construction, region detection, and
//! CloudWatch console URL generation.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ArnError {
    #[error("invalid ARN format: {0}")]
    InvalidFormat(String),
    #[error("ARN missing role path: {0}")]
    MissingRolePath(String),
}

/// Extract the SSM role suffix from a SageMaker execution role ARN.
///
/// Input:  `arn:aws:iam::123456789012:role/service-role/AmazonSageMaker-ExecutionRole-20200101`
/// Output: `service-role/AmazonSageMaker-ExecutionRole-20200101`
///
/// Handles aws, aws-cn, and aws-us-gov partitions.
pub fn role_suffix_from_arn(arn: &str) -> Result<String, ArnError> {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if parts.len() < 6 {
        return Err(ArnError::InvalidFormat(arn.to_string()));
    }

    let resource = parts[5];
    let suffix = resource
        .strip_prefix("role/")
        .ok_or_else(|| ArnError::MissingRolePath(arn.to_string()))?;

    if suffix.is_empty() {
        return Err(ArnError::MissingRolePath(arn.to_string()));
    }

    Ok(suffix.to_string())
}

/// Extract account ID from an ARN.
pub fn account_from_arn(arn: &str) -> Result<&str, ArnError> {
    let parts: Vec<&str> = arn.splitn(6, ':').collect();
    if parts.len() < 5 {
        return Err(ArnError::InvalidFormat(arn.to_string()));
    }
    Ok(parts[4])
}

/// Build the cross-account role ARN for baseline-ssm-access.
pub fn ssm_access_role_arn(account_id: &str) -> String {
    format!("arn:aws:iam::{account_id}:role/example-ssm-access")
}

/// Generate a CloudWatch console URL for SageMaker Studio lifecycle logs.
pub fn studio_cloudwatch_url(region: &str, domain_id: &str, space_name: &str) -> String {
    let log_group = "/aws/sagemaker/studio";
    let log_stream = format!("{domain_id}/{space_name}/JupyterLab/default/LifecycleConfigOnStart");
    format!(
        "https://{region}.console.aws.amazon.com/cloudwatch/home?region={region}#logsV2:log-groups/log-group/{}/log-events/{}",
        urlencoded(log_group),
        urlencoded(&log_stream),
    )
}

/// Double-encode for CloudWatch console URLs (the console expects `$252F` for `/`).
fn urlencoded(s: &str) -> String {
    s.replace('/', "$252F").replace(':', "$253A")
}

/// Detect AWS region from environment variables.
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
    fn role_suffix_govcloud() {
        let arn = "arn:aws-us-gov:iam::123456789012:role/GovRole";
        assert_eq!(role_suffix_from_arn(arn).unwrap(), "GovRole");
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
    fn account_extraction() {
        let arn = "arn:aws:iam::000000000000:role/MyRole";
        assert_eq!(account_from_arn(arn).unwrap(), "000000000000");
    }

    #[test]
    fn ssm_access_role() {
        assert_eq!(
            ssm_access_role_arn("123456789012"),
            "arn:aws:iam::123456789012:role/example-ssm-access"
        );
    }

    #[test]
    fn cloudwatch_url_format() {
        let url = studio_cloudwatch_url("us-west-2", "d-xxx", "my-space");
        assert!(url.contains("us-west-2"));
        assert!(url.contains("$252Faws$252Fsagemaker$252Fstudio"));
        assert!(url.contains("d-xxx"));
        assert!(url.contains("my-space"));
    }
}
