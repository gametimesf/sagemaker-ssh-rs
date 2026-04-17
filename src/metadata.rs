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

/// Default paths for SageMaker metadata files.
pub const RESOURCE_METADATA_PATH: &str = "/opt/ml/metadata/resource-metadata.json";
pub const PROCESSING_CONFIG_PATH: &str = "/opt/ml/config/processingjobconfig.json";

/// Detected SageMaker resource metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceMetadata {
    pub resource_name: String,
    pub resource_arn: String,
}

/// Configurable paths for metadata detection. Allows testing with temp directories.
pub struct DetectPaths {
    pub resource_metadata: String,
    pub processing_config: String,
}

impl Default for DetectPaths {
    fn default() -> Self {
        Self {
            resource_metadata: RESOURCE_METADATA_PATH.to_string(),
            processing_config: PROCESSING_CONFIG_PATH.to_string(),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ResourceMetadataJson {
    #[serde(alias = "ResourceName")]
    pub resource_name: Option<String>,
    #[serde(alias = "ResourceArn")]
    pub resource_arn: Option<String>,
    #[serde(alias = "ExecutionRoleArn")]
    pub execution_role_arn: Option<String>,
    #[serde(alias = "DomainId")]
    pub domain_id: Option<String>,
}

#[derive(Deserialize)]
struct ProcessingJobConfig {
    #[serde(alias = "ProcessingJobName")]
    processing_job_name: Option<String>,
    #[serde(alias = "ProcessingJobArn")]
    processing_job_arn: Option<String>,
}

/// Detect SageMaker resource metadata using default system paths.
pub fn detect() -> ResourceMetadata {
    detect_with_paths(&DetectPaths::default())
}

/// Detect SageMaker resource metadata from files and env vars.
///
/// Priority order matches sm-init-ssm:
///   1. resource-metadata.json (Studio, Notebook)
///   2. processingjobconfig.json (Processing)
///   3. TRAINING_JOB_NAME / TRAINING_JOB_ARN env vars
///   4. TRANSFORM_JOB_ARN env var
///   5. Fallback: "unknown" (endpoint)
pub fn detect_with_paths(paths: &DetectPaths) -> ResourceMetadata {
    tracing::debug!("detecting SageMaker resource metadata");

    if let Some(m) = try_parse_file::<ResourceMetadataJson>(&paths.resource_metadata)
        .and_then(|parsed| {
            let name = parsed.resource_name.filter(|s| !s.is_empty())?;
            let arn = parsed.resource_arn.unwrap_or_default();
            tracing::info!(resource_name = %name, "detected resource from metadata");
            Some(ResourceMetadata { resource_name: name, resource_arn: arn })
        })
    {
        return m;
    }

    if let Some(m) = try_parse_file::<ProcessingJobConfig>(&paths.processing_config)
        .and_then(|parsed| {
            let name = parsed.processing_job_name.filter(|s| !s.is_empty())?;
            let arn = parsed.processing_job_arn.unwrap_or_default();
            tracing::info!(job_name = %name, "detected processing job");
            Some(ResourceMetadata { resource_name: name, resource_arn: arn })
        })
    {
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

/// Try to read and parse a JSON file. Distinguishes file-not-found (debug)
/// from parse errors (warn) in logging.
fn try_parse_file<T: serde::de::DeserializeOwned>(path: &str) -> Option<T> {
    tracing::debug!("trying {path}");
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!("{path} not found, skipping");
            return None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to read {path}");
            return None;
        }
    };
    match serde_json::from_str(&content) {
        Ok(parsed) => Some(parsed),
        Err(e) => {
            tracing::warn!(error = %e, "malformed JSON in {path}");
            None
        }
    }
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

/// Read and parse resource-metadata.json from the default path.
fn read_resource_metadata() -> Option<ResourceMetadataJson> {
    try_parse_file(RESOURCE_METADATA_PATH)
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
        tracing::debug!("ExecutionRoleArn not found in resource-metadata.json");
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

/// Try to get the execution role from the SageMaker domain via DescribeDomain.
///
/// Uses the `aws-sdk-sagemaker` crate instead of shelling out to the `aws` CLI.
/// Shelling out would reintroduce the runtime CLI dependency the Rust rewrite
/// was meant to eliminate (`aws-cli` is not guaranteed present in every
/// SageMaker container image, and version drift between the bundled CLI and
/// the actual API shape is a known source of breakage).
async fn try_describe_domain(domain_id: &str) -> Option<String> {
    tracing::debug!(domain_id, "calling sagemaker DescribeDomain via SDK");

    let region = crate::aws::detect_region().unwrap_or_else(|| "us-west-2".to_string());
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region))
        .load()
        .await;
    let client = aws_sdk_sagemaker::Client::new(&sdk_config);

    let resp = match client.describe_domain().domain_id(domain_id).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(domain_id, error = %e, "DescribeDomain failed");
            return None;
        }
    };

    // Prefer DefaultUserSettings.ExecutionRole (the role attached to user
    // profiles), falling back to DefaultSpaceSettings.ExecutionRole if the
    // domain only defines space defaults.
    let role_arn = resp
        .default_user_settings()
        .and_then(|s| s.execution_role())
        .or_else(|| {
            resp.default_space_settings()
                .and_then(|s| s.execution_role())
        })?;

    crate::aws::role_suffix_from_arn(role_arn).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_resource_metadata_all_fields() {
        let json = r#"{"ResourceName": "my-space", "ResourceArn": "arn:aws:sagemaker:us-west-2:123:app/d-xxx/my-space/JupyterLab/default", "ExecutionRoleArn": "arn:aws:iam::123:role/my-execution-role", "DomainId": "d-xxx"}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.resource_name.as_deref(), Some("my-space"));
        assert_eq!(parsed.execution_role_arn.as_deref(), Some("arn:aws:iam::123:role/my-execution-role"));
        assert_eq!(parsed.domain_id.as_deref(), Some("d-xxx"));
    }

    #[test]
    fn parse_resource_metadata_missing_optional_fields() {
        let json = r#"{"ResourceName": "my-space"}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.resource_name.as_deref(), Some("my-space"));
        assert!(parsed.resource_arn.is_none());
        assert!(parsed.execution_role_arn.is_none());
        assert!(parsed.domain_id.is_none());
    }

    #[test]
    fn parse_processing_config() {
        let json = r#"{"ProcessingJobName": "my-job", "ProcessingJobArn": "arn:aws:sagemaker:us-west-2:123:processing-job/my-job"}"#;
        let parsed: ProcessingJobConfig = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.processing_job_name.as_deref(), Some("my-job"));
    }

