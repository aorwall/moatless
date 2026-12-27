//! Application-level auth middleware.
//!
//! Validates opaque auth-session cookies and API keys directly, independent of
//! any ingress-layer `ForwardAuth`. Strips inbound `X-User-*` headers to
//! prevent spoofing, then injects validated headers for downstream extractors.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use moatless_types::ui_rpc::{UiRpcAuthIdentity, UiRpcAuthMethod, UserRole};
use tracing::{debug, warn};
use uuid::Uuid;

use super::api_key::validate_key_cached;
use super::api_keys_dao::ApiKeyDao;
use super::cache::AuthCache;
use super::cookie::{CSRF_COOKIE_NAME, get_all_cookie_values, get_cookie_value};
use super::jwt;
use super::sessions as session;
use super::sessions::SessionDao;
use super::users_dao::UserDao;
use moatless_access::{DECISION_LOG, Operation, Place, Target, TaskClass};
use moatless_api_schemas::error::ErrorBody;
use moatless_core::config::Config;
use moatless_core::decision_log::Decision;
use moatless_core::http_auth::{SandboxAccessReader, UserTokenVerifier};
use moatless_types::access_control::Clearance;
use moatless_types::auth::{AuthIdentity, AuthMethod};

/// The `authenticated_via` of a session exchanged for a sandbox token, which
/// would carry the driver past the sandbox listener's route refusals, which
/// see only a task token. Such a session is refused until it expires.
const SANDBOX_TOKEN_SESSION_PROVIDER: &str = "sandbox-token";

/// The routes that accept a ticket in their query string: UI-RPC's socket, and
/// the stream of an agent's browser (`moatless_t3code`'s `browser::stream_handlers`).
const WEBSOCKET_PATHS: [&str; 2] = ["/ws", "/api/preview-stream/ws"];

/// The query parameter a WebSocket ticket arrives in. Named by T3 Code's
/// client, which is the only thing that sends one.
const WEBSOCKET_TICKET_PARAM: &str = "wsTicket";

/// Shared state for the auth middleware layer.
#[derive(Clone)]
pub struct AuthMiddlewareState {
    pub(crate) api_keys: Arc<dyn ApiKeyDao>,
    pub(crate) users: Arc<dyn UserDao>,
    pub(crate) access: Arc<super::access::UserAccess>,
    pub(super) sessions: Arc<dyn SessionDao>,
    pub token_verifier: Arc<dyn UserTokenVerifier>,
    /// `None` decides nothing, as in a host with no Sandbox profiles.
    pub sandbox_access: Option<Arc<dyn SandboxAccessReader>>,
    /// `None` leaves every Sandbox caller's clearance unread, as in a host with
    /// no tasks.
    pub sandbox_clearance: Option<Arc<dyn SandboxAccessReader>>,
    pub cache: AuthCache,
    pub config: Arc<Config>,
}

async fn user_and_access(
    state: &AuthMiddlewareState,
    user_id: &Uuid,
) -> Result<Option<(super::users::User, super::declared::Access)>, sqlx::Error> {
    let Some(user) = state.users.get_user(user_id).await? else {
        return Ok(None);
    };
    Ok(Some((user, state.access.of(user_id).await?)))
}

/// Paths exempt from auth middleware validation.
fn is_exempt(path: &str) -> bool {
    // Login/bootstrap routes carry their own one-time credential. Authenticated
    // auth-management routes intentionally remain behind this middleware.
    if matches!(
        path,
        "/api/v1/auth/mode"
            | "/api/v1/auth/password/login"
            | "/api/v1/auth/login"
            | "/api/v1/auth/cli/login"
            | "/api/v1/auth/github-app"
            | "/api/v1/auth/github-app/callback"
            | "/api/v1/auth/auth0"
            | "/api/v1/auth/auth0/callback"
            | "/api/v1/auth/linear/install"
            | "/api/v1/auth/linear/callback"
    ) || (path.starts_with("/api/v1/auth/oidc/")
        && (path.ends_with("/start") || path.ends_with("/callback")))
    {
        return true;
    }

    // NOTE: `/api/sandbox/*` is intentionally NOT exempt. These endpoints run
    // through this middleware (session cookie or API key) so that (a) spoofable
    // `X-User-*` headers are stripped and (b) an `AuthIdentity` is injected for
    // the per-task authorization the sandbox handlers enforce. Every real
    // caller (frontend, CLI) already carries a session cookie or API key.

    // Webhook, slash-command and interactivity endpoints use adapter-specific
    // verification (HMAC, secret token, etc.). Match
    // /api/v1/adapters/{adapter}/webhook, …/slash and …/interactions.
    if let Some(rest) = path.strip_prefix("/api/v1/adapters/") {
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= 2 && matches!(segments[1], "webhook" | "slash" | "interactions") {
            return true;
        }
        // A per-instance webhook, `/adapters/forgejo/{host}/webhook`, signed
        // with that host's connection secret.
        if let ["forgejo", _host, "webhook"] = segments.as_slice() {
            return true;
        }
    }

    // Legacy webhook callback aliases. These are the only `/channels/*` routes.
    if let Some(rest) = path.strip_prefix("/api/v1/channels/") {
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= 2 && segments[1] == "webhook" {
            return true;
        }
    }

    // A T3 chat attachment upload. Not public: the path segment is a
    // short-lived signed token naming the viewer and attachment it may
    // write, verified before any read (`moatless_t3code::attachments`).
    // CSRF-exempt: uploads use bare `xhr.send(file)`, no CSRF header;
    // falling back to the cookie would be the CSRF. 404s when unmounted.
    if path.starts_with("/api/attachments/upload/") {
        return true;
    }

    // An Artifact page's record routes and record socket. Not public: the
    // path segment is a page token naming the reader and Artifact, verified
    // before any read (`moatless_tasks::artifact::page_token`). The page runs
    // in an opaque origin and sends no cookie, so the token is its only
    // credential.
    if path.starts_with("/api/artifact-data/") {
        return true;
    }

    // The git smart-HTTP proxy. Not public: git speaks HTTP Basic and nothing
    // else, so the route reads the task token out of the Basic password itself
    // and resolves the acting identity from the sandbox it names. Exempt
    // because this middleware would reject a Basic header it cannot parse
    // before the route ever sees it.
    if path.starts_with("/git/") {
        return true;
    }

    // The GitHub API proxy. Not public: the route verifies the pod's task
    // token from its Bearer header itself, because the GitHub token it resolves
    // belongs to the sandbox that token names, which the `AuthIdentity` this
    // middleware attaches does not carry.
    if path.starts_with("/github/") {
        return true;
    }

    // The Forgejo API proxy. Not public: the route verifies the pod's task
    // token from its Bearer header itself, as the GitHub proxy does.
    if path.starts_with("/forgejo/") {
        return true;
    }

    // The model gateway. Not public: the route verifies the pod's task token
    // from its `x-api-key` or Bearer header itself, and resolves the model
    // credential from the sandbox that token names.
    if path.starts_with("/llm/") {
        return true;
    }

    matches!(
        path,
        "/.well-known/t3/environment"
            // Bootstrap, not public: the pairing code in the body is the
            // credential, and a caller that had another one would not be here.
            // Mounted only when the T3 compatibility routes are (see
            // `moatless_t3code::router_if_enabled`); a 404 otherwise.
            | "/oauth/token"
            | "/api/v1/feature-flags"
            | "/api/v1/adapters"
            | "/health"
            | "/healthz"
            | "/ready"
            | "/openapi.json"
    )
}

