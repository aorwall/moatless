//! The preview-host gate: a `task-id--slug` hostname is reachable only by a
//! scope that may see that task.

use crate::auth::error::AuthError;
use moatless_types::access_control::ScopeContext;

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
