//! Whom a new pull request is assigned to, and what GitHub is asked for it.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use moatless_adapter_model::capabilities::{Adapter, AdapterBindingStatus};
use moatless_ports::identity::{LinkedUser, MockGitHostTokenIssuer, MockProviderIdentityLink};
use moatless_types::adapter::{AdapterKind, BindingState};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::api::http_client;
use super::super::test_support::{GithubApiStub, StubResponse, start_github_api_stub};
use super::*;

const ADA: Uuid = Uuid::from_u128(1);

/// A GitHub that lists `assigned` after an assignment.
async fn github_assigning(assigned: &'static [&'static str]) -> GithubApiStub {
    start_github_api_stub(move |method, path, uri| match (method, path) {
        (Method::POST, "/repos/acme/repo/issues/7/assignees") => {
            let assignees: Vec<Value> = assigned.iter().map(|l| json!({ "login": l })).collect();
            StubResponse::json(StatusCode::CREATED, json!({ "assignees": assignees }))
        }
        (Method::POST, "/repos/acme/repo/pulls/7/requested_reviewers") => {
            StubResponse::json(StatusCode::CREATED, json!({}))
        }
        _ => StubResponse::not_found(uri),
    })
    .await
}

fn api_of(stub: &GithubApiStub) -> GithubPrApi {
    GithubPrApi::new(
        http_client(moatless_core::config::HttpConfig::default().github),
        "ghs_app",
        stub.base_url(),
    )
}

fn handover(api: &GithubPrApi) -> Handover<'_> {
    Handover {
        api,
        owner: "acme",
        repo: "repo",
        number: 7,
    }
}

async fn sent(stub: &GithubApiStub) -> Vec<(String, Value)> {
    let mut bodies: Vec<(String, Value)> = stub
        .recorded_requests()
        .await
        .into_iter()
        .map(|r| (r.uri, serde_json::from_str(&r.body).unwrap()))
        .collect();
    bodies.sort_by(|a, b| a.0.cmp(&b.0));
    bodies
}

#[tokio::test]
async fn the_driver_is_assigned_and_asked_to_review() {
    let stub = github_assigning(&["ada"]).await;
    let api = api_of(&stub);

    assert_eq!(handover(&api).to_driver("ada", &[]).await, ["ada"]);

    assert_eq!(
        sent(&stub).await,
        [
            (
                "/repos/acme/repo/issues/7/assignees".to_string(),
                json!({"assignees": ["ada"]})
            ),
            (
                "/repos/acme/repo/pulls/7/requested_reviewers".to_string(),
                json!({"reviewers": ["ada"]})
            ),
        ]
    );
}

#[tokio::test]
async fn a_requested_assignee_replaces_the_driver_who_still_reviews() {
    let stub = github_assigning(&["grace"]).await;
    let api = api_of(&stub);

    handover(&api).to_driver("ada", &["grace".into()]).await;

    let sent = sent(&stub).await;
    assert_eq!(sent[0].1, json!({"assignees": ["grace"]}));
    assert_eq!(sent[1].1, json!({"reviewers": ["ada"]}));
}

#[tokio::test]
async fn an_assignee_github_drops_is_absent_from_the_answer() {
    let stub = github_assigning(&["grace"]).await;
    let api = api_of(&stub);

    let assigned = handover(&api)
        .assign(&["grace".into(), "stranger".into()])
        .await;

    assert_eq!(assigned, ["grace"]);
}

#[tokio::test]
async fn nobody_to_assign_asks_github_nothing() {
    let stub = github_assigning(&[]).await;
    let api = api_of(&stub);

    assert!(handover(&api).assign(&[]).await.is_empty());
    assert!(stub.recorded_requests().await.is_empty());
}

/// Answers each Binding's `metadata.assignee` as its issue's assignee.
struct Issues;

impl Adapter for Issues {
    fn adapter_kind(&self) -> AdapterKind {
        AdapterKind::Linear
    }
}

#[async_trait::async_trait]
impl AdapterBindingStatus for Issues {
    async fn fetch_binding_assignee(&self, binding: &TaskBinding) -> Option<String> {
        binding.metadata["assignee"].as_str().map(str::to_string)
    }
}

fn binding(kind: AdapterKind, assignee: Option<&str>, state: BindingState) -> TaskBinding {
    let now = chrono::Utc::now();
    TaskBinding {
        id: "b1".into(),
        task_id: "t1".into(),
        adapter_kind: kind,
        subject_kind: "linear_issue".into(),
        subject_key: "issue-uuid".into(),
        connection_id: "c1".into(),
        loop_id: None,
        destination_config: json!({}),
        metadata: json!({ "assignee": assignee }),
        last_external_event_id: None,
        origin: "ingress".into(),
        created_at: now,
        last_event_at: now,
        external_status: None,
        external_state_kind: None,
        external_status_raw: None,
        external_review_decision: None,
        external_mergeable_state: None,
        external_status_updated_at: None,
        state,
        watching: true,
    }
}

/// Whom `bindings` name, where Linear's `u-ada` is a person GitHub knows as
/// `ada` and everyone else is unlinked.
async fn assignee_of(bindings: &[TaskBinding]) -> Option<String> {
    let mut adapters = Adapters::new();
    adapters.register_trait_object(Arc::new(Issues));
    adapters.register_binding_status(AdapterKind::Linear, Arc::new(Issues));
    let mut users = MockProviderIdentityLink::new();
    users.expect_user_at().returning(|provider, id| {
        Ok((provider == "linear" && id == "u-ada").then(|| LinkedUser {
            id: ADA,
            login: "ada-moatless".into(),
        }))
    });
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens
        .expect_credited_github_login()
        .returning(|attribution| {
            Ok((attribution.owner == Some(ADA.to_string()))
                .then(|| (ADA.to_string(), "ada".to_string())))
        });
    let auth = GithubPrAuth::new(
        Arc::new(tokens),
        moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
        moatless_core::config::HttpConfig::default().github,
    );
    bound_assignee(&auth, &adapters, &users, bindings).await
}

#[tokio::test]
async fn the_bound_issues_assignee_is_named_by_github_login() {
    use AdapterKind::{Linear, Slack};
    use BindingState::Active;
    let found = assignee_of(&[
        binding(Slack, Some("u-ada"), Active),
        binding(Linear, None, Active),
        binding(Linear, Some("u-stranger"), Active),
        binding(Linear, Some("u-ada"), Active),
    ])
    .await;
    assert_eq!(found.as_deref(), Some("ada"));
}

#[tokio::test]
async fn a_released_binding_or_an_unlinked_assignee_names_nobody() {
    use AdapterKind::Linear;
    let released = BindingState::from_columns(false, Some(chrono::Utc::now()));
    assert_eq!(
        assignee_of(&[
            binding(Linear, Some("u-ada"), released),
            binding(Linear, Some("u-stranger"), BindingState::Active),
        ])
        .await,
        None
    );
}
