# Canonical build. The same Dockerfile produces the CI check, the release
# image on GHCR, and the binary the container tests mount, so no step depends
# on a host toolchain. The daemon is x86_64-only for now (SageMaker Studio CPU
# and GPU instances); build with --platform linux/amd64 on other hosts.
FROM rust:1.94.1-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
# rustup reads rust-toolchain.toml and installs the pinned target/components.
RUN rustup show >/dev/null
COPY src ./src
RUN cargo build --release --locked --target x86_64-unknown-linux-musl \
    && cp target/x86_64-unknown-linux-musl/release/sagemaker-ssh /sagemaker-ssh \
    && /sagemaker-ssh --version

# Release image: nothing but the static binary, for `COPY --from`.
FROM scratch AS release
COPY --from=builder /sagemaker-ssh /sagemaker-ssh
