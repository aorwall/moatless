//! The sandbox listener: the backend's HTTP surface on a port of its own
//! (`SANDBOX_API_PORT`), for a sandbox's task token alone. Its gate is the
//! outermost layer, and it names each request's [`Operation`] from
//! [`moatless_identity::auth::sandbox_routes`].
//!
//! Log-only for one release: the gate writes what it would refuse to the
//! decision log and passes every request on.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use moatless_access::{DECISION_LOG, Operation};
use moatless_core::http_auth::UserTokenVerifier;
use moatless_identity::auth::sandbox_routes;
use tracing::{debug, info, warn};

use crate::proxy::caller::SandboxCallers;
use crate::proxy::forward::{basic_password, bearer_token};

/// `router` as the sandbox port serves it.
pub(crate) fn router(router: Router, callers: Arc<SandboxCallers>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(callers, gate))
}

/// `router` as the main port serves it once a sandbox listener is bound: a
/// task token there is logged, since a pod should reach only the sandbox port.
pub(crate) fn main_port(router: Router, callers: Arc<SandboxCallers>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(callers, watch))
}

async fn gate(State(callers): State<Arc<SandboxCallers>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    match sandbox_of(&callers, req.headers()).await {
        None => warn!(
            target: DECISION_LOG,
            gate = "listener",
            method = %req.method(),
            path,
            credential = presented(req.headers()),
            verdict = "refuse",
            enforced = false,
            "Task access decision: the sandbox listener takes only a task token"
        ),
        Some(sandbox_id) => {
            // Only whether an entry names the route is logged here, so no
            // body, Member task or message is fetched.
            let own = |task: &str| task == sandbox_id;
            let facts = sandbox_routes::Facts {
                query: req.uri().query(),
                body: None,
                message_task: None,
                own: &own,
            };
            let operation: Option<Operation> =
                sandbox_routes::operation(req.method(), path, &facts);
            match operation {
                None => warn!(
                    target: DECISION_LOG,
                    gate = "listener",
                    sandbox_id,
                    method = %req.method(),
                    path,
                    verdict = "refuse",
                    enforced = false,
                    "Task access decision: no operation names this route"
                ),
                Some(operation) => debug!(
                    target: DECISION_LOG,
                    gate = "listener",
                    sandbox_id,
                    ?operation,
                    "Sandbox listener request"
                ),
            }
        }
    }
    next.run(req).await
}

async fn watch(State(callers): State<Arc<SandboxCallers>>, req: Request, next: Next) -> Response {
    if let Some(sandbox_id) = sandbox_of(&callers, req.headers()).await {
        info!(
            target: DECISION_LOG,
            gate = "listener",
            sandbox_id,
            method = %req.method(),
            path = req.uri().path(),
            verdict = "refuse",
            enforced = false,
            "Task access decision: a task token reached the main port"
        );
    }
    next.run(req).await
}

/// The Sandbox whose current task token `headers` carry, wherever a sandbox
/// client puts it: `X-User-Token`, a bearer token, `x-api-key` or a Basic
/// password.
async fn sandbox_of(callers: &SandboxCallers, headers: &HeaderMap) -> Option<String> {
    let basic = basic_password(headers);
    let candidates = [
        headers.get("x-user-token").and_then(|v| v.to_str().ok()),
        bearer_token(headers),
        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
        basic.as_deref(),
    ];
    for token in candidates.into_iter().flatten() {
        if let Ok(verified) = callers.verify_user_token(token).await {
            return Some(verified.sandbox_id);
        }
    }
    None
}

/// The kind of credential `headers` present, never its value.
fn presented(headers: &HeaderMap) -> &'static str {
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    match authorization {
        Some(value) if value.starts_with("Bearer ") => "bearer",
        Some(value) if value.starts_with("Basic ") => "basic",
        Some(_) => "authorization",
        None if headers.contains_key("x-user-token") => "x-user-token",
        None if headers.contains_key("x-api-key") => "x-api-key",
        None if headers.contains_key(axum::http::header::COOKIE) => "cookie",
        None => "none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use moatless_core::sandbox_jwt::{StaticTokenGenerations, generate_user_auth_token};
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

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, value.parse().unwrap());
        }
        headers
    }

    #[tokio::test]
    async fn a_task_token_is_found_wherever_a_sandbox_client_puts_it() {
        use base64::Engine as _;
        let callers = callers();
        let token = generate_user_auth_token("user-1", "u", "sb-1", 0, &"secret".into(), 600)
            .expect("token");
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x:{token}"));
        for presented in [
            headers(&[("x-user-token", &token)]),
            headers(&[("authorization", &format!("Bearer {token}"))]),
            headers(&[("x-api-key", &token)]),
            headers(&[("authorization", &format!("Basic {basic}"))]),
        ] {
            assert_eq!(
                sandbox_of(&callers, &presented).await.as_deref(),
                Some("sb-1")
            );
        }
        for other in [
            headers(&[("authorization", "Bearer mk_an_api_key")]),
            headers(&[("cookie", "session=abc")]),
            HeaderMap::new(),
        ] {
            assert_eq!(sandbox_of(&callers, &other).await, None);
        }
    }

    #[tokio::test]
    async fn the_gate_refuses_nothing_while_it_only_logs() {
        let app = router(
            Router::new().route("/metrics", get(|| async { "ok" })),
            callers(),
        );
        let response = app
            .oneshot(
                Request::get("/metrics")
                    .header("authorization", "Bearer mk_an_api_key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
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
