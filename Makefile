# Host-free workflow: every target runs in Docker except the plain cargo ones.
IMAGE ?= sagemaker-ssh:dev
export DOCKER_DEFAULT_PLATFORM ?= linux/amd64

.PHONY: build image binary test lint container-test public-source-check clean

## Build the release image (scratch + static binary) from the canonical Dockerfile.
image:
	docker build --target release -t $(IMAGE) .

## Extract the static binary from the release image into ./dist/.
binary: image
	mkdir -p dist
	id=$$(docker create $(IMAGE) /sagemaker-ssh) && docker cp "$$id":/sagemaker-ssh dist/sagemaker-ssh && docker rm "$$id" >/dev/null
	ls -l dist/sagemaker-ssh

build: binary

## Unit and property tests (needs a host Rust toolchain; rustup reads rust-toolchain.toml).
test:
	cargo test --all-targets --locked

lint:
	cargo fmt --check
	cargo clippy --all-targets -- -D warnings

## Real sshd, flock, signals and pam_env inside Docker.
container-test:
	./tests/container.sh

public-source-check:
	./scripts/check-public-source.sh

clean:
	rm -rf dist
