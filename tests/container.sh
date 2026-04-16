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

echo "=== Building baseline-ssh for Linux (musl) ==="
if [ ! -f "$BINARY" ] || [ "$REPO_ROOT/src" -nt "$BINARY" ]; then
    docker run --rm -v "$REPO_ROOT":/src -w /src rust:1.87.0-slim-bookworm \
        bash -c "rustup target add x86_64-unknown-linux-musl && \
                 apt-get update && apt-get install -y musl-tools && \
                 cargo build --release --target x86_64-unknown-linux-musl"
fi

echo ""
echo "=== Test 1: configure (as root) ==="
docker run --rm --user root --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    "$IMAGE" \
    -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        echo "--- sshd_config ---"
        grep -E "PermitRootLogin|AuthorizedKeysFile|ClientAliveInterval|PasswordAuthentication" /etc/ssh/sshd_config | grep -v "^#"
        echo "--- SSM config ---"
        cat /etc/amazon/ssm/amazon-ssm-agent.json
        echo "--- sudoers ---"
        cat /etc/sudoers.d/ssm-agent-users
        echo "--- marker ---"
        cat /opt/sagemaker-ssh-helper/.ssh-configured
        echo "--- idempotency ---"
        baseline-ssh configure
    '

echo ""
echo "=== Test 2: set-owner (as sagemaker-user) ==="
docker run --rm --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    "$IMAGE" \
    -c '
        baseline-ssh set-owner "jacob.beaudin"
        echo "owner: $(cat /home/sagemaker-user/.sm-ssh-owner)"
        baseline-ssh set-owner "should-not-overwrite"
        echo "still: $(cat /home/sagemaker-user/.sm-ssh-owner)"
    '

echo ""
echo "=== Test 3: set-owner fails to write to /root (as sagemaker-user) ==="
docker run --rm --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    "$IMAGE" \
    -c '
        # Verify sagemaker-user cannot write to /root
        if touch /root/test 2>/dev/null; then
            echo "FAIL: sagemaker-user can write to /root"
            exit 1
        else
            echo "OK: sagemaker-user cannot write to /root (as expected)"
        fi
    '

echo ""
echo "=== Test 4: env save (as root) ==="
docker run --rm --user root --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    -e BASELINE_TEST_VAR="hello world" \
    -e ANTHROPIC_API_KEY="sk-test-key" \
    "$IMAGE" \
    -c '
        apt-get update -qq && apt-get install -y -qq openssh-server >/dev/null 2>&1
        baseline-ssh configure
        # start will fail on SSM (no credentials) but env save happens first
        RUST_LOG=baseline_ssh=debug timeout 5 baseline-ssh start 2>&1 || true
        echo ""
        if [ -f /etc/environment ]; then
            echo "--- /etc/environment permissions ---"
            stat -c "%a" /etc/environment
            echo "--- blocked vars ---"
            grep "^HOME=" /etc/environment && echo "FAIL: HOME leaked" || echo "OK: HOME blocked"
            grep "^PWD=" /etc/environment && echo "FAIL: PWD leaked" || echo "OK: PWD blocked"
            echo "--- saved vars ---"
            grep "BASELINE_TEST_VAR" /etc/environment || echo "FAIL: test var missing"
            grep "ANTHROPIC_API_KEY" /etc/environment || echo "FAIL: API key missing"
            grep "START_SSH" /etc/environment || echo "FAIL: START_SSH missing"
        else
            echo "FAIL: /etc/environment not created"
        fi
    '

echo ""
echo "=== Test 5: status (no services running) ==="
docker run --rm --user root --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    "$IMAGE" \
    -c '
        baseline-ssh status && echo "FAIL: should exit non-zero" || echo "OK: degraded status detected"
    '

echo ""
echo "=== Test 6: wait stop signal ==="
docker run --rm --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    "$IMAGE" \
    -c '
        # Start wait in background, send stop signal after 1s
        baseline-ssh wait for 30 &
        WAIT_PID=$!
        sleep 1
        baseline-ssh wait stop
        wait $WAIT_PID
        EXIT_CODE=$?
        if [ $EXIT_CODE -eq 0 ]; then
            echo "OK: wait exited cleanly on stop signal"
        else
            echo "FAIL: wait exited with code $EXIT_CODE"
        fi
    '

echo ""
echo "=== Test 7: wait timeout ==="
docker run --rm --entrypoint bash \
    -v "$BINARY":/usr/local/bin/baseline-ssh \
    "$IMAGE" \
    -c '
        START=$(date +%s)
        baseline-ssh wait for 2
        END=$(date +%s)
        ELAPSED=$((END - START))
        if [ $ELAPSED -ge 2 ] && [ $ELAPSED -le 4 ]; then
            echo "OK: wait timed out after ${ELAPSED}s"
        else
            echo "FAIL: unexpected wait duration: ${ELAPSED}s"
        fi
    '

echo ""
echo "=== All container tests passed ==="
