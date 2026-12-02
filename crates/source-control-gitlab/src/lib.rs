//! The GitLab source control driver: the repository reads GitLab has today,
//! on `gitlab.com` only. Pull (merge) requests are not served.

mod driver;

pub use driver::{GitlabDriverFactory, definition};
