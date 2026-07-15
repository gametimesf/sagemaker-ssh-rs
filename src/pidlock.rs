//! PID file lock to prevent concurrent daemon instances.
//!
//! Holds an exclusive `flock(LOCK_EX)` on the PID file for the daemon's
//! lifetime. The kernel releases the lock automatically when the process
//! exits, so a crashed daemon does not leave behind a sticky lock and no
//! stale-PID cleanup is required on startup.
//!
//! `flock` is the source of truth for "is another daemon running." The PID
//! written to the file is a hint used only for logging and for delivering
//! `SIGTERM` to the previous daemon when a second one starts. Using the PID
//! for liveness would be a TOCTOU: the PID could be recycled by an unrelated
//! process between the existence check and the signal.
//!
//! On contention the new daemon signals the old one with `SIGTERM`, polls
//! `flock` for up to 5 seconds for the old daemon to release, then escalates
//! to `SIGKILL` once if it still has not.

use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

/// Default PID file path.
pub const PID_FILE: &str = "/var/run/baseline-ssh.pid";

/// Holds the locked PID file open for the daemon's lifetime. Dropping the
/// file closes the fd, which releases the kernel-held `flock`.
static PIDLOCK: Mutex<Option<File>> = Mutex::new(None);

/// Acquire the PID lock at the default path.
pub fn acquire() -> Result<()> {
    acquire_at(PID_FILE)
}

/// Release the PID lock at the default path.
pub fn release() {
    release_at(PID_FILE);
}

/// Acquire an exclusive `flock` on the PID file. If a previous daemon holds
/// it, send SIGTERM, wait up to 5s for it to exit, then escalate to SIGKILL.
///
/// On success, the file descriptor is stashed in the `PIDLOCK` static so the
/// kernel continues to hold the lock until the process exits (or `release_at`
/// is called). Also writes our PID into the file for observability / signal
/// delivery by external `baseline-ssh stop`.
pub fn acquire_at(pid_file: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(pid_file)
        .context(format!("failed to open PID file {pid_file}"))?;

    if !try_flock(&file) {
        tracing::warn!(path = pid_file, "pidlock held by another daemon");
        // Read existing PID only as a hint for logging and signal delivery.
        // The PID is not used as a liveness check; flock is the source of
        // truth.
        let existing = std::fs::read_to_string(pid_file).unwrap_or_default();
        let old_pid = parse_pid_hint(&existing);
        if let Some(pid) = old_pid {
            tracing::warn!(old_pid = pid, "sending SIGTERM to previous daemon");
            // If the PID was recycled or is dead, kill returns ESRCH, which
            // is ignored. We never escalate beyond SIGKILL and never run
            // destructive commands against the PID.
            let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        } else {
            tracing::warn!(
                contents = %existing.trim(),
                "previous pidlock holder did not write a usable PID",
            );
        }

        // Poll for up to 5 seconds waiting for the previous daemon to exit.
        let mut acquired = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if try_flock(&file) {
                acquired = true;
                break;
            }
        }

        if !acquired {
            if let Some(pid) = old_pid {
                tracing::warn!(
                    old_pid = pid,
                    "previous daemon did not exit in 5s, sending SIGKILL",
                );
                // ESRCH is ignored here as well: the previous daemon may
                // have exited between the last flock poll and this kill.
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                std::thread::sleep(Duration::from_millis(500));
            }
            if !try_flock(&file) {
                anyhow::bail!("failed to acquire flock on {pid_file} after SIGTERM+SIGKILL",);
            }
        }
    }

    // We hold the flock. Overwrite the file with our PID for observability.
    file.set_len(0)
        .context(format!("failed to truncate {pid_file}"))?;
    file.rewind()
        .context(format!("failed to rewind {pid_file}"))?;
    let pid = std::process::id();
    write!(file, "{pid}").context(format!("failed to write PID to {pid_file}"))?;
    file.sync_all()
        .context(format!("failed to fsync {pid_file}"))?;

    // Retain the fd so the kernel keeps the lock until process exit.
    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = Some(file);

    tracing::debug!(pid, path = pid_file, "acquired pidlock (flock held)");
    Ok(())
}

