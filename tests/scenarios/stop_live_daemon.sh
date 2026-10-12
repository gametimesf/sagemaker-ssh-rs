#!/bin/bash
# Scenario: `sagemaker-ssh stop` against a live daemon goes through the
# pidlock. It must SIGTERM the lock holder and wait for the lock, rather
# than killing the SSM agent out from under the daemon (which made the
# daemon log "SSM agent exited unexpectedly" and exit 1 on every clean
# stop, with both processes racing to deregister the same instance).
#
# As in flock_contention.sh, a `flock(1)` subshell stands in for the live
# daemon because a real daemon cannot reach SSM in this container and
# exits within seconds.
set -euxo pipefail

apt-get update -qq
apt-get install -y -qq util-linux openssh-server sudo >/dev/null

sagemaker-ssh configure
mkdir -p /var/run

# The holder runs as a bash symlink named sagemaker-ssh: the daemon only signals a
# PID whose /proc/<pid>/comm is its own binary name (a stale PID could be
# reused by an unrelated process), and comm is the basename of the path
# execve'd, so a symlink is enough.
mkdir -p /tmp/holder && ln -sf /bin/bash /tmp/holder/sagemaker-ssh
rm -f /tmp/holder-ready /tmp/holder-termed
/tmp/holder/sagemaker-ssh -c '
    exec 200>/var/run/sagemaker-ssh.pid
    flock -x 200 || { echo "holder: failed to acquire flock"; exit 1; }
    echo "$$" > /var/run/sagemaker-ssh.pid
    touch /tmp/holder-ready
    trap "touch /tmp/holder-termed; exit 0" TERM
    sleep 300 200>&- &
    wait $!
' &
HOLDER_BASH_PID=$!

for _ in $(seq 1 10); do
    [ -f /tmp/holder-ready ] && break
    sleep 0.5
done
[ -f /tmp/holder-ready ] || { echo "FAIL: holder never became ready"; exit 1; }

# stop has no AWS credentials here; deregistration is a no-op without a
# registration file, so stop itself must still exit 0.
AWS_REGION=us-west-2 sagemaker-ssh stop >/tmp/stop.log 2>&1 || {
    echo "FAIL: stop exited non-zero"; cat /tmp/stop.log; exit 1
}

kill -KILL "$HOLDER_BASH_PID" 2>/dev/null || true
wait "$HOLDER_BASH_PID" 2>/dev/null || true

grep -q "pidlock held by another daemon" /tmp/stop.log || {
    echo "FAIL: stop did not detect the live daemon"; cat /tmp/stop.log; exit 1
}
grep -q "signaling previous daemon" /tmp/stop.log || {
    echo "FAIL: stop did not signal the live daemon"; cat /tmp/stop.log; exit 1
}
[ -f /tmp/holder-termed ] || {
    echo "FAIL: live daemon never received SIGTERM"; cat /tmp/stop.log; exit 1
}
flock -n -x /var/run/sagemaker-ssh.pid true || {
    echo "FAIL: pidlock still held after stop"; exit 1
}

echo "OK: stop signalled the live daemon and released the pidlock"
