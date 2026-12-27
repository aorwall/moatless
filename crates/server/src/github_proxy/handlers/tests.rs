//! The proxy against a fake GitHub that accepts only the token currently live.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::routing::any;
use futures::StreamExt;
use moatless_core::sandbox_jwt::{StaticTokenGenerations, generate_user_auth_token};
use moatless_ports::identity::{
    AppWriteToken, GitHostTokenError, GitHostTokenIssuer, MockGitHostTokenIssuer,
};
use moatless_types::access_control::Scope;
use moatless_types::attribution::Attribution;
use moatless_types::source_control::SourceControlAccount;
use moatless_workspace_ports::{MockWorkspaceResolver, RepoPlacement, WorkspaceResolver};
use moatless_workspace_types::repository::{
    Repository, RepositoryKind, RepositoryRemote, SourceControlProviderKind, SourceControlRepo,
};

use moatless_core::proxy_rules::ProxyPolicyMode;
use moatless_workspace_types::config::{GitHubPolicy, WorkspaceConfig};

use super::*;
use crate::proxy::caller::SandboxCallers;

const SECRET: &str = "github-proxy-test-secret";

/// The generation `sandbox-1`'s tokens are at in these tests.
const GENERATION: i64 = 2;

/// The token the fake GitHub accepts, and the issuer hands out, at the moment.
type LiveToken = Arc<Mutex<String>>;

fn repository(provider: SourceControlProviderKind, host_repo: SourceControlRepo) -> Repository {
    Repository {
        id: "repo-1".to_string(),
        name: "repo".to_string(),
        kind: RepositoryKind::Git,
        remote: Some(RepositoryRemote {
            url: format!("https://{}/owner/repo.git", host_repo.host()),
            host_repo: Some(host_repo),
        }),
        default_branch: None,
        description: None,
        provider: Some(provider),
        scope: Scope::User,
        owner_user_id: None,
        created_by: None,
        deleted: false,
        created_at: None,
        updated_at: None,
    }
}

fn github_repository() -> Repository {
    repository(
        SourceControlProviderKind::Github,
        SourceControlRepo::github("owner", "repo"),
    )
}

/// A workspace placing `primary`.
fn workspaces(primary: Repository) -> Arc<dyn WorkspaceResolver> {
    let mut resolver = MockWorkspaceResolver::new();
    let placement = RepoPlacement {
        repository_id: primary.id.clone(),
        branch: None,
        mount_name: None,
        is_primary: true,
        position: 0,
        repository: Some(primary),
    };
    resolver
        .expect_placements()
        .returning(move |_| Ok(vec![placement.clone()]));
    resolver.expect_resolve().returning(|_| Ok(None));
    Arc::new(resolver)
}

/// An issuer answering whatever token is live when it is asked.
fn issuer(live: &LiveToken) -> Arc<dyn GitHostTokenIssuer> {
    let live = Arc::clone(live);
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens
        .expect_token()
        .returning(move |_, _| Ok(live.lock().unwrap().clone()));
    tokens
        .expect_github_app_write()
        .returning(|_, _, _| Ok(None));
    tokens
        .expect_credited_github_login()
        .returning(|_| Ok(None));
    Arc::new(tokens)
}

/// A proxy whose sandbox lookups never connect: the tests below either fail
/// before reaching the sandbox row or start from a resolved [`SandboxScope`].
fn proxy(
    workspaces: Arc<dyn WorkspaceResolver>,
    tokens: Arc<dyn GitHostTokenIssuer>,
    api_base: &str,
) -> GitHubProxy {
    proxy_under(ProxyPolicyMode::Log, None, workspaces, tokens, api_base)
}

/// [`proxy`] under `mode`, with `grant` as every Workspace's grant.
fn proxy_under(
    mode: ProxyPolicyMode,
    grant: Option<WorkspaceConfig>,
    workspaces: Arc<dyn WorkspaceResolver>,
    tokens: Arc<dyn GitHostTokenIssuer>,
    api_base: &str,
) -> GitHubProxy {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    GitHubProxy::new(
        Arc::new(SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(StaticTokenGenerations::one(
                "sandbox-1",
                GENERATION,
                "user-1",
            )),
            Some(SECRET.into()),
        )),
        workspaces.clone(),
        tokens,
        api_base,
        api_base,
        crate::source_control_policy::test_support::policy(mode, workspaces, grant),
        Arc::new(moatless_source_control_github::GithubPolicy),
        moatless_core::config::HttpConfig::default().git_proxy,
    )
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

