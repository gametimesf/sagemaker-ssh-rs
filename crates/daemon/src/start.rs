//! Daemon startup: sshd + SSM activation + agent lifecycle.
//!
//! This is the main runtime command. It launches sshd, creates an SSM
//! hybrid activation, registers the agent, and runs it in the foreground
//! until SIGTERM/SIGINT.

use anyhow::{Context, Result};

use crate::{env, metadata, owner};

/// Run the full daemon startup sequence. Blocks until signal or agent exit.
pub async fn run() -> Result<()> {
    tracing::info!("starting baseline-ssh daemon");

    // Kill any existing SSM agent from a previous run (makes start reentrant)
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();

    // 1. Read owner
    let owner = owner::read(owner::OWNER_FILE);
    tracing::info!("owner: {owner}");

    // 2. Detect resource metadata
    let meta = metadata::detect();
    tracing::info!(
        "resource: name={}, arn={}",
        meta.resource_name,
        meta.resource_arn
    );

    // 3. Detect region
    let region = baseline_ssh_shared::aws::detect_region();
    if region.is_none() {
        tracing::warn!("AWS region not found in environment, falling back to us-west-2");
    }
    let region = region.unwrap_or_else(|| "us-west-2".to_string());
    tracing::info!("region: {region}");

    // 4. Save environment
    env::save_environment("/etc/environment")?;

    // 5. Start sshd
    start_sshd()?;

    // 6-8. Create SSM activation + register agent
    let (ssm_client, activation_id, activation_code) =
        create_activation(&region, &owner, &meta).await?;
    let _ = ssm_client; // retained for potential future deregistration

    register_agent(&activation_code, &activation_id, &region)?;

    // 9. Run SSM agent in foreground with signal handling
    run_agent_foreground().await
}

fn start_sshd() -> Result<()> {
    tracing::debug!("starting sshd via 'service ssh start'");
    let status = std::process::Command::new("service")
        .args(["ssh", "start"])
        .status()
        .context("failed to start sshd")?;
    if !status.success() {
        anyhow::bail!("sshd failed to start (exit: {:?})", status.code());
    }
    tracing::info!("sshd started");
    Ok(())
}

async fn create_activation(
    region: &str,
    owner: &str,
    meta: &metadata::ResourceMetadata,
) -> Result<(aws_sdk_ssm::Client, String, String)> {
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    tracing::debug!("AWS SDK config loaded for region {region}");

    let ssm_client = aws_sdk_ssm::Client::new(&sdk_config);
    let sts_client = aws_sdk_sts::Client::new(&sdk_config);

    // Get creator identity
    tracing::debug!("calling sts:GetCallerIdentity");
    let identity = sts_client
        .get_caller_identity()
        .send()
        .await
        .context("failed to get caller identity")?;
    let creator = identity.user_id().unwrap_or("unknown").to_string();
    tracing::debug!("creator identity: {creator}");

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();

    // Determine IAM role suffix for SSM activation
    tracing::debug!("resolving IAM role suffix for SSM activation");
    let role_suffix = metadata::resolve_role_suffix(Some(&ssm_client))
        .await
        .context("failed to determine IAM role for SSM activation")?;
    tracing::info!("using IAM role: {role_suffix}");

    // Build tags
    let tags = build_tags(owner, &creator, &timestamp, &meta.resource_name, &meta.resource_arn)?;

    // Create activation
    tracing::debug!("calling ssm:CreateActivation with {} tags", tags.len());
    let mut req = ssm_client
        .create_activation()
        .iam_role(&role_suffix)
        .registration_limit(1);
    for tag in tags {
        req = req.tags(tag);
    }

    let activation = req.send().await.context("SSM CreateActivation failed")?;

    let id = activation
        .activation_id()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no ID"))?
        .to_string();
    let code = activation
        .activation_code()
        .ok_or_else(|| anyhow::anyhow!("CreateActivation returned no code"))?
        .to_string();

    tracing::info!("SSM activation created: {id}");
    Ok((ssm_client, id, code))
}

fn build_tags(
    owner: &str,
    creator: &str,
    timestamp: &str,
    resource_name: &str,
    resource_arn: &str,
) -> Result<Vec<aws_sdk_ssm::types::Tag>> {
    use baseline_ssh_shared::tags;

    let pairs = [
        (tags::SSH_OWNER, owner),
        (tags::SSH_CREATOR, creator),
        (tags::SSH_TIMESTAMP, timestamp),
        (tags::SSH_RESOURCE_NAME, resource_name),
        (tags::SSH_RESOURCE_ARN, resource_arn),
    ];

    pairs
        .into_iter()
        .map(|(key, value)| {
            aws_sdk_ssm::types::Tag::builder()
                .key(key)
                .value(value)
                .build()
                .context(format!("failed to build tag {key}"))
        })
        .collect()
}

fn register_agent(code: &str, id: &str, region: &str) -> Result<()> {
    tracing::debug!("registering SSM agent with activation {id}");
    let status = std::process::Command::new("amazon-ssm-agent")
        .args(["-register", "-code", code, "-id", id, "-region", region, "-y"])
        .status()
        .context("failed to run amazon-ssm-agent -register")?;

    if !status.success() {
        anyhow::bail!(
            "SSM agent registration failed (exit: {:?})",
            status.code()
        );
    }
    tracing::info!("SSM agent registered");
    Ok(())
}

async fn run_agent_foreground() -> Result<()> {
    tracing::info!("starting SSM agent (foreground)");
    let mut child = std::process::Command::new("amazon-ssm-agent")
        .spawn()
        .context("failed to start amazon-ssm-agent")?;

    // Store PID before move — the child handle goes into spawn_blocking
    // and we can't access it from the signal handler.
    let child_pid = child.id();
    tracing::info!("SSM agent PID: {child_pid}");

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    tokio::select! {
        status = tokio::task::spawn_blocking(move || child.wait()) => {
            let status = status??;
            tracing::error!("SSM agent exited unexpectedly: {status}");
            stop_sshd();
            anyhow::bail!("SSM agent exited unexpectedly: {status}");
        }
        _ = sigterm.recv() => {
            tracing::info!("received SIGTERM, shutting down");
        }
        _ = sigint.recv() => {
            tracing::info!("received SIGINT, shutting down");
        }
    }

    // Targeted cleanup by PID, not pattern match
    tracing::debug!("sending SIGTERM to SSM agent PID {child_pid}");
    unsafe { libc::kill(child_pid as i32, libc::SIGTERM); }
    stop_sshd();

    tracing::info!("shutdown complete");
    Ok(())
}

fn stop_sshd() {
    tracing::debug!("stopping sshd");
    let _ = std::process::Command::new("service")
        .args(["ssh", "stop"])
        .status();
}

/// Stop all managed processes (external `stop` command).
pub fn stop() -> Result<()> {
    tracing::info!("stopping baseline-ssh");
    let _ = std::process::Command::new("pkill")
        .args(["-x", "amazon-ssm-agent"])
        .status();
    stop_sshd();
    tracing::info!("stopped");
    Ok(())
}

/// Check health of managed processes.
pub fn status() -> Result<()> {
    let sshd_running = std::process::Command::new("pgrep")
        .arg("sshd")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let ssm_running = std::process::Command::new("pgrep")
        .args(["-f", "amazon-ssm-agent"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    println!("sshd: {}", if sshd_running { "running" } else { "stopped" });
    println!("ssm-agent: {}", if ssm_running { "running" } else { "stopped" });

    let registration = std::path::Path::new("/var/lib/amazon/ssm/registration");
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
