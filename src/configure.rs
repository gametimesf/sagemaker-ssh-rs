//! SSH and SSM agent configuration.
//!
//! Patches sshd_config, writes SSM agent JSON config, creates sudoers for
//! ssm-user, and sets up the authorized_keys directory. All operations are
//! file writes — no network access, no apt-get, no package installation.

use std::path::Path;

use anyhow::{Context, Result};

/// Path matches sagemaker-ssh-helper's marker so existing Dockerfiles that
/// check for this file continue to work.
const MARKER_FILE: &str = "/opt/sagemaker-ssh-helper/.ssh-configured";

/// Run the full configure sequence. Idempotent via marker file.
pub fn run() -> Result<()> {
    if Path::new(MARKER_FILE).exists() {
        tracing::info!("already configured (marker exists), skipping");
        return Ok(());
    }

    tracing::info!("configuring sshd and SSM agent");

    patch_sshd()?;
    write_ssm_config()?;
    write_sudoers()?;
    create_authorized_keys_dir()?;
    write_marker()?;

    tracing::info!("configuration complete");
    Ok(())
}

fn patch_sshd() -> Result<()> {
    let input = std::fs::read_to_string("/etc/ssh/sshd_config")
        .context("failed to read sshd_config")?;
    let output = patch_sshd_config(&input);
    std::fs::write("/etc/ssh/sshd_config", &output)
        .context("failed to write sshd_config")?;
    Ok(())
}

fn write_ssm_config() -> Result<()> {
    let dir = "/etc/amazon/ssm";
    std::fs::create_dir_all(dir).context("failed to create SSM config dir")?;

    let config = serde_json::json!({
        "Profile": {
            "ShareCreds": true,
            "ShareProfile": "ssm",
            "ForceUpdateCreds": false,
            "KeyAutoRotateDays": 0
        }
    });
    std::fs::write(
        format!("{dir}/amazon-ssm-agent.json"),
        serde_json::to_string_pretty(&config)?,
    )
    .context("failed to write SSM agent config")
}

fn write_sudoers() -> Result<()> {
    std::fs::write(
        "/etc/sudoers.d/ssm-agent-users",
        "ssm-user ALL=(ALL) NOPASSWD:ALL\n",
    )
    .context("failed to write ssm-user sudoers")
}

fn create_authorized_keys_dir() -> Result<()> {
    std::fs::create_dir_all("/etc/ssh/authorized_keys.d")
        .context("failed to create authorized_keys.d")
}

fn write_marker() -> Result<()> {
    if let Some(parent) = Path::new(MARKER_FILE).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(MARKER_FILE, "configured\n")
        .context("failed to write marker file")
}

/// Patch sshd_config: filter out conflicting directives, then append ours.
///
/// sshd uses first-match semantics, so simply appending wouldn't override an
/// existing `PermitRootLogin no`. Instead we strip any existing instances of
/// the directives we care about, then append our block at the end. The marker
/// comment is also stripped to ensure idempotent re-application.
pub fn patch_sshd_config(input: &str) -> String {
    let filtered: Vec<&str> = input
        .lines()
        .filter(|l| {
            let trimmed = l.trim_start();
            if trimmed == "# baseline-ssh configuration" {
                return false;
            }
            if trimmed.starts_with('#') {
                return true;
            }
            !trimmed.starts_with("PermitRootLogin")
                && !trimmed.starts_with("AuthorizedKeysFile")
                && !trimmed.starts_with("ClientAliveInterval")
                && !trimmed.starts_with("PasswordAuthentication")
        })
        .collect();

    let mut result = filtered.join("\n");
    let trimmed = result.trim_end();
    result.truncate(trimmed.len());
    result.push_str("\n\n# baseline-ssh configuration\n");
    result.push_str("PermitRootLogin yes\n");
    result.push_str("AuthorizedKeysFile /etc/ssh/authorized_keys\n");
    result.push_str("ClientAliveInterval 15\n");
    result.push_str("PasswordAuthentication no\n");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_replaces_existing_directives() {
        let input = "\
# Default sshd_config
Port 22
PermitRootLogin no
AuthorizedKeysFile .ssh/authorized_keys
ClientAliveInterval 0
PasswordAuthentication yes
UsePAM yes";

        let result = patch_sshd_config(input);

        assert!(!result.contains("PermitRootLogin no"));
        assert!(!result.contains("AuthorizedKeysFile .ssh/authorized_keys"));
        assert!(!result.contains("ClientAliveInterval 0"));
        assert!(!result.contains("PasswordAuthentication yes"));

        assert!(result.contains("PermitRootLogin yes"));
        assert!(result.contains("AuthorizedKeysFile /etc/ssh/authorized_keys"));
        assert!(result.contains("ClientAliveInterval 15"));
        assert!(result.contains("PasswordAuthentication no"));

        assert!(result.contains("Port 22"));
        assert!(result.contains("UsePAM yes"));
    }

    #[test]
    fn patch_preserves_comments() {
        let input = "\
# PermitRootLogin no
#AuthorizedKeysFile .ssh/authorized_keys
PermitRootLogin no";

        let result = patch_sshd_config(input);
        assert!(result.contains("# PermitRootLogin no"));
        assert!(result.contains("#AuthorizedKeysFile .ssh/authorized_keys"));
        assert!(!result.contains("\nPermitRootLogin no"));
        assert!(result.contains("PermitRootLogin yes"));
    }

    #[test]
    fn patch_idempotent() {
        let input = "\
Port 22
PermitRootLogin no";

        let first = patch_sshd_config(input);
        let second = patch_sshd_config(&first);
        assert_eq!(first, second);
    }

    #[test]
    fn patch_handles_empty_config() {
        let result = patch_sshd_config("");
        assert!(result.contains("PermitRootLogin yes"));
        assert!(result.contains("AuthorizedKeysFile /etc/ssh/authorized_keys"));
        assert!(result.contains("ClientAliveInterval 15"));
        assert!(result.contains("PasswordAuthentication no"));
    }
}
