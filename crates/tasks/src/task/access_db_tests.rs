//! PostgreSQL tests for the stored Task access and its backfill.

use std::sync::Mutex;

use async_trait::async_trait;
use moatless_access::{Profile, TaskAccess};
use sqlx::PgPool;

use super::{AccessCompileError, AccessCompiler, AccessSubject, Compiled, TaskAccesses};
use crate::task::relations::TaskRelation;
use crate::task::test_support::{seed_bare_task, seed_relation};
use moatless_types::task::TaskRelationType;

fn sealed() -> TaskAccess {
    TaskAccess::of_profile(Some(Profile {
        name: "obs",
        sealed: true,
        source_control: Some(&[]),
    }))
}

/// Compiles every Task to [`sealed`], refusing `refused`, and records each
/// subject it was asked about.
struct Recording {
    refused: &'static str,
    seen: Mutex<Vec<AccessSubject>>,
}

#[async_trait]
impl AccessCompiler for Recording {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError> {
        self.seen.lock().expect("lock").push(subject.clone());
        if subject.task_id == self.refused {
            return Err(AccessCompileError::Refused("no profile".into()));
        }
        Ok(Compiled {
            access: sealed(),
            today: None,
        })
    }
}

/// Compiles every Task to [`sealed`], refusing each of `refused`.
struct Refusing {
    refused: &'static [&'static str],
}

#[async_trait]
impl AccessCompiler for Refusing {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError> {
        if self.refused.contains(&subject.task_id.as_str()) {
            return Err(AccessCompileError::Refused("no profile".into()));
        }
        Ok(Compiled {
            access: sealed(),
            today: None,
        })
    }
}

