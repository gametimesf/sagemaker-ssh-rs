//! The `configure` subcommand: patch `sshd_config`, write the SSM agent
//! config and two sudoers files, create `/etc/ssh/authorized_keys.d/`.
//! Local file writes only: no network, no package installation.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};

/// Written last; `apply` does nothing when it exists. The same path as
/// sagemaker-ssh-helper, so images that check for it keep working.
const MARKER_FILE: &str = "/opt/sagemaker-ssh-helper/.ssh-configured";

/// Sudoers line that keeps the credential and region variables through
/// `sudo`. Studio sets `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`; a lifecycle
/// script may set the `_FULL_URI` form. Without `env_keep`, `env_reset`
/// removes them and `sudo sagemaker-ssh start` has no AWS credentials.
const ENV_KEEP_SUDOERS: &str = "Defaults env_keep += \"AWS_CONTAINER_CREDENTIALS_FULL_URI AWS_CONTAINER_CREDENTIALS_RELATIVE_URI AWS_REGION AWS_DEFAULT_REGION\"\n";

/// Agent config. `ShareCreds` makes the agent write its role credentials
/// (the execution role, through the activation) to root's shared
/// credentials file, as profile `ssm`.
fn ssm_agent_config() -> serde_json::Value {
    serde_json::json!({
        "Profile": {
            "ShareCreds": true,
            "ShareProfile": "ssm",
            "ForceUpdateCreds": false,
            "KeyAutoRotateDays": 0
        }
    })
}

/// Run every step, then write the marker. A no-op if the marker exists.
pub fn apply() -> Result<()> {
    if Path::new(MARKER_FILE).exists() {
        tracing::info!("already configured (marker exists), skipping");
        return Ok(());
    }

    tracing::info!("configuring sshd and SSM agent");

    apply_sshd_config()?;
    write_ssm_agent_config()?;
    write_ssm_user_sudoers()?;
    write_env_keep_sudoers()?;
    create_authorized_keys_dir()?;
    write_marker()?;

    tracing::info!("configuration complete");
    Ok(())
}

fn apply_sshd_config() -> Result<()> {
    tracing::debug!("reading /etc/ssh/sshd_config");
    let input = std::fs::read_to_string("/etc/ssh/sshd_config")
        .context("failed to read /etc/ssh/sshd_config")?;
    let output = patch_sshd_config(&input);
    tracing::debug!(bytes = output.len(), "writing patched sshd_config");
    std::fs::write("/etc/ssh/sshd_config", &output)
        .context("failed to write /etc/ssh/sshd_config")?;
    Ok(())
}

fn write_ssm_agent_config() -> Result<()> {
    let dir = "/etc/amazon/ssm";
    std::fs::create_dir_all(dir).context("failed to create /etc/amazon/ssm")?;
    std::fs::write(
        format!("{dir}/amazon-ssm-agent.json"),
        serde_json::to_string_pretty(&ssm_agent_config())
            .context("failed to serialize SSM agent config")?,
    )
    .context("failed to write /etc/amazon/ssm/amazon-ssm-agent.json")
}

/// Passwordless sudo for `ssm-user`, the default account that Session
/// Manager shells run as.
fn write_ssm_user_sudoers() -> Result<()> {
    write_sudoers_validated(
        "/etc/sudoers.d/ssm-agent-users",
        "ssm-user ALL=(ALL) NOPASSWD:ALL\n",
    )
}

fn write_env_keep_sudoers() -> Result<()> {
    write_sudoers_validated("/etc/sudoers.d/sagemaker-ssh-env-keep", ENV_KEEP_SUDOERS)
}

