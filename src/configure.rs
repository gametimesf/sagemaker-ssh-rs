//! SSH and SSM agent configuration.
//!
//! Patches sshd_config, writes SSM agent JSON config, creates sudoers for
//! ssm-user, and sets up the authorized_keys directory. All operations are
//! file writes — no network access, no apt-get, no package installation.
//!
//! The `authorized_keys.d/` directory is where laptop-side tooling drops SSH
//! public keys via SSM RunCommand before rebuilding `/etc/ssh/authorized_keys`
//! (the path set in sshd_config). See the README's "Connecting" section.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};

/// Idempotency marker. Matches sagemaker-ssh-helper's path so existing
/// Dockerfiles that check for this file continue to work.
const MARKER_FILE: &str = "/opt/sagemaker-ssh-helper/.ssh-configured";

/// Apply the full SSH configuration. Idempotent — skips if marker file exists.
///
/// Writes to: `/etc/ssh/sshd_config`, `/etc/amazon/ssm/amazon-ssm-agent.json`,
/// `/etc/sudoers.d/ssm-agent-users`, `/etc/ssh/authorized_keys.d/`.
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

/// Read sshd_config, apply security patches, write it back.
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

/// Write the SSM agent JSON config that enables credential sharing with SSH sessions.
fn write_ssm_agent_config() -> Result<()> {
    let dir = "/etc/amazon/ssm";
    std::fs::create_dir_all(dir).context("failed to create /etc/amazon/ssm")?;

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
        serde_json::to_string_pretty(&config).context("failed to serialize SSM agent config")?,
    )
    .context("failed to write /etc/amazon/ssm/amazon-ssm-agent.json")
}

/// Grant ssm-user passwordless sudo. Required by SSM Session Manager — the
/// agent creates sessions as ssm-user and expects sudo capability.
fn write_ssm_user_sudoers() -> Result<()> {
    write_sudoers_validated(
        "/etc/sudoers.d/ssm-agent-users",
        "ssm-user ALL=(ALL) NOPASSWD:ALL\n",
    )
}

/// Preserve AWS credential env vars through sudo so `sudo sagemaker-ssh start`
/// can reach the SageMaker container metadata endpoint.
///
/// SageMaker injects `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` into the
/// container; a lifecycle script may also derive the `_FULL_URI` form. Without
/// `env_keep`, sudo's default `env_reset` strips both, and the AWS SDK in the
/// daemon has no credentials for SSM activation.
fn write_env_keep_sudoers() -> Result<()> {
    write_sudoers_validated(
        "/etc/sudoers.d/sagemaker-ssh-env-keep",
        "Defaults env_keep += \"AWS_CONTAINER_CREDENTIALS_FULL_URI AWS_CONTAINER_CREDENTIALS_RELATIVE_URI AWS_REGION AWS_DEFAULT_REGION\"\n",
    )
}

/// Write a sudoers file atomically after validating it with `visudo -cf`.
///
/// A malformed sudoers file makes sudo refuse to run, which on SageMaker
/// containers is unrecoverable without console access. Writing to
/// `{path}.sagemaker-ssh.tmp` at mode 0440 (sudo's recommended mode), running
/// `visudo -cf` against the tempfile, and only renaming into place on success
/// means a bad configuration never touches the live path.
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

    // Force 0440 even if the tempfile pre-existed (stale from a prior crash);
    // OpenOptions::mode only applies on create.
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

/// Create the directory where laptop-side tooling deposits SSH public keys.
///
/// A key-upload RunCommand writes one file per key here and rebuilds
/// `/etc/ssh/authorized_keys` from the directory.
fn create_authorized_keys_dir() -> Result<()> {
    std::fs::create_dir_all("/etc/ssh/authorized_keys.d")
        .context("failed to create /etc/ssh/authorized_keys.d")
}

/// Write the idempotency marker so subsequent calls to `apply()` are no-ops.
fn write_marker() -> Result<()> {
    if let Some(parent) = Path::new(MARKER_FILE).parent() {
        std::fs::create_dir_all(parent).context("failed to create marker file parent directory")?;
    }
    std::fs::write(MARKER_FILE, "configured\n").context("failed to write marker file")
}

