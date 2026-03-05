//! Environment variable persistence for SSH sessions.
//!
//! SageMaker containers set env vars (like `SM_CHANNEL_*`, Conda paths) that
//! are visible to the entrypoint but not to SSH sessions. We snapshot the
//! environment to `/etc/environment` so that PAM populates SSH shells with the
//! same variables. The blocklist matches the original `sm-save-env` script to
//! avoid overriding standard shell vars like `HOME` or `PWD`.

use std::io::Write;

/// Blocklist of env vars to exclude from /etc/environment.
/// Must match the original sm-save-env exactly.
const BLOCKLIST: &[&str] = &[
    "HOME", "USER", "MAIL", "LC_ALL", "LS_COLORS", "LANG",
    "HOSTNAME", "PWD", "TERM", "SHLVL", "LANGUAGE", "_",
];

const BLOCKLIST_PREFIX: &str = "BASH_FUNC_";

/// Save current environment to /etc/environment, matching sm-save-env behavior.
/// Sets START_SSH=false before saving to prevent re-entry on SSH login.
pub fn save_environment(path: &str) -> anyhow::Result<()> {
    // SAFETY: This runs early in daemon startup, single-threaded, before any SSH sessions.
    unsafe { std::env::set_var("START_SSH", "false") };

    let mut output = Vec::new();

    for (key, value) in std::env::vars() {
        if BLOCKLIST.contains(&key.as_str()) {
            continue;
        }
        if key.starts_with(BLOCKLIST_PREFIX) {
            continue;
        }

        // Escape single quotes in value (replace ' with '\'' )
        let escaped = value.replace('\'', "'\\''");
        writeln!(output, "{key}='{escaped}'")?;
    }

    std::fs::write(path, &output)?;
    tracing::info!("saved environment to {path}");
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

        // SAFETY: Test cleanup, single-threaded.
        unsafe { std::env::remove_var("BASELINE_SSH_TEST_VAR") };
    }
}
