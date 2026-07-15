#!/bin/bash
# Container integration test for baseline-ssh daemon.
#
# Builds the daemon for Linux, runs it inside the base image,
# and verifies all subcommands produce the expected results.
#
# Prerequisites:
#   - Docker with base image pulled (ECR login)
#   - Rust musl target (installed by this script)
#
# Usage:
#   ./tests/container.sh
#
# Set BASELINE_SSH_IMAGE to override the test image (default: the base image:v0.6.0-cpu).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
IMAGE="${BASELINE_SSH_IMAGE:-registry.example.com/base-image:v0.6.0-cpu}"
BINARY="$REPO_ROOT/target/x86_64-unknown-linux-musl/release/baseline-ssh"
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

docker_run() {
    docker run --rm --entrypoint bash -v "$BINARY":/usr/local/bin/baseline-ssh "$@"
}

docker_run_root() {
    docker run --rm --user root --entrypoint bash -v "$BINARY":/usr/local/bin/baseline-ssh "$@"
}

echo "=== Building baseline-ssh for Linux (musl) ==="
if [ ! -f "$BINARY" ] || [ "$REPO_ROOT/src" -nt "$BINARY" ]; then
    # Image version tracks rust-toolchain.toml so edition 2024 etc. are available.
    docker run --rm -v "$REPO_ROOT":/src -w /src rust:1.94.1-slim-bookworm \
        bash -c "rustup target add x86_64-unknown-linux-musl && \
                 apt-get update && apt-get install -y musl-tools && \
                 cargo build --release --target x86_64-unknown-linux-musl"
fi

# Mount scenario scripts at /scenarios so complex tests can live in their
# own files instead of escaped-to-hell inline heredocs.
docker_run_scenario() {
    local scenario="$1"
    shift
    docker run --rm --user root --entrypoint bash \
        -v "$BINARY":/usr/local/bin/baseline-ssh \
        -v "$REPO_ROOT/tests/scenarios":/scenarios:ro \
        "$IMAGE" "/scenarios/$scenario" "$@"
}

# ---------- configure ----------

run_test "configure: writes sshd_config directives" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        grep -q "PermitRootLogin yes" /etc/ssh/sshd_config
        grep -q "AuthorizedKeysFile /etc/ssh/authorized_keys" /etc/ssh/sshd_config
        grep -q "ClientAliveInterval 15" /etc/ssh/sshd_config
        grep -q "PasswordAuthentication no" /etc/ssh/sshd_config
    '

run_test "configure: writes SSM agent config" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        test -f /etc/amazon/ssm/amazon-ssm-agent.json
        grep -q "ShareCreds" /etc/amazon/ssm/amazon-ssm-agent.json
    '

run_test "configure: writes ssm-user sudoers" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        grep -q "ssm-user ALL=(ALL) NOPASSWD:ALL" /etc/sudoers.d/ssm-agent-users
    '

run_test "configure: writes env_keep sudoers" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        grep -q "AWS_CONTAINER_CREDENTIALS_FULL_URI" /etc/sudoers.d/baseline-ssh-env-keep
        grep -q "AWS_REGION" /etc/sudoers.d/baseline-ssh-env-keep
    '

run_test "configure: creates authorized_keys.d" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        test -d /etc/ssh/authorized_keys.d
    '

run_test "configure: writes marker file" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        test -f /opt/sagemaker-ssh-helper/.ssh-configured
    '

run_test "configure: idempotent (skips on second run)" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        baseline-ssh configure 2>&1 | grep -q "already configured"
    '

run_test "configure: sshd -t accepts patched sshd_config" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        # sshd -t requires host keys and the privilege-separation directory
        ssh-keygen -A >/dev/null
        mkdir -p /run/sshd
        /usr/sbin/sshd -t
    '

run_test "configure: sudoers files are mode 0440" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        baseline-ssh configure
        mode_ssm=$(stat -c "%a" /etc/sudoers.d/ssm-agent-users)
        mode_env=$(stat -c "%a" /etc/sudoers.d/baseline-ssh-env-keep)
        test "$mode_ssm" = "440" || { echo "ssm-agent-users mode $mode_ssm, want 440"; exit 1; }
        test "$mode_env" = "440" || { echo "baseline-ssh-env-keep mode $mode_env, want 440"; exit 1; }
    '

run_test "configure: visudo -cf accepts installed sudoers" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        baseline-ssh configure
        visudo -cf /etc/sudoers.d/ssm-agent-users
        visudo -cf /etc/sudoers.d/baseline-ssh-env-keep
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
        ! baseline-ssh configure
        # Restore for the test summary
        mv /usr/sbin/visudo.real /usr/sbin/visudo
        # Tempfile must not survive a failed apply
        ! test -f /etc/sudoers.d/ssm-agent-users.baseline-ssh.tmp
        ! test -f /etc/sudoers.d/baseline-ssh-env-keep.baseline-ssh.tmp
    '

