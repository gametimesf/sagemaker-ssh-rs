//! Wait-for-connection support for training/processing jobs.
//!
//! Training jobs exit when the entrypoint script completes. The `wait` command
//! blocks the entrypoint until a user connects via SSH and signals readiness,
//! or until a timeout expires.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

/// Touched by `wait stop` to unblock a `wait for` loop.
const SIGNAL_FILE: &str = "/tmp/baseline-ssh-wait-stopped";

/// Block the process for up to `seconds`, polling for a stop signal file.
///
/// Used by training/processing job entrypoints to keep the container alive
/// until a user connects via SSH and calls `baseline-ssh wait stop`.
pub async fn block_until_signal(seconds: u64) -> Result<()> {
    tracing::info!(timeout_seconds = seconds, "waiting for SSH connection");

    // Remove stale signal file from previous run
    match std::fs::remove_file(SIGNAL_FILE) {
        Ok(()) => tracing::debug!("removed stale signal file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, "failed to remove stale signal file"),
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    let start = std::time::Instant::now();
    let mut tick = 0u64;

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if Path::new(SIGNAL_FILE).exists() {
                    tracing::info!("stop signal received");
                    return Ok(());
                }

                let elapsed = start.elapsed().as_secs();
                if elapsed >= seconds {
                    tracing::info!(elapsed, "wait timeout reached");
                    return Ok(());
                }

                tick += 1;
                if tick.is_multiple_of(10) {
                    // pgrep is sub-millisecond; blocking the reactor briefly is acceptable
                    let ssm_running = std::process::Command::new("pgrep")
                        .args(["-f", "amazon-ssm-agent"])
                        .stdout(std::process::Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    tracing::info!(
                        elapsed,
                        timeout = seconds,
                        ssm_agent = if ssm_running { "running" } else { "stopped" },
                        "waiting for connection"
                    );
                }
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM during wait");
                anyhow::bail!("interrupted by SIGTERM");
            }
            _ = sigint.recv() => {
                tracing::info!("received SIGINT during wait");
                anyhow::bail!("interrupted by SIGINT");
            }
        }
    }
}

/// Signal a running `block_until_signal` loop to exit by creating the signal file.
pub fn send_stop_signal() -> Result<()> {
    std::fs::write(SIGNAL_FILE, "").context("failed to write wait signal")?;
    tracing::info!("stop signal sent");
    Ok(())
}
