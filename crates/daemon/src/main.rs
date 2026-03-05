//! baseline-ssh daemon: container-side SSH + SSM agent lifecycle manager.
//!
//! Runs inside SageMaker containers (Studio, Notebook, Training, Processing,
//! Transform). Orchestrates a multi-step startup sequence:
//!
//! 1. `configure` — patch sshd_config, write SSM agent config, create sudoers
//! 2. `set-owner` — record the IAM user who owns this instance (for proxy-side
//!    filtering via the `SSHOwner` tag)
//! 3. `start` — launch sshd, create an SSM activation, register the agent, and
//!    run it in the foreground until SIGTERM/SIGINT
//!
//! The `wait` subcommand supports training/processing jobs that need to block
//! the entrypoint until a user connects via SSH.

mod env;
mod metadata;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "baseline-ssh", about = "SSH daemon for SageMaker containers")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Configure sshd, SSM agent, and sudoers
    Configure,
    /// Set the SSH owner identity
    SetOwner {
        /// IAM user ID
        user_id: String,
    },
    /// Start SSH daemon + SSM agent (blocks)
    Start,
    /// Stop SSH daemon + SSM agent
    Stop,
    /// Check daemon health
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

/// Path matches sagemaker-ssh-helper's marker so existing Dockerfiles that
/// check for this file continue to work.
const MARKER_FILE: &str = "/opt/sagemaker-ssh-helper/.ssh-configured";
/// Written by `set-owner`, read at `start` to tag the SSM instance.
const OWNER_FILE: &str = "/root/.sm-ssh-owner";
/// Touched by `wait stop` to unblock a `wait for` loop.
const WAIT_SIGNAL: &str = "/tmp/baseline-ssh-wait-stopped";