/// Strip all inbound `X-User-*`, `X-Group-Id`, and `X-Team-Ids` headers to
/// prevent spoofing.
fn strip_user_headers(req: &mut Request<Body>) {
    let headers = req.headers_mut();
    headers.remove("x-user-id");
    headers.remove("x-user-login");
    headers.remove("x-user-role");
    headers.remove("x-user-provider");
    headers.remove("x-group-id");
    headers.remove("x-team-ids");
}

/// The clearance of the Sandbox `sandbox_id`, which every credential minted for
/// one takes, whatever route it came in by.
async fn sandbox_clearance(state: &AuthMiddlewareState, sandbox_id: &str) -> Clearance {
    match &state.sandbox_clearance {
        Some(reader) => moatless_core::clearance::read(reader.as_ref(), sandbox_id).await,
        None => moatless_core::clearance::unread(sandbox_id),
    }
}

fn insert_auth_extensions(
    req: &mut Request<Body>,
    identity: AuthIdentity,
    method: AuthMethod,
    clearance: Clearance,
) {
    let ui_rpc_role = match identity.role.as_str() {
        "admin" => UserRole::Admin,
        _ => UserRole::User,
    };
    req.extensions_mut().insert(UiRpcAuthIdentity {
        user_id: identity.user_id,
        login: identity.login.clone(),
        role: ui_rpc_role,
        provider: identity.provider.clone(),
        clearance: clearance.clone(),
    });
    req.extensions_mut().insert(clearance);
    req.extensions_mut().insert(match method {
        AuthMethod::SessionCookie if identity.provider == session::API_KEY_SESSION_PROVIDER => {
            UiRpcAuthMethod::ApiKeySession
        }
        AuthMethod::SessionCookie => UiRpcAuthMethod::SessionCookie,
        AuthMethod::ApiKey => UiRpcAuthMethod::ApiKey,
        AuthMethod::WebSocketTicket => UiRpcAuthMethod::WebSocketTicket,
        // A held bearer credential like the API key — never attached ambiently,
        // so the UI-RPC origin defence treats it the same way.
        AuthMethod::UserToken => UiRpcAuthMethod::ApiKey,
    });
    req.extensions_mut().insert(identity);
    req.extensions_mut().insert(method);
}

