//! Header filtering and response streaming every sandbox-facing proxy uses.

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use moatless_types::http::RelayedUpstreamFailure;
use tracing::warn;

/// Whether a header crosses a proxy. Hop-by-hop headers describe one
/// connection, and `Host` names the backend rather than the upstream.
pub fn forwards(name: &HeaderName) -> bool {
    !matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
    )
}

/// The token of an `Authorization: Bearer` header, which is how a pod's relay
/// presents its task token.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

/// The password half of an HTTP Basic header, which is where git puts a token.
///
/// The username is ignored: `moatless-git-cred.sh` answers `x-access-token`,
/// and a person retrying a URL by hand types whatever they like.
pub fn basic_password(headers: &HeaderMap) -> Option<String> {
    use base64::Engine as _;

    let encoded = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    Some(decoded.split_once(':')?.1.to_string())
}

/// The upstream's status, headers and body, streamed back unbuffered.
/// `proxy` names the proxy in the log line a failed build writes.
pub fn stream_back(response: reqwest::Response, proxy: &'static str) -> Response {
    let status = response.status();
    let headers = response.headers().clone();
    respond(
        status,
        &headers,
        Body::from_stream(response.bytes_stream()),
        proxy,
    )
}

/// An upstream answer the proxy already read whole, sent back as
/// [`stream_back`] would have.
///
/// A 5xx is marked [`RelayedUpstreamFailure`]: it is the upstream's failure,
/// such as GitHub's own GraphQL timeout, and logging it at ERROR fires the
/// error-burst alert.
pub fn respond(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: Body,
    proxy: &'static str,
) -> Response {
    let status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut out = Response::builder().status(status);
    for (name, value) in headers {
        // `reqwest` already dechunked the body, so a forwarded length or
        // transfer encoding would describe bytes the stream no longer carries.
        if forwards(name)
            && name != header::CONTENT_LENGTH
            // A client that kept an upstream's cookie would send it beside its
            // task token, which the sandbox listener refuses.
            && name != header::SET_COOKIE
            && let Ok(value) = HeaderValue::from_bytes(value.as_bytes())
        {
            out = out.header(name.clone(), value);
        }
    }
    if status.is_server_error() {
        out = out.extension(RelayedUpstreamFailure);
    }
    out.body(body).unwrap_or_else(|error| {
        warn!(%error, proxy, "Failed to build a proxied response");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

/// Above any answer a forge gives a write; past it nothing is recorded.
const WRITE_ANSWER_LIMIT: usize = 16 * 1024 * 1024;

pub enum Answer {
    Whole(Bytes),
    /// The bytes read so far, then the rest of the stream, which an error or
    /// [`WRITE_ANSWER_LIMIT`] stopped reading.
    Partial(Body),
}

/// An upstream's answer whole, or handed on as read. Never an error response of
/// its own: the write already landed, so one would invite a duplicating retry.
pub async fn read_answer(body: Body) -> Answer {
    let mut stream = body.into_data_stream();
    let mut read = Vec::new();
    let mut size = 0;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => {
                size += chunk.len();
                read.push(Ok::<_, axum::Error>(chunk));
                if size > WRITE_ANSWER_LIMIT {
                    break;
                }
            }
            Err(error) => {
                read.push(Err(error));
                break;
            }
        }
    }
    if size <= WRITE_ANSWER_LIMIT && read.iter().all(Result::is_ok) {
        let mut whole = Vec::with_capacity(size);
        for chunk in read.into_iter().flatten() {
            whole.extend_from_slice(&chunk);
        }
        return Answer::Whole(Bytes::from(whole));
    }
    Answer::Partial(Body::from_stream(futures::stream::iter(read).chain(stream)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upstream_cookie_is_not_relayed() {
        let upstream = HeaderMap::from_iter([
            (header::SET_COOKIE, HeaderValue::from_static("__cf_bm=1")),
            (header::ETAG, HeaderValue::from_static("e")),
        ]);
        let relayed = respond(StatusCode::OK, &upstream, Body::empty(), "test");
        assert!(!relayed.headers().contains_key(header::SET_COOKIE));
        assert!(relayed.headers().contains_key(header::ETAG));
    }

    #[test]
    fn neither_the_task_token_nor_a_hop_by_hop_header_is_forwarded() {
        assert!(!forwards(&header::HOST));
        assert!(!forwards(&header::TRANSFER_ENCODING));
        assert!(forwards(&header::ACCEPT));
        assert!(forwards(&HeaderName::from_static("x-github-api-version")));
        assert_eq!(
            bearer_token(&HeaderMap::from_iter([(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer task-jwt"),
            )])),
            Some("task-jwt")
        );
    }
}