fn main() {
    let cli = Cli::parse();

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

    let result = rt.block_on(run(cli));

    if let Err(e) = result {
        tracing::error!("{e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Configure => cmd_configure(),
        Commands::SetOwner { user_id } => cmd_set_owner(&user_id),
        Commands::Start => cmd_start().await,
        Commands::Stop => cmd_stop(),
        Commands::Status => cmd_status(),
        Commands::Wait { action } => match action {
            WaitAction::For { seconds } => cmd_wait(seconds).await,
            WaitAction::Stop => cmd_wait_stop(),
        },
    }
}

fn cmd_configure() -> Result<()> {
    if Path::new(MARKER_FILE).exists() {
        tracing::info!("already configured (marker exists), skipping");
        return Ok(());
    }

    tracing::info!("configuring sshd and SSM agent");

    // sshd_config modifications — filter out any conflicting existing directives,
    // then append our values. sshd uses first-match, so if we only appended
    // without filtering, an existing `PermitRootLogin no` would take precedence.
    let sshd_config = std::fs::read_to_string("/etc/ssh/sshd_config")
        .context("failed to read sshd_config")?;

    let new_config = patch_sshd_config(&sshd_config);

    std::fs::write("/etc/ssh/sshd_config", &new_config)
        .context("failed to write sshd_config")?;

    // SSM agent config
    let ssm_config_dir = "/etc/amazon/ssm";
    std::fs::create_dir_all(ssm_config_dir)
        .context("failed to create SSM config dir")?;

    let ssm_config = serde_json::json!({
        "Profile": {
            "ShareCreds": true,
            "ShareProfile": "ssm",
            "ForceUpdateCreds": false,
            "KeyAutoRotateDays": 0
        }
    });
    std::fs::write(
        format!("{ssm_config_dir}/amazon-ssm-agent.json"),
        serde_json::to_string_pretty(&ssm_config)?,
    )
    .context("failed to write SSM agent config")?;

    // ssm-user sudoers
    std::fs::write(
        "/etc/sudoers.d/ssm-agent-users",
        "ssm-user ALL=(ALL) NOPASSWD:ALL\n",
    )
    .context("failed to write ssm-user sudoers")?;

    // Authorized keys directory
    std::fs::create_dir_all("/etc/ssh/authorized_keys.d")
        .context("failed to create authorized_keys.d")?;

    // Marker file
    if let Some(parent) = Path::new(MARKER_FILE).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(MARKER_FILE, "configured\n")
        .context("failed to write marker file")?;

    tracing::info!("configuration complete");
    Ok(())
}

/// Patch sshd_config: filter out conflicting directives, then append ours.
///
/// sshd uses first-match semantics, so simply appending wouldn't override an
/// existing `PermitRootLogin no`. Instead we strip any existing instances of
/// the directives we care about, then append our block at the end. The marker
/// comment is also stripped to ensure idempotent re-application.
fn patch_sshd_config(input: &str) -> String {
    let filtered: Vec<&str> = input
        .lines()
        .filter(|l| {
            let trimmed = l.trim_start();
            // Remove our own marker comment for idempotency
            if trimmed == "# baseline-ssh configuration" {
                return false;
            }
            // Preserve other comments
            if trimmed.starts_with('#') {
                return true;
            }
            !trimmed.starts_with("PermitRootLogin")
                && !trimmed.starts_with("AuthorizedKeysFile")
                && !trimmed.starts_with("ClientAliveInterval")
        })
        .collect();

    let mut result = filtered.join("\n");
    // Trim trailing blank lines to avoid accumulating whitespace on re-apply
    let trimmed = result.trim_end();
    result.truncate(trimmed.len());
    result.push_str("\n\n# baseline-ssh configuration\n");
    result.push_str("PermitRootLogin yes\n");
    result.push_str("AuthorizedKeysFile /etc/ssh/authorized_keys\n");
    result.push_str("ClientAliveInterval 15\n");
    result
}

fn cmd_set_owner(user_id: &str) -> Result<()> {
    if Path::new(OWNER_FILE).exists() {
        let existing = std::fs::read_to_string(OWNER_FILE)
            .context("failed to read existing owner file")?;
        tracing::info!("owner already set to: {}", existing.trim());
        return Ok(());
    }

    std::fs::write(OWNER_FILE, user_id).context("failed to write owner file")?;
    tracing::info!("set owner to: {user_id}");
    Ok(())
}

async fn cmd_start() -> Result<()> {
    tracing::info!("starting baseline-ssh daemon");

    // 1. Read owner
    let owner = std::fs::read_to_string(OWNER_FILE)
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string();
    tracing::info!("owner: {owner}");

    // 2. Detect resource metadata
    let meta = metadata::detect();
    tracing::info!(
        "resource: name={}, arn={}",
        meta.resource_name,
        meta.resource_arn
    );

    // 3. Detect region
    let region = baseline_ssh_shared::aws::detect_region()
        .unwrap_or_else(|| "us-west-2".to_string());
    tracing::info!("region: {region}");

    // 4. Save environment
    env::save_environment("/etc/environment")?;

    // 5. Start sshd
    let ssh_status = std::process::Command::new("service")
        .args(["ssh", "start"])
        .status()
        .context("failed to start sshd")?;
    if !ssh_status.success() {
        anyhow::bail!("sshd failed to start");
    }
    tracing::info!("sshd started");

    // 6-8. Create SSM activation + register agent
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.clone()))
        .load()
        .await;
    let ssm_client = aws_sdk_ssm::Client::new(&sdk_config);
    let sts_client = aws_sdk_sts::Client::new(&sdk_config);

    // Get creator identity
    let identity = sts_client
        .get_caller_identity()
        .send()
        .await
        .context("failed to get caller identity")?;
    let creator = identity.user_id().unwrap_or("unknown").to_string();

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();

    // Determine IAM role suffix for SSM activation.
    // Checks SSH_SSM_ROLE env, resource-metadata.json, then describe-domain API.
    let role_suffix = metadata::resolve_role_suffix(Some(&ssm_client)).await
        .context("failed to determine IAM role for SSM activation")?;

    // Create activation
    let activation = ssm_client
        .create_activation()
        .iam_role(&role_suffix)
        .registration_limit(1)
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(baseline_ssh_shared::tags::SSH_OWNER)
                .value(&owner)
                .build()
                .context("failed to build tag")?,
        )
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(baseline_ssh_shared::tags::SSH_CREATOR)
                .value(&creator)
                .build()
                .context("failed to build tag")?,
        )
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(baseline_ssh_shared::tags::SSH_TIMESTAMP)
                .value(&timestamp)
                .build()
                .context("failed to build tag")?,
        )
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(baseline_ssh_shared::tags::SSH_RESOURCE_NAME)
                .value(&meta.resource_name)
                .build()
                .context("failed to build tag")?,
        )
        .tags(
            aws_sdk_ssm::types::Tag::builder()
                .key(baseline_ssh_shared::tags::SSH_RESOURCE_ARN)
                .value(&meta.resource_arn)
                .build()
                .context("failed to build tag")?,
        )
        .send()
        .await
        .context("SSM CreateActivation failed")?;

    let activation_id = activation
        .activation_id()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no ID"))?;
    let activation_code = activation
        .activation_code()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no code"))?;

    tracing::info!("SSM activation created: {activation_id}");

    // Register SSM agent
    let register_status = std::process::Command::new("amazon-ssm-agent")
        .args([
            "-register",
            "-code",
            activation_code,
            "-id",
            activation_id,
            "-region",
            &region,
            "-y",
        ])
        .status()
        .context("failed to run amazon-ssm-agent -register")?;

    if !register_status.success() {
        anyhow::bail!(
            "SSM agent registration failed (exit: {:?})",
            register_status.code()
        );
    }
    tracing::info!("SSM agent registered");

    // 9. Run SSM agent in foreground
    tracing::info!("starting SSM agent (foreground)");
    let mut child = std::process::Command::new("amazon-ssm-agent")
        .spawn()
        .context("failed to start amazon-ssm-agent")?;

    // Set up signal handling
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    tokio::select! {
        status = tokio::task::spawn_blocking(move || child.wait()) => {
            let status = status??;
            tracing::error!("SSM agent exited: {status}");
            // Stop sshd on agent exit
            let _ = std::process::Command::new("service").args(["ssh", "stop"]).status();
            anyhow::bail!("SSM agent exited unexpectedly: {status}");
        }
        _ = sigterm.recv() => {
            tracing::info!("received SIGTERM, shutting down");
        }
        _ = sigint.recv() => {
            tracing::info!("received SIGINT, shutting down");
        }
    }

    // Cleanup
    let _ = std::process::Command::new("pkill")
        .args(["-ef", "amazon-ssm-agent"])
        .status();
    let _ = std::process::Command::new("service")
        .args(["ssh", "stop"])
        .status();

    tracing::info!("shutdown complete");
    Ok(())
}

