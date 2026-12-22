//! The proxy against a fake Forgejo that records what reached it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::routing::any;
use moatless_core::proxy_rules::ProxyPolicyMode;
use moatless_core::sandbox_jwt::StaticTokenGenerations;
use moatless_ports::identity::{
    AppWriteToken, GitHostTokenError, GitHostTokenIssuer, MockGitHostTokenIssuer,
};
use moatless_ports::source_control::{DriverFactory, MockProviderCredentials, SourceControlError};
use moatless_source_control::SourceControlDrivers;
use moatless_source_control_forgejo::{ForgejoClient, ForgejoPolicy, ForgejoSourceControl};
use moatless_types::attribution::Attribution;
use moatless_types::source_control::{
    Definition, PolicyCapability, SourceControlAccount, SourceControlProviderKind,
    SourceControlRepo,
};
use moatless_workspace_ports::{MockWorkspaceResolver, RepoPlacement, WorkspaceResolver};
use moatless_workspace_types::config::{GitHubPolicy, WorkspaceConfig};
use moatless_workspace_types::repository::{Repository, RepositoryKind, RepositoryRemote};

use super::*;
use crate::proxy::caller::SandboxCallers;

const HOST: &str = "git.example.com";
/// A bot token the fake Forgejo refuses.
const REFUSED_BOT: &str = "refused_bot";

/// What the fake Forgejo saw: method, path and query, headers and body.
type Seen = Arc<Mutex<Vec<(String, String, HeaderMap, String)>>>;

/// `o/r` on [`HOST`], the one repository the Workspace places.
fn placed() -> Repository {
    Repository {
        id: "repo-1".to_string(),
        name: "r".to_string(),
        kind: RepositoryKind::Git,
        remote: Some(RepositoryRemote {
            url: format!("https://{HOST}/o/r.git"),
            host_repo: Some(SourceControlRepo::new(
                SourceControlProviderKind::Forgejo,
                HOST,
                "o",
                "r",
            )),
        }),
        default_branch: Some("main".to_string()),
        description: None,
        provider: Some(SourceControlProviderKind::Forgejo),
        scope: moatless_types::access_control::Scope::Global,
        owner_user_id: None,
        created_by: None,
        deleted: false,
        created_at: None,
        updated_at: None,
    }
}

fn workspaces() -> Arc<dyn WorkspaceResolver> {
    let mut resolver = MockWorkspaceResolver::new();
    resolver.expect_placements().returning(|_| {
        Ok(vec![RepoPlacement {
            repository_id: "repo-1".to_string(),
            branch: None,
            mount_name: None,
            is_primary: true,
            position: 0,
            repository: Some(placed()),
        }])
    });
    resolver.expect_resolve().returning(|_| Ok(None));
    Arc::new(resolver)
}

/// Builds every host's driver with Forgejo's rules and `credentials`.
struct Drivers {
    definition: Definition,
    credentials: Arc<dyn Fn() -> MockProviderCredentials + Send + Sync>,
}

#[async_trait]
impl DriverFactory for Drivers {
    fn definition(&self) -> &Definition {
        &self.definition
    }

    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
        let client = ForgejoClient::new(
            host,
            moatless_core::config::HttpConfig::default().self_hosted_git,
            None,
        )
        .unwrap();
        Ok(SourceControlDriver {
            definition: self.definition.clone(),
            host: host.to_string(),
            source_control: Arc::new(ForgejoSourceControl::new(
                client,
                std::time::Duration::from_secs(1),
            )),
            pull_requests: None,
            pull_request_reviews: None,
            events: None,
            credentials: Arc::new((self.credentials)()),
            policy: Arc::new(ForgejoPolicy::new(host)),
        })
    }
}

/// Credentials that hand out no bot.
fn no_bot() -> MockProviderCredentials {
    let mut credentials = MockProviderCredentials::new();
    credentials.expect_write_token().returning(|_, _| Ok(None));
    credentials.expect_credited_login().returning(|_| Ok(None));
    credentials
}

