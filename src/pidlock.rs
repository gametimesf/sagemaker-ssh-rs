//! Mutual exclusion between daemons: an exclusive `flock` on the PID file.
//!
//! The lock, not the PID, says whether a daemon runs. The kernel releases a
//! `flock` when the last descriptor for its open file description closes,
//! including when the process dies, so a crash never leaves a stale lock.
//! A PID alone could not answer the question: after the process exits, the
//! kernel can give the same PID to an unrelated process.
//!
//! The PID in the file is a hint, used to log and to signal the holder. A
//! new daemon that finds the lock held sends `SIGTERM` to the holder, polls
//! the lock for a grace period, then sends `SIGKILL` once. It signals a PID
//! only while the file still names it and `/proc/<pid>/comm` is this
//! binary, so a reused PID is not signaled (except in the short window
//! described at `signal_holder`). If another daemon takes the
//! lock during the wait, that daemon becomes the one to signal.
//!
//! The file is never unlinked. Locks conflict per inode, and a waiter polls
//! on a descriptor it opened earlier. If the holder unlinked the path on
//! exit, the waiter would hold a lock on an inode the path no longer names,
//! and every later `start` or `stop` would open a new file and see no
//! contention.

use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

pub const PID_FILE: &str = "/var/run/sagemaker-ssh.pid";

/// How long a waiter gives the holder between `SIGTERM` and `SIGKILL`. Both
/// a replacement `start` and `stop` use it.
/// `daemon::stop_grace_exceeds_daemon_shutdown_budget` pins it above the
/// daemon's worst-case shutdown.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(25);

/// The `comm` of a running daemon. The kernel sets `comm` from the
/// executable's file name, so the binary must be installed as
/// `sagemaker-ssh`; under another name its holder is never signaled.
const DAEMON_COMM: &str = env!("CARGO_PKG_NAME");

/// The locked file, kept open for the life of the process. Dropping it
/// closes the descriptor, which releases the lock.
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

/// Take the lock on `pid_file`. If another daemon holds it, `SIGTERM` it,
/// wait up to `grace`, then `SIGKILL` it once. On success, write this PID
/// to the file and keep the file open in `PIDLOCK`.
///
/// std opens files with `O_CLOEXEC`, so `sshd` and the agent do not inherit
/// the descriptor. If they did, the lock would outlive the daemon.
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
            // Another daemon took the lock while we waited. It is now the
            // one to stop; the old PID is not signaled again.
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

    file.set_len(0)
        .context(format!("failed to truncate {pid_file}"))?;
    file.rewind()
        .context(format!("failed to rewind {pid_file}"))?;
    let pid = std::process::id();
    write!(file, "{pid}").context(format!("failed to write PID to {pid_file}"))?;
    file.sync_all()
        .context(format!("failed to fsync {pid_file}"))?;

    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = Some(file);

    tracing::debug!(pid, path = pid_file, "acquired pidlock (flock held)");
    Ok(())
}

/// Release the lock by closing the file. The file stays on disk (see the
/// module doc). A no-op if no lock is held.
pub fn release_at(pid_file: &str) {
    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = None;
    tracing::debug!(path = pid_file, "released pidlock");
}

fn read_pid_hint(pid_file: &str) -> Option<i32> {
    parse_pid_hint(&std::fs::read_to_string(pid_file).unwrap_or_default())
}

/// Send `signal` to `pid`, but only if the file still names it and its
/// `comm` is this binary. Otherwise the PID may be stale and reused by an
/// unrelated process.
///
/// Both checks are heuristics. The check and the `kill` are not atomic, so
/// the PID can be reused between them, and a process can change its own
/// `comm`. A pidfd (`pidfd_open`, `pidfd_send_signal`) would close the
/// reuse gap.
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

/// Whether `/proc/<pid>/comm` is this binary. False when procfs cannot be
/// read, which means "do not signal".
fn is_daemon_process(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|comm| comm_is_daemon(&comm))
        .unwrap_or(false)
}

/// `comm` as read from procfs ends in a newline.
fn comm_is_daemon(comm: &str) -> bool {
    comm.trim_end() == DAEMON_COMM
}

/// Parse the file into a PID that is safe to signal: 2 or higher.
///
/// `kill(0, sig)` signals the caller's process group, `kill(-n, sig)`
/// process group `n`, and `kill(-1, sig)` every process the caller may
/// signal: for root, every process in the PID namespace except init and
/// the caller. The lock does not protect the file's contents, so a corrupt
/// file must not turn the escalation into a broadcast. PID 1 is the
/// container's init, never this daemon.
fn parse_pid_hint(contents: &str) -> Option<i32> {
    contents.trim().parse().ok().filter(|pid| *pid > 1)
}

/// `flock(LOCK_EX | LOCK_NB)`. True if this call took the lock.
///
/// Any error, not only `EWOULDBLOCK`, counts as "held". A persistent error
/// (for example, a filesystem without `flock`) therefore looks like a
/// holder that never exits, and `acquire_at_within` fails after the grace
/// period and the `SIGKILL`.
fn try_flock(file: &File) -> bool {
    file.try_lock().is_ok()
}

#[cfg(test)]
fn reset_for_test() {
    *PIDLOCK.lock().expect("PIDLOCK mutex poisoned") = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    // `PIDLOCK` is process-wide and tests run on parallel threads.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// Tested on `comm` text because the test binary's own `comm` is not
    /// `sagemaker-ssh`. The container scenarios cover the procfs read.
    #[test]
    fn daemon_identity_check_matches_only_this_binary() {
        assert_eq!(DAEMON_COMM, "sagemaker-ssh");
        assert!(comm_is_daemon("sagemaker-ssh\n"));
        assert!(comm_is_daemon("sagemaker-ssh"));
        assert!(!comm_is_daemon("bash\n"));
        assert!(!comm_is_daemon("amazon-ssm-agen\n"));
        assert!(!comm_is_daemon("sagemaker-ssh-helper\n"));
    }

    #[test]
    fn daemon_identity_check_is_false_for_a_dead_pid() {
        // Above PID_MAX_LIMIT (2^22), so no process has it.
        assert!(!is_daemon_process(i32::MAX - 1));
    }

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

        // A PID in the file but no lock held: acquire takes the lock at
        // once and does not signal the stale PID.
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

    /// Each `open` creates a new open file description, and `flock` locks
    /// on different descriptions conflict even in one process. A second
    /// handle here therefore stands in for a later `stop` or `start`.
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

    /// The unlink race from the module doc: after a hand-off, the lock must
    /// still be visible through the path.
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
