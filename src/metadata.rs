//! Studio's `resource-metadata.json`: the resource name and ARN for the
//! tags, and the execution role for the activation (with `DescribeDomain`
//! as the fallback). Only Studio apps are supported, so this is the only
//! metadata source.

use anyhow::Result;
use aws_config::SdkConfig;
use serde::Deserialize;

pub const RESOURCE_METADATA_PATH: &str = "/opt/ml/metadata/resource-metadata.json";

/// Values for the `SSHResourceName` and `SSHResourceArn` tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceMetadata {
    pub resource_name: String,
    pub resource_arn: String,
}

/// The result of `detect`. It keeps the parsed file, so that
/// `resolve_role_suffix` does not read it a second time.
#[derive(Debug)]
pub struct Probe {
    pub resource: ResourceMetadata,
    /// `None` if the file is missing or not valid JSON. Can be `Some` when
    /// `resource` is the "unknown" fallback: the file parsed but had no
    /// resource name.
    pub resource_json: Option<ResourceMetadataJson>,
}

#[derive(Debug, Deserialize)]
pub struct ResourceMetadataJson {
    #[serde(alias = "ResourceName")]
    pub resource_name: Option<String>,
    #[serde(alias = "ResourceArn")]
    pub resource_arn: Option<String>,
    #[serde(alias = "ExecutionRoleArn")]
    pub execution_role_arn: Option<String>,
    #[serde(alias = "DomainId")]
    pub domain_id: Option<String>,
}

pub fn detect() -> Probe {
    detect_at(RESOURCE_METADATA_PATH)
}

/// Read `path`. The resource is "unknown" when the file is missing, is not
/// valid JSON, or has no resource name.
pub fn detect_at(path: &str) -> Probe {
    tracing::debug!("detecting SageMaker resource metadata");

    let resource_json = try_parse_file::<ResourceMetadataJson>(path);

    if let Some(parsed) = resource_json.as_ref()
        && let Some(name) = parsed.resource_name.as_deref().filter(|s| !s.is_empty())
    {
        let arn = parsed.resource_arn.clone().unwrap_or_default();
        tracing::info!(resource_name = %name, "detected resource from metadata");
        return Probe {
            resource: ResourceMetadata {
                resource_name: name.to_string(),
                resource_arn: arn,
            },
            resource_json,
        };
    }

    tracing::warn!("no SageMaker resource metadata found, using 'unknown' fallback");
    Probe {
        resource: ResourceMetadata {
            resource_name: "unknown".to_string(),
            resource_arn: "unknown".to_string(),
        },
        resource_json,
    }
}

/// Read and parse a JSON file. A missing file is normal outside Studio and
/// logs at debug; any other failure logs a warning.
fn try_parse_file<T: serde::de::DeserializeOwned>(path: &str) -> Option<T> {
    tracing::debug!(path, "reading metadata file");
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(path, "metadata file not found");
            return None;
        }
        Err(e) => {
            tracing::warn!(path, error = %e, "failed to read metadata file");
            return None;
        }
    };
    match serde_json::from_str(&content) {
        Ok(parsed) => Some(parsed),
        Err(e) => {
            tracing::warn!(path, error = %e, "metadata file is not valid JSON");
            None
        }
    }
}

/// The role for `CreateActivation`, as a name with path (see
/// `aws::role_suffix_from_arn`). From `ExecutionRoleArn` in the metadata
/// file, else from the domain's defaults through `DescribeDomain`.
pub async fn resolve_role_suffix(
    sdk_config: &SdkConfig,
    parsed: Option<&ResourceMetadataJson>,
) -> Result<String> {
    tracing::debug!("resolving IAM role suffix for SSM activation");

    if let Some(meta) = parsed {
        if let Some(role) = meta.execution_role_arn.as_deref().filter(|s| !s.is_empty()) {
            let suffix =
                crate::aws::role_suffix_from_arn(role).unwrap_or_else(|_| role.to_string());
            tracing::info!(role = %suffix, "using execution role from metadata");
            return Ok(suffix);
        }
        tracing::debug!("ExecutionRoleArn not found in resource-metadata.json");
    }

    let domain_id = parsed.and_then(|m| m.domain_id.as_deref());
    if let Some(domain_id) = domain_id {
        if let Some(suffix) = try_describe_domain(sdk_config, domain_id).await {
            tracing::info!(role = %suffix, "using execution role from describe-domain");
            return Ok(suffix);
        }
    } else {
        tracing::debug!("no DomainId in metadata, skipping describe-domain fallback");
    }

    Err(anyhow::anyhow!(
        "cannot determine IAM role for SSM activation. \
         Checked: resource-metadata.json ExecutionRoleArn \
         and sagemaker describe-domain. Ensure the SageMaker execution role \
         has SSM activation permissions."
    ))
}

