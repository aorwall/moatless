//! Settle Scripts: what a person's settle runs before it stops the Sandbox.

use super::*;

/// The settle Scripts a test hands `settle`: records each `on_settle`, reports
/// `started`, and holds `wait_settled` until `release` is notified.
#[derive(Default)]
pub(super) struct SettleRecorder {
    started: Vec<String>,
    shared: std::sync::Mutex<Vec<bool>>,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl SettleScripts for SettleRecorder {
    async fn on_settle(&self, _: &ScopeContext, _: &str, shares_sandbox: bool) -> Vec<String> {
        self.shared.lock().unwrap().push(shares_sandbox);
        self.started.clone()
    }

    async fn wait_settled(&self, _: &str, _: &[String]) {
        self.release.notified().await;
    }
}

/// A `run_on_settle` Script runs before the Sandbox stops: the settle answers
/// at once, and the stop waits for the Script.
#[sqlx::test]
async fn settling_stops_the_sandbox_only_after_its_settle_scripts(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-settle-scripts", USER_1).await;
    follow(&pool, USER_1, "t-settle-scripts").await;
    let scripts = Arc::new(SettleRecorder {
        started: vec!["script-cleanup".to_string()],
        ..SettleRecorder::default()
    });

    sink(&pool)
        .settle(&viewer(USER_1), "t-settle-scripts", scripts.clone())
        .await
        .expect("settle is accepted");

    assert_eq!(*scripts.shared.lock().unwrap(), vec![false]);
    assert_eq!(
        follow_state(&pool, USER_1, "t-settle-scripts")
            .await
            .0
            .as_deref(),
        Some("settled")
    );
    assert_ne!(
        sandbox_intent(&pool, "t-settle-scripts").await,
        Some(("stopped".to_string(), Some("user".to_string()))),
        "the sandbox must outlive the settle script"
    );

    scripts.release.notify_one();
    for _ in 0..50 {
        if sandbox_intent(&pool, "t-settle-scripts").await
            == Some(("stopped".to_string(), Some("user".to_string())))
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the sandbox was not stopped once the settle script finished");
}

/// A Task unsettled while its settle Scripts run is in use again, so the
/// release they were holding back does not stop its Sandbox.
#[sqlx::test]
async fn unsettling_before_the_settle_scripts_end_keeps_the_sandbox(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-settle-undone", USER_1).await;
    follow(&pool, USER_1, "t-settle-undone").await;
    let scripts = Arc::new(SettleRecorder {
        started: vec!["script-cleanup".to_string()],
        ..SettleRecorder::default()
    });
    let sink = sink(&pool);

    sink.settle(&viewer(USER_1), "t-settle-undone", scripts.clone())
        .await
        .expect("settle is accepted");
    sink.unsettle(&viewer(USER_1), "t-settle-undone")
        .await
        .expect("unsettle is accepted");
    scripts.release.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    assert_ne!(
        sandbox_intent(&pool, "t-settle-undone").await,
        Some(("stopped".to_string(), Some("user".to_string()))),
        "an unsettled task's sandbox must not be stopped by the earlier settle"
    );
}
