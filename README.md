# sagemaker-ssh

[![CI](https://github.com/gametimesf/sagemaker-ssh-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/gametimesf/sagemaker-ssh-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/gametimesf/sagemaker-ssh-rs?display_name=tag)](https://github.com/gametimesf/sagemaker-ssh-rs/releases/latest)
[![Container image](https://img.shields.io/badge/ghcr.io-sagemaker--ssh--rs-blue?logo=docker)](https://github.com/gametimesf/sagemaker-ssh-rs/pkgs/container/sagemaker-ssh-rs)
[![License: MIT](https://img.shields.io/github/license/gametimesf/sagemaker-ssh-rs)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)](rust-toolchain.toml)
[![Binary size](https://img.shields.io/badge/binary-static%20musl%2C%20~7%20MB-lightgrey)](#1-add-the-binary-to-your-studio-image)

SSH into your own SageMaker Studio container through AWS Systems Manager
Session Manager, from one static binary of about 7 MB.

`sagemaker-ssh` is a Rust reimplementation of the **container-side daemon** of
[SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper).
The daemon configures `sshd` and registers the container as an SSM managed
instance. It tags the instance so that you can find it, runs the SSM agent in
the foreground, and deregisters the instance at shutdown. Configuration makes
no network calls. Nothing is installed at runtime.

```sh
sudo sagemaker-ssh configure
sudo sagemaker-ssh start --owner jane.doe --log-to-container-stdout &
```

## Contents

- [What it does](#what-it-does)
- [What it does not do](#what-it-does-not-do)
- [How it works](#how-it-works)
- [Quick start](#quick-start)
- [Reference](#reference)
- [Why we rewrote it](#why-we-rewrote-it)
- [Operations](#operations)
- [Development](#development)
- [Security](#security)
- [License and credits](#license-and-credits)

## What it does

One binary replaces the scripts that SageMaker SSH Helper runs inside a Studio
container. The on-disk contract is the same, so images and tooling built for the
helper keep working.

| SageMaker SSH Helper (container side) | `sagemaker-ssh` |
|---|---|
| `sm-ssh-ide configure`: `sshd_config`, SSM agent config, sudoers | `configure` |
| `sm-init-ssm`: SSM activation, registration, tags | `start` |
| `sm-save-env`: environment into SSH sessions | `start` |
| `sm-ssh-ide start` / `stop` / `status` | `start` / `stop` / `status` |
| Owner file, marker file, the five `SSH*` tags | Unchanged |

What you get on top of the helper:

- **No package manager at runtime.** `configure` patches `sshd_config` and
  writes config files. It does not run `apt-get` or `pip`.
- **No AWS CLI.** The daemon talks to SSM, STS, and SageMaker through the AWS
  SDK for Rust.
- **Real signal handling.** The daemon runs `amazon-ssm-agent` in the
  foreground. On `SIGTERM`, `SIGINT`, or `stop`, the daemon stops the agent,
  deregisters the instance, and stops `sshd`, in that order. Each step has a
  time limit.
- **Self-cleaning restarts.** A registration left by a daemon that died
  without cleanup is deregistered at the next start.
- **Environment propagation.** The daemon writes its environment to
  `/etc/environment` (mode 0600). SSH sessions then inherit the AWS
  credentials and variables the daemon started with.

## What it does not do

| Not included | Use instead |
|---|---|
| The laptop side (`sm-ssh`, `sm-local-ssh-*`, the SSH `ProxyCommand` wrapper, key upload) | A few lines of `aws` CLI. See [Connect](#4-connect) |
| The Python SDK wrappers for training, processing, inference, and batch transform jobs | SageMaker SSH Helper. This daemon is for Studio apps only |
| IDE integration (VS Code Remote-SSH, PyCharm remote interpreters) | Your IDE's own SSH support, pointed at the `ProxyCommand` below |
| Port forwarding, Web VNC | Plain `ssh -L` through the same tunnel |
| Multi-user containers | Out of scope by design: the daemon runs as root and enables root login over key-only `sshd`. Run it only in a single-developer container |

## How it works

The daemon is the only long-running process. `sshd` and `amazon-ssm-agent`
are its children.

```mermaid
sequenceDiagram
    autonumber
    participant LCC as Lifecycle script
    participant D as sagemaker-ssh start
    participant SSHD as sshd
    participant AWS as SSM / STS
    participant A as amazon-ssm-agent

    LCC->>D: sudo sagemaker-ssh start --owner jane.doe
    D->>D: take the PID lock, write /etc/environment (0600)
    D->>SSHD: service ssh start
    D->>AWS: GetCallerIdentity, CreateActivation (5 tags)
    AWS-->>D: activation code and id
    D->>A: amazon-ssm-agent -register
    A->>AWS: RegisterManagedInstance
    AWS-->>A: mi-0123...
    D->>A: run in the foreground
    Note over D,A: The daemon blocks here until a signal arrives
```

A developer connects with the standard `ssh` client and an SSM
`ProxyCommand`. Only outbound HTTPS leaves the container.

```mermaid
flowchart LR
    L[Laptop<br/>ssh root@mi-0123...] -->|aws ssm start-session<br/>AWS-StartSSHSession| S[SSM Session Manager]
    S -->|outbound HTTPS from the container| A[amazon-ssm-agent]
    A --> SSHD[sshd :22]
    subgraph Studio container
        D[sagemaker-ssh start] --> A
        D --> SSHD
    end
```

Shutdown is bounded. `stop` hands off to the live daemon instead of killing its
children, so the daemon exits 0 and the instance is deregistered once.

```mermaid
flowchart TD
    T[SIGTERM, SIGINT, or sagemaker-ssh stop] --> AG[SIGTERM to the agent<br/>wait up to 10 s, then SIGKILL]
    AG --> DR[DeregisterManagedInstance<br/>bounded to 8 s]
    DR --> SS[service ssh stop]
    SS --> R[release the PID lock, exit 0]
```

## Quick start

Four steps: put the binary in the image, start it from a lifecycle script,
grant IAM, connect.

### 1. Add the binary to your Studio image

Copy it from the release image:

```dockerfile
FROM ghcr.io/gametimesf/sagemaker-ssh-rs:v1.0.0 AS sagemaker-ssh
FROM your-sagemaker-studio-image
COPY --from=sagemaker-ssh /sagemaker-ssh /usr/local/bin/sagemaker-ssh
RUN echo "sagemaker-user ALL=(ALL) NOPASSWD: /usr/local/bin/sagemaker-ssh" \
    > /etc/sudoers.d/sagemaker-ssh && chmod 440 /etc/sudoers.d/sagemaker-ssh
```

Or download the release tarball and verify its checksum:

```sh
VERSION=v1.0.0
BASE="https://github.com/gametimesf/sagemaker-ssh-rs/releases/download/$VERSION"
curl -fsSLO "$BASE/sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz"
curl -fsSLO "$BASE/sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz.sha256"
sha256sum -c sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz.sha256
tar xzf sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz
```

The image must contain these packages at build time. The daemon never installs
them.

| Package | Why |
|---|---|
| `openssh-server` | `service ssh start` and `stop` |
| `amazon-ssm-agent` | registration and the foreground agent |
| `sudo` | `visudo -cf` validates each sudoers file before install |
| `procps` | `pgrep` and `pkill` for health checks and agent cleanup |
| `init-system-helpers` | the `service` command; present on Debian and Ubuntu bases |

PAM must read `/etc/environment` for `sshd` sessions. Stock Ubuntu does this
through `pam_env` in `/etc/pam.d/sshd`.

### 2. Start it from a lifecycle configuration script

SageMaker Studio runs a [lifecycle configuration](https://docs.aws.amazon.com/sagemaker/latest/dg/studio-lcc.html)
script as `sagemaker-user` each time an app starts. Create this script and
attach it to the domain or the user profile:

```bash
# Who owns this container. Any stable, unique string works. The user profile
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

Pass `--owner` from the script. The value becomes the `SSHOwner` tag, which is
how you find your container later. The owner file (`set-owner`) exists for
images that cannot pass the flag; the daemon reads it only when `--owner` is
absent.

Make the entrypoint call `stop` at shutdown. A daemon started from a lifecycle
script is not PID 1, so SageMaker's stop signal does not reach the daemon. In
a custom image, the `ENTRYPOINT` runs as `sagemaker-user`. Make the entrypoint
trap the signal:

```bash
child_pid=""
on_term() { sudo sagemaker-ssh stop; kill -TERM "$child_pid"; }
trap on_term TERM INT
/your/real/entrypoint "$@" & child_pid=$!
wait "$child_pid"
```

Without the trap, each container stop leaves a stale managed instance behind.

### 3. Grant IAM

The SageMaker execution role needs two kinds of permission: what the daemon
calls, and what `amazon-ssm-agent` calls after registration. The agent assumes
the same role through the activation, so the role's trust policy must allow
`ssm.amazonaws.com` to assume it.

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

Add `sagemaker:DescribeDomain` only if `resource-metadata.json` in your image
has no `ExecutionRoleArn`; the daemon then falls back to the domain's default
execution role.

Developers need three permissions: `ssm:DescribeInstanceInformation` to find
their instance, `ssm:StartSession` on that instance, and `ssm:SendCommand` on
the instance and on the `AWS-RunShellScript` document for the key upload below.
Add a `ssm:resourceTag/SSHOwner` condition to `StartSession` and `SendCommand`.
Each person then reaches only their own container.

### 4. Connect

Find the live instance for an owner, install your public key once, and open a
session:

```sh
OWNER=jane.doe
INSTANCE_ID=$(aws ssm describe-instance-information \
  --filters "Key=tag:SSHOwner,Values=$OWNER" \
  --query 'InstanceInformationList[?PingStatus==`Online`] | sort_by(@, &RegistrationDate)[-1].InstanceId' \
  --output text)

# One-shot key install. sshd reads /etc/ssh/authorized_keys; the daemon creates
# /etc/ssh/authorized_keys.d/ for one-file-per-key drops.
aws ssm send-command --instance-ids "$INSTANCE_ID" \
  --document-name AWS-RunShellScript \
  --parameters "commands=[\"mkdir -p /etc/ssh/authorized_keys.d && echo '$(cat ~/.ssh/id_ed25519.pub)' > /etc/ssh/authorized_keys.d/$OWNER.pub && cat /etc/ssh/authorized_keys.d/*.pub > /etc/ssh/authorized_keys && chmod 600 /etc/ssh/authorized_keys\"]"

ssh -o ProxyCommand="aws ssm start-session --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p" \
    root@"$INSTANCE_ID"
```

For an IDE, put the same `ProxyCommand` in `~/.ssh/config`:

```
Host mi-*
    User root
    ProxyCommand aws ssm start-session --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p
```

## Reference

### Subcommands

| Command | Runs as | What it does |
|---|---|---|
| `configure` | root | Patches `sshd_config`, writes the SSM agent config, installs sudoers for `ssm-user`. No network, no `apt`. Idempotent. |
| `set-owner <owner>` | `sagemaker-user` | Records the owner in `/home/sagemaker-user/.sm-ssh-owner`. First writer wins. Optional when `start` gets `--owner`. |
| `start --owner <owner> [--log-to-container-stdout]` | root | Starts `sshd` and the SSM agent. Blocks until `SIGTERM` or `SIGINT`. |
| `stop` | root | Signals the running daemon and waits for its shutdown. Also cleans up after a daemon that died. |
| `status` | any | Exit 0 when `sshd` and the agent run, 1 otherwise. Prints the managed instance id. |

`--log-to-container-stdout` redirects the daemon's output to PID 1's stdout,
which SageMaker ships to CloudWatch. If the runtime denies `/proc/1/fd/1`, the
daemon logs one warning and keeps the inherited streams. For a lifecycle-script
launch, the inherited streams go to the `LifecycleConfigOnStart` log stream.

The daemon uses `AWS_REGION`, then `AWS_DEFAULT_REGION`, then `us-west-2` with
a warning.

### Tags on the managed instance

| Tag | Source | Purpose |
|---|---|---|
| `SSHOwner` | `--owner` | Find your own container |
| `SSHCreator` | `sts:GetCallerIdentity` | Which principal registered it |
| `SSHTimestamp` | Unix epoch at registration | Age, newest-first ordering |
| `SSHResourceName` | SageMaker metadata | Space or app name |
| `SSHResourceArn` | SageMaker metadata | Resource filtering |

### sshd configuration

`configure` removes any existing instance of these directives and appends:

```
PermitRootLogin yes                          # SSM sessions arrive as root
AuthorizedKeysFile /etc/ssh/authorized_keys  # centralized key management
ClientAliveInterval 15                       # probe every 15 s
ClientAliveCountMax 8                        # give up after 8 misses (120 s)
PasswordAuthentication no                    # key-only auth
```

The 120 s server tolerance sits above a client that runs
`ServerAliveInterval 30` with `ServerAliveCountMax 3` (90 s). The client must
be the side that decides that a connection is dead. If `sshd` gives up first,
a short network interruption ends a session that the client would keep. If you
raise the client's tolerance, raise the server's tolerance too.

### Environment propagation

`start` writes its own environment to `/etc/environment`, and `pam_env` gives
SSH shells the same variables. `start` runs under `sudo`, so that environment
is what `sudo` lets through. By default that is only the four AWS variables
that `configure` adds to `env_keep`. To propagate more variables, extend
`env_keep` in your own sudoers file. Or grant `SETENV:` in the sudoers line and
launch with `sudo -E`.

The snapshot excludes `HOME`, `USER`, `MAIL`, `LC_ALL`, `LS_COLORS`, `LANG`,
`LANGUAGE`, `HOSTNAME`, `PWD`, `TERM`, `SHLVL`, `_`, and each variable that
starts with `BASH_FUNC_`. `START_SSH` is always written as `false`, and pinned
to `false` in each child that the daemon spawns. If your entrypoint launches
the daemon when `START_SSH=true`, the pin stops an SSH login from launching a
second daemon.

Values lose newlines and quote characters, because `pam_env` does not evaluate
shell escapes. The file is written at mode 0600 through a tempfile and rename.
The stock Ubuntu file exists at 0644, and a truncate-in-place would leave
credentials world-readable.

### Shutdown budget

| Step | Bound |
|---|---|
| `stop` waits for a live daemon | 25 s, then `SIGKILL` |
| Daemon waits for the agent after `SIGTERM` | 10 s, then `SIGKILL`, 2 s reap |
| `DeregisterManagedInstance` | 8 s |
| Any single AWS SDK operation | 20 s |
| Typical clean stop in Studio | 7 s, almost all of it the agent's own graceful exit |

A unit test pins the inequality: the `stop` budget exceeds the daemon's
worst-case shutdown.

## Why we rewrote it

SageMaker SSH Helper is solid work and ran in production at
[Gametime](https://gametime.co) for a long time. Three of its design
assumptions failed, two of them as incidents.

- **It runs `apt-get install openssh-server` at each container start.** On
  2026-04-16 the Ubuntu archive served inconsistent package indexes during a
  mirror sync (`File has unexpected size ... Mirror sync in progress?`). The
  lifecycle script runs with `set -e`. For several hours each notebook start
  failed, or hung until SageMaker's five-minute lifecycle timeout, with no
  change on the operator's side. One engineer saw eight failures in a row
  across four instance types.
- **The daemon is Python inside a venv that ships the full SageMaker SDK.** On
  2026-03-16 a CPU-saturated notebook stopped answering SSH handshakes
  (`Connection timed out during banner exchange`). Over the next hour the SSM
  agent stopped responding too. The only way back in was to stop the
  notebook.
- **About 800 lines of bash** that downstream tooling patched at runtime to
  fit the image, so each upgrade of the helper was a merge.

Measured on the first production rollout, same base image before and after:

| | Before | After |
|---|---|---|
| Image size | 5.5 GB | 2.5 GB |
| Notebook start to ready | 5 min 26 s | 2 min 13 s |
| SSH configure step | 40 to 60 s, network-bound | under 1 s, no network |

## Operations

### Logs

All log lines carry structured fields for CloudWatch Logs Insights. Set
`RUST_LOG=sagemaker_ssh=debug` for more.

```
2026-04-16T19:35:16.102Z  INFO resolved instance owner owner="jane.doe" source="cli_flag"
2026-04-16T19:35:16.104Z  INFO using AWS region region="us-west-2"
2026-04-16T19:35:17.310Z  INFO using IAM role for SSM activation role="my-execution-role"
2026-04-16T19:35:18.077Z  INFO SSM activation created activation_id="abc-123"
2026-04-16T19:35:19.512Z  INFO SSM agent started pid=42
```

In Studio, the daemon's lines land in the app's `LifecycleConfigOnStart`
CloudWatch stream; `stop`'s lines land in the app's default stream.

### Troubleshooting

| Symptom | Cause | What to do |
|---|---|---|
| `status` exits 1 right after start | SSM activation failed; the daemon stopped `sshd` and exited | Read the daemon log for `SSM activation failed`. The usual cause is IAM: `ssm:CreateActivation`, `iam:PassRole`, or the role's trust policy |
| `describe-instance-information` shows no `Online` instance | Registration failed, or the owner differs | Make sure that the `--owner` value matches your filter. Check the agent's log lines for `RegisterManagedInstance` errors |
| Several `ConnectionLost` instances with your tag | Containers stopped without `stop` | Add the entrypoint trap from step 2. Deregister the old ones: `aws ssm deregister-managed-instance --instance-id mi-...` |
| `Connection timed out during banner exchange` | The container is CPU-saturated and `sshd` cannot answer | Stop the notebook. The rewrite makes this failure less likely but cannot remove it |
| `failed to redirect daemon stdout/stderr to container stdout` | Studio denies `/proc/1/fd/1` | Expected. Logs stay in the lifecycle stream |
| `WARN pidlock held by another daemon` on `stop` | Normal. `stop` found a live daemon and signals that daemon | Nothing |

### Edge cases the daemon handles

- **Concurrent start**: `flock` on the PID file. The new daemon sends
  `SIGTERM` to a live previous daemon, then `SIGKILL` after 5 s. The kernel
  releases a dead daemon's lock.
- **Restart after a hard kill**: a registration file left by a daemon that
  died without cleanup is deregistered before a new activation is created.
- **Early signal**: the daemon installs its signal handlers before `sshd`
  starts, so a signal during activation or registration still runs cleanup.
- **Failed registration**: `sshd` is stopped and the lock released.
- **Clean stop**: `stop` signals the daemon instead of killing its agent, and
  waits up to 25 s for the daemon's normal shutdown, so the daemon exits 0.
  `stop` also stops an agent that outlived a hard-killed daemon before it
  deregisters.
- **Stale PIDs**: the daemon signals a PID from the PID file only while the
  file still names that PID and `/proc/<pid>/comm` is this binary. Root never
  signals a reused PID.
- **The 15-byte `comm` limit**: `amazon-ssm-agent` is 16 bytes, so exact-name
  matches use the truncated `amazon-ssm-agen`. A unit test pins it.
- **Malformed metadata**: a missing file is a debug log and a skip; corrupt
  JSON is a warning and a skip.
- **Malformed sudoers**: each sudoers file is written to a tempfile, validated
  with `visudo -cf`, and only then renamed into place.

## Development

```sh
cargo test                                   # unit and property tests
cargo clippy --all-targets -- -D warnings    # CI fails on any warning
cargo fmt --check
make image                                   # canonical musl build in Docker
./tests/container.sh                         # Docker: real sshd, flock, signals, pam_env
./scripts/check-public-source.sh             # no private deployment content
```

The toolchain, the musl target, and the components are pinned in
`rust-toolchain.toml`. The `Dockerfile` is the canonical build: a Rust builder
stage and a `scratch` release stage that holds only `/sagemaker-ssh`.

```
src/
  main.rs        CLI parsing and subcommand dispatch
  agent.rs       Daemon lifecycle, signal handling, cleanup
  configure.rs   sshd_config patching, SSM config, sudoers (visudo-validated)
  env.rs         /etc/environment snapshot (0600, blocklist, sanitization)
  metadata.rs    resource-metadata.json parsing and execution-role lookup
  owner.rs       Owner file (atomic create, first writer wins)
  pidlock.rs     flock-based PID lock; replaces a live previous daemon
  sshd.rs        OpenSSH server start and stop
  ssm.rs         SSM activation, agent registration, deregistration
  aws.rs         Region detection, IAM role ARN parsing, shared SDK config
  tags.rs        SSM tag key constants
tests/
  container.sh   Docker-based integration tests
  Dockerfile     Minimal Ubuntu test image with a sagemaker-user account
  scenarios/     Multi-step lifecycle scenarios (signals, flock, pam_env, stop)
```

[release-please](https://github.com/googleapis/release-please) cuts releases
from conventional commits. When the release PR merges, the workflow tags the
version, uploads `sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz` and its
`.sha256` to the GitHub Release, and pushes
`ghcr.io/gametimesf/sagemaker-ssh-rs:<tag>`. No `latest` tag is published, on
purpose.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the pull request checklist and
[AGENTS.md](AGENTS.md) for the invariants that have tests.

## Security

Read [SECURITY.md](SECURITY.md). The short version: the daemon runs as root
and enables root login over key-only `sshd`. The entire access boundary is IAM
`ssm:StartSession` plus the keys you install. Run the daemon only in a
single-developer container.

## License and credits

[MIT](LICENSE). Copyright Gametime United, Inc.

The container-side contract, tag names, and file paths come from
[SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper)
(MIT-0), so that the two can coexist.