async fn stored(pool: &PgPool, task_id: &str) -> Option<serde_json::Value> {
    sqlx::query_scalar("SELECT access FROM tasks WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .expect("task row")
}

#[sqlx::test]
async fn the_backfill_compiles_each_task_once_closed_or_not_and_leaves_a_refused_one_uncompiled(
    pool: PgPool,
) {
    for (task_id, status) in [
        ("parent", "open"),
        ("child", "open"),
        ("refused", "open"),
        ("closed", "closed"),
    ] {
        seed_bare_task(&pool, task_id, status).await;
    }
    seed_relation(
        &pool,
        &TaskRelation::new(
            "child",
            "parent",
            TaskRelationType::CreatedBy,
            serde_json::json!({}),
        ),
    )
    .await
    .expect("relation");
    assert_eq!(
        stored(&pool, "parent").await,
        None,
        "a new column starts NULL"
    );

    let accesses = TaskAccesses::new(pool.clone());
    let compiler = Recording {
        refused: "refused",
        seen: Mutex::new(Vec::new()),
    };
    let done = accesses
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("no other replica holds the lock");
    assert_eq!((done.stored, done.refused), (3, 1));

    let seen = compiler.seen.lock().expect("lock").clone();
    let child = seen
        .iter()
        .find(|s| s.task_id == "child")
        .expect("child compiled");
    assert_eq!(child.parent_task_id.as_deref(), Some("parent"));
    assert_eq!(child.owner_user_id.as_deref(), Some("user-1"));
    assert!(
        seen.iter().any(|s| s.task_id == "closed"),
        "a closed Task can still be a fork source or a parent"
    );

    for task_id in ["parent", "child", "closed"] {
        assert_eq!(stored(&pool, task_id).await, Some(sealed().to_stored()));
    }
    assert_eq!(stored(&pool, "refused").await, None);

    assert_eq!(
        accesses.of_task("child").await.expect("reads"),
        Some(sealed())
    );
    assert_eq!(
        accesses.of_sandbox("child").await.expect("reads"),
        Some(sealed())
    );
    assert_eq!(accesses.of_sandbox("refused").await.expect("reads"), None);

    let again = accesses
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("the lock was released");
    assert_eq!(
        (again.stored, again.refused),
        (0, 1),
        "a value compiled again unchanged is not written"
    );
}

#[sqlx::test]
async fn a_stored_access_is_never_overwritten(pool: PgPool) {
    seed_bare_task(&pool, "task", "open").await;
    super::super::stored_access_dao::store_access(&pool, "task", &sealed())
        .await
        .expect("first write");
    super::super::stored_access_dao::store_access(&pool, "task", &TaskAccess::open())
        .await
        .expect("second write is a no-op");
    assert_eq!(stored(&pool, "task").await, Some(sealed().to_stored()));
}

/// A closed Task's stored access that no longer reads, as one naming a
/// removed lever, is compiled again; a readable one is kept, and a refused
/// one stays as it was. A refused open one is cleared.
#[sqlx::test]
async fn the_backfill_recompiles_a_stored_access_that_no_longer_reads(pool: PgPool) {
    let mut unreadable = TaskAccess::open().to_stored();
    unreadable["levers"]["tasks.read"] = serde_json::json!("any");
    for task_id in ["stale", "refused", "readable"] {
        seed_bare_task(&pool, task_id, "closed").await;
    }
    seed_bare_task(&pool, "open-refused", "open").await;
    for (task_id, access) in [
        ("stale", &unreadable),
        ("refused", &unreadable),
        ("open-refused", &unreadable),
        ("readable", &TaskAccess::open().to_stored()),
    ] {
        sqlx::query("UPDATE tasks SET access = $2 WHERE task_id = $1")
            .bind(task_id)
            .bind(access)
            .execute(&pool)
            .await
            .expect("store");
    }
    let accesses = TaskAccesses::new(pool.clone());
    assert!(accesses.of_task("stale").await.is_err(), "does not read");

    let compiler = Refusing {
        refused: &["refused", "open-refused"],
    };
    let done = accesses
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("no other replica holds the lock");
    assert_eq!((done.changed, done.stored, done.cleared), (1, 0, 1));
    assert_eq!(stored(&pool, "stale").await, Some(sealed().to_stored()));
    assert_eq!(stored(&pool, "refused").await, Some(unreadable));
    assert_eq!(stored(&pool, "open-refused").await, None);
    assert_eq!(
        stored(&pool, "readable").await,
        Some(TaskAccess::open().to_stored())
    );
}

/// A stored access an older replica writes after the backfill compiles again
/// on its first read, and a readable one is read as stored.
#[sqlx::test]
async fn a_read_compiles_a_stored_access_that_no_longer_reads(pool: PgPool) {
    let mut unreadable = TaskAccess::open().to_stored();
    unreadable["levers"]["tasks.write"] = serde_json::json!("tree");
    seed_bare_task(&pool, "late", "open").await;
    sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = 'late'")
        .bind(&unreadable)
        .execute(&pool)
        .await
        .expect("store");
    let accesses = TaskAccesses::new(pool.clone());
    let compiler = Recording {
        refused: "",
        seen: Mutex::new(Vec::new()),
    };
    let read = accesses
        .stored_compiling("late", &compiler)
        .await
        .expect("reads");
    assert_eq!(read, super::Stored::Compiled(Box::new(sealed())));
    assert_eq!(stored(&pool, "late").await, Some(sealed().to_stored()));
    let again = accesses
        .stored_compiling("late", &compiler)
        .await
        .expect("reads");
    assert_eq!(again, super::Stored::Compiled(Box::new(sealed())));
    assert_eq!(
        compiler.seen.lock().expect("lock").len(),
        1,
        "compiled once"
    );
}

/// `0286` leaves a stored access naming the removed levers readable, and
/// every other lever as it was.
#[sqlx::test]
async fn the_migration_drops_the_removed_levers_from_a_stored_access(pool: PgPool) {
    let mut old = sealed().to_stored();
    old["levers"]["tasks.read"] = serde_json::json!("any");
    old["levers"]["tasks.write"] = serde_json::json!("tree");
    old["levers"]["sourceControl.repositories"] = serde_json::json!("registered");
    seed_bare_task(&pool, "old", "open").await;
    sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = 'old'")
        .bind(&old)
        .execute(&pool)
        .await
        .expect("store");
    let migration = include_str!("../../../core/migrations/0286_drop_retired_task_levers.sql");
    let mut tx = pool.begin().await.expect("begin");
    sqlx::raw_sql(migration)
        .execute(&mut *tx)
        .await
        .expect("migrate");
    tx.commit().await.expect("commit");
    assert_eq!(stored(&pool, "old").await, Some(sealed().to_stored()));
}

/// `0290` leaves a stored access that names the `services` lever readable,
/// and every other lever as it was.
#[sqlx::test]
async fn the_migration_drops_the_services_lever_from_a_stored_access(pool: PgPool) {
    let mut old = sealed().to_stored();
    old["levers"]["services"] = serde_json::json!(["grafana"]);
    assert!(TaskAccess::from_stored(&old).is_err());
    seed_bare_task(&pool, "old", "open").await;
    sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = 'old'")
        .bind(&old)
        .execute(&pool)
        .await
        .expect("store");
    let migration = include_str!("../../../core/migrations/0290_drop_services_task_lever.sql");
    let mut tx = pool.begin().await.expect("begin");
    sqlx::raw_sql(migration)
        .execute(&mut *tx)
        .await
        .expect("migrate");
    tx.commit().await.expect("commit");
    assert_eq!(stored(&pool, "old").await, Some(sealed().to_stored()));
}

/// `0288` rewrites a stored `secrets` word as the scopes it granted, so the
/// access reads again.
#[sqlx::test]
async fn the_migration_rewrites_a_stored_secrets_word_as_its_scopes(pool: PgPool) {
    for task in ["network", "none"] {
        let mut old = sealed().to_stored();
        old["levers"]["secrets"] = serde_json::json!(task);
        seed_bare_task(&pool, task, "open").await;
        sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = $2")
            .bind(&old)
            .bind(task)
            .execute(&pool)
            .await
            .expect("store");
    }
    let migration = include_str!("../../../core/migrations/0288_rewrite_stored_secrets_words.sql");
    let mut tx = pool.begin().await.expect("begin");
    sqlx::raw_sql(migration)
        .execute(&mut *tx)
        .await
        .expect("migrate");
    tx.commit().await.expect("commit");
    for (task, scopes) in [
        ("network", serde_json::json!("any")),
        ("none", serde_json::json!([])),
    ] {
        let read = stored(&pool, task).await.expect("stored");
        assert_eq!(read["levers"]["secrets"], scopes, "{task}");
        assert!(TaskAccess::from_stored(&read).is_ok(), "{task}");
    }
}

#[sqlx::test]
async fn a_sandbox_reads_its_founding_tasks_access_whoever_joined_it_earlier(pool: PgPool) {
    seed_bare_task(&pool, "founder", "open").await;
    super::super::stored_access_dao::store_access(&pool, "founder", &sealed())
        .await
        .expect("store");
    sqlx::query(
        "INSERT INTO tasks (task_id, created_at, last_message_at, agent_profile, repository_id,
               status, total_cost_usd, visibility, created_by, owner_user_id,
               workspace_id, sandbox_id, access)
           VALUES ('joiner', '2000-01-01T00:00:00.000Z', '2000-01-01T00:00:00.000Z',
               'claude-code', 'repo-x', 'open', 0, 'private', 'user-1', 'user-1',
               'ws_repo-x', 'founder', $1)",
    )
    .bind(TaskAccess::open().to_stored())
    .execute(&pool)
    .await
    .expect("an older row on the founder's sandbox");
    let accesses = TaskAccesses::new(pool);
    assert_eq!(
        accesses.of_sandbox("founder").await.expect("reads"),
        Some(sealed())
    );
}

