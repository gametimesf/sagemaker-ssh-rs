//! Environment variable persistence for SSH sessions.
//!
//! SageMaker containers set env vars (like `SM_CHANNEL_*`, Conda paths) that
//! are visible to the entrypoint but not to SSH sessions. We snapshot the
//! environment to `/etc/environment` so that PAM populates SSH shells with the
//! same variables. The blocklist matches the original `sm-save-env` script to
//! avoid overriding standard shell vars like `HOME` or `PWD`.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::Context;

/// Blocklist of env vars to exclude from /etc/environment.
/// Must match the original sm-save-env exactly.
const BLOCKLIST: &[&str] = &[
    "HOME", "USER", "MAIL", "LC_ALL", "LS_COLORS", "LANG",
    "HOSTNAME", "PWD", "TERM", "SHLVL", "LANGUAGE", "_",
];

const BLOCKLIST_PREFIX: &str = "BASH_FUNC_";

/// Save current environment to /etc/environment, matching sm-save-env behavior.
/// Sets START_SSH=false before saving to prevent re-entry on SSH login.
///
/// File is written with mode 0600 (root-only) because the environment contains
/// secrets like API keys and CodeArtifact tokens. PAM's pam_env runs as root
/// when loading /etc/environment for new sessions, so 0600 is sufficient.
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

        // Strip newlines to prevent /etc/environment format corruption.
        // A value containing \n would break the line-oriented format and could
        // allow injection of arbitrary variables into SSH sessions.
        let sanitized = value.replace(['\n', '\r'], "");
        // Escape single quotes in value (replace ' with '\'' )
        let escaped = sanitized.replace('\'', "'\\''");
        writeln!(output, "{key}='{escaped}'")?;
    }

    // Write with restricted permissions (0600) — /etc/environment contains
    // secrets (API keys, tokens) and must not be world-readable.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .context(format!("failed to open {path} for writing"))?;
    file.write_all(&output)
        .context(format!("failed to write environment to {path}"))?;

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
    fn single_quote_escaping() {
        let value = "it's a test";
        let escaped = value.replace('\'', "'\\''");
        assert_eq!(escaped, "it'\\''s a test");
    }

    #[test]
    fn newlines_stripped_from_values() {
        let value = "line1\nBAR='injected'";
        let sanitized = value.replace(['\n', '\r'], "");
        assert_eq!(sanitized, "line1BAR='injected'");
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
        assert!(content.contains("BASELINE_SSH_TEST_VAR='hello'"));
        assert!(content.contains("START_SSH='false'"));
        for line in content.lines() {
            assert!(!line.starts_with("HOME="), "HOME should be blocked");
            assert!(!line.starts_with("PWD="), "PWD should be blocked");
        }

        // Verify file permissions are 0600
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o600, "must be root-only readable");

        // SAFETY: Test cleanup, single-threaded.
        unsafe { std::env::remove_var("BASELINE_SSH_TEST_VAR") };
    }

    #[test]
    fn save_strips_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_NEWLINE_TEST", "line1\nline2") };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("BASELINE_SSH_NEWLINE_TEST='line1line2'"));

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
        assert!(content.contains("BASELINE_SSH_CR_TEST='line1line2'"));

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
        assert!(content.contains("BASELINE_SSH_EQ_TEST='key=value=more'"));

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
        assert!(content.contains("BASELINE_SSH_EMPTY_TEST=''"));

        unsafe { std::env::remove_var("BASELINE_SSH_EMPTY_TEST") };
    }

    #[test]
    fn save_handles_mixed_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

        unsafe { std::env::set_var("BASELINE_SSH_QUOTE_TEST", r#"it's a "test""#) };
        save_environment(path_str).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        // Double quotes pass through, single quotes escaped as '\''
        assert!(content.contains(r#"BASELINE_SSH_QUOTE_TEST='it'\''s a "test"'"#));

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
        assert!(content.contains("START_SSH='false'"));
        assert!(!content.contains("START_SSH='true'"));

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
        assert!(!content.contains("BASH_FUNC_"), "BASH_FUNC_ prefix should be filtered");

        unsafe { std::env::remove_var("BASH_FUNC_test%%") };
    }
}
