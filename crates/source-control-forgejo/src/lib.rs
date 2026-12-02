//! The Forgejo source control driver: one instance per registered host, built
//! from its `forgejo_instances` row and narrowed to the version it reports.

pub mod client;
mod driver;
mod pull_requests;
mod source_control;

pub use client::{ForgejoClient, ForgejoUser, ForgejoVersion, base_url, repo_api};
pub use driver::{
    ForgejoDriverFactory, ForgejoHostConfig, HostConfigs, MINIMUM_VERSION, definition,
};
pub use pull_requests::ForgejoPullRequests;
pub use source_control::ForgejoSourceControl;
