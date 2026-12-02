# Contributing

Thanks for your interest.

## Development

```sh
make test lint          # cargo test --locked, fmt --check, clippy -D warnings
make container-test     # Docker: real sshd, flock, signals, pam_env
```

The container tests build the musl binary in a Rust container, build a small
Ubuntu test image with a `sagemaker-user` account, and run every subcommand
inside it. Set `SAGEMAKER_SSH_IMAGE` to test against your own base image
instead.

[AGENTS.md](AGENTS.md) has the module layout, the invariants with tests, and
the release mechanics.

## Diagrams

`docs/diagrams/*.excalidraw` are the sources. Open one at
[excalidraw.com](https://excalidraw.com) (File > Open), edit, save it back,
and render the SVGs with a local renderer:

```sh
docker run --rm -p 127.0.0.1:8004:8004 yuzutech/kroki-excalidraw
scripts/render-diagrams.sh
```

Keep the boxes to a few words. The text under each diagram in the README
explains it.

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
