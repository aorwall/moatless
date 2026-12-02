//! The GitHub source control driver.
//!
//! One instance serves `github.com` through the deployment's configured API
//! base. A GitHub Enterprise host would be a second instance of the same
//! factory once its config row exists.

#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests fail by panicking"))]

mod driver;
mod pull_requests;
mod source_control;

pub use driver::{GithubDriverFactory, definition};
pub use pull_requests::GithubPullRequests;
pub use source_control::GithubSourceControl;
