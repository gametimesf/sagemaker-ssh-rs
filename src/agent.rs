//! Daemon lifecycle orchestration.
//!
//! Coordinates the startup sequence (env save → sshd → SSM activation →
//! agent registration → foreground agent), handles signals, and ensures
//! cleanup on all exit paths (success, error, SIGTERM/SIGINT).
//!
//! Error-path invariant: once sshd is started, **all** exit paths run the
//! outer cleanup (deregister → sshd::stop → pidlock::release). Signal-triggered
//! exits during SSM activation / registration flow through the same outer
//! cleanup so any partially created managed instance is deregistered.

use std::time::Duration;

use anyhow::{Context, Result};

use crate::{aws, env, metadata, owner, pidlock, sshd, ssm};

/// Run the full daemon lifecycle. Blocks until signal or agent exit.
///
/// Sequence:
/// 1. Acquire PID lock (flock held until process exit)
/// 2. Register signal handlers (so SIGTERM during any later async call is caught)
/// 3. Read owner identity + resource metadata + region
/// 4. Save environment to /etc/environment (atomic, 0600)
/// 5. Start sshd
/// 6. Create SSM activation + register agent (signal-aware)
/// 7. Run agent in foreground (blocks; signal triggers graceful shutdown)
/// 8. Cleanup: deregister instance, stop sshd, release pidlock
pub async fn run_daemon() -> Result<()> {
    tracing::info!("starting baseline-ssh daemon");

    // Kill any existing SSM agent from a previous run
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();

    pidlock::acquire()?;

    // Register signal handlers early so SIGTERM during SSM activation or
    // registration is caught by the selects inside run_daemon_inner.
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

    // Start sshd. From this point onward, cleanup at the bottom of this
    // function runs on every exit path (success, error, signal).
    sshd::start()?;

    let result = run_daemon_inner(
        &mut sigterm,
        &mut sigint,
        &region,
        &owner,
        &resource,
    )
    .await;

    // Cleanup. `deregister_instance` is a no-op if the registration file is
    // missing (no managed instance was created), so signal-triggered exits
    // during activation don't cause spurious SSM calls.
    ssm::deregister_instance(&region).await;
    sshd::stop();
    pidlock::release();

    tracing::info!("shutdown complete");
    result
}

/// Inner daemon loop: activation, registration, and foreground agent.
/// All signal-aware; outer `run_daemon` handles unconditional cleanup.
async fn run_daemon_inner(
    sigterm: &mut tokio::signal::unix::Signal,
    sigint: &mut tokio::signal::unix::Signal,
    region: &str,
    owner: &str,
    resource: &metadata::ResourceMetadata,
) -> Result<()> {
    // Create activation. Signal received here leaves no registered instance
    // (activation without registration = unused entitlement that expires
    // naturally in 30 days), so outer `deregister_instance` is a no-op.
    let activation = tokio::select! {
        biased;
        _ = sigterm.recv() => {
            anyhow::bail!("SIGTERM received during SSM activation");
        }
        _ = sigint.recv() => {
            anyhow::bail!("SIGINT received during SSM activation");
        }
        r = ssm::create_activation(region, owner, resource) => {
            r.context("SSM activation failed")?
        }
    };

    // Register the SSM agent. `amazon-ssm-agent -register` is a blocking
    // subprocess, so it runs inside spawn_blocking. If a signal arrives
    // while the subprocess is mid-flight, we cannot cleanly cancel it; the
    // safest thing is to wait up to 30s for it to settle so that if a
    // managed instance _was_ created (the registration file will exist),
    // outer cleanup can deregister it.
    let code = activation.code.clone();
    let id = activation.id.clone();
    let region_for_reg = region.to_string();
    let reg_handle = tokio::task::spawn_blocking(move || {
        ssm::register_agent(&code, &id, &region_for_reg)
    });
    tokio::pin!(reg_handle);

    tokio::select! {
        biased;
        _ = sigterm.recv() => {
            tracing::warn!(
                "SIGTERM during SSM registration; waiting up to 30s for subprocess to settle so outer cleanup can deregister"
            );
            let _ = tokio::time::timeout(Duration::from_secs(30), &mut reg_handle).await;
            anyhow::bail!("SIGTERM received during SSM registration");
        }
        _ = sigint.recv() => {
            tracing::warn!(
                "SIGINT during SSM registration; waiting up to 30s for subprocess to settle"
            );
            let _ = tokio::time::timeout(Duration::from_secs(30), &mut reg_handle).await;
            anyhow::bail!("SIGINT received during SSM registration");
        }
        r = &mut reg_handle => {
            r.context("SSM registration task panicked")??;
        }
    }

    // Foreground agent: blocks until signal or agent exits.
    run_agent_foreground(sigterm, sigint).await
}

