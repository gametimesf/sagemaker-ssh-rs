//! baseline-ssh: SSH daemon for AWS SageMaker containers.
//!
//! Provides SSH access to SageMaker Studio, Notebook, Training, Processing,
//! and Transform containers via AWS Systems Manager (SSM) Session Manager.
//! Replaces the Python/bash `sagemaker-ssh-helper` with a single static binary.
//!
//! # Subcommands
//!
//! - `configure` — patch sshd_config, write SSM agent config, create sudoers
//! - `set-owner` — record the IAM user who owns this instance
//! - `start` — launch sshd, create SSM activation, register + run agent
//! - `stop` / `status` — process management
//! - `wait` — block entrypoint for training/processing SSH access
//!
//! # Logging
//!
//! Set `RUST_LOG=baseline_ssh=debug` for verbose diagnostic output.
//! All log lines use structured tracing fields for CloudWatch Logs Insights queries.

mod agent;
mod aws;
mod configure;
mod env;
mod metadata;
mod owner;
mod pidlock;
mod sshd;
mod ssm;
mod tags;
mod wait;

use std::os::fd::{AsRawFd, RawFd};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

const PID1_STDOUT: &str = "/proc/1/fd/1";

/// CLI entrypoint. Parsed by clap from command-line arguments.
#[derive(Parser)]
#[command(name = "baseline-ssh", about = "SSH daemon for SageMaker containers")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// Top-level subcommands matching the daemon lifecycle phases.
#[derive(Subcommand)]
enum Commands {
    /// Configure sshd, SSM agent, and sudoers (no network, no apt)
    Configure,
    /// Set the SSH owner identity (idempotent, first-writer-wins)
    SetOwner {
        /// IAM user ID (e.g. "jacob.beaudin")
        user_id: String,
    },
    /// Start sshd + SSM agent (blocks until signal)
    Start {
        /// SSH owner identity to tag the SSM activation with. Overrides the
        /// file at `/home/sagemaker-user/.sm-ssh-owner` when set. The LCC
        /// passes this explicitly so the daemon does not depend on EFS read
        /// visibility between the sagemaker-user who wrote the file and the
        /// root daemon that reads it.
        #[arg(long)]
        owner: Option<String>,
        /// Redirect daemon stdout/stderr to PID 1 stdout after sudo/root
        /// elevation so container log shipping can pick up runtime failures.
        #[arg(long)]
        log_to_container_stdout: bool,
    },
    /// Stop sshd + SSM agent
    Stop,
    /// Check daemon health (exit 0 = healthy, exit 1 = degraded)
    Status,
    /// Wait for SSH connection (training/processing jobs)
    Wait {
        #[command(subcommand)]
        action: WaitAction,
    },
}

/// Sub-actions for the `wait` command.
#[derive(Subcommand)]
enum WaitAction {
    /// Block for N seconds waiting for connection
    For {
        /// Maximum seconds to wait
        seconds: u64,
    },
    /// Signal the wait loop to stop
    Stop,
}

fn main() {
    let cli = Cli::parse();

    // Default to info level. Set RUST_LOG=baseline_ssh=debug for verbose output.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env().add_directive(
                "baseline_ssh=info"
                    .parse()
                    .expect("BUG: invalid tracing directive"),
            ),
        )
        .with_target(false)
        .init();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to create tokio runtime");

    let result = rt.block_on(dispatch(cli));

    if let Err(e) = result {
        tracing::error!("{e:#}");
        std::process::exit(1);
    }
}

/// Route each CLI subcommand to its implementation module.
async fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Configure => configure::apply(),
        Commands::SetOwner { user_id } => owner::set(owner::OWNER_FILE, &user_id),
        Commands::Start {
            owner,
            log_to_container_stdout,
        } => {
            if log_to_container_stdout {
                redirect_stdio_to_container_stdout();
            }
            agent::run_daemon(owner).await
        }
        Commands::Stop => agent::stop_all().await,
        Commands::Status => agent::health_check(),
        Commands::Wait { action } => match action {
            WaitAction::For { seconds } => wait::block_until_signal(seconds).await,
            WaitAction::Stop => wait::send_stop_signal(),
        },
    }
}

