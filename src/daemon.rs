//! The daemon (`sagemaker-ssh start`): the start sequence, signal handling,
//! and cleanup. It supervises `amazon-ssm-agent` as its child process and
//! controls `sshd` through `service ssh`; `sshd` is not its child.
//!
//! `run_daemon` is the `start` subcommand. Its order is load-bearing:
//!
//! 1. Take the PID lock. A live previous daemon gets `SIGTERM` and runs its
//!    own shutdown first.
//! 2. Stop an SSM agent that outlived a hard-killed daemon.
//! 3. Install `SIGTERM`/`SIGINT` handlers, before any step below can be
//!    interrupted.
//! 4. Deregister a managed instance left by a hard-killed daemon.
//! 5. Write `/etc/environment`, then start `sshd`. Both are local only.
//! 6. Resolve the owner. A failure here stops before any AWS resource exists.
//! 7. Create the SSM activation and register the agent with it.
//! 8. Run the agent in the foreground until a signal or its exit.
//!
//! Every exit from steps 3 to 8 (success, error, or signal) runs the same
//! cleanup: deregister, stop `sshd`, release the lock. A signal during
//! activation or registration therefore cannot leave a registered instance.
//! `docs/diagrams/start-sequence.svg` draws this sequence.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use aws_config::SdkConfig;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::{aws, env, metadata, owner, pidlock, sshd, ssm};

/// The SSM agent's name in `/proc/<pid>/comm`. The kernel truncates `comm`
/// to 15 bytes (`TASK_COMM_LEN - 1`), and `amazon-ssm-agent` is 16, so this
/// is one byte short on purpose. `pkill -x` on it matches only the agent;
/// `pkill -f amazon-ssm-agent` would also match any command line that
/// contains the name, such as `journalctl -u amazon-ssm-agent`.
const AGENT_COMM: &str = "amazon-ssm-agen";

/// How long the daemon waits for its agent to exit after `SIGTERM`.
const AGENT_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// How long the daemon waits to reap the agent after `SIGKILL`.
const AGENT_REAP_GRACE: Duration = Duration::from_secs(2);

/// How long a signaled daemon waits for `amazon-ssm-agent -register` to
/// finish. The blocking task cannot be cancelled, and the subprocess is not
/// killed: if it creates a managed instance, cleanup must see the
/// registration file to deregister it.
///
/// This is longer than `STOP_GRACE` on purpose. A `stop` during
/// registration kills the daemon, then stops the agent and deregisters by
/// itself. `-register` has the agent's `comm`, so `stop` kills it too, and
/// an instance created at that moment can be left with no registration
/// file.
const REGISTRATION_SETTLE: Duration = Duration::from_secs(30);

/// How long `stop` waits for a live daemon to finish its own shutdown before
/// `SIGKILL`. It must exceed the daemon's worst case: agent shutdown and
/// reap, deregistration (`ssm::DEREGISTER_TIMEOUT`), and `service ssh stop`.
/// Otherwise `stop` kills a daemon that is doing what `stop` asked for.
/// `stop_grace_exceeds_daemon_shutdown_budget` pins the inequality.
/// `service ssh stop` has no timeout; the test allows it 3 s.
const STOP_GRACE: Duration = pidlock::DEFAULT_GRACE;

/// How long to wait for an orphaned agent to exit after `SIGTERM`.
const AGENT_STOP_GRACE: Duration = Duration::from_secs(3);