/// Transform an sshd_config string by replacing security-relevant directives.
///
/// sshd uses first-match semantics, so simply appending wouldn't override an
/// existing `PermitRootLogin no`. Instead we strip existing instances of the
/// directives we manage, then append our hardened block at the end.
///
/// Directives set:
/// - `PermitRootLogin prohibit-password` — SSM sessions arrive as root, and
///   root may authenticate by key only, even if another directive re-enables
///   password or keyboard-interactive auth
/// - `AuthorizedKeysFile /etc/ssh/authorized_keys` — centralized key management
/// - `ClientAliveInterval 15` + `ClientAliveCountMax 8` — probe every 15s, give
///   up after 8 unanswered probes (120s). These two are a pair and must be read
///   together: `ClientAliveCountMax` defaults to 3, so setting only the interval
///   silently yields a 45s tolerance.
///
///   120s is chosen to sit *above* the client's own tolerance, which is 90s
///   (a client using `ServerAliveInterval 30` x `ServerAliveCountMax 3`). The
///   client must be the side that decides a connection is dead; if sshd gives
///   up first, a brief network interruption tears down a session the client
///   would have recovered. Raising the client's tolerance requires raising
///   this to stay above it.
/// - `PasswordAuthentication no` — key-only auth, defense in depth
/// - `AuthenticationMethods publickey` — only pubkey auth can succeed, on any
///   path. A base image that ships `KbdInteractiveAuthentication yes` or the
///   legacy `ChallengeResponseAuthentication yes` would otherwise still allow
///   password auth through PAM despite `PasswordAuthentication no`. Both names
///   are stripped above; neither is re-emitted, because the post-8.7 name
///   (`KbdInteractiveAuthentication`) is a syntax error on older sshd and the
///   pre-8.7 name only marks the same option deprecated — `AuthenticationMethods`
///   covers both without a version dependency.
///
/// The marker comment (`# sagemaker-ssh configuration`) is stripped on re-apply
/// to ensure idempotency.
pub fn patch_sshd_config(input: &str) -> String {
    let filtered: Vec<&str> = input
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            // Remove our own marker comment for idempotency
            if trimmed == "# sagemaker-ssh configuration" {
                return false;
            }
            // Preserve all other comments (including commented-out directives)
            if trimmed.starts_with('#') {
                return true;
            }
            // Strip active directives we manage
            !trimmed.starts_with("PermitRootLogin")
                && !trimmed.starts_with("AuthorizedKeysFile")
                && !trimmed.starts_with("ClientAliveInterval")
                && !trimmed.starts_with("ClientAliveCountMax")
                && !trimmed.starts_with("PasswordAuthentication")
                && !trimmed.starts_with("AuthenticationMethods")
                // Keyboard-interactive under both its names; a `yes` here
                // would allow password auth through PAM.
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
        // Verify exact set — catch if someone adds/removes a directive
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
            ]
        );
    }

    /// Keyboard-interactive auth under either name would allow password auth
    /// through PAM on an image that ships it enabled; both are stripped and
    /// `AuthenticationMethods publickey` closes the path for good.
    #[test]
    fn patch_strips_keyboard_interactive_under_both_names() {
        let input = "\
UsePAM yes
KbdInteractiveAuthentication yes
ChallengeResponseAuthentication yes";
        let result = patch_sshd_config(input);
        assert!(
            !result.contains("KbdInteractiveAuthentication"),
            "kbd-interactive directive must be stripped:\n{result}"
        );
        assert!(
            !result.contains("ChallengeResponseAuthentication"),
            "legacy alias must be stripped:\n{result}"
        );
    }

    /// The server's keepalive tolerance must exceed the client's, so the
    /// client is the side that decides a connection is dead. A client using
    /// `ServerAliveInterval 30` x `ServerAliveCountMax 3` tolerates 90s of
    /// silence. If sshd gives up
    /// first, a brief network interruption kills a session the client would
    /// have recovered — which is exactly the mid-session-drop bug this pair
    /// of directives was added to fix.
    ///
    /// If the client's tolerance changes, this constant and the emitted
    /// `ClientAliveCountMax` must move with it.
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
        // "PasswordAuthentication" should be stripped but "PermitEmptyPasswords" should not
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
    fn ssm_agent_config_is_valid_json() {
        let config = serde_json::json!({
            "Profile": {
                "ShareCreds": true,
                "ShareProfile": "ssm",
                "ForceUpdateCreds": false,
                "KeyAutoRotateDays": 0
            }
        });
        let serialized = serde_json::to_string_pretty(&config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(parsed["Profile"]["ShareCreds"], true);
        assert_eq!(parsed["Profile"]["ShareProfile"], "ssm");
        assert_eq!(parsed["Profile"]["ForceUpdateCreds"], false);
        assert_eq!(parsed["Profile"]["KeyAutoRotateDays"], 0);
    }

    #[test]
    fn env_keep_sudoers_preserves_required_vars() {
        let content = "Defaults env_keep += \"AWS_CONTAINER_CREDENTIALS_FULL_URI AWS_CONTAINER_CREDENTIALS_RELATIVE_URI AWS_REGION AWS_DEFAULT_REGION\"\n";
        // Verify all four env vars are in the sudoers line
        assert!(content.contains("AWS_CONTAINER_CREDENTIALS_FULL_URI"));
        assert!(content.contains("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"));
        assert!(content.contains("AWS_REGION"));
        assert!(content.contains("AWS_DEFAULT_REGION"));
        // Verify it's a valid sudoers Defaults line
        assert!(content.starts_with("Defaults env_keep"));
        assert!(content.ends_with('\n'));
    }

    #[test]
    fn marker_file_path_is_backward_compatible() {
        // The marker path must match sagemaker-ssh-helper for existing Dockerfiles
        assert_eq!(MARKER_FILE, "/opt/sagemaker-ssh-helper/.ssh-configured");
    }

    // ---------- property tests for patch_sshd_config ----------
    //
    // The handwritten cases above pin specific shapes (existing directives,
    // comments, empty input). These properties guard the contract over an
    // arbitrary input string drawn from a permissive grammar, so an edge
    // case the human cases miss can't sneak through.

    /// Helper for proptest: return how many lines in `s` start with
    /// `directive ` (with the trailing space). Trailing space avoids false
    /// matches on prefix collisions like `PasswordAuthentication`
    /// vs. `PermitEmptyPasswords` — `starts_with("Password")` would match
    /// both. Includes only non-comment lines.
    #[cfg(test)]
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
        /// Idempotent: patching twice equals patching once. Without this
        /// the marker comment, the managed directives, or trailing newlines
        /// could accumulate on each `apply()` re-entry. Strategy generates
        /// arbitrary text; UTF-8 surrogates and embedded NULs are excluded
        /// because real sshd_config files are ASCII.
        #[test]
        fn patch_is_idempotent_for_arbitrary_input(s in r"[\PC]{0,500}") {
            let once = patch_sshd_config(&s);
            let twice = patch_sshd_config(&once);
            proptest::prop_assert_eq!(once, twice);
        }

        /// Each of the hardened directives appears exactly once after
        /// patching, regardless of how many times it appeared in the input.
        /// This is the contract the daemon depends on — sshd uses
        /// first-match semantics, so two `PermitRootLogin` lines would let
        /// a stale `no` win over the appended `yes`.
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
            ] {
                let count = count_active_directive(&result, directive);
                proptest::prop_assert_eq!(
                    count, 1,
                    "directive {} must appear exactly once, found {} in:\n{}",
                    directive, count, result,
                );
            }
            for directive in [
                "KbdInteractiveAuthentication",
                "ChallengeResponseAuthentication",
            ] {
                let count = count_active_directive(&result, directive);
                proptest::prop_assert_eq!(
                    count, 0,
                    "directive {} must be stripped, found {} in:\n{}",
                    directive, count, result,
                );
            }
        }

        /// Unrelated comments are preserved. We construct an input where a
        /// comment line is randomly placed alongside arbitrary surrounding
        /// content, and assert the comment survives — sshd_config files
        /// often contain audit-relevant comments operators rely on.
        #[test]
        fn patch_preserves_unrelated_comments(
            prefix in r"[a-zA-Z0-9 \t]{0,80}",
            comment in r"[a-zA-Z0-9 ]{1,40}",
            suffix in r"[a-zA-Z0-9 \t]{0,80}",
        ) {
            // Skip if the random comment text would collide with our marker.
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
