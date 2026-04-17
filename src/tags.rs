//! SSM tag constants for instance discovery and ownership tracking.
//!
//! Every SSM managed instance created by baseline-ssh is tagged with these keys.
//! The client-side proxy uses them to discover and filter instances. These key
//! names MUST match the original sagemaker-ssh-helper tags exactly — other tools
//! (like existing cleanup scripts) depend on them.

pub const SSH_OWNER: &str = "SSHOwner";
pub const SSH_CREATOR: &str = "SSHCreator";
pub const SSH_TIMESTAMP: &str = "SSHTimestamp";
pub const SSH_RESOURCE_NAME: &str = "SSHResourceName";
pub const SSH_RESOURCE_ARN: &str = "SSHResourceArn";

#[cfg(test)]
mod tests {
    use super::*;

    /// Guard against accidental renames — the proxy and cleanup scripts
    /// filter by these exact string values.
    #[test]
    fn tag_keys_match_sagemaker_ssh_helper() {
        assert_eq!(SSH_OWNER, "SSHOwner");
        assert_eq!(SSH_CREATOR, "SSHCreator");
        assert_eq!(SSH_TIMESTAMP, "SSHTimestamp");
        assert_eq!(SSH_RESOURCE_NAME, "SSHResourceName");
        assert_eq!(SSH_RESOURCE_ARN, "SSHResourceArn");
    }
}