/// A GitHub that answers `/user` only for the live token, and redirects
/// `/logs` to signed storage the way a run-log download does.
async fn fake_github(live: LiveToken) -> String {
    let app = Router::new()
        .route(
            "/user",
            any(move |headers: HeaderMap| {
                let live = Arc::clone(&live);
                async move {
                    let expected = format!("Bearer {}", live.lock().unwrap());
                    let presented = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok());
                    if presented == Some(expected.as_str()) {
                        (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({ "login": "bot" })),
                        )
                    } else {
                        (
                            StatusCode::UNAUTHORIZED,
                            axum::Json(serde_json::json!({ "message": "Bad credentials" })),
                        )
                    }
                }
            }),
        )
        .route(
            "/logs",
            any(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "https://blob.example.com/logs.zip?sig=1")],
                )
            }),
        );
    serve(app).await
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn get(proxy: &GitHubProxy, path: &str) -> Response {
    forward(
        proxy,
        &scope(),
        GitHubUpstream::Api,
        Method::GET,
        path,
        &HeaderMap::new(),
        Body::empty(),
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

/// The 401 from 2026-10-02: an installation token written into the pod once
/// was still presented after it expired. Resolving per request presents the
/// one the issuer refreshed it to.
#[tokio::test]
async fn a_request_after_the_token_expired_presents_the_refreshed_one() {
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let base = fake_github(Arc::clone(&live)).await;
    let proxy = proxy(workspaces(github_repository()), issuer(&live), &base);

    assert_eq!(get(&proxy, "/user").await.status(), StatusCode::OK);

    // The first token expires; GitHub refuses it and the issuer refreshes.
    *live.lock().unwrap() = "ghs_second".to_string();

    assert_eq!(get(&proxy, "/user").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn an_identity_that_has_not_connected_github_gets_a_message_not_a_502() {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_token().returning(|actor, _| {
        Err(GitHostTokenError::NoCredential {
            actor: actor.clone(),
            provider: SourceControlProviderKind::Github,
            host: None,
        })
    });
    let proxy = proxy(
        workspaces(github_repository()),
        Arc::new(tokens),
        "http://127.0.0.1:1",
    );

    let response = get(&proxy, "/user").await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        message(response).await.contains("no GitHub identity"),
        "the message gh prints must name the cause"
    );
}

#[tokio::test]
async fn a_workspace_with_no_github_repository_gets_a_message_not_a_502() {
    let forgejo = repository(
        SourceControlProviderKind::Forgejo,
        SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            "git.example.com",
            "owner",
            "repo",
        ),
    );
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_token().never();
    let proxy = proxy(workspaces(forgejo), Arc::new(tokens), "http://127.0.0.1:1");

    let response = get(&proxy, "/user").await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(message(response).await.contains("no GitHub identity"));
}

/// The signed URL a log download redirects to is fetched by the pod, so the
/// token is never sent to a host this proxy did not choose.
#[tokio::test]
async fn a_redirect_is_returned_to_gh_rather_than_followed() {
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let base = fake_github(Arc::clone(&live)).await;
    let proxy = proxy(workspaces(github_repository()), issuer(&live), &base);

    let response = get(&proxy, "/logs").await;

    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "https://blob.example.com/logs.zip?sig=1"
    );
}

/// The 502 of 2026-12-08: a sealed zone's pod could not resolve the storage
/// host the redirect named, so the backend fetches it, and without the token.
#[tokio::test]
async fn a_log_download_redirect_to_storage_is_fetched_by_the_proxy() {
    let storage = serve(Router::new().route(
        "/blob",
        any(|headers: HeaderMap| async move {
            if headers.contains_key(header::AUTHORIZATION) {
                (StatusCode::BAD_REQUEST, "token leaked".to_string())
            } else {
                (StatusCode::OK, "step 1\nstep 2\n".to_string())
            }
        }),
    ))
    .await;
    let storage_url = format!("{storage}/blob");
    let github = serve(Router::new().route(
        "/repos/o/r/actions/jobs/7/logs",
        any(move || {
            let storage_url = storage_url.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, storage_url)]) }
        }),
    ))
    .await;
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let mut proxy = proxy(workspaces(github_repository()), issuer(&live), &github);
    proxy.actions_storage_hosts = vec!["127.0.0.1".to_string()];
    proxy.actions_storage_scheme = "http";

    let response = get(&proxy, "/repos/o/r/actions/jobs/7/logs").await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(&body[..], b"step 1\nstep 2\n");
}

/// An artifact archive redirects to the same signed storage as a log, so
/// `gh run download` reads it through the proxy too.
#[tokio::test]
async fn an_artifact_download_redirect_to_storage_is_fetched_by_the_proxy() {
    let storage = serve(Router::new().route("/blob", any(|| async { "PK" }))).await;
    let storage_url = format!("{storage}/blob");
    let github = serve(Router::new().route(
        "/repos/o/r/actions/artifacts/9/zip",
        any(move || {
            let storage_url = storage_url.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, storage_url)]) }
        }),
    ))
    .await;
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let mut proxy = proxy(workspaces(github_repository()), issuer(&live), &github);
    proxy.actions_storage_hosts = vec!["127.0.0.1".to_string()];
    proxy.actions_storage_scheme = "http";

    let response = get(&proxy, "/repos/o/r/actions/artifacts/9/zip").await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(&body[..], b"PK");
}

/// A log redirect off the storage allowlist, or over another scheme, reaches
/// `gh` unchanged rather than steering the backend's fetch.
#[tokio::test]
async fn a_log_redirect_off_the_allowlist_or_scheme_is_returned_to_gh() {
    for (hosts, scheme) in [
        (vec!["blob.core.windows.net"], "http"),
        (vec!["127.0.0.1"], "https"),
    ] {
        let storage = serve(Router::new().route("/blob", any(|| async { "fetched" }))).await;
        let storage_url = format!("{storage}/blob");
        let location = storage_url.clone();
        let github = serve(Router::new().route(
            "/repos/o/r/actions/jobs/7/logs",
            any(move || {
                let location = location.clone();
                async move { (StatusCode::FOUND, [(header::LOCATION, location)]) }
            }),
        ))
        .await;
        let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
        let mut proxy = proxy(workspaces(github_repository()), issuer(&live), &github);
        proxy.actions_storage_hosts = hosts.into_iter().map(String::from).collect();
        proxy.actions_storage_scheme = scheme;

        let response = get(&proxy, "/repos/o/r/actions/jobs/7/logs").await;

        assert_eq!(response.status(), StatusCode::FOUND, "{scheme}");
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            storage_url.as_str()
        );
    }
}

