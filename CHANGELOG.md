# Changelog

## [1.0.1](https://github.com/gametimesf/sagemaker-ssh-rs/compare/v1.0.0...v1.0.1) (2026-11-30)


### Bug Fixes

* **sshd:** force key-only auth on every path ([#4](https://github.com/gametimesf/sagemaker-ssh-rs/issues/4)) ([27a699d](https://github.com/gametimesf/sagemaker-ssh-rs/commit/27a699dcd15251bfc51707f47e2116ac6f3ebd1a))

## [1.0.0](https://github.com/gametimesf/sagemaker-ssh-rs/releases/tag/v1.0.0) (2026-10-13)

First public release. `sagemaker-ssh` is a Rust reimplementation of the
container-side daemon of [SageMaker SSH Helper](https://github.com/aws-samples/sagemaker-ssh-helper):
one static x86_64 binary that configures `sshd`, registers a SageMaker Studio
container as an SSM managed instance tagged with its owner, runs the SSM agent
in the foreground, and deregisters the instance at shutdown. The on-disk
contract (owner file, marker file, the five `SSH*` tags) matches the helper,
so existing images and tooling keep working.

### Features

* no package manager at runtime: `configure` patches `sshd_config` and writes
  the agent config and sudoers files, with no network calls
* no AWS CLI: SSM, STS, and SageMaker through the AWS SDK for Rust
* bounded shutdown on `SIGTERM`, `SIGINT`, or `stop`: agent, then
  deregistration, then `sshd`, each step with a time limit; `stop` hands off
  to a live daemon instead of killing its agent
* a registration left by a daemon that died without cleanup is deregistered
  at the next start
* `/etc/environment` snapshot at mode 0600 so SSH sessions inherit the
  daemon's variables; `START_SSH=false` pinned in every child
* `--owner` flag for the lifecycle script, with the owner file as fallback
* `--log-to-container-stdout` to ship daemon logs through PID 1, with a
  non-fatal fallback when the runtime denies it
* `sshd` keepalive tuned so the client, not the server, decides a connection
  is dead (`ClientAliveInterval 15`, `ClientAliveCountMax 8`)

### Hardening

* PID lock on `flock`, never unlinked; a PID is signaled only while the file
  names it and `/proc/<pid>/comm` is this binary
* exact-name agent matching against the kernel's 15-byte `comm`
* every sudoers file validated with `visudo -cf` before install
* signal handlers installed before `sshd` starts, so an early signal still
  runs cleanup
* dependency audit clean: the SDK's unused legacy TLS stack is dropped, which
  also cuts the binary from 9.7 MB to 7.1 MB

### Distribution

* GitHub Release assets: `sagemaker-ssh-x86_64-unknown-linux-musl.tar.gz` and
  its `.sha256`
* container image `ghcr.io/gametimesf/sagemaker-ssh-rs:v1.0.0` (scratch, the
  binary at `/sagemaker-ssh`); no `latest` tag
