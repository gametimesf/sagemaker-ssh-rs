//! Cross-account credential resolution.
//!
//! When the target SageMaker domain lives in a different AWS account than the
//! caller's current credentials, we assume a cross-account IAM role
//! (`baseline-ssm-access`) via STS. This is skipped when already in the
//! target account or when `MLCTL_DISABLE_ASSUME_ROLE` is set.

use anyhow::{Context, Result};
use aws_sdk_sts as sts;
use baseline_ssh_shared::aws::ssm_access_role_arn;
use baseline_ssh_shared::config::DomainConfig;

use crate::errors::ProxyError;

/// Resolve credentials for the target domain.
/// Returns an aws_config::SdkConfig with assumed-role credentials if cross-account,
/// or the default config if already in the target account.
pub async fn resolve_credentials(
    domain: &DomainConfig,
) -> Result<aws_config::SdkConfig, ProxyError> {
    if std::env::var("MLCTL_DISABLE_ASSUME_ROLE").is_ok() {
        tracing::debug!("MLCTL_DISABLE_ASSUME_ROLE set, skipping role assumption");
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(domain.region.clone()))
            .load()
            .await;
        return Ok(config);
    }

    let base_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(domain.region.clone()))
        .load()
        .await;

    let sts_client = sts::Client::new(&base_config);

    // Check if we're already in the target account
    let identity = sts_client
        .get_caller_identity()
        .send()
        .await
        .context("failed to get caller identity")
        .map_err(ProxyError::Other)?;

    let current_account = identity.account().unwrap_or_default();
    if current_account == domain.account_id {
        tracing::debug!(
            "already in target account {}, skipping role assumption",
            domain.account_id
        );
        return Ok(base_config);
    }

    // Assume cross-account role
    let role_arn = ssm_access_role_arn(&domain.account_id);
    tracing::info!(
        "assuming role {} (current account: {}, target: {})",
        role_arn,
        current_account,
        domain.account_id
    );

    let assumed = sts_client
        .assume_role()
        .role_arn(&role_arn)
        .role_session_name("baseline-ssh-proxy")
        .send()
        .await
        .map_err(|e| ProxyError::AssumeRoleFailed {
            arn: role_arn.clone(),
            source: e.into(),
        })?;

    let creds = assumed
        .credentials()
        .ok_or_else(|| ProxyError::Other(anyhow::anyhow!("assume role returned no credentials")))?;

    let expiration: Option<std::time::SystemTime> =
        std::time::SystemTime::try_from(*creds.expiration()).ok();

    let assumed_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(domain.region.clone()))
        .credentials_provider(aws_sdk_sts::config::Credentials::new(
            creds.access_key_id(),
            creds.secret_access_key(),
            Some(creds.session_token().to_string()),
            expiration,
            "baseline-ssh-proxy-assumed",
        ))
        .load()
        .await;

    Ok(assumed_config)
}

/// Build SDK config for a region without cross-account assumption (for list/cleanup).
pub async fn default_config(region: &str) -> aws_config::SdkConfig {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await
}
