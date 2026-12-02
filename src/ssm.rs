//! The SSM hybrid activation lifecycle: create a tagged activation, register
//! the agent with it, and deregister the managed instance at shutdown.

use std::time::Duration;

use anyhow::{Context, Result};
use aws_config::SdkConfig;

use crate::{metadata, tags};

/// Bound on `DeregisterManagedInstance`. It runs during shutdown, where a
/// slow endpoint must not use up the container's stop grace period.
pub(crate) const DEREGISTER_TIMEOUT: Duration = Duration::from_secs(8);

/// Path that `amazon-ssm-agent -register` writes. It holds the managed
/// instance ID and region; the agent keeps the instance's private key in
/// its own vault.
const REGISTRATION_FILE: &str = "/var/lib/amazon/ssm/registration";

pub struct Activation {
    pub id: String,
    pub code: String,
}

/// Create a single-use activation with the five `SSH*` tags. The execution
/// role needs `ssm:CreateActivation` and `iam:PassRole`
/// (`sts:GetCallerIdentity` needs no permission).
pub async fn create_activation(
    sdk_config: &SdkConfig,
    owner: &str,
    resource_meta: &metadata::ResourceMetadata,
    resource_json: Option<&metadata::ResourceMetadataJson>,
) -> Result<Activation> {
    let ssm_client = aws_sdk_ssm::Client::new(sdk_config);
    let sts_client = aws_sdk_sts::Client::new(sdk_config);

    tracing::debug!("calling sts:GetCallerIdentity");
    let identity = sts_client.get_caller_identity().send().await.context(
        "failed to get caller identity — are AWS credentials available? \
             Check that AWS_CONTAINER_CREDENTIALS_FULL_URI is set and the \
             container metadata endpoint is reachable.",
    )?;
    let creator = identity.user_id().unwrap_or("unknown").to_string();
    tracing::debug!(creator = %creator, "resolved creator identity");

    // An error, not "0": tooling orders and cleans up instances by this tag.
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before the Unix epoch — refusing to mint SSHTimestamp tag")?
        .as_secs()
        .to_string();

    let role_suffix = metadata::resolve_role_suffix(sdk_config, resource_json)
        .await
        .context("failed to determine IAM role for SSM activation")?;
    tracing::info!(role = %role_suffix, "using IAM role for SSM activation");

    let ssm_tags = build_ssm_tags(
        owner,
        &creator,
        &timestamp,
        &resource_meta.resource_name,
        &resource_meta.resource_arn,
    )?;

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
         ssm:CreateActivation and iam:PassRole permissions.",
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

/// Run `amazon-ssm-agent -register`, which creates the managed instance and
/// writes `REGISTRATION_FILE`. The activation has a registration limit of
/// 1, so a failure after the instance is registered still uses it up.
pub fn register_agent(activation_code: &str, activation_id: &str, region: &str) -> Result<()> {
    tracing::debug!(activation_id, "registering SSM agent");
    let status = std::process::Command::new("amazon-ssm-agent")
        .args([
            "-register",
            "-code",
            activation_code,
            "-id",
            activation_id,
            "-region",
            region,
            "-y",
        ])
        .status()
        .context("failed to execute amazon-ssm-agent — is it installed and on PATH?")?;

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

/// Deregister the instance named in `REGISTRATION_FILE`, if there is one.
///
/// Logs failures and does not return them: this runs during cleanup. An
/// instance left behind shows as `ConnectionLost` and must be deregistered
/// by hand. On success the file is removed, so a later `start` or `stop`
/// does not deregister the same ID again.
pub async fn deregister_instance(sdk_config: &SdkConfig) {
    let instance_id = match std::fs::read_to_string(REGISTRATION_FILE) {
        Ok(content) => serde_json::from_str::<serde_json::Value>(&content)
            .ok()
            .and_then(|json| {
                json.get("ManagedInstanceID")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            }),
        Err(_) => None,
    };

    let Some(instance_id) = instance_id else {
        tracing::debug!("no SSM registration file found, skipping deregistration");
        return;
    };

    tracing::info!(instance_id = %instance_id, "deregistering SSM managed instance");

    let ssm_client = aws_sdk_ssm::Client::new(sdk_config);

    let call = ssm_client
        .deregister_managed_instance()
        .instance_id(&instance_id)
        .send();
    match tokio::time::timeout(DEREGISTER_TIMEOUT, call).await {
        Ok(Ok(_)) => {
            tracing::info!(instance_id = %instance_id, "SSM instance deregistered");
            let _ = std::fs::remove_file(REGISTRATION_FILE);
        }
        Ok(Err(e)) => tracing::warn!(
            instance_id = %instance_id,
            error = %e,
            "SSM deregistration failed (non-fatal)"
        ),
        Err(_) => tracing::warn!(
            instance_id = %instance_id,
            timeout_secs = DEREGISTER_TIMEOUT.as_secs(),
            "SSM deregistration timed out (non-fatal)"
        ),
    }
}

/// The five `SSH*` tags (keys in `tags`).
pub(crate) fn build_ssm_tags(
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
            "jane.doe",
            "AROA:session",
            "1713300000",
            "default",
            "arn:aws:sagemaker:us-west-2:123:app",
        )
        .unwrap();

        let find_value = |key: &str| -> &str {
            tags.iter()
                .find(|t| t.key() == key)
                .map(|t| t.value())
                .unwrap_or_default()
        };

        assert_eq!(find_value("SSHOwner"), "jane.doe");
        assert_eq!(find_value("SSHTimestamp"), "1713300000");
        assert_eq!(find_value("SSHResourceName"), "default");
    }

    /// End to end from `--owner` to the tag. Developers find their
    /// instance only by this tag, so any change to the value on the way
    /// makes the instance unreachable.
    #[test]
    fn cli_owner_flag_lands_verbatim_in_ssh_owner_tag() {
        let resolved = crate::daemon::resolve_owner_at(
            Some("alice.example".to_string()),
            "/nonexistent/.sm-ssh-owner",
        )
        .expect("CLI override must short-circuit the file read");

        let tags = build_ssm_tags(&resolved, "creator-arn", "0", "res-name", "res-arn")
            .expect("tag builder must succeed for valid inputs");

        let owner_tag = tags
            .iter()
            .find(|t| t.key() == tags::SSH_OWNER)
            .expect("SSHOwner tag must be present");
        assert_eq!(
            owner_tag.value(),
            "alice.example",
            "value resolved from --owner must reach the SSHOwner tag with no transformation",
        );
    }

    /// The same, from the owner file. Both paths must trim the same way.
    #[test]
    fn owner_file_value_lands_verbatim_in_ssh_owner_tag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        std::fs::write(&path, "  bob.example  \n").unwrap();

        let resolved = crate::daemon::resolve_owner_at(None, path.to_str().unwrap())
            .expect("file-backed resolve must succeed for valid content");

        let tags = build_ssm_tags(&resolved, "creator-arn", "0", "res-name", "res-arn")
            .expect("tag builder must succeed for valid inputs");

        let owner_tag = tags
            .iter()
            .find(|t| t.key() == tags::SSH_OWNER)
            .expect("SSHOwner tag must be present");
        assert_eq!(
            owner_tag.value(),
            "bob.example",
            "trimmed file value must reach SSHOwner tag identically to the CLI override path",
        );
    }

    #[test]
    fn build_ssm_tags_handles_empty_values() {
        let tags = build_ssm_tags("owner", "creator", "0", "", "").unwrap();
        assert_eq!(tags.len(), 5);
    }
}
