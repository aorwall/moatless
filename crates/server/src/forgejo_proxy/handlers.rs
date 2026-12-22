//! The one Forgejo proxy route, streamed in both directions.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use tracing::{info, warn};

use crate::forgejo_proxy::service::{self, ForgejoProxy, ForgejoProxyError};
use crate::forgejo_proxy::{authorship, made};
use crate::proxy::caller::SandboxScope;
use crate::proxy::forward::{Answer, bearer_token, forwards, read_answer, stream_back};
use crate::proxy::policy_gate::{Buffered, Gate, REVIEW_BODY_LIMIT, buffer, stream};
use crate::source_control_policy::WorkspacePolicy;
use moatless_adapter_pull_request::own_event;
use moatless_ports::identity::GitHostTokenError;
use moatless_ports::source_control::SourceControlDriver;
use moatless_types::access_control::Actor;
use moatless_types::source_control::SourceControlProviderKind;

/// `ANY /forgejo/{host}/api/v1/{path}` — one API request, forwarded to `host`
/// with the run-as identity's Forgejo token in place of the task token.
pub async fn proxy(
    State(proxy): State<Arc<ForgejoProxy>>,
    Path((host, _)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let host = match service::host(&host) {
        Ok(host) => host,
        Err(e) => return e.into_response(),
    };
    let scope = match proxy.authenticate(task_token(&headers)).await {
        Ok(scope) => scope,
        Err(e) => return e.into_response(),
    };
    let Some(path_and_query) = upstream_path(&uri) else {
        return ForgejoProxyError::Refused("No path after the host".to_string()).into_response();
    };
    forward(
        &proxy,
        &scope,
        &host,
        method,
        &path_and_query,
        &headers,
        body,
    )
    .await
}

/// The pod's task token: a relay's `Authorization: Bearer`, else the
/// `X-User-Token` that `moat api` sends on every request.
fn task_token(headers: &HeaderMap) -> Option<&str> {
    bearer_token(headers).or_else(|| headers.get(USER_TOKEN)?.to_str().ok())
}

const USER_TOKEN: &str = "x-user-token";

/// The path and query after `/forgejo/{host}`, which starts with `/`.
fn upstream_path(uri: &Uri) -> Option<String> {
    let rest = uri.path().strip_prefix("/forgejo/")?;
    let (_, path) = rest.split_once('/')?;
    let query = uri.query().map_or_default(|q| format!("?{q}"));
    Some(format!("/{path}{query}"))
}

/// Send one request to `host` as `scope`'s Forgejo identity. A write passes
/// the host's `policy` facet first, and goes out as the instance bot when
/// the `credentials` facet hands one out, crediting the driver in its text.
pub(super) async fn forward(
    proxy: &ForgejoProxy,
    scope: &SandboxScope,
    host: &str,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if let Err(e) = service::checked(path_and_query).and_then(|()| checked_content_type(headers)) {
        warn!(sandbox_id = %scope.sandbox, host, %method, path = path_and_query.split('?').next().unwrap_or_default(), "Refused a Forgejo request");
        return e.into_response();
    }
    let actor = proxy.actor(scope).await;
    let request = Outbound {
        proxy,
        scope,
        host,
        method: &method,
        path_and_query,
        headers,
    };
    if !WorkspacePolicy::is_write(method.as_str()) {
        let token = match proxy.token(&actor, host).await {
            Ok(token) => token,
            Err(e) => return e.into_response(),
        };
        return match request.send(&token, stream(body), false).await {
            Ok(response) => request.finish(response).await,
            Err(refused) => *refused,
        };
    }
    if let Err(e) = proxy.admit(scope, &actor, host).await {
        return e.into_response();
    }
    let driver = match proxy.driver(host).await {
        Ok(driver) => driver,
        Err(e) => return e.into_response(),
    };
    // Over the limit it goes on unread, as the run-as identity.
    let (body, bytes) = match buffer(body, REVIEW_BODY_LIMIT).await {
        Buffered::Whole(bytes) => (Body::from(bytes.clone()), Some(bytes)),
        Buffered::Over(body) => (body, None),
        Buffered::Failed => return StatusCode::BAD_REQUEST.into_response(),
    };
    let run_as = actor.user_id().to_string();
    let gate = Gate {
        policy: &proxy.policy,
        rules: driver.policy.as_ref(),
        proxy: "forgejo",
        scope,
        run_as: &run_as,
        api_prefix: API_ROOT,
    };
    let passed = match gate.check_rest(&method, path_and_query, body).await {
        Ok(passed) => passed,
        Err(refused) => return *refused,
    };
    let body = passed.body;
    let Some(bytes) = bytes else {
        return request.send_as(proxy, &actor, body, false).await;
    };
    let write = authorship::RepoWrite::of(host, &method, path_and_query);
    if passed.allowed
        && let Some(write) = write.as_ref().filter(|w| !w.opens_pull_request)
        && let Some(sent) = request.send_as_bot(&driver, &actor, write, &bytes).await
    {
        return sent;
    }
    let bytes = match write.filter(|w| w.authors) {
        Some(_) => match request.credit(&driver, &actor, false).await {
            Some(link) => authorship::credit(&bytes, &link),
            None => bytes,
        },
        None => bytes,
    };
    request
        .send_as(proxy, &actor, reqwest::Body::from(bytes), true)
        .await
}

/// The path every proxied Forgejo API request starts with.
const API_ROOT: &str = "/api/v1";

/// One request's destination and the client's headers for it.
struct Outbound<'a> {
    proxy: &'a ForgejoProxy,
    scope: &'a SandboxScope,
    host: &'a str,
    method: &'a Method,
    path_and_query: &'a str,
    headers: &'a HeaderMap,
}