/// The `start` subcommand. Blocks until a signal arrives or the agent exits.
/// The module doc gives the sequence and why its order matters.
///
/// A non-empty `owner_override` (`--owner`) wins over the owner file. The
/// lifecycle script passes it so the root daemon does not depend on reading
/// a file that `sagemaker-user` wrote.
pub async fn run_daemon(owner_override: Option<String>) -> Result<()> {
    tracing::info!("starting sagemaker-ssh daemon");

    // A live previous daemon gets SIGTERM here and runs its own shutdown
    // (agent stop, deregistration) before this one continues.
    pidlock::acquire()?;

    // A hard-killed daemon can leave its agent running. Stop it before
    // the stale registration is deregistered below.
    stop_orphaned_agent();

    // Resolved outside the fallible block: cleanup needs it on every path.
    let region = aws::detect_region().unwrap_or_else(|| {
        tracing::warn!(
            default = aws::DEFAULT_REGION,
            "AWS region not found in environment, falling back to default",
        );
        aws::DEFAULT_REGION.to_string()
    });
    tracing::info!(region = %region, "using AWS region");

    let sdk_config = aws::load_sdk_config(&region).await;

    // Every fallible step runs inside this block, so a `?` return still
    // reaches the cleanup after it.
    let result: Result<()> = async {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

        // A daemon that died without cleanup (SIGKILL, OOM kill, the pidlock
        // escalation) leaves a registration file that names a live managed
        // instance. Deregister it so that a restart does not leave a stale
        // `mi-*` under the owner's tag. No-op without a registration file.
        tokio::select! {
            biased;
            _ = sigterm.recv() => {
                anyhow::bail!("SIGTERM received during stale registration cleanup");
            }
            _ = sigint.recv() => {
                anyhow::bail!("SIGINT received during stale registration cleanup");
            }
            _ = ssm::deregister_instance(&sdk_config) => {}
        }

        let probe = metadata::detect();
        tracing::info!(
            resource_name = %probe.resource.resource_name,
            resource_arn = %probe.resource.resource_arn,
            "detected SageMaker resource"
        );

        // Before sshd, so the first SSH session already sees the variables.
        env::save_environment("/etc/environment")?;
        sshd::start()?;

        // Before any SSM call: an instance without a usable `SSHOwner` tag
        // is registered but cannot be found.
        let owner = resolve_owner(owner_override)?;

        run_daemon_inner(&mut sigterm, &mut sigint, &sdk_config, &owner, &probe).await
    }
    .await;

    // Cleanup for every exit path. Without a registration file,
    // `deregister_instance` returns before it makes an AWS call.
    ssm::deregister_instance(&sdk_config).await;
    sshd::stop();
    pidlock::release();

    tracing::info!("shutdown complete");
    result
}

/// Activation, registration, and the foreground agent. Each step returns
/// early on a signal; the caller's cleanup runs either way.
async fn run_daemon_inner(
    sigterm: &mut tokio::signal::unix::Signal,
    sigint: &mut tokio::signal::unix::Signal,
    sdk_config: &SdkConfig,
    owner: &str,
    probe: &metadata::Probe,
) -> Result<()> {
    // A signal here leaves an activation but no managed instance. The
    // unused activation expires after 24 hours (the CreateActivation
    // default), so there is nothing to deregister.
    let activation = tokio::select! {
        biased;
        _ = sigterm.recv() => {
            anyhow::bail!("SIGTERM received during SSM activation");
        }
        _ = sigint.recv() => {
            anyhow::bail!("SIGINT received during SSM activation");
        }
        r = ssm::create_activation(sdk_config, owner, &probe.resource, probe.resource_json.as_ref()) => {
            r.context("SSM activation failed")?
        }
    };

    // The `-register` subprocess takes the region as a flag.
    let region_for_reg = sdk_config
        .region()
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| aws::DEFAULT_REGION.to_string());

    // `-register` blocks, so it runs on the blocking pool. See
    // `REGISTRATION_SETTLE` for what a signal does while it runs.
    let code = activation.code.clone();
    let id = activation.id.clone();
    let reg_handle =
        tokio::task::spawn_blocking(move || ssm::register_agent(&code, &id, &region_for_reg));
    tokio::pin!(reg_handle);

    tokio::select! {
        biased;
        _ = sigterm.recv() => {
            tracing::warn!(
                settle_secs = REGISTRATION_SETTLE.as_secs(),
                "SIGTERM during SSM registration; waiting for the subprocess so cleanup can deregister"
            );
            let _ = tokio::time::timeout(REGISTRATION_SETTLE, &mut reg_handle).await;
            anyhow::bail!("SIGTERM received during SSM registration");
        }
        _ = sigint.recv() => {
            tracing::warn!(
                settle_secs = REGISTRATION_SETTLE.as_secs(),
                "SIGINT during SSM registration; waiting for the subprocess so cleanup can deregister"
            );
            let _ = tokio::time::timeout(REGISTRATION_SETTLE, &mut reg_handle).await;
            anyhow::bail!("SIGINT received during SSM registration");
        }
        r = &mut reg_handle => {
            r.context("SSM registration task panicked")??;
        }
    }

    run_agent_foreground(sigterm, sigint).await
}

