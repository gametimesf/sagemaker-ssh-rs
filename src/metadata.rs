//! SageMaker resource detection and IAM role resolution.
//!
//! SageMaker doesn't provide a uniform metadata API across resource types.
//! Studio apps and Notebooks write `resource-metadata.json`, Processing jobs
//! write `processingjobconfig.json`, and Training/Transform jobs expose env
//! vars. We probe each source in priority order (matching the original
//! `sm-init-ssm` script) and return the first hit.
//!
//! The IAM role resolution (`resolve_role_suffix`) follows a similar cascade
//! to find the execution role needed for SSM activation registration.

use anyhow::Result;
use serde::Deserialize;

const RESOURCE_METADATA_PATH: &str = "/opt/ml/metadata/resource-metadata.json";
const PROCESSING_CONFIG_PATH: &str = "/opt/ml/config/processingjobconfig.json";

/// Detected SageMaker resource metadata.
#[derive(Debug, Clone)]
pub struct ResourceMetadata {
    pub resource_name: String,
    pub resource_arn: String,
}

#[derive(Deserialize)]
struct ResourceMetadataJson {
    #[serde(alias = "ResourceName")]
    resource_name: Option<String>,
    #[serde(alias = "ResourceArn")]
    resource_arn: Option<String>,
    #[serde(alias = "ExecutionRoleArn")]
    execution_role_arn: Option<String>,
    #[serde(alias = "DomainId")]
    domain_id: Option<String>,
}

#[derive(Deserialize)]
struct ProcessingJobConfig {
    #[serde(alias = "ProcessingJobName")]
    processing_job_name: Option<String>,
    #[serde(alias = "ProcessingJobArn")]
    processing_job_arn: Option<String>,
}

/// Detect SageMaker resource metadata from files and env vars.
///
/// Priority order matches sm-init-ssm:
///   1. /opt/ml/metadata/resource-metadata.json (Studio, Notebook)
///   2. /opt/ml/config/processingjobconfig.json (Processing)
///   3. TRAINING_JOB_NAME / TRAINING_JOB_ARN env vars
///   4. TRANSFORM_JOB_ARN env var
///   5. Fallback: "unknown" (endpoint)
pub fn detect() -> ResourceMetadata {
    tracing::debug!("detecting SageMaker resource metadata");

    if let Some(m) = try_resource_metadata() {
        return m;
    }
    if let Some(m) = try_processing_config() {
        return m;
    }
    if let Some(m) = try_training_env() {
        return m;
    }
    if let Some(m) = try_transform_env() {
        return m;
    }

    tracing::warn!("no SageMaker resource metadata found, using 'unknown' fallback");
    ResourceMetadata {
        resource_name: "unknown".to_string(),
        resource_arn: "unknown".to_string(),
    }
}

fn try_resource_metadata() -> Option<ResourceMetadata> {
    tracing::debug!("trying {RESOURCE_METADATA_PATH}");
    let content = match std::fs::read_to_string(RESOURCE_METADATA_PATH) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!("{RESOURCE_METADATA_PATH} not found, skipping");
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to read {RESOURCE_METADATA_PATH}");
            return None;
        }
    };
    let parsed: ResourceMetadataJson = match serde_json::from_str(&content) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "malformed JSON in {RESOURCE_METADATA_PATH}");
            return None;
        }
    };
    let name = parsed.resource_name.filter(|s| !s.is_empty())?;
    let arn = parsed.resource_arn.unwrap_or_default();
    tracing::info!(resource_name = %name, "detected resource from metadata");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

fn try_processing_config() -> Option<ResourceMetadata> {
    tracing::debug!("trying {PROCESSING_CONFIG_PATH}");
    let content = match std::fs::read_to_string(PROCESSING_CONFIG_PATH) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!("{PROCESSING_CONFIG_PATH} not found, skipping");
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to read {PROCESSING_CONFIG_PATH}");
            return None;
        }
    };
    let parsed: ProcessingJobConfig = match serde_json::from_str(&content) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "malformed JSON in {PROCESSING_CONFIG_PATH}");
            return None;
        }
    };
    let name = parsed.processing_job_name.filter(|s| !s.is_empty())?;
    let arn = parsed.processing_job_arn.unwrap_or_default();
    tracing::info!(job_name = %name, "detected processing job");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