/// An issuer holding `forgejo_pat` for [`HOST`] only.
fn issuer() -> Arc<dyn GitHostTokenIssuer> {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens
        .expect_token()
        .returning(|actor, account| match account {
            SourceControlAccount::Forgejo { host } if host == HOST => Ok("forgejo_pat".to_string()),
            _ => Err(GitHostTokenError::NoCredential {
                actor: actor.clone(),
                provider: SourceControlProviderKind::Forgejo,
                host: None,
            }),
        });
    Arc::new(tokens)
}

fn never_issues() -> Arc<dyn GitHostTokenIssuer> {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_token().never();
    Arc::new(tokens)
}

/// A proxy whose sandbox lookups never connect: every test starts from a
/// resolved [`SandboxScope`]. Writes are enforced, with no capability.
fn proxy(tokens: Arc<dyn GitHostTokenIssuer>, base: &str) -> ForgejoProxy {
    proxy_with(
        tokens,
        base,
        ProxyPolicyMode::Enforce,
        &[],
        Arc::new(no_bot),
    )
}

fn proxy_with(
    tokens: Arc<dyn GitHostTokenIssuer>,
    base: &str,
    mode: ProxyPolicyMode,
    capabilities: &[PolicyCapability],
    credentials: Arc<dyn Fn() -> MockProviderCredentials + Send + Sync>,
) -> ForgejoProxy {
    let grant = WorkspaceConfig {
        github_policy: Some(GitHubPolicy {
            capabilities: capabilities.to_vec(),
            extra_repos: vec![],
        }),
        ..WorkspaceConfig::default()
    };
    let drivers = Arc::new(SourceControlDrivers::new([Arc::new(Drivers {
        definition: moatless_source_control_forgejo::definition(),
        credentials,
    })
        as Arc<dyn DriverFactory>]));
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    ForgejoProxy::new(
        Arc::new(SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(StaticTokenGenerations::one("sandbox-1", 1, "user-1")),
            Some("forgejo-proxy-test-secret".into()),
        )),
        workspaces(),
        tokens,
        drivers,
        crate::source_control_policy::test_support::policy(mode, workspaces(), Some(grant)),
        moatless_core::config::HttpConfig::default().git_proxy,
    )
    .with_base(base)
}

fn scope() -> SandboxScope {
    SandboxScope {
        attribution: Attribution {
            owner: Some("user-1".to_string()),
            ..Attribution::default()
        },
        sandbox: "sandbox-1".to_string(),
        token_user: "user-1".to_string(),
        user: "user-1".to_string(),
        workspace: "workspace-1".to_string(),
        run_as: None,
        task: None,
    }
}

