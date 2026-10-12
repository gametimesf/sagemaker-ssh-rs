#!/bin/bash
# Scenario: values saved to /etc/environment round-trip cleanly through
# pam_env into an interactive SSH session.
#
# pam_env strips one matching outer pair of `'..'` or `".."` but does NOT
# evaluate shell escapes, so a single-quote-plus-shell-escape form
# (`KEY='it'\''s'`) would leave the literal `'\''` sequence visible in the
# SSH session's environment. Stripping both quote characters before
# writing + wrapping in double quotes keeps the value intact.
set -euxo pipefail

apt-get update -qq
apt-get install -y -qq openssh-server libpam-modules netcat-openbsd >/dev/null

# Ensure pam_env runs for sshd sessions and reads /etc/environment.
if ! grep -q "^session.*pam_env.so.*readenv=1.*/etc/environment" /etc/pam.d/sshd; then
    echo "session required pam_env.so readenv=1 envfile=/etc/environment" >> /etc/pam.d/sshd
fi

# The bug-triggering value contains an apostrophe AND a double quote.
# After the fix both are stripped from the value.
export SAGEMAKER_SSH_PAM_TEST="its a double quote test"
export SAGEMAKER_SSH_PAM_APOS="it's an apostrophe"
export SAGEMAKER_SSH_PAM_MIXED='it'\''s "mixed"'

sagemaker-ssh configure

# `sagemaker-ssh start` will fail at SSM activation (no AWS creds in the test
# container), but env::save and sshd::start run first. Timeout + ||true so
# we don't fail the test on the expected SSM failure.
#
# --owner bypasses the owner file that isn't present in this
# test container. Without it the daemon errors at owner
# resolution, which still runs AFTER env::save+sshd::start so /etc/environment
# would still be written — but passing --owner keeps the test deterministic
# about what it's exercising.
timeout 10 sagemaker-ssh start --owner "test.user" >/tmp/start.log 2>&1 || true

# /etc/environment must not contain the old shell-escape artefact.
if grep -q "'\\\\''" /etc/environment; then
    echo "FAIL: /etc/environment still contains shell-escape artefact"
    cat /etc/environment
    exit 1
fi

# /etc/environment must be mode 0600 even if it pre-existed.
mode=$(stat -c "%a" /etc/environment)
[ "$mode" = "600" ] || { echo "FAIL: /etc/environment mode is $mode, want 600"; exit 1; }

# Bring sshd up on port 2222 so we can SSH in and read env through pam_env.
ssh-keygen -A >/dev/null
mkdir -p /run/sshd

# Generate a client keypair and install it as the root authorized key.
ssh-keygen -t ed25519 -f /tmp/id_test -N '' -q
mkdir -p /root/.ssh
cat /tmp/id_test.pub > /root/.ssh/authorized_keys
chmod 700 /root/.ssh
chmod 600 /root/.ssh/authorized_keys

# Override the daemon's central authorized_keys path for this test so the
# key we just installed is picked up. The daemon writes
# AuthorizedKeysFile /etc/ssh/authorized_keys, but we can put the key there too.
cp /tmp/id_test.pub /etc/ssh/authorized_keys
chmod 600 /etc/ssh/authorized_keys

# Start sshd on 2222 (non-default so we don't conflict with anything).
/usr/sbin/sshd -p 2222 -E /tmp/sshd.log

# Wait up to 5s for sshd to bind.
for _ in 1 2 3 4 5; do nc -z 127.0.0.1 2222 && break; sleep 1; done

# Fetch values via SSH. Note: pam_env produces them as real env vars, so
# the SSH command sees them without us re-exporting anything.
RESULT=$(ssh -i /tmp/id_test \
    -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null \
    -o LogLevel=ERROR \
    -p 2222 root@127.0.0.1 \
    'printf "A=%s\nB=%s\nC=%s\n" "$SAGEMAKER_SSH_PAM_TEST" "$SAGEMAKER_SSH_PAM_APOS" "$SAGEMAKER_SSH_PAM_MIXED"')

echo "SSH saw:"
echo "$RESULT"

# After the fix, quote chars are stripped but the rest of the value survives.
echo "$RESULT" | grep -q '^A=its a double quote test$' || {
    echo "FAIL: double-quote value mangled"
    exit 1
}
echo "$RESULT" | grep -q '^B=its an apostrophe$' || {
    echo "FAIL: apostrophe value mangled"
    exit 1
}
echo "$RESULT" | grep -q '^C=its mixed$' || {
    echo "FAIL: mixed-quote value mangled"
    exit 1
}

# Crucial: the literal shell-escape artefact must never reach the SSH session.
if echo "$RESULT" | grep -q "'\\\\''"; then
    echo "FAIL: shell-escape artefact leaked into SSH session"
    exit 1
fi

echo "OK: pam_env round-trip clean"
