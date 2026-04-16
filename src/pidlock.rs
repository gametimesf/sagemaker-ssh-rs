//! PID file lock to prevent concurrent daemon instances.
//!
//! On `start`, the daemon writes its PID to a lock file. If a previous instance
//! is still running (PID is alive), it is killed before proceeding. Stale lock
//! files from dead processes are cleaned up automatically.

use std::path::Path;

use anyhow::{Context, Result};

/// Default PID file path.
pub const PID_FILE: &str = "/var/run/baseline-ssh.pid";

/// Acquire the PID lock at the default path.
pub fn acquire() -> Result<()> {
    acquire_at(PID_FILE)
}

/// Release the PID lock at the default path.
pub fn release() {
    release_at(PID_FILE);
}

/// Acquire a PID lock at the given path.
///
/// If the file exists and contains a PID for a running process, that process
/// is killed with SIGTERM. If the PID is stale (process dead) or the file is
/// corrupted, it is removed and overwritten.
pub fn acquire_at(pid_file: &str) -> Result<()> {
    if Path::new(pid_file).exists() {
        if let Ok(contents) = std::fs::read_to_string(pid_file)
            && let Ok(old_pid) = contents.trim().parse::<i32>() {
                // SAFETY: Signal 0 is a non-destructive existence check.
                let alive = unsafe { libc::kill(old_pid, 0) } == 0;
                if alive {
                    tracing::warn!(old_pid, "killing previous baseline-ssh daemon");
                    // SAFETY: Sending SIGTERM to a known daemon PID.
                    unsafe { libc::kill(old_pid, libc::SIGTERM); }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                } else {
                    tracing::debug!(old_pid, "stale PID file, previous daemon already exited");
                }
            }
        let _ = std::fs::remove_file(pid_file);
    }

    let pid = std::process::id();
    std::fs::write(pid_file, pid.to_string())
        .context(format!("failed to write PID file {pid_file}"))?;
    tracing::debug!(pid, path = pid_file, "acquired PID lock");
    Ok(())
}

/// Remove a PID lock file at the given path.
pub fn release_at(pid_file: &str) {
    let _ = std::fs::remove_file(pid_file);
    tracing::debug!(path = pid_file, "released PID lock");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_current_pid() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let written_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(written_pid, std::process::id());
    }

    #[test]
    fn cleans_stale_pid() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        // Write a PID that definitely doesn't exist
        std::fs::write(&pid_file, "999999999").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let new_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(new_pid, std::process::id());
    }

    #[test]
    fn handles_corrupted_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "not-a-number\n").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let new_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(new_pid, std::process::id());
    }

    #[test]
    fn handles_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        assert!(!contents.is_empty());
    }

    #[test]
    fn release_removes_file() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "12345").unwrap();
        assert!(pid_file.exists());

        release_at(path);

        assert!(!pid_file.exists());
    }

    #[test]
    fn release_noop_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        release_at(path); // no panic
    }
}
