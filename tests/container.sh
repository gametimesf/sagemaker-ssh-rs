#!/bin/bash
# Container integration test for the sagemaker-ssh daemon.
#
# Builds the daemon for Linux (musl), runs it inside a small Ubuntu image
# with a `sagemaker-user` account (tests/Dockerfile), and verifies every
# subcommand produces the expected results. Each test installs the packages
# it needs (openssh-server, sudo, ...) so the base image stays minimal.
#
# Prerequisites:
#   - Docker
#
# Usage:
#   ./tests/container.sh
#
# Set SAGEMAKER_SSH_IMAGE to test against your own base image instead of
# building tests/Dockerfile. The image needs apt and a sagemaker-user account.
#
# Everything runs as linux/amd64: the daemon is built for x86_64 musl, and on
# an arm64 host (Apple Silicon) an unpinned builder would get an aarch64
# musl-gcc and fail at link time. Rosetta/QEMU handles the emulation.

set -euo pipefail
export DOCKER_DEFAULT_PLATFORM=linux/amd64

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
if [ -n "${SAGEMAKER_SSH_IMAGE:-}" ]; then
    IMAGE="$SAGEMAKER_SSH_IMAGE"
else
    IMAGE="sagemaker-ssh-test:local"
    echo "=== Building test image $IMAGE from tests/Dockerfile ==="
    docker build -q -t "$IMAGE" "$SCRIPT_DIR" >/dev/null
fi
BINARY="$REPO_ROOT/target/x86_64-unknown-linux-musl/release/sagemaker-ssh"
PASS=0
FAIL=0

run_test() {
    local name="$1"
    shift
    echo ""
    echo "=== $name ==="
    if "$@"; then
        echo "PASS: $name"
        PASS=$((PASS + 1))
    else
        echo "FAIL: $name"
        FAIL=$((FAIL + 1))
    fi
}

# Inline test scripts run under `bash -ec` so a failing command fails the
# test instead of letting a later grep pass against partial output. The
# literal `-c` argument (the one right before the script) becomes `-ec`;
# everything else, including docker `-e VAR=value` flags, passes through.
_with_errexit() {
    local a
    for a in "$@"; do
        if [ "$a" = "-c" ]; then printf '%s\0' "-ec"; else printf '%s\0' "$a"; fi
    done
}

docker_run() {
    local args=()
    while IFS= read -r -d '' a; do args+=("$a"); done < <(_with_errexit "$@")
    docker run --rm --entrypoint bash -v "$BINARY":/usr/local/bin/sagemaker-ssh "${args[@]}"
}

docker_run_root() {
    local args=()
    while IFS= read -r -d '' a; do args+=("$a"); done < <(_with_errexit "$@")
    docker run --rm --user root --entrypoint bash -v "$BINARY":/usr/local/bin/sagemaker-ssh "${args[@]}"
}

echo "=== Building sagemaker-ssh for Linux (musl) via the canonical Dockerfile ==="
if [ ! -f "$BINARY" ] || [ -n "$(find "$REPO_ROOT/src" "$REPO_ROOT/Cargo.toml" "$REPO_ROOT/Cargo.lock" "$REPO_ROOT/Dockerfile" -newer "$BINARY" -type f)" ]; then
    docker build -q --target release -t sagemaker-ssh:test "$REPO_ROOT" >/dev/null
    mkdir -p "$(dirname "$BINARY")"
    cid=$(docker create sagemaker-ssh:test /sagemaker-ssh)
    docker cp "$cid":/sagemaker-ssh "$BINARY"
    docker rm "$cid" >/dev/null
fi

# Mount scenario scripts at /scenarios so complex tests can live in their
# own files instead of escaped-to-hell inline heredocs.
docker_run_scenario() {
    local scenario="$1"
    shift
    docker run --rm --user root --entrypoint bash \
        -v "$BINARY":/usr/local/bin/sagemaker-ssh \
        -v "$REPO_ROOT/tests/scenarios":/scenarios:ro \
        "$IMAGE" "/scenarios/$scenario" "$@"
}

# ---------- configure ----------

