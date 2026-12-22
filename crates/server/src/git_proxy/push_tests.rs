//! A push through [`handlers::rpc`] to a fake host: whose token it presents,
//! and which commits it claims.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_ports::identity::{GitHostTokenIssuer, MockGitHostTokenIssuer};
use moatless_ports::task::MockTranscriptAppend;
use moatless_types::access_control::Actor;
use moatless_types::source_control::{SourceControlAccount, SourceControlRepo};
use moatless_workspace_ports::{MockWorkspaceResolver, RepoPlacement, WorkspaceResolver};

use super::handlers::{GitService, rpc};
use super::service::{Credential, GitProxy, Upstream, tests::proxy_over};
use crate::proxy::forward::basic_password;
use crate::source_control_policy::test_support::github_repository;

const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";
const OTHER: &str = "3333333333333333333333333333333333333333";

fn pkt(line: &str) -> String {
    format!("{:04x}{line}", line.len() + 4)
}

/// A push of `updates` (`<old> <new> <ref>`) asking for a plain report.
fn push(updates: &[String]) -> String {
    let mut lines = updates.iter();
    let first = lines.next().expect("a push updates a ref");
    let mut out = pkt(&format!("{first}\0report-status\n"));
    out.extend(lines.map(|line| pkt(&format!("{line}\n"))));
    out + "0000PACK...."
}

fn report(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|l| pkt(&format!("{l}\n")))
        .collect::<String>()
        + "0000"
}

/// A host answering `soaplabs/repo`'s receive-pack with `answer`, and the
/// token each push presented.
async fn host(status: StatusCode, answer: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let presented = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&presented);
    let app = Router::new().route(
        "/soaplabs/repo.git/git-receive-pack",
        post(move |headers: HeaderMap, _: axum::body::Bytes| {
            seen.lock()
                .unwrap()
                .push(basic_password(&headers).unwrap_or_default());
            async move { (status, answer) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), presented)
}

/// A proxy that only logs, over a Workspace placing `soaplabs/repo`, whose
/// run-as identity's GitHub token is `ghu_ada`.
fn proxy() -> GitProxy {
    let mut workspaces = MockWorkspaceResolver::new();
    workspaces.expect_placements().returning(|_| {
        Ok(vec![RepoPlacement {
            repository_id: "repo-1".to_string(),
            branch: None,
            mount_name: None,
            is_primary: true,
            position: 0,
            repository: Some(github_repository("soaplabs/repo", Some("main"))),
        }])
    });
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_token().returning(|actor, account| {
        assert_eq!(actor.user_id(), "ada");
        assert!(matches!(account, SourceControlAccount::Github { .. }));
        Ok("ghu_ada".to_string())
    });
    proxy_over(
        1,
        Arc::new(workspaces) as Arc<dyn WorkspaceResolver>,
        Arc::new(tokens) as Arc<dyn GitHostTokenIssuer>,
    )
}

/// `soaplabs/repo` at `base`, resolved with the App's token.
fn upstream(base: &str) -> Upstream {
    Upstream {
        base_url: format!("{base}/soaplabs/repo.git"),
        credential: Credential::Bot("ghs_app".to_string()),
        username: "x-access-token",
        host: "github.com".to_string(),
        path: "soaplabs/repo".to_string(),
        account: SourceControlRepo::github("soaplabs", "repo").credential_account(),
        run_as: Actor::of("ada"),
        workspace_id: "ws_1".to_string(),
        sandbox_id: "sandbox-1".to_string(),
        task_id: Some("task-1".to_string()),
    }
}

async fn send(proxy: &GitProxy, upstream: Upstream, body: String) -> Response {
    rpc(
        proxy,
        upstream,
        "github.com/soaplabs/repo".to_string(),
        GitService::ReceivePack,
        &HeaderMap::new(),
        Body::from(body),
    )
    .await
}

#[tokio::test]
async fn a_push_only_log_mode_lets_through_goes_as_the_run_as_identity_not_the_app() {
    let (base, presented) = host(StatusCode::OK, report(&["unpack ok"])).await;
    let proxy = proxy();

    let feature = push(&[format!("{OLD} {NEW} refs/heads/feature")]);
    let default_branch = push(&[
        format!("{OLD} {NEW} refs/heads/feature"),
        format!("{OLD} {NEW} refs/heads/main"),
    ]);
    for body in [feature, default_branch, "not a command list".to_string()] {
        let response = send(&proxy, upstream(&base), body).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    assert_eq!(
        *presented.lock().unwrap(),
        ["ghs_app", "ghu_ada", "ghu_ada"]
    );
}

/// The ids claimed for `task-1` by a push of `updates` the host answers with
/// `status` and `answer`, once git has read the whole response.
async fn claimed(
    upstream_of: impl Fn(&str) -> Upstream,
    updates: &[String],
    status: StatusCode,
    answer: String,
) -> Vec<String> {
    let claims = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&claims);
    let mut transcript = MockTranscriptAppend::new();
    transcript
        .expect_record_external_event()
        .returning(move |task_id, event| {
            assert_eq!(task_id, "task-1");
            assert_eq!(event.source_name.as_deref(), Some("soaplabs/repo"));
            recorded.lock().unwrap().push(event.external_id.clone());
            Ok(())
        });
    let proxy = proxy().with_own_events(Arc::new(OwnEvents::new(Arc::new(transcript), None)));
    let (base, _) = host(status, answer).await;

    let response = send(&proxy, upstream_of(&base), push(updates)).await;
    assert!(
        claims.lock().unwrap().is_empty(),
        "nothing is claimed before the host's report is read"
    );
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let claims = claims.lock().unwrap();
    claims.clone()
}

#[tokio::test]
async fn only_a_commit_the_host_reports_on_a_branch_is_claimed_for_the_task() {
    let updates = [
        format!("{OLD} {NEW} refs/heads/taken"),
        format!("{OLD} {OTHER} refs/heads/rejected"),
    ];
    let mixed = report(&[
        "unpack ok",
        "ok refs/heads/taken",
        "ng refs/heads/rejected fetch first",
    ]);
    let ok = StatusCode::OK;

    assert_eq!(
        claimed(upstream, &updates, ok, mixed.clone()).await,
        [format!("github:push:soaplabs/repo:{NEW}")]
    );
    for (status, answer) in [
        (
            ok,
            report(&["unpack index-pack failed", "ok refs/heads/taken"]),
        ),
        (ok, String::new()),
        (StatusCode::FORBIDDEN, mixed.clone()),
        (StatusCode::INTERNAL_SERVER_ERROR, mixed.clone()),
    ] {
        let claims = claimed(upstream, &updates, status, answer.clone()).await;
        assert!(claims.is_empty(), "{status} {answer}: {claims:?}");
    }

    let without_task = |base: &str| Upstream {
        task_id: None,
        ..upstream(base)
    };
    assert!(
        claimed(without_task, &updates, ok, mixed.clone())
            .await
            .is_empty()
    );
    let elsewhere = |base: &str| Upstream {
        host: "gitlab.com".to_string(),
        ..upstream(base)
    };
    assert!(claimed(elsewhere, &updates, ok, mixed).await.is_empty());
}
