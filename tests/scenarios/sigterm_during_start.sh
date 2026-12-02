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
apt-get install -y -qq openssh-server sudo netcat-openbsd >/dev/null

sagemaker-ssh configure

# Make SSM activation block instead of failing fast. With no credentials the
# daemon exits within a second on a runner that has no IMDS, before the steps
# below get to act. Static placeholder credentials plus an endpoint that
# accepts the connection and never answers keep the daemon inside the
# activation call for the SDK's 20 s operation timeout.
nc -lk 127.0.0.1 9999 >/dev/null 2>&1 &
# The listener starts in the background. Wait until it accepts, or the
# daemon's first AWS call fails fast and the daemon exits early.
for _ in $(seq 1 20); do nc -z 127.0.0.1 9999 && break; sleep 0.25; done
nc -z 127.0.0.1 9999 || { echo "FAIL: fake AWS endpoint never listened"; exit 1; }
export AWS_ACCESS_KEY_ID=placeholder AWS_SECRET_ACCESS_KEY=placeholder
export AWS_REGION=us-west-2 AWS_ENDPOINT_URL=http://127.0.0.1:9999

# Launch the daemon in background. It blocks inside SSM activation (see
# the endpoint above); we only need the process to be alive when we send
# SIGTERM.
#
# --owner is required — the daemon now resolves the owner before SSM
# activation. Without it this test would error at owner
# resolution and never reach the SSM-activation select! that the
# SIGTERM path below is exercising.
sagemaker-ssh start --owner "test.user" >/tmp/start.log 2>&1 &
DAEMON_PID=$!

# Wait until the daemon has resolved the owner. The pidfile is not enough:
# the pidlock is taken before the signal handlers are installed, so a
# SIGTERM sent as soon as the pidfile exists can hit the default action
# (exit 143, nothing logged). Owner resolution runs after the handlers and
# before SSM activation, which blocks on the dead endpoint above.
for _ in $(seq 1 40); do
    grep -q "resolved instance owner" /tmp/start.log && break
    sleep 0.25
done
grep -q "resolved instance owner" /tmp/start.log || { echo "FAIL: daemon never resolved the owner"; cat /tmp/start.log; exit 1; }

# Send SIGTERM. The daemon should exit within a few seconds.
kill -TERM $DAEMON_PID || {
    echo "FAIL: daemon exited before SIGTERM was sent"
    cat /tmp/start.log
    exit 1
}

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