#[tokio::test]
async fn a_token_this_deployment_did_not_sign_is_refused() {
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let proxy = proxy(
        workspaces(github_repository()),
        issuer(&live),
        "http://127.0.0.1:1",
    );
    let forged = generate_user_auth_token(
        "user-1",
        "user",
        "sandbox-1",
        GENERATION,
        &"another-secret".into(),
        600,
    )
    .unwrap();

    let refused = proxy.authenticate(Some(&forged)).await.unwrap_err();
    assert!(
        matches!(refused, GitHubProxyError::Unauthorized(_)),
        "{refused}"
    );

    let superseded = generate_user_auth_token(
        "user-1",
        "user",
        "sandbox-1",
        GENERATION - 1,
        &SECRET.into(),
        600,
    )
    .unwrap();
    let refused = proxy.authenticate(Some(&superseded)).await.unwrap_err();
    assert!(
        matches!(refused, GitHubProxyError::Unauthorized(_)),
        "{refused}"
    );
    // A current one passes the check and reaches the sandbox row, which this
    // proxy's pool cannot read.
    let current = generate_user_auth_token(
        "user-1",
        "user",
        "sandbox-1",
        GENERATION,
        &SECRET.into(),
        600,
    )
    .unwrap();
    let past_the_check = proxy.authenticate(Some(&current)).await.unwrap_err();
    assert!(
        matches!(past_the_check, GitHubProxyError::Upstream(_)),
        "{past_the_check}"
    );

    let missing = proxy.authenticate(None).await.unwrap_err();
    assert!(
        matches!(missing, GitHubProxyError::Unauthorized(_)),
        "{missing}"
    );
}

/// Through the route: a refused token answers 401 before any GitHub token is
/// resolved.
#[tokio::test]
async fn the_route_refuses_a_request_without_a_valid_task_token() {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_token().never();
    let proxy = Arc::new(proxy(
        workspaces(github_repository()),
        Arc::new(tokens),
        "http://127.0.0.1:1",
    ));
    let base = serve(
        Router::new()
            .route("/github/{*rest}", any(super::proxy))
            .with_state(proxy),
    )
    .await;

    let response = client()
        .get(format!("{base}/github/api/user"))
        .bearer_auth("not-a-task-token")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
}

/// An issuer minting `ghs_{repository}` for every repository but
/// `refused`, which the identity has no role on.
fn per_repository_issuer(refused: &'static str) -> Arc<dyn GitHostTokenIssuer> {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_token().returning(move |actor, account| {
        let SourceControlAccount::Github {
            repository: Some(repository),
            ..
        } = account
        else {
            panic!("a GitHub token is always minted for one repository: {account:?}");
        };
        if repository == refused {
            return Err(GitHostTokenError::Forbidden {
                actor: actor.clone(),
                account: Box::new(account.clone()),
                source: "no role".into(),
            });
        }
        Ok(format!("ghs_{repository}"))
    });
    tokens
        .expect_github_app_write()
        .returning(|_, _, _| Ok(None));
    tokens
        .expect_credited_github_login()
        .returning(|_| Ok(None));
    Arc::new(tokens)
}

/// A GitHub answering every request with the token it was presented.
async fn echoing_github() -> String {
    serve(Router::new().fallback(any(|headers: HeaderMap| async move {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        axum::Json(serde_json::json!({ "message": presented }))
    })))
    .await
}

async fn presented(proxy: &GitHubProxy, method: Method, path: &str, body: &str) -> String {
    message(
        forward(
            proxy,
            &scope(),
            GitHubUpstream::Api,
            method,
            path,
            &HeaderMap::new(),
            Body::from(body.to_string()),
        )
        .await,
    )
    .await
}

/// The 404s on sibling repositories from 2026-10-26: a capped identity's
/// token for the primary repository cannot see any other.
#[tokio::test]
async fn a_request_naming_a_repository_presents_that_repositorys_token() {
    let base = echoing_github().await;
    let proxy = proxy(
        workspaces(github_repository()),
        per_repository_issuer("private"),
        &base,
    );

    assert_eq!(
        presented(
            &proxy,
            Method::GET,
            "/repos/owner/sibling/actions/runs?x=1",
            ""
        )
        .await,
        "Bearer ghs_sibling"
    );
    let query = r#"{"query":"q","variables":{"owner":"owner","repo":"sibling","pr_number":1}}"#;
    assert_eq!(
        presented(&proxy, Method::POST, "/graphql", query).await,
        "Bearer ghs_sibling"
    );
    let mutation = r#"{"query":"m","variables":{"input":{"pullRequestId":"PR_kw"}}}"#;
    assert_eq!(
        presented(&proxy, Method::POST, "/graphql", mutation).await,
        "Bearer ghs_repo",
        "a request naming no repository presents the primary one's token"
    );
    assert_eq!(
        presented(&proxy, Method::GET, "/repos/owner/private", "").await,
        "Bearer ghs_repo",
        "a repository the identity has no role on falls back to the primary one's token"
    );
}

#[test]
fn the_first_segment_names_the_upstream_and_the_rest_is_forwarded() {
    let split = |uri: &str| split_upstream(&uri.parse::<Uri>().unwrap());

    assert_eq!(
        split("/github/api/repos/o/r/pulls?state=open"),
        Some((
            GitHubUpstream::Api,
            "/repos/o/r/pulls?state=open".to_string()
        ))
    );
    assert_eq!(
        split("/github/api/"),
        Some((GitHubUpstream::Api, "/".to_string()))
    );
    assert_eq!(
        split("/github/api"),
        Some((GitHubUpstream::Api, "/".to_string()))
    );
    assert_eq!(
        split("/github/uploads/repos/o/r/releases/1/assets?name=a.zip"),
        Some((
            GitHubUpstream::Uploads,
            "/repos/o/r/releases/1/assets?name=a.zip".to_string()
        ))
    );
    assert_eq!(split("/github/evil.example.com/steal"), None);
}

#[expect(
    clippy::disallowed_methods,
    reason = "a test client with a short bound"
)]
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap()
}

async fn send(proxy: &GitHubProxy, method: Method, path: &str, body: &str) -> Response {
    forward(
        proxy,
        &scope(),
        GitHubUpstream::Api,
        method,
        path,
        &HeaderMap::new(),
        Body::from(body.to_string()),
    )
    .await
}

