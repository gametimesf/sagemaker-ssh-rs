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
apt-get install -y -qq openssh-server sudo >/dev/null

sagemaker-ssh configure

# Interpose on the daemon's `service ssh start` child to capture the
# exact environment the daemon spawned it with.
mv /usr/sbin/service /usr/sbin/service.real
cat > /usr/sbin/service <<'EOF'
#!/bin/bash
env > /tmp/service-child-env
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

grep -q "^START_SSH=false$" /tmp/service-child-env || {
    echo "FAIL: spawned child did not inherit START_SSH=false; environ was:"
    cat /tmp/service-child-env
    exit 1
}
if grep -q "^START_SSH=true$" /tmp/service-child-env; then
    echo "FAIL: spawned child inherited the launcher's START_SSH=true"
    exit 1
fi

kill -TERM $DAEMON_PID 2>/dev/null || true
wait $DAEMON_PID || true

echo "OK: spawned child inherited START_SSH=false despite START_SSH=true launch"
