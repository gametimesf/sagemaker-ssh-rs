//! Daemon startup: sshd + SSM activation + agent lifecycle.
//!
//! This module handles the full `start` sequence and its error-path cleanup.
//! The key invariant: if any step fails after a previous step succeeded, we
//! clean up what was started. Specifically:
//!
//! - If SSM activation succeeds but registration fails → sshd is stopped
//! - If agent spawn fails → sshd is stopped
//! - On SIGTERM/SIGINT → agent is killed by PID, sshd is stopped
//! - On unexpected agent exit → sshd is stopped
//!
//! Signal handlers are registered early (before sshd start) so SIGTERM during
//! the activation/registration phase triggers a clean shutdown instead of the
//! default handler leaving orphaned processes.

use std::path::Path;

use anyhow::{Context, Result};

use crate::{aws, env, metadata, owner, tags};

/// PID file to prevent concurrent `start` invocations.
const PID_FILE: &str = "/var/run/baseline-ssh.pid";

/// Launch the full daemon: sshd, SSM activation, agent. Blocks until signal or agent exit.
///
/// This function is reentrant — if a previous daemon is running, it kills the
/// old agent and removes the stale PID file before proceeding.
pub async fn start() -> Result<()> {
    tracing::info!("starting baseline-ssh daemon");

    // Prevent concurrent start invocations. If a previous daemon is running,
    // kill it and take over. If the PID file is stale (process gone), clean up.
    acquire_pid_lock()?;

    // Kill any existing SSM agent from a previous run
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();

    // Register signal handlers early so SIGTERM during activation/registration
    // is caught instead of using the default handler (which would leave sshd orphaned).
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // 1. Read owner
    let owner = owner::read(owner::OWNER_FILE);
    tracing::info!(owner = %owner, "resolved instance owner");

    // 2. Detect resource metadata
    let meta = metadata::detect();
    tracing::info!(
        resource_name = %meta.resource_name,
        resource_arn = %meta.resource_arn,
        "detected SageMaker resource"
    );

    // 3. Detect region
    let region = aws::detect_region();
    if region.is_none() {
        tracing::warn!("AWS region not found in environment, falling back to us-west-2");
    }
    let region = region.unwrap_or_else(|| "us-west-2".to_string());
    tracing::info!(region = %region, "using AWS region");

    // 4. Save environment
    env::save_environment("/etc/environment")?;

    // 5. Start sshd — from this point, errors must stop sshd in cleanup
    start_sshd()?;

    // 6-8. Create SSM activation + register agent
    // If activation or registration fails, stop sshd before returning the error.
    let activation = match create_activation(&region, &owner, &meta).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(error = %e, "SSM activation failed, stopping sshd");
            stop_sshd();
            release_pid_lock();
            return Err(e);
        }
    };

    if let Err(e) = register_agent(&activation.code, &activation.id, &region) {
        tracing::error!(error = %e, "SSM agent registration failed, stopping sshd");
        stop_sshd();
        release_pid_lock();
        return Err(e);
    }

    // 9. Run SSM agent in foreground
    tracing::info!("starting SSM agent (foreground)");
    let mut child = match std::process::Command::new("amazon-ssm-agent").spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn amazon-ssm-agent, stopping sshd");
            stop_sshd();
            release_pid_lock();
            return Err(anyhow::anyhow!("failed to start amazon-ssm-agent: {e}"));
        }
    };

    // Store PID before move — the child handle goes into spawn_blocking
    // and we can't access it from the signal handler.
    let child_pid = child.id();
    let child_pid_i32 = i32::try_from(child_pid).context("SSM agent PID exceeds i32::MAX")?;
    tracing::info!(pid = child_pid, "SSM agent started");

    let exit_result = tokio::select! {
        status = tokio::task::spawn_blocking(move || child.wait()) => {
            let status = status??;
            tracing::error!(exit_status = %status, "SSM agent exited unexpectedly");
            Err(anyhow::anyhow!("SSM agent exited unexpectedly: {status}"))
        }
        _ = sigterm.recv() => {
            tracing::info!("received SIGTERM, shutting down");
            Ok(())
        }
        _ = sigint.recv() => {
            tracing::info!("received SIGINT, shutting down");
            Ok(())
        }
    };

    // Cleanup: targeted SIGTERM to agent by PID, stop sshd, release lock.
    // SAFETY: We spawned this PID and are sending a standard signal.
    // Process may have already exited; ESRCH is expected and harmless.
    tracing::debug!(pid = child_pid, "sending SIGTERM to SSM agent");
    unsafe { libc::kill(child_pid_i32, libc::SIGTERM); }
    stop_sshd();

    // Best-effort SSM deregistration to avoid orphaned managed instances.
    // If this fails (e.g., network gone), the cleanup command handles it later.
    deregister_managed_instance(&region).await;

    release_pid_lock();

    tracing::info!("shutdown complete");
    exit_result
}

