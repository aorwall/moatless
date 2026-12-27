//! The one GitHub proxy route, streamed in both directions.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures::TryStreamExt;
use tracing::{info, warn};

use moatless_ports::source_control::GraphqlOperations;
use moatless_workspace_types::repository::SourceControlRepo;

use moatless_adapter_github_pr::own_event;

use crate::github_proxy::authorship;
use crate::github_proxy::made;
use crate::github_proxy::service::{GitHubProxy, GitHubProxyError, GitHubUpstream};
use crate::github_proxy::target;
use crate::proxy::caller::SandboxScope;
use crate::proxy::forward::{Answer, bearer_token, forwards, read_answer, respond, stream_back};
use crate::proxy::policy_gate::{Buffered, Gate, REVIEW_BODY_LIMIT, buffer};
use crate::source_control_policy::WorkspacePolicy;

/// `ANY /github/{upstream}/{path}` — one `gh` request, forwarded to
/// `upstream` with the sandbox's GitHub token in place of the task token.
pub async fn proxy(
    State(proxy): State<Arc<GitHubProxy>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some((upstream, path_and_query)) = split_upstream(&uri) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(
                serde_json::json!({ "message": "Only api and uploads are proxied to GitHub" }),
            ),
        )
            .into_response();
    };
    let scope = match proxy.authenticate(bearer_token(&headers)).await {
        Ok(scope) => scope,
        Err(e) => return e.into_response(),
    };
    forward(
        &proxy,
        &scope,
        upstream,
        method,
        &path_and_query,
        &headers,
        body,
    )
    .await
}

/// The upstream `/github/{upstream}/…` names, and the path and query to
/// request from it, or `None` for an upstream this proxy does not forward to.
fn split_upstream(uri: &Uri) -> Option<(GitHubUpstream, String)> {
    let rest = uri.path().strip_prefix("/github/")?;
    let (segment, path) = rest.split_once('/').unwrap_or((rest, ""));
    let upstream = GitHubUpstream::named(segment)?;
    let query = uri.query().map_or_default(|q| format!("?{q}"));
    Some((upstream, format!("/{path}{query}")))
}

