//! Task secret persistence: `secrets` rows with `scope = 'task'`, and the
//! `secret_audit_events` row each write and removal leaves.

use sqlx::{AssertSqlSafe, PgConnection};

use super::dao::SECRET_COLUMNS;
use super::models::{EncryptedSecretValue, SecretRecord};
use moatless_core::db::DbPool;

/// A task secret row: the shared columns plus the task-only ones.
#[derive(sqlx::FromRow, Debug, Clone)]
pub(crate) struct TaskSecretRow {
    #[sqlx(flatten)]
    pub record: SecretRecord,
    pub lifetime: String,
    pub first_used_turn: Option<i32>,
    pub uses: i32,
}

const TASK_SECRET_COLUMNS: &str = "lifetime, first_used_turn, uses";

#[derive(Clone, Copy)]
pub(crate) struct TaskSecretInsert<'a> {
    pub id: &'a str,
    pub task_id: &'a str,
    pub key: &'a str,
    pub lifetime: &'a str,
    pub value: &'a EncryptedSecretValue,
    pub actor_id: &'a str,
}

/// One `moat secret run` reaching for `keys` on `task_id`.
pub(crate) struct TaskSecretUse<'a> {
    pub task_id: &'a str,
    pub keys: &'a [String],
    /// The Turn in flight, recorded as `first_used_turn` on a first use.
    pub turn: Option<i32>,
    pub actor_id: &'a str,
    /// The lifetimes this use deletes, audited with the result `used`.
    pub deletes: &'a [&'a str],
}

pub(crate) struct PgTaskSecretDao(pub(crate) DbPool);

impl PgTaskSecretDao {
    /// Replace `key` on the Task with a fresh row, so a re-saved value starts
    /// unused. One transaction: the old value is never gone without the new.
    pub(crate) async fn replace(
        &self,
        input: TaskSecretInsert<'_>,
    ) -> Result<TaskSecretRow, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        sqlx::query("DELETE FROM secrets WHERE scope = 'task' AND task_id = $1 AND key = $2")
            .bind(input.task_id)
            .bind(input.key)
            .execute(&mut *tx)
            .await?;
        let row = insert(&mut tx, &input)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        tx.commit().await?;
        Ok(row)
    }

    /// Save `key` on the Task, or `None`, having written nothing, when the
    /// Task already holds it.
    pub(crate) async fn create(
        &self,
        input: TaskSecretInsert<'_>,
    ) -> Result<Option<TaskSecretRow>, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let row = insert(&mut tx, &input).await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Every task secret of `task_id`, by key.
    pub(crate) async fn list(&self, task_id: &str) -> Result<Vec<TaskSecretRow>, sqlx::Error> {
        sqlx::query_as::<_, TaskSecretRow>(AssertSqlSafe(format!(
            "SELECT {SECRET_COLUMNS}, {TASK_SECRET_COLUMNS} FROM secrets \
             WHERE scope = 'task' AND task_id = $1 ORDER BY key ASC"
        )))
        .bind(task_id)
        .fetch_all(&self.0)
        .await
    }

    /// Record one use of each key and delete the rows whose lifetime `deletes`
    /// names, in one transaction, returning each row as `open` read it first.
    /// A missing key (the inner `Err`) or a failed `open` records nothing: a
    /// run that cannot start must not spend a `once` secret.
    pub(crate) async fn take<T, E: From<sqlx::Error>>(
        &self,
        input: TaskSecretUse<'_>,
        open: impl Fn(&TaskSecretRow) -> Result<T, E>,
    ) -> Result<Result<Vec<T>, Vec<String>>, E> {
        let TaskSecretUse {
            task_id,
            keys,
            turn,
            actor_id,
            deletes,
        } = input;
        let mut tx = self.0.begin().await?;
        let rows = sqlx::query_as::<_, TaskSecretRow>(AssertSqlSafe(format!(
            "SELECT {SECRET_COLUMNS}, {TASK_SECRET_COLUMNS} FROM secrets \
             WHERE scope = 'task' AND task_id = $1 AND key = ANY($2) \
             ORDER BY key ASC FOR UPDATE"
        )))
        .bind(task_id)
        .bind(keys)
        .fetch_all(&mut *tx)
        .await?;
        let missing: Vec<String> = keys
            .iter()
            .filter(|key| !rows.iter().any(|row| &row.record.key == *key))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Ok(Err(missing));
        }
        let opened = rows.iter().map(open).collect::<Result<Vec<T>, E>>()?;
        let ids: Vec<&str> = rows.iter().map(|row| row.record.id.as_str()).collect();
        sqlx::query(
            "UPDATE secrets SET uses = uses + 1, last_used_at = now(), \
                    first_used_turn = COALESCE(first_used_turn, $2) \
              WHERE id = ANY($1)",
        )
        .bind(&ids)
        .bind(turn)
        .execute(&mut *tx)
        .await?;
        let used: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.record.id.as_str(), row.record.key.as_str()))
            .collect();
        audit(&mut tx, actor_id, "use", "success", &used, task_id).await?;
        let gone: Vec<(&str, &str)> = rows
            .iter()
            .filter(|row| deletes.contains(&row.lifetime.as_str()))
            .map(|row| (row.record.id.as_str(), row.record.key.as_str()))
            .collect();
        if !gone.is_empty() {
            let gone_ids: Vec<&str> = gone.iter().map(|(id, _)| *id).collect();
            sqlx::query("DELETE FROM secrets WHERE id = ANY($1)")
                .bind(&gone_ids)
                .execute(&mut *tx)
                .await?;
            audit(&mut tx, "system", "delete", "used", &gone, task_id).await?;
        }
        tx.commit().await?;
        Ok(Ok(opened))
    }
}