/// Axum middleware function that validates auth and injects user headers.
pub async fn auth_middleware(mut req: Request<Body>, next: Next) -> Response {
    let state = req.extensions().get::<AuthMiddlewareState>().cloned();

    let Some(state) = state else {
        // No middleware state — pass through (shouldn't happen in practice)
        return next.run(req).await;
    };

    let path = req.uri().path().to_string();

    if is_exempt(&path) {
        return next.run(req).await;
    }

    // Strip spoofable headers before any validation
    strip_user_headers(&mut req);

    // A WebSocket upgrade carries no headers a client can choose, so the
    // credential travels in the query string instead, as a ticket only —
    // nothing else is accepted here, and a ticket is accepted nowhere else.
    // A bad ticket is refused rather than falling through to the cookie, so
    // a client isn't silently authenticated a different way than it chose.
    if WEBSOCKET_PATHS.contains(&path.as_str())
        && let Some(ticket) = websocket_ticket(&req)
    {
        let Some(jwt_secret) = jwt::get_jwt_secret(&state.config) else {
            warn!(path = %path, "Auth middleware: no JWT secret configured");
            return unauthorized_response(&path, Credential::Invalid);
        };
        return match jwt::verify_ws_ticket_jwt(&ticket, jwt_secret) {
            Ok(claims) => {
                debug!(user_id = %claims.sub, path = %path, "Auth middleware: websocket ticket valid");
                tracing::Span::current().record("user_id", claims.sub.to_string().as_str());
                let role = claims.user_role();
                let clearance = match &claims.sandbox_id {
                    Some(sandbox_id) => sandbox_clearance(&state, sandbox_id).await,
                    None => Clearance::Unnarrowed,
                };
                insert_auth_extensions(
                    &mut req,
                    AuthIdentity {
                        user_id: claims.sub,
                        login: claims.login,
                        role,
                        provider: claims.provider,
                    },
                    AuthMethod::WebSocketTicket,
                    clearance,
                );
                next.run(req).await
            }
            Err(error) => {
                warn!(error = %error, path = %path, "Auth middleware: invalid websocket ticket");
                unauthorized_response(&path, Credential::Invalid)
            }
        };
    }

    if let Some(auth_header) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && auth_header.starts_with("Bearer mvk_")
    {
        let key = &auth_header[7..]; // strip "Bearer "
        match validate_key_cached(
            state.api_keys.clone(),
            state.users.as_ref(),
            &state.access,
            key,
            &state.cache,
        )
        .await
        {
            Ok(Some(payload)) => {
                let Ok(user_id) = payload.user_id.parse::<Uuid>() else {
                    warn!(path = %path, user_id = %payload.user_id, "Auth middleware: API key user_id is not a uuid");
                    return unauthorized_response(&path, Credential::Invalid);
                };
                debug!(user_id = %user_id, path = %path, "Auth middleware: API key valid");
                // Stamp user_id onto the surrounding request-trace span so
                // every downstream log line carries it.
                tracing::Span::current().record("user_id", user_id.to_string().as_str());
                insert_auth_extensions(
                    &mut req,
                    AuthIdentity {
                        user_id,
                        login: payload.user_login,
                        role: payload.role,
                        provider: payload.provider,
                    },
                    AuthMethod::ApiKey,
                    Clearance::Unnarrowed,
                );
                return next.run(req).await;
            }
            Ok(None) => {
                warn!(path = %path, "Auth middleware: invalid API key");
                return unauthorized_response(&path, Credential::Invalid);
            }
            Err(e) => {
                warn!(error = %e, path = %path, "Auth middleware: API key validation error");
                return unauthorized_response(&path, Credential::Invalid);
            }
        }
    }

    // The sandbox-issued X-User-Token JWT is a deliberately-held bearer
    // credential, so it's CSRF-exempt like the API key above (unlike the
    // cookie below): never attached ambiently by a browser. Tried ahead of
    // the cookie so a dual-credential request authenticates as the agent.
    // An invalid token falls through to the rest rather than failing outright.
    if let Some(token) = req
        .headers()
        .get("x-user-token")
        .and_then(|v| v.to_str().ok())
        && let Ok(verified) = state.token_verifier.verify_user_token(token).await
    {
        match verified.user_id.parse::<Uuid>() {
            Ok(user_id) => match user_and_access(&state, &user_id).await {
                Ok(Some((user, access))) if access.is_active() => {
                    debug!(user_id = %user_id, path = %path, "Auth middleware: user token valid");
                    tracing::Span::current().record("user_id", user_id.to_string().as_str());
                    if let Some(reader) = &state.sandbox_access {
                        let body = if super::sandbox_routes::lookups(req.method(), &path).body {
                            match buffered_body(&mut req).await {
                                Ok(body) => Some(body),
                                Err(status) => return status.into_response(),
                            }
                        } else {
                            None
                        };
                        let (access, _refused) = decide_sandbox_request(
                            reader.as_ref(),
                            &verified.sandbox_id,
                            SandboxRequest {
                                method: req.method(),
                                path: &path,
                                query: req.uri().query(),
                                body: body.as_deref(),
                            },
                        )
                        .await;
                        req.extensions_mut()
                            .insert(moatless_core::decision_log::SandboxCaller {
                                sandbox_id: verified.sandbox_id.clone(),
                                access: std::sync::Arc::new(access),
                            });
                    }
                    let clearance = sandbox_clearance(&state, &verified.sandbox_id).await;
                    insert_auth_extensions(
                        &mut req,
                        AuthIdentity {
                            user_id,
                            login: user.login,
                            role: access.role,
                            provider: "user-token".to_string(),
                        },
                        AuthMethod::UserToken,
                        clearance,
                    );
                    req.extensions_mut()
                        .insert(moatless_types::auth::TokenSandbox(verified.sandbox_id));
                    return next.run(req).await;
                }
                Ok(Some(_)) => {
                    warn!(user_id = %user_id, path = %path, "Auth middleware: user token names an account auth.users disables or does not list");
                }
                Ok(None) => {
                    warn!(user_id = %user_id, path = %path, "Auth middleware: user token names an unknown user");
                }
                Err(e) => {
                    warn!(error = %e, path = %path, "Auth middleware: user lookup failed for user token");
                }
            },
            Err(_) => {
                warn!(path = %path, "Auth middleware: user token user_id is not a uuid");
            }
        }
    }

    // Try opaque auth-session cookies. The database row is authoritative, so
    // revocation and account disablement take effect on the next request.
    let tokens = get_all_cookie_values(req.headers(), &state.config.auth.session_cookie_name);

    for token in &tokens {
        match session::validate_session(
            &state.access,
            state.sessions.as_ref(),
            token,
            state.config.auth.session_max_age_secs,
        )
        .await
        {
            Ok(Some(auth_session)) => {
                if auth_session.authenticated_via == SANDBOX_TOKEN_SESSION_PROVIDER {
                    warn!(path = %path, "Auth middleware: refused a session minted from a sandbox token");
                    continue;
                }
                if is_unsafe(req.method())
                    && !valid_csrf(req.headers(), &auth_session.csrf_token_hash, &state.config)
                {
                    warn!(path = %path, "Auth middleware: CSRF validation failed");
                    return forbidden_response("CSRF validation failed");
                }
                debug!(user_id = %auth_session.user_id, path = %path, "Auth middleware: auth session valid");
                // Stamp user_id onto the surrounding request-trace span so
                // every downstream log line carries it.
                tracing::Span::current()
                    .record("user_id", auth_session.user_id.to_string().as_str());
                insert_auth_extensions(
                    &mut req,
                    AuthIdentity {
                        user_id: auth_session.user_id,
                        login: auth_session.login,
                        role: auth_session.access.role,
                        provider: auth_session.authenticated_via,
                    },
                    AuthMethod::SessionCookie,
                    Clearance::Unnarrowed,
                );
                return next.run(req).await;
            }
            Ok(None) | Err(_) => continue,
        }
    }

    let presented = !tokens.is_empty()
        || req.headers().contains_key(header::AUTHORIZATION)
        || req.headers().contains_key("x-user-token");
    if tokens.is_empty() {
        debug!(path = %path, "Auth middleware: no credentials provided");
    } else {
        warn!(path = %path, count = tokens.len(), "Auth middleware: all session cookies invalid/expired");
    }
    unauthorized_response(
        &path,
        if presented {
            Credential::Invalid
        } else {
            Credential::Missing
        },
    )
}