/// Result of SSM activation creation.
struct Activation {
    id: String,
    code: String,
}

/// Acquire the PID lock using the default path.
fn acquire_pid_lock() -> Result<()> {
    acquire_pid_lock_at(PID_FILE)
}

/// Remove the PID file on shutdown using the default path.
fn release_pid_lock() {
    release_pid_lock_at(PID_FILE);
}

/// Acquire a PID lock at the given path. If a previous daemon is still running,
/// kill it. If the PID file is stale (process no longer exists), remove it.
///
/// Accepts a path parameter so tests can use a temp directory.
pub(crate) fn acquire_pid_lock_at(pid_file: &str) -> Result<()> {
    if Path::new(pid_file).exists() {
        if let Ok(contents) = std::fs::read_to_string(pid_file)
            && let Ok(old_pid) = contents.trim().parse::<i32>() {
                // Check if the process is still alive (signal 0 = existence check)
                // SAFETY: Sending signal 0 is a non-destructive existence check.
                let alive = unsafe { libc::kill(old_pid, 0) } == 0;
                if alive {
                    tracing::warn!(old_pid, "killing previous baseline-ssh daemon");
                    // SAFETY: We are sending SIGTERM to a known daemon PID.
                    unsafe { libc::kill(old_pid, libc::SIGTERM); }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                } else {
                    tracing::debug!(old_pid, "stale PID file, previous daemon already exited");
                }
            }
        let _ = std::fs::remove_file(pid_file);
    }

    let pid = std::process::id();
    std::fs::write(pid_file, pid.to_string())
        .context(format!("failed to write PID file {pid_file}"))?;
    tracing::debug!(pid, path = pid_file, "acquired PID lock");
    Ok(())
}

/// Remove a PID lock file at the given path.
pub(crate) fn release_pid_lock_at(pid_file: &str) {
    let _ = std::fs::remove_file(pid_file);
    tracing::debug!(path = pid_file, "released PID lock");
}

/// Start the OpenSSH server.
fn start_sshd() -> Result<()> {
    tracing::debug!("starting sshd via 'service ssh start'");
    let status = std::process::Command::new("service")
        .args(["ssh", "start"])
        .status()
        .context("failed to execute 'service ssh start' — is openssh-server installed?")?;
    if !status.success() {
        anyhow::bail!("sshd failed to start (exit: {:?})", status.code());
    }
    tracing::info!("sshd started");
    Ok(())
}

/// Create an SSM hybrid activation with ownership and resource tags.
async fn create_activation(
    region: &str,
    owner: &str,
    meta: &metadata::ResourceMetadata,
) -> Result<Activation> {
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    tracing::debug!("AWS SDK config loaded for region {region}");

    let ssm_client = aws_sdk_ssm::Client::new(&sdk_config);
    let sts_client = aws_sdk_sts::Client::new(&sdk_config);

    // Get creator identity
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

    // Determine IAM role suffix for SSM activation
    tracing::debug!("resolving IAM role suffix for SSM activation");
    let role_suffix = metadata::resolve_role_suffix()
        .await
        .context("failed to determine IAM role for SSM activation")?;
    tracing::info!(role = %role_suffix, "using IAM role for SSM activation");

    // Build tags
    let ssm_tags = build_ssm_tags(owner, &creator, &timestamp, &meta.resource_name, &meta.resource_arn)?;

    // Create activation
    tracing::debug!(tag_count = ssm_tags.len(), "calling ssm:CreateActivation");
    let mut req = ssm_client
        .create_activation()
        .iam_role(&role_suffix)
        .registration_limit(1);
    for tag in ssm_tags {
        req = req.tags(tag);
    }

    let activation = req.send().await.context(
        "SSM CreateActivation failed — check that the execution role has \
         ssm:CreateActivation and iam:PassRole permissions."
    )?;

    let id = activation
        .activation_id()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no activation ID"))?
        .to_string();
    let code = activation
        .activation_code()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no activation code"))?
        .to_string();

    tracing::info!(activation_id = %id, "SSM activation created");
    Ok(Activation { id, code })
}

/// Build the 5 SSM tags for instance discovery and ownership tracking.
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

