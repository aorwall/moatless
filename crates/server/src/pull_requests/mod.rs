//! A repository's pull requests on whichever provider hosts it, through the
//! driver's `pull_requests` facet, written as the task's run-as user.

pub mod handlers;
pub mod routes;
mod service;

pub use service::PullRequestService;