/// The most a buffered body holds: axum's `Json` default, which the memory
/// handlers keep, so a larger body gets the 413 the handler would answer.
const BUFFERED_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// `req`'s body, read into memory and put back for the handler.
async fn buffered_body(req: &mut Request<Body>) -> Result<axum::body::Bytes, StatusCode> {
    let body = std::mem::take(req.body_mut());
    match axum::body::to_bytes(body, BUFFERED_BODY_LIMIT).await {
        Ok(bytes) => {
            *req.body_mut() = Body::from(bytes.clone());
            Ok(bytes)
        }
        Err(_) => Err(StatusCode::PAYLOAD_TOO_LARGE),
    }
}

/// The parts of a sandbox-token request the route table reads.
struct SandboxRequest<'a> {
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    /// Set for a route whose [`super::sandbox_routes::Lookups::body`] is true.
    body: Option<&'a [u8]>,
}

/// Writes the decision-log line for a sandbox-token request and returns
/// the access it was decided under and whether the lockdown would refuse it.
/// An access that could not be read is [`unresolved_access`], so a handler
/// never takes the token for a person's. The caller refuses nothing: the
/// sealed lockdown is log-only for one release.
async fn decide_sandbox_request(
    reader: &dyn SandboxAccessReader,
    sandbox_id: &str,
    req: SandboxRequest<'_>,
) -> (moatless_access::TaskAccess, bool) {
    let SandboxRequest {
        method,
        path,
        query,
        body,
    } = req;
    let access = match reader.access(sandbox_id).await {
        Ok(access) => access,
        Err(error) => {
            // A refusal, so it is in place when the lockdown enforces.
            warn!(
                target: DECISION_LOG,
                gate = "rest",
                sandbox_id,
                method = %method,
                path,
                verdict = "refuse",
                enforced = false,
                %error,
                "Task access decision: the sandbox's Task access could not be read"
            );
            return (unresolved_access(), true);
        }
    };
    let lookups = if access.is_sealed() {
        super::sandbox_routes::lookups(method, path)
    } else {
        // An open access is allowed every task and message operation, so
        // nothing fetched here could change its verdict.
        super::sandbox_routes::Lookups::default()
    };
    let message_task = match lookups.message {
        Some(message_id) => reader
            .message_task(message_id)
            .await
            .inspect_err(|error| warn!(%error, sandbox_id, path, "Auth middleware: could not read whose message a route answers"))
            .ok()
            .flatten(),
        None => None,
    };
    let members = member_tasks(reader, sandbox_id, [lookups.task, message_task.as_deref()]).await;
    let own = |task: &str| task == sandbox_id || members.iter().any(|member| member == task);
    // A block: `Facts` holds a `&dyn Fn`, which is not `Send`, so it must not
    // live across the drive target's await below.
    let named = {
        let facts = super::sandbox_routes::Facts {
            query,
            body,
            message_task: message_task.as_deref(),
            own: &own,
        };
        super::sandbox_routes::operation(method, path, &facts)
    };
    let Some(operation) = named else {
        // No entry: a sealed task is refused it, rather than slip past as some
        // area; an open one keeps today's access control.
        if access.is_sealed() {
            warn!(
                target: DECISION_LOG,
                gate = "rest",
                sandbox_id,
                access = access.name(),
                method = %method,
                path,
                verdict = "refuse",
                enforced = false,
                "Task access decision: no operation names this route"
            );
        }
        let sealed = access.is_sealed();
        return (access, sealed);
    };
    let drive_target = lookups
        .task
        .filter(|task| !own(task))
        .or(message_task.as_deref());
    let decision = Decision {
        gate: "rest",
        sandbox_id,
        task_id: Some(sandbox_id),
        access: &access,
        operation,
    };
    let verdict = if operation == Operation::DriveTask(Target::Other) && access.is_sealed() {
        let target = match drive_target {
            Some(task) => reader.access(task).await.ok(),
            None => None,
        };
        let place = Place::Task(target.as_ref().map_or(TaskClass::Unknown, task_class));
        let verdict = moatless_access::decide_at(&access, operation, place);
        decision.record_at(&format!("{place:?}"), &verdict, false);
        verdict
    } else {
        let verdict = moatless_access::decide(&access, operation);
        decision.record(&verdict, false);
        verdict
    };
    let refused = verdict.is_err();
    (access, refused)
}

