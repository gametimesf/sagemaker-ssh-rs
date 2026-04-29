#!/bin/bash
# Scenario: every AWS call site shares the single `SdkConfig` built in
# `agent::run_daemon` after region detection. Each `start` must emit
# `marker="shared_sdk_config_built"` exactly once — duplicate emissions mean
# a call site has regressed to constructing its own SDK config, which
# re-walks the credential provider chain and rebuilds the HTTP client for
# no benefit.
#
# Invariant under test: the optimization from Pass 1 (collapse three
# `aws_config::defaults(...).load().await` sites into one `aws::load_sdk_config`)
# stays collapsed.
set -euxo pipefail

apt-get update -qq
apt-get install -y -qq openssh-server sudo >/dev/null

baseline-ssh configure

# Launch start with no AWS credentials. It will reach SSM activation and
# fail at sts:GetCallerIdentity. That's fine — by the time we get there
# `load_sdk_config` has already run once and the marker is in the log.
#
# --owner is required (an internal ticket): otherwise the daemon errors at owner
# resolution before it ever loads the SDK config, and the test would
# trivially pass with zero markers instead of the required one.
RUST_LOG=baseline_ssh=info baseline-ssh start --owner "test.user" >/tmp/start.log 2>&1 &
DAEMON_PID=$!

# Wait for the marker to appear, or the daemon to exit. Either is fine —
# we just need the load to have occurred at least once.
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    grep -q "shared_sdk_config_built" /tmp/start.log && break
    kill -0 $DAEMON_PID 2>/dev/null || break
    sleep 0.5
done

# Daemon will exit on its own when SSM activation fails. Don't SIGTERM it —
# we want the log line count to reflect the natural shutdown path
# (`deregister_instance` is a no-op when no registration file exists, so
# it won't emit a second marker).
EXIT_CODE=0
wait $DAEMON_PID || EXIT_CODE=$?
echo "daemon exited with code $EXIT_CODE"

# Assert the marker appears exactly once. Two means a regression to
# per-callsite SDK config loading; zero means the optimization landed but
# the marker line was deleted.
COUNT=$(grep -c "shared_sdk_config_built" /tmp/start.log || true)
if [ "$COUNT" != "1" ]; then
    echo "FAIL: expected exactly one shared_sdk_config_built marker, got $COUNT"
    echo "--- /tmp/start.log ---"
    cat /tmp/start.log
    exit 1
fi

echo "OK: SdkConfig built exactly once during start"
