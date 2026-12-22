//! The backend's git smart-HTTP proxy.
//!
//! A pod clones from `{BACKEND_API_URL}/git/{repository_id}` presenting its own
//! task token, and this module forwards to the real remote with the token the
//! run-as identity holds for it, so the pod needs no git host credential
//! (`gitlabTokenToPods` still hands it a GitLab token).
//! `/git/github/…`, `/git/gitlab/{host}/…` and `/git/forgejo/{host}/…` do the
//! same for a repository on that host that is not registered.

mod body;
#[cfg(test)]
mod e2e_tests;
mod handlers;
mod push_claim;
mod push_report;
#[cfg(test)]
mod push_tests;
mod push_watch;
mod routes;
mod sealed_fetch;
mod service;

pub use routes::git_proxy_router;
pub use service::GitProxy;
