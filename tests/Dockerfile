# Minimal base image for tests/container.sh. Mirrors what the daemon assumes
# of a SageMaker Studio image: a `sagemaker-user` account in the `users`
# group, apt available, and the two packages the daemon itself requires
# (`sudo` for `visudo -cf`, `procps` for `pgrep`/`pkill`). Each test installs
# anything else it needs. Override with SAGEMAKER_SSH_IMAGE to test your real
# image.
FROM ubuntu:22.04
RUN apt-get update && apt-get install -y --no-install-recommends sudo procps \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 --gid 100 --shell /bin/bash sagemaker-user
USER sagemaker-user
WORKDIR /home/sagemaker-user
