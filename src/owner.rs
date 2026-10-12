//! SSH owner identity management.
//!
//! The owner file records the owner identifier for this SageMaker instance.
//! Written by `set-owner` (runs as sagemaker-user), read by `start` (runs
//! as root via sudo) to set the SSHOwner tag on the SSM managed instance.
//!
//! The file lives in the per-space home volume (/home/sagemaker-user) so the
//! owner persists across Studio app restarts. The first-writer-wins
//! semantics prevent accidental overwrites when the LCC re-runs.

use std::fs::OpenOptions;
use std::io::Write;

use anyhow::{Context, Result};

/// Path matches sagemaker-ssh-helper's `~/.sm-ssh-owner` for sagemaker-user.
/// Lives in the per-space home volume so it persists across app restarts.
pub const OWNER_FILE: &str = "/home/sagemaker-user/.sm-ssh-owner";

/// Write owner identity to a file. Skips if the file already exists.
/// Uses O_CREAT|O_EXCL for atomic create-or-skip (no TOCTOU race).
pub fn set(path: &str, user_id: &str) -> Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(user_id.as_bytes())?;
            tracing::info!("set owner to: {user_id}");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing =
                std::fs::read_to_string(path).context("failed to read existing owner file")?;
            tracing::info!("owner already set to: {}", existing.trim());
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!("failed to write owner file {path}: {e}")),
    }
}

/// Read owner identity from file.
///
/// Returns the underlying I/O error if the file cannot be read. Callers must
/// decide how to handle the error; do NOT fall back to a placeholder — the
/// SSHOwner tag is the only way the client discovers this instance, and a
/// placeholder produces zombie registrations that silently break SSH.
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

        set(path_str, "jacob.beaudin").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "jacob.beaudin");
    }

    #[test]
    fn set_skips_if_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        set(path_str, "jacob.beaudin").unwrap();
        set(path_str, "should-not-overwrite").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "jacob.beaudin");
    }

    #[test]
    fn read_returns_trimmed_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        let path_str = path.to_str().unwrap();

        std::fs::write(&path, "jacob.beaudin\n").unwrap();
        assert_eq!(read(path_str).unwrap(), "jacob.beaudin");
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

        // Spawn 10 threads that all try to set-owner simultaneously
        let handles: Vec<_> = (0..10)
            .map(|i| {
                let p = path_str.clone();
                std::thread::spawn(move || set(&p, &format!("user-{i}")))
            })
            .collect();

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        // All threads should succeed (first writer wins, rest skip)
        assert!(results.iter().all(|r| r.is_ok()));

        // Exactly one user should have been written (no torn writes)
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
