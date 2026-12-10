//! The preview-host gate: a `task-id--slug` hostname is reachable only by a
//! scope that may see that task.

use crate::auth::error::AuthError;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::{AUTHORIZATION, COOKIE};
use moatless_types::access_control::ScopeContext;
use moatless_types::sandbox::{API_KEY_PREFIX, PREVIEW_COOKIE_PREFIX};

/// The preview-URL session gate: when `forwarded_host` names a preview host,
/// `Forbidden` unless `scope_ctx` may reach its task.
///
/// A non-preview host (or none) passes without consulting the port.
pub(super) async fn enforce_preview_access(
    preview_access: &dyn moatless_core::http_auth::PreviewAccess,
    scope_ctx: &ScopeContext,
    forwarded_host: Option<&str>,
) -> Result<(), AuthError> {
    let Some(host) = forwarded_host else {
        return Ok(());
    };
    let Some(task_id) = extract_task_id_from_hostname(host) else {
        return Ok(());
    };
    if !moatless_types::task::is_valid_task_id(task_id) {
        return Err(AuthError::Forbidden);
    }
    if preview_access.may_access_task(task_id, scope_ctx).await {
        Ok(())
    } else {
        Err(AuthError::Forbidden)
    }
}

/// The request's `Cookie` and `Authorization` that a preview's server may see.
///
/// The edge copies these over the request's own (`authResponseHeaders`) and
/// removes one missing here, so the viewer's session and API key stop at the
/// edge rather than reach a pod where the agent runs under the proxy's uid.
pub(super) fn upstream_credentials(headers: &HeaderMap) -> HeaderMap {
    let mut kept = HeaderMap::new();
    let cookies = headers
        .get_all(COOKIE)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b';'))
        .map(<[u8]>::trim_ascii)
        .filter(|pair| pair.starts_with(PREVIEW_COOKIE_PREFIX.as_bytes()))
        .collect::<Vec<_>>()
        .join(&b"; "[..]);
    if !cookies.is_empty()
        && let Ok(value) = HeaderValue::from_bytes(&cookies)
    {
        kept.insert(COOKIE, value);
    }
    for value in headers.get_all(AUTHORIZATION) {
        if !presents_api_key(value) {
            kept.append(AUTHORIZATION, value.clone());
        }
    }
    kept
}

/// Whether `value` is a Moatless API key rather than a credential of the
/// previewed server's own. One that is not text is treated as a key.
fn presents_api_key(value: &HeaderValue) -> bool {
    let Ok(value) = value.to_str() else {
        return true;
    };
    value
        .trim_start()
        .split_once(' ')
        .is_some_and(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer") && token.trim_start().starts_with(API_KEY_PREFIX)
        })
}

/// The task id in a `{task_id}--{port}.{proxy_domain}` host, or `None` when the
/// host is not a preview host.
///
/// Splits on the last `--`, as the pod's `preview_proxy::upstream_port` does:
/// the two must name the same task.
fn extract_task_id_from_hostname(host: &str) -> Option<&str> {
    let first_segment = host.split('.').next()?;
    first_segment.rsplit_once("--").map(|(task_id, _)| task_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A `PreviewAccess` that answers with a fixed verdict and counts its calls,
    /// so a test can assert both the returned decision and whether the gate
    /// consulted the port at all.
    struct FakePreviewAccess {
        allow: bool,
        calls: AtomicUsize,
    }

    impl FakePreviewAccess {
        fn new(allow: bool) -> Self {
            Self {
                allow,
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl moatless_core::http_auth::PreviewAccess for FakePreviewAccess {
        async fn may_access_task(&self, _task_id: &str, _ctx: &ScopeContext) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.allow
        }
    }

    fn scope_ctx() -> ScopeContext {
        ScopeContext::user("user-1")
    }

    #[tokio::test]
    async fn preview_gate_denies_task_the_scope_cannot_see() {
        let access = FakePreviewAccess::new(false);
        let result = enforce_preview_access(
            &access,
            &scope_ctx(),
            Some("task-1--abc.preview.example.com"),
        )
        .await;
        assert!(matches!(result, Err(AuthError::Forbidden)));
        assert_eq!(access.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preview_gate_allows_task_the_scope_can_see() {
        let access = FakePreviewAccess::new(true);
        let result = enforce_preview_access(
            &access,
            &scope_ctx(),
            Some("task-1--abc.preview.example.com"),
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(access.calls.load(Ordering::SeqCst), 1);
    }

    /// A malformed task id in a preview host would make this gate and the pod's
    /// proxy disagree on the task, so it is refused without a lookup.
    #[tokio::test]
    async fn preview_host_with_a_malformed_task_id_is_refused_without_a_lookup() {
        for host in [
            "--3000.preview.example.com",
            "a--b--3000.preview.example.com",
            "Task-1--3000.preview.example.com",
        ] {
            let access = FakePreviewAccess::new(true);
            let result = enforce_preview_access(&access, &scope_ctx(), Some(host)).await;
            assert!(matches!(result, Err(AuthError::Forbidden)), "{host} passed");
            assert_eq!(access.calls.load(Ordering::SeqCst), 0);
        }
    }

    fn request(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn only_the_previewed_servers_cookies_pass_the_edge() {
        let kept = upstream_credentials(&request(&[
            ("cookie", "moatless_session=s; __moatless_preview_sid=1"),
            (
                "cookie",
                "_oauth2_proxy=o;__moatless_preview_theme=dark; csrftoken=c",
            ),
        ]));
        assert_eq!(
            kept.get(COOKIE).unwrap(),
            "__moatless_preview_sid=1; __moatless_preview_theme=dark"
        );
    }

    #[test]
    fn a_request_with_no_preview_cookie_passes_no_cookie_header() {
        let kept = upstream_credentials(&request(&[("cookie", "moatless_session=s")]));
        assert!(kept.get(COOKIE).is_none());
    }

    #[test]
    fn an_api_key_stops_at_the_edge_and_another_authorization_passes() {
        let key = format!("bearer  {API_KEY_PREFIX}abc");
        let kept = upstream_credentials(&request(&[("authorization", &key)]));
        assert!(kept.get(AUTHORIZATION).is_none());

        let kept = upstream_credentials(&request(&[("authorization", "Basic dXNlcjpwdw==")]));
        assert_eq!(kept.get(AUTHORIZATION).unwrap(), "Basic dXNlcjpwdw==");
    }

    #[tokio::test]
    async fn non_preview_host_passes_without_consulting_the_port() {
        // A host with no `--` segment is not a preview URL; the gate must not
        // deny it and must not touch the port.
        let access = FakePreviewAccess::new(false);
        let result = enforce_preview_access(&access, &scope_ctx(), Some("app.example.com")).await;
        assert!(result.is_ok());
        assert_eq!(access.calls.load(Ordering::SeqCst), 0);
    }
}
