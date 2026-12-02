//! Copy the daemon's environment to `/etc/environment`, which `pam_env`
//! reads for each SSH session, so that sessions see the variables the
//! container started with.

use std::fmt::Write as _;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::Context;

/// Variables not copied, because each session sets its own value. The same
/// list as sagemaker-ssh-helper's `sm-save-env`.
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

/// Write the process environment to `path` at mode 0600.
///
/// 0600 because the environment holds credentials and tokens; `pam_env`
/// runs as root, so it can still read the file.
///
/// Written to a tempfile, then renamed over `path`. The mode given to `open`
/// applies only when it creates the file, and stock Ubuntu ships
/// `/etc/environment` at 0644: writing into that file would keep 0644. The
/// rename replaces the inode, so the result is 0600 whatever was there.
pub fn save_environment(path: &str) -> anyhow::Result<()> {
    let output = render_environment(std::env::vars());

    let tmp_path = format!("{path}.sagemaker-ssh.tmp");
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

    // A tempfile left by a crash keeps its old mode; see above.
    std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
        .context(format!("failed to chmod 0600 on {tmp_path}"))?;

    std::fs::rename(&tmp_path, path).context(format!("failed to rename {tmp_path} to {path}"))?;

    tracing::info!(path, mode = "0600", "saved environment");
    Ok(())
}

/// Format variables as `pam_env` lines: `KEY="value"`.
///
/// The first line is always `START_SSH="false"`, and an incoming
/// `START_SSH` is dropped, so an SSH login cannot start a second daemon.
/// The value is set here, not with `std::env::set_var`, which is `unsafe`
/// in edition 2024 because it races `getenv` on other threads. SSM
/// sessions get the same value from the agent's environment
/// (`daemon::agent_command`).
///
/// Newlines, carriage returns, and both quote characters are removed from
/// values. A newline would start a new `KEY=value` line. `pam_env` strips
/// quote characters, inner ones included, and does not process backslash
/// escapes, so a quote in a value cannot reach the session as written.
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
            ("SAGEMAKER_SSH_TEST_VAR", "hello"),
            ("HOME", "/root"),
            ("PWD", "/tmp"),
        ]);

        assert!(content.contains(r#"SAGEMAKER_SSH_TEST_VAR="hello""#));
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

        // PATH is always set and not blocklisted: proof that the live
        // environment was copied, not only the START_SSH line.
        assert!(
            content.lines().any(|l| l.starts_with("PATH=\"")),
            "live env vars must land in the snapshot; got:\n{content}"
        );

        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(perms.mode() & 0o777, 0o600, "must be root-only readable");
    }

    /// The stock Ubuntu case from `save_environment`'s doc.
    #[test]
    fn save_forces_0600_when_target_preexists_at_0644() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment");
        let path_str = path.to_str().unwrap();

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
        let tmp = dir.path().join("environment.sagemaker-ssh.tmp");
        assert!(!tmp.exists(), "tempfile should have been renamed away");
    }

    #[test]
    fn render_strips_newlines() {
        let content = render_environment([("NEWLINE_TEST", "line1\nline2")]);
        assert!(content.contains(r#"NEWLINE_TEST="line1line2""#));
    }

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

    #[test]
    fn render_strips_quote_chars_for_pam_env_safety() {
        let content = render_environment([("QUOTE_TEST", r#"it's a "test""#)]);
        assert!(content.contains(r#"QUOTE_TEST="its a test""#));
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
