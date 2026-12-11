//! Outbound reply capabilities for GitHub pull requests.

use moatless_adapter_model::binding::BindingContext;
use moatless_adapter_model::capabilities::{AdapterBindingReply, AdapterMessageReply};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::outbound::OutboundReply;
use moatless_types::adapter::AdapterConnection;
use moatless_types::adapter::TaskBinding;
use moatless_types::loops::LoopContext;
use moatless_types::loops::SubscriptionMatch;
use moatless_workspace_types::repository::SourceControlRepo;

use super::adapter::GithubPrAdapter;
use super::external_id::{self, CommentTarget};
use super::subject::PullRequestSubject;
use super::text::credit_driver;

#[async_trait::async_trait]
impl AdapterBindingReply for GithubPrAdapter {
    /// Legacy thread-based outbound is not supported for GitHub. Outbound goes
    /// through `send_reply_for_binding` instead.
    async fn send_reply(
        &self,
        _thread: &BindingContext,
        _config: &LoopContext,
        _message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        Err(SharedAdapterError::BadRequest(
            "GitHub provider uses binding-based outbound; \
             call send_reply_for_binding"
                .into(),
        )
        .into())
    }

    async fn send_reply_for_binding(
        &self,
        binding: &TaskBinding,
        _connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        let subject = PullRequestSubject::from_binding(binding)?;
        let writer = self
            .auth()
            .client_for_outbound_reply(
                message.author_user_id.as_deref(),
                binding,
                rule,
                &SourceControlRepo::github(subject.owner(), subject.repo()),
            )
            .await?;

        // The `Moatless task:` footer (carrying the task URL) doubles as the
        // echo-filter source on the way back in — no hidden marker needed.
        let mut body = credit_driver(&message.text, writer.credit());
        if let Some(ref footer) = message.footer {
            body.push_str(footer);
        }

        let comment_id = writer
            .api
            .post_comment(subject.owner(), subject.repo(), subject.pr_number(), &body)
            .await?;
        Ok(Some(external_id::issue_comment(
            moatless_types::source_control::SourceControlProviderKind::Github,
            comment_id,
        )))
    }
}

