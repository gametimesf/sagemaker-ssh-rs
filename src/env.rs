//! Environment variable persistence for SSH sessions.
//!
//! SageMaker containers set env vars (like `SM_CHANNEL_*`, Conda paths) that
//! are visible to the entrypoint but not to SSH sessions. We snapshot the
//! environment to `/etc/environment` so that PAM populates SSH shells with the
//! same variables. The blocklist matches the original `sm-save-env` script to
//! avoid overriding standard shell vars like `HOME` or `PWD`.

use std::fmt::Write as _;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::Context;

/// Blocklist of env vars to exclude from /etc/environment.
/// Must match the original sm-save-env exactly.
const BLOCKLIST: &[&str] = &[
    "HOME",
    "USER",
    "MAIL",
    "LC_ALL",
    "LS_COLORS",
    "LANG",
    "HOSTNAME",
    "PWD",
    "TERM",
    "SHLVL",
    "LANGUAGE",
    "_",
];

const BLOCKLIST_PREFIX: &str = "BASH_FUNC_";

/// Save current environment to /etc/environment, matching sm-save-env behavior.
/// The snapshot always contains `START_SSH="false"` to prevent re-entry on SSH
/// login; see [`render_environment`].
///
/// File is written with mode 0600 (root-only) because the environment contains
/// secrets like API keys and CodeArtifact tokens. PAM's pam_env runs as root
/// when loading /etc/environment for new sessions, so 0600 is sufficient.
///
/// Uses atomic tempfile+rename because `OpenOptions::mode(0o600)` only applies
/// when `O_CREAT` creates a fresh inode. On stock Ubuntu `/etc/environment`
/// already exists at 0644, and truncating into it leaves the old mode intact,
/// which would expose AWS credentials and API tokens to non-root users.
/// Writing to a sibling tempfile, forcing the mode, and renaming into place
/// guarantees the final inode is 0600 regardless of what was there before.
pub fn save_environment(path: &str) -> anyhow::Result<()> {
    let output = render_environment(std::env::vars());

    // Atomic tempfile + rename to force 0600 even when the target pre-exists
    // at a weaker mode (see doc comment above).
    let tmp_path = format!("{path}.baseline-ssh.tmp");
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .context(format!("failed to open {tmp_path} for writing"))?;
        file.write_all(output.as_bytes())
            .context(format!("failed to write environment to {tmp_path}"))?;
        file.sync_all()
            .context(format!("failed to fsync {tmp_path}"))?;
    }

    // Force 0600 even if the tempfile pre-existed from a prior crashed run;
    // OpenOptions::mode is only honored on create.
    std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
        .context(format!("failed to chmod 0600 on {tmp_path}"))?;

    std::fs::rename(&tmp_path, path).context(format!("failed to rename {tmp_path} to {path}"))?;

    tracing::info!("saved environment to {path} (mode 0600)");
    Ok(())
}