/// Register the SSM agent with a previously created activation.
fn register_agent(code: &str, id: &str, region: &str) -> Result<()> {
    tracing::debug!(activation_id = %id, "registering SSM agent");
    let status = std::process::Command::new("amazon-ssm-agent")
        .args(["-register", "-code", code, "-id", id, "-region", region, "-y"])
        .status()
        .context(
            "failed to execute amazon-ssm-agent — is it installed at /usr/bin/amazon-ssm-agent?"
        )?;

    if !status.success() {
        anyhow::bail!(
            "SSM agent registration failed (exit: {:?}). \
             The activation (id={id}) has been consumed and cannot be reused.",
            status.code()
        );
    }
    tracing::info!("SSM agent registered");
    Ok(())
}

/// Best-effort SSM managed instance deregistration on shutdown.
///
/// Reads the instance ID from the SSM registration file (written by
/// `amazon-ssm-agent -register`) and calls `ssm:DeregisterManagedInstance`.
/// Failures are logged but not propagated — the proxy's `cleanup` command
/// handles stale instances.
async fn deregister_managed_instance(region: &str) {
    let registration_path = "/var/lib/amazon/ssm/registration";
    let instance_id = match std::fs::read_to_string(registration_path) {
        Ok(content) => {
            serde_json::from_str::<serde_json::Value>(&content)
                .ok()
                .and_then(|json| json.get("ManagedInstanceID").and_then(|v| v.as_str()).map(String::from))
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
        Err(e) => tracing::warn!(instance_id = %instance_id, error = %e, "SSM deregistration failed (non-fatal)"),
    }
}

/// Stop the OpenSSH server. Best-effort — errors are logged but not propagated.
fn stop_sshd() {
    tracing::debug!("stopping sshd");
    let _ = std::process::Command::new("service")
        .args(["ssh", "stop"])
        .status();
}

/// Stop all managed processes. Called by the external `stop` command.
pub fn stop() -> Result<()> {
    tracing::info!("stopping baseline-ssh");
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();
    stop_sshd();
    release_pid_lock();
    tracing::info!("stopped");
    Ok(())
}

/// Check health of sshd and SSM agent. Returns error if either is not running.
pub fn health_check() -> Result<()> {
    let sshd_running = is_process_running("sshd");
    let ssm_running = is_process_running("amazon-ssm-agent");

    println!("sshd: {}", if sshd_running { "running" } else { "stopped" });
    println!("ssm-agent: {}", if ssm_running { "running" } else { "stopped" });

    let registration = std::path::Path::new("/var/lib/amazon/ssm/registration");
    if registration.exists()
        && let Ok(content) = std::fs::read_to_string(registration)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&content)
                && let Some(id) = json.get("ManagedInstanceID").and_then(|v| v.as_str()) {
                    println!("instance-id: {id}");
                }

    if sshd_running && ssm_running {
        Ok(())
    } else {
        anyhow::bail!(
            "degraded: sshd={}, ssm-agent={}",
            if sshd_running { "running" } else { "stopped" },
            if ssm_running { "running" } else { "stopped" },
        );
    }
}

/// Check if a process is running by name. Uses `pgrep -x` for exact match.
fn is_process_running(name: &str) -> bool {
    std::process::Command::new("pgrep")
        .args(["-x", name])
        .stdout(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_lock_writes_current_pid() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let pid_file_str = pid_file.to_str().unwrap();

        acquire_pid_lock_at(pid_file_str).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let written_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(written_pid, std::process::id());
    }

    #[test]
    fn pid_lock_cleans_stale_pid() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let pid_file_str = pid_file.to_str().unwrap();

        // Write a PID that definitely doesn't exist
        std::fs::write(&pid_file, "999999999").unwrap();

        // Should succeed — detect stale, remove, write new
        acquire_pid_lock_at(pid_file_str).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let new_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(new_pid, std::process::id());
    }

    #[test]
    fn pid_lock_handles_corrupted_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let pid_file_str = pid_file.to_str().unwrap();

        // Write non-numeric content
        std::fs::write(&pid_file, "not-a-number\n").unwrap();

        // Should not panic — should overwrite with valid PID
        acquire_pid_lock_at(pid_file_str).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let new_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(new_pid, std::process::id());
    }

    #[test]
    fn pid_lock_handles_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let pid_file_str = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "").unwrap();

        acquire_pid_lock_at(pid_file_str).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        assert!(!contents.is_empty());
    }

    #[test]
    fn release_pid_lock_removes_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let pid_file_str = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "12345").unwrap();
        assert!(pid_file.exists());

        release_pid_lock_at(pid_file_str);

        assert!(!pid_file.exists());
    }

    #[test]
    fn release_pid_lock_noop_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let pid_file_str = pid_file.to_str().unwrap();

        // Should not panic when file doesn't exist
        release_pid_lock_at(pid_file_str);
    }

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
        let tags = build_ssm_tags("jacob.beaudin", "AROA:session", "1713300000", "default", "arn:aws:sagemaker:us-west-2:123:app").unwrap();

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
}
