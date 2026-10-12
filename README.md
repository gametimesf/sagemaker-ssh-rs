# sagemaker-ssh

SSH into your own SageMaker Studio container through AWS Systems Manager
Session Manager, from a single static binary under 10 MB.

`sagemaker-ssh` is a Rust reimplementation of the **container-side daemon**
of [sagemaker-ssh-helper](https://github.com/aws-samples/sagemaker-ssh-helper):
the part that configures `sshd`, registers the container as an SSM managed
instance, tags it so you can find it, runs the SSM agent in the foreground,
and deregisters on shutdown. It writes config files and manages processes. No
network access at configuration time. No package installation at runtime.

## Scope

This project reimplements only the scripts that run inside the container:

| sagemaker-ssh-helper piece | Here |
|---|---|
| `sm-ssh-ide configure` (sshd, SSM agent config, sudoers) | `sagemaker-ssh configure` |
| `sm-init-ssm` (activation, registration, tagging) | `sagemaker-ssh start` |
| `sm-save-env` (environment into SSH sessions) | `sagemaker-ssh start` |
| `sm-ssh-ide start` / `stop` / `status` | `start` / `stop` / `status` |

It does **not** include the laptop side: the SSH `ProxyCommand` wrapper, key
upload, or instance discovery. Those are a few lines of `aws` CLI (see
[Connecting](#connecting)) or whatever internal tooling you already have. It
also does not include the Python SDK wrappers for training, processing, and
batch transform jobs; this daemon is for Studio apps.

## Why rewrite it

The original helper is a solid piece of work and ran in production at
[Gametime](https://gametime.co) for a long time. Three of its design
assumptions eventually failed, two of them as incidents:

- **It runs `apt-get install openssh-server` at every container start.** On
  2026-04-16 the Ubuntu archive served inconsistent package indexes during a
  mirror sync (`File has unexpected size ... Mirror sync in progress?`). The
  lifecycle script runs with `set -e`, so every notebook start for several
  hours failed or hung into SageMaker's five-minute lifecycle timeout, with no
  change on the operator's side. One engineer saw eight failures in a row
  across four instance types.
- **The daemon is Python, inside a venv that ships the full SageMaker SDK.**
  On 2026-03-16 a CPU-saturated notebook stopped answering SSH handshakes
  (`Connection timed out during banner exchange`), and over the next hour the
  SSM agent stopped responding too. The only way back in was to stop the
  notebook.
- **Around 800 lines of bash** that downstream tooling had to patch at
  runtime to fit the image, which made every upgrade of the helper a merge.

The rewrite keeps the same on-disk contract (owner file, marker file, SSM tag
keys) so existing images and tooling keep working, and replaces everything
else with one binary that:

- configures `sshd` by patching `sshd_config`, with no package manager
- talks to SSM, STS, and SageMaker through the AWS SDK, with no `aws` CLI
- runs `amazon-ssm-agent` in the foreground with real signal handling, and
  exits (after deregistering) if the agent dies, so a supervisor can restart it
- deregisters its managed instance on `SIGTERM`, `SIGINT`, or `stop`
- snapshots its environment to `/etc/environment` at mode 0600 so SSH
  sessions inherit the variables the daemon was started with

Measured on the first production rollout, same base image before and after:

| | Before | After |
|---|---|---|
| Image size | 5.5 GB | 2.5 GB |
| Notebook start to ready | 5 min 26 s | 2 min 13 s |
| SSH configure step | 40 to 60 s, network-bound | under 1 s, no network |

## How it works

```
SageMaker Studio container
+------------------------------------------+
|  sagemaker-ssh configure                  |
|    -> patches /etc/ssh/sshd_config        |
|    -> writes SSM agent JSON config        |
|    -> creates sudoers for ssm-user        |
|                                           |
|  sagemaker-ssh start --owner <you>        |
|    -> saves env to /etc/environment       |
|    -> starts sshd                         |
|    -> creates SSM activation (5 tags)     |
|    -> registers amazon-ssm-agent          |
|    -> runs agent in foreground            |
|    -> SIGTERM: deregisters, stops sshd    |
+------------------------------------------+
         ^
         | SSM Session Manager (outbound HTTPS only)
         v
+------------------------------------------+
|  Developer laptop                         |
|    ssh root@mi-0123...                    |
|    ProxyCommand aws ssm start-session     |
+------------------------------------------+
```

## Install

Download the release tarball and verify its checksum:

```sh
VERSION=v1.0.0
curl -fsSLO "https://github.com/gametimesf/sagemaker-ssh-rs/releases/download/$VERSION/sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz"
curl -fsSLO "https://github.com/gametimesf/sagemaker-ssh-rs/releases/download/$VERSION/sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz.sha256"
sha256sum -c sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz.sha256
tar xzf sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz
```

Or copy the binary from the release image in your Dockerfile:

```dockerfile
FROM ghcr.io/gametimesf/sagemaker-ssh-rs:v1.0.0 AS sagemaker-ssh
FROM your-sagemaker-studio-image
COPY --from=sagemaker-ssh /sagemaker-ssh /usr/local/bin/sagemaker-ssh
RUN echo "sagemaker-user ALL=(ALL) NOPASSWD: /usr/local/bin/sagemaker-ssh" \
    > /etc/sudoers.d/sagemaker-ssh && chmod 440 /etc/sudoers.d/sagemaker-ssh
```

The image must already contain, installed at build time, never at runtime:

| Package | Why |
|---|---|
| `openssh-server` | `service ssh start` / `stop` |
| `amazon-ssm-agent` | registration and the foreground agent |
| `sudo` | `visudo -cf` validates every sudoers file before install |
| `procps` | `pgrep` / `pkill` for health checks and agent cleanup |
| `init-system-helpers` (the `service` command) | present on Debian and Ubuntu bases |

PAM must read `/etc/environment` for sshd sessions, which stock Ubuntu does
through `pam_env` in `/etc/pam.d/sshd`.

### Lifecycle configuration script

SageMaker Studio runs a [lifecycle configuration](https://docs.aws.amazon.com/sagemaker/latest/dg/studio-lcc.html)
script as `sagemaker-user` each time an app starts. Create one, attach it to
the domain or user profile, and have it run:

```bash
# Who owns this container. Any stable, unique string works; the user profile
# name from SageMaker's own metadata file is a good default.
OWNER=$(jq -r '.UserProfileName // .SpaceName' /opt/ml/metadata/resource-metadata.json)

sudo sagemaker-ssh configure
sudo sagemaker-ssh start --owner "$OWNER" --log-to-container-stdout &
```

```sh
aws sagemaker create-studio-lifecycle-config \
  --studio-lifecycle-config-name sagemaker-ssh \
  --studio-lifecycle-config-app-type JupyterLab \
  --studio-lifecycle-config-content "$(base64 -w0 lcc.sh)"
```

`--owner` is written to the `SSHOwner` tag on the managed instance, which is
how you find your container later. Pass it from the lifecycle script rather
than relying on the owner file: the file is written by `sagemaker-user` and
read by the root daemon, and on some home volumes the read is not visible
yet when the daemon starts. The owner file (`set-owner`) exists for images
that cannot pass the flag; it is read only when `--owner` is absent.

`--log-to-container-stdout` redirects the daemon's stdout and stderr to
PID 1's stdout, which SageMaker already ships to CloudWatch. If the runtime
denies opening `/proc/1/fd/1`, the daemon logs a warning and keeps the
inherited streams, which for a lifecycle-script launch are shipped to the
`LifecycleConfigOnStart` log stream anyway.

The daemon falls back to `us-west-2` when neither `AWS_REGION` nor
`AWS_DEFAULT_REGION` is set, and logs a warning when it does.

### Clean shutdown

Deregistration runs when the daemon receives `SIGTERM` or `SIGINT`, or when
`sagemaker-ssh stop` is called. A daemon backgrounded from a lifecycle script
is not PID 1, so SageMaker's stop signal never reaches it on its own. In a
custom Studio image, the process that owns this is the image's `ENTRYPOINT`,
which runs as `sagemaker-user`. Have it trap the signal and call `stop`
before forwarding shutdown:

```bash
child_pid=""
on_term() { sudo sagemaker-ssh stop; kill -TERM "$child_pid"; }
trap on_term TERM INT
/your/real/entrypoint "$@" & child_pid=$!
wait "$child_pid"
```

Without that, every container stop leaves a stale managed instance behind.

## IAM

The SageMaker execution role needs two kinds of permission: what the daemon
itself calls, and what `amazon-ssm-agent` calls once registered (it assumes
the same role through the activation).

```json
{
  "Sid": "SagemakerSshDaemon",
  "Effect": "Allow",
  "Action": ["ssm:CreateActivation", "sts:GetCallerIdentity"],
  "Resource": "*"
},
{
  "Sid": "SagemakerSshAgent",
  "Effect": "Allow",
  "Action": [
    "ssm:ListAssociations",
    "ssm:ListInstanceAssociations",
    "ssm:UpdateInstanceInformation",
    "ssmmessages:CreateControlChannel",
    "ssmmessages:CreateDataChannel",
    "ssmmessages:OpenControlChannel",
    "ssmmessages:OpenDataChannel",
    "ec2messages:AcknowledgeMessage",
    "ec2messages:DeleteMessage",
    "ec2messages:GetMessages",
    "ec2messages:SendReply"
  ],
  "Resource": "*"
},
{
  "Sid": "SagemakerSshDeregisterOwnInstances",
  "Effect": "Allow",
  "Action": ["ssm:DeregisterManagedInstance"],
  "Resource": "arn:aws:ssm:*:<account-id>:managed-instance/mi-*",
  "Condition": { "StringLike": { "ssm:resourceTag/SSHOwner": "*" } }
},
{
  "Sid": "SagemakerSshPassRole",
  "Effect": "Allow",
  "Action": ["iam:PassRole"],
  "Resource": "<execution-role-arn>",
  "Condition": { "StringEquals": { "iam:PassedToService": "ssm.amazonaws.com" } }
}
```

The activation is created with the execution role itself, so that role's
trust policy must also allow `ssm.amazonaws.com` to assume it, and it needs
`sagemaker:DescribeDomain` only if `resource-metadata.json` in your image
lacks `ExecutionRoleArn` (the daemon falls back to the domain's default
execution role).

Developers need `ssm:DescribeInstanceInformation` to find their instance,
`ssm:StartSession` on it, and for the key upload below `ssm:SendCommand` on
the instance and on the `AWS-RunShellScript` document. Scope `StartSession`
and `SendCommand` with a `ssm:resourceTag/SSHOwner` condition so each person
can only reach their own container.

## Connecting

Every managed instance the daemon registers carries five tags:

| Tag | Source | Purpose |
|-----|--------|---------|
| `SSHOwner` | `--owner` | Find your own container |
| `SSHCreator` | `sts:GetCallerIdentity` | Which principal registered it |
| `SSHTimestamp` | Unix epoch at registration | Age, newest-first ordering |
| `SSHResourceName` | SageMaker metadata | Space or app name |
| `SSHResourceArn` | SageMaker metadata | Resource filtering |

Find the live instance for an owner and open a session:

```sh
OWNER=jane.doe
INSTANCE_ID=$(aws ssm describe-instance-information \
  --filters "Key=tag:SSHOwner,Values=$OWNER" \
  --query 'InstanceInformationList[?PingStatus==`Online`] | sort_by(@, &RegistrationDate)[-1].InstanceId' \
  --output text)

ssh -o ProxyCommand="aws ssm start-session --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p" \
    root@"$INSTANCE_ID"
```

Install your public key first. `sshd` reads `/etc/ssh/authorized_keys`, and
the daemon creates `/etc/ssh/authorized_keys.d/` for one-file-per-key
drops. A one-shot RunCommand does it:

```sh
aws ssm send-command --instance-ids "$INSTANCE_ID" \
  --document-name AWS-RunShellScript \
  --parameters "commands=[\"mkdir -p /etc/ssh/authorized_keys.d && echo '$(cat ~/.ssh/id_ed25519.pub)' > /etc/ssh/authorized_keys.d/$OWNER.pub && cat /etc/ssh/authorized_keys.d/*.pub > /etc/ssh/authorized_keys && chmod 600 /etc/ssh/authorized_keys\"]"
```

## Subcommands

```sh
# Configure sshd, SSM agent, and sudoers (no network, no apt). Idempotent.
sudo sagemaker-ssh configure

# Record the owner in /home/sagemaker-user/.sm-ssh-owner (first writer wins).
# Optional when --owner is passed to start.
sagemaker-ssh set-owner "$OWNER"

# Start sshd + SSM agent. Blocks until SIGTERM/SIGINT.
sudo sagemaker-ssh start --owner "$OWNER" --log-to-container-stdout

# Stop: signals the running daemon so it deregisters on the way out.
sudo sagemaker-ssh stop

# Health: exit 0 when sshd and the agent are running, 1 otherwise.
sagemaker-ssh status
```

### sshd configuration

`configure` strips any existing instance of these directives and appends:

```
PermitRootLogin yes                          # SSM sessions arrive as root
AuthorizedKeysFile /etc/ssh/authorized_keys  # centralized key management
ClientAliveInterval 15                       # probe every 15s...
ClientAliveCountMax 8                        # ...give up after 8 misses (120s)
PasswordAuthentication no                    # key-only auth
```

The 120 s server tolerance is chosen to sit above a client running
`ServerAliveInterval 30` with `ServerAliveCountMax 3` (90 s). The client
should be the side that decides a connection is dead; if `sshd` gives up
first, a brief network blip tears down a session the client would have
recovered. If you raise the client's tolerance, raise this too.

### Environment propagation

`start` snapshots its own environment to `/etc/environment` so `pam_env`
populates SSH shells with the same variables. Because `start` runs under
`sudo`, that environment is whatever `sudo` lets through: by default only the
four AWS variables `configure` adds to `env_keep`. To propagate more, either
extend `env_keep` in your own sudoers file or grant `SETENV:` in the sudoers
line and launch with `sudo -E`.

Excluded from the snapshot: `HOME`, `USER`, `MAIL`, `LC_ALL`, `LS_COLORS`,
`LANG`, `LANGUAGE`, `HOSTNAME`, `PWD`, `TERM`, `SHLVL`, `_`, and anything
starting with `BASH_FUNC_`. `START_SSH` is always written as `false`, and
pinned to `false` in every child the daemon spawns: if your image's
entrypoint launches the daemon when `START_SSH=true`, this stops an SSH
login from launching a second one.

Values are stripped of newlines and quote characters, because `pam_env` does
not evaluate shell escapes. The file is written at mode 0600 through an
atomic tempfile-and-rename, since the stock Ubuntu file exists at 0644 and
truncating into it would leave credentials world-readable.

## Security

Read [SECURITY.md](SECURITY.md). The short version: the daemon runs as root,
enables root login over key-only `sshd`, and relies on IAM `ssm:StartSession`
plus the keys you install as the entire access boundary. Run it only in a
single-developer container.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release --target x86_64-unknown-linux-musl

# Container integration tests (requires Docker). Builds the musl binary in a
# Rust container and runs every subcommand inside tests/Dockerfile.
./tests/container.sh
```

Set `RUST_LOG=sagemaker_ssh=debug` for verbose output. All log lines carry
structured fields for CloudWatch Logs Insights:

```
2026-04-16T19:35:16.102Z  INFO resolved instance owner owner="jane.doe" source="cli_flag"
2026-04-16T19:35:16.104Z  INFO using AWS region region="us-west-2"
2026-04-16T19:35:17.310Z  INFO using IAM role for SSM activation role="my-execution-role"
2026-04-16T19:35:18.077Z  INFO SSM activation created activation_id="abc-123"
2026-04-16T19:35:19.512Z  INFO SSM agent started pid=42
```

### Project structure

```
src/
  main.rs        CLI parsing and subcommand dispatch
  agent.rs       Daemon lifecycle, signal handling, cleanup
  configure.rs   sshd_config patching, SSM config, sudoers (visudo-validated)
  env.rs         /etc/environment snapshot (0600, blocklist, sanitization)
  metadata.rs    resource-metadata.json parsing and execution-role lookup
  owner.rs       Owner file (atomic create, first writer wins)
  pidlock.rs     flock-based PID lock; replaces a live previous daemon
  sshd.rs        OpenSSH server start/stop
  ssm.rs         SSM activation, agent registration, deregistration
  aws.rs         Region detection, IAM role ARN parsing, shared SDK config
  tags.rs        SSM tag key constants
tests/
  container.sh   Docker-based integration tests
  Dockerfile     Minimal Ubuntu test image with a sagemaker-user account
  scenarios/     Multi-step lifecycle scenarios (signals, flock, pam_env)
```

### Edge cases handled

- **Concurrent start**: flock on the PID file. A live previous daemon is asked
  to stop (`SIGTERM`, then `SIGKILL` after 5 s); a dead one's lock is released
  by the kernel.
- **Restart after a hard kill**: a registration file left by a daemon that
  died without cleanup is deregistered before a new activation is created.
- **Early SIGTERM**: handlers are registered before `sshd` starts, so a signal
  during activation or registration still runs cleanup.
- **Failed registration**: `sshd` is stopped and the lock released.
- **Clean stop**: `stop` signals the daemon instead of killing its agent and
  waits up to 25 s for its normal shutdown, so the daemon exits 0. An agent
  that outlived a hard-killed daemon is stopped before deregistration, and
  deregistration itself is bounded to 8 s so a stalled endpoint cannot hold
  up local cleanup.
- **Stale PIDs**: a PID from the pid file is signaled only while the file
  still names it and `/proc/<pid>/comm` is this binary, so a reused PID is
  never signaled by root.
- **`pkill` and the 15-byte `comm` limit**: `amazon-ssm-agent` is 16 bytes,
  so an exact-name match against `/proc/PID/comm` must use the truncated
  form. A unit test pins it.
- **Malformed metadata**: file-not-found is a debug log and a skip; corrupt
  JSON is a warning and a skip.
- **Malformed sudoers**: every sudoers file is written to a tempfile,
  validated with `visudo -cf`, and only then renamed into place.

## License

[MIT](LICENSE). Copyright Gametime United, Inc.
