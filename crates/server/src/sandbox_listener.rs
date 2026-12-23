//! The sandbox listener: the backend's HTTP surface on a port of its own
//! (`SANDBOX_API_PORT`), for a sandbox's task token alone. Its gate is the
//! outermost layer and refuses a request without a task token, one carrying any
//! other credential beside it, and one whose route [`moatless_identity::auth::sandbox_routes`] names no operation for or
//! names [`Operation::Credential`]. The main port refuses a task token the
//! same routes, for Docker and local sandboxes, which still call it.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use moatless_access::{DECISION_LOG, Operation};
use moatless_api_schemas::error::ErrorBody;
use moatless_identity::auth::sandbox_routes;
use tracing::{debug, warn};

use crate::proxy::caller::{CallerError, SandboxCallers};
use crate::proxy::forward::{basic_password, bearer_token};

/// `router` as the sandbox port serves it.
pub(crate) fn router(router: Router, callers: Arc<SandboxCallers>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(callers, gate))
}

/// `router` as the main port serves it: a task token there gets the
/// listener's route refusals, and every other caller passes.
pub(crate) fn main_port(router: Router, callers: Arc<SandboxCallers>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(
        callers,
        main_port_gate,
    ))
}

async fn gate(State(callers): State<Arc<SandboxCallers>>, req: Request, next: Next) -> Response {
    let sandbox_id = match sandbox_of(&callers, req.headers()).await {
        Ok(sandbox_id) => sandbox_id,
        Err(error) => return unverified(&error, req.uri().path()),
    };
    let Some(sandbox_id) = sandbox_id else {
        warn!(
            target: DECISION_LOG,
            gate = "listener",
            method = %req.method(),
            path = req.uri().path(),
            credential = presented(req.headers()),
            verdict = "refuse",
            enforced = true,
            "Task access decision: the sandbox listener takes only a task token"
        );
        return no_task_token();
    };
    if let Some(credential) = second_credential(req.headers()) {
        warn!(
            target: DECISION_LOG,
            gate = "listener",
            sandbox_id,
            method = %req.method(),
            path = req.uri().path(),
            credential,
            verdict = "refuse",
            enforced = true,
            "Task access decision: a request carries another credential beside its task token"
        );
        return ambiguous_credentials();
    }
    match refused_route(
        &sandbox_id,
        req.method(),
        req.uri().path(),
        req.uri().query(),
    ) {
        Some(refusal) => refusal,
        None => next.run(req).await,
    }
}

async fn main_port_gate(
    State(callers): State<Arc<SandboxCallers>>,
    req: Request,
    next: Next,
) -> Response {
    let sandbox_id = match sandbox_of(&callers, req.headers()).await {
        Ok(Some(sandbox_id)) => sandbox_id,
        Ok(None) => return next.run(req).await,
        Err(error) => return unverified(&error, req.uri().path()),
    };
    match refused_route(
        &sandbox_id,
        req.method(),
        req.uri().path(),
        req.uri().query(),
    ) {
        Some(refusal) => refusal,
        None => next.run(req).await,
    }
}

/// The answer when a token could not be checked for a task token. Not a
/// 401: git would run its credential helper again and fail, and the proxies
/// behind the gate answer a store outage as retryable. Not a pass either: a
/// task token would reach a route the table refuses it.
fn unverified(error: &CallerError, path: &str) -> Response {
    warn!(%error, path, "Sandbox listener: could not verify a task token");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorBody {
            error: "Could not verify the task token; retry".to_string(),
        }),
    )
        .into_response()
}

/// The refusal for `sandbox_id`'s task token on `method` `path`, or `None`
/// when the route table names an operation it may attempt. Only whether an
/// entry names the route is decided here, so no body, Member task or message
/// is fetched; the operation's verdict is the REST gate's.
fn refused_route(
    sandbox_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
) -> Option<Response> {
    let own = |task: &str| task == sandbox_id;
    let facts = sandbox_routes::Facts {
        query,
        body: None,
        message_task: None,
        own: &own,
    };
    let message = match sandbox_routes::operation(method, path, &facts) {
        None => "Task access decision: no operation names this route",
        // `moatless_access::decide` refuses it for every access.
        Some(Operation::Credential) => {
            "Task access decision: a sandbox never reaches a credential, a session or an identity"
        }
        Some(operation) => {
            debug!(target: DECISION_LOG, gate = "listener", sandbox_id, ?operation, "Sandbox listener request");
            return None;
        }
    };
    warn!(
        target: DECISION_LOG,
        gate = "listener",
        sandbox_id,
        method = %method,
        path,
        verdict = "refuse",
        enforced = true,
        "{message}"
    );
    Some(
        (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                error: "Not available to a sandbox token".to_string(),
            }),
        )
            .into_response(),
    )
}