# ---------- set-owner ----------

run_test "set-owner: writes owner as sagemaker-user" \
    docker_run "$IMAGE" -c '
        baseline-ssh set-owner "jacob.beaudin"
        test "$(cat /home/sagemaker-user/.sm-ssh-owner)" = "jacob.beaudin"
    '

run_test "set-owner: idempotent (preserves first writer)" \
    docker_run "$IMAGE" -c '
        baseline-ssh set-owner "alice"
        baseline-ssh set-owner "bob"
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
        baseline-ssh configure
        RUST_LOG=baseline_ssh=debug timeout 5 baseline-ssh start 2>&1 || true
        test -f /etc/environment
        perms=$(stat -c "%a" /etc/environment)
        test "$perms" = "600"
    '

# Stock Ubuntu /etc/environment pre-exists at 0644. OpenOptions::mode only
# applies on O_CREAT, so a truncate-write without the atomic-rename path
# would leave API keys / AWS creds / CodeArtifact tokens world-readable.
run_test "env save: 0644 target is force-chmod'd to 0600" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        # Simulate stock Ubuntu /etc/environment
        echo "PRE_EXISTING=yes" > /etc/environment
        chmod 0644 /etc/environment
        test "$(stat -c %a /etc/environment)" = "644"
        baseline-ssh configure
        timeout 5 baseline-ssh start 2>&1 || true
        test "$(stat -c %a /etc/environment)" = "600"
    '

run_test "env save: blocks HOME and PWD" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        timeout 5 baseline-ssh start 2>&1 || true
        ! grep "^HOME=" /etc/environment
        ! grep "^PWD=" /etc/environment
    '

run_test "env save: saves custom env vars" \
    docker_run_root -e BASELINE_TEST_VAR="hello" "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        timeout 5 baseline-ssh start 2>&1 || true
        grep -q "BASELINE_TEST_VAR" /etc/environment
    '

run_test "env save: START_SSH is always false" \
    docker_run_root -e START_SSH=true "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        timeout 5 baseline-ssh start 2>&1 || true
        grep -q "START_SSH=.false." /etc/environment
        ! grep "START_SSH=.true." /etc/environment
    '

run_test "env save: newlines stripped from values" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        export BASELINE_NEWLINE_TEST="line1
line2"
        timeout 5 baseline-ssh start 2>&1 || true
        # Should be on a single line (newline stripped)
        line_count=$(grep -c "BASELINE_NEWLINE_TEST" /etc/environment)
        test "$line_count" = "1"
    '

# ---------- status ----------

run_test "status: reports degraded when services not running" \
    docker_run_root "$IMAGE" -c '
        ! baseline-ssh status
    '

# ---------- stop ----------

# `baseline-ssh stop` must deregister the SSM managed instance; otherwise
# repeated start/stop cycles accumulate orphan `mi-*` entries in AWS. A real
# AWS round-trip is not possible in the test container, so we stage a
# registration file and assert the deregister code path runs. The actual
# SSM API call fails without credentials, which is logged but is not a
# test failure.
run_test "stop: attempts SSM deregistration when registration file exists" \
    docker_run_root "$IMAGE" -c '
        apt-get update -qq && apt-get install -y -qq openssh-server sudo >/dev/null 2>&1
        baseline-ssh configure
        mkdir -p /var/lib/amazon/ssm
        echo "{\"ManagedInstanceID\": \"mi-deadbeef00000001\"}" > /var/lib/amazon/ssm/registration
        OUT=$(AWS_REGION=us-west-2 RUST_LOG=baseline_ssh=debug,info baseline-ssh stop 2>&1 || true)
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

# ---------- wait ----------

run_test "wait: stop signal detected" \
    docker_run "$IMAGE" -c '
        baseline-ssh wait for 30 &
        WAIT_PID=$!
        sleep 1
        baseline-ssh wait stop
        wait $WAIT_PID
        test $? -eq 0
    '

run_test "wait: times out correctly" \
    docker_run "$IMAGE" -c '
        START=$(date +%s)
        baseline-ssh wait for 2
        END=$(date +%s)
        ELAPSED=$((END - START))
        test $ELAPSED -ge 2
        test $ELAPSED -le 4
    '

run_test "wait: stale signal file does not cause immediate exit" \
    docker_run "$IMAGE" -c '
        # Create stale signal file
        touch /tmp/baseline-ssh-wait-stopped
        # Wait should clean it up and then timeout (not instant exit)
        START=$(date +%s)
        baseline-ssh wait for 2
        END=$(date +%s)
        ELAPSED=$((END - START))
        test $ELAPSED -ge 2
    '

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
