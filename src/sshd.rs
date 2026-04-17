//! OpenSSH server lifecycle.
//!
//! Thin wrappers around `service ssh start/stop`. These are separated from
//! SSM activation so each concern can be tested and reasoned about independently.

use anyhow::{Context, Result};

/// Start the OpenSSH server via the system service manager.
///
/// Requires `openssh-server` to be installed in the image. Fails with a
/// descriptive error if the `service` binary or sshd is missing.
pub fn start() -> Result<()> {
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

/// Stop the OpenSSH server. Best-effort — errors are logged but not propagated.
///
/// Called during cleanup on daemon shutdown, signal handling, and error recovery.
/// Must not fail the shutdown sequence.
pub fn stop() {
    tracing::debug!("stopping sshd");
    let _ = std::process::Command::new("service")
        .args(["ssh", "stop"])
        .status();
}