/// A 401 whose challenge makes git ask its credential helper and retry: git's
/// first `info/refs` request carries no credential. A 404 here would end the
/// clone instead.
fn no_task_token() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"moatless\""),
        )],
        Json(ErrorBody {
            error: "The sandbox listener takes only a task token".to_string(),
        }),
    )
        .into_response()
}

/// The header of a credential in `headers` that differs from the others, or of
/// any cookie. One token repeated across headers is one credential: Claude's
/// `apiKeyHelper` sends its key as both `x-api-key` and a bearer token.
///
/// Every value counts, not only the first the auth middleware reads: which one
/// a later layer picks must not decide whose identity the request has.
fn second_credential(headers: &HeaderMap) -> Option<&'static str> {
    if headers.contains_key(header::COOKIE) {
        return Some("cookie");
    }
    let mut first: Option<Vec<u8>> = None;
    for name in ["x-user-token", "authorization", "x-api-key"] {
        for value in headers.get_all(name) {
            let one = HeaderMap::from_iter([(header::AUTHORIZATION, value.clone())]);
            let token = match name {
                "authorization" => bearer_token(&one)
                    .map(str::to_owned)
                    .or_else(|| basic_password(&one))
                    .map_or_else(|| value.as_bytes().to_vec(), String::into_bytes),
                _ => value.as_bytes().trim_ascii().to_vec(),
            };
            if token.is_empty() {
                continue;
            }
            match &first {
                Some(first) if *first != token => return Some(name),
                Some(_) => {}
                None => first = Some(token),
            }
        }
    }
    None
}

/// A 400 without a challenge: a 401 would have git resend the same headers.
fn ambiguous_credentials() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorBody {
            error: "Send the task token as the only credential".to_string(),
        }),
    )
        .into_response()
}

/// The Sandbox whose current task token `headers` carry, wherever a sandbox
/// client puts it: `X-User-Token`, a bearer token, `x-api-key` or a Basic
/// password. An error only when no candidate verified and a store read failed.
async fn sandbox_of(
    callers: &SandboxCallers,
    headers: &HeaderMap,
) -> Result<Option<String>, CallerError> {
    let basic = basic_password(headers);
    let candidates = [
        headers.get("x-user-token").and_then(|v| v.to_str().ok()),
        bearer_token(headers),
        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
        basic.as_deref(),
    ];
    let mut outage = None;
    for token in candidates.into_iter().flatten() {
        match callers.sandbox_of(token).await {
            Ok(sandbox_id) => return Ok(Some(sandbox_id)),
            Err(error @ CallerError::Upstream(_)) => outage = Some(error),
            Err(_) => {}
        }
    }
    outage.map_or(Ok(None), Err)
}