/// Send one request upstream as `scope`'s GitHub identity.
pub(super) async fn forward(
    proxy: &GitHubProxy,
    scope: &SandboxScope,
    upstream: GitHubUpstream,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let graphql = is_graphql(upstream, &method, path_and_query);
    // The policy reads the body alone, so a document in the query string would
    // go unread.
    let path_and_query = if graphql {
        path_and_query.split('?').next().unwrap_or_default()
    } else {
        path_and_query
    };
    let mut schema_read = None;
    let (requested, body, write) = if graphql {
        let Ok(bytes) = axum::body::to_bytes(body, GRAPHQL_BODY_LIMIT).await else {
            return too_large("The GraphQL request body is too large");
        };
        // An unreadable document runs no mutation; the check refuses it.
        let operations = proxy.rules.read_graphql(&bytes).unwrap_or_default();
        let mutates = !operations.mutations.is_empty();
        // Only a mutation reads the scope, so only a mutation pays for the lookup.
        let run_as = if mutates {
            proxy.run_as(scope).await
        } else {
            String::new()
        };
        let checked = proxy
            .policy
            .check_graphql(proxy.rules.as_ref(), &scope.workspace, &run_as, &bytes)
            .await;
        if let Err(refusal) = &checked
            && let Some(refused) = gate(proxy, scope, "").refuse(&method, path_and_query, refusal)
        {
            return refused;
        }
        if operations.schema_only && checked.is_ok() {
            schema_read = Some(bytes.clone());
        }
        let mut allowed = checked.is_ok();
        let mut repository = None;
        if mutates {
            let nodes = operations.nodes.as_deref().unwrap_or_default();
            let repositories = proxy.repositories_of_nodes(scope, nodes).await;
            let placed = proxy
                .policy
                .check_nodes(&scope.workspace, &run_as, &repositories)
                .await;
            if let Err(refusal) = &placed
                && let Some(refused) =
                    gate(proxy, scope, "").refuse(&method, path_and_query, refusal)
            {
                return refused;
            }
            allowed &= placed.is_ok();
            repository = repositories.into_iter().flatten().next();
        }
        let write = mutates.then(|| Write {
            allowed,
            credits: runs_only(&operations, authorship::MUTATIONS),
            opens_pull_request: runs_only(&operations, &[authorship::OPENS_PULL_REQUEST]),
            repository,
            bytes: bytes.clone(),
        });
        (
            target::from_graphql(&bytes),
            reqwest::Body::from(bytes),
            write,
        )
    } else if !WorkspacePolicy::is_write(method.as_str()) {
        (
            target::from_path(path_and_query),
            reqwest::Body::wrap_stream(body.into_data_stream().map_err(std::io::Error::other)),
            None,
        )
    } else {
        // Over the limit it goes on unread, as the run-as identity.
        let (body, mut write) = match buffer(body, REVIEW_BODY_LIMIT).await {
            Buffered::Whole(bytes) => (
                Body::from(bytes.clone()),
                Some(Write {
                    allowed: false,
                    credits: authorship::rest_authors(&method, path_and_query),
                    opens_pull_request: authorship::rest_opens_pull_request(
                        &method,
                        path_and_query,
                    ),
                    repository: None,
                    bytes,
                }),
            ),
            Buffered::Over(body) => (body, None),
            Buffered::Failed => return StatusCode::BAD_REQUEST.into_response(),
        };
        let run_as = proxy.run_as(scope).await;
        let checked = gate(proxy, scope, &run_as)
            .check_rest(&method, path_and_query, body)
            .await;
        match checked {
            Ok(passed) => {
                if let Some(write) = &mut write {
                    write.allowed = passed.allowed;
                }
                (target::from_path(path_and_query), passed.body, write)
            }
            Err(refused) => return *refused,
        }
    };
    let request = Outbound {
        proxy,
        scope,
        upstream,
        method: &method,
        path_and_query,
        headers,
        plain: write.is_some(),
    };
    let Some(write) = write else {
        let token = match proxy.token(scope, requested.as_ref()).await {
            Ok(token) => token,
            Err(e) => {
                if let (GitHubProxyError::NoGitHubIdentity(_), Some(document)) = (&e, schema_read)
                    && let Some(answer) = proxy.read_schema(document.into()).await
                {
                    return match answer {
                        Ok(response) => relay(response, false).await,
                        Err(error) => {
                            warn!(%error, "A GitHub schema read did not reach GitHub");
                            GitHubProxyError::Upstream("GitHub is unreachable".to_string())
                                .into_response()
                        }
                    };
                }
                return e.into_response();
            }
        };
        return match request.send(token, body, false).await {
            Ok(response) => answer_read(proxy, &method, path_and_query, response).await,
            Err(refused) => *refused,
        };
    };
    match send_write(&request, graphql, requested.as_ref(), &write).await {
        Ok((response, repository)) => {
            record_made(&request, &write, graphql, repository.as_ref(), response).await
        }
        Err(refused) => *refused,
    }
}

/// A read's answer, with an Actions download's redirect followed here rather than
/// left for a pod that may be unable to reach the storage host.
async fn answer_read(
    proxy: &GitHubProxy,
    method: &Method,
    path_and_query: &str,
    response: reqwest::Response,
) -> Response {
    if method == Method::GET
        && let Some(download) = proxy
            .fetch_actions_download(path_and_query, &response)
            .await
    {
        return match download {
            Ok(download) => stream_back(download, "github"),
            Err(error) => {
                warn!(%error, "A GitHub Actions download did not reach its storage host");
                GitHubProxyError::Upstream("GitHub's Actions storage is unreachable".to_string())
                    .into_response()
            }
        };
    }
    relay(response, false).await
}