/// Insert `input` and its `create` audit row, or `None` when the Task already
/// holds the key.
async fn insert(
    conn: &mut PgConnection,
    input: &TaskSecretInsert<'_>,
) -> Result<Option<TaskSecretRow>, sqlx::Error> {
    let row = sqlx::query_as::<_, TaskSecretRow>(AssertSqlSafe(format!(
        r#"INSERT INTO secrets (
               id, scope, owner_user_id, task_id, key, kind, lifetime,
               value_ciphertext, encryption_nonce, encrypted_data_key,
               kms_key_id, encryption_version,
               created_by, updated_by, created_at, updated_at, version
           )
           VALUES ($1, 'task', NULL, $2, $3, 'env', $4, $5, $6, $7, $8, $9,
                   $10, $10, now(), now(), 1)
           ON CONFLICT (scope, COALESCE(owner_user_id, task_id, ''), key) DO NOTHING
           RETURNING {SECRET_COLUMNS}, {TASK_SECRET_COLUMNS}"#
    )))
    .bind(input.id)
    .bind(input.task_id)
    .bind(input.key)
    .bind(input.lifetime)
    .bind(&input.value.value_ciphertext)
    .bind(&input.value.encryption_nonce)
    .bind(&input.value.encrypted_data_key)
    .bind(&input.value.kms_key_id)
    .bind(input.value.encryption_version)
    .bind(input.actor_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = &row {
        audit(
            conn,
            input.actor_id,
            "create",
            "success",
            &[(row.record.id.as_str(), input.key)],
            input.task_id,
        )
        .await?;
    }
    Ok(row)
}

/// Delete `task_id`'s task secrets on `conn`, the `turn` ones first used in
/// `turn` alone when it is given, each with a `delete` audit row whose result
/// is `reason`. Returns how many went.
pub(crate) async fn remove(
    conn: &mut PgConnection,
    task_id: &str,
    turn: Option<i32>,
    reason: &str,
) -> Result<u64, sqlx::Error> {
    let removed = sqlx::query(
        r#"WITH gone AS (
               DELETE FROM secrets
                WHERE scope = 'task' AND task_id = $1
                  AND ($2::integer IS NULL
                       OR (lifetime = 'turn' AND first_used_turn = $2))
            RETURNING id, key
           )
           INSERT INTO secret_audit_events
               (id, secret_id, actor_id, action, scope_type, scope_id, key, result, created_at)
           SELECT gen_random_uuid()::text, id, 'system', 'delete', 'task', $1, key, $3, now()
             FROM gone"#,
    )
    .bind(task_id)
    .bind(turn)
    .bind(reason)
    .execute(conn)
    .await?;
    Ok(removed.rows_affected())
}

/// One audit row per `(secret id, key)`, in the caller's transaction.
async fn audit(
    conn: &mut PgConnection,
    actor_id: &str,
    action: &str,
    result: &str,
    secrets: &[(&str, &str)],
    task_id: &str,
) -> Result<(), sqlx::Error> {
    if secrets.is_empty() {
        return Ok(());
    }
    let (ids, keys): (Vec<&str>, Vec<&str>) = secrets.iter().copied().unzip();
    sqlx::query(
        r#"INSERT INTO secret_audit_events
               (id, secret_id, actor_id, action, scope_type, scope_id, key, result, created_at)
           SELECT gen_random_uuid()::text, s.id, $3, $4, 'task', $5, s.key, $6, now()
             FROM UNNEST($1::text[], $2::text[]) AS s(id, key)"#,
    )
    .bind(&ids)
    .bind(&keys)
    .bind(actor_id)
    .bind(action)
    .bind(task_id)
    .bind(result)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "task_dao_tests.rs"]
mod db_tests;