/// Run the agent as a child and wait for it to exit or for a signal.
///
/// On a signal: `SIGTERM` the agent, wait `AGENT_SHUTDOWN_GRACE`, then
/// `SIGKILL`, and wait up to `AGENT_REAP_GRACE` to reap it. This is best
/// effort: deregistration runs after it returns, and the agent should be
/// gone by then, but a failed signal or a reap timeout is only logged.
async fn run_agent_foreground(
    sigterm: &mut tokio::signal::unix::Signal,
    sigint: &mut tokio::signal::unix::Signal,
) -> Result<()> {
    tracing::info!("starting SSM agent (foreground)");
    let child = match agent_command().spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn amazon-ssm-agent");
            return Err(anyhow::anyhow!("failed to start amazon-ssm-agent: {e}"));
        }
    };

    let child_pid = child.id();
    // Cannot fail on Linux: PIDs are at most PID_MAX_LIMIT (2^22). Checked
    // instead of `as i32` so that a violation is an error, not a wrong PID.
    let child_pid_i32 = i32::try_from(child_pid).context("SSM agent PID exceeds i32::MAX")?;
    tracing::info!(pid = child_pid, "SSM agent started");

    // The handle is kept so the shutdown path below can keep waiting on the
    // same child after the select has returned.
    let mut wait_handle = {
        let mut child = child;
        tokio::task::spawn_blocking(move || child.wait())
    };

    let signal_name: &str = tokio::select! {
        status = &mut wait_handle => {
            let status = status??;
            tracing::error!(exit_status = %status, "SSM agent exited unexpectedly");
            return Err(anyhow::anyhow!("SSM agent exited unexpectedly: {status}"));
        }
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
    };

    tracing::info!(
        signal = signal_name,
        pid = child_pid,
        "requesting SSM agent shutdown"
    );
    // If the child already exited, this signals its zombie, or, once the
    // blocking `wait` has reaped it, a free PID. The error is ignored.
    let _ = kill(Pid::from_raw(child_pid_i32), Signal::SIGTERM);

    match tokio::time::timeout(AGENT_SHUTDOWN_GRACE, &mut wait_handle).await {
        Ok(Ok(Ok(status))) => {
            tracing::info!(exit_status = %status, "SSM agent exited gracefully");
        }
        Ok(Ok(Err(e))) => {
            tracing::warn!(error = %e, "waiting on SSM agent failed");
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "SSM agent wait task panicked");
        }
        Err(_) => {
            tracing::warn!(
                pid = child_pid,
                grace_secs = AGENT_SHUTDOWN_GRACE.as_secs(),
                "SSM agent did not exit within the grace period, escalating to SIGKILL"
            );
            let _ = kill(Pid::from_raw(child_pid_i32), Signal::SIGKILL);
            let _ = tokio::time::timeout(AGENT_REAP_GRACE, wait_handle).await;
        }
    }

    Ok(())
}

/// The foreground agent, with `START_SSH=false` in its environment.
///
/// SSM session shells inherit the agent's environment directly, without
/// `pam_env`. The daemon itself may run with `START_SSH=true`. A session
/// that inherited `true` could trigger an image hook that starts a second
/// daemon, and that daemon's `pidlock::acquire` would `SIGTERM` this one.
fn agent_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("amazon-ssm-agent");
    cmd.env("START_SSH", "false");
    cmd
}