/// Answers 200 to every request but one sent with [`REFUSED_BOT`], which it
/// refuses as Forgejo refuses a token without access.
async fn fake_forgejo(seen: Seen) -> String {
    let app = Router::new().fallback(any(
        move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
            let seen = Arc::clone(&seen);
            async move {
                let refused = headers[header::AUTHORIZATION] == format!("token {REFUSED_BOT}");
                seen.lock()
                    .unwrap()
                    .push((method.to_string(), uri.to_string(), headers, body));
                let status = if refused {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::OK
                };
                (status, axum::Json(serde_json::json!({ "ok": true })))
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn send(
    proxy: &ForgejoProxy,
    host: &str,
    method: Method,
    path: &str,
    headers: HeaderMap,
) -> Response {
    send_body(
        proxy,
        host,
        method,
        path,
        headers,
        r#"{"has_actions":true}"#,
    )
    .await
}

async fn send_body(
    proxy: &ForgejoProxy,
    host: &str,
    method: Method,
    path: &str,
    headers: HeaderMap,
    body: &'static str,
) -> Response {
    forward(
        proxy,
        &scope(),
        host,
        method,
        path,
        &headers,
        Body::from(body),
    )
    .await
}

async fn message(response: Response) -> String {
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    json["message"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn a_request_reaches_forgejo_with_the_run_as_token_and_none_of_the_pods_credentials() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let proxy = proxy(issuer(), &base);
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, "Bearer task-token".parse().unwrap());
    headers.insert(header::COOKIE, "i_like_gitea=abc".parse().unwrap());
    headers.insert("sudo", "root".parse().unwrap());
    headers.insert(USER_TOKEN, "task-token".parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());

    let response = send(
        &proxy,
        HOST,
        Method::PATCH,
        "/api/v1/repos/o/r/issues/7?x=1",
        headers,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    let (method, uri, headers, body) = &seen[0];
    assert_eq!(method, "PATCH");
    assert_eq!(uri, "/api/v1/repos/o/r/issues/7?x=1");
    assert_eq!(body, r#"{"has_actions":true}"#);
    assert_eq!(headers[header::AUTHORIZATION], "token forgejo_pat");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert!(headers.get(header::COOKIE).is_none());
    assert!(headers.get("sudo").is_none());
    assert!(headers.get(USER_TOKEN).is_none());
}

#[tokio::test]
async fn a_refused_path_is_answered_before_any_token_is_resolved() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let proxy = proxy(never_issues(), &base);

    for path in [
        "/api/v1/admin/users",
        "/api/v1/user?sudo=root",
        "/o/r.git/info/refs",
    ] {
        let response = send(&proxy, HOST, Method::GET, path, HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

/// Forgejo reads `sudo` from a form body as it does from the query.
#[tokio::test]
async fn a_body_that_is_not_json_is_refused_before_any_token_is_resolved() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let refusing = proxy(never_issues(), &base);
    let comment = "/api/v1/repos/o/r/issues/7/comments";
    let typed = |values: &[&str]| {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(header::CONTENT_TYPE, value.parse().unwrap());
        }
        headers
    };

    for (method, types) in [
        (Method::POST, &["application/x-www-form-urlencoded"][..]),
        (Method::POST, &["multipart/form-data; boundary=b"]),
        (Method::GET, &["multipart/form-data; boundary=b"]),
        (Method::POST, &["application/json; x=form-urlencoded"]),
        (Method::POST, &["text/plain"]),
        (
            Method::POST,
            &["application/json", "application/x-www-form-urlencoded"],
        ),
    ] {
        let response = send_body(
            &refusing,
            HOST,
            method.clone(),
            comment,
            typed(types),
            "sudo=alice&body=hi",
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{method} {types:?}"
        );
        assert!(message(response).await.contains("application/json"));
    }
    assert!(seen.lock().unwrap().is_empty());

    let json = proxy(issuer(), &base);
    for types in [&[][..], &["application/json; charset=UTF-8"]] {
        let response = send_body(&json, HOST, Method::POST, comment, typed(types), "{}").await;
        assert_eq!(response.status(), StatusCode::OK, "{types:?}");
    }
}

#[tokio::test]
async fn a_host_the_run_as_identity_has_not_connected_says_what_to_connect() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let proxy = proxy(issuer(), &base);

    let response = send(
        &proxy,
        "git.other.example",
        Method::GET,
        "/api/v1/user",
        HeaderMap::new(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        message(response)
            .await
            .contains("Connect Forgejo at git.other.example")
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_approving_review_or_a_merge_is_refused_without_its_capability_under_enforce() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let proxy = proxy(issuer(), &base);
    let review = "/api/v1/repos/o/r/pulls/7/reviews";

    for (method, path, body, rule) in [
        (
            Method::POST,
            review,
            r#"{"event":"APPROVED","body":"lgtm"}"#,
            "approve",
        ),
        (
            Method::POST,
            "/api/v1/repos/o/r/pulls/7/merge",
            r#"{"Do":"merge","merge_when_checks_succeed":true}"#,
            "merge",
        ),
        (Method::POST, "/api/v1/repos/o/r/hooks", "{}", "WORKSPACE"),
        (
            Method::PUT,
            "/api/v1/repos/o/r/collaborators/eve",
            "{}",
            "WORKSPACE",
        ),
        (
            Method::POST,
            "/api/v1/orgs/o/hooks",
            "{}",
            "outside /repos/",
        ),
        (
            Method::POST,
            "/api/v1/repos/o/other/issues",
            "{}",
            "not one of",
        ),
    ] {
        let response = send_body(&proxy, HOST, method.clone(), path, HeaderMap::new(), body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        let message = message(response).await;
        assert!(
            message.contains(rule) || rule == "WORKSPACE" && message.contains("may not change"),
            "{method} {path}: {message}"
        );
    }
    assert!(seen.lock().unwrap().is_empty());

    let comment = r#"{"event":"COMMENT","body":"nit"}"#;
    let response = send_body(
        &proxy,
        HOST,
        Method::POST,
        review,
        HeaderMap::new(),
        comment,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen.lock().unwrap()[0].3, comment);
}

#[tokio::test]
async fn a_granted_capability_lets_the_write_through_and_log_mode_only_logs() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let approve = r#"{"event":"APPROVED"}"#;
    let review = "/api/v1/repos/o/r/pulls/7/reviews";

    let granted = proxy_with(
        issuer(),
        &base,
        ProxyPolicyMode::Enforce,
        &[PolicyCapability::Approve, PolicyCapability::Merge],
        Arc::new(no_bot),
    );
    for (path, body) in [(review, approve), ("/api/v1/repos/o/r/pulls/7/merge", "{}")] {
        let response = send_body(&granted, HOST, Method::POST, path, HeaderMap::new(), body).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }

    let logged = proxy_with(issuer(), &base, ProxyPolicyMode::Log, &[], Arc::new(no_bot));
    let response = send_body(
        &logged,
        HOST,
        Method::POST,
        review,
        HeaderMap::new(),
        approve,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen.lock().unwrap().len(), 3);

    // A write only `log` lets through goes out as the run-as identity: the
    // bot's token is not capped to the driver's role.
    let logged = proxy_with(issuer(), &base, ProxyPolicyMode::Log, &[], bot("bot_pat"));
    let response = send_body(
        &logged,
        HOST,
        Method::POST,
        "/api/v1/repos/o/r/hooks",
        HeaderMap::new(),
        "{}",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    let (_, _, headers, _) = seen.last().unwrap();
    assert_eq!(headers[header::AUTHORIZATION], "token forgejo_pat");
}

/// Credentials whose bot writes with `bot_token`, crediting `ada`.
fn bot(bot_token: &'static str) -> Arc<dyn Fn() -> MockProviderCredentials + Send + Sync> {
    Arc::new(move || {
        let mut credentials = MockProviderCredentials::new();
        credentials
            .expect_write_token()
            .returning(move |actor, repo| {
                assert_eq!(actor.user_id(), "user-1");
                assert_eq!(repo.to_string(), "o/r");
                Ok(Some(AppWriteToken {
                    token: bot_token.to_string(),
                }))
            });
        credentials
            .expect_credited_login()
            .returning(|_| Ok(Some(("user-2".to_string(), "ada".to_string()))));
        credentials
            .expect_profile_link()
            .returning(|login| format!("[@{login}](https://{HOST}/{login})"));
        credentials
    })
}

#[tokio::test]
async fn a_write_goes_out_as_the_instance_bot_crediting_the_driver_but_a_pull_request_opens_as_them()
 {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let proxy = proxy_with(
        issuer(),
        &base,
        ProxyPolicyMode::Enforce,
        &[],
        bot("bot_pat"),
    );

    let comment = "/api/v1/repos/o/r/issues/7/comments";
    let response = send_body(
        &proxy,
        HOST,
        Method::POST,
        comment,
        HeaderMap::new(),
        r#"{"body":"Done."}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let opened = r#"{"head":"feature","base":"main","title":"t"}"#;
    let response = send_body(
        &proxy,
        HOST,
        Method::POST,
        "/api/v1/repos/o/r/pulls",
        HeaderMap::new(),
        opened,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let seen = seen.lock().unwrap();
    let (_, _, headers, body) = &seen[0];
    assert_eq!(headers[header::AUTHORIZATION], "token bot_pat");
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body["body"],
        format!("Done.\n\nDriven by [@ada](https://{HOST}/ada)")
    );
    let (_, _, headers, body) = &seen[1];
    assert_eq!(headers[header::AUTHORIZATION], "token forgejo_pat");
    assert_eq!(body, opened);
}

#[tokio::test]
async fn a_write_forgejo_refuses_the_bot_is_resent_as_the_run_as_identity() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let proxy = proxy_with(
        issuer(),
        &base,
        ProxyPolicyMode::Enforce,
        &[],
        bot(REFUSED_BOT),
    );

    let response = send_body(
        &proxy,
        HOST,
        Method::POST,
        "/api/v1/repos/o/r/issues/7/comments",
        HeaderMap::new(),
        r#"{"body":"Done."}"#,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let (_, _, headers, body) = &seen[1];
    assert_eq!(headers[header::AUTHORIZATION], "token forgejo_pat");
    // `ada` is not the run-as identity, so its own write credits her too.
    assert!(body.contains("Driven by [@ada]"), "{body}");
}

/// Counts each build and fails it as a host answering 500 to the probe.
struct Failing {
    definition: Definition,
    builds: Arc<AtomicUsize>,
}

#[async_trait]
impl DriverFactory for Failing {
    fn definition(&self) -> &Definition {
        &self.definition
    }

    async fn build(&self, _host: &str) -> Result<SourceControlDriver, SourceControlError> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        Err(SourceControlError::Status {
            label: "Forgejo",
            status: 500,
            body: "internal-body".to_string(),
        })
    }
}

/// A proxy whose every driver build fails, and how many it tried.
fn proxy_failing_builds(base: &str) -> (ForgejoProxy, Arc<AtomicUsize>) {
    let builds = Arc::new(AtomicUsize::new(0));
    let drivers = Arc::new(SourceControlDrivers::new([Arc::new(Failing {
        definition: moatless_source_control_forgejo::definition(),
        builds: Arc::clone(&builds),
    })
        as Arc<dyn DriverFactory>]));
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let proxy = ForgejoProxy::new(
        Arc::new(SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(StaticTokenGenerations::one("sandbox-1", 1, "user-1")),
            Some("forgejo-proxy-test-secret".into()),
        )),
        workspaces(),
        issuer(),
        drivers,
        crate::source_control_policy::test_support::policy(
            ProxyPolicyMode::Enforce,
            workspaces(),
            None,
        ),
        moatless_core::config::HttpConfig::default().git_proxy,
    )
    .with_base(base);
    (proxy, builds)
}

#[tokio::test]
async fn a_write_to_an_unadmitted_host_is_refused_before_any_driver_is_built() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let (proxy, builds) = proxy_failing_builds(&base);

    let response = send(
        &proxy,
        "git.other.example",
        Method::POST,
        "/api/v1/repos/o/r/issues",
        HeaderMap::new(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        message(response)
            .await
            .contains("Connect Forgejo at git.other.example")
    );
    assert_eq!(builds.load(Ordering::SeqCst), 0);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_driver_build_answers_without_what_the_host_said() {
    let seen: Seen = Arc::default();
    let base = fake_forgejo(Arc::clone(&seen)).await;
    let (proxy, builds) = proxy_failing_builds(&base);

    let response = send(
        &proxy,
        HOST,
        Method::POST,
        "/api/v1/repos/o/r/issues",
        HeaderMap::new(),
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let message = message(response).await;
    assert!(
        message.contains(&format!("Forgejo at {HOST} is unavailable")),
        "{message}"
    );
    assert!(!message.contains("internal-body"), "{message}");
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn the_task_token_is_read_from_a_bearer_header_else_x_user_token() {
    let mut headers = HeaderMap::new();
    headers.insert(USER_TOKEN, "from-moat-api".parse().unwrap());
    assert_eq!(task_token(&headers), Some("from-moat-api"));
    headers.insert(header::AUTHORIZATION, "Bearer from-relay".parse().unwrap());
    assert_eq!(task_token(&headers), Some("from-relay"));
}

#[test]
fn the_upstream_path_is_everything_after_the_host() {
    let uri: Uri = "/forgejo/git.example.com/api/v1/repos/o/r?limit=1"
        .parse()
        .unwrap();
    assert_eq!(upstream_path(&uri).unwrap(), "/api/v1/repos/o/r?limit=1");
    let bare: Uri = "/forgejo/git.example.com".parse().unwrap();
    assert!(upstream_path(&bare).is_none());
}
