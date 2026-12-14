//! One provider's REST surface: the status handling, throttling, body bounds
//! and pagination every driver applies the same way.

use std::time::Duration;

use moatless_ports::source_control::SourceControlError;
use moatless_types::http::HttpTimeouts;
pub use reqwest::Method;
use reqwest::{Client, Response, StatusCode, header, redirect};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::warn;

use moatless_types::github_throttle::{GithubThrottle, github_throttle};

/// Bound on the error body kept from an unsuccessful answer: the host is named
/// by a repository remote, so its response is not ours to read unbounded.
pub const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// How many times a throttled request is retried before
/// [`SourceControlError::RateLimited`] is returned.
const THROTTLE_RETRIES: u32 = 3;

/// The longest one backoff waits, whatever `Retry-After` asks for: a host's
/// answer must not hold a request open for minutes.
const MAX_THROTTLE_WAIT: Duration = Duration::from_secs(10);

/// Which redirects a [`http_client`] follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    /// Any, as reqwest does by default: for a host the configuration names,
    /// such as GitHub, whose archive answers with a redirect to `codeload`.
    Follow,
    /// Only within the origin that sent it; see [`within_origin`]. For a host
    /// a user or a sandbox names.
    WithinOrigin,
}

/// An HTTP client for one host, trusting `ca_bundle_pem`'s certificates on top
/// of the platform's when given.
///
/// Fails on an unparseable certificate; text holding none adds no root, so a
/// caller storing a bundle checks it holds one.
#[expect(
    clippy::disallowed_methods,
    reason = "sets the connect and total timeouts `Config::http` holds"
)]
pub fn http_client(
    timeouts: HttpTimeouts,
    user_agent: &str,
    ca_bundle_pem: Option<&str>,
    redirects: Redirects,
) -> Result<Client, reqwest::Error> {
    let policy = match redirects {
        Redirects::Follow => redirect::Policy::default(),
        Redirects::WithinOrigin => redirect::Policy::custom(within_origin),
    };
    let mut builder = Client::builder()
        .connect_timeout(timeouts.connect)
        .timeout(timeouts.total)
        .redirect(policy)
        .user_agent(user_agent);
    if let Some(pem) = ca_bundle_pem {
        for certificate in reqwest::Certificate::from_pem_bundle(pem.as_bytes())? {
            builder = builder.add_root_certificate(certificate);
        }
    }
    builder.build()
}

/// As many hops as reqwest's default policy follows.
const MAX_REDIRECTS: usize = 10;

/// Follows a redirect within the origin that sent it; one to another origin is
/// the answer, so a host cannot point the backend elsewhere.
fn within_origin(attempt: redirect::Attempt<'_>) -> redirect::Action {
    let previous = attempt.previous();
    let stays = previous
        .last()
        .is_some_and(|from| from.origin() == attempt.url().origin());
    if stays && previous.len() <= MAX_REDIRECTS {
        attempt.follow()
    } else {
        attempt.stop()
    }
}

/// A provider's REST API, addressed by full URL.
#[derive(Clone)]
pub struct Rest {
    client: Client,
    label: &'static str,
    scheme: &'static str,
    retry_throttled: bool,
}

impl Rest {
    /// `label` names the provider in errors. A token is sent as
    /// `Authorization: {scheme} {token}`.
    pub fn new(client: Client, label: &'static str, scheme: &'static str) -> Self {
        Self {
            client,
            label,
            scheme,
            retry_throttled: false,
        }
    }

    /// Retry a 429 with a bounded backoff, for a host that sends no
    /// rate-limit headers to wait on instead.
    #[must_use]
    pub fn retrying_throttled(mut self) -> Self {
        self.retry_throttled = true;
        self
    }