run_test "configure: writes sshd_config directives" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        grep -q "PermitRootLogin prohibit-password" /etc/ssh/sshd_config
        grep -q "AuthenticationMethods publickey" /etc/ssh/sshd_config
        grep -q "KbdInteractiveAuthentication no" /etc/ssh/sshd_config
        grep -q "ChallengeResponseAuthentication no" /etc/ssh/sshd_config
        grep -q "AuthorizedKeysFile /etc/ssh/authorized_keys" /etc/ssh/sshd_config
        grep -q "ClientAliveInterval 15" /etc/ssh/sshd_config
        grep -q "PasswordAuthentication no" /etc/ssh/sshd_config
    '

run_test "configure: writes SSM agent config" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        test -f /etc/amazon/ssm/amazon-ssm-agent.json
        grep -q "ShareCreds" /etc/amazon/ssm/amazon-ssm-agent.json
    '

run_test "configure: writes ssm-user sudoers" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        grep -q "ssm-user ALL=(ALL) NOPASSWD:ALL" /etc/sudoers.d/ssm-agent-users
    '

run_test "configure: writes env_keep sudoers" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        grep -q "AWS_CONTAINER_CREDENTIALS_FULL_URI" /etc/sudoers.d/sagemaker-ssh-env-keep
        grep -q "AWS_REGION" /etc/sudoers.d/sagemaker-ssh-env-keep
    '

run_test "configure: creates authorized_keys.d" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        test -d /etc/ssh/authorized_keys.d
    '

run_test "configure: writes marker file" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        test -f /opt/sagemaker-ssh-helper/.ssh-configured
    '

run_test "configure: idempotent (skips on second run)" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        sagemaker-ssh configure 2>&1 | grep -q "already configured"
    '

run_test "configure: sshd -t accepts patched sshd_config" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        # sshd -t requires host keys and the privilege-separation directory
        ssh-keygen -A >/dev/null
        mkdir -p /run/sshd
        /usr/sbin/sshd -t
    '

run_test "configure: sudoers files are mode 0440" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        sagemaker-ssh configure
        mode_ssm=$(stat -c "%a" /etc/sudoers.d/ssm-agent-users)
        mode_env=$(stat -c "%a" /etc/sudoers.d/sagemaker-ssh-env-keep)
        test "$mode_ssm" = "440" || { echo "ssm-agent-users mode $mode_ssm, want 440"; exit 1; }
        test "$mode_env" = "440" || { echo "sagemaker-ssh-env-keep mode $mode_env, want 440"; exit 1; }
    '

run_test "configure: visudo -cf accepts installed sudoers" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        sagemaker-ssh configure
        visudo -cf /etc/sudoers.d/ssm-agent-users
        visudo -cf /etc/sudoers.d/sagemaker-ssh-env-keep
    '

run_test "configure: rejects malformed sudoers without installing" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        # Pre-populate a target with a known-good canary we can detect
        mkdir -p /etc/sudoers.d
        echo "# canary" > /etc/sudoers.d/canary-check
        # Remove the marker so configure runs a fresh apply, then corrupt the
        # sudoers helper by stubbing out visudo with a script that always
        # returns failure. The configure call must fail and NOT touch the
        # live file.
        rm -f /opt/sagemaker-ssh-helper/.ssh-configured
        mv /usr/sbin/visudo /usr/sbin/visudo.real
        cat > /usr/sbin/visudo << EOF
#!/bin/sh
exit 1
EOF
        chmod +x /usr/sbin/visudo
        ! sagemaker-ssh configure
        # Restore for the test summary
        mv /usr/sbin/visudo.real /usr/sbin/visudo
        # Tempfile must not survive a failed apply
        ! test -f /etc/sudoers.d/ssm-agent-users.sagemaker-ssh.tmp
        ! test -f /etc/sudoers.d/sagemaker-ssh-env-keep.sagemaker-ssh.tmp
    '

# ---------- set-owner ----------

run_test "set-owner: writes owner as sagemaker-user" \
    docker_run "$IMAGE" -c '
        sagemaker-ssh set-owner "jane.doe"
        test "$(cat /home/sagemaker-user/.sm-ssh-owner)" = "jane.doe"
    '

run_test "set-owner: idempotent (preserves first writer)" \
    docker_run "$IMAGE" -c '
        sagemaker-ssh set-owner "alice"
        sagemaker-ssh set-owner "bob"
        test "$(cat /home/sagemaker-user/.sm-ssh-owner)" = "alice"
    '

run_test "set-owner: sagemaker-user cannot write to /root" \
    docker_run "$IMAGE" -c '
        ! touch /root/test 2>/dev/null
    '

