//! Environment variable persistence for SSH sessions.
//!
//! SageMaker containers set env vars (like `SM_CHANNEL_*`, Conda paths) that
//! are visible to the entrypoint but not to SSH sessions. We snapshot the
//! environment to `/etc/environment` so that PAM populates SSH shells with the
//! same variables. The blocklist matches the original `sm-save-env` script to
//! avoid overriding standard shell vars like `HOME` or `PWD`.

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
/// Sets START_SSH=false before saving to prevent re-entry on SSH login.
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
///
/// Values are double-quoted with newlines, carriage returns, and both quote
/// characters stripped. pam_env strips one matching outer pair of `'..'` or
/// `".."` but does not evaluate shell escapes, so any embedded quote in the
/// value either truncates early (when PAM finds the matching outer quote) or
/// leaves a literal escape sequence visible in the SSH session. The expected
/// contents (AWS credentials, CodeArtifact tokens, API keys) do not contain
/// quote characters; stripping is defensive.
pub fn save_environment(path: &str) -> anyhow::Result<()> {
    // SAFETY: This runs early in daemon startup, single-threaded, before any
    // SSH sessions. The tokio runtime is new_current_thread() with no other tasks.
    unsafe { std::env::set_var("START_SSH", "false") };

    let mut output = Vec::new();

    for (key, value) in std::env::vars() {
        if BLOCKLIST.contains(&key.as_str()) {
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
            .chars()
            .filter(|c| !matches!(c, '\n' | '\r' | '"' | '\''))
            .collect();
        writeln!(output, "{key}=\"{sanitized}\"")?;
    }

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
        file.write_all(&output)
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
    fn quote_chars_stripped_from_value() {
        let value = r#"it's a "test""#;
        let sanitized: String = value
            .chars()
            .filter(|c| !matches!(c, '\n' | '\r' | '"' | '\''))
            .collect();
        assert_eq!(sanitized, "its a test");
    }

    #[test]
    fn newlines_stripped_from_values() {
        let value = "line1\nBAR=injected";
        let sanitized: String = value
            .chars()
            .filter(|c| !matches!(c, '\n' | '\r' | '"' | '\''))
            .collect();
        assert_eq!(sanitized, "line1BAR=injected");
        assert!(!sanitized.contains('\n'));
    }

    #[test]
    fn save_to_tempfile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        // SAFETY: Test runs single-threaded, isolated env var name.
        unsafe { std::env::set_var("BASELINE_SSH_TEST_VAR", "hello") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"BASELINE_SSH_TEST_VAR="hello""#));
        assert!(content.contains(r#"START_SSH="false""#));
        for line in content.lines() {
            assert!(!line.starts_with("HOME="), "HOME should be blocked");
            assert!(!line.starts_with("PWD="), "PWD should be blocked");
        }

        // Verify file permissions are 0600
        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o600, "must be root-only readable");

        // SAFETY: Test cleanup, single-threaded.
        unsafe { std::env::remove_var("BASELINE_SSH_TEST_VAR") };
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
    fn save_strips_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_NEWLINE_TEST", "line1\nline2") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"BASELINE_SSH_NEWLINE_TEST="line1line2""#));

        unsafe { std::env::remove_var("BASELINE_SSH_NEWLINE_TEST") };
    }

    #[test]
    fn save_strips_carriage_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_CR_TEST", "line1\rline2") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"BASELINE_SSH_CR_TEST="line1line2""#));

        unsafe { std::env::remove_var("BASELINE_SSH_CR_TEST") };
    }

    #[test]
    fn save_handles_equals_in_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_EQ_TEST", "key=value=more") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"BASELINE_SSH_EQ_TEST="key=value=more""#));

        unsafe { std::env::remove_var("BASELINE_SSH_EQ_TEST") };
    }

    #[test]
    fn save_handles_empty_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_EMPTY_TEST", "") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"BASELINE_SSH_EMPTY_TEST="""#));

        unsafe { std::env::remove_var("BASELINE_SSH_EMPTY_TEST") };
    }

    /// pam_env strips one matching outer pair of `'..'` or `".."` but does
    /// not evaluate shell-style `'\''` escapes, so an apostrophe embedded in
    /// a value would either truncate the value or leave the literal escape
    /// sequence visible in the SSH session. Stripping both quote characters
    /// and wrapping in double quotes produces a value pam_env can strip
    /// cleanly.
    #[test]
    fn save_strips_quote_chars_for_pam_env_safety() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_QUOTE_TEST", r#"it's a "test""#) };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        // Both quote characters are stripped from the value; the outer pair
        // is exactly one double-quote on each side so pam_env strips cleanly.
        assert!(content.contains(r#"BASELINE_SSH_QUOTE_TEST="its a test""#));
        // Defense-in-depth: the literal `'\''` shell escape must never appear,
        // since pam_env does not evaluate it.
        assert!(!content.contains(r"'\''"));

        unsafe { std::env::remove_var("BASELINE_SSH_QUOTE_TEST") };
    }

    #[test]
    fn save_overrides_start_ssh_to_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("START_SSH", "true") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(r#"START_SSH="false""#));
        assert!(!content.contains(r#"START_SSH="true""#));

        unsafe { std::env::remove_var("START_SSH") };
    }

    #[test]
    fn save_filters_bash_func_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASH_FUNC_test%%", "() { :; }") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            !content.contains("BASH_FUNC_"),
            "BASH_FUNC_ prefix should be filtered"
        );

        unsafe { std::env::remove_var("BASH_FUNC_test%%") };
    }
}
