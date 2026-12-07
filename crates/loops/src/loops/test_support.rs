//! Loop row fixtures for a DB-backed test, so no test names the private store.

use moatless_core::db::DbPool;
use moatless_types::loops::SubscriptionMatch;

use crate::loops::operations::Loops;

/// Activate a Loop under `run_as_user_id` without resolving that login: a
/// fixture names a symbolic runner it never creates.
pub async fn activate_loop(
    db: &DbPool,
    loop_id: &str,
    run_as_user_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query("UPDATE loop_configs SET run_as_user_id = $2 WHERE loop_id = $1")
        .bind(loop_id)
        .bind(run_as_user_id)
        .execute(db)
        .await?;
    let activated = sqlx::query("UPDATE loops SET active = true WHERE id = $1 AND deleted = false")
        .bind(loop_id)
        .execute(db)
        .await?;
    Ok(activated.rows_affected() > 0)
}

/// Write the Subscription Loop an inbound Adapter test delivers events against.
pub async fn upsert_subscription(
    loops: &Loops,
    subscription: &SubscriptionMatch,
) -> Result<SubscriptionMatch, sqlx::Error> {
    loops.store().upsert_subscription(subscription).await
}

/// Insert a manual Loop on `workspace_id`, which git sync never reconciles.
pub async fn insert_manual_loop(
    db: &DbPool,
    loop_id: &str,
    name: &str,
    workspace_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO loops (id, name, kind, active, scope, created_by, owner_user_id) \
         VALUES ($1, $2, 'adapter_event', true, 'user', 'user-1', 'user-1')",
    )
    .bind(loop_id)
    .bind(name)
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO loop_configs (loop_id, workspace_id, routing_mode, agent_profile) \
         VALUES ($1, $2, 'by_subject', 'claude-code')",
    )
    .bind(loop_id)
    .bind(workspace_id)
    .execute(db)
    .await?;
    Ok(())
}