fn approving_grant() -> WorkspaceConfig {
    WorkspaceConfig {
        github_policy: Some(GitHubPolicy {
            capabilities: vec![moatless_types::source_control::PolicyCapability::Approve],
            extra_repos: Vec::new(),
        }),
        ..WorkspaceConfig::default()
    }
}

/// The fake answers 404 to anything but `/user`, so a 404 means the request
/// reached it and a 403 that the policy stopped it.
#[tokio::test]
async fn an_approving_review_is_refused_under_enforce_without_the_capability() {
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let base = fake_github(Arc::clone(&live)).await;
    let review = r#"{"event":"APPROVE","body":"lgtm"}"#;
    let path = "/repos/owner/repo/pulls/1/reviews";

    let enforcing = proxy_under(
        ProxyPolicyMode::Enforce,
        None,
        workspaces(github_repository()),
        issuer(&live),
        &base,
    );
    let refused = send(&enforcing, Method::POST, path, review).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(message(refused).await.contains("`approve` capability"));
    let comment = send(&enforcing, Method::POST, path, r#"{"event":"COMMENT"}"#).await;
    assert_eq!(comment.status(), StatusCode::NOT_FOUND);

    let granted = proxy_under(
        ProxyPolicyMode::Enforce,
        Some(approving_grant()),
        workspaces(github_repository()),
        issuer(&live),
        &base,
    );
    assert_eq!(
        send(&granted, Method::POST, path, review).await.status(),
        StatusCode::NOT_FOUND
    );

    let logging = proxy(workspaces(github_repository()), issuer(&live), &base);
    assert_eq!(
        send(&logging, Method::POST, path, review).await.status(),
        StatusCode::NOT_FOUND
    );
    let oversized = format!(
        r#"{{"event":"COMMENT","body":"{}"}}"#,
        "x".repeat(1024 * 1024)
    );
    assert_eq!(
        send(&logging, Method::POST, path, &oversized)
            .await
            .status(),
        StatusCode::NOT_FOUND,
        "under log a review too large to read still goes on"
    );
    assert_eq!(
        send(&enforcing, Method::POST, path, &oversized)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_write_elsewhere_or_an_unlisted_mutation_is_refused_under_enforce() {
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let base = fake_github(Arc::clone(&live)).await;
    let enforcing = proxy_under(
        ProxyPolicyMode::Enforce,
        None,
        workspaces(github_repository()),
        issuer(&live),
        &base,
    );

    let elsewhere = send(&enforcing, Method::POST, "/repos/other/repo/issues", "{}").await;
    assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN);
    let contents = send(
        &enforcing,
        Method::PUT,
        "/repos/owner/repo/contents/README.md",
        "{}",
    )
    .await;
    assert_eq!(contents.status(), StatusCode::FORBIDDEN);

    let mutation = serde_json::json!({
        "query": "mutation { deleteRef(input: {refId: \"R\"}) { clientMutationId } }"
    })
    .to_string();
    let graphql = send(&enforcing, Method::POST, "/graphql", &mutation).await;
    assert_eq!(graphql.status(), StatusCode::FORBIDDEN);

    let read = send(
        &enforcing,
        Method::GET,
        "/repos/other/repo/contents/README.md",
        "",
    )
    .await;
    assert_eq!(read.status(), StatusCode::NOT_FOUND);
}

/// An issuer for a driver `ada` signed in through the App: the App writes on
/// every repository but `refused`, where `ada` lacks write access.
fn app_issuer(refused: &'static str) -> Arc<dyn GitHostTokenIssuer> {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens.expect_github_app_lookup_tokens().returning(Vec::new);
    tokens
        .expect_token()
        .returning(|_, _| Ok("ghu_ada".to_string()));
    tokens
        .expect_github_app_write()
        .returning(move |actor, owner, repository| {
            if repository == refused {
                return Err(GitHostTokenError::Forbidden {
                    actor: actor.clone(),
                    account: Box::new(SourceControlAccount::Github {
                        owner: owner.to_string(),
                        repository: Some(repository.to_string()),
                    }),
                    source: "ada needs write access".into(),
                });
            }
            Ok(Some(AppWriteToken {
                token: format!("ghs_app_{repository}"),
            }))
        });
    tokens
        .expect_credited_github_login()
        .returning(|_| Ok(Some(("user-1".to_string(), "ada".to_string()))));
    Arc::new(tokens)
}

/// [`proxy_under`] `enforce` for [`app_issuer`]'s driver, whose Workspace may
/// merge and write to `owner/locked`, `owner/private` and `owner/sibling` too: a
/// write reaches `api_base` only when the policy allows it, as the App needs.
fn app_proxy(api_base: &str) -> GitHubProxy {
    let grant = WorkspaceConfig {
        github_policy: Some(GitHubPolicy {
            capabilities: vec![moatless_types::source_control::PolicyCapability::Merge],
            extra_repos: ["owner/locked", "owner/private", "owner/sibling"]
                .map(str::to_string)
                .to_vec(),
        }),
        ..WorkspaceConfig::default()
    };
    proxy_under(
        ProxyPolicyMode::Enforce,
        Some(grant),
        workspaces(github_repository()),
        app_issuer("private"),
        api_base,
    )
}

/// A GitHub echoing the token and body it was sent. A node resolves to
/// `owner/sibling`, `OTHER…` to `other/repo` and `GONE` to nothing. It refuses
/// the App a REST `.../assignees` write and `addLabelsToLabelable`, and the
/// driver a pull request on `owner/locked`.
async fn recording_github() -> String {
    serve(
        Router::new().fallback(any(|uri: Uri, headers: HeaderMap, body: Bytes| async move {
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let query = body["query"].as_str().unwrap_or_default();
            if query.contains("nodes(ids") {
                let ids = body["variables"]["ids"].as_array().cloned().unwrap_or_default();
                let nodes: Vec<_> = ids
                    .iter()
                    .map(|id| match id.as_str().unwrap_or_default() {
                        "GONE" => serde_json::Value::Null,
                        id if id.starts_with("OTHER") => {
                            serde_json::json!({ "repository": { "nameWithOwner": "other/repo" } })
                        }
                        _ => serde_json::json!({ "repository": { "nameWithOwner": "owner/sibling" } }),
                    })
                    .collect();
                return axum::Json(serde_json::json!({ "data": { "nodes": nodes } }))
                    .into_response();
            }
            let presented = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if presented == "Bearer ghu_ada" && uri.path() == "/repos/owner/locked/pulls" {
                return (
                    StatusCode::FORBIDDEN,
                    axum::Json(serde_json::json!({ "message": "Resource not accessible by integration" })),
                )
                    .into_response();
            }
            if presented.starts_with("Bearer ghs_app") {
                if uri.path().ends_with("/rate-limited") {
                    return (
                        StatusCode::FORBIDDEN,
                        [("x-ratelimit-remaining", "0")],
                        axum::Json(serde_json::json!({ "message": "API rate limit exceeded" })),
                    )
                        .into_response();
                }
                if uri.path().ends_with("/assignees") {
                    return (
                        StatusCode::FORBIDDEN,
                        axum::Json(serde_json::json!({ "message": "Resource not accessible by integration" })),
                    )
                        .into_response();
                }
                if query.contains("addLabelsToLabelable") {
                    return axum::Json(serde_json::json!({
                        "data": { "addLabelsToLabelable": null },
                        "errors": [{ "type": "FORBIDDEN", "message": "Resource not accessible by integration" }]
                    }))
                    .into_response();
                }
            }
            axum::Json(serde_json::json!({ "message": presented, "sent": body })).into_response()
        })),
    )
    .await
}

async fn sent(proxy: &GitHubProxy, method: Method, path: &str, body: &str) -> serde_json::Value {
    let response = send(proxy, method, path, body).await;
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// The comment on soap-backend#1693 from 2026-11-05: `gh api` posted it with
/// the driver's own token after `moat gh pr reply` failed, so it showed the
/// driver as its author.
#[tokio::test]
async fn an_app_signed_drivers_comment_is_sent_as_the_app_and_credits_them() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);
    let credit = "hi\n\nDriven by [@ada](https://github.com/ada)";

    let rest = sent(
        &proxy,
        Method::POST,
        "/repos/owner/repo/pulls/1/comments/2/replies",
        r#"{"body":"hi"}"#,
    )
    .await;
    assert_eq!(rest["message"], "Bearer ghs_app_repo");
    assert_eq!(rest["sent"]["body"], credit);

    let mutation = serde_json::json!({
        "query": "mutation($input: AddCommentInput!) { addComment(input: $input) { clientMutationId } }",
        "variables": { "input": { "subjectId": "PR_kw", "body": "hi" } }
    })
    .to_string();
    let graphql = sent(&proxy, Method::POST, "/graphql", &mutation).await;
    assert_eq!(
        graphql["message"], "Bearer ghs_app_sibling",
        "a mutation naming only a node is sent for the node's repository"
    );
    assert_eq!(graphql["sent"]["variables"]["input"]["body"], credit);

    let mixed = serde_json::json!({
        "query": "mutation($input: AddCommentInput!, $merge: MergePullRequestInput!) { \
            addComment(input: $input) { clientMutationId } \
            mergePullRequest(input: $merge) { clientMutationId } }",
        "variables": {
            "input": { "subjectId": "PR_kw", "body": "hi" },
            "merge": { "pullRequestId": "PR_kw" }
        }
    })
    .to_string();
    let mixed = sent(&proxy, Method::POST, "/graphql", &mixed).await;
    assert_eq!(mixed["message"], "Bearer ghs_app_sibling");
    assert_eq!(
        mixed["sent"]["variables"]["input"]["body"], "hi",
        "a document running a mutation that posts no text is not credited"
    );

    let label = sent(
        &proxy,
        Method::POST,
        "/repos/owner/repo/issues/1/labels",
        r#"{"labels":["bug"]}"#,
    )
    .await;
    assert_eq!(label["message"], "Bearer ghs_app_repo");
    assert_eq!(
        label["sent"],
        serde_json::json!({ "labels": ["bug"] }),
        "a write that posts no text is sent as the App, uncredited"
    );
}

/// Two comments, on the nodes `first` and `second`.
fn two_comments(first: &str, second: &str) -> String {
    serde_json::json!({
        "query": "mutation($a: AddCommentInput!, $b: AddCommentInput!) { \
            a: addComment(input: $a) { clientMutationId } \
            b: addComment(input: $b) { clientMutationId } }",
        "variables": {
            "a": { "subjectId": first, "body": "hi" },
            "b": { "subjectId": second, "body": "hi" }
        }
    })
    .to_string()
}

#[tokio::test]
async fn every_node_a_mutation_names_must_be_in_the_workspaces_repositories() {
    let proxy = app_proxy(&recording_github().await);

    let placed = send(&proxy, Method::POST, "/graphql", &two_comments("A", "B")).await;
    assert_eq!(placed.status(), StatusCode::OK);

    for (first, second, reason) in [
        ("OTHER", "B", "other/repo"),
        ("A", "OTHER", "other/repo"),
        ("A", "GONE", "could not tell which repository"),
    ] {
        let refused = send(
            &proxy,
            Method::POST,
            "/graphql",
            &two_comments(first, second),
        )
        .await;
        assert_eq!(
            refused.status(),
            StatusCode::FORBIDDEN,
            "{first} and {second}"
        );
        let message = message(refused).await;
        assert!(message.contains(reason), "{message}");
    }
}

#[tokio::test]
async fn log_mode_sends_a_mutation_outside_the_workspace_as_the_driver() {
    let proxy = proxy(
        workspaces(github_repository()),
        app_issuer("private"),
        &recording_github().await,
    );
    for second in ["OTHER", "GONE"] {
        let answer = sent(&proxy, Method::POST, "/graphql", &two_comments("A", second)).await;
        assert_eq!(answer["message"], "Bearer ghu_ada", "{second}");
    }
}

#[tokio::test]
async fn a_graphql_requests_query_string_is_not_forwarded() {
    let base = serve(Router::new().fallback(any(|uri: Uri| async move {
        axum::Json(serde_json::json!({ "message": uri.to_string() }))
    })))
    .await;
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let proxy = proxy(workspaces(github_repository()), issuer(&live), &base);

    let answer = sent(
        &proxy,
        Method::POST,
        "/graphql?query=x",
        r#"{"query":"{ viewer { login } }"}"#,
    )
    .await;

    assert_eq!(answer["message"], "/graphql");
}

// `Passed::allowed` is `false` here: `enforce` refuses a release outright.
#[tokio::test]
async fn a_write_only_log_mode_lets_through_goes_as_the_driver_not_the_app() {
    let base = recording_github().await;
    let proxy = proxy_under(
        ProxyPolicyMode::Log,
        None,
        workspaces(github_repository()),
        app_issuer("private"),
        &base,
    );

    let rest = sent(
        &proxy,
        Method::POST,
        "/repos/owner/repo/releases",
        r#"{"tag_name":"v1"}"#,
    )
    .await;
    assert_eq!(rest["message"], "Bearer ghu_ada");

    let merge = serde_json::json!({
        "query": "mutation($input: MergePullRequestInput!) { mergePullRequest(input: $input) { clientMutationId } }",
        "variables": { "input": { "pullRequestId": "PR_kw" } }
    })
    .to_string();
    let graphql = sent(&proxy, Method::POST, "/graphql", &merge).await;
    assert_eq!(graphql["message"], "Bearer ghu_ada");
}

/// Whether GitHub also reads a review's `event` from the query is not known,
/// so the rules, which read the body alone, refuse one.
#[tokio::test]
async fn a_review_with_a_query_string_is_refused() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    for path in [
        "/repos/owner/repo/pulls/1/reviews",
        "/repos/owner/repo/pulls/1/reviews/3/events",
    ] {
        let body = r#"{"body":"x"}"#;
        let queried = format!("{path}?event=APPROVE");
        let response = send(&proxy, Method::POST, &queried, body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(message(response).await.contains("query string"));
        let response = send(&proxy, Method::POST, path, body).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

/// An App installation lacking a permission the driver's own token has: the
/// write still lands, as the driver.
#[tokio::test]
async fn a_write_github_refuses_the_app_is_resent_as_the_driver() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    let assigned = sent(
        &proxy,
        Method::POST,
        "/repos/owner/repo/issues/1/assignees",
        r#"{"assignees":["ada"]}"#,
    )
    .await;
    assert_eq!(assigned["message"], "Bearer ghu_ada");
    assert_eq!(
        assigned["sent"],
        serde_json::json!({ "assignees": ["ada"] })
    );

    let label = serde_json::json!({
        "query": "mutation($input: AddLabelsToLabelableInput!) { addLabelsToLabelable(input: $input) { clientMutationId } }",
        "variables": { "input": { "labelableId": "PR_kw", "labelIds": ["L_1"] } }
    })
    .to_string();
    assert_eq!(
        sent(&proxy, Method::POST, "/graphql", &label).await["message"],
        "Bearer ghu_ada"
    );
}

/// Every pull request a driver signed in through the App opened showed the
/// App as its author: it is opened with the driver's own token first.
#[tokio::test]
async fn an_app_signed_drivers_pull_request_is_opened_as_the_driver() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    let rest = sent(
        &proxy,
        Method::POST,
        "/repos/owner/repo/pulls",
        r#"{"title":"t","head":"h","base":"main","body":"hi"}"#,
    )
    .await;
    assert_eq!(rest["message"], "Bearer ghu_ada");
    assert_eq!(
        rest["sent"]["body"], "hi",
        "GitHub already shows the driver as its author"
    );

    let mutation = serde_json::json!({
        "query": "mutation($input: CreatePullRequestInput!) { createPullRequest(input: $input) { clientMutationId } }",
        "variables": { "input": { "repositoryId": "R_kw", "headRefName": "h", "baseRefName": "main", "title": "t", "body": "hi" } }
    })
    .to_string();
    let graphql = sent(&proxy, Method::POST, "/graphql", &mutation).await;
    assert_eq!(graphql["message"], "Bearer ghu_ada");
}

#[tokio::test]
async fn a_pull_request_github_refuses_the_driver_is_opened_as_the_app() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    let opened = sent(
        &proxy,
        Method::POST,
        "/repos/owner/locked/pulls",
        r#"{"title":"t","head":"h","base":"main","body":"hi"}"#,
    )
    .await;
    assert_eq!(opened["message"], "Bearer ghs_app_locked");
    assert_eq!(
        opened["sent"]["body"],
        "hi\n\nDriven by [@ada](https://github.com/ada)"
    );
}

