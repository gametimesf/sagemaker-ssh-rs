# baseline-ssh

Secure SSH access to AWS SageMaker instances via SSM Session Manager. A Rust replacement for [sagemaker-ssh-helper](https://github.com/aws-samples/sagemaker-ssh-helper).

## What is this?

SageMaker instances (Studio, training jobs, processing jobs, etc.) don't expose SSH ports. `baseline-ssh` provides SSH access by tunneling through [AWS Systems Manager Session Manager](https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager.html) -- no open inbound ports, no static credentials, IAM-gated access only.

It replaces ~15 bash scripts and a Python package (~800 LOC + 150MB venv) with two static binaries under 10MB each.

## Architecture

```
Developer laptop                          SageMaker container
+-----------------------+                 +---------------------------+
| baseline-ssh-proxy    |                 | baseline-ssh (daemon)     |
|                       |   SSM Session   |                           |
|  setup  -> key xfer --+-----via SSM---->|  configure -> sshd_config |
|  tunnel -> aws ssm    |   (HTTPS)       |  start     -> sshd + SSM |
|            start-     |                 |               agent       |
|            session    |<---SSH over---->|                           |
|                       |    SSM tunnel   |                           |
+-----------------------+                 +---------------------------+
```

**Two binaries:**

| Binary | Runs on | Purpose |
|--------|---------|---------|
| `baseline-ssh` | SageMaker container | Configures sshd, registers with SSM, manages agent lifecycle |
| `baseline-ssh-proxy` | Developer laptop | Resolves instances, manages SSH keys, provides SSH ProxyCommand |

**Two-phase connection:**

1. **`setup`** -- Run once. Generates an ECDSA keypair, resolves the SSM instance, transfers the public key via SSM RunCommand.
2. **`tunnel`** -- SSH ProxyCommand. Pure `exec` into `aws ssm start-session`. No API calls, fast enough for VS Code's multiple parallel SSH channels.

## Prerequisites

- [AWS CLI v2](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-install.html)
- [Session Manager Plugin](https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html) (`brew install session-manager-plugin` on macOS)
- AWS credentials with `ssm:StartSession` permission on the target managed instance

## Installation

### From source

```sh
cargo install --path crates/proxy   # installs baseline-ssh-proxy
```

For the daemon (Linux container only):

```sh
cargo install --path crates/daemon  # installs baseline-ssh
```

### Cross-compile for Linux (musl)

```sh
cargo build --release --target x86_64-unknown-linux-musl -p baseline-ssh
```

## Usage

### Proxy (developer laptop)

```sh
# Resolve an FQDN to an SSM instance ID
baseline-ssh-proxy resolve default.my-space.d-abc123.studio.sagemaker

# Setup: generate key, transfer to instance, print instance ID
baseline-ssh-proxy setup default.my-space.d-abc123.studio.sagemaker

# Tunnel: SSH ProxyCommand (exec's into aws ssm start-session)
baseline-ssh-proxy tunnel mi-01234567890abcdef

# List all SSH-enabled SSM instances
baseline-ssh-proxy list
baseline-ssh-proxy list --type studio --owner janedoe

# Cleanup stale offline instances
baseline-ssh-proxy cleanup --older-than-days 7 --yes
```

### Daemon (inside SageMaker container)

```sh
# Configure sshd and SSM agent (idempotent)
sudo baseline-ssh configure

# Set SSH owner identity
baseline-ssh set-owner "$AWS_IAM_USER_ID"

# Start sshd + SSM agent (blocks until signal)
sudo baseline-ssh start

# For training/processing jobs: wait for SSH connection
baseline-ssh wait for 600
# From remote: signal the wait loop to stop
baseline-ssh wait stop
```

### SSH Config

Add to `~/.ssh/config`:

```
Host *.sagemaker
    User root
    IdentityFile ~/.ssh/sagemaker-ssh-gw
    IdentitiesOnly yes
    ProxyCommand baseline-ssh-proxy connect %h
    StrictHostKeyChecking no
    UserKnownHostsFile /dev/null
    ConnectTimeout 120
    ServerAliveInterval 15
    ServerAliveCountMax 8
```

Then connect directly — no manual setup step needed:

```sh
ssh default.my-space.d-abc123.studio.sagemaker
```

The `connect` command handles everything: key generation, instance resolution, key
transfer, and SSM tunnel. It caches the instance ID locally so VS Code / Cursor's
parallel SSH channels don't repeat the expensive setup API calls.

### Dockerfile Integration

```dockerfile
COPY --from=builder /baseline-ssh /usr/local/bin/baseline-ssh
RUN echo "sagemaker-user ALL=(ALL) NOPASSWD: /usr/local/bin/baseline-ssh, /usr/bin/amazon-ssm-agent" \
    > /etc/sudoers.d/baseline-ssh
```

Lifecycle script (replaces the 39-line bash setup):

```bash
sudo baseline-ssh configure
[ -n "${AWS_IAM_USER_ID:-}" ] && baseline-ssh set-owner "$AWS_IAM_USER_ID"
sudo baseline-ssh start &
```

## FQDN Format

Instance addressing uses dot-separated FQDNs ending in `.sagemaker`:

| Format | Example |
|--------|---------|
| `app.space.domain.type.sagemaker` | `default.my-space.d-abc123.studio.sagemaker` |
| `app.domain.type.sagemaker` | `default.d-abc123.studio.sagemaker` |
| `app.type.sagemaker` | `my-job.training.sagemaker` |
| `type.sagemaker` | `studio.sagemaker` (list only) |

Supported resource types: `studio`, `training`, `processing`, `transform`, `inference`, `notebook`

## Configuration

Optional config file at `~/.config/baseline-ssh/config.toml`:

```toml
[domains.production]
domain_id = "d-abc123"
account_id = "123456789012"
region = "us-west-2"

[ssh]
key_path = "~/.ssh/sagemaker-ssh-gw"
key_ttl_minutes = 60

[proxy]
resolve_timeout_seconds = 300
resolve_retry_interval_seconds = 10
```

When the config file is absent, compiled-in defaults are used.

## Cross-Account Access

When the target SageMaker domain is in a different AWS account, the proxy automatically assumes a cross-account IAM role (`baseline-ssm-access`) via STS. This is skipped when:

- Already in the target account
- `MLCTL_DISABLE_ASSUME_ROLE` environment variable is set

## How It Works

### Security Model

- **Transport**: All traffic tunneled through SSM Session Manager (outbound HTTPS only, no open inbound ports)
- **Authentication**: IAM-gated -- users need `ssm:StartSession` permission; SSH uses ephemeral ECDSA keys
- **Key lifecycle**: Keys generated fresh per setup, reused within a configurable TTL (default 60 min), transferred via SSM RunCommand
- **Auditability**: Every SSM managed instance is tagged with owner, creator, timestamp, resource name, and resource ARN

### Instance Discovery

The proxy finds target instances by querying SSM's `DescribeInstanceInformation` API and matching against five tags (`SSHOwner`, `SSHCreator`, `SSHTimestamp`, `SSHResourceName`, `SSHResourceArn`) set during daemon registration. For Studio instances, the resource ARN is additionally filtered by domain ID and space name.

### Error Messages

The proxy produces actionable error messages with hints and CloudWatch log URLs:

```
error: no SSM instance found for default.my-space.d-abc123.studio.sagemaker
  hint: Is the JupyterLab instance running? Run: the client jupyter start
  logs: https://console.aws.amazon.com/cloudwatch/home?region=us-west-2#logsV2:log-groups/log-group/$252Faws$252Fsagemaker$252Fstudio
```

## Project Structure

```
crates/
  shared/     # Library: FQDN parsing, AWS helpers, config, tag constants
  proxy/      # Binary: baseline-ssh-proxy (developer laptop)
  daemon/     # Binary: baseline-ssh (SageMaker container)
```

## Development

```sh
# Run all tests
cargo test

# Run with clippy lints
cargo clippy --all-targets

# Build release binaries
cargo build --release
```

## License

Proprietary. Copyright Gametime United, Inc.
