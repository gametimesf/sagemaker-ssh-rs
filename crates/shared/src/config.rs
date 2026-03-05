//! Configuration loading for baseline-ssh.
//!
//! Reads `~/.config/baseline-ssh/config.toml` if present, otherwise falls back
//! to compiled-in defaults for known SageMaker domains. This allows zero-config
//! usage while supporting customization.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Named SageMaker domains (e.g. "staging", "production"), keyed by label.
    #[serde(default)]
    pub domains: HashMap<String, DomainConfig>,
    #[serde(default)]
    pub ssh: SshConfig,
    #[serde(default)]
    pub proxy: ProxyConfig,
}

/// A SageMaker domain's identity, used for cross-account credential resolution.
#[derive(Debug, Clone, Deserialize)]
pub struct DomainConfig {
    /// SageMaker domain ID (e.g. "d-abc123"), appears in FQDNs and SSM ARN tags.
    pub domain_id: String,
    /// AWS account ID that owns this domain. Used to decide whether to assume
    /// a cross-account role or use current credentials directly.
    pub account_id: String,
    #[serde(default = "default_region")]
    pub region: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SshConfig {
    #[serde(default = "default_key_path")]
    pub key_path: String,
    /// How long to reuse an existing keypair before regenerating. Keys older
    /// than this are considered stale. 0 means always regenerate.
    #[serde(default = "default_key_ttl")]
    pub key_ttl_minutes: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProxyConfig {
    /// How long `setup` and `resolve` wait for an instance to appear. The
    /// instance may not be registered yet if the container just started.
    #[serde(default = "default_resolve_timeout")]
    pub resolve_timeout_seconds: u64,
    #[serde(default = "default_retry_interval")]
    pub resolve_retry_interval_seconds: u64,
}

fn default_region() -> String {
    "us-west-2".to_string()
}
fn default_key_path() -> String {
    "~/.ssh/sagemaker-ssh-gw".to_string()
}
fn default_key_ttl() -> u64 {
    60
}
fn default_resolve_timeout() -> u64 {
    300
}
fn default_retry_interval() -> u64 {
    10
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            key_path: default_key_path(),
            key_ttl_minutes: default_key_ttl(),
        }
    }
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            resolve_timeout_seconds: default_resolve_timeout(),
            resolve_retry_interval_seconds: default_retry_interval(),
        }
    }
}

impl Config {
    /// Load config from `~/.config/baseline-ssh/config.toml`, falling back to compiled-in defaults.
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(contents) => match toml::from_str(&contents) {
                Ok(config) => config,
                Err(e) => {
                    tracing::warn!("invalid config at {}: {e}, using defaults", path.display());
                    Self::compiled_defaults()
                }
            },
            Err(_) => {
                tracing::debug!(
                    "no config at {}, using compiled-in defaults",
                    path.display()
                );
                Self::compiled_defaults()
            }
        }
    }

    /// Compiled-in defaults matching current staging/production values.
    pub fn compiled_defaults() -> Self {
        let mut domains = HashMap::new();
        domains.insert(
            "staging".to_string(),
            DomainConfig {
                domain_id: "d-4ua0ow3r4kbm".to_string(),
                account_id: "000000000000".to_string(),
                region: "us-west-2".to_string(),
            },
        );
        domains.insert(
            "production".to_string(),
            DomainConfig {
                domain_id: "d-wziprppaf8jh".to_string(),
                account_id: "000000000000".to_string(),
                region: "us-west-2".to_string(),
            },
        );
        Self {
            domains,
            ssh: SshConfig::default(),
            proxy: ProxyConfig::default(),
        }
    }

    /// Find domain config by domain_id.
    pub fn domain_by_id(&self, domain_id: &str) -> Option<&DomainConfig> {
        self.domains.values().find(|d| d.domain_id == domain_id)
    }

    /// Expand ~ in key_path to actual home directory.
    pub fn expanded_key_path(&self) -> PathBuf {
        let path = &self.ssh.key_path;
        if let Some(rest) = path.strip_prefix("~/")
            && let Some(home) = home_dir() {
                return home.join(rest);
            }
        PathBuf::from(path)
    }
}

fn config_path() -> PathBuf {
    if let Some(home) = home_dir() {
        home.join(".config/baseline-ssh/config.toml")
    } else {
        PathBuf::from("/etc/baseline-ssh/config.toml")
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_defaults_have_both_domains() {
        let config = Config::compiled_defaults();
        assert!(config.domains.contains_key("staging"));
        assert!(config.domains.contains_key("production"));
        assert_eq!(
            config.domains["staging"].domain_id,
            "d-4ua0ow3r4kbm"
        );
        assert_eq!(
            config.domains["production"].domain_id,
            "d-wziprppaf8jh"
        );
    }

    #[test]
    fn domain_lookup_by_id() {
        let config = Config::compiled_defaults();
        let staging = config.domain_by_id("d-4ua0ow3r4kbm").unwrap();
        assert_eq!(staging.account_id, "000000000000");
        assert!(config.domain_by_id("d-nonexistent").is_none());
    }

    #[test]
    fn parse_toml_config() {
        let toml = r#"
[domains.staging]
domain_id = "d-test"
account_id = "111111111111"
region = "us-east-1"

[ssh]
key_path = "~/.ssh/test-key"
key_ttl_minutes = 30

[proxy]
resolve_timeout_seconds = 60
resolve_retry_interval_seconds = 5
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.domains["staging"].domain_id, "d-test");
        assert_eq!(config.ssh.key_ttl_minutes, 30);
        assert_eq!(config.proxy.resolve_timeout_seconds, 60);
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let toml = r#"
[domains.staging]
domain_id = "d-test"
account_id = "111111111111"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ssh.key_ttl_minutes, 60); // default
        assert_eq!(config.proxy.resolve_timeout_seconds, 300); // default
        assert_eq!(config.domains["staging"].region, "us-west-2"); // default
    }
}