/// The `stop` subcommand.
///
/// Taking the lock sends `SIGTERM` to a live daemon and waits for it to
/// exit, so the daemon runs its own shutdown. `stop` does not
/// kill the agent directly: the daemon would then see an unexpected agent
/// exit, and both processes would deregister the same instance.
///
/// The steps after the lock repeat the daemon's cleanup for a daemon that
/// was already dead or had to be killed.
pub async fn stop_all() -> Result<()> {
    tracing::info!("stopping sagemaker-ssh");
    pidlock::acquire_within(STOP_GRACE)?;
    stop_orphaned_agent();
    let region = aws::detect_region().unwrap_or_else(|| aws::DEFAULT_REGION.to_string());
    let sdk_config = aws::load_sdk_config(&region).await;
    ssm::deregister_instance(&sdk_config).await;
    sshd::stop();
    pidlock::release();
    tracing::info!("stopped");
    Ok(())
}

/// Stop an agent that outlived its daemon: `SIGTERM`, wait up to
/// `AGENT_STOP_GRACE`, then `SIGKILL`. Matches by `AGENT_COMM`.
fn stop_orphaned_agent() {
    if !agent_process_running() {
        tracing::debug!("no SSM agent process running");
        return;
    }
    tracing::warn!("SSM agent outlived its daemon; stopping it");
    let _ = std::process::Command::new("pkill")
        .args(["-x", AGENT_COMM])
        .status();
    let deadline = Instant::now() + AGENT_STOP_GRACE;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        if !agent_process_running() {
            tracing::info!("SSM agent stopped");
            return;
        }
    }
    tracing::warn!(
        grace_secs = AGENT_STOP_GRACE.as_secs(),
        "SSM agent did not exit within the grace period, sending SIGKILL"
    );
    let _ = std::process::Command::new("pkill")
        .args(["-KILL", "-x", AGENT_COMM])
        .status();
    std::thread::sleep(Duration::from_millis(200));
    tracing::info!("SSM agent stopped");
}

fn agent_process_running() -> bool {
    std::process::Command::new("pgrep")
        .args(["-x", AGENT_COMM])
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The `status` subcommand. Prints the state of `sshd` and the agent, and the
/// managed instance ID if registered. Returns an error if either is down.
pub fn health_check() -> Result<()> {
    let sshd_ok = is_process_running("sshd");
    let agent_ok = is_process_running("amazon-ssm-agent");

    println!("sshd: {}", if sshd_ok { "running" } else { "stopped" });
    println!(
        "ssm-agent: {}",
        if agent_ok { "running" } else { "stopped" }
    );

    if let Ok(content) = std::fs::read_to_string("/var/lib/amazon/ssm/registration")
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&content)
        && let Some(id) = json.get("ManagedInstanceID").and_then(|v| v.as_str())
    {
        println!("instance-id: {id}");
    }

    if sshd_ok && agent_ok {
        Ok(())
    } else {
        anyhow::bail!(
            "degraded: sshd={}, ssm-agent={}",
            if sshd_ok { "running" } else { "stopped" },
            if agent_ok { "running" } else { "stopped" },
        );
    }
}

