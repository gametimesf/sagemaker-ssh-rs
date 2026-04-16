//! SSM (Systems Manager) activation, registration, and deregistration.
//!
//! Manages the SSM hybrid activation lifecycle:
//! 1. Create an activation with ownership/resource tags
//! 2. Register the SSM agent with the activation credentials
//! 3. Deregister the managed instance on shutdown (best-effort)

use anyhow::{Context, Result};

use crate::{metadata, tags};

/// Result of creating an SSM hybrid activation.
pub struct Activation {
    pub id: String,
    pub code: String,
}

/// Create an SSM hybrid activation tagged with ownership and resource metadata.
///
/// Requires `ssm:CreateActivation`, `iam:PassRole`, and `sts:GetCallerIdentity`
/// permissions on the container's execution role.
pub async fn create_activation(
    region: &str,
    owner: &str,
    resource_meta: &metadata::ResourceMetadata,
) -> Result<Activation> {
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    tracing::debug!(region, "AWS SDK config loaded");

    let ssm_client = aws_sdk_ssm::Client::new(&sdk_config);
    let sts_client = aws_sdk_sts::Client::new(&sdk_config);

    // Resolve creator identity from STS
    tracing::debug!("calling sts:GetCallerIdentity");
    let identity = sts_client
        .get_caller_identity()
        .send()
        .await
        .context(
            "failed to get caller identity — are AWS credentials available? \
             Check that AWS_CONTAINER_CREDENTIALS_FULL_URI is set and the \
             container metadata endpoint is reachable."
        )?;
    let creator = identity.user_id().unwrap_or("unknown").to_string();
    tracing::debug!(creator = %creator, "resolved creator identity");

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();

    // Resolve IAM role suffix for the activation
    tracing::debug!("resolving IAM role suffix for SSM activation");
    let role_suffix = metadata::resolve_role_suffix()
        .await
        .context("failed to determine IAM role for SSM activation")?;
    tracing::info!(role = %role_suffix, "using IAM role for SSM activation");

    // Build the 5 discovery/ownership tags
    let ssm_tags = build_ssm_tags(
        owner, &creator, &timestamp,
        &resource_meta.resource_name, &resource_meta.resource_arn,
    )?;

    // Call SSM CreateActivation
    tracing::debug!(tag_count = ssm_tags.len(), "calling ssm:CreateActivation");
    let mut request = ssm_client
        .create_activation()
        .iam_role(&role_suffix)
        .registration_limit(1);
    for tag in ssm_tags {
        request = request.tags(tag);
    }

    let response = request.send().await.context(
        "SSM CreateActivation failed — check that the execution role has \
         ssm:CreateActivation and iam:PassRole permissions."
    )?;

    let id = response
        .activation_id()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no activation ID"))?
        .to_string();
    let code = response
        .activation_code()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no activation code"))?
        .to_string();

    tracing::info!(activation_id = %id, "SSM activation created");
    Ok(Activation { id, code })
}

/// Register the SSM agent with a previously created activation.
///
/// Calls `amazon-ssm-agent -register` which writes credentials to
/// `/var/lib/amazon/ssm/registration`. The activation is consumed (limit 1)
/// and cannot be reused.
pub fn register_agent(activation_code: &str, activation_id: &str, region: &str) -> Result<()> {
    tracing::debug!(activation_id, "registering SSM agent");
    let status = std::process::Command::new("amazon-ssm-agent")
        .args([
            "-register",
            "-code", activation_code,
            "-id", activation_id,
            "-region", region,
            "-y",
        ])
        .status()
        .context(
            "failed to execute amazon-ssm-agent — is it installed at /usr/bin/amazon-ssm-agent?"
        )?;

    if !status.success() {
        anyhow::bail!(
            "SSM agent registration failed (exit: {:?}). \
             The activation (id={activation_id}) has been consumed and cannot be reused.",
            status.code()
        );
    }
    tracing::info!("SSM agent registered");
    Ok(())
}