/// The domain's default execution role: the user-profile default, else the
/// space default. `None` on any failure.
async fn try_describe_domain(sdk_config: &SdkConfig, domain_id: &str) -> Option<String> {
    tracing::debug!(domain_id, "calling sagemaker DescribeDomain via SDK");

    let client = aws_sdk_sagemaker::Client::new(sdk_config);

    let resp = match client.describe_domain().domain_id(domain_id).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(domain_id, error = %e, "DescribeDomain failed");
            return None;
        }
    };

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
        assert_eq!(
            parsed.execution_role_arn.as_deref(),
            Some("arn:aws:iam::123:role/my-execution-role")
        );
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
    fn detect_fallback_returns_unknown_not_empty() {
        let probe = detect();
        assert_eq!(probe.resource.resource_name, "unknown");
        assert_eq!(probe.resource.resource_arn, "unknown");
    }

    #[test]
    fn detect_reads_studio_resource_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(
            &resource_path,
            r#"{"ResourceName": "studio-app", "ResourceArn": "arn:studio"}"#,
        )
        .unwrap();

        let probe = detect_at(resource_path.to_str().unwrap());
        assert_eq!(probe.resource.resource_name, "studio-app");
        assert_eq!(probe.resource.resource_arn, "arn:studio");
    }

    #[test]
    fn detect_falls_back_to_unknown_when_resource_metadata_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nonexistent.json");

        let probe = detect_at(missing.to_str().unwrap());
        assert_eq!(probe.resource.resource_name, "unknown");
        assert!(
            probe.resource_json.is_none(),
            "no resource-metadata.json on disk → resource_json must be None",
        );
    }

    #[test]
    fn detect_skips_empty_resource_name() {
        let dir = tempfile::tempdir().unwrap();

        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(
            &resource_path,
            r#"{"ResourceName": "", "ResourceArn": "arn:empty"}"#,
        )
        .unwrap();

        let probe = detect_at(resource_path.to_str().unwrap());
        assert_eq!(
            probe.resource.resource_name, "unknown",
            "empty name should fall through to unknown"
        );
        assert!(probe.resource_json.is_some());
    }

    #[test]
    fn detect_handles_malformed_json() {
        let dir = tempfile::tempdir().unwrap();

        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(&resource_path, "not valid json {{{").unwrap();

        let probe = detect_at(resource_path.to_str().unwrap());
        assert_eq!(
            probe.resource.resource_name, "unknown",
            "malformed JSON should fall through"
        );
        assert!(
            probe.resource_json.is_none(),
            "malformed JSON must not yield a populated parse"
        );
    }

    #[test]
    fn path_constants_are_absolute() {
        assert!(RESOURCE_METADATA_PATH.starts_with('/'));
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
        let json = r#"{"ExecutionRoleArn": "arn:aws:iam::123:role/service-role/SageMaker"}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed.execution_role_arn.as_deref(),
            Some("arn:aws:iam::123:role/service-role/SageMaker")
        );

        let suffix =
            crate::aws::role_suffix_from_arn(parsed.execution_role_arn.as_ref().unwrap()).unwrap();
        assert_eq!(suffix, "service-role/SageMaker");
    }

    #[test]
    fn execution_role_empty_string_treated_as_missing() {
        let json = r#"{"ExecutionRoleArn": ""}"#;
        let parsed: ResourceMetadataJson = serde_json::from_str(json).unwrap();
        // Parses as Some(""); resolve_role_suffix treats it as absent.
        assert_eq!(parsed.execution_role_arn.as_deref(), Some(""));
    }

    #[test]
    fn detect_with_paths_uses_arn_default_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(&resource_path, r#"{"ResourceName": "my-app"}"#).unwrap();

        let probe = detect_at(resource_path.to_str().unwrap());
        assert_eq!(probe.resource.resource_name, "my-app");
        assert_eq!(
            probe.resource.resource_arn, "",
            "missing ARN should default to empty string"
        );
    }

    #[test]
    fn detect_with_paths_returns_parsed_json_for_role_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let resource_path = dir.path().join("resource-metadata.json");
        std::fs::write(
            &resource_path,
            r#"{"ResourceName": "my-space", "ResourceArn": "arn:app", "ExecutionRoleArn": "arn:aws:iam::123:role/svc/Sm", "DomainId": "d-xxx"}"#,
        ).unwrap();

        let probe = detect_at(resource_path.to_str().unwrap());
        let json = probe
            .resource_json
            .expect("parsed JSON must be returned alongside resource");
        assert_eq!(
            json.execution_role_arn.as_deref(),
            Some("arn:aws:iam::123:role/svc/Sm"),
            "ExecutionRoleArn must round-trip through Probe so resolve_role_suffix doesn't need to reopen the file",
        );
        assert_eq!(json.domain_id.as_deref(), Some("d-xxx"));
    }
}