fn cmd_stop() -> Result<()> {
    tracing::info!("stopping baseline-ssh");

    let _ = std::process::Command::new("pkill")
        .args(["-ef", "amazon-ssm-agent"])
        .status();
    let _ = std::process::Command::new("service")
        .args(["ssh", "stop"])
        .status();

    tracing::info!("stopped");
    Ok(())
}

fn cmd_status() -> Result<()> {
    // Check sshd
    let sshd_running = std::process::Command::new("pgrep")
        .arg("sshd")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    // Check SSM agent
    let ssm_running = std::process::Command::new("pgrep")
        .args(["-f", "amazon-ssm-agent"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    println!("sshd: {}", if sshd_running { "running" } else { "stopped" });
    println!("ssm-agent: {}", if ssm_running { "running" } else { "stopped" });

    // Print instance ID if registered
    let registration = Path::new("/var/lib/amazon/ssm/registration");
    if registration.exists()
        && let Ok(content) = std::fs::read_to_string(registration)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&content)
                && let Some(id) = json.get("ManagedInstanceID").and_then(|v| v.as_str()) {
                    println!("instance-id: {id}");
                }

    if sshd_running && ssm_running {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

async fn cmd_wait(seconds: u64) -> Result<()> {
    tracing::info!("waiting up to {seconds}s for connection");

    // Remove stale signal file
    let _ = std::fs::remove_file(WAIT_SIGNAL);

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    let start = std::time::Instant::now();
    let mut log_counter = 0u64;

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                // Check signal file
                if Path::new(WAIT_SIGNAL).exists() {
                    tracing::info!("stop signal received");
                    return Ok(());
                }

                let elapsed = start.elapsed().as_secs();
                if elapsed >= seconds {
                    tracing::info!("wait timeout reached ({seconds}s)");
                    return Ok(());
                }

                log_counter += 1;
                if log_counter.is_multiple_of(10) {
                    // Log SSM agent status
                    let ssm_running = std::process::Command::new("pgrep")
                        .args(["-f", "amazon-ssm-agent"])
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    tracing::info!(
                        "waiting... ({elapsed}s/{seconds}s, ssm-agent: {})",
                        if ssm_running { "running" } else { "stopped" }
                    );
                }
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM during wait");
                std::process::exit(2);
            }
            _ = sigint.recv() => {
                tracing::info!("received SIGINT during wait");
                std::process::exit(2);
            }
        }
    }
}

