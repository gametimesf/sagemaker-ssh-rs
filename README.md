# baseline-ssh

SSH daemon for AWS SageMaker containers via SSM Session Manager.

Replaces [sagemaker-ssh-helper](https://github.com/aws-samples/sagemaker-ssh-helper)'s 15 bash scripts, Python venv, and runtime `apt-get` calls with a single 6MB static binary that writes config files and manages process lifecycle. No network access at configuration time. No package installation at runtime.

## Why

SageMaker containers don't expose SSH ports. The standard approach (`sagemaker-ssh-helper`) tunnels SSH through AWS Systems Manager, but it:

- Runs `apt-get install openssh-server` at every container start (fails when Ubuntu mirrors are down)
- Ships a 150MB Python venv with the full SageMaker SDK
- Requires 800 LOC of bash scripts that the CLI has to patch at runtime
- Fails silently under high CPU load (Python daemon)

`baseline-ssh` solves all of these. It configures sshd via file writes, registers with SSM via the AWS SDK, and runs the agent in the foreground with proper signal handling.

## How It Works

```
SageMaker container
+------------------------------------------+
|  baseline-ssh configure                   |
|    -> patches /etc/ssh/sshd_config        |
|    -> writes SSM agent JSON config        |
|    -> creates sudoers for ssm-user        |
|                                           |
|  baseline-ssh start                       |
|    -> saves env to /etc/environment       |
|    -> starts sshd                         |
|    -> creates SSM activation (5 tags)     |
|    -> registers amazon-ssm-agent          |
|    -> runs agent in foreground            |
|    -> handles SIGTERM (targeted cleanup)  |
+------------------------------------------+
         ^
         | SSM Session Manager (HTTPS tunnel)
         v
+------------------------------------------+
|  Developer laptop                         |
|    ssh root@<instance>.studio.sagemaker   |
|    (via session-manager-plugin)           |
+------------------------------------------+
```

## Subcommands

```sh
# Configure sshd, SSM agent, and sudoers (no network, no apt)
sudo baseline-ssh configure

# Set SSH owner identity in the EFS-persisted owner file (optional when
# --owner is passed to `start`; kept here for non-LCC contexts that need
# the file populated up front).
baseline-ssh set-owner "$AWS_IAM_USER_ID"

# Start sshd + SSM agent (blocks until SIGTERM/SIGINT). --owner overrides
# the owner file; prefer it from the LCC so the daemon doesn't depend on
# EFS read visibility between the sagemaker-user who writes the file and
# the root daemon that reads it. --log-to-container-stdout sends daemon
# stdout/stderr through the container log pipe.
sudo baseline-ssh start --owner "$AWS_IAM_USER_ID" --log-to-container-stdout

# Stop sshd + SSM agent
sudo baseline-ssh stop

# Check daemon health (exit 0 = healthy, exit 1 = degraded)
baseline-ssh status

# Wait for SSH connection (training/processing jobs)
baseline-ssh wait for 600
# Signal the wait loop to stop (from remote SSH session)
baseline-ssh wait stop
```

## Dockerfile Integration

```dockerfile
COPY --from=builder /baseline-ssh /usr/local/bin/baseline-ssh
RUN echo "sagemaker-user ALL=(ALL) NOPASSWD: /usr/local/bin/baseline-ssh, /usr/bin/amazon-ssm-agent" \
    > /etc/sudoers.d/baseline-ssh && chmod 440 /etc/sudoers.d/baseline-ssh
```

### Lifecycle Configuration Script

Replaces the 39-line sagemaker-ssh-helper setup:

```bash
sudo baseline-ssh configure
sudo baseline-ssh start --owner "$AWS_IAM_USER_ID" --log-to-container-stdout &
echo "baseline-ssh started (PID: $!)"
```

Passing `--owner` directly bypasses the owner file, which otherwise
couples the daemon to EFS read visibility between the `sagemaker-user`
who writes the file and the `root` daemon that reads it (an internal ticket).
`--log-to-container-stdout` first tries to open `/proc/1/fd/1` from inside
the root daemon and duplicate both stdout and stderr there. Some SageMaker
Studio runtimes deny that procfs open even after sudo/root elevation; when
that happens the daemon logs a warning and keeps its inherited stdout/stderr.
For the Studio LCC launch path, that inherited stream is already shipped to
CloudWatch under `/aws/sagemaker/studio/.../LifecycleConfigOnStart`, so
daemon logs still avoid the old container-local file.

## Prerequisites

The Docker image must include:

| Dependency | Why |
|-----------|-----|
| `openssh-server` | `service ssh start/stop` |
| `amazon-ssm-agent` | SSM registration and agent |
| `aws` CLI v2 | Fallback role resolution via `describe-domain` |

These are installed at image build time, not at runtime.

## Security

| Property | Mechanism |
|----------|-----------|
| **No inbound ports** | All SSH tunneled through SSM (outbound HTTPS) |
| **IAM-gated access** | Users need `ssm:StartSession` permission |
| **Key-only auth** | `PasswordAuthentication no` enforced in sshd_config |
| **No static credentials** | STS temporary credentials only |
| **Env protection** | `/etc/environment` written with mode 0600 |
| **Newline sanitization** | Env var values stripped of `\n`/`\r` to prevent injection |
| **Auditable** | Every SSM instance tagged with owner, creator, timestamp, resource |

### sshd Configuration

The daemon patches sshd_config with:

```
PermitRootLogin yes           # Required: SSM agent connects as root
AuthorizedKeysFile /etc/ssh/authorized_keys  # Centralized key management
ClientAliveInterval 15        # Detect dead connections within 60s
PasswordAuthentication no     # Key-only auth, defense in depth
```

### SSM Tags

Every managed instance is tagged for discovery and ownership tracking:

| Tag | Source | Purpose |
|-----|--------|---------|
| `SSHOwner` | `set-owner` argument | Instance discovery by owner |
| `SSHCreator` | `sts:GetCallerIdentity` | Cryptographic attribution |
| `SSHTimestamp` | Unix epoch at registration | Age tracking, LRU ordering |
| `SSHResourceName` | SageMaker metadata | Resource identification |
| `SSHResourceArn` | SageMaker metadata | Resource type filtering |

## Project Structure

```
src/
  main.rs        CLI parsing and subcommand dispatch
  agent.rs       Daemon lifecycle orchestration, signal handling, cleanup
  configure.rs   sshd_config patching, SSM config, sudoers, env_keep
  env.rs         /etc/environment persistence (0600, blocklist, sanitization)
  metadata.rs    SageMaker resource detection (Studio, Training, Processing, Transform)
  owner.rs       Owner identity (atomic create, EFS persistence)
  pidlock.rs     PID file lock (prevents concurrent daemon instances)
  sshd.rs        OpenSSH server start/stop
  ssm.rs         SSM activation, agent registration, instance deregistration
  aws.rs         Region detection, IAM role suffix extraction
  tags.rs        SSM tag key constants
  wait.rs        Training/processing job wait-for-connection
tests/
  container.sh   Docker-based integration tests
```

## Development

```sh
cargo test

# Strict linting
cargo clippy --all-targets -- -D warnings

# Cross-compile for Linux (SageMaker containers)
cargo build --release --target x86_64-unknown-linux-musl

# Run container integration tests (requires Docker + ECR login)
./tests/container.sh
```

### Logging

Set `RUST_LOG=baseline_ssh=debug` for verbose diagnostic output. All log lines use structured tracing fields for CloudWatch Logs Insights queries:

```
2026-04-16T19:35:16Z  INFO owner="jacob.beaudin" resolved instance owner
2026-04-16T19:35:16Z  INFO region="us-west-2" using AWS region
2026-04-16T19:35:17Z  INFO role="my-execution-role" using IAM role for SSM activation
2026-04-16T19:35:18Z  INFO activation_id="abc-123" SSM activation created
2026-04-16T19:35:19Z  INFO pid=42 SSM agent started
```

## Edge Cases Handled

- **Concurrent start**: PID file lock prevents races. Stale locks from dead processes are cleaned up.
- **Early SIGTERM**: Signal handlers registered before sshd start, so SIGTERM during SSM activation triggers clean shutdown.
- **Failed registration**: If SSM activation succeeds but agent registration fails, sshd is stopped and PID lock released.
- **Reentrant start**: Kills any existing SSM agent before re-registering.
- **Malformed metadata**: Distinguishes file-not-found (debug log, skip) from corrupt JSON (warn, skip).
- **Owner file race**: Uses `O_CREAT|O_EXCL` for atomic first-writer-wins semantics on EFS.
- **Env injection**: Newlines and carriage returns stripped from values before writing `/etc/environment`.

## License

Proprietary. Copyright Gametime United, Inc.
