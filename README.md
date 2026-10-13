# sagemaker-ssh

[![CI](https://github.com/gametimesf/sagemaker-ssh-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/gametimesf/sagemaker-ssh-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/gametimesf/sagemaker-ssh-rs?display_name=tag)](https://github.com/gametimesf/sagemaker-ssh-rs/releases/latest)
[![Container image](https://img.shields.io/badge/ghcr.io-sagemaker--ssh--rs-blue?logo=docker)](https://github.com/gametimesf/sagemaker-ssh-rs/pkgs/container/sagemaker-ssh-rs)
[![License: MIT](https://img.shields.io/github/license/gametimesf/sagemaker-ssh-rs)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)](rust-toolchain.toml)
[![Binary size](https://img.shields.io/badge/binary-static%20musl%2C%20~7%20MB-lightgrey)](#1-add-the-binary-to-your-studio-image)

SSH into your own SageMaker Studio container through AWS Systems Manager
Session Manager, from one static x86_64 binary of about 7 MB.

`sagemaker-ssh` is a Rust reimplementation of the **container-side daemon** of
[SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper).
The daemon configures `sshd` and registers the container as an SSM managed
instance tagged with its owner. It runs the SSM agent in the foreground and
deregisters the instance at shutdown. Configuration makes no network calls, and
nothing is installed at runtime, so a notebook start cannot fail on a package
mirror.

The daemon runs as root and enables key-only root login. The entire access
boundary is IAM `ssm:StartSession` plus the keys you install. Use the daemon
in single-developer Studio containers only.

## What it does

One binary replaces the scripts that SageMaker SSH Helper runs inside a Studio
container. The on-disk contract is the same, so images and tooling built for
the helper keep working.

| SageMaker SSH Helper (container side) | `sagemaker-ssh` |
|---|---|
| `sm-ssh-ide configure`: `sshd_config`, SSM agent config, sudoers | `configure` |
| `sm-init-ssm`: SSM activation, registration, tags | `start` |
| `sm-save-env`: environment into SSH sessions | `start` |
| `sm-ssh-ide start` / `stop` / `status` | `start` / `stop` / `status` |
| Owner file, marker file, the five `SSH*` tags | Unchanged |

- **No package manager at runtime.** `configure` patches `sshd_config` and
  writes config files. `configure` does not run `apt-get` or `pip`.
- **No AWS CLI.** The daemon talks to SSM, STS, and SageMaker through the AWS
  SDK for Rust.
- **Bounded shutdown.** On `SIGTERM`, `SIGINT`, or `stop`, the daemon stops
  the agent, deregisters the instance, and stops `sshd`, in that order. Each
  step has a time limit. A registration left by a daemon that died without
  cleanup is deregistered at the next start.
- **Environment propagation.** SSH sessions inherit the AWS credentials and
  variables the daemon started with, through `/etc/environment` at mode 0600.

## What it does not do

| Not included | Use instead |
|---|---|
| The laptop side (`sm-ssh`, `sm-local-ssh-*`, the SSH `ProxyCommand` wrapper, key upload) | A few lines of `aws` CLI. See [Connect](#4-connect) |
| The Python SDK wrappers for training, processing, inference, and batch transform jobs | SageMaker SSH Helper. This daemon is for Studio apps only; tested with JupyterLab apps |
| IDE integration (VS Code Remote-SSH, PyCharm remote interpreters) | Your IDE's own SSH support, pointed at the `ProxyCommand` below |
| Port forwarding, Web VNC | Plain `ssh -L` through the same tunnel |
| Multi-user containers, arm64 images | Out of scope. See [SECURITY.md](SECURITY.md) for the trust model |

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

Shutdown is bounded: agent `SIGTERM` with a 10 s wait, deregistration within
8 s, `sshd` stop, exit 0. `stop` waits 25 s for a live daemon before
`SIGKILL`. A typical clean stop in Studio takes 7 s.

## Quick start

Four steps: put the binary in the image, start it from a lifecycle script,
grant IAM, connect.

### 1. Add the binary to your Studio image

Copy the binary from the release image:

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
packages.

| Package | Why |
|---|---|
| `openssh-server` | `service ssh start` and `stop` |
| `amazon-ssm-agent` | registration and the foreground agent |
| `sudo` | `visudo -cf` validates each sudoers file before install |
| `procps` | `pgrep` and `pkill` for health checks and agent cleanup |
| `init-system-helpers` | the `service` command; present on Debian and Ubuntu bases |
| `jq` | the lifecycle script below reads the owner from SageMaker's metadata |

PAM must read `/etc/environment` for `sshd` sessions. Stock Ubuntu reads the
file through `pam_env` in `/etc/pam.d/sshd`.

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
how you find your container later.

**Make the entrypoint call `stop` at shutdown.** A daemon started from a
lifecycle script is not PID 1, so SageMaker's stop signal does not reach the
daemon. Without the call, each container stop leaves a stale managed instance
behind. In a custom image, the `ENTRYPOINT` runs as `sagemaker-user`; make it
trap the signal:

```bash
child_pid=""
on_term() { sudo sagemaker-ssh stop; kill -TERM "$child_pid"; }
trap on_term TERM INT
/your/real/entrypoint "$@" & child_pid=$!
wait "$child_pid"
```

### 3. Grant IAM

The SageMaker execution role needs two kinds of permission: what the daemon
calls, and what `amazon-ssm-agent` calls after registration.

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

The agent assumes the same role through the activation, so the role's trust
policy must also allow SSM:

```json
{
  "Effect": "Allow",
  "Principal": { "Service": "ssm.amazonaws.com" },
  "Action": "sts:AssumeRole"
}
```

Add `sagemaker:DescribeDomain` only if `resource-metadata.json` in your image
has no `ExecutionRoleArn`; the daemon then falls back to the domain's default
execution role.

Developers need three permissions. `ssm:DescribeInstanceInformation` finds
their instance. `ssm:StartSession` on that instance opens the session.
`ssm:SendCommand` on the instance and on the `AWS-RunShellScript` document
does the key upload below.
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

`configure`, `start`, and `stop` run as root; `set-owner` runs as
`sagemaker-user`; `status` runs as anyone. `sagemaker-ssh <command> --help`
documents each flag.

In Studio, the daemon's log lines land in the app's `LifecycleConfigOnStart`
CloudWatch stream, and `stop`'s lines in the app's default stream. Every line
carries structured fields for CloudWatch Logs Insights:

```
2026-04-16T19:35:16.102Z  INFO resolved instance owner owner="jane.doe" source="cli_flag"
2026-04-16T19:35:18.077Z  INFO SSM activation created activation_id="abc-123"
```

[docs/reference.md](docs/reference.md) has the tags on the managed instance,
the `sshd` directives and the keepalive rule, environment propagation under
`sudo`, the shutdown budget, and the failure cases the daemon handles.

## Why we rewrote it

SageMaker SSH Helper ran in production at [Gametime](https://gametime.co) for
a long time. Two of its design choices became incidents. The helper installs
`openssh-server` with `apt-get` at each container start, so a package-mirror
outage broke every notebook start for hours. The helper's daemon is Python
inside a venv, and on a CPU-saturated notebook it stopped answering SSH.
Measured on the first production rollout, same base image before and after:

| | Before | After |
|---|---|---|
| Image size | 5.5 GB | 2.5 GB |
| Notebook start to ready | 5 min 26 s | 2 min 13 s |
| SSH configure step | 40 to 60 s, network-bound | under 1 s, no network |

## Operations

| Symptom | Cause | What to do |
|---|---|---|
| `status` exits 1 right after start | SSM activation failed; the daemon stopped `sshd` and exited | Read the daemon log for `SSM activation failed`. The usual cause is IAM: `ssm:CreateActivation`, `iam:PassRole`, or the role's trust policy |
| `describe-instance-information` shows no `Online` instance | Registration failed, or the owner differs | Make sure that the `--owner` value matches your filter. Check the agent's log lines for `RegisterManagedInstance` errors |
| Several `ConnectionLost` instances with your tag | Containers stopped without `stop` | Add the entrypoint trap from step 2. Deregister the old ones: `aws ssm deregister-managed-instance --instance-id mi-...` |
| `Connection timed out during banner exchange` | The container is CPU-saturated and `sshd` cannot answer | Stop the notebook. The rewrite makes this failure less likely but cannot remove it |
| `failed to redirect daemon stdout/stderr to container stdout` | Studio denies `/proc/1/fd/1` | Expected. Logs stay in the lifecycle stream |

## Development

`make test`, `make lint`, `make container-test`, and `make image` are the
targets CI runs. See [CONTRIBUTING.md](CONTRIBUTING.md) for the pull request
checklist and [AGENTS.md](AGENTS.md) for the layout and the invariants that
have tests.

## Security

Read [SECURITY.md](SECURITY.md). The daemon runs as root and enables root
login over key-only `sshd`. The entire access boundary is IAM
`ssm:StartSession` plus the keys you install. Run the daemon only in a
single-developer container.

## License and credits

[MIT](LICENSE). Copyright Gametime United, Inc.

The container-side contract, tag names, and file paths come from
[SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper)
(MIT-0), so that the two can coexist.
