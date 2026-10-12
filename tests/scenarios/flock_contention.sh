#!/bin/bash
# Scenario: when a daemon starts and finds the PID file's flock already
# held, it reads the holder's PID from the file, sends SIGTERM, polls
# for the flock to be released, then acquires it.
#
# Using the system `flock(1)` command as the holder (rather than a
# second sagemaker-ssh daemon) avoids the AWS-credentials dependency:
# the daemon under test cannot actually reach SSM in a bare test
# container, so it would exit within seconds of acquiring the lock and
# the contention window would be too short to observe reliably.
#
# The holder subshell installs a SIGTERM trap that exits cleanly, so the
# SIGTERM the daemon sends releases the flock the same way a real
# graceful daemon shutdown would.
set -euxo pipefail

apt-get update -qq
apt-get install -y -qq util-linux openssh-server sudo >/dev/null

sagemaker-ssh configure
mkdir -p /var/run

# Start a holder subshell that:
#   - opens the pidfile on fd 200
#   - acquires an exclusive flock on that fd
#   - writes its own PID to the pidfile
#   - signals readiness via a flag file
#   - blocks on a signal-interruptible sleep
#   - exits cleanly on SIGTERM
#
# The sleep child is spawned with fd 200 closed (`200>&-`) so it does
# NOT inherit the locked open file description. Without that, a flock
# held via fd inheritance would persist as long as the orphaned sleep
# child kept running, defeating the fast-release behavior the test is
# checking for.
# The holder runs as a bash symlink named sagemaker-ssh: the daemon only signals a
# PID whose /proc/<pid>/comm is its own binary name (a stale PID could be
# reused by an unrelated process), and comm is the basename of the path
# execve'd, so a symlink is enough.
mkdir -p /tmp/holder && ln -sf /bin/bash /tmp/holder/sagemaker-ssh
rm -f /tmp/holder-ready
/tmp/holder/sagemaker-ssh -c '
    exec 200>/var/run/sagemaker-ssh.pid
    flock -x 200 || { echo "holder: failed to acquire flock"; exit 1; }
    echo "$$" > /var/run/sagemaker-ssh.pid
    touch /tmp/holder-ready
    trap "exit 0" TERM
    sleep 300 200>&- &
    wait $!
' &
HOLDER_BASH_PID=$!

# Wait for the holder to be ready before launching the daemon.
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -f /tmp/holder-ready ] && break
    sleep 0.5
done
[ -f /tmp/holder-ready ] || { echo "FAIL: holder never became ready"; exit 1; }

RECORDED_HOLDER=$(cat /var/run/sagemaker-ssh.pid)
echo "holder recorded PID: $RECORDED_HOLDER (bash pid: $HOLDER_BASH_PID)"
[ -n "$RECORDED_HOLDER" ] || { echo "FAIL: holder wrote empty PID"; exit 1; }

# Start the daemon. It will see the flock contended, SIGTERM the holder,
# observe the flock released, acquire it, then fail at SSM activation
# and exit. The log must show both the contention detection and the
# SIGTERM send.
#
# --owner is required — the daemon now resolves the owner after
# env::save and sshd::start but before SSM activation. Without
# it this test would error at owner resolution and never log the
# `resolved instance owner` line we grep for below.
sagemaker-ssh start --owner "test.user" >/tmp/daemon.log 2>&1 &
DAEMON_PID=$!

SAW_CONTENTION=0
for _ in $(seq 1 30); do
    sleep 0.5
    if grep -q "pidlock held by another daemon" /tmp/daemon.log 2>/dev/null; then
        SAW_CONTENTION=1
        break
    fi
done

# Let the daemon finish its SSM attempt and exit on its own. Clean up
# anything still alive before asserting.
wait $DAEMON_PID 2>/dev/null || true
# The holder should have exited via its SIGTERM trap by now; just in case
# the test aborted early, send SIGKILL so the cleanup doesn't leak a
# sleeper process.
kill -KILL $HOLDER_BASH_PID 2>/dev/null || true
wait $HOLDER_BASH_PID 2>/dev/null || true

if [ $SAW_CONTENTION -ne 1 ]; then
    echo "FAIL: daemon did not log flock contention"
    echo "--- /tmp/daemon.log ---"; cat /tmp/daemon.log || true
    exit 1
fi

grep -q "signaling previous daemon" /tmp/daemon.log || {
    echo "FAIL: daemon did not signal the previous holder"
    cat /tmp/daemon.log
    exit 1
}

# Any log line that appears AFTER pidlock::acquire proves the lock was
# released and re-acquired. The daemon's `resolved instance owner` info
# line fires immediately after acquisition.
grep -q "resolved instance owner" /tmp/daemon.log || {
    echo "FAIL: daemon never progressed past pidlock acquisition"
    cat /tmp/daemon.log
    exit 1
}

echo "OK: flock contention handled; daemon observed the lock, signalled the holder, and acquired"