#[sqlx::test]
async fn a_backfill_another_replica_is_running_is_skipped(pool: PgPool) {
    seed_bare_task(&pool, "task", "open").await;
    let mut other = pool.acquire().await.expect("connection");
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(super::BACKFILL_LOCK)
        .fetch_one(&mut *other)
        .await
        .expect("lock");
    assert!(locked);
    let compiler = Recording {
        refused: "",
        seen: Mutex::new(Vec::new()),
    };
    let accesses = TaskAccesses::new(pool.clone());
    assert_eq!(accesses.backfill(&compiler).await.expect("runs"), None);
    assert_eq!(stored(&pool, "task").await, None);
}

#[sqlx::test]
async fn the_backfill_reads_in_batches_and_compiles_past_the_first(pool: PgPool) {
    let total = usize::try_from(super::BACKFILL_BATCH).expect("small") + 2;
    for i in 0..total {
        seed_bare_task(&pool, &format!("task-{i:04}"), "open").await;
    }
    let compiler = Recording {
        refused: "task-0000",
        seen: Mutex::new(Vec::new()),
    };
    let done = TaskAccesses::new(pool.clone())
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("locked");
    assert_eq!((done.stored, done.refused), (total - 1, 1));
    assert_eq!(
        compiler.seen.lock().expect("lock").len(),
        total,
        "each task once: no closed task stored, so no second pass"
    );
}