/// Whether a process named `name` is running.
///
/// A name that fits in `comm` (15 bytes) is matched exactly against `comm`.
/// A longer name can never equal its truncated `comm`, so it is matched
/// as a whole path component anywhere in the command line: `(^|/)name($| )`
/// matches `/usr/bin/amazon-ssm-agent` and not `vim amazon-ssm-agent.log`.
/// It also matches `less /usr/bin/amazon-ssm-agent`, which is acceptable
/// for a health report.
fn is_process_running(name: &str) -> bool {
    const COMM_MAX: usize = 15;

    let mut cmd = std::process::Command::new("pgrep");
    if name.len() <= COMM_MAX {
        cmd.args(["-x", name]);
    } else {
        let pattern = format!("(^|/){name}($| )");
        cmd.arg("-f").arg(pattern);
    }
    cmd.stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Resolve the owner: a non-empty `--owner` value, else the owner file.
///
/// There is no fallback value. A placeholder owner registers an instance
/// that nobody can find, so a missing owner is an error. The error names
/// the path and the effective UID, so the log shows why the read failed.
fn resolve_owner(owner_override: Option<String>) -> Result<String> {
    resolve_owner_at(owner_override, owner::OWNER_FILE)
}

/// `resolve_owner` with the owner-file path as a parameter, for tests.
pub(crate) fn resolve_owner_at(owner_override: Option<String>, path: &str) -> Result<String> {
    if let Some(o) = owner_override
        && !o.trim().is_empty()
    {
        let trimmed = o.trim().to_string();
        tracing::info!(owner = %trimmed, source = "cli_flag", "resolved instance owner");
        return Ok(trimmed);
    }

    let euid = nix::unistd::geteuid();
    let owner = owner::read(path).with_context(|| {
        format!(
            "owner resolution failed (source=file, path={path}, euid={euid}); \
             pass --owner explicitly from the lifecycle script to bypass the file"
        )
    })?;
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        anyhow::bail!(
            "owner file {path} is empty (euid={euid}); pass --owner explicitly from the lifecycle script"
        );
    }
    tracing::info!(owner = %trimmed, source = "file", "resolved instance owner");
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No process's `comm` can equal the 16-byte name, so a "fixed"
    /// `AGENT_COMM` would make `pkill -x` match nothing.
    #[test]
    fn agent_comm_matches_kernel_truncation() {
        const FULL_AGENT_NAME: &str = "amazon-ssm-agent";
        assert_eq!(FULL_AGENT_NAME.len(), 16);
        assert_eq!(AGENT_COMM.len(), 15);
        assert_eq!(AGENT_COMM, &FULL_AGENT_NAME[..15]);
    }

    /// Asserts the inequality, not the literal values, so the budgets
    /// cannot drift apart.
    #[test]
    fn stop_grace_exceeds_daemon_shutdown_budget() {
        let daemon_worst_case =
            AGENT_SHUTDOWN_GRACE + AGENT_REAP_GRACE + crate::ssm::DEREGISTER_TIMEOUT;
        let sshd_stop_margin = Duration::from_secs(3);
        assert!(
            STOP_GRACE >= daemon_worst_case + sshd_stop_margin,
            "STOP_GRACE {:?} must be at least the daemon's worst case {:?} plus {:?} for sshd stop",
            STOP_GRACE,
            daemon_worst_case,
            sshd_stop_margin,
        );
    }

    #[test]
    fn agent_command_pins_start_ssh_false() {
        let cmd = agent_command();
        let start_ssh = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("START_SSH"))
            .and_then(|(_, v)| v);
        assert_eq!(start_ssh, Some(std::ffi::OsStr::new("false")));
    }

    #[test]
    fn resolve_owner_prefers_cli_override() {
        let owner =
            resolve_owner_at(Some("cli.user".to_string()), "/nonexistent/sandbox/.owner").unwrap();
        assert_eq!(owner, "cli.user");
    }

    #[test]
    fn resolve_owner_trims_cli_override() {
        let owner = resolve_owner_at(
            Some("  padded.user\n".to_string()),
            "/nonexistent/sandbox/.owner",
        )
        .unwrap();
        assert_eq!(owner, "padded.user");
    }

    #[test]
    fn resolve_owner_empty_cli_override_falls_through_to_file() {
        let err = resolve_owner_at(
            Some("   ".to_string()),
            "/nonexistent/sandbox/.sm-ssh-owner",
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("owner resolution failed"),
            "expected actionable error, got: {msg}"
        );
    }

    #[test]
    fn resolve_owner_reads_file_when_no_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        std::fs::write(&path, "file.user\n").unwrap();

        let owner = resolve_owner_at(None, path.to_str().unwrap()).unwrap();
        assert_eq!(owner, "file.user");
    }

    #[test]
    fn resolve_owner_rejects_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sm-ssh-owner");
        std::fs::write(&path, "   \n").unwrap();

        let err = resolve_owner_at(None, path.to_str().unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("is empty"),
            "expected empty-file error, got: {err}"
        );
    }
}
