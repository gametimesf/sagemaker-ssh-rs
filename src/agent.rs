//! Daemon lifecycle orchestration.
//!
//! Coordinates the startup sequence (env save → sshd → SSM activation →
//! agent registration → foreground agent), handles signals, and ensures
//! cleanup on all exit paths (success, error, SIGTERM/SIGINT).
//!
//! Error-path invariant: once sshd is started, **all** exit paths run the
//! outer cleanup (deregister → sshd::stop → pidlock::release). Signal-triggered
//! exits during SSM activation / registration flow through the same outer
//! cleanup so any partially created managed instance is deregistered.

use std::time::Duration;

use anyhow::{Context, Result};
use aws_config::SdkConfig;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::{aws, env, metadata, owner, pidlock, sshd, ssm};

/// `/proc/PID/comm` for amazon-ssm-agent, as the kernel exposes it.
///
/// Linux writes comm from the executable basename and truncates to
/// `TASK_COMM_LEN - 1` (15 bytes). The agent binary is `amazon-ssm-agent`
/// (16 bytes), so the kernel-visible value is the 15-byte prefix below.
/// `pkill -x` against this exact string matches only the agent process
/// and avoids the substring hazard of `pkill -f amazon-ssm-agent`, which
/// matched against the full `/proc/PID/cmdline` and would also terminate
/// any sibling process containing the substring (a `journalctl -u
/// amazon-ssm-agent` invocation, a tail of an agent log, an editor open
/// on a related source file).
///
/// Future readers: this string is intentionally one byte shorter than
/// the full agent name. Do not append the trailing `t`. The unit test in
/// this module pins the invariant so a "fix" fails loudly.
const AGENT_COMM: &str = "amazon-ssm-agen";

/// Run the full daemon lifecycle. Blocks until signal or agent exit.
///
/// `owner_override` takes precedence over the owner file when non-empty; the
/// LCC uses this to pass the IAM username explicitly so the daemon is not
/// coupled to the owner file's cross-session read visibility.
///
/// Sequence:
/// 1. Acquire PID lock (flock held until process exit)
/// 2. Resolve region (used by cleanup even if the scoped body errors)
/// 3. Scoped body (any early-return flows through the cleanup below):
///    a. Register signal handlers
///    b. Read resource metadata
///    c. Save environment to /etc/environment (atomic, 0600)
///    d. Start sshd (local-only side effect)
///    e. Resolve owner — MUST run before any SSM call
///    f. Create SSM activation + register agent (signal-aware)
///    g. Run agent in foreground (blocks; signal triggers graceful shutdown)
/// 4. Cleanup: deregister instance, stop sshd, release pidlock
pub async fn run_daemon(owner_override: Option<String>) -> Result<()> {
    tracing::info!("starting baseline-ssh daemon");

    // Clean up an SSM agent left running by a hard-killed previous
    // daemon. Exact-comm match against the kernel-truncated agent name;
    // see the `AGENT_COMM` doc for the rationale and the substring
    // hazard this avoids.
    let _ = std::process::Command::new("pkill")
        .args(["-x", AGENT_COMM])
        .status();

    pidlock::acquire()?;

    // Resolve region up front so it's available to cleanup below even if the
    // scoped body returns early.
    let region = aws::detect_region().unwrap_or_else(|| {
        tracing::warn!(
            default = aws::DEFAULT_REGION,
            "AWS region not found in environment, falling back to default",
        );
        aws::DEFAULT_REGION.to_string()
    });
    tracing::info!(region = %region, "using AWS region");

    // Build the SDK config once and reuse it for every AWS call (SSM
    // CreateActivation, STS GetCallerIdentity, SageMaker DescribeDomain, SSM
    // DeregisterManagedInstance). Each call previously rebuilt the credential
    // provider chain and HTTP client from scratch; sharing one config cuts
    // that startup work to a single round.
    let sdk_config = aws::load_sdk_config(&region).await;

    // Everything fallible runs inside this block so `?` early-returns flow
    // through the unconditional cleanup below. Without the scope, a pre-SSM
    // error (resolve_owner, env::save_environment, sshd::start) would leave
    // /var/run/baseline-ssh.pid on disk.
    let result: Result<()> = async {
        // Register signal handlers early so SIGTERM during SSM activation or
        // registration is caught by the selects inside run_daemon_inner.
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

        let probe = metadata::detect();
        tracing::info!(
            resource_name = %probe.resource.resource_name,
            resource_arn = %probe.resource.resource_arn,
            "detected SageMaker resource"
        );

        // Save environment before sshd so SSH sessions inherit container env vars
        env::save_environment("/etc/environment")?;

        // Start sshd (local-only; safe to run before owner resolution).
        sshd::start()?;

        // Resolve owner AFTER env/sshd (both local-only) but BEFORE any SSM
        // activation so a missing/empty identity never produces a zombie
        // managed instance.
        let owner = resolve_owner(owner_override)?;

        run_daemon_inner(&mut sigterm, &mut sigint, &sdk_config, &owner, &probe).await
    }
    .await;

    // Unconditional cleanup for every exit path (success, error, signal).
    // `deregister_instance` is a no-op if no registration file exists, so
    // pre-SSM errors pay zero cost here.
    ssm::deregister_instance(&sdk_config).await;
    sshd::stop();
    pidlock::release();

    tracing::info!("shutdown complete");
    result
}