/// The kind of credential `headers` present, never its value.
fn presented(headers: &HeaderMap) -> &'static str {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    match authorization {
        Some(value) if value.starts_with("Bearer ") => "bearer",
        Some(value) if value.starts_with("Basic ") => "basic",
        Some(_) => "authorization",
        None if headers.contains_key("x-user-token") => "x-user-token",
        None if headers.contains_key("x-api-key") => "x-api-key",
        None if headers.contains_key(header::COOKIE) => "cookie",
        None => "none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::{any, get};
    use moatless_core::sandbox_jwt::{
        StaticTokenGenerations, TokenGenerations, generate_user_auth_token,
    };
    use moatless_types::store::StoreError;
    use tower::ServiceExt;

    fn callers() -> Arc<SandboxCallers> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        Arc::new(SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(StaticTokenGenerations::one("sb-1", 0, "user-1")),
            Some("secret".into()),
        ))
    }

    fn token() -> String {
        generate_user_auth_token("user-1", "u", "sb-1", 0, &"secret".into(), 600).expect("token")
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, value.parse().unwrap());
        }
        headers
    }

    /// Every path answered `ok`, behind `serve`'s gate.
    fn app(serve: fn(Router, Arc<SandboxCallers>) -> Router) -> Router {
        serve(
            Router::new().route("/{*rest}", any(|| async { "ok" })),
            callers(),
        )
    }

    async fn status(app: &Router, method: Method, path: &str, token: Option<&str>) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header("x-user-token", token);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_task_token_is_found_wherever_a_sandbox_client_puts_it() {
        use base64::Engine as _;
        let callers = callers();
        let token = token();
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x:{token}"));
        for presented in [
            headers(&[("x-user-token", &token)]),
            headers(&[("authorization", &format!("Bearer {token}"))]),
            headers(&[("x-api-key", &token)]),
            headers(&[("authorization", &format!("Basic {basic}"))]),
        ] {
            assert_eq!(
                sandbox_of(&callers, &presented).await.unwrap().as_deref(),
                Some("sb-1")
            );
        }
        for other in [
            headers(&[("authorization", "Bearer mk_an_api_key")]),
            headers(&[("cookie", "session=abc")]),
            HeaderMap::new(),
        ] {
            assert_eq!(sandbox_of(&callers, &other).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn the_listener_challenges_a_request_without_a_task_token() {
        let app = app(router);
        for (method, path) in [
            (Method::GET, "/git/r1/info/refs?service=git-upload-pack"),
            (Method::HEAD, "/llm/anthropic/api/hello"),
            (Method::GET, "/metrics"),
        ] {
            let response = status(&app, method.clone(), path, None).await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
            assert_eq!(
                response.headers()[header::WWW_AUTHENTICATE],
                "Basic realm=\"moatless\""
            );
        }
        let api_key = app
            .clone()
            .oneshot(
                Request::get("/api/v1/tasks")
                    .header("authorization", "Bearer mk_an_api_key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_key.status(), StatusCode::UNAUTHORIZED);
    }

    // The auth middleware tries `Bearer mvk_` and the session cookie ahead of
    // the task token, so a second credential here authenticates as a person.
    #[tokio::test]
    async fn the_listener_refuses_a_second_credential_beside_a_task_token() {
        let app = app(router);
        let token = token();
        for (name, value, second, second_value) in [
            (
                "x-user-token",
                token.as_str(),
                "authorization",
                "Bearer mvk_an_api_key",
            ),
            ("x-api-key", token.as_str(), "cookie", "session=a-session"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::get("/api/v1/tasks")
                        .header(name, value)
                        .header(second, second_value)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_ne!(response.status(), StatusCode::OK, "{name} with {second}");
        }
    }

    #[test]
    fn only_a_differing_credential_counts_as_a_second_one() {
        use base64::Engine as _;
        let basic = base64::engine::general_purpose::STANDARD.encode("x:tok");
        let basic = format!("Basic {basic}");
        for one in [
            headers(&[("x-api-key", "tok"), ("authorization", "Bearer tok")]),
            headers(&[("x-user-token", "tok"), ("authorization", &basic)]),
            headers(&[("x-user-token", "tok"), ("x-api-key", "")]),
        ] {
            assert_eq!(second_credential(&one), None, "{one:?}");
        }
        let mut repeated = headers(&[("x-user-token", "tok")]);
        repeated.append("x-user-token", "other".parse().unwrap());
        for (two, name) in [
            (repeated, "x-user-token"),
            (
                headers(&[("x-user-token", "tok"), ("authorization", "Token tok")]),
                "authorization",
            ),
            (
                headers(&[("authorization", "Bearer tok"), ("x-api-key", "other")]),
                "x-api-key",
            ),
            (
                headers(&[("x-user-token", "tok"), ("cookie", "a=b")]),
                "cookie",
            ),
        ] {
            assert_eq!(second_credential(&two), Some(name), "{two:?}");
        }
    }

    struct Broken;
    #[async_trait::async_trait]
    impl TokenGenerations for Broken {
        async fn current(&self, _: &str) -> Result<Option<i64>, StoreError> {
            Err(StoreError::new("db down"))
        }
        async fn token_user(&self, _: &str) -> Result<Option<String>, StoreError> {
            Err(StoreError::new("db down"))
        }
    }

    /// On either port: the main port's other gates would not refuse a task
    /// token the route table refuses.
    #[tokio::test]
    async fn a_store_outage_is_retryable_rather_than_a_challenge_or_a_pass() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        let callers = Arc::new(SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(Broken),
            Some("secret".into()),
        ));
        let token = token();
        for serve in [router, main_port] {
            let app = serve(
                Router::new().route("/{*rest}", any(|| async { "ok" })),
                callers.clone(),
            );
            let response = status(&app, Method::POST, "/api/v1/auth/api-keys", Some(&token)).await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
        }
    }

    #[tokio::test]
    async fn the_listener_passes_a_task_token_on_a_listed_route() {
        let app = app(router);
        let token = token();
        for (method, path) in [
            (Method::GET, "/api/v1/auth/me"),
            (Method::POST, "/llm/anthropic/v1/messages"),
            (Method::GET, "/git/r1/info/refs?service=git-upload-pack"),
            (Method::GET, "/api/v1/settings/forgejo/instances"),
            // The handler decides it: see `bot_credentials::sandbox_granted`.
            (
                Method::PUT,
                "/api/v1/admin/users/u1/provider-tokens/forgejo",
            ),
        ] {
            let response = status(&app, method.clone(), path, Some(&token)).await;
            assert_eq!(response.status(), StatusCode::OK, "{method} {path}");
        }
    }

    /// The routes a sandbox token was refused before the route table decided.
    const CREDENTIAL_ROUTES: &[(Method, &str)] = &[
        (Method::POST, "/api/v1/auth/api-keys"),
        (Method::GET, "/api/v1/auth/api-keys"),
        (Method::POST, "/api/v1/auth/token/session"),
        (Method::POST, "/api/v1/auth/pairing-codes"),
        (Method::POST, "/api/v1/auth/logout-all"),
        (Method::PUT, "/api/v1/auth/password"),
        (Method::PUT, "/api/v1/settings/github/pat"),
        (Method::POST, "/api/v1/settings/forgejo/instances"),
        (Method::PUT, "/api/v1/settings/forgejo/pat"),
        (Method::DELETE, "/api/v1/settings/forgejo/pat"),
        (Method::POST, "/api/v1/settings/codex/login"),
        (Method::GET, "/api/v1/workspaces/w1/credentials"),
        (Method::PUT, "/api/v1/workspaces/w1/credentials/k"),
        (
            Method::PUT,
            "/api/v1/admin/settings/apps/slack/signingSecret",
        ),
        (Method::POST, "/api/v1/admin/settings/codex/config"),
        (Method::PUT, "/api/v1/users/alice/password"),
        (Method::POST, "/api/auth/websocket-ticket"),
        (Method::GET, "/ws"),
        (Method::GET, "/api/preview-stream/ws"),
    ];

    #[tokio::test]
    async fn neither_port_lets_a_task_token_reach_a_credential_or_an_unlisted_route() {
        let token = token();
        for app in [app(router), app(main_port)] {
            for (method, path) in CREDENTIAL_ROUTES
                .iter()
                .chain(&[(Method::GET, "/openapi.json"), (Method::GET, "/metrics")])
            {
                let response = status(&app, method.clone(), path, Some(&token)).await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
            }
        }
    }

    #[tokio::test]
    async fn the_main_port_passes_every_caller_without_a_task_token() {
        let app = app(main_port);
        let response = status(&app, Method::POST, "/api/v1/auth/api-keys", None).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A smart-HTTP advertisement of one ref, `HEAD`, for a caller who
    /// presents the task token as its Basic password.
    async fn info_refs(headers: HeaderMap) -> Response {
        if basic_password(&headers).is_none() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        fn pkt(line: &str) -> String {
            format!("{:04x}{line}", line.len() + 4)
        }
        let body = format!(
            "{}0000{}0000",
            pkt("# service=git-upload-pack\n"),
            pkt(&format!("{} HEAD\0agent=test\n", "a".repeat(40)))
        );
        (
            [(
                header::CONTENT_TYPE,
                "application/x-git-upload-pack-advertisement",
            )],
            body,
        )
            .into_response()
    }

    // `git` blocks this test's thread, so the server needs a worker of its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn git_retries_with_its_credential_helper_after_the_challenge() {
        let app = router(
            Router::new().route("/git/{repository_id}/info/refs", get(info_refs)),
            callers(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let helper = format!(
            "!f() {{ echo username=x-access-token; echo password={}; }}; f",
            token()
        );
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new("git")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", std::env::temp_dir())
                .args(["-c", "credential.helper=", "-c"])
                .arg(format!("credential.helper={helper}"))
                .args(["-c", "protocol.version=0", "ls-remote"])
                .arg(format!("http://{addr}/git/r1"))
                .output()
                .expect("run git")
        })
        .await
        .unwrap();

        assert!(
            output.status.success(),
            "ls-remote failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{}\tHEAD\n", "a".repeat(40))
        );
    }

    #[test]
    fn the_log_names_the_kind_of_credential_never_its_value() {
        assert_eq!(
            presented(&headers(&[("authorization", "Bearer x")])),
            "bearer"
        );
        assert_eq!(presented(&headers(&[("cookie", "a=b")])), "cookie");
        assert_eq!(presented(&HeaderMap::new()), "none");
    }
}