/// GitHub's answer, streamed back, except that an error with an empty body
/// gets a GitHub-shaped `message` naming its status and request id.
///
/// `gh api` parses any JSON error body: GitHub's empty 5xx fails that as
/// "unexpected end of JSON input", which names neither GitHub nor the status.
async fn relay(response: reqwest::Response, write: bool) -> Response {
    let status = response.status();
    if status.as_u16() < 400 {
        return stream_back(response, "github");
    }
    let mut headers = response.headers().clone();
    let bytes = match read_answer(Body::from_stream(response.bytes_stream())).await {
        Answer::Whole(bytes) => bytes,
        Answer::Partial(body) => return respond(status, &headers, body, "github"),
    };
    if !bytes.iter().all(u8::is_ascii_whitespace) {
        return respond(status, &headers, Body::from(bytes), "github");
    }
    let message = empty_error_message(status, &headers, write);
    warn!(
        status = status.as_u16(),
        message, "GitHub answered an error with an empty body"
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    let body = serde_json::json!({ "message": message }).to_string();
    respond(status, &headers, Body::from(body), "github")
}

fn empty_error_message(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    write: bool,
) -> String {
    let request_id = headers
        .get("x-github-request-id")
        .and_then(|id| id.to_str().ok())
        .map_or_default(|id| format!(" (x-github-request-id {id})"));
    let mut message = format!(
        "GitHub answered {status} with an empty body{request_id}; the Moatless proxy relayed it"
    );
    if write && status.is_server_error() {
        message.push_str(". GitHub may have made this write anyway: check for it before resending");
    }
    message
}

/// Record what a successful write made as the Sandbox's Task's own, then hand
/// GitHub's answer back unchanged.
///
/// After the answer rather than before: the id or sha exists only in it, so a
/// webhook beating the answer here is delivered.
async fn record_made(
    request: &Outbound<'_>,
    write: &Write,
    graphql: bool,
    repository: Option<&SourceControlRepo>,
    response: Response,
) -> Response {
    let (Some(own_events), Some(task_id), Some(repository)) = (
        request.proxy.own_events.as_ref(),
        request.scope.task.as_deref(),
        repository,
    ) else {
        return response;
    };
    if !response.status().is_success() {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = match read_answer(body).await {
        Answer::Whole(bytes) => bytes,
        Answer::Partial(body) => {
            warn!("GitHub's answer to a proxied write was not read whole; recording nothing");
            return Response::from_parts(parts, body);
        }
    };
    let made = if graphql {
        made::from_graphql(&write.bytes, &bytes)
    } else {
        made::from_rest(request.method, request.path_and_query, &write.bytes, &bytes)
    };
    for made in &made {
        own_events
            .record_best_effort(
                task_id,
                own_event::event(
                    moatless_types::source_control::SourceControlProviderKind::Github,
                    repository.owner(),
                    repository.name(),
                    made,
                ),
            )
            .await;
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// A write's body, held whole so the App can send it and the run-as identity
/// resend it.
struct Write {
    bytes: Bytes,
    /// [`Passed::allowed`](crate::proxy::policy_gate::Passed::allowed).
    allowed: bool,
    /// It posts text, which credits whom [`GitHubProxy::credited_login`] names.
    credits: bool,
    /// It opens a pull request, whose description also names whom
    /// [`GitHubProxy::pull_request_credits`] does.
    opens_pull_request: bool,
    /// The repository of the first node a GraphQL mutation writes to.
    repository: Option<SourceControlRepo>,
}

/// One request's destination and the client's headers for it.
struct Outbound<'a> {
    proxy: &'a GitHubProxy,
    scope: &'a SandboxScope,
    upstream: GitHubUpstream,
    method: &'a Method,
    path_and_query: &'a str,
    headers: &'a HeaderMap,
    /// Asks for an unencoded answer, which [`record_made`] reads.
    plain: bool,
}

impl Outbound<'_> {
    /// Send it once with `token`; `rewritten` drops the client's
    /// `Content-Length`, which no longer describes `body`.
    async fn send(
        &self,
        token: String,
        body: reqwest::Body,
        rewritten: bool,
    ) -> Result<reqwest::Response, Box<Response>> {
        let url = self.proxy.upstream_url(self.upstream, self.path_and_query);
        let mut request = self
            .proxy
            .http
            .request(self.method.clone(), &url)
            .body(body);
        for (name, value) in self.headers {
            if forwards(name)
                && name != header::AUTHORIZATION
                && !(rewritten && name == header::CONTENT_LENGTH)
                && !(self.plain && name == header::ACCEPT_ENCODING)
            {
                request = request.header(name, value);
            }
        }
        let response = request.bearer_auth(token).send().await.map_err(|error| {
            warn!(%error, upstream = ?self.upstream, "A proxied GitHub request did not reach GitHub");
            Box::new(
                GitHubProxyError::Upstream("GitHub is unreachable".to_string()).into_response(),
            )
        })?;
        info!(
            sandbox_id = %self.scope.sandbox,
            method = %self.method,
            upstream = ?self.upstream,
            path = self.path_and_query.split('?').next().unwrap_or_default(),
            status = response.status().as_u16(),
            "Proxied a GitHub request"
        );
        Ok(response)
    }

    /// `write`'s body, credited when it posts text and someone is named.
    async fn body(&self, write: &Write, graphql: bool, by_app: bool) -> (reqwest::Body, bool) {
        let login = if write.credits {
            self.proxy.credited_login(self.scope, by_app).await
        } else {
            None
        };
        if write.opens_pull_request {
            let credits = self.proxy.pull_request_credits(self.scope).await;
            let credited = authorship::credit_opened_pull_request(
                &write.bytes,
                graphql,
                &credits,
                login.as_deref(),
            );
            return (reqwest::Body::from(credited), true);
        }
        match login {
            Some(login) => (
                reqwest::Body::from(authorship::credit(&write.bytes, graphql, &login)),
                true,
            ),
            None => (reqwest::Body::from(write.bytes.clone()), false),
        }
    }
}

/// Send a write as the App, per [`GitHubProxy::app_write`], and resend it as
/// [`GitHubProxy::token`] picks when there is no App token or GitHub refuses
/// the App, as for a permission its installation lacks. A pull request the
/// App would open goes per [`open_as_driver`] first. A write the policy did not
/// allow never goes as the App.
async fn send_write(
    request: &Outbound<'_>,
    graphql: bool,
    requested: Option<&SourceControlRepo>,
    write: &Write,
) -> Result<(Response, Option<SourceControlRepo>), Box<Response>> {
    let (proxy, scope) = (request.proxy, request.scope);
    let repository = requested.or(write.repository.as_ref()).cloned();
    // A REST write naming no repository, such as a gist, has none to scope an
    // App token to.
    let app = match (&repository, graphql) {
        _ if !write.allowed => None,
        (None, false) => None,
        _ => proxy
            .app_write(scope, repository.clone())
            .await
            .map_err(|e| Box::new(e.into_response()))?,
    };
    if let Some(app) = app {
        if write.opens_pull_request
            && let Some(opened) =
                open_as_driver(request, graphql, repository.as_ref(), write).await?
        {
            return Ok((opened, repository));
        }
        let (body, rewritten) = request.body(write, graphql, true).await;
        let response = request.send(app.token, body, rewritten).await?;
        match refused(response, graphql).await {
            Ok(answered) => return Ok((answered, repository)),
            Err((status, message)) => warn!(
                status,
                message,
                path = request.path_and_query.split('?').next().unwrap_or_default(),
                "GitHub refused a write as the App; resending it as the run-as identity"
            ),
        }
    }
    let token = proxy
        .token(scope, repository.as_ref())
        .await
        .map_err(|e| Box::new(e.into_response()))?;
    let (body, rewritten) = request.body(write, graphql, false).await;
    let response = request.send(token, body, rewritten).await?;
    Ok((relay(response, true).await, repository))
}

/// Open a pull request the App would open with the driver's own token, so
/// GitHub shows the driver as its author; `None` when they have no token or
/// GitHub refuses it, and the App opens it instead.
async fn open_as_driver(
    request: &Outbound<'_>,
    graphql: bool,
    repository: Option<&SourceControlRepo>,
    write: &Write,
) -> Result<Option<Response>, Box<Response>> {
    let token = match request.proxy.token(request.scope, repository).await {
        Ok(token) => token,
        Err(error) => {
            warn!(%error, "No driver token to open a pull request with; opening it as the App");
            return Ok(None);
        }
    };
    let (body, rewritten) = request.body(write, graphql, false).await;
    let response = request.send(token, body, rewritten).await?;
    match refused(response, graphql).await {
        Ok(answered) => Ok(Some(answered)),
        Err((status, message)) => {
            warn!(
                status,
                message,
                "GitHub refused to open a pull request as the driver; opening it as the App"
            );
            Ok(None)
        }
    }
}

/// GitHub's answer to a write, or `Err` with its status and message when
/// GitHub refused the token and wrote nothing: a REST 403 or 404 that is no
/// rate limit, or a GraphQL `FORBIDDEN` with no mutation's result.
async fn refused(response: reqwest::Response, graphql: bool) -> Result<Response, (u16, String)> {
    let status = response.status();
    let refusable = graphql || matches!(status.as_u16(), 403 | 404);
    if !refusable || rate_limited(response.headers()) {
        return Ok(relay(response, true).await);
    }
    let headers = response.headers().clone();
    let Ok(bytes) = response.bytes().await else {
        return Err((status.as_u16(), "unreadable answer".to_string()));
    };
    if !graphql || authorship::graphql_forbidden(&bytes) {
        return Err((status.as_u16(), authorship::refusal_message(&bytes)));
    }
    Ok(respond(status, &headers, Body::from(bytes), "github"))
}

/// Whether GitHub answered with a rate limit, which the run-as identity's
/// token would only spend more of.
fn rate_limited(headers: &reqwest::header::HeaderMap) -> bool {
    headers.contains_key(reqwest::header::RETRY_AFTER)
        || headers
            .get("x-ratelimit-remaining")
            .is_some_and(|remaining| remaining == "0")
}

/// Whether `operations` runs a mutation and every one it runs is in
/// `mutations`.
fn runs_only(operations: &GraphqlOperations, mutations: &[&str]) -> bool {
    !operations.mutations.is_empty()
        && operations
            .mutations
            .iter()
            .all(|m| mutations.contains(&m.as_str()))
}

/// The policy gate for `scope`'s requests as `run_as`.
fn gate<'a>(proxy: &'a GitHubProxy, scope: &'a SandboxScope, run_as: &'a str) -> Gate<'a> {
    Gate {
        policy: &proxy.policy,
        rules: proxy.rules.as_ref(),
        proxy: "github",
        scope,
        run_as,
        api_prefix: "",
    }
}

fn too_large(message: &str) -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        axum::Json(serde_json::json!({ "message": message })),
    )
        .into_response()
}

/// Bounds the GraphQL body buffered to read its operations and the repository
/// its variables name. A mutation carrying a pull request body is the largest
/// `gh` sends.
const GRAPHQL_BODY_LIMIT: usize = 4 * 1024 * 1024;

fn is_graphql(upstream: GitHubUpstream, method: &Method, path_and_query: &str) -> bool {
    upstream == GitHubUpstream::Api
        && method == Method::POST
        && path_and_query.split('?').next() == Some("/graphql")
}

impl IntoResponse for GitHubProxyError {
    /// A GitHub-shaped error body: `gh` prints its `message`.
    fn into_response(self) -> Response {
        let status = match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::NoGitHubIdentity(_) => StatusCode::FORBIDDEN,
            Self::Upstream(_) => StatusCode::BAD_GATEWAY,
        };
        (
            status,
            axum::Json(serde_json::json!({ "message": self.to_string() })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests;
