//! Tag keys on each managed instance. Laptop-side tooling filters on them to
//! find a container, so they are the same keys sagemaker-ssh-helper uses.

pub const SSH_OWNER: &str = "SSHOwner";
pub const SSH_CREATOR: &str = "SSHCreator";
pub const SSH_TIMESTAMP: &str = "SSHTimestamp";
pub const SSH_RESOURCE_NAME: &str = "SSHResourceName";
pub const SSH_RESOURCE_ARN: &str = "SSHResourceArn";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_keys_match_sagemaker_ssh_helper() {
        assert_eq!(SSH_OWNER, "SSHOwner");
        assert_eq!(SSH_CREATOR, "SSHCreator");
        assert_eq!(SSH_TIMESTAMP, "SSHTimestamp");
        assert_eq!(SSH_RESOURCE_NAME, "SSHResourceName");
        assert_eq!(SSH_RESOURCE_ARN, "SSHResourceArn");
    }
}
