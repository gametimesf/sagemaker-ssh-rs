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

use anyhow::{Context, Result};
use serde::Deserialize;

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
}

#[derive(Deserialize)]
struct ProcessingJobConfig {
    #[serde(alias = "ProcessingJobName")]
    processing_job_name: Option<String>,
    #[serde(alias = "ProcessingJobArn")]
    processing_job_arn: Option<String>,
}

/// Detect SageMaker resource metadata from files and env vars.
/// Priority order matches sm-init-ssm:
///   1. /opt/ml/metadata/resource-metadata.json (Studio, Notebook)
///   2. /opt/ml/config/processingjobconfig.json (Processing)
///   3. TRAINING_JOB_NAME / TRAINING_JOB_ARN env vars
///   4. TRANSFORM_JOB_ARN env var
///   5. Fallback: empty strings (endpoint)
pub fn detect() -> ResourceMetadata {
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
    tracing::warn!("no SageMaker resource metadata found, using empty fallback");
    ResourceMetadata {
        resource_name: String::new(),
        resource_arn: String::new(),
    }
}

fn try_resource_metadata() -> Option<ResourceMetadata> {
    let content = std::fs::read_to_string("/opt/ml/metadata/resource-metadata.json").ok()?;
    let parsed: ResourceMetadataJson = serde_json::from_str(&content).ok()?;
    let name = parsed.resource_name.filter(|s| !s.is_empty())?;
    let arn = parsed.resource_arn.unwrap_or_default();
    tracing::info!("detected resource from metadata: {name}");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

fn try_processing_config() -> Option<ResourceMetadata> {
    let content = std::fs::read_to_string("/opt/ml/config/processingjobconfig.json").ok()?;
    let parsed: ProcessingJobConfig = serde_json::from_str(&content).ok()?;
    let name = parsed.processing_job_name.filter(|s| !s.is_empty())?;
    let arn = parsed.processing_job_arn.unwrap_or_default();
    tracing::info!("detected processing job: {name}");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

fn try_training_env() -> Option<ResourceMetadata> {
    let name = std::env::var("TRAINING_JOB_NAME").ok().filter(|s| !s.is_empty())?;
    let arn = std::env::var("TRAINING_JOB_ARN").unwrap_or_default();
    tracing::info!("detected training job from env: {name}");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

fn try_transform_env() -> Option<ResourceMetadata> {
    let arn = std::env::var("TRANSFORM_JOB_ARN").ok().filter(|s| !s.is_empty())?;
    // Extract name from ARN: arn:aws:sagemaker:region:account:transform-job/name
    let name = arn.rsplit('/').next().unwrap_or("").to_string();
    tracing::info!("detected transform job from env: {name}");
    Some(ResourceMetadata {
        resource_name: name,
        resource_arn: arn,
    })
}

/// Resolve the IAM role suffix for SSM activation.
///
/// Follows the same fallback chain as sm-ssh-ide init-ssm:
///   1. SSH_SSM_ROLE env var (set by Python wrappers for training/processing jobs)
///   2. ExecutionRoleArn from /opt/ml/metadata/resource-metadata.json
///   3. describe-domain API call to get the domain's default execution role
///
/// Returns the role suffix (everything after `role/` in the ARN), not a full ARN.
pub async fn resolve_role_suffix(
    ssm_client: Option<&aws_sdk_ssm::Client>,
) -> Result<String> {
    // 1. Check env var (set by Python wrappers for training/processing jobs)
    if let Ok(role) = std::env::var("SSH_SSM_ROLE")
        && !role.is_empty() {
            tracing::info!("using SSH_SSM_ROLE from environment: {role}");
            return Ok(role);
        }

    // 2. Try resource-metadata.json
    if let Some(role) = execution_role_from_metadata()? {
        let suffix = baseline_ssh_shared::aws::role_suffix_from_arn(&role)
            .unwrap_or_else(|_| role.clone());
        tracing::info!("using execution role from metadata: {suffix}");
        return Ok(suffix);
    }

    // 3. Try describe-domain API (Studio-specific fallback)
    if let Some(suffix) = try_describe_domain(ssm_client).await {
        tracing::info!("using execution role from describe-domain: {suffix}");
        return Ok(suffix);
    }

    Err(anyhow::anyhow!(
        "cannot determine IAM role for SSM activation. \
         Checked: SSH_SSM_ROLE env, resource-metadata.json ExecutionRoleArn, \
         and sagemaker describe-domain. Ensure the SageMaker execution role \
         has SSM activation permissions."
    ))
}

/// Read ExecutionRoleArn from resource-metadata.json.
fn execution_role_from_metadata() -> Result<Option<String>> {
    let content = match std::fs::read_to_string("/opt/ml/metadata/resource-metadata.json") {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let parsed: serde_json::Value = serde_json::from_str(&content)
        .context("invalid JSON in resource-metadata.json")?;

    if let Some(role) = parsed.get("ExecutionRoleArn").and_then(|v| v.as_str())
        && !role.is_empty() {
            return Ok(Some(role.to_string()));
        }

    tracing::debug!(
        "ExecutionRoleArn not found in resource-metadata.json, fields present: {:?}",
        parsed.as_object().map(|o| o.keys().collect::<Vec<_>>())
    );
    Ok(None)
}

/// Try to get the execution role from the SageMaker domain via describe-domain.
/// This is the fallback when resource-metadata.json doesn't have ExecutionRoleArn
/// (common in older Studio setups).
async fn try_describe_domain(
    _ssm_client: Option<&aws_sdk_ssm::Client>,
) -> Option<String> {
    // Read DomainId from resource-metadata.json
    let content = std::fs::read_to_string("/opt/ml/metadata/resource-metadata.json").ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    let domain_id = parsed.get("DomainId").and_then(|v| v.as_str())?;

    tracing::info!("querying describe-domain for {domain_id}");

    // Shell out to aws CLI since we need the SageMaker API client which we don't
    // have as a dependency in the daemon crate (only SSM + STS).
    let output = std::process::Command::new("aws")
        .args(["sagemaker", "describe-domain", "--domain-id", domain_id])
        .output()
        .ok()?;

    if !output.status.success() {
        tracing::warn!(
            "describe-domain failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }

    let resp: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let role_arn = resp
        .get("DefaultUserSettings")
        .and_then(|s| s.get("ExecutionRole"))
        .and_then(|v| v.as_str())
        // Also check top-level ExecutionRole (older API response format)
        .or_else(|| {
            resp.get("ExecutionRole").and_then(|v| v.as_str())
        })?;

    let suffix = baseline_ssh_shared::aws::role_suffix_from_arn(role_arn).ok()?;
    Some(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parse_resource_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resource-metadata.json");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"ResourceName": "my-space", "ResourceArn": "arn:aws:sagemaker:us-west-2:123:app/d-xxx/my-space/JupyterLab/default"}}"#
        ).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: ResourceMetadataJson = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed.resource_name.as_deref(), Some("my-space"));
        assert!(parsed.resource_arn.unwrap().contains("d-xxx"));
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
}
