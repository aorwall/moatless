//! [`rewrite_workspace_ids`] against a real database.

use sqlx::PgPool;

use super::rewrite_workspace_ids;

async fn memory(pool: &PgPool, entry_id: &str, workspace_id: &str, key: &str) {
    sqlx::query(
        "INSERT INTO memory_entries (entry_id, scope_kind, scope_id, key, summary) \
         VALUES ($1, 'workspace', $2, $3, 's')",
    )
    .bind(entry_id)
    .bind(workspace_id)
    .bind(key)
    .execute(pool)
    .await
    .unwrap();
}

async fn held_by(pool: &PgPool, workspace_id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT entry_id FROM memory_entries WHERE scope_id = $1 ORDER BY entry_id")
        .bind(workspace_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn references_move_once_and_a_clash_stays_behind(pool: PgPool) {
    memory(&pool, "m-moves", "ws_old", "a").await;
    memory(&pool, "m-clashes", "ws_old", "b").await;
    memory(&pool, "m-held", "ws_new", "b").await;
    sqlx::query(
        "INSERT INTO workspace_listing_changes (position, workspace_id) VALUES (1, 'ws_old')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let renamed = [("ws_old".to_string(), "ws_new".to_string())];

    let moved = rewrite_workspace_ids(&pool, &renamed).await.unwrap();

    assert_eq!(moved, 1, "the one memory entry with no clash");
    assert_eq!(held_by(&pool, "ws_new").await, ["m-held", "m-moves"]);
    assert_eq!(
        held_by(&pool, "ws_old").await,
        ["m-clashes"],
        "the new id already holds an entry under key `b`"
    );
    let change: String = sqlx::query_scalar("SELECT workspace_id FROM workspace_listing_changes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        change, "ws_old",
        "a listing change names the id that changed"
    );
    assert_eq!(rewrite_workspace_ids(&pool, &renamed).await.unwrap(), 0);
}
