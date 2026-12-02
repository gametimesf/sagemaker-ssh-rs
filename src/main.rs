//! sagemaker-ssh: SSH into a SageMaker Studio container over SSM Session
//! Manager.
//!
//! This binary does not serve SSH itself. It configures and supervises
//! OpenSSH `sshd` and `amazon-ssm-agent`, and registers the container as an
//! SSM managed instance. It replaces the container side of
//! sagemaker-ssh-helper.
//!
//! - `configure`: patch `sshd_config`, write the agent config and sudoers.
//! - `set-owner`: write the owner file.
//! - `start`: the daemon. See `daemon` for the sequence.
//! - `stop`, `status`: stop the daemon; report whether `sshd` and the agent run.
//!
//! Logs are `tracing` events with structured fields.
//! `RUST_LOG=sagemaker_ssh=debug` enables debug output.

// kill, flock, dup2, and geteuid all go through std or nix safe wrappers.
#![forbid(unsafe_code)]

mod aws;
mod configure;
mod daemon;
mod env;
mod metadata;
mod owner;
mod pidlock;
mod sshd;
mod ssm;
mod tags;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

const PID1_STDOUT: &str = "/proc/1/fd/1";

#[derive(Parser)]
#[command(
    name = "sagemaker-ssh",
    version,
    about = "SSH into a SageMaker Studio container over SSM Session Manager"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

// Doc comments on the variants and fields below are the `--help` text.
#[derive(Subcommand)]
enum Commands {
    /// Configure sshd, SSM agent, and sudoers (no network, no apt)
    Configure,
    /// Write the owner file if it does not exist (the first value written stays)
    SetOwner {
        /// Owner identifier for the SSHOwner tag (e.g. "jane.doe")
        user_id: String,
    },
    /// Start sshd and the SSM agent, and block until a signal. The region
    /// comes from AWS_REGION, then AWS_DEFAULT_REGION, then us-west-2 with a
    /// warning.
    Start {
        /// Owner identifier for the SSHOwner tag (e.g. "jane.doe"). When set,
        /// it overrides /home/sagemaker-user/.sm-ssh-owner. Pass it from the
        /// lifecycle script, so the root daemon does not have to read a file
        /// that sagemaker-user wrote.
        #[arg(long)]
        owner: Option<String>,
        /// Send stdout and stderr to PID 1's stdout, which the container
        /// runtime ships to its logs. If /proc/1/fd/1 cannot be opened, log a
        /// warning and keep the inherited streams.
        #[arg(long)]
        log_to_container_stdout: bool,
    },
    /// Stop the daemon, the SSM agent, and sshd, and deregister the instance
    Stop,
    /// Report sshd and SSM agent state and the managed instance ID. Exit 0
    /// if both run, 1 if not
    Status,
}

fn main() {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env().add_directive(
                "sagemaker_ssh=info"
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
            daemon::run_daemon(owner).await
        }
        Commands::Stop => daemon::stop_all().await,
        Commands::Status => daemon::health_check(),
    }
}

/// Redirect stdout and stderr to PID 1's stdout, if the runtime allows it.
///
/// Studio can deny `/proc/1/fd/1` even to root. A failure is not fatal: the
/// inherited streams already go to the lifecycle script's CloudWatch stream.
fn redirect_stdio_to_container_stdout() {
    redirect_stdio_to_path_or_warn(PID1_STDOUT);
}

fn redirect_stdio_to_path_or_warn(path: &str) -> bool {
    match redirect_stdio_to_path(path) {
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

/// `dup2` the file at `path` onto fds 2 and 1, stderr first. `tracing`
/// writes to stdout, so if the stdout `dup2` fails, the warning about it
/// still goes to the original stdout.
fn redirect_stdio_to_path(path: &str) -> Result<()> {
    let target = open_redirect_target(path)?;
    nix::unistd::dup2_stderr(&target)
        .with_context(|| format!("failed to redirect stderr to {path}"))?;
    nix::unistd::dup2_stdout(&target)
        .with_context(|| format!("failed to redirect stdout to {path}"))?;
    Ok(())
}

fn open_redirect_target(path: &str) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open {path} for log redirection"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn start_defaults_to_inherited_stdio() {
        let cli = Cli::try_parse_from(["sagemaker-ssh", "start"]).unwrap();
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
            "sagemaker-ssh",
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

    /// Child half of `log_redirection_redirects_process_stdio`; a no-op
    /// unless `SAGEMAKER_SSH_REDIRECT_TARGET` is set. It runs in a
    /// subprocess because `dup2` onto fds 1 and 2 would replace the test
    /// harness's own output streams.
    #[test]
    fn redirect_stdio_child_writes_through_redirected_fds() {
        let Ok(target) = std::env::var("SAGEMAKER_SSH_REDIRECT_TARGET") else {
            return;
        };
        redirect_stdio_to_path(&target).unwrap();
        println!("redirected-stdout-line");
        eprintln!("redirected-stderr-line");
        std::io::stdout().flush().unwrap();
        std::io::stderr().flush().unwrap();
    }

    #[test]
    fn log_redirection_redirects_process_stdio() {
        let dir = tempfile::tempdir().unwrap();
        let target_path = dir.path().join("container.log");
        std::fs::write(&target_path, "").unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::redirect_stdio_child_writes_through_redirected_fds",
                "--exact",
                "--nocapture",
            ])
            .env(
                "SAGEMAKER_SSH_REDIRECT_TARGET",
                target_path.to_str().unwrap(),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "child redirect test failed");

        let content = std::fs::read_to_string(&target_path).unwrap();
        assert!(
            content.contains("redirected-stdout-line"),
            "stdout write missing from target; got:\n{content}"
        );
        assert!(
            content.contains("redirected-stderr-line"),
            "stderr write missing from target; got:\n{content}"
        );
    }

    /// A missing path fails at `open`, before any `dup2`, so this is safe
    /// to run in-process.
    #[test]
    fn log_redirection_failure_is_non_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let missing_target = dir.path().join("missing").join("container.log");

        let redirected = redirect_stdio_to_path_or_warn(missing_target.to_str().unwrap());

        assert!(!redirected);
    }
}
