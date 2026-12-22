//! The policy gate an API proxy runs a request through: the body buffered only
//! when the provider's rules read it, and a refusal logged and, under
//! `enforce`, answered with a 403 `{"message"}`.

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{StreamExt, TryStreamExt};
use moatless_core::proxy_rules::NormalPath;
use moatless_ports::source_control::{Refusal, SourceControlPolicy};

use crate::proxy::caller::SandboxScope;
use crate::source_control_policy::{Request as PolicyRequest, WorkspacePolicy};

/// Bounds a review body buffered to read its `event`.
pub(crate) const REVIEW_BODY_LIMIT: usize = 1024 * 1024;

/// One proxied request's place in the policy.
pub(crate) struct Gate<'a> {
    pub policy: &'a WorkspacePolicy,
    pub rules: &'a dyn SourceControlPolicy,
    /// The proxy's name in the log line.
    pub proxy: &'static str,
    pub scope: &'a SandboxScope,
    /// The run-as user the Workspace's scope is read for.
    pub run_as: &'a str,
    /// Stripped from the normalised path before `rules` reads it, matched
    /// case-insensitively.
    pub api_prefix: &'static str,
}

/// A request [`Gate::check_rest`] lets go on.
pub(crate) struct Passed {
    pub body: reqwest::Body,
    /// `false` for a refusal only `log` mode let through, which must not go
    /// out with a credential wider than the caller's own.
    pub allowed: bool,
}

impl Gate<'_> {
    /// Run a REST write past the policy, buffering its body only when the
    /// rules read it.
    pub(crate) async fn check_rest(
        &self,
        method: &Method,
        path_and_query: &str,
        body: Body,
    ) -> Result<Passed, Box<Response>> {
        let path = match NormalPath::parse(path_and_query) {
            Ok(path) => path,
            Err(e) => {
                let refusal = Refusal::new("bad_path", format!("Refused {path_and_query}: {e}"));
                return self.refuse_or(method, path_and_query, &refusal, stream(body));
            }
        };
        let Some(api_path) = strip_prefix(path.as_str(), self.api_prefix) else {
            let refusal = Refusal::new(
                "outside_api",
                format!("Refused {path_and_query}: not under {}", self.api_prefix),
            );
            return self.refuse_or(method, path_and_query, &refusal, stream(body));
        };
        let (decision, body) = if self.rules.rest_needs_body(method.as_str(), api_path) {
            // The rules read the body alone, so a parameter the host also takes
            // from the query, such as a review's `event`, would go unread.
            if path_and_query
                .split_once('?')
                .is_some_and(|(_, query)| !query.is_empty())
            {
                let refusal = Refusal::new(
                    "review_query",
                    "A review takes its parameters in the body, not the query string",
                );
                return self.refuse_or(method, path_and_query, &refusal, stream(body));
            }
            let bytes = match buffer(body, REVIEW_BODY_LIMIT).await {
                Buffered::Whole(bytes) => bytes,
                Buffered::Failed => {
                    return Err(Box::new(StatusCode::BAD_REQUEST.into_response()));
                }
                Buffered::Over(body) => {
                    let refusal = Refusal::new(
                        "review_unreadable",
                        format!(
                            "The review body is over 1 MiB, too large for the {} proxy to read \
                             its event",
                            self.proxy
                        ),
                    );
                    return self.refuse_or(method, path_and_query, &refusal, stream(body));
                }
            };
            let decision = self
                .policy
                .check_rest(
                    self.rules,
                    &self.scope.workspace,
                    self.run_as,
                    method.as_str(),
                    api_path,
                    Some(&bytes),
                )
                .await;
            (decision, reqwest::Body::from(bytes))
        } else {
            let decision = self
                .policy
                .check_rest(
                    self.rules,
                    &self.scope.workspace,
                    self.run_as,
                    method.as_str(),
                    api_path,
                    None,
                )
                .await;
            (decision, stream(body))
        };
        match decision {
            Ok(()) => Ok(Passed {
                body,
                allowed: true,
            }),
            Err(refusal) => self.refuse_or(method, path_and_query, &refusal, body),
        }
    }

    fn refuse_or(
        &self,
        method: &Method,
        path_and_query: &str,
        refusal: &Refusal,
        body: reqwest::Body,
    ) -> Result<Passed, Box<Response>> {
        match self.refuse(method, path_and_query, refusal) {
            Some(refused) => Err(Box::new(refused)),
            None => Ok(Passed {
                body,
                allowed: false,
            }),
        }
    }

    /// The 403 for `refusal` under `enforce`; `None` under `log`, where the
    /// request goes on.
    pub(crate) fn refuse(
        &self,
        method: &Method,
        path_and_query: &str,
        refusal: &Refusal,
    ) -> Option<Response> {
        let request = PolicyRequest {
            proxy: self.proxy,
            sandbox_id: &self.scope.sandbox,
            workspace_id: &self.scope.workspace,
            method: method.as_str(),
            path: path_and_query
                .split('?')
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        self.policy.refuses(&request, refusal).then(|| {
            (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({ "message": refusal.message })),
            )
                .into_response()
        })
    }
}

/// `path` after `prefix`, compared case-insensitively, keeping its leading
/// `/`; `None` when `path` does not start with it.
fn strip_prefix<'p>(path: &'p str, prefix: &str) -> Option<&'p str> {
    let head = path.get(..prefix.len())?;
    let rest = &path[prefix.len()..];
    (head.eq_ignore_ascii_case(prefix) && (rest.is_empty() || rest.starts_with('/')))
        .then_some(rest)
}

pub(crate) enum Buffered {
    Whole(Bytes),
    /// Over the limit: what was read, chained ahead of the rest.
    Over(Body),
    /// The client's body failed mid-read.
    Failed,
}

/// Read `body` whole when it fits in `limit` bytes.
pub(crate) async fn buffer(body: Body, limit: usize) -> Buffered {
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return Buffered::Failed;
        };
        buf.extend_from_slice(&chunk);
        if buf.len() > limit {
            let head = futures::stream::once(async move { Ok::<_, axum::Error>(Bytes::from(buf)) });
            return Buffered::Over(Body::from_stream(head.chain(stream)));
        }
    }
    Buffered::Whole(Bytes::from(buf))
}

pub(crate) fn stream(body: Body) -> reqwest::Body {
    reqwest::Body::wrap_stream(body.into_data_stream().map_err(std::io::Error::other))
}

#[cfg(test)]
mod tests {
    use super::strip_prefix;

    #[test]
    fn the_api_prefix_is_stripped_whatever_its_case_and_only_on_a_segment_boundary() {
        assert_eq!(
            strip_prefix("/api/v1/repos/o/r", "/api/v1"),
            Some("/repos/o/r")
        );
        assert_eq!(
            strip_prefix("/API/V1/repos/o/r", "/api/v1"),
            Some("/repos/o/r")
        );
        assert_eq!(strip_prefix("/api/v10/repos", "/api/v1"), None);
        assert_eq!(strip_prefix("/repos/o/r", ""), Some("/repos/o/r"));
        assert_eq!(strip_prefix("/x", "/api/v1"), None);
    }
}
