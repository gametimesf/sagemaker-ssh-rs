//! The owner file: the value of the `SSHOwner` tag when `start` gets no
//! `--owner`.
//!
//! `set-owner` writes it as `sagemaker-user`; `start` reads it as root. It
//! lives in the home volume, so it survives app restarts, and the first
//! value written stays when the lifecycle script runs again.

use std::fs::OpenOptions;
use std::io::Write;

use anyhow::{Context, Result};

/// sagemaker-ssh-helper's `~/.sm-ssh-owner` for `sagemaker-user`.
pub const OWNER_FILE: &str = "/home/sagemaker-user/.sm-ssh-owner";

/// Write `user_id` to `path` unless the file exists. `create_new` is
/// `O_CREAT | O_EXCL`, so of several concurrent callers exactly one creates
/// the file. The create and the write are separate steps: a crash between
/// them leaves an empty file that `set` does not repair, and `start` then
/// rejects it. `--owner` avoids the file entirely.
pub fn set(path: &str, user_id: &str) -> Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(user_id.as_bytes())?;
            tracing::info!(owner = user_id, "set owner");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing =
                std::fs::read_to_string(path).context("failed to read existing owner file")?;
            tracing::info!(owner = existing.trim(), "owner already set");
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!("failed to write owner file {path}: {e}")),
    }
}

/// Read the owner file, trimmed. An empty file returns an empty string; the
/// caller rejects it.
pub fn read(path: &str) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read owner file {path}"))?;
    Ok(raw.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_file_path_matches_sagemaker_user_home() {
        assert_eq!(OWNER_FILE, "/home/sagemaker-user/.sm-ssh-owner");
        assert!(
            !OWNER_FILE.starts_with("/root"),
            "owner file must not be in /root (sagemaker-user can't write there)"
        );
    }

    #[test]
    fn set_writes_user_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        set(path_str, "jane.doe").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "jane.doe");
    }

    #[test]
    fn set_skips_if_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        set(path_str, "jane.doe").unwrap();
        set(path_str, "should-not-overwrite").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "jane.doe");
    }

    #[test]
    fn read_returns_trimmed_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        std::fs::write(&path, "jane.doe\n").unwrap();
        assert_eq!(read(path_str).unwrap(), "jane.doe");
    }

    #[test]
    fn read_returns_error_when_missing() {
        let err = read("/nonexistent/path/.sm-ssh-owner").unwrap_err();
        assert!(
            err.to_string().contains("failed to read owner file"),
            "error should name the file: {err}"
        );
    }

    #[test]
    fn read_returns_empty_string_for_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        std::fs::write(&path, "").unwrap();
        assert_eq!(read(path_str).unwrap(), "");
    }

    #[test]
    fn set_atomic_under_concurrent_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap().to_string();

        let handles: Vec<_> = (0..10)
            .map(|i| {
                let p = path_str.clone();
                std::thread::spawn(move || set(&p, &format!("user-{i}")))
            })
            .collect();

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        assert!(results.iter().all(|r| r.is_ok()));

        // One value, not an interleaving of several.
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.starts_with("user-"),
            "one user should win: {content}"
        );
        assert!(
            !content.contains('\n'),
            "should be single value, no torn writes"
        );
    }

    #[test]
    fn set_preserves_content_on_reentry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        set(path_str, "alice").unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        set(path_str, "bob").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();

        assert_eq!(before, after, "file content must not change on re-entry");
        assert_eq!(after, "alice");
    }
}
