//! baseline-ssh-proxy: local-side SSH proxy for SageMaker via SSM.
//!
//! Two-phase design separates expensive setup (key transfer, instance resolution)
//! from the fast tunnel path (pure exec into `aws ssm start-session`). This is
//! critical because SSH's ProxyCommand runs on every connection, and VS Code /
//! Cursor open 5+ parallel channels. If each did full setup, they'd race on the
//! keypair and timeout.

mod credentials;
mod errors;
mod instance;
mod keys;

use std::time::Duration;

use anyhow::Result;
use aws_sdk_ssm as ssm;
use baseline_ssh_shared::config::Config;
use baseline_ssh_shared::fqdn;
use clap::{Parser, Subcommand};

use crate::errors::ProxyError;
use crate::instance::SsmInstance;

#[derive(Parser)]
#[command(name = "baseline-ssh-proxy", about = "SSH proxy for SageMaker via SSM")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run key setup and print instance ID (run once before SSH)
    Setup {
        /// FQDN like default.space.d-xxx.studio.sagemaker
        fqdn: String,
        /// SSH key TTL in minutes (0 = always regenerate)
        #[arg(long, default_value_t = 0)]
        key_ttl_minutes: u64,
    },
    /// SSM tunnel for SSH ProxyCommand (fast, no API calls except start-session exec)
    Tunnel {
        /// SSM managed instance ID (mi-*)
        instance_id: String,
        /// AWS region override
        #[arg(long)]
        region: Option<String>,
    },
    /// Resolve FQDN to SSM instance ID
    Resolve {
        /// FQDN like default.space.d-xxx.studio.sagemaker
        fqdn: String,
        /// Timeout in seconds (0 = no retry)
        #[arg(long, default_value_t = 0)]
        timeout: u64,
    },
    /// List all SSH-enabled SSM managed instances
    List {
        /// AWS region override
        #[arg(long)]
        region: Option<String>,
        /// Filter by resource type
        #[arg(long, value_name = "TYPE")]
        r#type: Option<String>,
        /// Filter by SSHOwner tag
        #[arg(long)]
        owner: Option<String>,
    },
    /// Deregister stale offline SSM managed instances
    Cleanup {
        /// AWS region override
        #[arg(long)]
        region: Option<String>,
        /// Only deregister instances older than N days (0 = all offline)
        #[arg(long, default_value_t = 0)]
        older_than_days: u64,
        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,
    },
}