#[tokio::test]
async fn a_rate_limited_app_write_is_answered_not_resent() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    let response = send(
        &proxy,
        Method::POST,
        "/repos/owner/repo/statuses/rate-limited",
        "{}",
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(message(response).await, "API rate limit exceeded");
}

#[tokio::test]
async fn a_write_naming_no_repository_goes_as_the_driver() {
    let base = recording_github().await;
    let proxy = proxy(
        workspaces(github_repository()),
        app_issuer("private"),
        &base,
    );

    let gist = sent(&proxy, Method::POST, "/gists", r#"{"files":{}}"#).await;
    assert_eq!(gist["message"], "Bearer ghu_ada");
}

#[tokio::test]
async fn a_driver_below_write_access_is_told_rather_than_posting_as_themselves() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    let response = send(
        &proxy,
        Method::POST,
        "/repos/owner/private/issues/1/comments",
        r#"{"body":"hi"}"#,
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(message(response).await, "ada needs write access");
}

/// A bot run-as with no App sign-in: GitHub shows the bot as the author, so
/// the text names the driver it works for.
#[tokio::test]
async fn a_bot_run_as_comment_credits_the_driver_it_works_for() {
    let base = recording_github().await;
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens
        .expect_token()
        .returning(|_, _| Ok("ghs_bot".to_string()));
    tokens
        .expect_github_app_write()
        .returning(|_, _, _| Ok(None));
    tokens
        .expect_credited_github_login()
        .withf(|attribution| attribution.driver.as_deref() == Some("driver"))
        .returning(|_| Ok(Some(("driver".to_string(), "ada".to_string()))));
    let proxy = proxy(workspaces(github_repository()), Arc::new(tokens), &base);
    let scope = SandboxScope {
        run_as: Some("bot".to_string()),
        user: "driver".to_string(),
        attribution: Attribution {
            driver: Some("driver".to_string()),
            ..Attribution::default()
        },
        ..scope()
    };

    let response = forward(
        &proxy,
        &scope,
        GitHubUpstream::Api,
        Method::POST,
        "/repos/owner/repo/issues/1/comments",
        &HeaderMap::new(),
        Body::from(r#"{"body":"hi"}"#),
    )
    .await;
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(sent["message"], "Bearer ghs_bot");
    assert_eq!(
        sent["sent"]["body"],
        "hi\n\nDriven by [@ada](https://github.com/ada)"
    );
}

/// soaplabs/t3code#282 from 2026-11-12: `gh pr merge` in a sandbox merged it
/// with the driver's token, so GitHub showed the driver as merging it.
#[tokio::test]
async fn an_app_signed_drivers_merge_is_sent_as_the_app_uncredited() {
    let base = recording_github().await;
    let proxy = app_proxy(&base);

    let merge = serde_json::json!({
        "query": "mutation($input: MergePullRequestInput!) { mergePullRequest(input: $input) { clientMutationId } }",
        "variables": { "input": { "pullRequestId": "PR_kw", "mergeMethod": "MERGE" } }
    })
    .to_string();
    let graphql = sent(&proxy, Method::POST, "/graphql", &merge).await;
    assert_eq!(graphql["message"], "Bearer ghs_app_sibling");
    assert!(
        graphql["sent"]["variables"]["input"].get("body").is_none(),
        "a merge's body would replace the merge commit message GitHub writes"
    );

    let rest = sent(
        &proxy,
        Method::PUT,
        "/repos/owner/repo/pulls/282/merge",
        r#"{"merge_method":"merge"}"#,
    )
    .await;
    assert_eq!(rest["message"], "Bearer ghs_app_repo");
    assert_eq!(rest["sent"], serde_json::json!({ "merge_method": "merge" }));
}

#[tokio::test]
async fn a_write_answer_that_breaks_off_is_handed_on_rather_than_replaced() {
    let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from_static(b"{\"id\":")),
        Err(std::io::Error::other("reset")),
    ];
    let Answer::Partial(body) = read_answer(Body::from_stream(futures::stream::iter(chunks))).await
    else {
        panic!("a broken answer is not whole");
    };
    let mut stream = body.into_data_stream();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        Bytes::from_static(b"{\"id\":")
    );
    assert!(stream.next().await.unwrap().is_err());
}

