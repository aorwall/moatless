//! A Turn that continues a session keeps the session's system prompt.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// A backend whose `get_system_prompt` returns `prompt-<n>` on its n-th call,
/// or fails when `fail` is set.
struct PromptBackend {
    calls: AtomicUsize,
    fail: bool,
}

#[async_trait]
impl BackendClient for PromptBackend {
    async fn get_system_prompt(&self, _task_id: &str) -> Result<String, Status> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(Status::unavailable("down"));
        }
        Ok(format!("prompt-{n}"))
    }
}

fn backend(fail: bool) -> PromptBackend {
    PromptBackend {
        calls: AtomicUsize::new(0),
        fail,
    }
}

#[tokio::test]
async fn a_continued_session_reuses_the_prompt_it_started_with() {
    let backend = backend(false);
    let cache = RwLock::new(None);

    let first = session_system_prompt(&backend, "t", &cache, true).await;
    let resumed = session_system_prompt(&backend, "t", &cache, true).await;

    assert_eq!(first.as_deref(), Some("prompt-0"));
    assert_eq!(resumed.as_deref(), Some("prompt-0"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_new_session_fetches_and_replaces_the_cached_prompt() {
    let backend = backend(false);
    let cache = RwLock::new(Some("old".to_string()));

    let fresh = session_system_prompt(&backend, "t", &cache, false).await;
    let resumed = session_system_prompt(&backend, "t", &cache, true).await;

    assert_eq!(fresh.as_deref(), Some("prompt-0"));
    assert_eq!(resumed.as_deref(), Some("prompt-0"));
}

#[tokio::test]
async fn a_failed_fetch_falls_back_to_the_cached_prompt() {
    let backend = backend(true);
    let cache = RwLock::new(Some("cached".to_string()));

    let prompt = session_system_prompt(&backend, "t", &cache, false).await;

    assert_eq!(prompt.as_deref(), Some("cached"));
}
