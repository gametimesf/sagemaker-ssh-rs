//! Daemon lifecycle orchestration.
//!
//! Coordinates the startup sequence (env save → sshd → SSM activation →
//! agent registration → foreground agent), handles signals, and ensures
//! cleanup on all exit paths (success, error, SIGTERM/SIGINT).
//!
//! Error-path invariant: if any step fails after sshd starts, sshd is
//! stopped and the PID lock is released before returning the error.

use anyhow::{Context, Result};

use crate::{aws, env, metadata, owner, pidlock, sshd, ssm};

/// Run the full daemon lifecycle. Blocks until signal or agent exit.
///
/// Sequence:
/// 1. Acquire PID lock (kill stale daemon if needed)
/// 2. Read owner identity + resource metadata + region
/// 3. Save environment to /etc/environment (0600)
/// 4. Start sshd
/// 5. Create SSM activation + register agent
/// 6. Run agent in foreground (blocks)
/// 7. On exit: kill agent, stop sshd, deregister instance, release lock
pub async fn run_daemon() -> Result<()> {
    tracing::info!("starting baseline-ssh daemon");

    // Kill any existing SSM agent from a previous run
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();

    pidlock::acquire()?;

    // Register signal handlers early so SIGTERM during activation is caught
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    // Gather context
    let owner = owner::read(owner::OWNER_FILE);
    tracing::info!(owner = %owner, "resolved instance owner");

    let resource = metadata::detect();
    tracing::info!(
        resource_name = %resource.resource_name,
        resource_arn = %resource.resource_arn,
        "detected SageMaker resource"
    );

    let region = aws::detect_region();
    if region.is_none() {
        tracing::warn!("AWS region not found in environment, falling back to us-west-2");
    }
    let region = region.unwrap_or_else(|| "us-west-2".to_string());
    tracing::info!(region = %region, "using AWS region");

    // Save environment before sshd so SSH sessions inherit container env vars
    env::save_environment("/etc/environment")?;

    // Start sshd — from this point, errors must stop sshd in cleanup
    sshd::start()?;

    // Create SSM activation + register agent. Clean up sshd on failure.
    let activation = match ssm::create_activation(&region, &owner, &resource).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(error = %e, "SSM activation failed, stopping sshd");
            sshd::stop();
            pidlock::release();
            return Err(e);
        }
    };

    if let Err(e) = ssm::register_agent(&activation.code, &activation.id, &region) {
        tracing::error!(error = %e, "SSM agent registration failed, stopping sshd");
        sshd::stop();
        pidlock::release();
        return Err(e);
    }

    // Spawn agent in foreground
    let exit_result = run_agent_foreground(&mut sigterm, &mut sigint).await;

    // Cleanup on all exit paths
    ssm::deregister_instance(&region).await;
    sshd::stop();
    pidlock::release();

    tracing::info!("shutdown complete");
    exit_result
}

/// Spawn amazon-ssm-agent and block until it exits or a signal is received.
async fn run_agent_foreground(
    sigterm: &mut tokio::signal::unix::Signal,
    sigint: &mut tokio::signal::unix::Signal,
) -> Result<()> {
    tracing::info!("starting SSM agent (foreground)");
    let mut child = match std::process::Command::new("amazon-ssm-agent").spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn amazon-ssm-agent");
            return Err(anyhow::anyhow!("failed to start amazon-ssm-agent: {e}"));
        }
    };

    // Store PID before move — the child handle goes into spawn_blocking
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

    // Targeted cleanup by PID.
    // SAFETY: We spawned this PID and are sending a standard signal.
    // Process may have already exited; ESRCH is expected and harmless.
    tracing::debug!(pid = child_pid, "sending SIGTERM to SSM agent");
    unsafe { libc::kill(child_pid_i32, libc::SIGTERM); }

    exit_result
}

/// Stop all managed processes. Called by the external `stop` subcommand.
pub fn stop_all() -> Result<()> {
    tracing::info!("stopping baseline-ssh");
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();
    sshd::stop();
    pidlock::release();
    tracing::info!("stopped");
    Ok(())
}

/// Check health of sshd and SSM agent. Returns error if either is not running.
pub fn health_check() -> Result<()> {
    let sshd_ok = is_process_running("sshd");
    let agent_ok = is_process_running("amazon-ssm-agent");

    println!("sshd: {}", if sshd_ok { "running" } else { "stopped" });
    println!("ssm-agent: {}", if agent_ok { "running" } else { "stopped" });

    // Print instance ID if registered
    let registration_path = std::path::Path::new("/var/lib/amazon/ssm/registration");
    if registration_path.exists()
        && let Ok(content) = std::fs::read_to_string(registration_path)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&content)
                && let Some(id) = json.get("ManagedInstanceID").and_then(|v| v.as_str()) {
                    println!("instance-id: {id}");
                }

    if sshd_ok && agent_ok {
        Ok(())
    } else {
        anyhow::bail!(
            "degraded: sshd={}, ssm-agent={}",
            if sshd_ok { "running" } else { "stopped" },
            if agent_ok { "running" } else { "stopped" },
        );
    }
}

/// Check if a process is running by name using `pgrep -x` (exact match).
fn is_process_running(name: &str) -> bool {
    std::process::Command::new("pgrep")
        .args(["-x", name])
        .stdout(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
