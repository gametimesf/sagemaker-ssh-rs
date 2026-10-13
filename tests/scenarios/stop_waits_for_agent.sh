#!/bin/bash
# Scenario: `sagemaker-ssh stop` against a live daemon whose own shutdown takes
# several seconds waits for it instead of SIGKILLing it after a short grace,
# then stops an SSM agent that outlived the daemon BEFORE it attempts
# deregistration, and finishes inside the shutdown budget.
#
# Two fakes stand in for the real processes, since AWS is unreachable here
# and the agent is not installed:
#   - the daemon is a bash symlink named sagemaker-ssh (the daemon only signals a
#     PID whose /proc/<pid>/comm is its own binary name) that takes 7 s to
#     exit on SIGTERM, longer than the 5 s grace an earlier release gave a
#     replaced daemon;
#   - the agent is a bash symlink named amazon-ssm-agent (comm is the
#     basename of the path execve'd, which the kernel truncates to the
#     15-byte amazon-ssm-agen the daemon matches; a shebang script would
#     show its interpreter instead) that takes 2 s to exit on SIGTERM.
set -euxo pipefail

apt-get update -qq
apt-get install -y -qq util-linux openssh-server sudo procps >/dev/null

sagemaker-ssh configure
mkdir -p /var/run /var/lib/amazon/ssm /tmp/fake
echo '{"ManagedInstanceID": "mi-deadbeef00000001"}' > /var/lib/amazon/ssm/registration

ln -sf /bin/bash /tmp/fake/amazon-ssm-agent
/tmp/fake/amazon-ssm-agent -c 'trap "sleep 2; exit 0" TERM; while :; do sleep 1; done' &
AGENT_PID=$!
for _ in $(seq 1 20); do pgrep -x amazon-ssm-agen >/dev/null && break; sleep 0.25; done
pgrep -x amazon-ssm-agen >/dev/null || { echo "FAIL: fake agent not visible by comm"; cat "/proc/$AGENT_PID/comm" || true; exit 1; }

ln -sf /bin/bash /tmp/fake/sagemaker-ssh
rm -f /tmp/holder-ready
/tmp/fake/sagemaker-ssh -c '
    exec 200>/var/run/sagemaker-ssh.pid
    flock -x 200 || exit 1
    echo "$$" > /var/run/sagemaker-ssh.pid
    touch /tmp/holder-ready
    trap "sleep 7; exit 0" TERM
    sleep 300 200>&- &
    wait $!
' &
HOLDER_PID=$!
for _ in $(seq 1 10); do [ -f /tmp/holder-ready ] && break; sleep 0.5; done
[ -f /tmp/holder-ready ] || { echo "FAIL: holder never became ready"; exit 1; }

START=$(date +%s)
AWS_REGION=us-west-2 sagemaker-ssh stop >/tmp/stop.log 2>&1 || {
    echo "FAIL: stop exited non-zero"; cat /tmp/stop.log; exit 1
}
ELAPSED=$(( $(date +%s) - START ))
wait "$HOLDER_PID" 2>/dev/null || true

if grep -q "did not exit within the grace period" /tmp/stop.log; then
    echo "FAIL: stop escalated to SIGKILL inside the daemon's own shutdown budget"
    cat /tmp/stop.log; exit 1
fi
grep -q "SSM agent stopped" /tmp/stop.log || {
    echo "FAIL: stop did not stop the orphaned agent"; cat /tmp/stop.log; exit 1
}
if kill -0 "$AGENT_PID" 2>/dev/null; then
    echo "FAIL: fake agent still running after stop"; cat /tmp/stop.log; exit 1
fi
AGENT_LINE=$(grep -n "SSM agent stopped" /tmp/stop.log | head -1 | cut -d: -f1)
DEREG_LINE=$(grep -n "deregistering SSM managed instance" /tmp/stop.log | head -1 | cut -d: -f1)
[ -n "$DEREG_LINE" ] || { echo "FAIL: stop never attempted deregistration"; cat /tmp/stop.log; exit 1; }
[ "$AGENT_LINE" -lt "$DEREG_LINE" ] || {
    echo "FAIL: deregistration ran before the agent was stopped"; cat /tmp/stop.log; exit 1
}
[ "$ELAPSED" -lt 30 ] || { echo "FAIL: stop took ${ELAPSED}s"; cat /tmp/stop.log; exit 1; }
flock -n -x /var/run/sagemaker-ssh.pid true || { echo "FAIL: pidlock still held after stop"; exit 1; }

echo "OK: stop waited ${ELAPSED}s for the daemon, stopped the orphaned agent, then deregistered"
