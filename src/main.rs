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

use anyhow::Result;
use clap::{Parser, Subcommand};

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
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(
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
        Commands::Start { owner } => agent::run_daemon(owner).await,
        Commands::Stop => agent::stop_all().await,
        Commands::Status => agent::health_check(),
        Commands::Wait { action } => match action {
            WaitAction::For { seconds } => wait::block_until_signal(seconds).await,
            WaitAction::Stop => wait::send_stop_signal(),
        },
    }
}
