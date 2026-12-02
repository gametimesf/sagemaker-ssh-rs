//! PID file lock to prevent concurrent daemon instances.
//!
//! Holds an exclusive `flock(LOCK_EX)` on the PID file for the daemon's
//! lifetime. The kernel releases the lock automatically when the process
//! exits, so a crashed daemon does not leave behind a sticky lock and no
//! stale-PID cleanup is required on startup.
//!
//! The file itself is never unlinked. `flock` is per inode: a replacement
//! daemon polls the lock on a handle it already opened, so if the previous
//! daemon unlinked the path on its way out, the replacement could win the
//! lock on an inode the path no longer names. Every later `start` or `stop`
//! would then open a fresh file, see no contention, and act as if no daemon
//! were running. Leaving the file in place keeps the path and the lock the
//! same inode for the life of the container.
//!
//! `flock` is the source of truth for "is another daemon running." The PID
//! written to the file is a hint used only for logging and for delivering
//! `SIGTERM` to the previous daemon when a second one starts. Using the PID
//! for liveness would be a TOCTOU: the PID could be recycled by an unrelated
//! process between the existence check and the signal.
//!
//! On contention the new daemon signals the old one with `SIGTERM`, polls
//! `flock` for a grace period for the old daemon to release, then escalates
//! to `SIGKILL` once if it still has not. A PID is only ever signaled if
//! the pidfile still names it and `/proc/<pid>/comm` is this binary: the
//! PID is a hint, it can be stale, and a stale PID can be reused by an
//! unrelated process that root must never signal. If the lock changes hands
//! while we wait (a replacement daemon took over), the new holder becomes
//! the one we signal.

use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

/// Default PID file path.
pub const PID_FILE: &str = "/var/run/sagemaker-ssh.pid";

/// How long `acquire` waits for a live previous daemon to exit after SIGTERM
/// before escalating to SIGKILL. A replacement `start` and `stop` both use
/// it, so neither kills a daemon that is still inside its own agent shutdown
/// wait; `daemon::stop_grace_exceeds_daemon_shutdown_budget` pins it above
/// the daemon's worst case.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(25);

/// This daemon's process name as the kernel reports it in `/proc/<pid>/comm`
/// (the binary basename; well under the 15-byte limit).
const DAEMON_COMM: &str = env!("CARGO_PKG_NAME");

/// Holds the locked PID file open for the daemon's lifetime. Dropping the
/// file closes the fd, which releases the kernel-held `flock`.
static PIDLOCK: Mutex<Option<File>> = Mutex::new(None);

/// Acquire the PID lock at the default path with the default grace period.
pub fn acquire() -> Result<()> {
    acquire_at(PID_FILE)
}

/// Acquire the PID lock at the default path, waiting up to `grace` for a
/// live previous daemon to exit before escalating to SIGKILL.
pub fn acquire_within(grace: Duration) -> Result<()> {
    acquire_at_within(PID_FILE, grace)
}

/// Release the PID lock at the default path.
pub fn release() {
    release_at(PID_FILE);
}

/// Acquire an exclusive `flock` on the PID file with the default grace period.
pub fn acquire_at(pid_file: &str) -> Result<()> {
    acquire_at_within(pid_file, DEFAULT_GRACE)
}

/// Acquire an exclusive `flock` on the PID file. If a previous daemon holds
/// it, send SIGTERM, wait up to `grace` for it to exit, then escalate to
/// SIGKILL once.
///
/// On success, the file descriptor is stashed in the `PIDLOCK` static so the
/// kernel continues to hold the lock until the process exits (or `release_at`
/// is called). Also writes our PID into the file for observability / signal
/// delivery by external `sagemaker-ssh stop`.
pub fn acquire_at_within(pid_file: &str, grace: Duration) -> Result<()> {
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
        // The PID in the file is a hint for signal delivery only. flock is
        // the source of truth for liveness.
        let mut holder = read_pid_hint(pid_file);
        signal_holder(pid_file, holder, Signal::SIGTERM);

        let deadline = Instant::now() + grace;
        let mut acquired = false;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            if try_flock(&file) {
                acquired = true;
                break;
            }
            // A replacement daemon may have taken the lock over while we
            // waited. It is now the process to stop, and the old PID must
            // not be signaled again.
            let current = read_pid_hint(pid_file);
            if current.is_some() && current != holder {
                tracing::warn!(
                    old_pid = ?holder,
                    new_pid = ?current,
                    "pidlock changed hands while waiting; signaling the new holder",
                );
                holder = current;
                signal_holder(pid_file, holder, Signal::SIGTERM);
            }
        }

        if !acquired {
            tracing::warn!(
                pid = ?holder,
                grace_secs = grace.as_secs(),
                "previous daemon did not exit within the grace period, sending SIGKILL",
            );
            signal_holder(pid_file, holder, Signal::SIGKILL);
            std::thread::sleep(Duration::from_millis(500));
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

/// Release the PID lock by dropping the retained file handle. The file stays
/// on disk on purpose (see the module doc); the stale PID in it is only ever
/// used as a signaling hint while someone holds the lock. Safe to call even
/// if no lock is held.
pub fn release_at(pid_file: &str) {
    // Drop the File → kernel releases flock.
    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = None;
    tracing::debug!(path = pid_file, "released pidlock");
}

/// Current pidfile contents as a signalable PID, if any.
fn read_pid_hint(pid_file: &str) -> Option<i32> {
    parse_pid_hint(&std::fs::read_to_string(pid_file).unwrap_or_default())
}

/// Signal the pidfile's holder, but only if the pidfile still names that PID
/// and the PID is a process running this binary. The PID is a hint written
/// by whoever last held the lock; it can be stale, and a stale PID can be
/// reused by an unrelated process, which root must never signal.
/// `/proc/<pid>/comm` is the kernel's own record of the executable name.
fn signal_holder(pid_file: &str, pid: Option<i32>, signal: Signal) {
    let Some(pid) = pid else {
        tracing::warn!(
            path = pid_file,
            "pidlock holder did not write a usable PID; nothing to signal"
        );
        return;
    };
    if read_pid_hint(pid_file) != Some(pid) {
        tracing::warn!(pid, "pidfile no longer names this PID; not signaling");
        return;
    }
    if !is_daemon_process(pid) {
        tracing::warn!(
            pid,
            expected_comm = DAEMON_COMM,
            "PID in pidfile is not this daemon (stale or reused); not signaling",
        );
        return;
    }
    tracing::warn!(pid, signal = ?signal, "signaling previous daemon");
    // ESRCH (it exited between the check and the kill) is ignored.
    let _ = kill(Pid::from_raw(pid), signal);
}

/// Whether `/proc/<pid>/comm` names this daemon's binary. False whenever
/// procfs is unavailable, which means "do not signal".
fn is_daemon_process(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|comm| comm_is_daemon(&comm))
        .unwrap_or(false)
}