#[async_trait::async_trait]
impl AdapterMessageReply for GithubPrAdapter {
    async fn reply_to_message(
        &self,
        binding: &TaskBinding,
        connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        target_external_id: &str,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        // Only PR review comments support threaded replies. Top-level issue
        // comments fall back to the binding-level reply (a new top-level
        // PR comment).
        match external_id::comment_target_from_id(target_external_id) {
            Some(CommentTarget::Review(comment_id)) => {
                let subject = PullRequestSubject::from_binding(binding)?;
                let writer = self
                    .auth()
                    .client_for_outbound_reply(
                        message.author_user_id.as_deref(),
                        binding,
                        rule,
                        &SourceControlRepo::github(subject.owner(), subject.repo()),
                    )
                    .await?;

                // The `Moatless task:` footer doubles as the echo-filter source.
                let mut body = credit_driver(&message.text, writer.credit());
                if let Some(ref footer) = message.footer {
                    body.push_str(footer);
                }

                let new_id = writer
                    .api
                    .reply_to_review_comment(
                        subject.owner(),
                        subject.repo(),
                        subject.pr_number(),
                        comment_id,
                        &body,
                    )
                    .await?;
                Ok(Some(external_id::review_comment(
                    moatless_types::source_control::SourceControlProviderKind::Github,
                    new_id,
                )))
            }
            _ => {
                self.send_reply_for_binding(binding, connection, rule, message)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use moatless_types::adapter::AdapterKind;
    use std::sync::Arc;

    use axum::http::{Method, StatusCode};

    use super::super::test_support::{StubResponse, start_github_api_stub};
    use super::*;
    use moatless_adapter_model::capabilities::{AdapterBindingReply, AdapterMessageReply};
    use moatless_adapter_model::outbound::OutboundReply;
    use moatless_identity::auth::test_support::{StubProviderTokens, github_row};
    use moatless_types::adapter::AdapterConnection;
    use moatless_types::adapter::TaskBinding;

    #[tokio::test]
    async fn outbound_capabilities_keep_exact_github_request_budgets() {
        let stub = start_github_api_stub(|method, path, uri| match (method, path) {
            (Method::POST, "/repos/soaplabs/repo/issues/42/comments") => {
                StubResponse::json(StatusCode::CREATED, serde_json::json!({"id": 101}))
            }
            (Method::POST, "/repos/soaplabs/repo/pulls/42/comments/55/replies") => {
                StubResponse::json(StatusCode::CREATED, serde_json::json!({"id": 102}))
            }
            _ => StubResponse::not_found(uri),
        })
        .await;

        let provider = provider(stub.base_url());
        let binding = binding_target(Some("owner-user"));
        let connection = connection();

        assert_eq!(
            provider
                .send_reply_for_binding(&binding, &connection, None, &outbound_reply())
                .await
                .unwrap()
                .as_deref(),
            Some("github:ic:101")
        );
        assert_eq!(
            provider
                .reply_to_message(
                    &binding,
                    &connection,
                    None,
                    "github:rc:55",
                    &outbound_reply(),
                )
                .await
                .unwrap()
                .as_deref(),
            Some("github:rc:102")
        );

        // Every request below was provoked by this test: the stub is reached
        // only by the client this Adapter built against it.
        let recorded = stub.recorded_requests().await;
        let selected_outbound_token = Some("Bearer owner-token");
        let outbound_requests: Vec<_> = recorded.iter().collect();
        let observed: Vec<(&str, &str)> = outbound_requests
            .iter()
            .map(|request| (request.method.as_str(), request.uri.as_str()))
            .collect();
        assert_eq!(
            observed,
            vec![
                ("POST", "/repos/soaplabs/repo/issues/42/comments"),
                ("POST", "/repos/soaplabs/repo/pulls/42/comments/55/replies"),
            ]
        );
        assert!(
            outbound_requests
                .iter()
                .all(|request| request.authorization.as_deref() == selected_outbound_token),
            "outbound replies keep their selected user token: {recorded:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_the_app_authors_credits_its_driver() {
        let stub = start_github_api_stub(|method, path, uri| match (method, path) {
            (Method::POST, "/repos/soaplabs/repo/issues/42/comments") => {
                StubResponse::json(StatusCode::CREATED, serde_json::json!({"id": 101}))
            }
            _ => StubResponse::not_found(uri),
        })
        .await;
        let mut tokens = moatless_ports::identity::MockGitHostTokenIssuer::new();
        tokens
            .expect_github_app_write()
            .withf(|actor, owner, repo| {
                actor.user_id() == "owner-user" && owner == "soaplabs" && repo == "repo"
            })
            .returning(|_, _, _| {
                Ok(Some(moatless_ports::identity::AppWriteToken {
                    token: "ghs_app".to_string(),
                }))
            });
        tokens
            .expect_credited_github_login()
            .withf(|attribution| attribution.owner.as_deref() == Some("owner-user"))
            .returning(|_| Ok(Some(("owner-user".to_string(), "ada".to_string()))));
        let provider = GithubPrAdapter::new(
            None,
            "https://app.example.com".to_string(),
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            Arc::new(tokens),
            moatless_core::config::HttpConfig::default().github,
        )
        .with_api_base(stub.base_url());

        provider
            .send_reply_for_binding(
                &binding_target(None),
                &connection(),
                None,
                &outbound_reply(),
            )
            .await
            .unwrap();

        let recorded = stub.recorded_requests().await;
        let [request] = recorded.as_slice() else {
            panic!("one comment, nothing else: {recorded:?}");
        };
        assert_eq!(request.authorization.as_deref(), Some("Bearer ghs_app"));
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(
            body["body"],
            "Characterization reply\n\nDriven by [@ada](https://github.com/ada)\
             \n\n---\nMoatless task: https://app.example.com/tasks/task_test"
        );
    }

    fn provider(api_base: &str) -> GithubPrAdapter {
        GithubPrAdapter::new(
            None,
            "https://app.example.com".to_string(),
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            moatless_identity::git_host_tokens::seam_over(Arc::new(
                StubProviderTokens::with_user_row_for(
                    "owner-user",
                    github_row("manual", "owner-token"),
                ),
            )),
            moatless_core::config::HttpConfig::default().github,
        )
        .with_api_base(api_base)
    }

    fn binding_target(filter_user_id: Option<&str>) -> TaskBinding {
        let now = chrono::Utc::now();
        TaskBinding {
            id: "tb_test".into(),
            task_id: "task_test".into(),
            adapter_kind: AdapterKind::PullRequest,
            subject_kind: "pull_request".into(),
            subject_key: "soaplabs/repo#42".into(),
            connection_id: "pc_test".into(),
            loop_id: None,
            destination_config: serde_json::json!({
                "owner": "soaplabs",
                "repo": "repo",
                "pr_number": 42,
                "filter_user_id": filter_user_id,
            }),
            metadata: serde_json::json!({"filter_user_id": filter_user_id}),
            last_external_event_id: None,
            origin: "connect".into(),
            created_at: now,
            last_event_at: now,
            external_status: None,
            external_state_kind: None,
            external_status_raw: None,
            external_review_decision: None,
            external_mergeable_state: None,
            external_status_updated_at: None,
            state: moatless_types::adapter::BindingState::Active,
            watching: true,
        }
    }

    fn connection() -> AdapterConnection {
        let now = chrono::Utc::now();
        AdapterConnection {
            id: "pc_test".to_string(),
            adapter_kind: AdapterKind::Github,
            connection_kind: "org".to_string(),
            scope_value: "soaplabs".to_string(),
            credential_ref: None,
            webhook_secret: None,
            transport_config: serde_json::json!({}),
            created_by: "owner-user".to_string(),
            scope: moatless_types::access_control::Scope::User,
            owner_user_id: Some("owner-user".to_string()),
            created_at: now,
            updated_at: now,
        }
    }

    fn outbound_reply() -> OutboundReply {
        OutboundReply {
            text: "Characterization reply".to_string(),
            provenance: None,
            footer: Some(
                "\n\n---\nMoatless task: https://app.example.com/tasks/task_test".to_string(),
            ),
            author_user_id: Some("owner-user".to_string()),
            is_error: false,
            files: Vec::new(),
            presentation: None,
        }
    }
}