fn try_training_env() -> Option<ResourceMetadata> {
    tracing::debug!("trying TRAINING_JOB_NAME env var");
    let name = std::env::var("TRAINING_JOB_NAME").ok().filter(|s| !s.is_empty())?;
    let arn = std::env::var("TRAINING_JOB_ARN").unwrap_or_default();
    tracing::info!(job_name = %name, "detected training job from env");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

fn try_transform_env() -> Option<ResourceMetadata> {
    tracing::debug!("trying TRANSFORM_JOB_ARN env var");
    let arn = std::env::var("TRANSFORM_JOB_ARN").ok().filter(|s| !s.is_empty())?;
    let name = arn.rsplit('/').next().unwrap_or("unknown").to_string();
    tracing::info!(job_name = %name, "detected transform job from env");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

/// Read and parse resource-metadata.json once. Used by both `detect()` and
/// `resolve_role_suffix()` to avoid redundant file reads.
fn read_resource_metadata() -> Option<ResourceMetadataJson> {
    let content = std::fs::read_to_string(RESOURCE_METADATA_PATH).ok()?;
    serde_json::from_str(&content).ok()
}

/// Resolve the IAM role suffix for SSM activation.
///
/// Follows the same fallback chain as sm-ssh-ide init-ssm:
///   1. SSH_SSM_ROLE env var (set by Python wrappers for training/processing jobs)
///   2. ExecutionRoleArn from /opt/ml/metadata/resource-metadata.json
///   3. describe-domain API call to get the domain's default execution role
///
/// Returns the role suffix (everything after `role/` in the ARN), not a full ARN.
pub async fn resolve_role_suffix() -> Result<String> {
    tracing::debug!("resolving IAM role suffix for SSM activation");

    // 1. Check env var (set by Python wrappers for training/processing jobs)
    if let Ok(role) = std::env::var("SSH_SSM_ROLE")
        && !role.is_empty() {
            tracing::info!(role = %role, "using SSH_SSM_ROLE from environment");
            return Ok(role);
        }

    // 2. Try resource-metadata.json (single read, reuse for domain_id fallback)
    let metadata = read_resource_metadata();

    if let Some(ref meta) = metadata {
        if let Some(ref role) = meta.execution_role_arn
            && !role.is_empty() {
                let suffix = crate::aws::role_suffix_from_arn(role)
                    .unwrap_or_else(|_| role.clone());
                tracing::info!(role = %suffix, "using execution role from metadata");
                return Ok(suffix);
            }
        tracing::debug!(
            "ExecutionRoleArn not found in resource-metadata.json"
        );
    }

    // 3. Try describe-domain API (Studio-specific fallback)
    let domain_id = metadata.as_ref().and_then(|m| m.domain_id.as_deref());
    if let Some(domain_id) = domain_id {
        if let Some(suffix) = try_describe_domain(domain_id).await {
            tracing::info!(role = %suffix, "using execution role from describe-domain");
            return Ok(suffix);
        }
    } else {
        tracing::debug!("no DomainId in metadata, skipping describe-domain fallback");
    }

    Err(anyhow::anyhow!(
        "cannot determine IAM role for SSM activation. \
         Checked: SSH_SSM_ROLE env, resource-metadata.json ExecutionRoleArn, \
         and sagemaker describe-domain. Ensure the SageMaker execution role \
         has SSM activation permissions."
    ))
}

/// Try to get the execution role from the SageMaker domain via describe-domain.
///
/// This is the fallback when resource-metadata.json doesn't have ExecutionRoleArn
/// (common in older Studio setups). Shells out to the AWS CLI because the daemon
/// doesn't depend on aws-sdk-sagemaker.
async fn try_describe_domain(domain_id: &str) -> Option<String> {
    tracing::debug!(domain_id, "calling aws sagemaker describe-domain");

    let output = tokio::process::Command::new("aws")
        .args(["sagemaker", "describe-domain", "--domain-id", domain_id])
        .output()
        .await
        .ok()?;

    if !output.status.success() {
        tracing::warn!(
            domain_id,
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "describe-domain failed"
        );
        return None;
    }

    let resp: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let role_arn = resp
        .get("DefaultUserSettings")
        .and_then(|s| s.get("ExecutionRole"))
        .and_then(|v| v.as_str())
        .or_else(|| resp.get("ExecutionRole").and_then(|v| v.as_str()))?;

    let suffix = crate::aws::role_suffix_from_arn(role_arn).ok()?;
    Some(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_resource_metadata() {
        let json = r#"{"ResourceName": "my-space", "ResourceArn": "arn:aws:sagemaker:us-west-2:123:app/d-xxx/my-space/JupyterLab/default", "ExecutionRoleArn": "arn:aws:iam::123:role/my-execution-role", "DomainId": "d-xxx"}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.resource_name.as_deref(), Some("my-space"));
        assert_eq!(parsed.execution_role_arn.as_deref(), Some("arn:aws:iam::123:role/my-execution-role"));
        assert_eq!(parsed.domain_id.as_deref(), Some("d-xxx"));
    }

    #[test]
    fn parse_processing_config() {
        let json = r#"{"ProcessingJobName": "my-job", "ProcessingJobArn": "arn:aws:sagemaker:us-west-2:123:processing-job/my-job"}"#;
        let parsed: ProcessingJobConfig = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.processing_job_name.as_deref(), Some("my-job"));
    }

    #[test]
    fn transform_name_from_arn() {
        let arn = "arn:aws:sagemaker:us-west-2:123:transform-job/my-transform";
        let name = arn.rsplit('/').next().unwrap();
        assert_eq!(name, "my-transform");
    }

    #[test]
    fn detect_fallback_returns_unknown() {
        // When no metadata sources exist, detect() should return "unknown", not empty strings
        // This test runs outside SageMaker so no metadata files exist
        let meta = detect();
        assert_eq!(meta.resource_name, "unknown");
        assert_eq!(meta.resource_arn, "unknown");
    }

    #[test]
    fn path_constants_are_absolute() {
        assert!(RESOURCE_METADATA_PATH.starts_with('/'));
        assert!(PROCESSING_CONFIG_PATH.starts_with('/'));
    }
}
