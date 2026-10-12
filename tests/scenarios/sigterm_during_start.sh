#!/bin/bash
# Scenario: SIGTERM delivered to `sagemaker-ssh start` during early
# initialization causes a clean exit (no zombies, no stale lock file)
# and the daemon does not need to be SIGKILLed.
#
# Invariant under test: once sshd has started, every exit path (success,
# error, SIGTERM, SIGINT) runs the outer cleanup: deregister managed
# instance, stop sshd, release pidlock. Without this, a SIGTERM arriving
# during SSM activation or registration would leave a partially registered
# managed instance orphaned in AWS.
set -euxo pipefail

apt-get update -qq
apt-get install -y -qq openssh-server sudo >/dev/null

sagemaker-ssh configure

# Launch the daemon in background. It will block inside SSM activation
# because we have no AWS creds. That is fine; we only need the process
# to be alive when we send SIGTERM.
#
# --owner is required — the daemon now resolves the owner before SSM
# activation. Without it this test would error at owner
# resolution and never reach the SSM-activation select! that the
# SIGTERM path below is exercising.
sagemaker-ssh start --owner "test.user" >/tmp/start.log 2>&1 &
DAEMON_PID=$!

# Give it a moment to acquire the pidlock and start sshd.
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -f /var/run/sagemaker-ssh.pid ] && break
    sleep 0.5
done
[ -f /var/run/sagemaker-ssh.pid ] || { echo "FAIL: pidlock never created"; cat /tmp/start.log; exit 1; }

# Send SIGTERM. The daemon should exit within a few seconds.
kill -TERM $DAEMON_PID

EXIT_CODE=0
wait $DAEMON_PID || EXIT_CODE=$?
echo "daemon exited with code $EXIT_CODE"

# We expect a non-zero exit because the daemon's run_daemon_inner
# returns an error on SIGTERM during activation. The important thing is
# that cleanup ran: the pidlock is free (the file stays on disk by design;
# flock is the source of truth), sshd stopped.
flock -n -x /var/run/sagemaker-ssh.pid true || {
    echo "FAIL: pidlock still held after SIGTERM"
    cat /var/run/sagemaker-ssh.pid
    exit 1
}

# sshd may still be running as a system service, which is allowed. What
# matters is that the daemon acknowledged the signal and cleaned up its
# own tracked state. Check the log for the expected signal-handling
# trace.
grep -q "SIGTERM received during SSM activation\|SIGTERM received during SSM registration" /tmp/start.log || {
    echo "FAIL: daemon log did not report SIGTERM reception"
    echo "--- /tmp/start.log ---"
    cat /tmp/start.log
    exit 1
}

echo "OK: SIGTERM during start triggered clean exit + cleanup"
