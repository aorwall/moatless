//! [`LifecycleDao::load`]'s read of the Task's Seal, gated on `db-tests`.

use super::dao::{LifecycleDao, PgLifecycleDao};
use super::ids::TaskId;
use super::test_support::seed_bare_task;
use sqlx::PgPool;

#[sqlx::test]
async fn load_reads_the_sealed_profile_off_the_tasks_access(pool: PgPool) {
    seed_bare_task(&pool, "t1", "open").await;
    let store = PgLifecycleDao::new(pool.clone());
    let cases = [
        (
            serde_json::json!({"profile": "prod", "sealed": {}}),
            Some("prod"),
        ),
        (serde_json::json!({"profile": null, "sealed": {}}), Some("")),
        (serde_json::json!({"profile": "dev", "sealed": null}), None),
    ];
    for (access, expected) in cases {
        sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = 't1'")
            .bind(&access)
            .execute(&pool)
            .await
            .unwrap();
        let intent = store.load(&TaskId::new("t1")).await.unwrap();
        let profile = intent.expect("task exists").sealed_profile;
        assert_eq!(profile.as_deref(), expected, "{access}");
    }
}