    #[test]
    fn transform_name_extracted_from_arn() {
        let arn = "arn:aws:sagemaker:us-west-2:123:transform-job/my-transform";
        let name = arn.rsplit('/').next().unwrap();
        assert_eq!(name, "my-transform");
    }

    #[test]
    fn detect_fallback_returns_unknown_not_empty() {
        let meta = detect();
        assert_eq!(meta.resource_name, "unknown");
        assert_eq!(meta.resource_arn, "unknown");
    }

    #[test]
    fn detect_resource_metadata_takes_priority_over_processing() {
        let dir = tempfile::tempdir().unwrap();

        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(&resource_path, r#"{"ResourceName": "studio-app", "ResourceArn": "arn:studio"}"#).unwrap();

        let processing_path = dir.path().join("processingjobconfig.json");
        std::fs::write(&processing_path, r#"{"ProcessingJobName": "proc-job", "ProcessingJobArn": "arn:proc"}"#).unwrap();

        let paths = DetectPaths {
            resource_metadata: resource_path.to_str().unwrap().to_string(),
            processing_config: processing_path.to_str().unwrap().to_string(),
        };

        let meta = detect_with_paths(&paths);
        assert_eq!(meta.resource_name, "studio-app", "resource-metadata should take priority");
    }

    #[test]
    fn detect_falls_through_to_processing_when_resource_metadata_missing() {
        let dir = tempfile::tempdir().unwrap();

        let processing_path = dir.path().join("processingjobconfig.json");
        std::fs::write(&processing_path, r#"{"ProcessingJobName": "proc-job", "ProcessingJobArn": "arn:proc"}"#).unwrap();

        let paths = DetectPaths {
            resource_metadata: dir.path().join("nonexistent.json").to_str().unwrap().to_string(),
            processing_config: processing_path.to_str().unwrap().to_string(),
        };

        let meta = detect_with_paths(&paths);
        assert_eq!(meta.resource_name, "proc-job");
    }

    #[test]
    fn detect_skips_empty_resource_name() {
        let dir = tempfile::tempdir().unwrap();

        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(&resource_path, r#"{"ResourceName": "", "ResourceArn": "arn:empty"}"#).unwrap();

        let paths = DetectPaths {
            resource_metadata: resource_path.to_str().unwrap().to_string(),
            processing_config: dir.path().join("nonexistent.json").to_str().unwrap().to_string(),
        };

        let meta = detect_with_paths(&paths);
        assert_eq!(meta.resource_name, "unknown", "empty name should fall through to unknown");
    }

    #[test]
    fn detect_handles_malformed_json() {
        let dir = tempfile::tempdir().unwrap();

        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(&resource_path, "not valid json {{{").unwrap();

        let paths = DetectPaths {
            resource_metadata: resource_path.to_str().unwrap().to_string(),
            processing_config: dir.path().join("nonexistent.json").to_str().unwrap().to_string(),
        };

        let meta = detect_with_paths(&paths);
        assert_eq!(meta.resource_name, "unknown", "malformed JSON should fall through");
    }

    #[test]
    fn path_constants_are_absolute() {
        assert!(RESOURCE_METADATA_PATH.starts_with('/'));
        assert!(PROCESSING_CONFIG_PATH.starts_with('/'));
    }

    #[test]
    fn try_parse_file_returns_none_for_missing_file() {
        let result: Option<ResourceMetadataJson> = try_parse_file("/nonexistent/path.json");
        assert!(result.is_none());
    }

    #[test]
    fn try_parse_file_returns_none_for_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        std::fs::write(&path, "{invalid").unwrap();
        let result: Option<ResourceMetadataJson> = try_parse_file(path.to_str().unwrap());
        assert!(result.is_none());
    }

    #[test]
    fn try_parse_file_parses_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("good.json");
        std::fs::write(&path, r#"{"ResourceName": "test"}"#).unwrap();
        let result: Option<ResourceMetadataJson> = try_parse_file(path.to_str().unwrap());
        assert!(result.is_some());
        assert_eq!(result.unwrap().resource_name.as_deref(), Some("test"));
    }

    #[test]
    fn execution_role_extracted_from_metadata_json() {
        // Test the JSON struct deserialization for ExecutionRoleArn
        let json = r#"{"ExecutionRoleArn": "arn:aws:iam::123:role/service-role/SageMaker"}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.execution_role_arn.as_deref(), Some("arn:aws:iam::123:role/service-role/SageMaker"));

        // Verify role_suffix_from_arn works on it
        let suffix = crate::aws::role_suffix_from_arn(parsed.execution_role_arn.as_ref().unwrap()).unwrap();
        assert_eq!(suffix, "service-role/SageMaker");
    }

    #[test]
    fn execution_role_empty_string_treated_as_missing() {
        let json = r#"{"ExecutionRoleArn": ""}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        // Empty string should be treated as absent by resolve_role_suffix
        assert_eq!(parsed.execution_role_arn.as_deref(), Some(""));
        // The resolve function filters with !role.is_empty()
    }

    #[test]
    fn detect_with_paths_uses_arn_default_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let resource_path = dir.path().join("resource-metadata.json");
        // ResourceName present but no ResourceArn
        std::fs::write(&resource_path, r#"{"ResourceName": "my-app"}"#).unwrap();

        let paths = DetectPaths {
            resource_metadata: resource_path.to_str().unwrap().to_string(),
            processing_config: dir.path().join("nonexistent.json").to_str().unwrap().to_string(),
        };

        let meta = detect_with_paths(&paths);
        assert_eq!(meta.resource_name, "my-app");
        assert_eq!(meta.resource_arn, "", "missing ARN should default to empty string");
    }
}