/// Inner daemon loop: activation, registration, and foreground agent.
/// All signal-aware; outer `run_daemon` handles unconditional cleanup.
async fn run_daemon_inner(
    sigterm: &mut tokio::signal::unix::Signal,
    sigint: &mut tokio::signal::unix::Signal,
    sdk_config: &SdkConfig,
    owner: &str,
    probe: &metadata::Probe,
) -> Result<()> {
    // Create activation. Signal received here leaves no registered instance
    // (activation without registration = unused entitlement that expires
    // naturally in 30 days), so outer `deregister_instance` is a no-op.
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

    // Region for the blocking `amazon-ssm-agent -register` subprocess. The
    // SDK config carries it but the subprocess takes a CLI flag, so we read
    // it back out of the config rather than threading the &str separately.
    let region_for_reg = sdk_config
        .region()
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| aws::DEFAULT_REGION.to_string());

    // Register the SSM agent. `amazon-ssm-agent -register` is a blocking
    // subprocess, so it runs inside spawn_blocking. If a signal arrives
    // while the subprocess is mid-flight, we cannot cleanly cancel it; the
    // safest thing is to wait up to 30s for it to settle so that if a
    // managed instance _was_ created (the registration file will exist),
    // outer cleanup can deregister it.
    let code = activation.code.clone();
    let id = activation.id.clone();
    let reg_handle =
        tokio::task::spawn_blocking(move || ssm::register_agent(&code, &id, &region_for_reg));
    tokio::pin!(reg_handle);

    tokio::select! {
        biased;
        _ = sigterm.recv() => {
            tracing::warn!(
                "SIGTERM during SSM registration; waiting up to 30s for subprocess to settle so outer cleanup can deregister"
            );
            let _ = tokio::time::timeout(Duration::from_secs(30), &mut reg_handle).await;
            anyhow::bail!("SIGTERM received during SSM registration");
        }
        _ = sigint.recv() => {
            tracing::warn!(
                "SIGINT during SSM registration; waiting up to 30s for subprocess to settle"
            );
            let _ = tokio::time::timeout(Duration::from_secs(30), &mut reg_handle).await;
            anyhow::bail!("SIGINT received during SSM registration");
        }
        r = &mut reg_handle => {
            r.context("SSM registration task panicked")??;
        }
    }

    // Foreground agent: blocks until signal or agent exits.
    run_agent_foreground(sigterm, sigint).await
}

/// Spawn amazon-ssm-agent and block until it exits or a signal is received.
///
/// On signal: send SIGTERM, wait up to 10s for graceful shutdown, escalate
/// to SIGKILL if the child is still alive. Returning from this function
/// guarantees the child is no longer running, so outer cleanup
/// (`deregister_instance`) does not race against the agent's own shutdown.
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
    // Linux's `kernel.pid_max` defaults to ~4 million and never approaches
    // i32::MAX, so this conversion cannot realistically fail. Keep the
    // checked variant anyway; a panic from `as i32` truncation if the
    // kernel ever ships a wider PID type would be far more confusing than
    // a typed error on a documented impossibility.
    let child_pid_i32 = i32::try_from(child_pid)
        .context("SSM agent PID exceeds i32::MAX (kernel pid_max misconfiguration)")?;
    tracing::info!(pid = child_pid, "SSM agent started");

    // Move `child` into spawn_blocking but retain the JoinHandle so we can
    // keep waiting on it after the signal-triggered shutdown branch fires.
    // Without this, cleanup (deregister, sshd::stop, pidlock::release) would
    // race the SSM agent's own graceful shutdown and potentially run while
    // the child is still registered.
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
    // ESRCH (if the child already exited between the select and this kill)
    // is ignored; the wait below observes the exit either way.
    let _ = kill(Pid::from_raw(child_pid_i32), Signal::SIGTERM);

    match tokio::time::timeout(Duration::from_secs(10), &mut wait_handle).await {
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
                "SSM agent did not exit within 10s, escalating to SIGKILL"
            );
            // ESRCH is harmless if the child exited during the 10s window.
            let _ = kill(Pid::from_raw(child_pid_i32), Signal::SIGKILL);
            let _ = tokio::time::timeout(Duration::from_secs(2), wait_handle).await;
        }
    }

    Ok(())
}

/// Command for the foreground SSM agent, with `START_SSH=false` pinned in the
/// child environment. SSM session shells inherit the agent's environment
/// directly (no pam_env, no /etc/environment pass), and the LCC launches this
/// daemon with `START_SSH=true`; a session inheriting `true` would re-trigger
/// any image hook keyed on it, and the re-entered daemon's pidlock acquire
/// would SIGTERM the live one. The env pin replaces the process-wide
/// `set_var("START_SSH", "false")` that `save_environment` used to perform,
/// which is unsafe in edition 2024.
fn agent_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("amazon-ssm-agent");
    cmd.env("START_SSH", "false");
    cmd
}

