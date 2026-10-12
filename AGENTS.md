# AGENTS.md

Instructions for coding agents (and humans) working in this repository.
`CLAUDE.md` is a symlink to this file.

## What this is

A Rust daemon that runs inside a SageMaker Studio container and gives its
owner SSH access over SSM Session Manager. One binary, five subcommands
(`configure`, `set-owner`, `start`, `stop`, `status`). See `README.md` for
the user-facing story and `SECURITY.md` for the trust model.

## Commands

```sh
cargo test                                   # unit + property tests
cargo clippy --all-targets -- -D warnings    # CI fails on any warning
cargo fmt --check
./tests/container.sh                         # Docker: real sshd, flock, signals, pam_env
./scripts/check-public-source.sh             # no private deployment content
```

The toolchain, musl target, and components are pinned in `rust-toolchain.toml`.

## Layout

- `src/main.rs` CLI and dispatch only. Behavior lives in the modules.
- `src/agent.rs` daemon lifecycle. Read the module doc before touching the
  start sequence or cleanup; the ordering is load-bearing.
- `src/configure.rs`, `src/env.rs`, `src/owner.rs`, `src/pidlock.rs`,
  `src/ssm.rs`, `src/metadata.rs`, `src/aws.rs`, `src/sshd.rs`, `src/tags.rs`
  each own one concern and carry their own tests.
- `tests/container.sh` drives `tests/scenarios/*.sh` inside `tests/Dockerfile`.

## Invariants (each has a test that fails loudly if you break it)

- `AGENT_COMM` is the 15-byte kernel-truncated name `amazon-ssm-agen`. Do not
  "fix" it to 16 bytes.
- `ClientAliveInterval` x `ClientAliveCountMax` must stay above the client's
  keepalive tolerance (90 s today).
- `/etc/environment` is written at 0600 via tempfile + rename, never
  truncate-in-place.
- Sudoers files go through `visudo -cf` on a tempfile before rename.
- `pidlock` uses `flock` as the source of truth; the PID in the file is a
  hint for signaling only, values below 2 are never signaled, a PID is
  signaled only while the pidfile still names it and `/proc/<pid>/comm` is
  this binary, and the file is never unlinked (a successor could otherwise
  lock an unlinked inode).
- `stop` waits longer for a live daemon (25 s) than the daemon's worst-case
  shutdown (agent 10 s wait + 2 s reap, deregistration 8 s, then sshd stop),
  and stops an orphaned agent before deregistering. A unit test pins the sum.
- On-disk contract with sagemaker-ssh-helper is preserved: owner file
  `/home/sagemaker-user/.sm-ssh-owner`, marker
  `/opt/sagemaker-ssh-helper/.ssh-configured`, and the five `SSH*` tag keys.

## Conventions

- Smallest change that fully solves the task. Reuse what the module already
  has before adding a helper, and prefer deleting to adding.
- New non-trivial logic (a branch, a parser, signal or lock handling) gets
  one small unit test, or a container scenario when it needs a real sshd,
  flock, or signal.
- A deliberate shortcut gets a one-line comment:
  `shortcut: <the limit>, <when to upgrade>`.
- Comment only the why the code cannot show.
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
`/sagemaker-ssh`). No `latest` tag is published on purpose.

Two gotchas: the release PR is opened with `GITHUB_TOKEN`, so `ci.yml` does
not run on it (the release workflow runs `cargo test` itself before
building); and a GHCR package is private on first push, so flip it to public
in the package settings once after the first release or the `FROM` line in
the README will fail.
