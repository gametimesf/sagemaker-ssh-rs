//! SSH key generation and transfer.
//!
//! Manages an ECDSA-521 keypair at `~/.ssh/sagemaker-ssh-gw`. Keys are reused
//! within a configurable TTL to avoid unnecessary churn, but regenerated if stale.
//! The public key is transferred to the target instance via SSM RunCommand
//! (not S3), keeping the dependency footprint minimal.

use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use aws_sdk_ssm as ssm;

use crate::errors::ProxyError;

/// Generate ECDSA keypair at the given path if missing or stale.
/// Returns the public key contents.
pub fn ensure_keypair(key_path: &Path, ttl_minutes: u64) -> Result<String> {
    let pub_path = key_path.with_extension("pub");

    if key_path.exists() && !is_stale(key_path, ttl_minutes)? {
        tracing::debug!("reusing existing keypair at {}", key_path.display());
        return std::fs::read_to_string(&pub_path)
            .context("failed to read existing public key");
    }

    tracing::info!("generating ECDSA keypair at {}", key_path.display());

    // Ensure parent directory exists
    if let Some(parent) = key_path.parent() {
        std::fs::create_dir_all(parent).context("failed to create .ssh directory")?;
    }

    // Remove old key if exists
    let _ = std::fs::remove_file(key_path);
    let _ = std::fs::remove_file(&pub_path);

    // ECDSA-521 chosen to match the original sagemaker-ssh-helper behavior.
    let status = std::process::Command::new("ssh-keygen")
        .args([
            "-t", "ecdsa",
            "-b", "521",
            "-f", &key_path.to_string_lossy(),
            "-N", "", // empty passphrase
            "-q",
        ])
        .status()
        .context("failed to run ssh-keygen")?;

    if !status.success() {
        anyhow::bail!("ssh-keygen failed with exit code: {:?}", status.code());
    }

    // Set private key permissions
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600))
            .context("failed to set key permissions")?;
    }

    std::fs::read_to_string(&pub_path).context("failed to read generated public key")
}

fn is_stale(path: &Path, ttl_minutes: u64) -> Result<bool> {
    let metadata = std::fs::metadata(path).context("failed to stat key file")?;
    let modified = metadata.modified().context("failed to get mtime")?;
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    Ok(age > Duration::from_secs(ttl_minutes * 60))
}

/// Transfer public key to an SSM managed instance via RunCommand.
pub async fn transfer_key(
    client: &ssm::Client,
    instance_id: &str,
    pubkey: &str,
    timeout_seconds: u64,
    region: &str,
    domain_id: Option<&str>,
    space_name: Option<&str>,
) -> Result<()> {
    let pubkey = pubkey.trim();

    // Base64-encode the pubkey to avoid shell injection via comment fields.
    // The pubkey comment (user@host) could theoretically contain single quotes.
    use base64::Engine;
    let b64_pubkey = base64::engine::general_purpose::STANDARD.encode(pubkey.as_bytes());

    let script = format!(
        "mkdir -p /etc/ssh/authorized_keys.d\n\
         echo '{b64_pubkey}' | base64 -d > /etc/ssh/authorized_keys.d/sagemaker-ssh-gw.pub\n\
         cat /etc/ssh/authorized_keys.d/* > /etc/ssh/authorized_keys\n\
         chmod 644 /etc/ssh/authorized_keys"
    );

    tracing::info!("transferring SSH key to {instance_id}");

    let send_resp = client
        .send_command()
        .instance_ids(instance_id)
        .document_name("AWS-RunShellScript")
        .parameters("commands", vec![script])
        .timeout_seconds(timeout_seconds as i32)
        .send()
        .await
        .context("SSM SendCommand failed")?;

    let command_id = send_resp
        .command()
        .and_then(|c| c.command_id())
        .ok_or_else(|| anyhow::anyhow!("SendCommand returned no command ID"))?
        .to_string();

    // Poll for completion
    let poll_interval = Duration::from_secs(2);
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_seconds);

    loop {
        if std::time::Instant::now() > deadline {
            return Err(ProxyError::CommandTimeout { seconds: timeout_seconds }.into());
        }

        tokio::time::sleep(poll_interval).await;

        let inv = client
            .get_command_invocation()
            .command_id(&command_id)
            .instance_id(instance_id)
            .send()
            .await;

        match inv {
            Ok(resp) => {
                let status = resp.status();
                match status {
                    Some(ssm::types::CommandInvocationStatus::Success) => {
                        tracing::info!("SSH key transfer complete");
                        return Ok(());
                    }
                    Some(ssm::types::CommandInvocationStatus::Failed) => {
                        let stderr = resp.standard_error_content().unwrap_or_default();
                        return Err(ProxyError::KeyTransferFailed {
                            status: format!("Failed: {stderr}"),
                            region: region.to_string(),
                            domain_id: domain_id.map(|s| s.to_string()),
                            space_name: space_name.map(|s| s.to_string()),
                        }.into());
                    }
                    Some(ssm::types::CommandInvocationStatus::Cancelled) => {
                        return Err(ProxyError::KeyTransferFailed {
                            status: "Cancelled".to_string(),
                            region: region.to_string(),
                            domain_id: domain_id.map(|s| s.to_string()),
                            space_name: space_name.map(|s| s.to_string()),
                        }.into());
                    }
                    Some(ssm::types::CommandInvocationStatus::TimedOut) => {
                        return Err(ProxyError::KeyTransferFailed {
                            status: "TimedOut".to_string(),
                            region: region.to_string(),
                            domain_id: domain_id.map(|s| s.to_string()),
                            space_name: space_name.map(|s| s.to_string()),
                        }.into());
                    }
                    _ => {
                        tracing::debug!("command status: {status:?}, waiting...");
                    }
                }
            }
            Err(e) => {
                // InvocationDoesNotExist is expected briefly after SendCommand
                let msg = e.to_string();
                if msg.contains("InvocationDoesNotExist") {
                    tracing::debug!("command not yet visible, retrying...");
                } else {
                    anyhow::bail!("GetCommandInvocation failed: {e}");
                }
            }
        }
    }
}