#[tokio::test]
async fn a_whole_write_answer_is_read() {
    let Answer::Whole(bytes) = read_answer(Body::from("{\"id\":42}")).await else {
        panic!("a small answer is read whole");
    };
    assert_eq!(bytes, Bytes::from_static(b"{\"id\":42}"));
}

/// An issuer for a task whose primary repository is on Forgejo: the identity
/// has a token for `sibling` alone, and the App can look nodes up.
fn forgejo_primary_issuer() -> Arc<dyn GitHostTokenIssuer> {
    let mut tokens = MockGitHostTokenIssuer::new();
    tokens
        .expect_token()
        .returning(|actor, account| match account {
            SourceControlAccount::Github {
                repository: Some(repository),
                ..
            } if repository == "sibling" => Ok("ghu_sibling".to_string()),
            _ => Err(GitHostTokenError::NoCredential {
                actor: actor.clone(),
                provider: SourceControlProviderKind::Github,
                host: None,
            }),
        });
    tokens
        .expect_github_app_lookup_tokens()
        .returning(|| vec!["ghs_lookup".to_string()]);
    tokens
        .expect_github_app_write()
        .returning(|_, _, _| Ok(None));
    tokens
        .expect_credited_github_login()
        .returning(|_| Ok(None));
    Arc::new(tokens)
}

