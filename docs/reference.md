# Reference

What the daemon writes, and the limits it keeps. The [README](../README.md)
covers deployment; [AGENTS.md](../AGENTS.md) lists the invariants that have
tests.

## Tags on the managed instance

Each registration carries five tags. `SSHOwner` is how a developer finds
their own container; the rest exist for audit and filtering.

| Tag | Source | Purpose |
|---|---|---|
| `SSHOwner` | `--owner`, else the owner file | Find your own container |
| `SSHCreator` | `sts:GetCallerIdentity` | Which principal registered it |
| `SSHTimestamp` | Unix time when the activation is created | Age, newest-first ordering |
| `SSHResourceName` | SageMaker metadata | Space or app name |
| `SSHResourceArn` | SageMaker metadata | Resource filtering |

## sshd directives

`configure` removes any existing instance of these directives from
`/etc/ssh/sshd_config` and appends:

```
PermitRootLogin prohibit-password            # root login through the SSM tunnel, key-only
AuthorizedKeysFile /etc/ssh/authorized_keys  # centralized key management
ClientAliveInterval 15                       # probe every 15 s
ClientAliveCountMax 8                        # give up after 8 misses (120 s)
PasswordAuthentication no                    # key-only auth
AuthenticationMethods publickey              # only pubkey auth can succeed
KbdInteractiveAuthentication no              # no keyboard-interactive (PAM password)
ChallengeResponseAuthentication no           # same, for sshd before 8.7
```

A base image that ships keyboard-interactive enabled would otherwise allow
password auth through PAM despite `PasswordAuthentication no`.
`AuthenticationMethods publickey` blocks that path, and the two `no` lines
block it again. Both names are written because before OpenSSH 8.7 they are
separate settings, and `ChallengeResponseAuthentication` defaults to `yes`.
sshd 7.6 and later accepts both names.

These directives apply to the main `sshd_config` only. sshd uses the first
value it reads, and a stock `Include /etc/ssh/sshd_config.d/*.conf` comes
before the appended block. A drop-in file under `sshd_config.d` can therefore
override any of them.

The 120 s server tolerance sits above a client that runs
`ServerAliveInterval 30` with `ServerAliveCountMax 3` (90 s). The client must
be the side that decides that a connection is dead. If `sshd` gives up first,
a short network interruption ends a session that the client would keep. If you
raise the client's tolerance, raise the server's tolerance too.

`sshd` reads `/etc/ssh/authorized_keys`. `configure` also creates
`/etc/ssh/authorized_keys.d/` for one-file-per-key drops; concatenate them
into the main file after each change (the README's connect step shows one
way).

## Environment propagation

`start` writes its own environment to `/etc/environment`, and `pam_env` gives
SSH shells the same variables. `start` runs under `sudo`, so that environment
is what `sudo` lets through: sudo's own defaults (such as `PATH`) and the
four AWS variables that `configure` adds to `env_keep`. To propagate more variables, extend
`env_keep` in your own sudoers file, or grant `SETENV:` in the sudoers line
and launch with `sudo -E`.

The snapshot excludes `HOME`, `USER`, `MAIL`, `LC_ALL`, `LS_COLORS`, `LANG`,
`LANGUAGE`, `HOSTNAME`, `PWD`, `TERM`, `SHLVL`, `_`, and each variable that
starts with `BASH_FUNC_`. `START_SSH` is always written as `false`, so SSH
sessions get `false`. The daemon also starts the SSM agent with `false`,
so SSM sessions, which inherit the agent's environment, get it too. If your entrypoint launches
the daemon when `START_SSH=true`, the pin stops an SSH login from launching a
second daemon.

Values lose newlines and quote characters, because `pam_env` does not evaluate
shell escapes. The file is written at mode 0600 through a tempfile and rename.
The stock Ubuntu file exists at 0644, and a truncate-in-place would leave
credentials world-readable.

## Shutdown budget

| Step | Bound |
|---|---|
| `stop` waits for a live daemon | 25 s, then `SIGKILL` |
| A replacement `start` waits for the previous daemon | 25 s, then `SIGKILL` |
| Daemon waits for the agent after `SIGTERM` | 10 s, then `SIGKILL`, 2 s reap |
| `DeregisterManagedInstance` | 8 s |
| Any single AWS SDK operation | 20 s |
| Typical clean stop in Studio | 7 s, almost all of it the agent's own graceful exit |

A unit test pins the inequality: the `stop` budget exceeds the daemon's
worst-case shutdown.

## Failure handling

- **Concurrent start**: `flock` on the PID file. The new daemon sends
  `SIGTERM` to a live previous daemon and waits for its shutdown before
  `SIGKILL`. The kernel releases a dead daemon's lock.
- **Restart after a hard kill**: a registration file left by a daemon that
  died without cleanup is deregistered before a new activation is created.
- **Early signal**: the daemon installs its signal handlers before `sshd`
  starts, so a signal during activation or registration still runs cleanup.
- **Failed registration**: `sshd` is stopped and the lock released.
- **Clean stop**: `stop` signals the daemon instead of killing its agent, and
  waits for the daemon's normal shutdown, so the daemon exits 0. `stop` also
  stops an agent that outlived a hard-killed daemon before it deregisters.
- **Malformed metadata**: a missing `resource-metadata.json` is a debug log
  and a skip; corrupt JSON is a warning and a skip.
- **Malformed sudoers**: each sudoers file is written to a tempfile, validated
  with `visudo -cf`, and only then renamed into place.
