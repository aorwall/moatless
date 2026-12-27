//! GitLab's `policy` facet. Moatless proxies no GitLab API, so every write a
//! caller checks here is refused.

use moatless_ports::source_control::{
    PolicyScope, PullRequestApiWrite, Refusal, SourceControlPolicy,
};
use moatless_types::source_control::SourceControlRepo;

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct GitlabPolicy;

impl SourceControlPolicy for GitlabPolicy {
    fn rest_needs_body(&self, _method: &str, _path: &str) -> bool {
        false
    }

    fn check_rest(
        &self,
        _scope: &PolicyScope,
        method: &str,
        path: &str,
        _body: Option<&[u8]>,
    ) -> Result<(), Refusal> {
        Err(Refusal::new(
            "denied_write",
            format!("Moatless sends no GitLab write such as {method} {path}"),
        ))
    }

    fn pull_request_write(
        &self,
        repo: &SourceControlRepo,
        write: PullRequestApiWrite,
    ) -> (&'static str, String) {
        let base = format!("/projects/{}", urlencoding::encode(&repo.to_string()));
        match write {
            PullRequestApiWrite::Create => ("POST", format!("{base}/merge_requests")),
            PullRequestApiWrite::Edit(iid) => ("PUT", format!("{base}/merge_requests/{iid}")),
            PullRequestApiWrite::Comment(iid) => {
                ("POST", format!("{base}/merge_requests/{iid}/notes"))
            }
            PullRequestApiWrite::Reply { number, comment } => (
                "POST",
                format!("{base}/merge_requests/{number}/discussions/{comment}/notes"),
            ),
        }
    }
}
