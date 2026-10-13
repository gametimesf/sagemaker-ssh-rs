# Changelog

## [1.0.0](https://github.com/gametimesf/sagemaker-ssh-rs/compare/v1.0.0...v1.0.0) (2026-10-13)


### ⚠ BREAKING CHANGES

* rename to sagemaker-ssh and prepare the public release

### Features

* add `connect` subcommand for seamless VS Code SSH experience ([7ab2adc](https://github.com/gametimesf/sagemaker-ssh-rs/commit/7ab2adc18ee01f11a77e104934f0872f6a940f22))
* add daemon crate for SageMaker container-side SSH lifecycle ([dae6bc7](https://github.com/gametimesf/sagemaker-ssh-rs/commit/dae6bc7ab0d86e79f102437bcd1b0aee94e49ccf))
* add proxy crate for SSH key management and SSM tunneling ([7c3eb25](https://github.com/gametimesf/sagemaker-ssh-rs/commit/7c3eb253180532bb970a54880de7320938d85fda))
* add shared crate with FQDN parsing, AWS helpers, config, and tags ([beb8092](https://github.com/gametimesf/sagemaker-ssh-rs/commit/beb809248dabbdd9a149a076af8b489f1e1621aa))
* initial baseline-ssh implementation ([ce7ee68](https://github.com/gametimesf/sagemaker-ssh-rs/commit/ce7ee68e23d50ff57eabc11b07a72be6b180b9b1))
* rename to sagemaker-ssh and prepare the public release ([8d66eb8](https://github.com/gametimesf/sagemaker-ssh-rs/commit/8d66eb8cd0c2693c2453e23a966feb2719fab118))
* require explicit owner, add --owner flag, drop silent 'unknown' fallback ([#7](https://github.com/gametimesf/sagemaker-ssh-rs/issues/7)) ([dae85cb](https://github.com/gametimesf/sagemaker-ssh-rs/commit/dae85cb0d6090f7ba5972ca14baa9ce5a34b36d2))
* ship daemon logs to container stdout ([a7d5bf5](https://github.com/gametimesf/sagemaker-ssh-rs/commit/a7d5bf56d7a2ed613612a7e91cdfae465edf4ff3))


### Bug Fixes

* address all edge cases, race conditions, and error-path cleanup ([74ab054](https://github.com/gametimesf/sagemaker-ssh-rs/commit/74ab05464c0f32a22beda1875f92b3778ba39118))
* address remaining review items (B1 sudo env_keep, P1-3 SSM deregistration) ([4dfab88](https://github.com/gametimesf/sagemaker-ssh-rs/commit/4dfab887630e6f9a8e90e319e2888c47db5e50ad))
* **agent:** replace pkill -f substring match with exact-comm match ([#12](https://github.com/gametimesf/sagemaker-ssh-rs/issues/12)) ([89853bc](https://github.com/gametimesf/sagemaker-ssh-rs/commit/89853bc8a3ee0c932eade92c3cbc54650454fba1))
* **ci:** make the suite green on GitHub runners ([cc454fc](https://github.com/gametimesf/sagemaker-ssh-rs/commit/cc454fc3fe12ac45eb7dc1712917089580c74e61))
* **ci:** make the suite green on GitHub runners ([1d415fc](https://github.com/gametimesf/sagemaker-ssh-rs/commit/1d415fce71219cfc44bcd0835acd8a1133048bf2))
* correct license to proprietary in Cargo.toml ([22ca5fb](https://github.com/gametimesf/sagemaker-ssh-rs/commit/22ca5fb817346d53341f63b33cc4e1a6150f139d))
* **daemon:** production hardening from expert review ([62f7ed1](https://github.com/gametimesf/sagemaker-ssh-rs/commit/62f7ed1caf5b90b62eaedda0f3c20ac7d8538b3d))
* **deps:** drop the SDK crates' legacy rustls feature; update h2, rustls, webpki, anyhow ([f82ee6e](https://github.com/gametimesf/sagemaker-ssh-rs/commit/f82ee6e415e8beded051302c6b1fe36398cf58ac))
* keep daemon startup alive on stdout redirect denial ([#13](https://github.com/gametimesf/sagemaker-ssh-rs/issues/13)) ([fe6065e](https://github.com/gametimesf/sagemaker-ssh-rs/commit/fe6065e5f5bec6fa018c40f22182818a5319c057))
* pin rust-toolchain to 1.94.1 (matches Docker image) ([91f41f1](https://github.com/gametimesf/sagemaker-ssh-rs/commit/91f41f1865c25132dd1eab3bfc977aa6fa4aec5a))
* pkill/pgrep against full cmdline so 16-char amazon-ssm-agent matches ([454d935](https://github.com/gametimesf/sagemaker-ssh-rs/commit/454d9356bfc72f2df264c533626656f8d16afaf8))
* post-merge review follow-ups (env mode, PAM quoting, SSM lifecycle, sudoers validation, flock pidlock, SDK swap) ([90a560d](https://github.com/gametimesf/sagemaker-ssh-rs/commit/90a560dd3b6a12fe4ebbff52044646f4244a382b))
* post-merge review follow-ups (v0.3.0) ([8580867](https://github.com/gametimesf/sagemaker-ssh-rs/commit/8580867333e9dcab20404bf2b1a8faf526f17e6e))
* remove extra-files from release-please config ([e5cb3f5](https://github.com/gametimesf/sagemaker-ssh-rs/commit/e5cb3f557061b4a5188c3463e5e87170673974f2))
* remove release-type override from workflow ([61838ba](https://github.com/gametimesf/sagemaker-ssh-rs/commit/61838ba2db7af7b2e1bff198c7ec33bd69981e9b))
* repair release pipeline and publish releases to ECR ([#17](https://github.com/gametimesf/sagemaker-ssh-rs/issues/17)) ([0025508](https://github.com/gametimesf/sagemaker-ssh-rs/commit/00255085a4bb3bdd85400f965287052209e12c77))
* set ClientAliveCountMax so sshd outlasts the client's keepalive tolerance ([#21](https://github.com/gametimesf/sagemaker-ssh-rs/issues/21)) ([d6b5a87](https://github.com/gametimesf/sagemaker-ssh-rs/commit/d6b5a87a11c4836cea8a9138ced244f4bc07fa2a))
* switch release-please to simple type with TOML updater ([0a4fe4a](https://github.com/gametimesf/sagemaker-ssh-rs/commit/0a4fe4a81f8cb21fd1a65c9b937de7bf17275b95))
* use generic updater to avoid Cargo workspace discovery ([bd7a6ba](https://github.com/gametimesf/sagemaker-ssh-rs/commit/bd7a6baa91e807d705b9de8a4f3b3da26dfe205d))
* use plain vX.Y.Z release tags without component prefix ([#19](https://github.com/gametimesf/sagemaker-ssh-rs/issues/19)) ([c44481d](https://github.com/gametimesf/sagemaker-ssh-rs/commit/c44481d6535ded923419d55c0a4095d34d29a15d))


### Performance Improvements

* share AWS SDK config + parse metadata once + correctness fixes ([574aefc](https://github.com/gametimesf/sagemaker-ssh-rs/commit/574aefcdfc8c1a158e79359ecdcc611b871497ae))
* share AWS SDK config + parse metadata once + correctness fixes ([ec81de5](https://github.com/gametimesf/sagemaker-ssh-rs/commit/ec81de55b23583d8903c01c9014d5f84f62cc3f1))
