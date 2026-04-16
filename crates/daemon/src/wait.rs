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

/// Block for up to `seconds`, polling for a stop signal file.
pub async fn wait_for(seconds: u64) -> Result<()> {
    tracing::info!("waiting up to {seconds}s for connection");

    // Remove stale signal file from previous run
    let _ = std::fs::remove_file(SIGNAL_FILE);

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
                    tracing::info!("wait timeout reached ({seconds}s)");
                    return Ok(());
                }

                tick += 1;
                if tick.is_multiple_of(10) {
                    let ssm_running = std::process::Command::new("pgrep")
                        .args(["-f", "amazon-ssm-agent"])
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    tracing::info!(
                        "waiting... ({elapsed}s/{seconds}s, ssm-agent: {})",
                        if ssm_running { "running" } else { "stopped" }
                    );
                }
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM during wait");
                std::process::exit(2);
            }
            _ = sigint.recv() => {
                tracing::info!("received SIGINT during wait");
                std::process::exit(2);
            }
        }
    }
}

/// Signal a running `wait for` loop to stop.
pub fn stop() -> Result<()> {
    std::fs::write(SIGNAL_FILE, "").context("failed to write wait signal")?;
    tracing::info!("stop signal sent");
    Ok(())
}