/// Stop all managed processes. Called by the external `stop` subcommand.
///
/// Async so that `ssm::deregister_instance` can run. Without it, repeated
/// stop/start cycles would accumulate orphan managed instances in AWS.
pub async fn stop_all() -> Result<()> {
    tracing::info!("stopping baseline-ssh");
    // Exact-comm match against the kernel-truncated agent name. See
    // `AGENT_COMM` for the rationale and the substring hazard this
    // avoids relative to `pkill -f amazon-ssm-agent`.
    let _ = std::process::Command::new("pkill")
        .args(["-x", AGENT_COMM])
        .status();
    let region = aws::detect_region().unwrap_or_else(|| aws::DEFAULT_REGION.to_string());
    let sdk_config = aws::load_sdk_config(&region).await;
    ssm::deregister_instance(&sdk_config).await;
    sshd::stop();
    pidlock::release();
    tracing::info!("stopped");
    Ok(())
}

/// Check health of sshd and SSM agent. Returns error if either is not running.
pub fn health_check() -> Result<()> {
    let sshd_ok = is_process_running("sshd");
    let agent_ok = is_process_running("amazon-ssm-agent");

    println!("sshd: {}", if sshd_ok { "running" } else { "stopped" });
    println!(
        "ssm-agent: {}",
        if agent_ok { "running" } else { "stopped" }
    );

    // Print instance ID if registered. `read_to_string` returns Err(NotFound)
    // when the file is missing, so a separate `exists()` would only add a
    // redundant stat() and a TOCTOU window between the check and the read.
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

/// Check whether a process named `name` is running.
///
/// Linux truncates `/proc/PID/comm` to 15 bytes (`TASK_COMM_LEN - 1`), so a
/// naive `pgrep -x amazon-ssm-agent` (16 chars) never matches and
/// `health_check` would always report `ssm-agent: stopped` — silently lying.
/// For names that fit in `comm` we keep the exact-match against comm; for
/// longer names we match against the full command line, anchored on a path
/// boundary so `vim amazon-ssm-agent.log` doesn't false-match.
fn is_process_running(name: &str) -> bool {
    // Linux's comm limit is 15 visible bytes; macOS is similar. Use 15 as
    // the threshold for both since this binary only ships on Linux.
    const COMM_MAX: usize = 15;

    let mut cmd = std::process::Command::new("pgrep");
    if name.len() <= COMM_MAX {
        cmd.args(["-x", name]);
    } else {
        // (^|/)<name>($| ) — name appears as the executable basename,
        // optionally with a path prefix, and either ends the command line
        // or is followed by an argument-separating space.
        let pattern = format!("(^|/){name}($| )");
        cmd.arg("-f").arg(pattern);
    }
    cmd.stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Resolve the owner identity, preferring the CLI override over the file.
///
/// Errors are actionable — they include the path, effective uid, and
/// resolution source so a crash loop in CloudWatch Logs points straight at
/// the cause (the historical silent `"unknown"` fallback hid all of this).
fn resolve_owner(owner_override: Option<String>) -> Result<String> {
    resolve_owner_at(owner_override, owner::OWNER_FILE)
}

/// Testable core of `resolve_owner` that accepts the owner-file path.
/// Production code always calls the zero-path wrapper above; the
/// `pub(crate)` visibility exists so the cross-module bridge test in
/// `ssm::tests` can prove that the value resolved here lands verbatim in
/// the `SSHOwner` SSM tag.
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
             pass --owner explicitly from the LCC to bypass the file"
        )
    })?;
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        anyhow::bail!(
            "owner file {path} is empty (euid={euid}); pass --owner explicitly from the LCC"
        );
    }
    tracing::info!(owner = %trimmed, source = "file", "resolved instance owner");
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the kernel's `TASK_COMM_LEN - 1` truncation invariant for the
    /// agent name. The agent binary is `amazon-ssm-agent` (16 bytes), the
    /// kernel writes a 15-byte prefix to `/proc/PID/comm`, and our `pkill
    /// -x` cleanup must match that 15-byte form. A future contributor
    /// "fixing" `AGENT_COMM` to the full 16-byte name would silently
    /// break cleanup (no PID's comm could ever equal the 16-byte string),
    /// and this test fails loudly the moment they try.
    #[test]
    fn agent_comm_matches_kernel_truncation() {
        const FULL_AGENT_NAME: &str = "amazon-ssm-agent";
        assert_eq!(FULL_AGENT_NAME.len(), 16);
        assert_eq!(AGENT_COMM.len(), 15);
        assert_eq!(AGENT_COMM, &FULL_AGENT_NAME[..15]);
    }

    /// Pin the re-entry guard: SSM session shells inherit the agent's
    /// environment verbatim, so the agent child must carry START_SSH=false
    /// even though the daemon itself was launched with START_SSH=true.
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
        // Hermetic — point at a path guaranteed not to exist so we always
        // exercise the file-error branch regardless of the host environment.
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
