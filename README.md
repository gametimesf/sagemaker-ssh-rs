# sagemaker-ssh

[![CI](https://github.com/gametimesf/sagemaker-ssh-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/gametimesf/sagemaker-ssh-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/gametimesf/sagemaker-ssh-rs?display_name=tag)](https://github.com/gametimesf/sagemaker-ssh-rs/releases/latest)
[![Container image](https://img.shields.io/badge/ghcr.io-sagemaker--ssh--rs-blue?logo=docker)](https://github.com/gametimesf/sagemaker-ssh-rs/pkgs/container/sagemaker-ssh-rs)
[![License: MIT](https://img.shields.io/github/license/gametimesf/sagemaker-ssh-rs)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)](rust-toolchain.toml)
[![Binary size](https://img.shields.io/badge/binary-static%20musl%2C%20~7%20MB-lightgrey)](#1-add-the-binary-to-your-studio-image)

SSH into your own SageMaker Studio container through AWS Systems Manager
Session Manager, from one static x86_64 binary of about 7 MB.

A Rust reimplementation of the **container-side daemon** of
[SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper):
it configures `sshd`, registers the container as an SSM managed instance
tagged with its owner, runs the SSM agent in the foreground, and deregisters
at shutdown. No network calls at configure time. Nothing installed at runtime.

It runs as root with key-only root login. The access boundary is IAM
`ssm:StartSession` plus the keys you install. Single-developer containers
only.

## What it does

One binary replaces the helper's container-side scripts. The on-disk contract
is the same, so images and tooling built for the helper keep working.

| SageMaker SSH Helper (container side) | `sagemaker-ssh` |
|---|---|
| `sm-ssh-ide configure`: `sshd_config`, SSM agent config, sudoers | `configure` |
| `sm-init-ssm`: SSM activation, registration, tags | `start` |
| `sm-save-env`: environment into SSH sessions | `start` |
| `sm-ssh-ide start` / `stop` / `status` | `start` / `stop` / `status` |
| Owner file, marker file, the five `SSH*` tags | Unchanged |

- **No package manager at runtime.** `configure` patches `sshd_config`; no
  `apt-get`, no `pip`.
- **No AWS CLI.** SSM, STS, and SageMaker through the AWS SDK for Rust.
- **Bounded shutdown.** On `SIGTERM`, `SIGINT`, or `stop`: agent, then
  deregistration, then `sshd`, each with a time limit. A registration left by
  a dead daemon is deregistered at the next start.
- **Environment propagation.** SSH sessions inherit the variables the daemon
  started with, through `/etc/environment` at mode 0600.

## What it does not do

| Not included | Use instead |
|---|---|
| The laptop side (`sm-ssh`, `sm-local-ssh-*`, the SSH `ProxyCommand` wrapper, key upload) | A few lines of `aws` CLI. See [Connect](#4-connect) |
| The Python SDK wrappers for training, processing, inference, and batch transform jobs | SageMaker SSH Helper. This daemon is for Studio apps only; tested with JupyterLab apps |
| IDE integration (VS Code Remote-SSH, PyCharm remote interpreters) | Your IDE's own SSH support, pointed at the `ProxyCommand` below |
| Port forwarding, Web VNC | Plain `ssh -L` through the same tunnel |
| Multi-user containers, arm64 images | Out of scope. See [SECURITY.md](SECURITY.md) for the trust model |

## How it works

![You reach sshd through SSM and the agent; sagemaker-ssh runs both](docs/diagrams/connection-path.svg)

1. Your `ssh` runs `aws ssm start-session` as its `ProxyCommand`. IAM
   decides whether you may start the session.
2. `amazon-ssm-agent` in the container holds an outbound HTTPS connection
   to SSM. The container needs no inbound port.
3. The agent forwards the session to `sshd` on port 22, which accepts only
   the keys in `/etc/ssh/authorized_keys`.

`sagemaker-ssh` (dashed lines) starts and stops the agent and `sshd`. It
does not carry SSH traffic.

![The eight start steps; steps 3 to 8 all exit through cleanup](docs/diagrams/start-sequence.svg)

`sagemaker-ssh start` runs these steps in order:

1. Take the PID lock. A daemon that is still running gets `SIGTERM` and
   shuts down first.
2. Stop an agent left behind by a daemon that was killed.
3. Install the `SIGTERM` and `SIGINT` handlers.
4. Deregister an instance left behind by a daemon that was killed.
5. Write `/etc/environment` (mode 0600), then start `sshd`.
6. Resolve the owner. Without one, the daemon stops before it creates
   anything in AWS.
7. Create the SSM activation with the five tags, and register the agent.
8. Run the agent in the foreground until a signal arrives.

From step 3 on, every exit (signal, error, or agent exit) runs cleanup:
stop the agent, deregister the instance, stop `sshd`, release the lock.

![The daemon's 23 s shutdown budget fits inside the 25 s that stop waits](docs/diagrams/shutdown-budget.svg)

The daemon's shutdown budget is 10 s for the agent, 2 s to reap it, 8 s
to deregister, and 3 s allowed for `service ssh stop`, which has no timeout
of its own. `stop` waits 25 s before it sends `SIGKILL`, so a daemon that
stays within that budget is never killed while it cleans up. A clean
stop in Studio takes about 7 s.

## Quick start

### 1. Add the binary to your Studio image

Copy the binary from the release image:

```dockerfile
FROM ghcr.io/gametimesf/sagemaker-ssh-rs:v1.0.1 AS sagemaker-ssh
FROM your-sagemaker-studio-image
COPY --from=sagemaker-ssh /sagemaker-ssh /usr/local/bin/sagemaker-ssh
RUN echo "sagemaker-user ALL=(ALL) NOPASSWD: /usr/local/bin/sagemaker-ssh" \
    > /etc/sudoers.d/sagemaker-ssh && chmod 440 /etc/sudoers.d/sagemaker-ssh
```

Or download the release tarball and verify its checksum:

```sh
VERSION=v1.0.1
BASE="https://github.com/gametimesf/sagemaker-ssh-rs/releases/download/$VERSION"
curl -fsSLO "$BASE/sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz"
curl -fsSLO "$BASE/sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz.sha256"
sha256sum -c sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz.sha256
tar xzf sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz
```

The image must already contain:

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

Studio runs a [lifecycle configuration](https://docs.aws.amazon.com/sagemaker/latest/dg/studio-lifecycle-configurations-create.html)
script as `sagemaker-user` at each app start. Attach this one to the domain or
the user profile:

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

`--owner` becomes the `SSHOwner` tag, which is how you find your container.

**Make the entrypoint call `stop` at shutdown.** The daemon is not PID 1, so
Studio's stop signal never reaches it, and each stop would leave a stale
managed instance behind. The `ENTRYPOINT` runs as `sagemaker-user`; trap the
signal there:

```bash
child_pid=""
on_term() { sudo sagemaker-ssh stop; kill -TERM "$child_pid"; }
trap on_term TERM INT
/your/real/entrypoint "$@" & child_pid=$!
wait "$child_pid"
```

### 3. Grant IAM

The execution role needs what the daemon calls and what the agent calls after
registration:

```json
{
  "Sid": "SagemakerSshDaemon",
  "Effect": "Allow",
  "Action": ["ssm:CreateActivation"],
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

The agent assumes the same role through the activation, so the trust policy
must allow SSM:

```json
{
  "Effect": "Allow",
  "Principal": { "Service": "ssm.amazonaws.com" },
  "Action": "sts:AssumeRole"
}
```

Add `sagemaker:DescribeDomain` only if your image's `resource-metadata.json`
has no `ExecutionRoleArn`; the daemon then uses the domain's default role.

Developers need `ssm:DescribeInstanceInformation`, `ssm:StartSession` on
their instance, and `ssm:SendCommand` on the instance and the
`AWS-RunShellScript` document for the key upload. Scope `StartSession` and
`SendCommand` with a `ssm:resourceTag/SSHOwner` condition so that each person
reaches only their own container.

### 4. Connect

Find your instance, install your key once, connect:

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

For an IDE, the same `ProxyCommand` in `~/.ssh/config`:

```
Host mi-*
    User root
    ProxyCommand aws ssm start-session --target %h --document-name AWS-StartSSHSession --parameters portNumber=%p
    ServerAliveInterval 30
    ServerAliveCountMax 3
```

The two `ServerAlive` lines let the client wait 90 s for a quiet
connection. `sshd` waits 120 s, so the client is the side that decides that
a connection is dead.

## Reference

`configure`, `start`, and `stop` run as root; `set-owner` as
`sagemaker-user`; `status` as anyone. `--help` documents each flag.

In Studio, the daemon logs to the app's `LifecycleConfigOnStart` CloudWatch
stream and `stop` to the app's default stream, with structured fields:

```
2026-04-16T19:35:16.102Z  INFO resolved instance owner owner="jane.doe" source="cli_flag"
2026-04-16T19:35:18.077Z  INFO SSM activation created activation_id="abc-123"
```

[docs/reference.md](docs/reference.md): tags, `sshd` directives, environment
propagation under `sudo`, shutdown budget, failure cases.

## Why we rewrote it

Two of the helper's design choices became incidents at
[Gametime](https://gametime.co): `apt-get install openssh-server` at each
container start, so a package-mirror outage broke every notebook start for
hours; and a Python daemon that stopped answering SSH on a CPU-saturated
notebook. First production rollout, same base image before and after:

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

`make test lint container-test image` is what CI runs. See
[CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md).

## Security

Root daemon, key-only root login, IAM `ssm:StartSession` plus your keys as
the whole boundary. Details and the operator checklist in
[SECURITY.md](SECURITY.md).

## License and credits

[MIT](LICENSE). Copyright Gametime United, Inc.

The on-disk contract and tag names come from
[SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper)
(MIT-0), so that the two can coexist.