/// The access of a Sandbox whose own could not be read: Sealed on no profile
/// any Sandbox runs on, reaching no proxy, so every gate reads it narrowest.
fn unresolved_access() -> moatless_access::TaskAccess {
    moatless_access::TaskAccess::of_profile(Some(moatless_access::Profile {
        name: moatless_types::access_control::UNRESOLVED_PROFILE,
        sealed: true,
        source_control: Some(&[]),
    }))
}

/// The class a task whose stored access is `access` has; a Sealed one with
/// no profile is `Unknown`, as `moatless_core::clearance::isolation_of` says.
fn task_class(access: &moatless_access::TaskAccess) -> TaskClass<'_> {
    match access.sealed_profile() {
        None => TaskClass::Trusted,
        Some(moatless_types::access_control::UNRESOLVED_PROFILE) => TaskClass::Unknown,
        Some(profile) => TaskClass::Sealed(profile),
    }
}

/// The Member tasks of `sandbox_id`, read only when one of `named` is a task
/// other than the founding one, whose id is the Sandbox's. A failed read
/// leaves them empty, so such a task reads as `Other`.
async fn member_tasks(
    reader: &dyn SandboxAccessReader,
    sandbox_id: &str,
    named: [Option<&str>; 2],
) -> Vec<String> {
    if named.into_iter().flatten().all(|task| task == sandbox_id) {
        return Vec::new();
    }
    reader
        .members(sandbox_id, false)
        .await
        .inspect_err(|error| warn!(%error, sandbox_id, "Auth middleware: could not read the sandbox's Member tasks"))
        .unwrap_or_default()
}

fn is_unsafe(method: &Method) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD | &Method::OPTIONS)
}

fn valid_csrf(headers: &axum::http::HeaderMap, expected_hash: &[u8], config: &Config) -> bool {
    let Some(header_token) = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(cookie_token) = get_cookie_value(headers, CSRF_COOKIE_NAME) else {
        return false;
    };
    if header_token != cookie_token || session::hash_token(header_token) != expected_hash {
        return false;
    }

    headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|origin| {
            origin.trim_end_matches('/') == config.auth.frontend_url.trim_end_matches('/')
                || config
                    .auth
                    .csrf_trusted_origins
                    .iter()
                    .any(|allowed| allowed.matches(origin))
        })
}

/// The WebSocket ticket this request presents, if it presents one.
fn websocket_ticket(req: &Request<Body>) -> Option<String> {
    req.uri().query().and_then(|query| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            if key != WEBSOCKET_TICKET_PARAM {
                return None;
            }
            let value = urlencoding::decode(value).ok()?;
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        })
    })
}

/// Whether a refused request presented a credential at all.
#[derive(Clone, Copy)]
enum Credential {
    Missing,
    Invalid,
}

/// The HTTP routes T3 Code's client calls, whose contract declares its own
/// 401 body (`moatless_t3code::router`). `/api/v1/` is Moatless's API, not these.
fn is_t3_http_path(path: &str) -> bool {
    path.starts_with("/api/auth/")
        || path.starts_with("/api/orchestration/")
        || path.starts_with("/api/pull-requests/")
}

/// Build a 401 JSON response.
///
/// On a T3 route the body is T3's `EnvironmentAuthInvalidError`: the client
/// treats any other 401 body as the environment being unreachable and retries
/// forever, rather than asking the person to pair again.
fn unauthorized_response(path: &str, credential: Credential) -> Response {
    if is_t3_http_path(path) {
        let reason = match credential {
            Credential::Missing => "missing_credential",
            Credential::Invalid => "invalid_credential",
        };
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "_tag": "EnvironmentAuthInvalidError",
                "code": "auth_invalid",
                "reason": reason,
                "traceId": Uuid::new_v4().to_string(),
            })),
        )
            .into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorBody {
            error: "Authentication required".to_string(),
        }),
    )
        .into_response()
}

