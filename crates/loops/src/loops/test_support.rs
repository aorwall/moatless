//! Loop row fixtures for a DB-backed test, so no test names the private store.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use moatless_core::db::DbPool;
use moatless_types::loops::SubscriptionMatch;

use crate::loops::models::ResolvedDeclaredLoop;
use crate::loops::operations::Loops;

/// The repository a fixture Subscription claims to come from, so
/// [`activate_loop`] can declare it.
pub const FIXTURE_REPOSITORY: &str = "fixture-repository";

/// Declare a Loop under `run_as_user_id`, as a Helm `loops` entry would.
///
/// The login is not resolved: a fixture names a symbolic runner it never
/// creates. `false` when the Loop has no live Git provenance to declare.
pub async fn activate_loop(
    loops: &Loops,
    loop_id: &str,
    run_as_user_id: &str,
) -> Result<bool, sqlx::Error> {
    let provenance: Option<(String, String)> = sqlx::query_as(
        "SELECT source_repository_id, source_key FROM loops \
         WHERE id = $1 AND NOT deleted \
           AND source_repository_id IS NOT NULL AND source_key IS NOT NULL",
    )
    .bind(loop_id)
    .fetch_optional(loops.store().pool())
    .await?;
    let Some((source_repository_id, source_key)) = provenance else {
        return Ok(false);
    };
    declare(
        loops,
        ResolvedDeclaredLoop {
            source_repository_id,
            source_key,
            run_as_user_id: run_as_user_id.to_string(),
        },
    )
    .await?;
    Ok(true)
}

/// Each test database's declared fixture Loops, as one Helm `loops` every
/// replica a test builds on it resolves alike.
static DECLARED: LazyLock<Mutex<HashMap<String, Vec<ResolvedDeclaredLoop>>>> =
    LazyLock::new(Mutex::default);

async fn database(loops: &Loops) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT current_database()")
        .fetch_one(loops.store().pool())
        .await
}

/// Declare `declared` on `loops`, and on every replica [`declare_fixtures`]
/// later builds over the same test database.
async fn declare(loops: &Loops, declared: ResolvedDeclaredLoop) -> Result<(), sqlx::Error> {
    let database = database(loops).await?;
    DECLARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(database)
        .or_default()
        .push(declared.clone());
    loops.store().declare_one(declared);
    Ok(())
}

/// Declare on `loops` every fixture Loop another replica of the same test
/// declared, as each replica resolves the same Helm `loops`.
pub async fn declare_fixtures(loops: &Loops) -> Result<(), sqlx::Error> {
    let database = database(loops).await?;
    let declared = DECLARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&database)
        .cloned()
        .unwrap_or_default();
    for loop_ in declared {
        loops.store().declare_one(loop_);
    }
    Ok(())
}

/// The user `loop_id` runs as, `None` when it is not active.
pub async fn run_as(loops: &Loops, loop_id: &str) -> Result<Option<String>, sqlx::Error> {
    Ok(loops
        .store()
        .find_loop_spawn_config(loop_id)
        .await?
        .run_as_user_id)
}

/// Write the Subscription Loop an inbound Adapter test delivers events against.
pub async fn upsert_subscription(
    loops: &Loops,
    subscription: &SubscriptionMatch,
) -> Result<SubscriptionMatch, sqlx::Error> {
    let written = loops.store().upsert_subscription(subscription).await?;
    if let (true, Some(user)) = (subscription.active, &subscription.run_as_user_id) {
        declare(
            loops,
            ResolvedDeclaredLoop {
                source_repository_id: FIXTURE_REPOSITORY.to_string(),
                source_key: subscription.id.clone(),
                run_as_user_id: user.clone(),
            },
        )
        .await?;
    }
    Ok(written)
}

/// Insert a manual Loop on `workspace_id`, which git sync never reconciles.
pub async fn insert_manual_loop(
    db: &DbPool,
    loop_id: &str,
    name: &str,
    workspace_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO loops (id, name, kind, scope, created_by, owner_user_id) \
         VALUES ($1, $2, 'adapter_event', 'user', 'user-1', 'user-1')",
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