    /// The underlying client, for a request [`Self::send`] does not fit.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn label(&self) -> &'static str {
        self.label
    }

    /// The `Authorization` value presenting `token`.
    pub fn authorization(&self, token: &str) -> String {
        format!("{} {token}", self.scheme)
    }

    /// GET `url`. `Ok(None)` is a 404; 401 and 403 are
    /// [`SourceControlError::Unauthorized`], and any other failure keeps the
    /// host's status and a bounded prefix of its body.
    pub async fn send(
        &self,
        url: &str,
        accept: &str,
        token: Option<&str>,
    ) -> Result<Option<Response>, SourceControlError> {
        self.send_within(url, accept, token, None).await
    }

    /// [`Self::send`], bounded by `total` instead of the client's own total
    /// timeout when given.
    pub async fn send_within(
        &self,
        url: &str,
        accept: &str,
        token: Option<&str>,
        total: Option<Duration>,
    ) -> Result<Option<Response>, SourceControlError> {
        self.exchange(Method::GET, url, accept, token, total, None)
            .await
    }

    /// Send `body` as JSON to `url` with `method`, decoding the answer as
    /// JSON. Fails as [`Self::send`] does, and a 404 is `Ok(None)` too.
    pub async fn write_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        accept: &str,
        token: &str,
        body: &B,
    ) -> Result<Option<T>, SourceControlError> {
        let body = serde_json::to_vec(body).map_err(|source| SourceControlError::Decode {
            label: self.label,
            source: Box::new(source),
        })?;
        let Some(response) = self
            .exchange(method, url, accept, Some(token), None, Some(body))
            .await?
        else {
            return Ok(None);
        };
        response
            .json()
            .await
            .map(Some)
            .map_err(|source| self.decode_error(source))
    }

    /// Send `body`, if any, as JSON to `url` with `method`, ignoring the
    /// answer's body: a merge answers an empty 200 and a delete 204. Fails as
    /// [`Self::send`] does; `Ok(None)` is a 404.
    pub async fn write_empty<B: Serialize + ?Sized>(
        &self,
        method: Method,
        url: &str,
        accept: &str,
        token: &str,
        body: Option<&B>,
    ) -> Result<Option<()>, SourceControlError> {
        let body = body.map(serde_json::to_vec).transpose().map_err(|source| {
            SourceControlError::Decode {
                label: self.label,
                source: Box::new(source),
            }
        })?;
        Ok(self
            .exchange(method, url, accept, Some(token), None, body)
            .await?
            .map(|_| ()))
    }

    async fn exchange(
        &self,
        method: Method,
        url: &str,
        accept: &str,
        token: Option<&str>,
        total: Option<Duration>,
        body: Option<Vec<u8>>,
    ) -> Result<Option<Response>, SourceControlError> {
        let mut attempt = 0;
        loop {
            let mut request = self
                .client
                .request(method.clone(), url)
                .header(header::ACCEPT, accept);
            if let Some(body) = &body {
                request = request
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body.clone());
            }
            if let Some(total) = total {
                request = request.timeout(total);
            }
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, self.authorization(token));
            }
            let response =
                request
                    .send()
                    .await
                    .map_err(|source| SourceControlError::Transport {
                        label: self.label,
                        source: Box::new(source),
                    })?;
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait = retry_after(&response);
                if self.retry_throttled && attempt < THROTTLE_RETRIES {
                    attempt += 1;
                    let backoff = wait.unwrap_or(Duration::from_secs(1 << attempt));
                    tokio::time::sleep(backoff.min(MAX_THROTTLE_WAIT)).await;
                    continue;
                }
                return Err(SourceControlError::RateLimited {
                    label: self.label,
                    retry_at: wait.and_then(|wait| {
                        chrono::Duration::from_std(wait)
                            .ok()
                            .map(|wait| chrono::Utc::now() + wait)
                    }),
                });
            }
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if status == StatusCode::FORBIDDEN {
                let headers = response.headers().clone();
                let body = read_body_prefix(response, MAX_ERROR_BODY_BYTES).await;
                if let Some(GithubThrottle { retry_at }) = github_throttle(
                    status.as_u16(),
                    |name| headers.get(name).and_then(|value| value.to_str().ok()),
                    &body,
                    chrono::Utc::now(),
                ) {
                    return Err(SourceControlError::RateLimited {
                        label: self.label,
                        retry_at,
                    });
                }
                return Err(SourceControlError::Unauthorized {
                    label: self.label,
                    status: status.as_u16(),
                });
            }
            if status == StatusCode::UNAUTHORIZED {
                return Err(SourceControlError::Unauthorized {
                    label: self.label,
                    status: status.as_u16(),
                });
            }
            if !status.is_success() {
                return Err(SourceControlError::Status {
                    label: self.label,
                    status: status.as_u16(),
                    body: read_body_prefix(response, MAX_ERROR_BODY_BYTES).await,
                });
            }
            return Ok(Some(response));
        }
    }

    /// [`Self::send`], decoding the body as JSON.
    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        accept: &str,
        token: Option<&str>,
    ) -> Result<Option<T>, SourceControlError> {
        let Some(response) = self.send(url, accept, token).await? else {
            return Ok(None);
        };
        response
            .json()
            .await
            .map(Some)
            .map_err(|source| self.decode_error(source))
    }

    /// [`Self::send`], reading the body as text.
    pub async fn get_text(
        &self,
        url: &str,
        accept: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        let Some(response) = self.send(url, accept, token).await? else {
            return Ok(None);
        };
        response
            .text()
            .await
            .map(Some)
            .map_err(|source| self.decode_error(source))
    }

    /// [`Self::send_within`], reading at most `max_bytes` of the body; `what`
    /// names it in [`SourceControlError::TooLarge`].
    pub async fn get_bytes(
        &self,
        url: &str,
        accept: &str,
        token: Option<&str>,
        total: Option<Duration>,
        (what, max_bytes): (&'static str, usize),
    ) -> Result<Option<Vec<u8>>, SourceControlError> {
        let Some(mut response) = self.send_within(url, accept, token, total).await? else {
            return Ok(None);
        };
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|source| self.decode_error(source))?
        {
            if data.len() + chunk.len() > max_bytes {
                return Err(SourceControlError::TooLarge {
                    what,
                    limit: max_bytes,
                });
            }
            data.extend_from_slice(&chunk);
        }
        Ok(Some(data))
    }

    /// Every item of a listing from `first`, following `Link: rel="next"` to
    /// at most `max_pages` pages; `None` when the first page answers 404.
    /// Without a `Link`, it ends at an empty page or `X-Total-Count` items:
    /// the host picks the page size, so a short page is not the last.
    pub async fn get_pages<T: DeserializeOwned>(
        &self,
        first: &str,
        accept: &str,
        token: Option<&str>,
        max_pages: usize,
    ) -> Result<Option<Vec<T>>, SourceControlError> {
        let mut items = Vec::new();
        let mut url = first.to_string();
        let mut complete = false;
        for page in 1..=max_pages {
            let Some(response) = self.send(&url, accept, token).await? else {
                if page == 1 {
                    return Ok(None);
                }
                complete = true;
                break;
            };
            let next = next_link(response.headers());
            let total = total_count(response.headers());
            let has_link = response.headers().contains_key(header::LINK);
            let batch: Vec<T> = response
                .json()
                .await
                .map_err(|source| self.decode_error(source))?;
            let empty = batch.is_empty();
            items.extend(batch);
            if empty || total.is_some_and(|total| items.len() >= total) {
                complete = true;
                break;
            }
            match next {
                Some(next) if same_origin(&next, first) => url = next,
                // The token goes with every page, so it never follows a link
                // to another origin or to `http`: Forgejo builds `Link` from
                // its `ROOT_URL`, which may name either.
                Some(_) => url = with_page(first, page + 1),
                None if has_link => {
                    complete = true;
                    break;
                }
                None => url = with_page(first, page + 1),
            }
        }
        if !complete {
            warn!(
                provider = self.label,
                first,
                max_pages,
                items = items.len(),
                "Listing truncated at its page limit"
            );
        }
        Ok(Some(items))
    }

    fn decode_error(&self, source: reqwest::Error) -> SourceControlError {
        SourceControlError::Decode {
            label: self.label,
            source: Box::new(source),
        }
    }
}