/// Best-effort redirect of this process's stdout and stderr to PID 1's stdout.
///
/// SageMaker Studio already ships PID 1's stdout to CloudWatch. Opening the
/// procfs fd from inside the root daemon works in some container runtimes, but
/// SageMaker Studio can deny it even after sudo/root elevation. Keep startup
/// non-fatal: the LCC-launched daemon inherits stdout/stderr that SageMaker
/// already ships to the LCC CloudWatch stream.
fn redirect_stdio_to_container_stdout() {
    redirect_fds_to_container_stdout_or_warn(PID1_STDOUT, libc::STDOUT_FILENO, libc::STDERR_FILENO);
}

fn redirect_fds_to_container_stdout_or_warn(
    path: &str,
    stdout_fd: RawFd,
    stderr_fd: RawFd,
) -> bool {
    match redirect_fds_to_path(path, stdout_fd, stderr_fd) {
        Ok(()) => {
            tracing::info!(
                target = path,
                "redirected daemon stdout/stderr to container stdout"
            );
            true
        }
        Err(error) => {
            tracing::warn!(
                target = path,
                error = %error,
                "failed to redirect daemon stdout/stderr to container stdout; continuing with inherited stdout/stderr"
            );
            false
        }
    }
}

fn redirect_fds_to_path(path: &str, stdout_fd: RawFd, stderr_fd: RawFd) -> Result<()> {
    let target = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open {path} for log redirection"))?;

    redirect_fd(target.as_raw_fd(), stderr_fd, "stderr", path)?;
    redirect_fd(target.as_raw_fd(), stdout_fd, "stdout", path)?;
    Ok(())
}

fn redirect_fd(from_fd: RawFd, to_fd: RawFd, name: &str, target: &str) -> Result<()> {
    // SAFETY: `from_fd` is an open fd from `target`; `to_fd` is a live file
    // descriptor chosen by the caller. `dup2` atomically replaces `to_fd`.
    let rc = unsafe { libc::dup2(from_fd, to_fd) };
    if rc == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to redirect {name} to {target}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn start_defaults_to_inherited_stdio() {
        let cli = Cli::try_parse_from(["baseline-ssh", "start"]).unwrap();
        match cli.command {
            Commands::Start {
                owner,
                log_to_container_stdout,
            } => {
                assert_eq!(owner, None);
                assert!(!log_to_container_stdout);
            }
            _ => panic!("expected start command"),
        }
    }

    #[test]
    fn start_accepts_container_stdout_log_flag() {
        let cli = Cli::try_parse_from([
            "baseline-ssh",
            "start",
            "--owner",
            "test.user",
            "--log-to-container-stdout",
        ])
        .unwrap();

        match cli.command {
            Commands::Start {
                owner,
                log_to_container_stdout,
            } => {
                assert_eq!(owner.as_deref(), Some("test.user"));
                assert!(log_to_container_stdout);
            }
            _ => panic!("expected start command"),
        }
    }

    #[test]
    fn log_redirection_duplicates_stdout_and_stderr_to_target_path() {
        let dir = tempfile::tempdir().unwrap();
        let target_path = dir.path().join("container.log");
        std::fs::write(&target_path, "").unwrap();

        let mut stdout_sink = tempfile::tempfile().unwrap();
        let mut stderr_sink = tempfile::tempfile().unwrap();

        redirect_fds_to_path(
            target_path.to_str().unwrap(),
            stdout_sink.as_raw_fd(),
            stderr_sink.as_raw_fd(),
        )
        .unwrap();

        stdout_sink.write_all(b"stdout line\n").unwrap();
        stderr_sink.write_all(b"stderr line\n").unwrap();
        stdout_sink.sync_all().unwrap();
        stderr_sink.sync_all().unwrap();

        let content = std::fs::read_to_string(target_path).unwrap();
        assert_eq!(content, "stdout line\nstderr line\n");
    }

    #[test]
    fn log_redirection_failure_is_non_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let missing_target = dir.path().join("missing").join("container.log");
        let stdout_sink = tempfile::tempfile().unwrap();
        let stderr_sink = tempfile::tempfile().unwrap();

        let redirected = redirect_fds_to_container_stdout_or_warn(
            missing_target.to_str().unwrap(),
            stdout_sink.as_raw_fd(),
            stderr_sink.as_raw_fd(),
        );

        assert!(!redirected);
    }
}
