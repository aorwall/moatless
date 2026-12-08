//! [`rewrite_workspace_ids`] against a real database.

use sqlx::PgPool;

use super::rewrite_workspace_ids;

async fn credential(pool: &PgPool, id: &str, workspace_id: &str, provider: &str) {
    sqlx::query(
        "INSERT INTO workspace_credentials (id, workspace_id, provider, value_ciphertext, \
         encryption_nonce, encrypted_data_key, kms_key_id, created_by, updated_by) \
         VALUES ($1, $2, $3, '', '', '', 'k', 'u', 'u')",
    )
    .bind(id)
    .bind(workspace_id)
    .bind(provider)
    .execute(pool)
    .await
    .unwrap();
}

async fn held_by(pool: &PgPool, workspace_id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM workspace_credentials WHERE workspace_id = $1 ORDER BY id")
        .bind(workspace_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn references_move_once_and_a_clash_stays_behind(pool: PgPool) {
    credential(&pool, "c-moves", "ws_old", "anthropic").await;
    credential(&pool, "c-clashes", "ws_old", "openai").await;
    credential(&pool, "c-held", "ws_new", "openai").await;
    sqlx::query(
        "INSERT INTO memory_entries (entry_id, scope_kind, scope_id, key, summary) \
         VALUES ('m1', 'workspace', 'ws_old', 'k', 's')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_listing_changes (position, workspace_id) VALUES (1, 'ws_old')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let renamed = [("ws_old".to_string(), "ws_new".to_string())];

    let moved = rewrite_workspace_ids(&pool, &renamed).await.unwrap();

    assert_eq!(moved, 2, "one credential and the memory entry");
    assert_eq!(held_by(&pool, "ws_new").await, ["c-held", "c-moves"]);
    assert_eq!(
        held_by(&pool, "ws_old").await,
        ["c-clashes"],
        "the new id already holds an openai credential"
    );
    let scope: String = sqlx::query_scalar("SELECT scope_id FROM memory_entries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(scope, "ws_new");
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
