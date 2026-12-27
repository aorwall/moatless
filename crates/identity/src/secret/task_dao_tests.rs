//! Task secrets against Postgres: a use is recorded and a `once` secret goes
//! with it, each removal deletes only what it ends and is audited, user and
//! global reads never see a task secret, and deleting the Task cascades.

use sqlx::PgPool;

use super::{PgTaskSecretDao, TaskSecretInsert, TaskSecretRow, TaskSecretUse, insert, remove};
use crate::secret::dao::{PgSecretDao, SecretDao};
use crate::secret::models::EncryptedSecretValue;
use moatless_types::access_control::ScopeContext;

async fn task(pool: &PgPool, task_id: &str) {
    sqlx::query(
        "INSERT INTO tasks (task_id, created_at, last_message_at, agent_profile, status, total_cost_usd) \
         VALUES ($1, now(), now(), 'claude', 'open', 0)",
    )
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
}

fn value() -> EncryptedSecretValue {
    EncryptedSecretValue {
        value_ciphertext: vec![1],
        encryption_nonce: vec![2],
        encrypted_data_key: vec![3],
        kms_key_id: "local".to_string(),
        encryption_version: 1,
    }
}

async fn save(dao: &PgTaskSecretDao, task_id: &str, key: &str, lifetime: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let mut conn = dao.0.acquire().await.unwrap();
    PgTaskSecretDao::replace(
        &mut conn,
        TaskSecretInsert {
            id: &id,
            task_id,
            key,
            lifetime,
            value: &value(),
            actor_id: "user-1",
        },
    )
    .await
    .unwrap();
    id
}

async fn keys(dao: &PgTaskSecretDao, task_id: &str) -> Vec<String> {
    dao.list(task_id)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.record.key)
        .collect()
}

async fn audit_results(pool: &PgPool, action: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT key, result FROM secret_audit_events \
          WHERE scope_type = 'task' AND action = $1 ORDER BY key, result",
    )
    .bind(action)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the shape `take` asks of its `open` step"
)]
fn keep(row: &TaskSecretRow) -> Result<TaskSecretRow, sqlx::Error> {
    Ok(row.clone())
}

fn use_of<'a>(task_id: &'a str, keys: &'a [String], turn: Option<i32>) -> TaskSecretUse<'a> {
    TaskSecretUse {
        task_id,
        keys,
        turn,
        actor_id: "user-1",
        deletes: &["once"],
    }
}

#[sqlx::test]
async fn a_use_records_its_turn_and_spends_a_once_secret(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "ONCE", "once").await;
    save(&dao, "t1", "TURN", "turn").await;

    let wanted = vec!["ONCE".to_string(), "TURN".to_string()];
    let taken = dao
        .take(use_of("t1", &wanted, Some(4)), keep)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(taken.len(), 2);
    let left = dao.list("t1").await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].record.key, "TURN");
    assert_eq!(left[0].first_used_turn, Some(4));
    assert_eq!(left[0].uses, 1);
    assert_eq!(
        audit_results(&pool, "delete").await,
        [("ONCE".to_string(), "used".to_string())]
    );
    assert_eq!(audit_results(&pool, "use").await.len(), 2);

    // A later Turn's use keeps the first one's number.
    let turn = vec!["TURN".to_string()];
    dao.take(use_of("t1", &turn, Some(5)), keep)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dao.list("t1").await.unwrap()[0].first_used_turn, Some(4));
}

#[sqlx::test]
async fn a_missing_key_spends_nothing(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "ONCE", "once").await;

    let wanted = vec!["ONCE".to_string(), "ABSENT".to_string()];
    let missing = dao
        .take(use_of("t1", &wanted, Some(1)), keep)
        .await
        .unwrap()
        .unwrap_err();

    assert_eq!(missing, ["ABSENT"]);
    assert_eq!(keys(&dao, "t1").await, ["ONCE"]);
    assert!(audit_results(&pool, "use").await.is_empty());
}

#[sqlx::test]
async fn a_value_that_cannot_be_opened_spends_nothing(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "ONCE", "once").await;

    let wanted = vec!["ONCE".to_string()];
    let failed = dao
        .take(use_of("t1", &wanted, Some(1)), |_| {
            Err::<(), _>(sqlx::Error::Protocol("undecryptable".into()))
        })
        .await;

    assert!(failed.is_err());
    assert_eq!(dao.list("t1").await.unwrap()[0].uses, 0);
    assert!(audit_results(&pool, "use").await.is_empty());
}

#[sqlx::test]
async fn a_task_reads_only_its_own_secrets(pool: PgPool) {
    task(&pool, "t1").await;
    task(&pool, "t2").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "TOKEN", "task").await;
    save(&dao, "t2", "TOKEN", "task").await;

    let wanted = vec!["TOKEN".to_string()];
    let taken = dao
        .take(use_of("t2", &wanted, None), keep)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(dao.list("t1").await.unwrap()[0].uses, 0);
    assert!(
        dao.take(use_of("t3", &wanted, None), keep)
            .await
            .unwrap()
            .is_err()
    );
}

