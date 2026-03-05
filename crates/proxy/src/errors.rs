//! Typed proxy errors with user-facing diagnostics.
//!
//! Each error variant includes an actionable hint and, when applicable, a
//! CloudWatch console URL so the user can inspect container-side logs without
//! having to construct the URL manually.

use baseline_ssh_shared::aws::studio_cloudwatch_url;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("no SSM instance found for {fqdn}")]
    NoInstance {
        fqdn: String,
        region: String,
        domain_id: Option<String>,
        space_name: Option<String>,
    },

    #[error("instance {id} is offline (PingStatus: ConnectionLost)")]
    InstanceOffline { id: String },

    #[error("SSH key transfer failed (command status: {status})")]
    KeyTransferFailed {
        status: String,
        region: String,
        domain_id: Option<String>,
        space_name: Option<String>,
    },

    #[error("cannot assume role {arn}: {source}")]
    AssumeRoleFailed {
        arn: String,
        source: anyhow::Error,
    },

    #[error("session-manager-plugin not found in PATH")]
    SessionManagerPluginMissing,

    #[error("cannot determine AWS region")]
    RegionUndetermined,

    #[error("SSM command timed out after {seconds}s")]
    CommandTimeout { seconds: u64 },

    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

impl ProxyError {
    pub fn guidance(&self) -> &str {
        match self {
            Self::NoInstance { .. } => {
                "Is the JupyterLab instance running? Run: the client jupyter start"
            }
            Self::InstanceOffline { .. } => {
                "The instance may have been stopped. Run: the client jupyter start"
            }
            Self::KeyTransferFailed { .. } => "Check CloudWatch logs (URL below)",
            Self::AssumeRoleFailed { .. } => {
                "Run: aws-vault exec <profile> -- the client jupyter ssh"
            }
            Self::SessionManagerPluginMissing => {
                "Install: brew install session-manager-plugin"
            }
            Self::RegionUndetermined => {
                "Set AWS_REGION or run: aws configure set region <region>"
            }
            Self::CommandTimeout { .. } => {
                "The SSM RunCommand did not complete in time. Retry or check instance health."
            }
            Self::Other(_) => "",
        }
    }

    pub fn cloudwatch_url(&self) -> Option<String> {
        match self {
            Self::NoInstance {
                region,
                domain_id: Some(domain_id),
                space_name: Some(space_name),
                ..
            }
            | Self::KeyTransferFailed {
                region,
                domain_id: Some(domain_id),
                space_name: Some(space_name),
                ..
            } => Some(studio_cloudwatch_url(region, domain_id, space_name)),
            _ => None,
        }
    }
}

impl ProxyError {
    pub fn print_diagnostic(&self) {
        eprintln!("error: {self}");
        let guidance = self.guidance();
        if !guidance.is_empty() {
            eprintln!("  hint: {guidance}");
        }
        if let Some(url) = self.cloudwatch_url() {
            eprintln!("  logs: {url}");
        }
    }
}