/// The comparison behind `is_daemon_process`, on the raw `comm` text (the
/// kernel appends a newline).
fn comm_is_daemon(comm: &str) -> bool {
    comm.trim_end() == DAEMON_COMM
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    // Serialize tests that touch the global PIDLOCK static. Cargo runs tests
    // in parallel by default, and the static is process-wide.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// Identity check behind every signal: only a process whose comm is
    /// this binary's name may be signaled. The test process itself is the
    /// hashed test executable, not the daemon, so the comparison is tested
    /// on comm text; the container scenarios cover the real procfs path.
    #[test]
    fn daemon_identity_check_matches_only_this_binary() {
        assert_eq!(DAEMON_COMM, "sagemaker-ssh");
        assert!(comm_is_daemon("sagemaker-ssh\n"));
        assert!(comm_is_daemon("sagemaker-ssh"));
        assert!(!comm_is_daemon("bash\n"));
        assert!(!comm_is_daemon("amazon-ssm-agen\n"));
        assert!(!comm_is_daemon("sagemaker-ssh-helper\n"));
    }

    /// A PID that cannot exist is never "this daemon", and on a host without
    /// procfs nothing is, which is the safe default.
    #[test]
    fn daemon_identity_check_is_false_for_a_dead_pid() {
        // Above pid_max on any sane kernel; cannot be a live process.
        assert!(!is_daemon_process(i32::MAX - 1));
    }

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
        let pid_file = dir.path().join("sagemaker-ssh.pid");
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
        let pid_file = dir.path().join("sagemaker-ssh.pid");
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
        let pid_file = dir.path().join("sagemaker-ssh.pid");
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
        let pid_file = dir.path().join("sagemaker-ssh.pid");
        let path = pid_file.to_str().unwrap();

        std::fs::write(&pid_file, "").unwrap();

        acquire_at(path).unwrap();

        let contents = std::fs::read_to_string(&pid_file).unwrap();
        assert!(!contents.is_empty());

        release_at(path);
    }

    /// The path must name the held lock for as long as the daemon runs, and
    /// release must free the lock without unlinking the file. flock is per
    /// open file description, so a second handle in this process stands in
    /// for a later `stop` or replacement `start` opening the path.
    #[test]
    fn path_names_the_held_lock_and_release_keeps_the_file() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sagemaker-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap();
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pid_file)
            .unwrap();
        assert!(
            !try_flock(&other),
            "a second open of the path must see the daemon's lock"
        );

        release_at(path);

        assert!(pid_file.exists(), "release must not unlink the pid file");
        assert!(
            try_flock(&other),
            "after release the lock must be free through the same path"
        );
    }

    /// Regression for the unlink race: a predecessor that unlinked the path
    /// after dropping its lock let the successor hold an unlinked inode. With
    /// the file kept, a successor acquired after a predecessor's release is
    /// visible to the next opener of the path.
    #[test]
    fn successor_after_release_is_visible_through_the_path() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sagemaker-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap(); // predecessor
        release_at(path);
        acquire_at(path).unwrap(); // successor

        let later = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pid_file)
            .unwrap();
        assert!(
            !try_flock(&later),
            "a stop or start after the hand-off must still see contention"
        );
        release_at(path);
    }

    #[test]
    fn release_noop_when_never_acquired() {
        let _guard = TEST_LOCK.lock().unwrap();
        reset_for_test();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sagemaker-ssh.pid");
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
        let pid_file = dir.path().join("sagemaker-ssh.pid");
        let path = pid_file.to_str().unwrap();

        acquire_at(path).unwrap();
        release_at(path);

        acquire_at(path).unwrap();
        assert!(pid_file.exists());

        release_at(path);
    }
}