fn forgejo_repository() -> Repository {
    repository(
        SourceControlProviderKind::Forgejo,
        SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            "git.example.com",
            "owner",
            "config",
        ),
    )
}

/// Auto-merge from a task whose primary repository is on Forgejo, 2026-12: the
/// mutation names only the pull request's node, which the App reads, and the
/// write goes as the identity's token for that repository.
#[tokio::test]
async fn a_node_mutation_resolves_through_the_app_when_the_primary_has_no_token() {
    let proxy = proxy(
        workspaces(forgejo_repository()),
        forgejo_primary_issuer(),
        &recording_github().await,
    );
    let whole_input = serde_json::json!({
        "query": "mutation($input: EnablePullRequestAutoMergeInput!) { \
            enablePullRequestAutoMerge(input: $input) { clientMutationId } }",
        "variables": { "input": { "pullRequestId": "PR_kw", "mergeMethod": "SQUASH" } }
    });
    let own_variable = serde_json::json!({
        "query": "mutation($id: ID!) { enablePullRequestAutoMerge( \
            input: {pullRequestId: $id, mergeMethod: SQUASH}) { clientMutationId } }",
        "variables": { "id": "PR_kw" }
    });
    let literal = serde_json::json!({
        "query": "mutation { enablePullRequestAutoMerge( \
            input: {pullRequestId: \"PR_kw\"}) { clientMutationId } }"
    });

    for mutation in [whole_input, own_variable, literal] {
        let response = send(&proxy, Method::POST, "/graphql", &mutation.to_string()).await;

        assert_eq!(response.status(), StatusCode::OK, "{mutation}");
        assert_eq!(
            message(response).await,
            "Bearer ghu_sibling",
            "the App only reads the node; the write is the identity's"
        );
    }
}

