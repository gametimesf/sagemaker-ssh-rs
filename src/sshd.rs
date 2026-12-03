//! Start and stop OpenSSH `sshd` through `service ssh`.

use anyhow::{Context, Result};

/// Start `sshd`. Needs `openssh-server` and the `service` command in the image.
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

/// `service ssh start` with `START_SSH=false` set. Debian's `service`
/// clears the environment before it starts `sshd`, so SSH sessions get the
/// value from `/etc/environment`. The pin covers a `service` that does not
/// clear it; see `daemon::agent_command` for why the value matters.
fn start_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("service");
    cmd.args(["ssh", "start"]).env("START_SSH", "false");
    cmd
}

/// Stop `sshd`. Ignores failures: this runs during cleanup, and a failure
/// here must not stop the rest of the cleanup.
pub fn stop() {
    tracing::debug!("stopping sshd");
    let _ = stop_command().status();
}

/// `service ssh stop`, with the same `START_SSH=false` pin as `start_command`.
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