/// Release the PID lock by dropping the retained file handle and removing
/// the file. Safe to call even if no lock is held.
pub fn release_at(pid_file: &str) {
    // Drop the File → kernel releases flock.
    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = None;
    let _ = std::fs::remove_file(pid_file);
    tracing::debug!(path = pid_file, "released pidlock");
}

/// Parse the pidfile contents into a PID that is safe to signal.
///
/// Rejects anything below 2: POSIX `kill(0, sig)` signals our own process
/// group and `kill(-1, sig)` signals every process we can reach, which as
/// root is the whole container. flock protects lock ownership but not file
/// contents, so a corrupted or maliciously overwritten pidfile must never
/// turn the SIGTERM/SIGKILL escalation into a broadcast. PID 1 is excluded
/// too; this daemon is never the container's init.
fn parse_pid_hint(contents: &str) -> Option<i32> {
    contents.trim().parse().ok().filter(|pid| *pid > 1)
}

/// Non-blocking exclusive flock. Returns true on success, false on contention.
///
/// `File::try_lock` issues `flock(LOCK_EX | LOCK_NB)` on Linux, so the lock
/// interoperates with any other flock holder on the same file. Errors other
/// than `WouldBlock` (e.g. an unsupported filesystem) are reported as
/// contention rather than silently swallowed. The caller's retry loop will
/// surface a persistent real failure as a later `anyhow::bail!`.
fn try_flock(file: &File) -> bool {
    file.try_lock().is_ok()
}

/// Test helper: release any flock held in the global static. Tests that
/// simulate contention must call this between invocations so the next
/// `acquire_at` starts from a clean state.
#[cfg(test)]
fn reset_for_test() {
    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = None;
}

/// Return whether `path` exists. Convenience for tests / callers who want a
/// readable is-held check without reaching for std::path.
#[allow(dead_code)]
pub(crate) fn file_exists(path: &str) -> bool {
    Path::new(path).exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    // Serialize tests that touch the global PIDLOCK static. Cargo runs tests
    // in parallel by default, and the static is process-wide.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// kill(0) and kill(-1) are process-group and everyone-I-can-signal
    /// broadcasts; a corrupted pidfile must never produce them.
    #[test]
    fn pid_hint_rejects_broadcast_and_init_pids() {
        assert_eq!(parse_pid_hint("0"), None);
        assert_eq!(parse_pid_hint("-1"), None);
        assert_eq!(parse_pid_hint("1"), None);
        assert_eq!(parse_pid_hint("not-a-number"), None);
        assert_eq!(parse_pid_hint(""), None);
        assert_eq!(parse_pid_hint(" 1234\n"), Some(1234));
    }

    #[test]
    fn writes_current_pid() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let written_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(written_pid, std::process::id());

        release_at(path);
    }

    #[test]
    fn ignores_stale_pid_without_flock() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        // Write a fake PID into the file before anyone acquires the flock.
        // Since no process is actually holding the flock, acquire should
        // succeed immediately and overwrite the file without signaling the
        // stale PID (which is the behavior the flock-based design relies on).
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "999999999").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let new_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(new_pid, std::process::id());

        release_at(path);
    }

    #[test]
    fn handles_corrupted_file() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "not-a-number\n").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        let new_pid: u32 = contents.trim().parse().unwrap();
        assert_eq!(new_pid, std::process::id());

        release_at(path);
    }

    #[test]
    fn handles_empty_file() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        assert!(!contents.is_empty());

        release_at(path);
    }

    #[test]
    fn release_removes_file() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap();
        assert!(pid_file.exists());

        release_at(path);

        assert!(!pid_file.exists());
    }

    #[test]
    fn release_noop_when_missing() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        release_at(path); // no panic
    }

    /// A second `acquire_at` after `release_at` must succeed. Release drops
    /// the stored File (closing the fd, releasing the kernel-held flock);
    /// the next acquire opens a fresh fd, re-locks, and overwrites the
    /// static. Without this round-trip the same process could never
    /// gracefully restart its own daemon within a single invocation.
    #[test]
    fn reacquire_after_release_succeeds() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("baseline-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap();
        release_at(path);

        acquire_at(path).unwrap();
        assert!(pid_file.exists());

        release_at(path);
    }
}