fn cmd_wait_stop() -> Result<()> {
    std::fs::write(WAIT_SIGNAL, "").context("failed to write wait signal")?;
    tracing::info!("stop signal sent");
    Ok(())
}

#[cfg(test)]
mod sshd_config_tests {
    use super::*;

    #[test]
    fn patch_replaces_existing_directives() {
        let input = "\
# Default sshd_config
Port 22
PermitRootLogin no
AuthorizedKeysFile .ssh/authorized_keys
ClientAliveInterval 0
UsePAM yes";

        let result = patch_sshd_config(input);

        // Old directives removed
        assert!(!result.contains("PermitRootLogin no"));
        assert!(!result.contains("AuthorizedKeysFile .ssh/authorized_keys"));
        assert!(!result.contains("ClientAliveInterval 0"));

        // New directives present
        assert!(result.contains("PermitRootLogin yes"));
        assert!(result.contains("AuthorizedKeysFile /etc/ssh/authorized_keys"));
        assert!(result.contains("ClientAliveInterval 15"));

        // Non-conflicting directives preserved
        assert!(result.contains("Port 22"));
        assert!(result.contains("UsePAM yes"));
    }

    #[test]
    fn patch_preserves_comments() {
        let input = "\
# PermitRootLogin no
#AuthorizedKeysFile .ssh/authorized_keys
PermitRootLogin no";

        let result = patch_sshd_config(input);

        // Comments preserved
        assert!(result.contains("# PermitRootLogin no"));
        assert!(result.contains("#AuthorizedKeysFile .ssh/authorized_keys"));

        // Active directive replaced
        assert!(!result.contains("\nPermitRootLogin no"));
        assert!(result.contains("PermitRootLogin yes"));
    }

    #[test]
    fn patch_idempotent() {
        let input = "\
Port 22
PermitRootLogin no";

        let first = patch_sshd_config(input);
        let second = patch_sshd_config(&first);

        // Should produce the same result when applied twice
        assert_eq!(first, second);
    }

    #[test]
    fn patch_handles_empty_config() {
        let result = patch_sshd_config("");
        assert!(result.contains("PermitRootLogin yes"));
        assert!(result.contains("AuthorizedKeysFile /etc/ssh/authorized_keys"));
        assert!(result.contains("ClientAliveInterval 15"));
    }
}