/// Spawn amazon-ssm-agent and block until it exits or a signal is received.
///
/// On signal: send SIGTERM, wait up to 10s for graceful shutdown, escalate
/// to SIGKILL if the child is still alive. Returning from this function
/// guarantees the child is no longer running, so outer cleanup
/// (`deregister_instance`) does not race against the agent's own shutdown.
async fn run_agent_foreground(
    sigterm: &mut tokio::signal::unix::Signal,
    sigint: &mut tokio::signal::unix::Signal,
) -> Result<()> {
    tracing::info!("starting SSM agent (foreground)");
    let child = match std::process::Command::new("amazon-ssm-agent").spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn amazon-ssm-agent");
            return Err(anyhow::anyhow!("failed to start amazon-ssm-agent: {e}"));
        }
    };

    let child_pid = child.id();
    let child_pid_i32 = i32::try_from(child_pid).context("SSM agent PID exceeds i32::MAX")?;
    tracing::info!(pid = child_pid, "SSM agent started");

    // Move `child` into spawn_blocking but retain the JoinHandle so we can
    // keep waiting on it after the signal-triggered shutdown branch fires.
    // Without this, cleanup (deregister, sshd::stop, pidlock::release) would
    // race the SSM agent's own graceful shutdown and potentially run while
    // the child is still registered.
    let mut wait_handle = {
        let mut child = child;
        tokio::task::spawn_blocking(move || child.wait())
    };

    let signal_name: &str = tokio::select! {
        status = &mut wait_handle => {
            let status = status??;
            tracing::error!(exit_status = %status, "SSM agent exited unexpectedly");
            return Err(anyhow::anyhow!("SSM agent exited unexpectedly: {status}"));
        }
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
    };

    tracing::info!(signal = signal_name, pid = child_pid, "requesting SSM agent shutdown");
    // SAFETY: `child_pid_i32` is a PID we spawned moments ago. `kill` with
    // SIGTERM is a standard, reversible signal; ESRCH (if the child already
    // exited) is ignored. No UB possible.
    unsafe { libc::kill(child_pid_i32, libc::SIGTERM); }

    match tokio::time::timeout(Duration::from_secs(10), &mut wait_handle).await {
        Ok(Ok(Ok(status))) => {
            tracing::info!(exit_status = %status, "SSM agent exited gracefully");
        }
        Ok(Ok(Err(e))) => {
            tracing::warn!(error = %e, "waiting on SSM agent failed");
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "SSM agent wait task panicked");
        }
        Err(_) => {
            tracing::warn!(
                pid = child_pid,
                "SSM agent did not exit within 10s, escalating to SIGKILL"
            );
            // SAFETY: SIGKILL is always deliverable and cannot be blocked or
            // handled; ESRCH is harmless if the child already exited.
            unsafe { libc::kill(child_pid_i32, libc::SIGKILL); }
            let _ = tokio::time::timeout(Duration::from_secs(2), wait_handle).await;
        }
    }

    Ok(())
}

/// Stop all managed processes. Called by the external `stop` subcommand.
///
/// Async so that `ssm::deregister_instance` can run. Without it, repeated
/// stop/start cycles would accumulate orphan managed instances in AWS.
pub async fn stop_all() -> Result<()> {
    tracing::info!("stopping baseline-ssh");
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();
    let region = aws::detect_region().unwrap_or_else(|| "us-west-2".to_string());
    ssm::deregister_instance(&region).await;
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
