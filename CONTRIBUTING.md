# Contributing

Thanks for your interest.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Container integration tests need Docker:

```sh
./tests/container.sh
```

They build the musl binary in a Rust container, build a small Ubuntu test
image with a `sagemaker-user` account, and run every subcommand inside it.
Set `SAGEMAKER_SSH_IMAGE` to test against your own base image instead.

## Pull requests

- Keep PRs small and focused.
- Use conventional commit messages (`feat:`, `fix:`, `docs:`, `chore:`).
  release-please cuts releases from them.
- New non-trivial logic comes with a unit test, or a container scenario under
  `tests/scenarios/` when it needs a real sshd, flock, or signal.
- Keep deployment-specific hosts, account identifiers, registries, and ticket
  references out of this repository. CI runs `scripts/check-public-source.sh`.

Security-sensitive reports belong in a private GitHub Security Advisory, not
a public issue. See [SECURITY.md](SECURITY.md).
