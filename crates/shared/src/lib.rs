//! Shared library for baseline-ssh.
//!
//! Contains types and utilities used by both the proxy (developer laptop) and
//! daemon (SageMaker container) binaries: FQDN parsing, AWS ARN helpers,
//! configuration loading, and SSM tag constants.

pub mod aws;
pub mod config;
pub mod fqdn;
pub mod tags;