/// `gh pr merge --disable-auto`, 2026-12: it names the pull request as `$prID`
/// inside a literal `input`, and was sent with the primary repository's token,
/// for which GitHub answers "Could not resolve to a node".
#[tokio::test]
async fn disabling_auto_merge_is_sent_for_the_pull_requests_own_repository() {
    let proxy = app_proxy(&recording_github().await);
    let disable = serde_json::json!({
        "query": "mutation PullRequestAutoMergeDisable($prID:ID!){\
            disablePullRequestAutoMerge(input: {pullRequestId: $prID}){clientMutationId}}",
        "variables": { "prID": "PR_kw" }
    })
    .to_string();

    let answer = sent(&proxy, Method::POST, "/graphql", &disable).await;

    assert_eq!(answer["message"], "Bearer ghs_app_sibling");
}

/// `gh pr merge` from a Forgejo-primary task, 2026-12-18: it reads GitHub's
/// schema, naming no repository, before anything else, and that was refused.
#[tokio::test]
async fn a_schema_read_without_a_github_identity_is_sent_as_the_app() {
    let proxy = proxy(
        workspaces(forgejo_repository()),
        forgejo_primary_issuer(),
        &recording_github().await,
    );
    let schema = r#"{"query":"query PullRequest_fields2{WorkflowRun: __type(name: \"WorkflowRun\"){fields(includeDeprecated: true){name}}}"}"#;
    let viewer = r#"{"query":"{ __typename viewer { login } }"}"#;

    let read = send(&proxy, Method::POST, "/graphql", schema).await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(message(read).await, "Bearer ghs_lookup");

    let read = send(&proxy, Method::POST, "/graphql", viewer).await;
    assert_eq!(
        read.status(),
        StatusCode::FORBIDDEN,
        "no role caps the App's token, so it reads no data"
    );
}

#[tokio::test]
async fn a_schema_read_that_does_not_reach_github_is_an_upstream_failure() {
    let proxy = proxy(
        workspaces(forgejo_repository()),
        forgejo_primary_issuer(),
        "http://127.0.0.1:1",
    );

    let read = send(
        &proxy,
        Method::POST,
        "/graphql",
        r#"{"query":"{ __typename }"}"#,
    )
    .await;

    assert_eq!(read.status(), StatusCode::BAD_GATEWAY);
}

/// The error bursts from 2026-12-11/12: GitHub answered a slow GraphQL query
/// 502 after its own ten-second limit, and request tracing logged GitHub's
/// failure as this backend's.
#[tokio::test]
async fn a_graphql_5xx_from_github_is_relayed_as_the_upstreams_failure() {
    let base = serve(Router::new().route(
        "/graphql",
        any(|| async {
            (
                StatusCode::BAD_GATEWAY,
                axum::Json(serde_json::json!({ "message": "timed out" })),
            )
        }),
    ))
    .await;
    let live: LiveToken = Arc::new(Mutex::new("ghs_first".to_string()));
    let proxy = proxy(workspaces(github_repository()), issuer(&live), &base);

    let response = send(
        &proxy,
        Method::POST,
        "/graphql",
        r#"{"query":"{ viewer { login } }"}"#,
    )
    .await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        response
            .extensions()
            .get::<moatless_types::http::RelayedUpstreamFailure>()
            .is_some()
    );
}

/// The review from 2026-12: GitHub answered the APPROVE with a 500 and an
/// empty JSON body, which `gh api` reported only as "unexpected end of JSON
/// input".
#[tokio::test]
async fn an_empty_github_error_gets_a_message_naming_github() {
    let base = serve(Router::new().fallback(any(|| async {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            [
                ("content-type", "application/json; charset=utf-8"),
                ("x-github-request-id", "C0DE:42"),
            ],
        )
    })))
    .await;
    let proxy = proxy(
        workspaces(github_repository()),
        app_issuer("private"),
        &base,
    );

    let response = send(
        &proxy,
        Method::POST,
        "/repos/owner/repo/pulls/7/reviews",
        r#"{"event":"APPROVE"}"#,
    )
    .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let message = message(response).await;
    assert!(message.starts_with("GitHub answered 500"), "{message}");
    assert!(message.contains("x-github-request-id C0DE:42"), "{message}");
    assert!(
        message.contains("check for it before resending"),
        "{message}"
    );
}

#[tokio::test]
async fn a_github_error_with_a_body_is_relayed_unchanged() {
    let base = serve(Router::new().fallback(any(|| async {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(serde_json::json!({ "message": "Validation Failed" })),
        )
    })))
    .await;
    let proxy = proxy(
        workspaces(github_repository()),
        app_issuer("private"),
        &base,
    );

    let response = send(&proxy, Method::POST, "/repos/owner/repo/pulls", "{}").await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(message(response).await, "Validation Failed");
}