impl Outbound<'_> {
    /// Send it once with `token`; `buffered` drops the client's
    /// `Content-Length`, which a rewritten body no longer matches.
    async fn send(
        &self,
        token: &str,
        body: reqwest::Body,
        buffered: bool,
    ) -> Result<reqwest::Response, Box<Response>> {
        let mut request = self
            .proxy
            .http
            .request(
                self.method.clone(),
                self.proxy.upstream_url(self.host, self.path_and_query),
            )
            .body(body);
        for (name, value) in self.headers {
            if forwards(name) && !withheld(name) && !(buffered && name == header::CONTENT_LENGTH) {
                request = request.header(name, value);
            }
        }
        let response = request
            .header(header::AUTHORIZATION, format!("token {token}"))
            .send()
            .await
            .map_err(|error| {
                warn!(%error, host = self.host, "A proxied Forgejo request did not reach Forgejo");
                Box::new(
                    ForgejoProxyError::Upstream(format!("Forgejo at {} is unreachable", self.host))
                        .into_response(),
                )
            })?;
        info!(
            sandbox_id = %self.scope.sandbox,
            host = self.host,
            method = %self.method,
            path = self.path_and_query.split('?').next().unwrap_or_default(),
            status = response.status().as_u16(),
            "Proxied a Forgejo request"
        );
        Ok(response)
    }

    /// Send it as `actor`'s own credential.
    async fn send_as(
        &self,
        proxy: &ForgejoProxy,
        actor: &Actor,
        body: reqwest::Body,
        buffered: bool,
    ) -> Response {
        let token = match proxy.token(actor, self.host).await {
            Ok(token) => token,
            Err(e) => return e.into_response(),
        };
        match self.send(&token, body, buffered).await {
            Ok(response) => self.finish(response).await,
            Err(refused) => *refused,
        }
    }

    /// Send it as the instance bot, crediting the driver in what it posts;
    /// `None` when there is no bot for `actor` here, or Forgejo refused the
    /// bot, and it goes as `actor` instead.
    async fn send_as_bot(
        &self,
        driver: &SourceControlDriver,
        actor: &Actor,
        write: &authorship::RepoWrite,
        bytes: &Bytes,
    ) -> Option<Response> {
        let bot = match driver.credentials.write_token(actor, &write.repo).await {
            Ok(bot) => bot?,
            Err(error @ GitHostTokenError::Forbidden { .. }) => {
                return Some(service::credential_error(&error, self.host).into_response());
            }
            Err(error) => {
                warn!(%error, repository = %write.repo, "No Forgejo bot token for a proxied write");
                return None;
            }
        };
        let body = if write.authors {
            match self.credit(driver, actor, true).await {
                Some(link) => authorship::credit(bytes, &link),
                None => bytes.clone(),
            }
        } else {
            bytes.clone()
        };
        let response = match self.send(&bot.token, reqwest::Body::from(body), true).await {
            Ok(response) => response,
            Err(refused) => return Some(*refused),
        };
        let status = response.status();
        if status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND {
            warn!(
                status = status.as_u16(),
                repository = %write.repo,
                "Forgejo refused a write as the instance bot; resending it as the run-as identity"
            );
            return None;
        }
        Some(self.finish(response).await)
    }

    /// The profile link of whom a write credits: always for the bot's, and
    /// for `actor`'s own only when it names someone else.
    async fn credit(
        &self,
        driver: &SourceControlDriver,
        actor: &Actor,
        by_bot: bool,
    ) -> Option<String> {
        let credited = driver
            .credentials
            .credited_login(&self.scope.attribution)
            .await
            .unwrap_or_else(|error| {
                warn!(%error, sandbox_id = %self.scope.sandbox, user = actor.user_id(), "Failed to read who a Forgejo write credits");
                None
            });
        let (person, login) = credited?;
        (by_bot || person != actor.user_id()).then(|| driver.credentials.profile_link(&login))
    }

    /// Hand Forgejo's answer back, recording what a write made.
    async fn finish(&self, response: reqwest::Response) -> Response {
        let response = stream_back(response, "forgejo");
        match made::Write::of(self.method, self.path_and_query) {
            Some(write) => record_made(self.proxy, self.scope, &write, response).await,
            None => response,
        }
    }
}