/// Refuses a Task whose parent has no stored access, as the host's
/// compiler does, and records the order it compiled in.
struct NeedsParent {
    pool: PgPool,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl AccessCompiler for NeedsParent {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError> {
        self.seen
            .lock()
            .expect("lock")
            .push(subject.task_id.clone());
        if let Some(parent) = &subject.parent_task_id
            && stored(&self.pool, parent).await.is_none()
        {
            return Err(AccessCompileError::Refused("parent not computed".into()));
        }
        Ok(Compiled {
            access: sealed(),
            today: None,
        })
    }
}

#[sqlx::test]
async fn open_tasks_compile_before_closed_ones_and_a_child_of_a_closed_parent_still_compiles(
    pool: PgPool,
) {
    for (task_id, status) in [("closed-parent", "closed"), ("open-child", "open")] {
        seed_bare_task(&pool, task_id, status).await;
    }
    seed_relation(
        &pool,
        &TaskRelation::new(
            "open-child",
            "closed-parent",
            TaskRelationType::CreatedBy,
            serde_json::json!({}),
        ),
    )
    .await
    .expect("relation");

    let compiler = NeedsParent {
        pool: pool.clone(),
        seen: Mutex::new(Vec::new()),
    };
    let done = TaskAccesses::new(pool.clone())
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("no other replica holds the lock");

    assert_eq!((done.stored, done.refused), (2, 0));
    assert_eq!(
        compiler.seen.lock().expect("lock").clone(),
        ["open-child", "closed-parent", "open-child"],
        "open first, then closed, then a retry of what waited on a closed parent"
    );
    assert_eq!(
        stored(&pool, "open-child").await,
        Some(sealed().to_stored())
    );
}

#[sqlx::test]
async fn an_ancestry_switching_between_open_and_closed_compiles_in_one_run(pool: PgPool) {
    for (task_id, status) in [
        ("a", "closed"),
        ("b", "open"),
        ("c", "closed"),
        ("d", "open"),
    ] {
        seed_bare_task(&pool, task_id, status).await;
    }
    for (child, parent) in [("b", "a"), ("c", "b"), ("d", "c")] {
        seed_relation(
            &pool,
            &TaskRelation::new(
                child,
                parent,
                TaskRelationType::CreatedBy,
                serde_json::json!({}),
            ),
        )
        .await
        .expect("relation");
    }

    let compiler = NeedsParent {
        pool: pool.clone(),
        seen: Mutex::new(Vec::new()),
    };
    let done = TaskAccesses::new(pool.clone())
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("no other replica holds the lock");

    assert_eq!((done.stored, done.refused), (4, 0));
    assert_eq!(stored(&pool, "d").await, Some(sealed().to_stored()));
}

fn on_profile(name: &'static str) -> TaskAccess {
    TaskAccess::of_profile(Some(Profile {
        name,
        sealed: true,
        source_control: Some(&[]),
    }))
}

/// Compiles a Task to the profile `profiles` names for it, refusing one it
/// names none for, and a child to its parent's stored access, as the meet
/// with a parent allowing fewer profiles does.
struct Configured {
    pool: PgPool,
    profiles: Mutex<std::collections::HashMap<&'static str, &'static str>>,
}

impl Configured {
    fn set(&self, profiles: &[(&'static str, &'static str)]) {
        *self.profiles.lock().expect("lock") = profiles.iter().copied().collect();
    }
}

#[async_trait]
impl AccessCompiler for Configured {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError> {
        if let Some(parent) = &subject.parent_task_id {
            let stored = TaskAccesses::new(self.pool.clone()).stored(parent).await?;
            let super::Stored::Compiled(access) = stored else {
                return Err(AccessCompileError::Refused("parent not computed".into()));
            };
            return Ok(Compiled {
                access: *access,
                today: None,
            });
        }
        let profile = self
            .profiles
            .lock()
            .expect("lock")
            .get(subject.task_id.as_str())
            .copied();
        let Some(profile) = profile else {
            return Err(AccessCompileError::Refused("no profile now allowed".into()));
        };
        Ok(Compiled {
            access: on_profile(profile),
            today: None,
        })
    }
}

/// A config change reaches every open Task at the next start, a child after
/// its parent, and clears one it now refuses; a closed Task keeps its own.
#[sqlx::test]
async fn each_start_recompiles_every_open_task_and_leaves_closed_ones(pool: PgPool) {
    for (task_id, status, created_at) in [
        ("open", "open", "2001-01-01T00:00:00.000Z"),
        ("closed", "closed", "2001-01-01T00:00:00.000Z"),
        ("parent", "open", "2001-01-02T00:00:00.000Z"),
        ("a-child", "open", "2001-01-03T00:00:00.000Z"),
        ("refused", "open", "2001-01-01T00:00:00.000Z"),
    ] {
        seed_bare_task(&pool, task_id, status).await;
        sqlx::query("UPDATE tasks SET created_at = $2 WHERE task_id = $1")
            .bind(task_id)
            .bind(created_at)
            .execute(&pool)
            .await
            .expect("created_at");
    }
    seed_relation(
        &pool,
        &TaskRelation::new(
            "a-child",
            "parent",
            TaskRelationType::CreatedBy,
            serde_json::json!({}),
        ),
    )
    .await
    .expect("relation");
    let accesses = TaskAccesses::new(pool.clone());
    let compiler = Configured {
        pool: pool.clone(),
        profiles: Mutex::default(),
    };
    compiler.set(&[
        ("open", "a"),
        ("closed", "a"),
        ("parent", "a"),
        ("refused", "a"),
    ]);
    let first = accesses.backfill(&compiler).await.expect("backfill");
    assert_eq!(first.expect("locked").stored, 5);

    compiler.set(&[("open", "b"), ("closed", "b"), ("parent", "b")]);
    let done = accesses
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("locked");

    let b = Some(on_profile("b").to_stored());
    assert_eq!(stored(&pool, "open").await, b);
    assert_eq!(stored(&pool, "parent").await, b);
    assert_eq!(
        stored(&pool, "a-child").await,
        b,
        "compiled after its parent"
    );
    assert_eq!(
        stored(&pool, "closed").await,
        Some(on_profile("a").to_stored())
    );
    assert_eq!(stored(&pool, "refused").await, None);
    assert_eq!(
        (done.stored, done.changed, done.cleared, done.refused),
        (0, 3, 1, 1)
    );

    let again = accesses
        .backfill(&compiler)
        .await
        .expect("backfill")
        .expect("locked");
    assert_eq!(
        (again.stored, again.changed, again.cleared, again.refused),
        (0, 0, 0, 1),
        "an unchanged value is not written"
    );
}