fn main() {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("baseline_ssh=info".parse().unwrap()),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to create tokio runtime");

    let result = rt.block_on(run(cli));

    if let Err(e) = result {
        if let Some(proxy_err) = e.downcast_ref::<ProxyError>() {
            proxy_err.print_diagnostic();
        } else {
            eprintln!("error: {e:#}");
        }
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let config = Config::load();

    match cli.command {
        Commands::Setup {
            fqdn: fqdn_str,
            key_ttl_minutes,
        } => cmd_setup(&config, &fqdn_str, key_ttl_minutes).await,
        Commands::Tunnel {
            instance_id,
            region,
        } => cmd_tunnel(&instance_id, region.as_deref()),
        Commands::Resolve {
            fqdn: fqdn_str,
            timeout,
        } => cmd_resolve(&config, &fqdn_str, timeout).await,
        Commands::List {
            region,
            r#type,
            owner,
        } => cmd_list(&config, region.as_deref(), r#type.as_deref(), owner.as_deref()).await,
        Commands::Cleanup {
            region,
            older_than_days,
            yes,
        } => cmd_cleanup(&config, region.as_deref(), older_than_days, yes).await,
    }
}

async fn cmd_setup(config: &Config, fqdn_str: &str, key_ttl_override: u64) -> Result<()> {
    // Check session-manager-plugin is available (needed for tunnel later)
    check_session_manager_plugin()?;

    let parsed = fqdn::parse(fqdn_str)?;

    let ttl = if key_ttl_override > 0 {
        key_ttl_override
    } else {
        config.ssh.key_ttl_minutes
    };

    // Generate/reuse keypair
    let key_path = config.expanded_key_path();
    let pubkey = keys::ensure_keypair(&key_path, ttl)?;

    // Resolve credentials
    let sdk_config = resolve_sdk_config(config, &parsed).await?;
    let ssm_client = ssm::Client::new(&sdk_config);

    // Find instance
    let inst = resolve_with_retry(
        &ssm_client,
        &parsed,
        config.proxy.resolve_timeout_seconds,
        config.proxy.resolve_retry_interval_seconds,
        fqdn_str,
    )
    .await?;

    // Check instance is online
    if !inst.is_online() {
        return Err(ProxyError::InstanceOffline {
            id: inst.instance_id.clone(),
        }
        .into());
    }

    // Transfer key
    let region = baseline_ssh_shared::aws::detect_region().unwrap_or_else(|| "us-west-2".to_string());
    keys::transfer_key(
        &ssm_client,
        &inst.instance_id,
        &pubkey,
        60,
        &region,
        parsed.domain_id.as_deref(),
        parsed.space_name.as_deref(),
    )
    .await?;

    // Print instance ID for caller
    println!("{}", inst.instance_id);
    Ok(())
}

fn check_session_manager_plugin() -> Result<()> {
    match which("session-manager-plugin") {
        Some(_) => Ok(()),
        None => Err(ProxyError::SessionManagerPluginMissing.into()),
    }
}

fn which(binary: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(std::path::Path::new)
        .find_map(|dir| {
            let path = dir.join(binary);
            path.is_file().then_some(path)
        })
}

/// SSH ProxyCommand handler. Replaces this process with `aws ssm start-session`.
/// This is intentionally minimal -- no API calls, no key management, just exec.
fn cmd_tunnel(instance_id: &str, region: Option<&str>) -> Result<()> {
    let region = region
        .map(|r| r.to_string())
        .or_else(baseline_ssh_shared::aws::detect_region)
        .ok_or(ProxyError::RegionUndetermined)?;

    // exec() replaces this process entirely; it only returns on error.
    let err = exec::Command::new("aws")
        .args(&[
            "ssm",
            "start-session",
            "--target",
            instance_id,
            "--document-name",
            "AWS-StartSSHSession",
            "--parameters",
            "portNumber=22",
            "--region",
            &region,
        ])
        .exec();

    // exec() only returns on error
    Err(anyhow::anyhow!("exec aws ssm start-session failed: {err}"))
}

async fn cmd_resolve(config: &Config, fqdn_str: &str, timeout: u64) -> Result<()> {
    let parsed = fqdn::parse(fqdn_str)?;
    let sdk_config = resolve_sdk_config(config, &parsed).await?;
    let ssm_client = ssm::Client::new(&sdk_config);

    let inst = resolve_with_retry(
        &ssm_client,
        &parsed,
        timeout,
        config.proxy.resolve_retry_interval_seconds,
        fqdn_str,
    )
    .await?;

    println!("{}", inst.instance_id);
    Ok(())
}

async fn cmd_list(
    _config: &Config,
    region: Option<&str>,
    type_filter: Option<&str>,
    owner_filter: Option<&str>,
) -> Result<()> {
    let region = region
        .map(|r| r.to_string())
        .or_else(baseline_ssh_shared::aws::detect_region)
        .unwrap_or_else(|| "us-west-2".to_string());

    let sdk_config = credentials::default_config(&region).await;
    let ssm_client = ssm::Client::new(&sdk_config);
    let instances = instance::list_all_instances(&ssm_client).await?;

    let type_rt = type_filter.map(|t| t.parse::<fqdn::ResourceType>()).transpose()?;

    let mut filtered: Vec<&SsmInstance> = instances
        .iter()
        .filter(|i| i.is_ssh_instance())
        .filter(|i| {
            type_rt
                .as_ref()
                .is_none_or(|rt| i.resource_arn().contains(rt.arn_marker()))
        })
        .filter(|i| {
            owner_filter.is_none_or(|pat| i.owner().contains(pat))
        })
        .collect();

    filtered.sort_by_key(|i| std::cmp::Reverse(i.timestamp()));

    println!(
        "{:<24} {:<40} {:<10} {:<20} AGE",
        "INSTANCE_ID", "RESOURCE_NAME", "STATUS", "OWNER"
    );
    for inst in &filtered {
        let age = format_age(inst.timestamp());
        let status = if inst.is_online() { "Online" } else { "Lost" };
        println!(
            "{:<24} {:<40} {:<10} {:<20} {}",
            inst.instance_id,
            truncate(inst.resource_name(), 39),
            status,
            truncate(inst.owner(), 19),
            age,
        );
    }

    eprintln!("\n{} instance(s)", filtered.len());
    Ok(())
}

async fn cmd_cleanup(
    _config: &Config,
    region: Option<&str>,
    older_than_days: u64,
    yes: bool,
) -> Result<()> {
    let region = region
        .map(|r| r.to_string())
        .or_else(baseline_ssh_shared::aws::detect_region)
        .unwrap_or_else(|| "us-west-2".to_string());

    let sdk_config = credentials::default_config(&region).await;
    let ssm_client = ssm::Client::new(&sdk_config);
    let instances = instance::list_all_instances(&ssm_client).await?;

    let max_age_seconds = older_than_days * 86400;
    let expired = instance::expired_instances(&instances, max_age_seconds);

    if expired.is_empty() {
        println!("No stale instances found.");
        return Ok(());
    }

    println!("Found {} stale instance(s) to deregister:", expired.len());
    for inst in &expired {
        let age = format_age(inst.timestamp());
        println!("  {} {} (age: {})", inst.instance_id, inst.resource_name(), age);
    }

    if !yes {
        eprint!("\nProceed? [y/N] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Aborted.");
            return Ok(());
        }
    }

    let total = expired.len();
    let mut deregistered = 0;
    for inst in &expired {
        match ssm_client
            .deregister_managed_instance()
            .instance_id(&inst.instance_id)
            .send()
            .await
        {
            Ok(_) => {
                deregistered += 1;
                tracing::info!("deregistered {}", inst.instance_id);
            }
            Err(e) => {
                tracing::warn!("failed to deregister {}: {e}", inst.instance_id);
            }
        }
    }

    println!("Deregistered {deregistered} of {total} offline instances");
    Ok(())
}

/// Resolve AWS SDK config, assuming a cross-account role if the FQDN contains
/// a domain_id that maps to a known domain in a different account.
async fn resolve_sdk_config(
    config: &Config,
    parsed: &fqdn::ParsedFqdn,
) -> Result<aws_config::SdkConfig> {
    if let Some(domain_id) = &parsed.domain_id
        && let Some(domain) = config.domain_by_id(domain_id) {
            return credentials::resolve_credentials(domain)
                .await
                .map_err(Into::into);
        }

    // Fallback: use default region
    let region = baseline_ssh_shared::aws::detect_region().unwrap_or_else(|| "us-west-2".to_string());
    Ok(credentials::default_config(&region).await)
}

/// Poll SSM for a matching instance, retrying until timeout.
///
/// The instance may not exist yet if the container just started and the daemon
/// hasn't finished SSM registration. With timeout=0, returns immediately on
/// miss (used by `resolve`). With timeout>0, retries at `retry_interval`
/// until found or deadline (used by `setup`).
async fn resolve_with_retry(
    client: &ssm::Client,
    parsed: &fqdn::ParsedFqdn,
    timeout_seconds: u64,
    retry_interval: u64,
    fqdn_str: &str,
) -> Result<SsmInstance> {
    let start = std::time::Instant::now();

    loop {
        let instances = if let Some(name) = &parsed.app_name {
            instance::find_instances_by_resource(client, name).await?
        } else {
            instance::list_all_instances(client).await?
        };

        if let Some(inst) = instance::resolve_instance(&instances, parsed) {
            return Ok(inst);
        }

        let elapsed = start.elapsed().as_secs();
        if timeout_seconds == 0 || elapsed >= timeout_seconds {
            return Err(ProxyError::NoInstance {
                fqdn: fqdn_str.to_string(),
                region: baseline_ssh_shared::aws::detect_region()
                    .unwrap_or_else(|| "unknown".to_string()),
                domain_id: parsed.domain_id.clone(),
                space_name: parsed.space_name.clone(),
            }
            .into());
        }

        let remaining = timeout_seconds - elapsed;
        tracing::info!("no instance found, retrying... ({remaining}s remaining)");
        tokio::time::sleep(Duration::from_secs(retry_interval)).await;
    }
}

fn format_age(timestamp: u64) -> String {
    if timestamp == 0 {
        return "unknown".to_string();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let age_secs = now.saturating_sub(timestamp);

    if age_secs < 3600 {
        format!("{}m", age_secs / 60)
    } else if age_secs < 86400 {
        format!("{}h", age_secs / 3600)
    } else {
        format!("{}d", age_secs / 86400)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max - 3])
    }
}