fn forbidden_response(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody {
            error: message.to_string(),
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_authentication_entry_routes_are_exempt() {
        assert!(!is_exempt("/api/v1/auth/me"));
        assert!(!is_exempt("/api/v1/auth/verify"));
        assert!(is_exempt("/api/v1/auth/login"));
        assert!(is_exempt("/api/v1/auth/auth0"));
        assert!(is_exempt("/api/v1/auth/auth0/callback"));
        assert!(is_exempt("/api/v1/auth/oidc/company/start"));
        assert!(is_exempt("/api/v1/auth/oidc/company/callback"));
        assert!(!is_exempt("/api/v1/auth/logout"));
        assert!(!is_exempt("/api/v1/auth/api-keys"));
        assert!(!is_exempt("/api/v1/auth/api-key/session"));
    }

    #[test]
    fn csrf_requires_the_cookie_header_binding_and_same_origin() {
        let config = Config::test_minimal();
        let token = "csrf-token";
        let expected = session::hash_token(token);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("{CSRF_COOKIE_NAME}={token}").parse().unwrap(),
        );
        headers.insert("x-csrf-token", token.parse().unwrap());
        headers.insert(header::ORIGIN, config.auth.frontend_url.parse().unwrap());
        assert!(valid_csrf(&headers, &expected, &config));

        headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!valid_csrf(&headers, &expected, &config));
        headers.insert("x-csrf-token", "another-token".parse().unwrap());
        assert!(!valid_csrf(&headers, &expected, &config));
    }

    #[test]
    fn csrf_accepts_a_trusted_origin_that_is_not_the_frontend_url() {
        let mut config = Config::test_minimal();
        config.auth.csrf_trusted_origins =
            moatless_types::auth::parse_allowed_origins("https://moatless-t3.example.com");
        let token = "csrf-token";
        let expected = session::hash_token(token);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("{CSRF_COOKIE_NAME}={token}").parse().unwrap(),
        );
        headers.insert("x-csrf-token", token.parse().unwrap());

        // The T3 host is not `frontend_url` but is trusted, so it passes.
        headers.insert(
            header::ORIGIN,
            "https://moatless-t3.example.com".parse().unwrap(),
        );
        assert!(valid_csrf(&headers, &expected, &config));

        // An origin on neither list still fails.
        headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!valid_csrf(&headers, &expected, &config));
    }

    #[test]
    fn sandbox_routes_are_not_exempt() {
        // Sandbox routes must run through the middleware so callers are
        // authenticated (cookie/API key) and per-task authorization applies.
        assert!(!is_exempt("/api/sandbox/v1/tasks/abc/provision"));
        assert!(!is_exempt("/api/sandbox/v1/tasks/abc/status"));
        assert!(!is_exempt("/api/sandbox/v1/tasks/abc/stop"));
        assert!(!is_exempt("/api/sandbox/v1/tasks/abc/files/read"));
    }

    #[test]
    fn only_t3_discovery_and_the_pairing_exchange_are_public() {
        assert!(is_exempt("/.well-known/t3/environment"));
        // The exchange carries its own credential in the body.
        assert!(is_exempt("/oauth/token"));
        assert!(!is_exempt("/api/auth/session"));
        assert!(!is_exempt("/api/auth/websocket-ticket"));
        assert!(!is_exempt("/api/orchestration/shell"));
        assert!(!is_exempt("/ws"));
    }

    fn request_to(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    #[test]
    fn a_ticket_is_read_off_the_query_string() {
        assert_eq!(
            websocket_ticket(&request_to("/ws?wsTicket=abc.def.ghi")).as_deref(),
            Some("abc.def.ghi")
        );
        assert_eq!(
            websocket_ticket(&request_to("/ws?other=1&wsTicket=abc&more=2")).as_deref(),
            Some("abc")
        );
    }

    #[test]
    fn a_request_without_a_ticket_has_none() {
        assert!(websocket_ticket(&request_to("/ws")).is_none());
        assert!(websocket_ticket(&request_to("/ws?wsTicket=")).is_none());
        assert!(websocket_ticket(&request_to("/ws?wsticket=abc")).is_none());
        assert!(websocket_ticket(&request_to("/ws?authToken=abc")).is_none());
    }

    /// Percent-encoded because that is what `URLSearchParams` produces, which
    /// is what builds the URL on the other side.
    #[test]
    fn a_percent_encoded_ticket_is_decoded() {
        assert_eq!(
            websocket_ticket(&request_to("/ws?wsTicket=abc%2Edef")).as_deref(),
            Some("abc.def")
        );
    }

    #[test]
    fn exempt_webhook_routes() {
        assert!(is_exempt("/api/v1/adapters/slack/webhook"));
        assert!(is_exempt("/api/v1/adapters/slack/webhook/"));
        assert!(is_exempt("/api/v1/adapters/slack/interactions"));
        assert!(is_exempt("/api/v1/adapters/github/webhook"));
        assert!(is_exempt("/api/v1/adapters/linear/webhook"));
        assert!(is_exempt(
            "/api/v1/adapters/forgejo/git.example.com:3000/webhook"
        ));
        assert!(!is_exempt("/api/v1/adapters/forgejo/git.example.com/hooks"));
        assert!(is_exempt("/api/v1/adapters/slack/slash"));
        assert!(is_exempt("/api/v1/channels/slack/webhook"));
        assert!(!is_exempt("/api/v1/adapters/webhook/trigger-123"));
        assert!(!is_exempt("/api/v1/channels/webhook/trigger-123"));
        assert!(!is_exempt("/api/v1/channels/slack/slash"));
        // Non-webhook integration routes should NOT be exempt.
        assert!(!is_exempt("/api/v1/adapters/connections"));
        assert!(!is_exempt("/api/v1/loops"));
    }

    #[test]
    fn exempt_public_routes() {
        assert!(is_exempt("/api/v1/feature-flags"));
        assert!(is_exempt("/api/v1/adapters"));
        assert!(is_exempt("/health"));
        assert!(is_exempt("/healthz"));
        assert!(is_exempt("/ready"));
        assert!(is_exempt("/openapi.json"));
    }

    #[test]
    fn non_exempt_domain_routes() {
        assert!(!is_exempt("/api/v1/tasks"));
        assert!(!is_exempt("/api/v1/tasks/abc"));
        assert!(!is_exempt("/api/v1/events/stream"));
        assert!(!is_exempt("/api/v1/users"));
        assert!(!is_exempt("/api/v1/repositories"));
        assert!(!is_exempt("/api/v1/messages"));
        assert!(!is_exempt("/api/v1/commands"));
    }

    async fn body_of(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_t3_route_is_refused_in_t3s_own_shape() {
        let response = unauthorized_response("/api/auth/websocket-ticket/rpc", Credential::Invalid);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = body_of(response).await;
        assert_eq!(body["_tag"], "EnvironmentAuthInvalidError");
        assert_eq!(body["code"], "auth_invalid");
        assert_eq!(body["reason"], "invalid_credential");
        assert!(!body["traceId"].as_str().unwrap().is_empty());

        let missing = body_of(unauthorized_response(
            "/api/orchestration/shell",
            Credential::Missing,
        ))
        .await;
        assert_eq!(missing["reason"], "missing_credential");
    }

    use moatless_access::{Profile, TaskAccess};
    use moatless_core::http_auth::SandboxAccessError;

    /// `sb-1` sits on the sealed profile `p` and `sb-open` on none; no other
    /// Sandbox exists. `sb-open`'s Members are never read.
    struct SealedSandboxes;

    #[async_trait::async_trait]
    impl SandboxAccessReader for SealedSandboxes {
        async fn access(&self, sandbox_id: &str) -> Result<TaskAccess, SandboxAccessError> {
            match sandbox_id {
                "sb-1" => Ok(TaskAccess::of_profile(Some(Profile {
                    name: "p",
                    sealed: true,
                    source_control: Some(&[]),
                }))),
                "sb-open" | "t-trusted" => Ok(TaskAccess::of_profile(None)),
                "t-same" | "t-other" => Ok(TaskAccess::of_profile(Some(Profile {
                    name: if sandbox_id == "t-same" { "p" } else { "q" },
                    sealed: true,
                    source_control: Some(&[]),
                }))),
                _ => Err(SandboxAccessError::NoSandbox(sandbox_id.to_string())),
            }
        }

        async fn members(
            &self,
            sandbox_id: &str,
            _tree: bool,
        ) -> Result<Vec<String>, SandboxAccessError> {
            match sandbox_id {
                "sb-1" => Ok(vec!["sb-1".to_string(), "t1".to_string()]),
                "sb-open" => panic!("an open Sandbox's Members are never read"),
                _ => Err(SandboxAccessError::NoSandbox(sandbox_id.to_string())),
            }
        }

        /// `m-own` was sent to the Member task `t1`, `m-other` to `t9`;
        /// `m-unread` is never looked up.
        async fn message_task(
            &self,
            message_id: &str,
        ) -> Result<Option<String>, SandboxAccessError> {
            Ok(match message_id {
                "m-own" => Some("t1".to_string()),
                "m-other" => Some("t9".to_string()),
                "m-unread" => panic!("an open Sandbox's messages are never looked up"),
                _ => None,
            })
        }
    }

    #[tokio::test]
    async fn a_sandbox_reaches_its_members_and_an_unknown_ones_reach_is_unavailable() {
        let known = moatless_core::clearance::read(&SealedSandboxes, "sb-1").await;
        assert_eq!(known.sealed_profile(), Some("p"));
        let Clearance::Sandbox(known) = known else {
            panic!("a sandbox clearance")
        };
        assert_eq!(
            known.reach.as_deref(),
            Some(&["sb-1".to_string(), "t1".to_string()][..])
        );
        let Clearance::Sandbox(unknown) =
            moatless_core::clearance::read(&SealedSandboxes, "sb-2").await
        else {
            panic!("a sandbox clearance")
        };
        assert_eq!(unknown.reach, None);
        assert_eq!(
            unknown.isolation,
            moatless_types::access_control::Isolation::Unknown
        );
    }

    struct NoTokens;

    #[async_trait::async_trait]
    impl UserTokenVerifier for NoTokens {
        async fn verify_user_token(
            &self,
            _token: &str,
        ) -> Result<
            moatless_core::http_auth::VerifiedUserToken,
            moatless_core::http_auth::TokenVerifyError,
        > {
            panic!("a ticket carries no user token")
        }
    }

    /// The profile a socket opened with a ticket minted for `sandbox_id` reads
    /// under; `None` for a person's.
    async fn socket_profile(sandbox_id: Option<&str>) -> Option<String> {
        use tower::ServiceExt as _;

        let mut config = Config::test_minimal();
        config.auth.session_jwt_secret = Some("test-secret".to_string());
        let users: Arc<dyn UserDao> = Arc::new(crate::auth::users_dao::MockUserDao::new());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/postgres")
            .unwrap();
        let state = AuthMiddlewareState {
            api_keys: Arc::new(crate::auth::api_keys_dao::MockApiKeyDao::new()),
            users: users.clone(),
            access: Arc::new(crate::auth::access::UserAccess::new(
                Arc::new(crate::auth::declared::DeclaredUsers::default()),
                users,
                60,
            )),
            sessions: Arc::new(crate::auth::sessions::PgSessionDao(pool)),
            token_verifier: Arc::new(NoTokens),
            sandbox_access: None,
            sandbox_clearance: Some(Arc::new(SealedSandboxes)),
            cache: AuthCache::new(60),
            config: Arc::new(config),
        };
        let driver = AuthIdentity {
            user_id: Uuid::nil(),
            login: "driver".into(),
            role: moatless_types::user::UserRole::User,
            provider: "user-token".into(),
        };
        let ticket = jwt::generate_ws_ticket_jwt(&driver, sandbox_id, "test-secret").unwrap();

        let (sent, mut seen) = tokio::sync::mpsc::channel(1);
        let app = axum::Router::new()
            .route(
                "/ws",
                axum::routing::get(
                    move |axum::Extension(viewer): axum::Extension<UiRpcAuthIdentity>| async move {
                        sent.send(viewer.clearance).await.unwrap();
                    },
                ),
            )
            .layer(axum::middleware::from_fn(auth_middleware))
            .layer(axum::Extension(state));
        app.oneshot(request_to(&format!("/ws?wsTicket={ticket}")))
            .await
            .unwrap();
        let clearance = seen.recv().await.expect("the ticket is accepted");
        clearance.sealed_profile().map(str::to_string)
    }

    #[tokio::test]
    async fn a_socket_opened_from_a_sandbox_keeps_its_clearance() {
        assert_eq!(socket_profile(Some("sb-1")).await.as_deref(), Some("p"));
        assert_eq!(socket_profile(None).await, None);
    }

    /// Whether the lockdown would refuse `method` on `path` from `sandbox_id`.
    async fn refuses(sandbox_id: &str, method: &Method, path: &str, body: Option<&str>) -> bool {
        let (path, query) = path
            .split_once('?')
            .map_or((path, None), |(p, q)| (p, Some(q)));
        let req = SandboxRequest {
            method,
            path,
            query,
            body: body.map(str::as_bytes),
        };
        decide_sandbox_request(&SealedSandboxes, sandbox_id, req)
            .await
            .1
    }

    #[tokio::test]
    async fn a_sealed_sandbox_is_refused_records_but_not_its_own_task() {
        let decide = |method, path| refuses("sb-1", method, path, None);
        assert!(decide(&Method::GET, "/api/v1/loops").await);
        assert!(decide(&Method::GET, "/metrics").await);
        assert!(!decide(&Method::GET, "/api/v1/tasks/sb-1").await);
        let (unread, refused) = decide_sandbox_request(
            &SealedSandboxes,
            "sb-2",
            SandboxRequest {
                method: &Method::GET,
                path: "/api/v1/users",
                query: None,
                body: None,
            },
        )
        .await;
        assert!(refused, "an access that does not read is refused");
        assert_eq!(
            unread.sealed_profile(),
            Some(moatless_types::access_control::UNRESOLVED_PROFILE),
            "and its caller is Sealed, never taken for a person"
        );
    }

    #[tokio::test]
    async fn a_sealed_sandbox_reads_the_user_directory_and_messages_no_one() {
        let decide = |method, path| refuses("sb-1", method, path, None);
        for path in [
            "/api/v1/users",
            "/api/v1/users/alice/provider-ids",
            "/api/v1/users/by-id/00000000-0000-4000-8000-000000000000/provider-ids",
        ] {
            assert!(!decide(&Method::GET, path).await, "{path}");
        }
        assert!(decide(&Method::POST, "/api/v1/users/alice/dm").await);
        assert!(decide(&Method::PUT, "/api/v1/users/alice/password").await);
    }

    #[tokio::test]
    async fn a_sealed_sandbox_reads_past_its_members_and_answers_only_their_messages() {
        let decide = |method, path| refuses("sb-1", method, path, None);
        assert!(!decide(&Method::GET, "/api/v1/tasks/t1").await);
        assert!(!decide(&Method::GET, "/api/v1/tasks/t9").await);
        assert!(decide(&Method::POST, "/api/v1/tasks/t9/cancel").await);
        assert!(!decide(&Method::POST, "/api/v1/messages/m-own/reply").await);
        assert!(decide(&Method::POST, "/api/v1/messages/m-other/reply").await);
        assert!(decide(&Method::POST, "/api/v1/messages/gone/reactions").await);
    }

    #[tokio::test]
    async fn a_sealed_sandbox_drives_another_task_only_when_sealed_on_its_profile() {
        let cancel = |task: &str| {
            let path = format!("/api/v1/tasks/{task}/cancel");
            async move { refuses("sb-1", &Method::POST, &path, None).await }
        };
        assert!(!cancel("t-same").await);
        assert!(cancel("t-trusted").await);
        assert!(cancel("t-other").await, "sealed on another profile");
        assert!(cancel("t-gone").await, "an unread access");
    }

    #[tokio::test]
    async fn an_open_sandbox_reads_no_message_or_member_to_decide() {
        let decide = |method, path| refuses("sb-open", method, path, None);
        assert!(!decide(&Method::GET, "/api/v1/tasks/t9").await);
        assert!(!decide(&Method::POST, "/api/v1/messages/m-unread/reply").await);
    }

    #[tokio::test]
    async fn a_sealed_memory_write_is_decided_at_the_scope_its_body_names() {
        let path = "/api/v1/tasks/sb-1/memory/entry";
        let write = |body| refuses("sb-1", &Method::PUT, path, Some(body));
        assert!(!write(r#"{"key":"k","scope":"task"}"#).await);
        assert!(write(r#"{"key":"k","scope":"workspace"}"#).await);
    }

    #[tokio::test]
    async fn a_buffered_body_reaches_the_handler_whole() {
        let mut req = Request::builder()
            .method(Method::PUT)
            .uri("/api/v1/tasks/sb-1/memory/entry")
            .body(Body::from(r#"{"key":"k"}"#))
            .unwrap();
        let read = buffered_body(&mut req).await.unwrap();
        assert_eq!(&read[..], br#"{"key":"k"}"#);
        let left = axum::body::to_bytes(req.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(left, read);

        let mut too_big = Request::builder()
            .body(Body::from(vec![b' '; BUFFERED_BODY_LIMIT + 1]))
            .unwrap();
        let refused = buffered_body(&mut too_big).await.unwrap_err();
        assert_eq!(refused, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_moatless_route_keeps_its_error_body() {
        let body = body_of(unauthorized_response(
            "/api/v1/auth/me",
            Credential::Invalid,
        ))
        .await;
        assert_eq!(body["error"], "Authentication required");
        assert!(body.get("_tag").is_none());
    }
}
