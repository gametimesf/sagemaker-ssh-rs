//! SSM instance discovery and resolution.
//!
//! Queries AWS SSM for managed instances tagged by baseline-ssh, then filters
//! and ranks them to find the best match for a given FQDN. The resolution
//! strategy differs by resource type:
//!
//! - **Studio**: Filter by ARN marker (`:app/`), then narrow by domain_id,
//!   space_name, and app_name in the ARN. This is needed because a single
//!   account can have many Studio apps with the same resource name across
//!   different domains and spaces.
//! - **Non-Studio** (training, processing, etc.): Filter by ARN marker and
//!   match resource name directly. These are simpler because job names are
//!   unique within a resource type.
//!
//! When multiple candidates match, the most recently registered instance wins
//! (highest `SSHTimestamp`), which gives LRU-like behavior for restarts.

use std::collections::HashMap;

use anyhow::{Context, Result};
use aws_sdk_ssm as ssm;
use baseline_ssh_shared::fqdn::{ParsedFqdn, ResourceType};
use baseline_ssh_shared::tags;

/// An SSM managed instance with its tags.
#[derive(Debug, Clone)]
pub struct SsmInstance {
    pub instance_id: String,
    pub ping_status: String,
    pub tags: HashMap<String, String>,
}

impl SsmInstance {
    pub fn resource_name(&self) -> &str {
        self.tags
            .get(tags::SSH_RESOURCE_NAME)
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    pub fn resource_arn(&self) -> &str {
        self.tags
            .get(tags::SSH_RESOURCE_ARN)
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    pub fn owner(&self) -> &str {
        self.tags
            .get(tags::SSH_OWNER)
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    pub fn timestamp(&self) -> u64 {
        self.tags
            .get(tags::SSH_TIMESTAMP)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    pub fn is_online(&self) -> bool {
        self.ping_status == "Online"
    }

    pub fn is_ssh_instance(&self) -> bool {
        self.tags.contains_key(tags::SSH_RESOURCE_NAME)
    }
}

/// Fetch all managed instances and their tags from SSM.
///
/// Note: This makes N+1 API calls (1 paginated DescribeInstanceInformation +
/// 1 ListTagsForResource per instance). For targeted lookups, prefer
/// [`find_instances_by_resource`] which uses server-side tag filtering.
pub async fn list_all_instances(client: &ssm::Client) -> Result<Vec<SsmInstance>> {
    let mut instances = Vec::new();
    let mut next_token: Option<String> = None;

    loop {
        let mut req = client
            .describe_instance_information()
            .filters(
                ssm::types::InstanceInformationStringFilter::builder()
                    .key("ResourceType")
                    .values("ManagedInstance")
                    .build()
                    .context("failed to build SSM filter")?,
            )
            .max_results(50);

        if let Some(token) = &next_token {
            req = req.next_token(token);
        }

        let resp = req.send().await.context("SSM DescribeInstanceInformation failed")?;

        let infos = resp.instance_information_list();
        for info in infos {
            let instance_id = info.instance_id().unwrap_or_default().to_string();
            if instance_id.is_empty() {
                continue;
            }

            let ping_status = info
                .ping_status()
                .map(|s| s.as_str().to_string())
                .unwrap_or_default();

            // Fetch tags for this instance
            let tags_resp = client
                .list_tags_for_resource()
                .resource_type(ssm::types::ResourceTypeForTagging::ManagedInstance)
                .resource_id(&instance_id)
                .send()
                .await
                .context("SSM ListTagsForResource failed")?;

            let tag_map: HashMap<String, String> = tags_resp
                .tag_list()
                .iter()
                .map(|t| (t.key().to_string(), t.value().to_string()))
                .collect();

            instances.push(SsmInstance {
                instance_id,
                ping_status,
                tags: tag_map,
            });
        }

        next_token = resp.next_token().map(|s| s.to_string());
        if next_token.is_none() {
            break;
        }
    }

    Ok(instances)
}

/// Fetch instances using SSM tag filters for a specific resource name.
///
/// This is the optimized path used when we know the resource name from the FQDN.
/// Server-side tag filtering reduces the result set before we fetch tags per instance.
pub async fn find_instances_by_resource(
    client: &ssm::Client,
    resource_name: &str,
) -> Result<Vec<SsmInstance>> {
    let mut instances = Vec::new();
    let mut next_token: Option<String> = None;

    loop {
        let mut req = client
            .describe_instance_information()
            .filters(
                ssm::types::InstanceInformationStringFilter::builder()
                    .key("ResourceType")
                    .values("ManagedInstance")
                    .build()
                    .context("failed to build filter")?,
            )
            .filters(
                ssm::types::InstanceInformationStringFilter::builder()
                    .key(format!("tag:{}", tags::SSH_RESOURCE_NAME))
                    .values(resource_name)
                    .build()
                    .context("failed to build tag filter")?,
            )
            .max_results(50);

        if let Some(token) = &next_token {
            req = req.next_token(token);
        }

        let resp = req.send().await.context("SSM DescribeInstanceInformation failed")?;

        for info in resp.instance_information_list() {
            let instance_id = info.instance_id().unwrap_or_default().to_string();
            if instance_id.is_empty() {
                continue;
            }

            let ping_status = info
                .ping_status()
                .map(|s| s.as_str().to_string())
                .unwrap_or_default();

            let tags_resp = client
                .list_tags_for_resource()
                .resource_type(ssm::types::ResourceTypeForTagging::ManagedInstance)
                .resource_id(&instance_id)
                .send()
                .await
                .context("SSM ListTagsForResource failed")?;

            let tag_map: HashMap<String, String> = tags_resp
                .tag_list()
                .iter()
                .map(|t| (t.key().to_string(), t.value().to_string()))
                .collect();

            instances.push(SsmInstance {
                instance_id,
                ping_status,
                tags: tag_map,
            });
        }

        next_token = resp.next_token().map(|s| s.to_string());
        if next_token.is_none() {
            break;
        }
    }

    Ok(instances)
}

/// Filter and sort instances to find the best match for a parsed FQDN.
pub fn resolve_instance(instances: &[SsmInstance], fqdn: &ParsedFqdn) -> Option<SsmInstance> {
    let mut candidates: Vec<&SsmInstance> = instances
        .iter()
        .filter(|i| i.is_ssh_instance())
        .filter(|i| {
            // Filter by resource type via ARN marker
            i.resource_arn().contains(fqdn.resource_type.arn_marker())
        })
        .filter(|i| {
            // For Studio, filter by domain_id, space_name, and app_name in ARN
            if fqdn.resource_type == ResourceType::Studio {
                let arn = i.resource_arn();
                let domain_match = fqdn
                    .domain_id
                    .as_ref()
                    .is_none_or(|d| arn.contains(d));
                let space_match = fqdn
                    .space_name
                    .as_ref()
                    .is_none_or(|s| arn.contains(s));
                let app_match = fqdn
                    .app_name
                    .as_ref()
                    .is_none_or(|name| i.resource_name() == name);
                domain_match && space_match && app_match
            } else {
                // For non-Studio, match resource name if app_name provided
                fqdn.app_name
                    .as_ref()
                    .is_none_or(|name| i.resource_name() == name)
            }
        })
        .collect();

    // Sort by timestamp descending (most recent first)
    candidates.sort_by_key(|i| std::cmp::Reverse(i.timestamp()));

    candidates.first().cloned().cloned()
}

/// Filter instances that are expired (offline + older than max_age_seconds).
/// When `max_age_seconds` is 0, all offline instances are returned regardless of age.
pub fn expired_instances(instances: &[SsmInstance], max_age_seconds: u64) -> Vec<&SsmInstance> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    instances
        .iter()
        .filter(|i| i.is_ssh_instance())
        .filter(|i| !i.is_online())
        .filter(|i| {
            if max_age_seconds == 0 {
                return true;
            }
            let age = now.saturating_sub(i.timestamp());
            age > max_age_seconds
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use baseline_ssh_shared::fqdn;

    fn make_instance(
        id: &str,
        name: &str,
        arn: &str,
        ping: &str,
        timestamp: u64,
        owner: &str,
    ) -> SsmInstance {
        let mut tags = HashMap::new();
        tags.insert(tags::SSH_RESOURCE_NAME.to_string(), name.to_string());
        tags.insert(tags::SSH_RESOURCE_ARN.to_string(), arn.to_string());
        tags.insert(tags::SSH_TIMESTAMP.to_string(), timestamp.to_string());
        tags.insert(tags::SSH_OWNER.to_string(), owner.to_string());
        SsmInstance {
            instance_id: id.to_string(),
            ping_status: ping.to_string(),
            tags,
        }
    }

    #[test]
    fn resolve_studio_by_domain_and_space() {
        let instances = vec![
            make_instance(
                "mi-001",
                "default",
                "arn:aws:sagemaker:us-west-2:123:app/d-xxx/baseline-jupyter--user/JupyterLab/default",
                "Online",
                1000,
                "user",
            ),
            make_instance(
                "mi-002",
                "default",
                "arn:aws:sagemaker:us-west-2:123:app/d-yyy/other-space/JupyterLab/default",
                "Online",
                2000,
                "other",
            ),
        ];

        let fqdn = fqdn::parse("default.baseline-jupyter--user.d-xxx.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-001");
    }

    #[test]
    fn resolve_picks_most_recent() {
        let instances = vec![
            make_instance(
                "mi-old",
                "default",
                "arn:aws:sagemaker:us-west-2:123:app/d-xxx/space/JupyterLab/default",
                "Online",
                1000,
                "user",
            ),
            make_instance(
                "mi-new",
                "default",
                "arn:aws:sagemaker:us-west-2:123:app/d-xxx/space/JupyterLab/default",
                "Online",
                2000,
                "user",
            ),
        ];

        let fqdn = fqdn::parse("default.d-xxx.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-new");
    }

    #[test]
    fn resolve_training_by_name() {
        let instances = vec![
            make_instance(
                "mi-train",
                "my-training-job",
                "arn:aws:sagemaker:us-west-2:123:training-job/my-training-job",
                "Online",
                1000,
                "user",
            ),
            make_instance(
                "mi-other",
                "other-job",
                "arn:aws:sagemaker:us-west-2:123:training-job/other-job",
                "Online",
                2000,
                "user",
            ),
        ];

        let fqdn = fqdn::parse("my-training-job.training.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-train");
    }

    #[test]
    fn resolve_no_match_returns_none() {
        let instances = vec![make_instance(
            "mi-001",
            "default",
            "arn:aws:sagemaker:us-west-2:123:app/d-xxx/space/JupyterLab/default",
            "Online",
            1000,
            "user",
        )];

        let fqdn = fqdn::parse("training.sagemaker").unwrap();
        assert!(resolve_instance(&instances, &fqdn).is_none());
    }

    #[test]
    fn non_ssh_instances_excluded() {
        let mut tags = HashMap::new();
        tags.insert("SomeOtherTag".to_string(), "value".to_string());
        let instances = vec![SsmInstance {
            instance_id: "mi-001".to_string(),
            ping_status: "Online".to_string(),
            tags,
        }];

        let fqdn = fqdn::parse("studio.sagemaker").unwrap();
        assert!(resolve_instance(&instances, &fqdn).is_none());
    }

    /// Ported from test_ssm_manager.py::test_can_fetch_instance_by_name
    /// Tests filtering across training/processing/transform/studio types in one dataset.
    #[test]
    fn resolve_mixed_types_from_same_resource_name() {
        let instances = vec![
            make_instance("mi-00", "ssh-job", "", "Online", 1000, ""), // no ARN, not SSH-typed
            make_instance(
                "mi-01", "ssh-job",
                "arn:aws:sagemaker:eu-west-1:555:training-job/ssh-job",
                "Online", 1677072061, "",
            ),
            make_instance(
                "mi-02", "ssh-job",
                "arn:aws:sagemaker:eu-west-1:555:training-job/ssh-job",
                "Online", 1677072061, "",
            ),
            make_instance(
                "mi-03", "ssh-job",
                "arn:aws:sagemaker:eu-west-1:555:processing-job/ssh-job",
                "Online", 1677071209, "",
            ),
            make_instance(
                "mi-04", "ssh-job",
                "arn:aws:sagemaker:eu-west-1:555:transform-job/ssh-job",
                "Online", 1677069966, "",
            ),
            make_instance(
                "mi-06", "ssh-training",
                "arn:aws:sagemaker:eu-west-1:555:training-job/ssh-training",
                "Online", 1677077641, "",
            ),
            make_instance(
                "mi-07", "sagemaker-data-science-ml-m5-large",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789ab/default-111/KernelGateway/sagemaker-data-science-ml-m5-large",
                "Online", 1677077641, "",
            ),
        ];

        // Training "ssh-job" should match mi-01 and mi-02
        let fqdn = fqdn::parse("ssh-job.training.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert!(result.instance_id == "mi-01" || result.instance_id == "mi-02");

        // Processing "ssh-job" should match mi-03
        let fqdn = fqdn::parse("ssh-job.processing.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-03");

        // Transform "ssh-job" should match mi-04
        let fqdn = fqdn::parse("ssh-job.transform.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-04");

        // Studio KGW should match mi-07
        let fqdn = fqdn::parse("sagemaker-data-science-ml-m5-large.d-0123456789ab.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-07");

        // Training filter should NOT match Studio instance
        let fqdn = fqdn::parse("sagemaker-data-science-ml-m5-large.training.sagemaker").unwrap();
        assert!(resolve_instance(&instances, &fqdn).is_none());

        // Studio filter should NOT match training instances
        let fqdn = fqdn::parse("ssh-job.studio.sagemaker").unwrap();
        assert!(resolve_instance(&instances, &fqdn).is_none());
    }

    /// Ported from test_ssm_manager.py::test_can_filter_by_domain_and_user
    /// Two domains, same app name — filter by domain_id AND space_name in ARN.
    #[test]
    fn resolve_studio_filters_by_domain_and_space_name() {
        let instances = vec![
            make_instance(
                "mi-07", "sagemaker-kgw",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789ab/default-111/KernelGateway/sagemaker-kgw",
                "Online", 2, "",
            ),
            make_instance(
                "mi-08", "sagemaker-kgw",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789bc/default-111/KernelGateway/sagemaker-kgw",
                "Online", 3, "",
            ),
            make_instance(
                "mi-09", "sagemaker-kgw",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789ab/default-555/KernelGateway/sagemaker-kgw",
                "Online", 1, "",
            ),
        ];

        // Filter by domain d-0123456789bc + space default-111
        let fqdn = fqdn::parse("sagemaker-kgw.default-111.d-0123456789bc.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-08");
    }

    /// Ported from test_ssm_manager.py::test_can_filter_by_user_with_latest_domain
    /// Empty domain_id means "any domain" — should return matches sorted by timestamp.
    #[test]
    fn resolve_studio_empty_domain_matches_all_domains() {
        let instances = vec![
            make_instance(
                "mi-07", "sagemaker-kgw",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789ab/default-111/KernelGateway/sagemaker-kgw",
                "Online", 2, "",
            ),
            make_instance(
                "mi-08", "sagemaker-kgw",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789bc/default-111/KernelGateway/sagemaker-kgw",
                "Online", 3, "",
            ),
            make_instance(
                "mi-09", "sagemaker-kgw",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789ab/default-555/KernelGateway/sagemaker-kgw",
                "Online", 1, "",
            ),
        ];

        // No domain_id, but space=default-111: should match mi-08 (ts=3) and mi-07 (ts=2),
        // returning mi-08 first (most recent).
        // For the "no domain" case we need a 3-part: app.type.sagemaker
        let fqdn = fqdn::parse("sagemaker-kgw.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        // Should pick most recent across all domains
        assert_eq!(result.instance_id, "mi-08");
    }

    /// Ported from test_ssm_manager.py::test_can_list_ssh_and_non_ssh_instances
    /// Mixed dataset with non-SSH managed instances, multiple users, multiple domains.
    #[test]
    fn resolve_mixed_ssh_and_non_ssh_realistic() {
        let non_ssh = {
            let mut tags = HashMap::new();
            tags.insert("Cost Center".to_string(), "78925".to_string());
            tags.insert("Owner".to_string(), "DbAdmin".to_string());
            SsmInstance {
                instance_id: "mi-00".to_string(),
                ping_status: "Online".to_string(),
                tags,
            }
        };

        let instances = vec![
            non_ssh,
            make_instance(
                "mi-01", "ssh-job",
                "arn:aws:sagemaker:eu-west-1:555:training-job/ssh-job",
                "Online", 1677072061, "",
            ),
            make_instance(
                "mi-04", "default",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789bc/janedoe/JupyterServer/default",
                "Online", 0, "AIDACKCEVSQ6C2EXAMPLE:janedoe@SSO",
            ),
            make_instance(
                "mi-05", "default",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789bc/janedoe/JupyterServer/default",
                "Online", 1, "AIDACKCEVSQ6C2EXAMPLE:janedoe@SSO",
            ),
            make_instance(
                "mi-08", "sagemaker-data-science-ml-m5-large",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789bc/terry/KernelGateway/sagemaker-data-science-ml-m5-large",
                "Online", 1, "AIDACKCEVSQ6C2EXAMPLE:terry@SSO",
            ),
            make_instance(
                "mi-09", "sagemaker-data-science-ml-m5-large",
                "arn:aws:sagemaker:eu-west-1:555:app/d-0123456789ab/terry/KernelGateway/sagemaker-data-science-ml-m5-large",
                "Online", 3, "AIDACKCEVSQ6C2EXAMPLE:terry@SSO",
            ),
        ];

        // Janedoe's JupyterServer on d-0123456789bc — should get mi-05 (ts=1 > ts=0)
        let fqdn = fqdn::parse("default.janedoe.d-0123456789bc.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-05");

        // Terry's KGW on d-0123456789ab
        let fqdn = fqdn::parse("sagemaker-data-science-ml-m5-large.terry.d-0123456789ab.studio.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-09");

        // Training job "ssh-job"
        let fqdn = fqdn::parse("ssh-job.training.sagemaker").unwrap();
        let result = resolve_instance(&instances, &fqdn).unwrap();
        assert_eq!(result.instance_id, "mi-01");

        // Non-SSH instance mi-00 should never appear in SSH results
        let all_matches: Vec<&SsmInstance> = instances
            .iter()
            .filter(|i| i.is_ssh_instance())
            .collect();
        assert!(!all_matches.iter().any(|i| i.instance_id == "mi-00"));
    }

    #[test]
    fn expired_instances_filter() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let instances = vec![
            make_instance("mi-old", "a", "arn:training-job/a", "ConnectionLost", now - 86400 * 3, "u"),
            make_instance("mi-recent", "b", "arn:training-job/b", "ConnectionLost", now - 3600, "u"),
            make_instance("mi-online", "c", "arn:training-job/c", "Online", now - 86400 * 10, "u"),
        ];

        // All offline
        let expired = expired_instances(&instances, 0);
        assert_eq!(expired.len(), 2);

        // Older than 1 day
        let expired = expired_instances(&instances, 86400);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].instance_id, "mi-old");
    }
}
