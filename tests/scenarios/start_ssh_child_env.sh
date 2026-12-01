#!/bin/bash
# Scenario: children spawned by the daemon inherit START_SSH=false even
# when the daemon itself was launched with START_SSH=true (the LCC does
# exactly this).
#
# Invariant under test: the re-entry guard must hold in the inherited
# environment of spawned children, not just in the /etc/environment
# snapshot. SSM session shells inherit amazon-ssm-agent's environment
# directly, bypassing pam_env, so a child inheriting START_SSH=true would
# let any image hook keyed on the variable re-launch the daemon; the
# second daemon's pidlock acquire then SIGTERMs the live one. The daemon
# historically guaranteed this with a process-wide setenv before spawning
# anything; it now pins the variable per child via Command::env.
#
# The agent spawn sits behind SSM activation, which cannot succeed in this
# container (no AWS credentials), so the observable child is the `service`
# binary the daemon execs to start sshd: it inherits the daemon-pinned
# environment verbatim (Ubuntu's service(8) scrubs env only for the init
# script it runs, downstream of what we assert here). A shim records the
# environment it was spawned with; unit tests pin the same Command::env
# wiring on the agent command builder.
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

# Interpose on the daemon's `service` children to capture the exact
# environment the daemon spawned them with. Append, and assert on the
# first record: the first call is `service ssh start`.
mv /usr/sbin/service /usr/sbin/service.real
cat > /usr/sbin/service <<'EOF'
#!/bin/bash
{ echo "--- service $*"; env; } >> /tmp/service-child-env
exec /usr/sbin/service.real "$@"
EOF
chmod +x /usr/sbin/service

# Launch with START_SSH=true, as the LCC does. The daemon starts sshd,
# then fails at SSM activation (no credentials) and exits on its own;
# the captured env file outlives it either way.
START_SSH=true sagemaker-ssh start --owner "test.user" >/tmp/start.log 2>&1 &
DAEMON_PID=$!

for _ in $(seq 1 20); do
    [ -f /tmp/service-child-env ] && break
    sleep 0.5
done
[ -f /tmp/service-child-env ] || {
    echo "FAIL: daemon never spawned 'service'"
    cat /tmp/start.log
    exit 1
}

FIRST=$(awk 'NR>1 && /^--- service/ {exit} {print}' /tmp/service-child-env)
grep -q "^--- service ssh start$" <<<"$FIRST" || {
    echo "FAIL: first service call was not 'ssh start'; captured:"
    cat /tmp/service-child-env
    exit 1
}
grep -q "^START_SSH=false$" <<<"$FIRST" || {
    echo "FAIL: spawned child did not inherit START_SSH=false; environ was:"
    echo "$FIRST"
    exit 1
}
if grep -q "^START_SSH=true$" <<<"$FIRST"; then
    echo "FAIL: spawned child inherited the launcher's START_SSH=true"
    exit 1
fi

kill -TERM $DAEMON_PID 2>/dev/null || true
wait $DAEMON_PID || true

echo "OK: spawned child inherited START_SSH=false despite START_SSH=true launch"