#[sqlx::test]
async fn a_turn_end_removes_only_the_turn_secrets_it_first_used(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "USED_NOW", "turn").await;
    save(&dao, "t1", "USED_BEFORE", "turn").await;
    save(&dao, "t1", "UNUSED", "turn").await;
    save(&dao, "t1", "KEPT", "task").await;
    dao.take(use_of("t1", &["USED_BEFORE".to_string()], Some(2)), keep)
        .await
        .unwrap()
        .unwrap();
    dao.take(
        use_of("t1", &["USED_NOW".to_string(), "KEPT".to_string()], Some(3)),
        keep,
    )
    .await
    .unwrap()
    .unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let removed = remove(&mut conn, "t1", Some(3), "turn_ended")
        .await
        .unwrap();

    assert_eq!(removed, 1);
    assert_eq!(keys(&dao, "t1").await, ["KEPT", "UNUSED", "USED_BEFORE"]);
    assert_eq!(
        audit_results(&pool, "delete").await,
        [("USED_NOW".to_string(), "turn_ended".to_string())]
    );
}

#[sqlx::test]
async fn a_settle_or_close_removes_every_secret_of_the_task(pool: PgPool) {
    task(&pool, "t1").await;
    task(&pool, "t2").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "A", "task").await;
    save(&dao, "t1", "B", "turn").await;
    save(&dao, "t2", "A", "task").await;

    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(remove(&mut conn, "t1", None, "settled").await.unwrap(), 2);

    assert!(keys(&dao, "t1").await.is_empty());
    assert_eq!(keys(&dao, "t2").await, ["A"]);
    assert_eq!(audit_results(&pool, "delete").await.len(), 2);
}

#[sqlx::test]
async fn a_resave_replaces_the_value_and_starts_unused(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    let first = save(&dao, "t1", "TOKEN", "task").await;
    dao.take(use_of("t1", &["TOKEN".to_string()], Some(1)), keep)
        .await
        .unwrap()
        .unwrap();

    let second = save(&dao, "t1", "TOKEN", "once").await;

    let rows = dao.list("t1").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(first, second);
    assert_eq!(rows[0].record.id, second);
    assert_eq!((rows[0].uses, rows[0].lifetime.as_str()), (0, "once"));
}

#[sqlx::test]
async fn a_create_leaves_a_held_key_alone(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    let first = save(&dao, "t1", "TOKEN", "task").await;

    let mut conn = pool.acquire().await.unwrap();
    let value = value();
    let mut insert = TaskSecretInsert {
        id: "second",
        task_id: "t1",
        key: "TOKEN",
        lifetime: "turn",
        value: &value,
        actor_id: "user-1",
    };
    assert!(
        PgTaskSecretDao::create(&mut conn, insert)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(dao.list("t1").await.unwrap()[0].record.id, first);
    assert_eq!(audit_results(&pool, "create").await.len(), 1);

    insert.key = "OTHER";
    assert!(
        PgTaskSecretDao::create(&mut conn, insert)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(keys(&dao, "t1").await, ["OTHER", "TOKEN"]);
    assert_eq!(audit_results(&pool, "create").await.len(), 2);
}

#[sqlx::test]
async fn user_and_global_reads_never_see_a_task_secret(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    let id = save(&dao, "t1", "TOKEN", "task").await;
    let secrets = PgSecretDao(pool.clone());
    #[expect(clippy::disallowed_methods, reason = "a test acting as the system")]
    let ctx = ScopeContext::system();

    assert!(secrets.list(&ctx, None).await.unwrap().is_empty());
    assert!(secrets.find_by_id(&id, &ctx).await.unwrap().is_none());
    for scope in ["user", "global"] {
        assert!(
            secrets
                .find_by_key(scope, None, "TOKEN")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[sqlx::test]
async fn deleting_the_task_deletes_its_secrets(pool: PgPool) {
    task(&pool, "t1").await;
    let dao = PgTaskSecretDao(pool.clone());
    save(&dao, "t1", "TOKEN", "task").await;

    sqlx::query("DELETE FROM tasks WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();

    assert!(keys(&dao, "t1").await.is_empty());
}

#[sqlx::test]
async fn replaces_that_race_report_the_taken_key(pool: PgPool) {
    task(&pool, "t1").await;
    let value = value();
    let input = |id| TaskSecretInsert {
        id,
        task_id: "t1",
        key: "API_KEY",
        lifetime: "turn",
        value: &value,
        actor_id: "user-1",
    };
    // What the slower replace meets: its delete saw no row, its insert does.
    let mut conn = pool.acquire().await.unwrap();
    insert(&mut conn, &input("first")).await.unwrap();
    let error = insert(&mut conn, &input("second")).await.unwrap_err();
    assert!(
        error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation),
        "{error:?}"
    );
}