/// Render env pairs into pam_env's `KEY="value"` format.
///
/// Always emits `START_SSH="false"` (and drops any incoming `START_SSH`) so
/// SSH logins do not re-launch the daemon. Writing the override directly into
/// the snapshot, rather than mutating the process environment first, keeps
/// this function pure; `std::env::set_var` is unsafe in edition 2024 because
/// it races concurrent `getenv` calls in multithreaded processes. Children
/// that parent user sessions get the same override through their inherited
/// environment via `Command::env` at the spawn sites (`agent_command` in
/// agent.rs, `start_command` in sshd.rs).
///
/// Values are double-quoted with newlines, carriage returns, and both quote
/// characters stripped. pam_env strips one matching outer pair of `'..'` or
/// `".."` but does not evaluate shell escapes, so any embedded quote in the
/// value either truncates early (when PAM finds the matching outer quote) or
/// leaves a literal escape sequence visible in the SSH session. The expected
/// contents (AWS credentials, CodeArtifact tokens, API keys) do not contain
/// quote characters; stripping is defensive.
fn render_environment<K: AsRef<str>, V: AsRef<str>>(
    vars: impl IntoIterator<Item = (K, V)>,
) -> String {
    let mut output = String::from("START_SSH=\"false\"\n");

    for (key, value) in vars {
        let key = key.as_ref();
        if key == "START_SSH" || BLOCKLIST.contains(&key) {
            continue;
        }
        if key.starts_with(BLOCKLIST_PREFIX) {
            continue;
        }

        // Strip newlines (format corruption / injection), carriage returns
        // (Windows line endings in JSON values), and both quote characters.
        // pam_env does not evaluate shell escapes, so an embedded quote
        // either truncates the value early (when pam_env finds its matching
        // outer quote) or leaves the escape sequence visible in the SSH
        // session.
        let sanitized: String = value
            .as_ref()
            .chars()
            .filter(|c| !matches!(c, '\n' | '\r' | '"' | '\''))
            .collect();
        writeln!(output, "{key}=\"{sanitized}\"").expect("writing to a String cannot fail");
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocklist_matches_original() {
        // Verify the blocklist contains all vars from sm-save-env
        assert!(BLOCKLIST.contains(&"HOME"));
        assert!(BLOCKLIST.contains(&"USER"));
        assert!(BLOCKLIST.contains(&"MAIL"));
        assert!(BLOCKLIST.contains(&"LC_ALL"));
        assert!(BLOCKLIST.contains(&"LS_COLORS"));
        assert!(BLOCKLIST.contains(&"LANG"));
        assert!(BLOCKLIST.contains(&"HOSTNAME"));
        assert!(BLOCKLIST.contains(&"PWD"));
        assert!(BLOCKLIST.contains(&"TERM"));
        assert!(BLOCKLIST.contains(&"SHLVL"));
        assert!(BLOCKLIST.contains(&"LANGUAGE"));
        assert!(BLOCKLIST.contains(&"_"));
    }

    #[test]
    fn render_includes_var_and_blocks_shell_vars() {
        let content = render_environment([
            ("BASELINE_SSH_TEST_VAR", "hello"),
            ("HOME", "/root"),
            ("PWD", "/tmp"),
        ]);

        assert!(content.contains(r#"BASELINE_SSH_TEST_VAR="hello""#));
        assert!(content.contains(r#"START_SSH="false""#));
        for line in content.lines() {
            assert!(!line.starts_with("HOME="), "HOME should be blocked");
            assert!(!line.starts_with("PWD="), "PWD should be blocked");
        }
    }

    #[test]
    fn save_writes_snapshot_with_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"START_SSH="false""#));

        // PATH is set in every test environment and is not blocklisted, so
        // its presence proves save_environment snapshots the live process
        // environment (the std::env::vars() plumbing), not just the
        // hard-coded START_SSH line.
        assert!(
            content.lines().any(|l| l.starts_with("PATH=\"")),
            "live env vars must land in the snapshot; got:\n{content}"
        );

        // Verify file permissions are 0600
        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o600, "must be root-only readable");
    }

    /// `/etc/environment` already exists at 0644 on stock Ubuntu, and
    /// `OpenOptions::mode(0o600)` only applies on `O_CREAT`. Truncate-writing
    /// into the existing inode leaves the mode at 0644, which would expose
    /// AWS credentials and API keys to non-root users. The atomic
    /// tempfile+rename path must force 0600 even when the target pre-exists.
    #[test]
    fn save_forces_0600_when_target_preexists_at_0644() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        // Simulate stock Ubuntu /etc/environment at 0644
        std::fs::write(&path, "PRE_EXISTING=1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644,
        );

        save_environment(path_str).unwrap();

        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(
            perms.mode() & 0o777,
            0o600,
            "must force 0600 even when target pre-existed at 0644",
        );
    }

    #[test]
    fn save_removes_tempfile_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();
        save_environment(path_str).unwrap();
        let tmp = dir.path().join("environment.baseline-ssh.tmp");
        assert!(!tmp.exists(), "tempfile should have been renamed away");
    }

    #[test]
    fn render_strips_newlines() {
        let content = render_environment([("NEWLINE_TEST", "line1\nline2")]);
        assert!(content.contains(r#"NEWLINE_TEST="line1line2""#));
    }

    /// A newline in a value would let one variable inject a second
    /// `KEY=value` line into /etc/environment; stripping collapses the value
    /// onto a single line instead.
    #[test]
    fn render_prevents_line_injection() {
        let content = render_environment([("INJECT_TEST", "line1\nBAR=injected")]);
        assert!(content.contains(r#"INJECT_TEST="line1BAR=injected""#));
        assert!(!content.lines().any(|l| l.starts_with("BAR=")));
    }

    #[test]
    fn render_strips_carriage_returns() {
        let content = render_environment([("CR_TEST", "line1\rline2")]);
        assert!(content.contains(r#"CR_TEST="line1line2""#));
    }

    #[test]
    fn render_handles_equals_in_values() {
        let content = render_environment([("EQ_TEST", "key=value=more")]);
        assert!(content.contains(r#"EQ_TEST="key=value=more""#));
    }

    #[test]
    fn render_handles_empty_value() {
        let content = render_environment([("EMPTY_TEST", "")]);
        assert!(content.contains(r#"EMPTY_TEST="""#));
    }

    /// pam_env strips one matching outer pair of `'..'` or `".."` but does
    /// not evaluate shell-style `'\''` escapes, so an apostrophe embedded in
    /// a value would either truncate the value or leave the literal escape
    /// sequence visible in the SSH session. Stripping both quote characters
    /// and wrapping in double quotes produces a value pam_env can strip
    /// cleanly.
    #[test]
    fn render_strips_quote_chars_for_pam_env_safety() {
        let content = render_environment([("QUOTE_TEST", r#"it's a "test""#)]);
        // Both quote characters are stripped from the value; the outer pair
        // is exactly one double-quote on each side so pam_env strips cleanly.
        assert!(content.contains(r#"QUOTE_TEST="its a test""#));
        // Defense-in-depth: the literal `'\''` shell escape must never appear,
        // since pam_env does not evaluate it.
        assert!(!content.contains(r"'\''"));
    }

    #[test]
    fn render_overrides_start_ssh_to_false() {
        let content = render_environment([("START_SSH", "true")]);
        assert!(content.contains(r#"START_SSH="false""#));
        assert!(!content.contains(r#"START_SSH="true""#));
    }

    #[test]
    fn render_filters_bash_func_prefix() {
        let content = render_environment([("BASH_FUNC_test%%", "() { :; }")]);
        assert!(
            !content.contains("BASH_FUNC_"),
            "BASH_FUNC_ prefix should be filtered"
        );
    }
}