# ---------- env save ----------

run_test "env save: permissions are 0600" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        RUST_LOG=sagemaker_ssh=debug timeout 5 sagemaker-ssh start 2>&1 || true
        test -f /etc/environment
        perms=$(stat -c "%a" /etc/environment)
        test "$perms" = "600"
    '

# Stock Ubuntu /etc/environment pre-exists at 0644. OpenOptions::mode only
# applies on O_CREAT, so a truncate-write without the atomic-rename path
# would leave API keys and AWS credentials world-readable.
run_test "env save: 0644 target is force-chmod'd to 0600" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        # Simulate stock Ubuntu /etc/environment
        echo "PRE_EXISTING=yes" > /etc/environment
        chmod 0644 /etc/environment
        test "$(stat -c %a /etc/environment)" = "644"
        sagemaker-ssh configure
        timeout 5 sagemaker-ssh start 2>&1 || true
        test "$(stat -c %a /etc/environment)" = "600"
    '

run_test "env save: blocks HOME and PWD" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        timeout 5 sagemaker-ssh start 2>&1 || true
        ! grep "^HOME=" /etc/environment
        ! grep "^PWD=" /etc/environment
    '

run_test "env save: saves custom env vars" \
    docker_run_root -e SAGEMAKER_SSH_TEST_VAR="hello" "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        timeout 5 sagemaker-ssh start 2>&1 || true
        grep -q "SAGEMAKER_SSH_TEST_VAR" /etc/environment
    '

run_test "env save: START_SSH is always false" \
    docker_run_root -e START_SSH=true "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        timeout 5 sagemaker-ssh start 2>&1 || true
        grep -q "START_SSH=.false." /etc/environment
        ! grep "START_SSH=.true." /etc/environment
    '

run_test "env save: newlines stripped from values" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        sagemaker-ssh configure
        export SAGEMAKER_SSH_NEWLINE_TEST="line1
line2"
        timeout 5 sagemaker-ssh start 2>&1 || true
        # Should be on a single line (newline stripped)
        line_count=$(grep -c "SAGEMAKER_SSH_NEWLINE_TEST" /etc/environment)
        test "$line_count" = "1"
    '

# ---------- status ----------

run_test "status: reports degraded when services not running" \
    docker_run_root "$IMAGE" -c '
        ! sagemaker-ssh status
    '

# ---------- stop ----------

# `sagemaker-ssh stop` must deregister the SSM managed instance; otherwise
# repeated start/stop cycles accumulate orphan `mi-*` entries in AWS. A real
# AWS round-trip is not possible in the test container, so we stage a
# registration file and assert the deregister code path runs. The actual
# SSM API call fails without credentials, which is logged but is not a
# test failure.
run_test "stop: attempts SSM deregistration when registration file exists" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        sagemaker-ssh configure
        mkdir -p /var/lib/amazon/ssm
        echo "{\"ManagedInstanceID\": \"mi-deadbeef00000001\"}" > /var/lib/amazon/ssm/registration
        OUT=$(AWS_REGION=us-west-2 RUST_LOG=sagemaker_ssh=debug,info sagemaker-ssh stop 2>&1 || true)
        echo "$OUT"
        echo "$OUT" | grep -q "deregistering SSM managed instance"
    '

# ---------- signal / lifecycle scenarios (in helper scripts) ----------

run_test "pam_env: values round-trip cleanly into SSH session" \
    docker_run_scenario pam_env_roundtrip.sh

run_test "start: SIGTERM triggers clean exit + pidlock release" \
    docker_run_scenario sigterm_during_start.sh

run_test "pidlock: flock contention replaces previous daemon" \
    docker_run_scenario flock_contention.sh

run_test "start: SDK config built exactly once (shared across AWS calls)" \
    docker_run_scenario shared_sdk_config.sh

run_test "start: spawned children inherit START_SSH=false" \
    docker_run_scenario start_ssh_child_env.sh

run_test "stop: signals a live daemon through the pidlock" \
    docker_run_scenario stop_live_daemon.sh

run_test "stop: waits for a slow daemon and stops an orphaned agent before deregistering" \
    docker_run_scenario stop_waits_for_agent.sh

# ---------- summary ----------

echo ""
echo "================================"
echo "  PASSED: $PASS"
echo "  FAILED: $FAIL"
echo "  TOTAL:  $((PASS + FAIL))"
echo "================================"

if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
