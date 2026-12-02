//! What a pull request shows when a loop takes it up: an `eyes` reaction once
//! its Task is opened and bound, or a comment saying why no Task was opened.
//!
//! Both are best effort and written as the loop's run-as identity. A failed
//! write is logged, never returned: the Task already exists, and failing the
//! delivery would retry it into a second Task.

use tracing::{info, warn};

use moatless_adapter_model::error::AdapterError;
use moatless_types::loops::SubscriptionMatch;

use super::api::GithubPrApi;
use super::router::GithubPrInboundRouter;
use super::subject::GithubPrSubject;

/// The reaction a pull request gets once a Task has started on it.
const STARTED_REACTION: &str = "eyes";

/// How a loop's attempt to start a Task on a pull request ended.
#[derive(Debug, Clone, Copy)]
pub(super) enum Pickup<'a> {
    Started,
    /// No Task was opened; the reason is posted on the pull request, so it
    /// must be one a reader of the PR may see.
    Failed(&'a str),
}

impl GithubPrInboundRouter {
    /// Show `pickup` on `subject` as `rule`'s run-as identity.
    pub(super) async fn announce_pickup(
        &self,
        rule: &SubscriptionMatch,
        subject: &GithubPrSubject,
        pickup: Pickup<'_>,
    ) {
        let Some(adapter) = self.adapter.as_ref() else {
            return;
        };
        let announced = async {
            let api = super::auth::resolve_github_api(
                adapter,
                rule.effective_user_id(),
                None,
                subject.owner(),
                subject.repo(),
            )
            .await?;
            announce(&api, &rule.name, subject, pickup).await
        }
        .await;
        match announced {
            Ok(()) => info!(
                subject_key = %subject.key(),
                loop_id = %rule.id,
                ?pickup,
                "Announced a loop's pickup on its pull request"
            ),
            Err(error) => warn!(
                subject_key = %subject.key(),
                loop_id = %rule.id,
                ?pickup,
                %error,
                "Failed to announce a loop's pickup on its pull request"
            ),
        }
    }
}

async fn announce(
    api: &GithubPrApi,
    loop_name: &str,
    subject: &GithubPrSubject,
    pickup: Pickup<'_>,
) -> Result<(), AdapterError> {
    match pickup {
        Pickup::Started => {
            api.create_pull_request_reaction(
                subject.owner(),
                subject.repo(),
                subject.pr_number(),
                STARTED_REACTION,
            )
            .await?;
        }
        Pickup::Failed(reason) => {
            api.post_comment(
                subject.owner(),
                subject.repo(),
                subject.pr_number(),
                &failure_comment(loop_name, reason),
            )
            .await?;
        }
    }
    Ok(())
}

fn failure_comment(loop_name: &str, reason: &str) -> String {
    format!(
        "⚠️ Moatless could not start the `{loop_name}` task for this pull request.\n\n> {}",
        reason.trim().replace('\n', "\n> ")
    )
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use super::super::api::http_client;
    use super::super::test_support::{StubResponse, start_github_api_stub};
    use super::*;

    fn api(base: &str) -> GithubPrApi {
        GithubPrApi::new(
            http_client(moatless_core::config::HttpConfig::default().github),
            "ghp_test",
            base,
        )
    }

    #[tokio::test]
    async fn a_started_task_puts_eyes_on_the_pull_request() {
        let stub = start_github_api_stub(|method, path, uri| match (method, path) {
            (Method::POST, "/repos/acme/widgets/issues/7/reactions") => {
                StubResponse::json(StatusCode::CREATED, json!({ "id": 1 }))
            }
            _ => StubResponse::not_found(uri),
        })
        .await;

        announce(
            &api(stub.base_url()),
            "pr-review",
            &GithubPrSubject::new("acme", "widgets", 7),
            Pickup::Started,
        )
        .await
        .expect("reaction posted");

        let requests = stub.recorded_requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body, r#"{"content":"eyes"}"#);
    }

    #[tokio::test]
    async fn a_failed_start_comments_its_reason_on_the_pull_request() {
        let stub = start_github_api_stub(|method, path, uri| match (method, path) {
            (Method::POST, "/repos/acme/widgets/issues/7/comments") => {
                StubResponse::json(StatusCode::CREATED, json!({ "id": 2 }))
            }
            _ => StubResponse::not_found(uri),
        })
        .await;

        announce(
            &api(stub.base_url()),
            "pr-review",
            &GithubPrSubject::new("acme", "widgets", 7),
            Pickup::Failed("no GitHub access\nto acme/widgets"),
        )
        .await
        .expect("comment posted");

        let requests = stub.recorded_requests().await;
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(
            body["body"],
            "⚠️ Moatless could not start the `pr-review` task for this pull request.\n\n\
             > no GitHub access\n> to acme/widgets"
        );
    }
}