/// Install a sudoers file only if `visudo -cf` accepts it.
///
/// One invalid file under `/etc/sudoers.d` can make every `sudo` fail, and
/// a Studio container has no console to repair it from. The content goes to
/// a tempfile at 0440, `visudo` checks the tempfile, and `rename` (atomic
/// on one filesystem) puts it in place.
///
/// `#includedir` skips file names that contain a `.`, so `path` must have
/// none, and sudo ignores the `.tmp` file while it exists.
fn write_sudoers_validated(path: &str, content: &str) -> Result<()> {
    let tmp_path = format!("{path}.sagemaker-ssh.tmp");
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o440)
            .open(&tmp_path)
            .context(format!("failed to open {tmp_path} for writing"))?;
        file.write_all(content.as_bytes())
            .context(format!("failed to write {tmp_path}"))?;
        file.sync_all()
            .context(format!("failed to fsync {tmp_path}"))?;
    }

    // `mode` applies only when `open` creates the file; a tempfile left by
    // a crash keeps its old mode.
    std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o440))
        .context(format!("failed to chmod 0440 on {tmp_path}"))?;

    let status = std::process::Command::new("visudo")
        .args(["-cf", &tmp_path])
        .status()
        .context("failed to execute visudo; is the `sudo` package installed?")?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        anyhow::bail!(
            "visudo -cf rejected {path} (exit {:?}); refusing to install a malformed sudoers file",
            status.code(),
        );
    }

    std::fs::rename(&tmp_path, path).context(format!("failed to rename {tmp_path} to {path}"))
}

/// One file per public key goes here; the key-upload command concatenates
/// them into `/etc/ssh/authorized_keys`, the file `sshd` reads.
fn create_authorized_keys_dir() -> Result<()> {
    std::fs::create_dir_all("/etc/ssh/authorized_keys.d")
        .context("failed to create /etc/ssh/authorized_keys.d")
}

fn write_marker() -> Result<()> {
    if let Some(parent) = Path::new(MARKER_FILE).parent() {
        std::fs::create_dir_all(parent).context("failed to create marker file parent directory")?;
    }
    std::fs::write(MARKER_FILE, "configured\n").context("failed to write marker file")
}

