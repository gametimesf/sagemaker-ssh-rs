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
    let status = start_command()
        .status()
        .context("failed to execute 'service ssh start' — is openssh-server installed?")?;
    if !status.success() {
        anyhow::bail!("sshd failed to start (exit: {:?})", status.code());
    }
    tracing::info!("sshd started");
    Ok(())
}

/// Command that starts sshd, with `START_SSH=false` pinned in the child
/// environment. PAM populates SSH shells from /etc/environment (which also
/// carries START_SSH=false), but pinning the inherited env as well preserves
/// the pre-edition-2024 behavior where the daemon set the variable
/// process-wide before spawning anything; see `agent_command` in daemon.rs
/// for the re-entry hazard this guards against.
fn start_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("service");
    cmd.args(["ssh", "start"]).env("START_SSH", "false");
    cmd
}

/// Stop the OpenSSH server. Best-effort — errors are logged but not propagated.
///
/// Called during cleanup on daemon shutdown, signal handling, and error recovery.
/// Must not fail the shutdown sequence.
pub fn stop() {
    tracing::debug!("stopping sshd");
    let _ = stop_command().status();
}

/// Command that stops sshd. `START_SSH=false` is pinned for the same reason
/// as in `start_command`: no child of the daemon carries the launcher's value.
fn stop_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("service");
    cmd.args(["ssh", "stop"]).env("START_SSH", "false");
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_command_pins_start_ssh_false() {
        let cmd = start_command();
        let start_ssh = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("START_SSH"))
            .and_then(|(_, v)| v);
        assert_eq!(start_ssh, Some(std::ffi::OsStr::new("false")));
    }

    #[test]
    fn stop_command_pins_start_ssh_false() {
        let cmd = stop_command();
        let start_ssh = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("START_SSH"))
            .and_then(|(_, v)| v);
        assert_eq!(start_ssh, Some(std::ffi::OsStr::new("false")));
    }
}
