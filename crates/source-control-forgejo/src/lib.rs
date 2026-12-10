//! The Forgejo source control driver: one instance per host, built with the CA
//! bundle its `connections` entry declares and narrowed to the version it
//! reports.

#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests fail by panicking"))]

mod checks;
pub mod client;
mod credentials;
mod driver;
mod events;
mod job_logs;
mod policy;
mod pull_requests;
mod reviews;
mod source_control;
mod wire;

pub use client::{ForgejoClient, ForgejoUser, ForgejoVersion, base_url, repo_api};
pub use credentials::InstanceBots;
pub use driver::{
    ForgejoDriverFactory, ForgejoHostConfig, HostConfigs, MINIMUM_VERSION, definition,
};
pub use events::ForgejoEvents;
pub use job_logs::{ForgejoJobLogs, LOG_TAIL_BYTES, WebSignIn};
pub use policy::ForgejoPolicy;
pub use pull_requests::ForgejoPullRequests;
pub use reviews::ForgejoPullRequestReviews;
pub use source_control::ForgejoSourceControl;