/// Whether `a` and `b` share a scheme, host and port.
fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// `first` asking for `page`, replacing any `page` it already names.
fn with_page(first: &str, page: usize) -> String {
    let (base, query) = first.split_once('?').unwrap_or((first, ""));
    let mut pairs: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with("page="))
        .collect();
    let page = format!("page={page}");
    pairs.push(&page);
    format!("{base}?{}", pairs.join("&"))
}

/// The `rel="next"` target of a `Link` header.
fn next_link(headers: &header::HeaderMap) -> Option<String> {
    let link = headers.get(header::LINK)?.to_str().ok()?;
    link.split(',').find_map(|part| {
        let (target, params) = part.split_once(';')?;
        params
            .split(';')
            .any(|param| param.trim() == "rel=\"next\"")
            .then(|| {
                target
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
    })
}

fn total_count(headers: &header::HeaderMap) -> Option<usize> {
    headers
        .get("x-total-count")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn retry_after(response: &Response) -> Option<Duration> {
    let seconds: u64 = response
        .headers()
        .get(header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds))
}

/// Read at most `limit` bytes of `response`'s body, never buffering past it.
///
/// A body that stops early, fails mid-stream or is not UTF-8 degrades to what
/// arrived: the status it accompanies is the part a reader acts on.
pub async fn read_body_prefix(mut response: Response, limit: usize) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(limit - buf.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::extract::{Query, State};
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::get;

    use super::*;

    fn rest() -> Rest {
        let timeouts = HttpTimeouts {
            connect: Duration::from_secs(5),
            total: Duration::from_secs(5),
        };
        Rest::new(
            http_client(timeouts, "test", None, Redirects::WithinOrigin).unwrap(),
            "Forgejo",
            "token",
        )
    }

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{addr}")
    }

    #[derive(serde::Deserialize)]
    struct Page {
        page: Option<usize>,
    }

    #[tokio::test]
    async fn pages_follow_the_link_header_past_a_short_page() {
        // Three pages of 2, 1 and 2 items: a short page is not the end.
        let base = serve(Router::new().route(
            "/items",
            get(|Query(q): Query<Page>, headers: HeaderMap| async move {
                let host = headers["host"].to_str().unwrap().to_string();
                let page = q.page.unwrap_or(1);
                let items: Vec<usize> = match page {
                    1 => vec![1, 2],
                    2 => vec![3],
                    _ => vec![4, 5],
                };
                let link = if page < 3 {
                    format!("<http://{host}/items?page={}>; rel=\"next\"", page + 1)
                } else {
                    format!("<http://{host}/items?page=1>; rel=\"first\"")
                };
                ([("link", link)], axum::Json(items))
            }),
        ))
        .await;
        let items: Vec<usize> = rest()
            .get_pages(&format!("{base}/items"), "application/json", None, 10)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(items, vec![1, 2, 3, 4, 5]);
    }

    #[tokio::test]
    async fn a_link_to_another_origin_is_not_followed_with_the_token() {
        // `ROOT_URL` names an `http` origin that is not the one asked.
        let base = serve(Router::new().route(
            "/items",
            get(|Query(q): Query<Page>, headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "token secret");
                let page = q.page.unwrap_or(1);
                let items: Vec<usize> = if page <= 2 { vec![page] } else { Vec::new() };
                let link = format!(
                    "<http://internal.example/items?page={}>; rel=\"next\"",
                    page + 1
                );
                ([("link", link)], axum::Json(items))
            }),
        ))
        .await;
        let items: Vec<usize> = rest()
            .get_pages(
                &format!("{base}/items"),
                "application/json",
                Some("secret"),
                10,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(items, vec![1, 2]);
        assert!(same_origin("https://h:443/a", "https://h/b"));
        assert!(!same_origin("http://h/a", "https://h/a"));
    }

    #[tokio::test]
    async fn pages_without_a_link_header_stop_at_the_total_count() {
        let base = serve(Router::new().route(
            "/items",
            get(|Query(q): Query<Page>| async move {
                let page = q.page.unwrap_or(1);
                let items: Vec<usize> = if page <= 2 { vec![page] } else { vec![99] };
                ([("x-total-count", "2")], axum::Json(items))
            }),
        ))
        .await;
        let items: Vec<usize> = rest()
            .get_pages(
                &format!("{base}/items?limit=1"),
                "application/json",
                None,
                10,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(items, vec![1, 2]);
    }

    #[tokio::test]
    async fn a_throttled_request_is_retried_and_then_reported() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base = serve(
            Router::new()
                .route(
                    "/x",
                    get(|State(hits): State<Arc<AtomicUsize>>| async move {
                        if hits.fetch_add(1, Ordering::SeqCst) < 2 {
                            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")]).into_response()
                        } else {
                            "ok".into_response()
                        }
                    }),
                )
                .route(
                    "/always",
                    get(|| async {
                        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3600")]).into_response()
                    }),
                )
                .with_state(hits.clone()),
        )
        .await;
        let retrying = rest().retrying_throttled();
        let body = retrying
            .get_text(&format!("{base}/x"), "*/*", None)
            .await
            .unwrap();
        assert_eq!(body.as_deref(), Some("ok"));
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        // Without retries the wait the host asked for is reported, not slept.
        let err = rest()
            .get_text(&format!("{base}/always"), "*/*", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SourceControlError::RateLimited {
                retry_at: Some(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_forbidden_answer_with_a_spent_quota_is_a_rate_limit() {
        let base = serve(
            Router::new()
                .route(
                    "/quota",
                    get(|| async {
                        (
                            StatusCode::FORBIDDEN,
                            [
                                ("x-ratelimit-remaining", "0"),
                                ("x-ratelimit-reset", "4102444800"),
                            ],
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/secondary",
                    get(|| async {
                        (StatusCode::FORBIDDEN, [("retry-after", "60")]).into_response()
                    }),
                )
                .route(
                    "/refused",
                    get(|| async {
                        (StatusCode::FORBIDDEN, [("x-ratelimit-remaining", "4999")]).into_response()
                    }),
                ),
        )
        .await;

        let err = rest()
            .get_text(&format!("{base}/quota"), "*/*", None)
            .await
            .unwrap_err();
        let SourceControlError::RateLimited { retry_at, .. } = err else {
            panic!("expected a rate limit, got {err:?}");
        };
        assert_eq!(retry_at.map(|at| at.timestamp()), Some(4_102_444_800));

        let err = rest()
            .get_text(&format!("{base}/secondary"), "*/*", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SourceControlError::RateLimited {
                retry_at: Some(_),
                ..
            }
        ));

        let err = rest()
            .get_text(&format!("{base}/refused"), "*/*", None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SourceControlError::Unauthorized { status: 403, .. }
        ));
    }

    #[tokio::test]
    async fn a_redirect_to_another_origin_is_the_answer() {
        let reached = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reached);
        let internal = serve(Router::new().route(
            "/internal",
            get(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                async { (StatusCode::INTERNAL_SERVER_ERROR, "internal-body").into_response() }
            }),
        ))
        .await;
        let location = format!("{internal}/internal");
        let host = serve(Router::new().route(
            "/api/v1/version",
            get(move || {
                let location = location.clone();
                async move { (StatusCode::FOUND, [("location", location)]).into_response() }
            }),
        ))
        .await;

        let result = rest()
            .get_json::<serde_json::Value>(
                &format!("{host}/api/v1/version"),
                "application/json",
                None,
            )
            .await;

        match result {
            Err(SourceControlError::Status { status, body, .. }) => {
                assert_eq!(status, 302, "{body}");
                assert!(!body.contains("internal-body"), "{body}");
            }
            other => panic!("expected the host's own 302, got {other:?}"),
        }
        assert_eq!(reached.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_redirect_within_the_origin_is_followed() {
        let host = serve(
            Router::new()
                .route(
                    "/api/v1/repos/old/name",
                    get(|| async {
                        (
                            StatusCode::MOVED_PERMANENTLY,
                            [("location", "/api/v1/repos/new/name")],
                        )
                            .into_response()
                    }),
                )
                .route(
                    "/api/v1/repos/new/name",
                    get(|| async { axum::Json(serde_json::json!({ "name": "name" })) }),
                ),
        )
        .await;

        let moved = rest()
            .get_json::<serde_json::Value>(
                &format!("{host}/api/v1/repos/old/name"),
                "application/json",
                None,
            )
            .await;

        match moved {
            Ok(Some(moved)) => assert_eq!(moved["name"], "name"),
            other => panic!("expected the moved repository, got {other:?}"),
        }
    }

    #[test]
    fn the_next_link_is_found_among_others() {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::LINK,
            "<https://h/a?page=3>; rel=\"last\", <https://h/a?page=2>; rel=\"next\""
                .parse()
                .unwrap(),
        );
        assert_eq!(next_link(&headers).as_deref(), Some("https://h/a?page=2"));
        assert_eq!(
            with_page("https://h/a?limit=50&page=1", 2),
            "https://h/a?limit=50&page=2"
        );
    }
}
