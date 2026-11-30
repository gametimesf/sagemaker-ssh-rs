# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub Security Advisories for this
repository. Do not put secrets, exploit details, or account identifiers in a
public issue.

## What this daemon does with privilege

`sagemaker-ssh` is designed for one developer's own SageMaker Studio
container. Know what it does before you run it:

- `configure` and `start` run as root (via `sudo` from the lifecycle script).
- It sets `PermitRootLogin prohibit-password`, `PasswordAuthentication no`,
  `AuthenticationMethods publickey`, and keyboard-interactive off in the main
  `sshd_config`. SSM Session Manager sessions arrive as root. With these
  settings, sshd accepts only key auth. A drop-in file under
  `/etc/ssh/sshd_config.d/` is read first and can override them, so check
  your base image for drop-ins.
- It grants `ssm-user` passwordless sudo, which SSM Session Manager requires.
- It sets `ShareCreds` in the SSM agent config, so sessions share the
  container's execution-role credentials. An SSH session has the same AWS
  permissions as the container itself.
- It writes the container's boot-time environment, including any credentials
  and tokens the platform injected, to `/etc/environment` at mode 0600 so
  SSH sessions see the same variables. Anyone who can log in over SSH is root
  and can read that file.
- It registers the container as an SSM hybrid managed instance using the
  SageMaker execution role, and tags it with the owner you pass in.

## The access boundary

The daemon implements no authorization of its own. Access control is entirely:

1. IAM: who may call `ssm:StartSession` against the managed instance.
2. Which public keys are in `/etc/ssh/authorized_keys` inside the container.

Keep `ssm:StartSession` scoped to instances tagged with the caller's own
`SSHOwner` value, and treat the key-upload path (SSM RunCommand) as privileged.

## Operator checklist

- Pin releases by tag and verify the published `sha256` before copying the
  binary into your image.
- Give the execution role only the SSM permissions listed in the README, with
  `ssm:DeregisterManagedInstance` scoped by the `SSHOwner` tag condition.
- Do not run the daemon in shared or multi-tenant containers.
- Ship the daemon's stdout to your log pipeline; it reports activation,
  registration, and deregistration outcomes.
- Deregistration on shutdown depends on your container init forwarding
  `SIGTERM` to the daemon, or on your entrypoint calling `sagemaker-ssh stop`.
  Audit for stale managed instances periodically regardless.

## Supported versions

Security fixes go to the latest released version.