/// Record the comment or review a successful write made as the Sandbox's
/// Task's own, then hand Forgejo's answer back unchanged. After the answer,
/// since the id exists only in it.
async fn record_made(
    proxy: &ForgejoProxy,
    scope: &SandboxScope,
    write: &made::Write,
    response: Response,
) -> Response {
    let (Some(own_events), Some(task_id)) = (proxy.own_events.as_ref(), scope.task.as_deref())
    else {
        return response;
    };
    if !response.status().is_success() {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = match read_answer(body).await {
        Answer::Whole(bytes) => bytes,
        Answer::Partial(body) => {
            warn!("Forgejo's answer to a proxied write was not read whole; recording nothing");
            return Response::from_parts(parts, body);
        }
    };
    if let Some(made) = write.made(&bytes) {
        own_events
            .record_best_effort(
                task_id,
                own_event::event(
                    SourceControlProviderKind::Forgejo,
                    &write.owner,
                    &write.name,
                    &made,
                ),
            )
            .await;
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// Headers the pod sends that never reach Forgejo: either task token, a cookie
/// that could authenticate as someone else, and `Sudo` (see
/// [`service::checked`]).
fn withheld(name: &header::HeaderName) -> bool {
    name == header::AUTHORIZATION
        || name == header::COOKIE
        || name.as_str() == USER_TOKEN
        || name.as_str() == "sudo"
}

impl IntoResponse for ForgejoProxyError {
    /// A Forgejo-shaped error body: its clients print `message`.
    fn into_response(self) -> Response {
        let status = match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Refused(_) | Self::NoCredential(_) => StatusCode::FORBIDDEN,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
        };
        (
            status,
            axum::Json(serde_json::json!({ "message": self.to_string() })),
        )
            .into_response()
    }
}

/// Refuses a `Content-Type` other than JSON: Forgejo reads the parameters
/// [`service::checked`] withholds from a form body too.
///
/// Binds reads too, since Go parses a multipart body on any method. A request
/// with none passes: Go reads no form from it. A parameter other than
/// `charset` is refused, since Forgejo picks its decoder by substring.
fn checked_content_type(headers: &HeaderMap) -> Result<(), ForgejoProxyError> {
    let is_json = |value: &HeaderValue| {
        let value = value.to_str().unwrap_or_default().to_ascii_lowercase();
        let (essence, parameter) = value.split_once(';').unwrap_or((&value, ""));
        essence.trim() == "application/json"
            && matches!(parameter.trim(), "" | "charset=utf-8" | "charset=\"utf-8\"")
    };
    if headers.get_all(header::CONTENT_TYPE).iter().all(is_json) {
        return Ok(());
    }
    Err(ForgejoProxyError::Refused(
        "The Forgejo proxy takes only a JSON body: send `Content-Type: application/json`"
            .to_string(),
    ))
}

#[cfg(test)]
mod tests;
