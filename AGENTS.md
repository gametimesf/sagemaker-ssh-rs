# AGENTS.md

Instructions for coding agents (and humans) working in this repository.
`CLAUDE.md` is a symlink to this file.

## What this is

A Rust daemon that runs inside a SageMaker Studio container and gives its
owner SSH access over SSM Session Manager. One binary, five subcommands
(`configure`, `set-owner`, `start`, `stop`, `status`). `README.md` has the
user-facing story, `docs/reference.md` what the daemon writes and the limits
it keeps, `SECURITY.md` the trust model.

## Commands

```sh
make test                  # cargo test --all-targets --locked
make lint                  # fmt --check + clippy -D warnings; CI fails on any warning
make container-test        # Docker: real sshd, flock, signals, pam_env
make public-source-check   # no private deployment content
make image                 # canonical musl build (Dockerfile, scratch stage)
```

Toolchain, musl target, and components are pinned in `rust-toolchain.toml`.

## Layout

- `src/main.rs` CLI and dispatch only. Behavior lives in the modules.
- `src/daemon.rs` daemon lifecycle. Read the module doc before touching the
  start sequence or cleanup; the ordering is load-bearing.
- `src/configure.rs`, `env.rs`, `owner.rs`, `pidlock.rs`, `ssm.rs`,
  `metadata.rs`, `aws.rs`, `sshd.rs`, `tags.rs` each own one concern and
  carry their own tests.
- `tests/container.sh` drives `tests/scenarios/*.sh` inside `tests/Dockerfile`.
- `Dockerfile` is the canonical build; `scripts/` holds the CI checks.

## Invariants (each has a test that fails loudly if you break it)

- `AGENT_COMM` is the 15-byte kernel-truncated name `amazon-ssm-agen`. Do not
  "fix" it to 16 bytes.
- `ClientAliveInterval 15` x `ClientAliveCountMax 8` (120 s) must stay above
  the client's keepalive tolerance (90 s today). The client decides that a
  connection is dead, never sshd.
- `/etc/environment` is written at 0600 via tempfile + rename, never
  truncate-in-place. `START_SSH` is always written `false` and pinned `false`
  for `sshd` and the SSM agent, so an SSH login cannot start a second daemon.
- Sudoers files go through `visudo -cf` on a tempfile before rename.
- `pidlock` uses `flock` as the source of truth; the PID in the file is a
  hint for signaling only, values below 2 are never signaled, a PID is
  signaled only while the pidfile still names it and `/proc/<pid>/comm` is
  this binary, and the file is never unlinked (a successor could otherwise
  lock an unlinked inode).
- Signal handlers are installed before `sshd` starts, so a signal during
  activation still runs cleanup. A failed registration stops `sshd` and
  releases the lock. A registration left by a hard-killed daemon is
  deregistered before the next activation.
- Shutdown budgets: agent `SIGTERM` 10 s then `SIGKILL` + 2 s reap,
  deregistration 8 s, any single SDK call 20 s. `pidlock::DEFAULT_GRACE`
  (25 s) is the one wait both `stop` and a replacement `start` give a live
  daemon; it exceeds that worst case, and `stop` also stops an orphaned agent
  before deregistering. A unit test pins the sum.
- On-disk contract with sagemaker-ssh-helper is preserved: owner file
  `/home/sagemaker-user/.sm-ssh-owner`, marker
  `/opt/sagemaker-ssh-helper/.ssh-configured`, and the five `SSH*` tag keys.

## Conventions

- Names: `sshd`, `amazon-ssm-agent`, and `sagemaker-ssh start` are all
  daemons. In this repository "the daemon" means `sagemaker-ssh start` only,
  and "the agent" means `amazon-ssm-agent` only. Call `sshd` by its name.
- Smallest change that fully solves the task. Reuse what the module already
  has before adding a helper, and prefer deleting to adding.
- New non-trivial logic (a branch, a parser, signal or lock handling) gets
  one small unit test, or a container scenario when it needs a real sshd,
  flock, or signal.
- A deliberate shortcut gets a one-line comment:
  `shortcut: <the limit>, <when to upgrade>`.
- Comment only the why the code cannot show.
- Log through `tracing` with structured fields (`owner="..."`), not
  formatted strings; operators query them in CloudWatch Logs Insights.
  `RUST_LOG=sagemaker_ssh=debug` for more.
- Conventional commits. release-please reads them: `fix:` patch, `feat:`
  minor, `feat!:` or `BREAKING CHANGE:` major.
- No private deployment content: no account IDs, internal hostnames,
  registries, or ticket references. CI runs `scripts/check-public-source.sh`
  and gitleaks.

## Releases

Merge the release-please PR. The workflow builds the musl binary, checks the
binary version against the tag, uploads `sagemaker-ssh-<target>.tar.gz` and
its `.sha256` to the GitHub Release, and pushes
`ghcr.io/gametimesf/sagemaker-ssh-rs:<tag>` (scratch image, binary at
`/sagemaker-ssh`). No `latest` tag is published on purpose. Bump the pinned
tag in the README `FROM` line and tarball snippet after each release.

Two gotchas: the `build-and-publish` job compiles the image but does not
re-run the test suite — `cargo test` coverage comes from `ci.yml` on the
release PR and on the merge push to main; and a GHCR package is private on
first push, so flip it to public in the package settings once after the
first release or the `FROM` line in the README will fail.