/// Best-effort SSM managed instance deregistration.
///
/// Reads the instance ID from the SSM registration file (written by
/// `amazon-ssm-agent -register`) and calls `ssm:DeregisterManagedInstance`.
/// Failures are logged but not propagated — the proxy's `cleanup` command
/// handles stale instances if this fails.
pub async fn deregister_instance(region: &str) {
    let registration_path = "/var/lib/amazon/ssm/registration";
    let instance_id = match std::fs::read_to_string(registration_path) {
        Ok(content) => {
            serde_json::from_str::<serde_json::Value>(&content)
                .ok()
                .and_then(|json| {
                    json.get("ManagedInstanceID")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
        }
        Err(_) => None,
    };

    let Some(instance_id) = instance_id else {
        tracing::debug!("no SSM registration file found, skipping deregistration");
        return;
    };

    tracing::info!(instance_id = %instance_id, "deregistering SSM managed instance");

    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    let ssm_client = aws_sdk_ssm::Client::new(&sdk_config);

    match ssm_client
        .deregister_managed_instance()
        .instance_id(&instance_id)
        .send()
        .await
    {
        Ok(_) => tracing::info!(instance_id = %instance_id, "SSM instance deregistered"),
        Err(e) => tracing::warn!(
            instance_id = %instance_id,
            error = %e,
            "SSM deregistration failed (non-fatal)"
        ),
    }
}

/// Build the 5 SSM tags for instance discovery and ownership tracking.
///
/// These tag keys must match the original sagemaker-ssh-helper tags exactly —
/// the client-side proxy filters by them.
fn build_ssm_tags(
    owner: &str,
    creator: &str,
    timestamp: &str,
    resource_name: &str,
    resource_arn: &str,
) -> Result<Vec<aws_sdk_ssm::types::Tag>> {
    let pairs = [
        (tags::SSH_OWNER, owner),
        (tags::SSH_CREATOR, creator),
        (tags::SSH_TIMESTAMP, timestamp),
        (tags::SSH_RESOURCE_NAME, resource_name),
        (tags::SSH_RESOURCE_ARN, resource_arn),
    ];

    pairs
        .into_iter()
        .map(|(key, value)| {
            aws_sdk_ssm::types::Tag::builder()
                .key(key)
                .value(value)
                .build()
                .context(format!("failed to build SSM tag {key}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ssm_tags_produces_five_tags() {
        let tags = build_ssm_tags("owner", "creator", "12345", "my-app", "arn:test").unwrap();
        assert_eq!(tags.len(), 5);

        let keys: Vec<&str> = tags.iter().map(|t| t.key()).collect();
        assert!(keys.contains(&"SSHOwner"));
        assert!(keys.contains(&"SSHCreator"));
        assert!(keys.contains(&"SSHTimestamp"));
        assert!(keys.contains(&"SSHResourceName"));
        assert!(keys.contains(&"SSHResourceArn"));
    }

    #[test]
    fn build_ssm_tags_preserves_values() {
        let tags = build_ssm_tags(
            "jacob.beaudin", "AROA:session", "1713300000",
            "default", "arn:aws:sagemaker:us-west-2:123:app",
        ).unwrap();

        let find_value = |key: &str| -> &str {
            tags.iter()
                .find(|t| t.key() == key)
                .map(|t| t.value())
                .unwrap_or_default()
        };

        assert_eq!(find_value("SSHOwner"), "jacob.beaudin");
        assert_eq!(find_value("SSHTimestamp"), "1713300000");
        assert_eq!(find_value("SSHResourceName"), "default");
    }

    #[test]
    fn build_ssm_tags_handles_empty_values() {
        // Unknown resource metadata produces empty strings — should not fail
        let tags = build_ssm_tags("owner", "creator", "0", "", "").unwrap();
        assert_eq!(tags.len(), 5);
    }
}
