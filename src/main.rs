//! baseline-ssh daemon: container-side SSH + SSM agent lifecycle manager.
//!
//! Runs inside SageMaker containers (Studio, Notebook, Training, Processing,
//! Transform). Subcommands:
//!
//! - `configure` — patch sshd_config, write SSM agent config, create sudoers
//! - `set-owner` — record the IAM user who owns this instance
//! - `start` — launch sshd, create SSM activation, register + run agent
//! - `stop` / `status` — process management
//! - `wait` — block entrypoint for training/processing SSH access

mod aws;
mod configure;
mod env;
mod metadata;
mod owner;
mod start;
mod tags;
mod wait;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "baseline-ssh", about = "SSH daemon for SageMaker containers")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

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
    Start,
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
                .add_directive("baseline_ssh=info".parse().unwrap()),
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
        Commands::Configure => configure::run(),
        Commands::SetOwner { user_id } => owner::set(owner::OWNER_FILE, &user_id),
        Commands::Start => start::run().await,
        Commands::Stop => start::stop(),
        Commands::Status => start::status(),
        Commands::Wait { action } => match action {
            WaitAction::For { seconds } => wait::wait_for(seconds).await,
            WaitAction::Stop => wait::stop(),
        },
    }
}
