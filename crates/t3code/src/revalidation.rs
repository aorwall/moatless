//! Weak `ETag`s on the bodies a client re-reads unchanged, so a browser that
//! revalidates with `If-None-Match` gets a bodiless 304 instead.
//!
//! The tag hashes the uncompressed body, so it is weak: two encodings of one
//! body share it. Upstream T3 does the same (`apps/server/src/httpConditional.ts`).

use axum::body::Body;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use sha2::Digest;
use sha2::Sha256;
use std::fmt::Write;
use tracing::warn;

/// What a revalidated response is cached under unless its handler says
/// otherwise: per viewer, and checked with the server on every use.
const REVALIDATE: HeaderValue = HeaderValue::from_static("private, no-cache");

/// Tags a 200 and answers a matching `If-None-Match` with a 304.
///
/// Buffers the whole body: layer it only on routes whose handler already
/// holds the body in memory, never on a streamed one. A response marked
/// `no-store` passes through untagged.
pub(crate) async fn revalidate(request: Request, next: Next) -> Response {
    let if_none_match = request.headers().get(header::IF_NONE_MATCH).cloned();
    let response = next.run(request).await;
    if response.status() != StatusCode::OK || forbids_storing(response.headers()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!(%error, "Failed to buffer a response body to tag it");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let etag = weak_etag(&bytes);
    parts
        .headers
        .entry(header::CACHE_CONTROL)
        .or_insert(REVALIDATE);
    if if_none_match.is_some_and(|value| matches(&value, &etag)) {
        let mut not_modified = StatusCode::NOT_MODIFIED.into_response();
        let headers = not_modified.headers_mut();
        headers.insert(header::ETAG, etag);
        if let Some(cache_control) = parts.headers.get(header::CACHE_CONTROL) {
            headers.insert(header::CACHE_CONTROL, cache_control.clone());
        }
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        return not_modified;
    }
    parts.headers.insert(header::ETAG, etag);
    Response::from_parts(parts, Body::from(bytes))
}

fn forbids_storing(headers: &HeaderMap) -> bool {
    headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("no-store"))
}

/// `W/"<first 128 bits of the SHA-256, in hex>"`.
fn weak_etag(body: &[u8]) -> HeaderValue {
    let digest = Sha256::digest(body);
    let mut tag = String::from("W/\"");
    for byte in &digest[..16] {
        let _ = write!(tag, "{byte:02x}");
    }
    tag.push('"');
    HeaderValue::from_str(&tag).unwrap_or(HeaderValue::from_static("W/\"\""))
}

/// RFC 9110's weak comparison: `*`, or any listed tag equal once `W/` is
/// dropped from both.
fn matches(if_none_match: &HeaderValue, etag: &HeaderValue) -> bool {
    let (Ok(candidates), Ok(etag)) = (if_none_match.to_str(), etag.to_str()) else {
        return false;
    };
    let opaque = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
    let target = opaque(etag);
    candidates
        .split(',')
        .any(|candidate| candidate.trim() == "*" || opaque(candidate) == target)
}
