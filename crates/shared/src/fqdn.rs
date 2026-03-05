//! FQDN parsing for SageMaker instance addressing.
//!
//! SageMaker instances are addressed with dot-separated names ending in `.sagemaker`.
//! The FQDN encodes the app name, space/user profile, domain ID, and resource type,
//! allowing the proxy to resolve the correct SSM managed instance without extra config.
//!
//! See [`parse`] for supported formats.

use thiserror::Error;

/// The type of SageMaker resource, determined by the second-to-last segment of the FQDN.
/// Each type maps to a different ARN pattern in SSM tags, which is how the proxy
/// distinguishes a Studio app from a training job even when they share a resource name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceType {
    Studio,
    Training,
    Processing,
    Transform,
    Inference,
    Notebook,
}

impl std::str::FromStr for ResourceType {
    type Err = FqdnError;

    fn from_str(s: &str) -> Result<Self, FqdnError> {
        match s {
            "studio" => Ok(Self::Studio),
            "training" => Ok(Self::Training),
            "processing" => Ok(Self::Processing),
            "transform" => Ok(Self::Transform),
            "inference" => Ok(Self::Inference),
            "notebook" => Ok(Self::Notebook),
            _ => Err(FqdnError::UnknownResourceType(s.to_string())),
        }
    }
}

impl ResourceType {
    /// ARN substring that identifies this resource type in SSHResourceArn tags.
    pub fn arn_marker(&self) -> &'static str {
        match self {
            Self::Studio => ":app/",
            Self::Training => ":training-job/",
            Self::Processing => ":processing-job/",
            Self::Transform => ":transform-job/",
            Self::Inference => ":endpoint/",
            Self::Notebook => ":notebook-instance/",
        }
    }
}

impl std::fmt::Display for ResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Studio => write!(f, "studio"),
            Self::Training => write!(f, "training"),
            Self::Processing => write!(f, "processing"),
            Self::Transform => write!(f, "transform"),
            Self::Inference => write!(f, "inference"),
            Self::Notebook => write!(f, "notebook"),
        }
    }
}

/// Parsed FQDN components. Fields are optional because shorter FQDN formats
/// omit parts -- a 2-part FQDN like `studio.sagemaker` has no app, space, or domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFqdn {
    /// The SageMaker app or job name (e.g. "default", "my-training-job").
    pub app_name: Option<String>,
    /// Studio space or user profile name. Only present in 5-part FQDNs.
    pub space_name: Option<String>,
    /// SageMaker domain ID (e.g. "d-abc123"). Present in 4+ part FQDNs.
    pub domain_id: Option<String>,
    pub resource_type: ResourceType,
}

#[derive(Debug, Error)]
pub enum FqdnError {
    #[error("FQDN must end with .sagemaker, got: {0}")]
    MissingSuffix(String),
    #[error("FQDN must have 2-5 parts before .sagemaker, got {0}: {1}")]
    InvalidPartCount(usize, String),
    #[error("unknown resource type: {0}")]
    UnknownResourceType(String),
}

/// Parse an FQDN like `app.space.d-xxx.studio.sagemaker` into components.
///
/// Supported formats:
///   5-part: app.space.domain.type.sagemaker
///   4-part: app.domain.type.sagemaker
///   3-part: app.type.sagemaker
///   2-part: type.sagemaker (list-only, no app/domain)
pub fn parse(fqdn: &str) -> Result<ParsedFqdn, FqdnError> {
    let parts: Vec<&str> = fqdn.split('.').collect();

    let last = *parts.last().unwrap_or(&"");
    if last != "sagemaker" {
        return Err(FqdnError::MissingSuffix(fqdn.to_string()));
    }

    // Parts before ".sagemaker"
    let prefix = &parts[..parts.len() - 1];

    match prefix.len() {
        // type.sagemaker
        1 => Ok(ParsedFqdn {
            app_name: None,
            space_name: None,
            domain_id: None,
            resource_type: prefix[0].parse()?,
        }),
        // app.type.sagemaker
        2 => Ok(ParsedFqdn {
            app_name: Some(prefix[0].to_string()),
            space_name: None,
            domain_id: None,
            resource_type: prefix[1].parse()?,
        }),
        // app.domain.type.sagemaker
        3 => Ok(ParsedFqdn {
            app_name: Some(prefix[0].to_string()),
            space_name: None,
            domain_id: Some(prefix[1].to_string()),
            resource_type: prefix[2].parse()?,
        }),
        // app.space.domain.type.sagemaker
        4 => Ok(ParsedFqdn {
            app_name: Some(prefix[0].to_string()),
            space_name: Some(prefix[1].to_string()),
            domain_id: Some(prefix[2].to_string()),
            resource_type: prefix[3].parse()?,
        }),
        n => Err(FqdnError::InvalidPartCount(n, fqdn.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_5_part() {
        let p = parse("default.baseline-jupyter--user.d-xxx.studio.sagemaker").unwrap();
        assert_eq!(p.app_name.as_deref(), Some("default"));
        assert_eq!(p.space_name.as_deref(), Some("baseline-jupyter--user"));
        assert_eq!(p.domain_id.as_deref(), Some("d-xxx"));
        assert_eq!(p.resource_type, ResourceType::Studio);
    }

    #[test]
    fn parse_4_part() {
        let p = parse("default.d-xxx.studio.sagemaker").unwrap();
        assert_eq!(p.app_name.as_deref(), Some("default"));
        assert_eq!(p.space_name, None);
        assert_eq!(p.domain_id.as_deref(), Some("d-xxx"));
        assert_eq!(p.resource_type, ResourceType::Studio);
    }

    #[test]
    fn parse_3_part() {
        let p = parse("default.studio.sagemaker").unwrap();
        assert_eq!(p.app_name.as_deref(), Some("default"));
        assert_eq!(p.space_name, None);
        assert_eq!(p.domain_id, None);
        assert_eq!(p.resource_type, ResourceType::Studio);
    }

    #[test]
    fn parse_2_part() {
        let p = parse("studio.sagemaker").unwrap();
        assert_eq!(p.app_name, None);
        assert_eq!(p.resource_type, ResourceType::Studio);
    }

    #[test]
    fn parse_all_resource_types() {
        for ty in ["studio", "training", "processing", "transform", "inference", "notebook"] {
            let fqdn = format!("{ty}.sagemaker");
            let p = parse(&fqdn).unwrap();
            assert_eq!(p.resource_type.to_string(), ty);
        }
    }

    #[test]
    fn parse_missing_suffix() {
        assert!(parse("default.studio.aws").is_err());
    }

    #[test]
    fn parse_unknown_type() {
        assert!(parse("default.unknown.sagemaker").is_err());
    }

    #[test]
    fn parse_too_many_parts() {
        assert!(parse("a.b.c.d.e.sagemaker").is_err());
    }

    #[test]
    fn arn_markers() {
        assert_eq!(ResourceType::Studio.arn_marker(), ":app/");
        assert_eq!(ResourceType::Training.arn_marker(), ":training-job/");
        assert_eq!(ResourceType::Processing.arn_marker(), ":processing-job/");
    }
}
