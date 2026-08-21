# Changelog

## [0.3.3](https://github.com/gametimesf/baseline-ssh/compare/v0.3.2...v0.3.3) (2026-08-21)


### Bug Fixes

* set ClientAliveCountMax so sshd outlasts the client's keepalive tolerance ([#21](https://github.com/gametimesf/baseline-ssh/issues/21)) ([0b034e8](https://github.com/gametimesf/baseline-ssh/commit/0b034e828f13a4bcae709ce28545cb6cf6ebbf87))

## [0.3.2](https://github.com/gametimesf/baseline-ssh/compare/v0.3.1...v0.3.2) (2026-07-15)


### Features

* add `connect` subcommand for seamless VS Code SSH experience ([aa87dc5](https://github.com/gametimesf/baseline-ssh/commit/aa87dc57674de1316ce4a6fa2c43b42302ab44a6))
* add daemon crate for SageMaker container-side SSH lifecycle ([b671115](https://github.com/gametimesf/baseline-ssh/commit/b67111546e05789a4087e913a70f3dc8c46863a9))
* add proxy crate for SSH key management and SSM tunneling ([d52dfea](https://github.com/gametimesf/baseline-ssh/commit/d52dfea87ccce86483c5cc330343478644106709))
* add shared crate with FQDN parsing, AWS helpers, config, and tags ([fbf5c02](https://github.com/gametimesf/baseline-ssh/commit/fbf5c0235d8a75f8bc8981767a6712fedd011344))
* initial baseline-ssh implementation ([c3e0f98](https://github.com/gametimesf/baseline-ssh/commit/c3e0f982b30eba15005443be7fe3ff0dd14f1ba7))
* require explicit owner, add --owner flag, drop silent 'unknown' fallback ([#7](https://github.com/gametimesf/baseline-ssh/issues/7)) ([3ad46c3](https://github.com/gametimesf/baseline-ssh/commit/3ad46c32c399cfdd1807889e0f5a0e4ad0c879d2))
* ship daemon logs to container stdout ([cfbb1bf](https://github.com/gametimesf/baseline-ssh/commit/cfbb1bf2316ca05f839627776e06346e66d2fea9))


### Bug Fixes

* address all edge cases, race conditions, and error-path cleanup ([05467b0](https://github.com/gametimesf/baseline-ssh/commit/05467b059b873a87f1eabbeb41c8150dcb412158))
* address remaining review items (B1 sudo env_keep, P1-3 SSM deregistration) ([9349641](https://github.com/gametimesf/baseline-ssh/commit/9349641684540ab19bc5b0076a6a8bd2cfdb4fe8))
* **agent:** replace pkill -f substring match with exact-comm match ([#12](https://github.com/gametimesf/baseline-ssh/issues/12)) ([c771d24](https://github.com/gametimesf/baseline-ssh/commit/c771d24bbb31e7169dfb35b04b47404703916d01))
* correct license to proprietary in Cargo.toml ([ac79dd7](https://github.com/gametimesf/baseline-ssh/commit/ac79dd75c69f9d378f1929c194d1a6f81fb85c24))
* **daemon:** production hardening from expert review ([e99c82c](https://github.com/gametimesf/baseline-ssh/commit/e99c82c122a5e11b710c8ca1ed4556d08b2d1726))
* keep daemon startup alive on stdout redirect denial ([#13](https://github.com/gametimesf/baseline-ssh/issues/13)) ([c3bf5d3](https://github.com/gametimesf/baseline-ssh/commit/c3bf5d34eaeddc74f5dfbeaec87e94234b4e4d48))
* pin rust-toolchain to 1.94.1 (matches Docker image) ([2ebade1](https://github.com/gametimesf/baseline-ssh/commit/2ebade1517abc2f4f8e80aac5b0099f7fdfafc74))
* pkill/pgrep against full cmdline so 16-char amazon-ssm-agent matches ([206cde5](https://github.com/gametimesf/baseline-ssh/commit/206cde506bea50127338ecc5b15451855e58918d))
* post-merge review follow-ups (env mode, PAM quoting, SSM lifecycle, sudoers validation, flock pidlock, SDK swap) ([cdfedae](https://github.com/gametimesf/baseline-ssh/commit/cdfedaea9bd2272caf670b946f88c05ad6923809))
* post-merge review follow-ups (v0.3.0) ([1aa87be](https://github.com/gametimesf/baseline-ssh/commit/1aa87be040a5aa58f844fb875d29108295367d62))
* remove extra-files from release-please config ([31316f2](https://github.com/gametimesf/baseline-ssh/commit/31316f2ffbbb966cb6ea7d611b4aa9d87115abb4))
* remove release-type override from workflow ([e606bd6](https://github.com/gametimesf/baseline-ssh/commit/e606bd66c6dcd87e2c8355e060c324fa826a35fe))
* repair release pipeline and publish releases to ECR ([#17](https://github.com/gametimesf/baseline-ssh/issues/17)) ([13ecbe4](https://github.com/gametimesf/baseline-ssh/commit/13ecbe4f4203cb63c51f191e530c85c0ab7a07b8))
* switch release-please to simple type with TOML updater ([e03edd7](https://github.com/gametimesf/baseline-ssh/commit/e03edd7cf0387ace19add94a1c19bbf7f9609702))
* use generic updater to avoid Cargo workspace discovery ([26b667f](https://github.com/gametimesf/baseline-ssh/commit/26b667f25acf847d1fc633012417f33b6d1bdd2b))
* use plain vX.Y.Z release tags without component prefix ([#19](https://github.com/gametimesf/baseline-ssh/issues/19)) ([da5fea5](https://github.com/gametimesf/baseline-ssh/commit/da5fea53937a68a732e8065dd1f85626d7591351))


### Performance Improvements

* share AWS SDK config + parse metadata once + correctness fixes ([dfe994f](https://github.com/gametimesf/baseline-ssh/commit/dfe994fe4e6c04612aab56b543a10eedcd7bc0b7))
* share AWS SDK config + parse metadata once + correctness fixes ([394750c](https://github.com/gametimesf/baseline-ssh/commit/394750c7ed6705a3f0b6e21ab731dabbaa3bec8b))

## [0.3.1](https://github.com/gametimesf/baseline-ssh/compare/baseline-ssh-v0.3.0...baseline-ssh-v0.3.1) (2026-07-15)


### Features

* add `connect` subcommand for seamless VS Code SSH experience ([aa87dc5](https://github.com/gametimesf/baseline-ssh/commit/aa87dc57674de1316ce4a6fa2c43b42302ab44a6))
* add daemon crate for SageMaker container-side SSH lifecycle ([b671115](https://github.com/gametimesf/baseline-ssh/commit/b67111546e05789a4087e913a70f3dc8c46863a9))
* add proxy crate for SSH key management and SSM tunneling ([d52dfea](https://github.com/gametimesf/baseline-ssh/commit/d52dfea87ccce86483c5cc330343478644106709))
* add shared crate with FQDN parsing, AWS helpers, config, and tags ([fbf5c02](https://github.com/gametimesf/baseline-ssh/commit/fbf5c0235d8a75f8bc8981767a6712fedd011344))
* initial baseline-ssh implementation ([c3e0f98](https://github.com/gametimesf/baseline-ssh/commit/c3e0f982b30eba15005443be7fe3ff0dd14f1ba7))
* require explicit owner, add --owner flag, drop silent 'unknown' fallback ([#7](https://github.com/gametimesf/baseline-ssh/issues/7)) ([3ad46c3](https://github.com/gametimesf/baseline-ssh/commit/3ad46c32c399cfdd1807889e0f5a0e4ad0c879d2))
* ship daemon logs to container stdout ([cfbb1bf](https://github.com/gametimesf/baseline-ssh/commit/cfbb1bf2316ca05f839627776e06346e66d2fea9))


### Bug Fixes

* address all edge cases, race conditions, and error-path cleanup ([05467b0](https://github.com/gametimesf/baseline-ssh/commit/05467b059b873a87f1eabbeb41c8150dcb412158))
* address remaining review items (B1 sudo env_keep, P1-3 SSM deregistration) ([9349641](https://github.com/gametimesf/baseline-ssh/commit/9349641684540ab19bc5b0076a6a8bd2cfdb4fe8))
* **agent:** replace pkill -f substring match with exact-comm match ([#12](https://github.com/gametimesf/baseline-ssh/issues/12)) ([c771d24](https://github.com/gametimesf/baseline-ssh/commit/c771d24bbb31e7169dfb35b04b47404703916d01))
* correct license to proprietary in Cargo.toml ([ac79dd7](https://github.com/gametimesf/baseline-ssh/commit/ac79dd75c69f9d378f1929c194d1a6f81fb85c24))
* **daemon:** production hardening from expert review ([e99c82c](https://github.com/gametimesf/baseline-ssh/commit/e99c82c122a5e11b710c8ca1ed4556d08b2d1726))
* keep daemon startup alive on stdout redirect denial ([#13](https://github.com/gametimesf/baseline-ssh/issues/13)) ([c3bf5d3](https://github.com/gametimesf/baseline-ssh/commit/c3bf5d34eaeddc74f5dfbeaec87e94234b4e4d48))
* pin rust-toolchain to 1.94.1 (matches Docker image) ([2ebade1](https://github.com/gametimesf/baseline-ssh/commit/2ebade1517abc2f4f8e80aac5b0099f7fdfafc74))
* pkill/pgrep against full cmdline so 16-char amazon-ssm-agent matches ([206cde5](https://github.com/gametimesf/baseline-ssh/commit/206cde506bea50127338ecc5b15451855e58918d))
* post-merge review follow-ups (env mode, PAM quoting, SSM lifecycle, sudoers validation, flock pidlock, SDK swap) ([cdfedae](https://github.com/gametimesf/baseline-ssh/commit/cdfedaea9bd2272caf670b946f88c05ad6923809))
* post-merge review follow-ups (v0.3.0) ([1aa87be](https://github.com/gametimesf/baseline-ssh/commit/1aa87be040a5aa58f844fb875d29108295367d62))
* remove extra-files from release-please config ([31316f2](https://github.com/gametimesf/baseline-ssh/commit/31316f2ffbbb966cb6ea7d611b4aa9d87115abb4))
* remove release-type override from workflow ([e606bd6](https://github.com/gametimesf/baseline-ssh/commit/e606bd66c6dcd87e2c8355e060c324fa826a35fe))
* repair release pipeline and publish releases to ECR ([#17](https://github.com/gametimesf/baseline-ssh/issues/17)) ([13ecbe4](https://github.com/gametimesf/baseline-ssh/commit/13ecbe4f4203cb63c51f191e530c85c0ab7a07b8))
* switch release-please to simple type with TOML updater ([e03edd7](https://github.com/gametimesf/baseline-ssh/commit/e03edd7cf0387ace19add94a1c19bbf7f9609702))
* use generic updater to avoid Cargo workspace discovery ([26b667f](https://github.com/gametimesf/baseline-ssh/commit/26b667f25acf847d1fc633012417f33b6d1bdd2b))


### Performance Improvements

* share AWS SDK config + parse metadata once + correctness fixes ([dfe994f](https://github.com/gametimesf/baseline-ssh/commit/dfe994fe4e6c04612aab56b543a10eedcd7bc0b7))
* share AWS SDK config + parse metadata once + correctness fixes ([394750c](https://github.com/gametimesf/baseline-ssh/commit/394750c7ed6705a3f0b6e21ab731dabbaa3bec8b))

## [0.1.1](https://github.com/gametimesf/baseline-ssh/compare/v0.1.0...v0.1.1) (2026-04-17)


### Features

* add `connect` subcommand for seamless VS Code SSH experience ([aa87dc5](https://github.com/gametimesf/baseline-ssh/commit/aa87dc57674de1316ce4a6fa2c43b42302ab44a6))
* add daemon crate for SageMaker container-side SSH lifecycle ([b671115](https://github.com/gametimesf/baseline-ssh/commit/b67111546e05789a4087e913a70f3dc8c46863a9))
* add proxy crate for SSH key management and SSM tunneling ([d52dfea](https://github.com/gametimesf/baseline-ssh/commit/d52dfea87ccce86483c5cc330343478644106709))
* add shared crate with FQDN parsing, AWS helpers, config, and tags ([fbf5c02](https://github.com/gametimesf/baseline-ssh/commit/fbf5c0235d8a75f8bc8981767a6712fedd011344))
* initial baseline-ssh implementation ([c3e0f98](https://github.com/gametimesf/baseline-ssh/commit/c3e0f982b30eba15005443be7fe3ff0dd14f1ba7))


### Bug Fixes

* address all edge cases, race conditions, and error-path cleanup ([05467b0](https://github.com/gametimesf/baseline-ssh/commit/05467b059b873a87f1eabbeb41c8150dcb412158))
* address remaining review items (B1 sudo env_keep, P1-3 SSM deregistration) ([9349641](https://github.com/gametimesf/baseline-ssh/commit/9349641684540ab19bc5b0076a6a8bd2cfdb4fe8))
* correct license to proprietary in Cargo.toml ([ac79dd7](https://github.com/gametimesf/baseline-ssh/commit/ac79dd75c69f9d378f1929c194d1a6f81fb85c24))
* **daemon:** production hardening from expert review ([e99c82c](https://github.com/gametimesf/baseline-ssh/commit/e99c82c122a5e11b710c8ca1ed4556d08b2d1726))
* pin rust-toolchain to 1.94.1 (matches Docker image) ([2ebade1](https://github.com/gametimesf/baseline-ssh/commit/2ebade1517abc2f4f8e80aac5b0099f7fdfafc74))
* post-merge review follow-ups (env mode, PAM quoting, SSM lifecycle, sudoers validation, flock pidlock, SDK swap) ([cdfedae](https://github.com/gametimesf/baseline-ssh/commit/cdfedaea9bd2272caf670b946f88c05ad6923809))
* post-merge review follow-ups (v0.3.0) ([1aa87be](https://github.com/gametimesf/baseline-ssh/commit/1aa87be040a5aa58f844fb875d29108295367d62))
* remove extra-files from release-please config ([31316f2](https://github.com/gametimesf/baseline-ssh/commit/31316f2ffbbb966cb6ea7d611b4aa9d87115abb4))
* remove release-type override from workflow ([e606bd6](https://github.com/gametimesf/baseline-ssh/commit/e606bd66c6dcd87e2c8355e060c324fa826a35fe))
* switch release-please to simple type with TOML updater ([e03edd7](https://github.com/gametimesf/baseline-ssh/commit/e03edd7cf0387ace19add94a1c19bbf7f9609702))
* use generic updater to avoid Cargo workspace discovery ([26b667f](https://github.com/gametimesf/baseline-ssh/commit/26b667f25acf847d1fc633012417f33b6d1bdd2b))
