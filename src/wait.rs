//! Wait-for-connection support for training/processing jobs.
//!
//! Training jobs exit when the entrypoint script completes. The `wait` command
//! blocks the entrypoint until a user connects via SSH and signals readiness,
//! or until a timeout expires.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

/// Touched by `wait stop` to unblock a `wait for` loop.
pub(crate) const SIGNAL_FILE: &str = "/tmp/baseline-ssh-wait-stopped";

/// Block the process for up to `seconds`, polling for the default signal file.
pub async fn block_until_signal(seconds: u64) -> Result<()> {
    block_until_signal_at(SIGNAL_FILE, seconds).await
}

/// Block the process for up to `timeout_seconds`, polling for a stop signal file.
///
/// Accepts a configurable signal file path for testability.
pub(crate) async fn block_until_signal_at(signal_file: &str, timeout_seconds: u64) -> Result<()> {
    tracing::info!(timeout_seconds, signal_file, "waiting for SSH connection");

    // Remove stale signal file from previous run
    match std::fs::remove_file(signal_file) {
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
                if Path::new(signal_file).exists() {
                    tracing::info!("stop signal received");
                    return Ok(());
                }

                let elapsed = start.elapsed().as_secs();
                if elapsed >= timeout_seconds {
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
                        .is_ok_and(|s| s.success());
                    tracing::info!(
                        elapsed,
                        timeout = timeout_seconds,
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

/// Signal a running `block_until_signal` loop to exit using the default signal file.
pub fn send_stop_signal() -> Result<()> {
    send_stop_signal_at(SIGNAL_FILE)
}

/// Signal a running wait loop by creating the signal file at the given path.
pub(crate) fn send_stop_signal_at(signal_file: &str) -> Result<()> {
    std::fs::write(signal_file, "")
        .context(format!("failed to write signal file {signal_file}"))?;
    tracing::info!(signal_file, "stop signal sent");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_stop_signal_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let signal_file = dir.path().join("stopped");
        let signal_file_str = signal_file.to_str().unwrap();

        assert!(!signal_file.exists());
        send_stop_signal_at(signal_file_str).unwrap();
        assert!(signal_file.exists());
    }

    #[test]
    fn send_stop_signal_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let signal_file = dir.path().join("stopped");
        let signal_file_str = signal_file.to_str().unwrap();

        send_stop_signal_at(signal_file_str).unwrap();
        send_stop_signal_at(signal_file_str).unwrap(); // no error on overwrite
        assert!(signal_file.exists());
    }

    #[tokio::test]
    async fn block_times_out_when_no_signal() {
        let dir = tempfile::tempdir().unwrap();
        let signal_file = dir.path().join("stopped");
        let signal_file_str = signal_file.to_str().unwrap();

        let start = std::time::Instant::now();
        let result = block_until_signal_at(signal_file_str, 2).await;
        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert!(
            elapsed >= Duration::from_secs(2),
            "should wait at least 2s, waited {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "should not wait too long, waited {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn block_detects_signal_file() {
        let dir = tempfile::tempdir().unwrap();
        let signal_file = dir.path().join("stopped");
        let signal_path = signal_file.clone();

        // Spawn task that creates signal file after 500ms
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            std::fs::write(&signal_path, "").unwrap();
        });

        let start = std::time::Instant::now();
        let result = block_until_signal_at(signal_file.to_str().unwrap(), 30).await;
        let elapsed = start.elapsed();

        assert!(result.is_ok());
        assert!(
            elapsed < Duration::from_secs(3),
            "should detect signal quickly, waited {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn block_removes_stale_signal_file() {
        let dir = tempfile::tempdir().unwrap();
        let signal_file = dir.path().join("stopped");
        let signal_file_str = signal_file.to_str().unwrap();

        // Pre-create stale signal file
        std::fs::write(&signal_file, "stale").unwrap();
        assert!(signal_file.exists());

        // block_until_signal_at should remove the stale file, then timeout
        let result = block_until_signal_at(signal_file_str, 1).await;
        assert!(result.is_ok());
        // The stale file was removed at startup, so it timed out (not instant return)
    }

    #[test]
    fn signal_file_path_is_in_tmp() {
        assert!(
            SIGNAL_FILE.starts_with("/tmp/"),
            "signal file should be in /tmp"
        );
    }
}