/// Remove every active line for the directives below, then append them.
///
/// For most keywords `sshd` uses the first value it reads, so appending
/// alone would not override an earlier `PermitRootLogin no`. Removing our
/// own marker comment too makes the function idempotent.
///
/// - `PermitRootLogin prohibit-password`: developers log in as root
///   through the SSM tunnel; root may not log in with a password.
/// - `AuthorizedKeysFile /etc/ssh/authorized_keys`: one root-owned key file.
/// - `ClientAliveInterval 15`, `ClientAliveCountMax 8`: a probe after each
///   15 s with no data from the client, and a disconnect after 8 unanswered
///   probes (about 120 s of silence). Set as a pair: the count
///   defaults to 3, so the interval alone gives 45 s. 120 s must stay above
///   the client's tolerance (`ServerAliveInterval 30` x `ServerAliveCountMax
///   3` = 90 s), so the client is the side that decides a connection is
///   dead; otherwise a short network interruption ends a session the client
///   would keep.
/// - `PasswordAuthentication no`.
/// - `AuthenticationMethods publickey`: only public-key auth can succeed,
///   which also blocks password auth through PAM keyboard-interactive.
/// - `KbdInteractiveAuthentication no`, `ChallengeResponseAuthentication no`:
///   the same path closed a second time. Before OpenSSH 8.7 these are
///   separate settings and the second defaults to `yes`; from 8.7 it is a
///   deprecated alias. sshd 7.6 and later accepts both.
pub fn patch_sshd_config(input: &str) -> String {
    let filtered: Vec<&str> = input
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            if trimmed == "# sagemaker-ssh configuration" {
                return false;
            }
            if trimmed.starts_with('#') {
                return true;
            }
            !trimmed.starts_with("PermitRootLogin")
                && !trimmed.starts_with("AuthorizedKeysFile")
                && !trimmed.starts_with("ClientAliveInterval")
                && !trimmed.starts_with("ClientAliveCountMax")
                && !trimmed.starts_with("PasswordAuthentication")
                && !trimmed.starts_with("AuthenticationMethods")
                && !trimmed.starts_with("KbdInteractiveAuthentication")
                && !trimmed.starts_with("ChallengeResponseAuthentication")
        })
        .collect();

    let mut result = filtered.join("\n");
    let trimmed = result.trim_end();
    result.truncate(trimmed.len());
    result.push_str("\n\n# sagemaker-ssh configuration\n");
    result.push_str("PermitRootLogin prohibit-password\n");
    result.push_str("AuthorizedKeysFile /etc/ssh/authorized_keys\n");
    result.push_str("ClientAliveInterval 15\n");
    result.push_str("ClientAliveCountMax 8\n");
    result.push_str("PasswordAuthentication no\n");
    result.push_str("AuthenticationMethods publickey\n");
    result.push_str("KbdInteractiveAuthentication no\n");
    result.push_str("ChallengeResponseAuthentication no\n");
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
ClientAliveCountMax 1
PasswordAuthentication yes
KbdInteractiveAuthentication yes
ChallengeResponseAuthentication yes
AuthenticationMethods password
UsePAM yes";

        let result = patch_sshd_config(input);

        assert!(!result.contains("PermitRootLogin no"));
        assert!(!result.contains("AuthorizedKeysFile .ssh/authorized_keys"));
        assert!(!result.contains("ClientAliveInterval 0"));
        assert!(!result.contains("ClientAliveCountMax 1"));
        assert!(!result.contains("PasswordAuthentication yes"));
        assert!(!result.contains("KbdInteractiveAuthentication yes"));
        assert!(!result.contains("ChallengeResponseAuthentication yes"));
        assert!(!result.contains("AuthenticationMethods password"));

        assert!(result.contains("PermitRootLogin prohibit-password"));
        assert!(result.contains("AuthorizedKeysFile /etc/ssh/authorized_keys"));
        assert!(result.contains("ClientAliveInterval 15"));
        assert!(result.contains("ClientAliveCountMax 8"));
        assert!(result.contains("PasswordAuthentication no"));
        assert!(result.contains("AuthenticationMethods publickey"));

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
        assert!(result.contains("PermitRootLogin prohibit-password"));
    }

    #[test]
    fn patch_is_idempotent() {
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
        assert!(result.contains("PermitRootLogin prohibit-password"));
        assert!(result.contains("AuthorizedKeysFile /etc/ssh/authorized_keys"));
        assert!(result.contains("ClientAliveInterval 15"));
        assert!(result.contains("ClientAliveCountMax 8"));
        assert!(result.contains("PasswordAuthentication no"));
        assert!(result.contains("AuthenticationMethods publickey"));
    }

    #[test]
    fn patch_includes_all_hardened_directives() {
        let result = patch_sshd_config("");
        let lines: Vec<&str> = result.lines().collect();
        let directives: Vec<&str> = lines
            .iter()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .copied()
            .collect();
        assert_eq!(
            directives,
            vec![
                "PermitRootLogin prohibit-password",
                "AuthorizedKeysFile /etc/ssh/authorized_keys",
                "ClientAliveInterval 15",
                "ClientAliveCountMax 8",
                "PasswordAuthentication no",
                "AuthenticationMethods publickey",
                "KbdInteractiveAuthentication no",
                "ChallengeResponseAuthentication no",
            ]
        );
    }

    #[test]
    fn patch_disables_keyboard_interactive_under_both_names() {
        let input = "\
UsePAM yes
KbdInteractiveAuthentication yes
ChallengeResponseAuthentication yes";
        let result = patch_sshd_config(input);
        assert!(
            !result.contains("KbdInteractiveAuthentication yes"),
            "kbd-interactive must not stay enabled:\n{result}"
        );
        assert!(
            !result.contains("ChallengeResponseAuthentication yes"),
            "legacy alias must not stay enabled:\n{result}"
        );
        assert!(result.contains("KbdInteractiveAuthentication no"));
        assert!(result.contains("ChallengeResponseAuthentication no"));
    }

    /// See `patch_sshd_config`. If the client's tolerance changes, change
    /// `CLIENT_TOLERANCE_SECS` and the emitted directives with it.
    #[test]
    fn server_keepalive_tolerance_exceeds_client_tolerance() {
        const CLIENT_TOLERANCE_SECS: u32 = 90;

        let result = patch_sshd_config("");

        let value_of = |directive: &str| -> u32 {
            result
                .lines()
                .find_map(|l| l.strip_prefix(directive))
                .unwrap_or_else(|| panic!("{directive} not emitted"))
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("{directive} value is not a number"))
        };

        let interval = value_of("ClientAliveInterval ");
        let count_max = value_of("ClientAliveCountMax ");
        let server_tolerance = interval * count_max;

        assert!(
            server_tolerance > CLIENT_TOLERANCE_SECS,
            "server tolerance {server_tolerance}s ({interval} x {count_max}) must exceed \
             the client's {CLIENT_TOLERANCE_SECS}s, otherwise sshd tears down sessions \
             the client would have survived",
        );
    }

    #[test]
    fn patch_does_not_strip_unrelated_password_directives() {
        let input = "PermitEmptyPasswords no\nPasswordAuthentication yes";
        let result = patch_sshd_config(input);
        assert!(
            result.contains("PermitEmptyPasswords no"),
            "unrelated directive should be preserved"
        );
        assert!(
            !result.contains("PasswordAuthentication yes"),
            "managed directive should be replaced"
        );
    }

    #[test]
    fn ssm_agent_config_shares_credentials() {
        let serialized = serde_json::to_string_pretty(&ssm_agent_config()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(parsed["Profile"]["ShareCreds"], true);
        assert_eq!(parsed["Profile"]["ShareProfile"], "ssm");
        assert_eq!(parsed["Profile"]["ForceUpdateCreds"], false);
        assert_eq!(parsed["Profile"]["KeyAutoRotateDays"], 0);
    }

    #[test]
    fn env_keep_sudoers_preserves_required_vars() {
        let content = ENV_KEEP_SUDOERS;
        assert!(content.contains("AWS_CONTAINER_CREDENTIALS_FULL_URI"));
        assert!(content.contains("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"));
        assert!(content.contains("AWS_REGION"));
        assert!(content.contains("AWS_DEFAULT_REGION"));
        assert!(content.starts_with("Defaults env_keep"));
        assert!(content.ends_with('\n'));
    }

    #[test]
    fn marker_file_path_is_backward_compatible() {
        assert_eq!(MARKER_FILE, "/opt/sagemaker-ssh-helper/.ssh-configured");
    }

    /// Active (non-comment) lines that start with `directive` and a space.
    /// The space keeps `PermitRootLogin` from matching `PermitRootLoginX`.
    fn count_active_directive(haystack: &str, directive: &str) -> usize {
        haystack
            .lines()
            .filter(|line| {
                let trimmed = line.trim_start();
                !trimmed.starts_with('#') && trimmed.starts_with(&format!("{directive} "))
            })
            .count()
    }

    proptest::proptest! {
        // `[\PC]` excludes control characters, newline included, so each
        // generated input is a single line.
        #[test]
        fn patch_is_idempotent_for_arbitrary_input(s in r"[\PC]{0,500}") {
            let once = patch_sshd_config(&s);
            let twice = patch_sshd_config(&once);
            proptest::prop_assert_eq!(once, twice);
        }

        /// With two `PermitRootLogin` lines, sshd would use the first,
        /// which could be a stale `no` instead of `prohibit-password`.
        #[test]
        fn patch_emits_each_managed_directive_exactly_once(s in r"[\PC]{0,500}") {
            let result = patch_sshd_config(&s);
            for directive in [
                "PermitRootLogin",
                "AuthorizedKeysFile",
                "ClientAliveInterval",
                "ClientAliveCountMax",
                "PasswordAuthentication",
                "AuthenticationMethods",
                "KbdInteractiveAuthentication",
                "ChallengeResponseAuthentication",
            ] {
                let count = count_active_directive(&result, directive);
                proptest::prop_assert_eq!(
                    count, 1,
                    "directive {} must appear exactly once, found {} in:\n{}",
                    directive, count, result,
                );
            }
        }

        #[test]
        fn patch_preserves_unrelated_comments(
            prefix in r"[a-zA-Z0-9 \t]{0,80}",
            comment in r"[a-zA-Z0-9 ]{1,40}",
            suffix in r"[a-zA-Z0-9 \t]{0,80}",
        ) {
            proptest::prop_assume!(comment.trim() != "sagemaker-ssh configuration");
            let comment_line = format!("# {}", comment.trim());
            let input = format!("{prefix}\n{comment_line}\n{suffix}");
            let result = patch_sshd_config(&input);
            proptest::prop_assert!(
                result.contains(&comment_line),
                "comment {:?} must be preserved in:\n{}",
                comment_line, result,
            );
        }
    }
}
