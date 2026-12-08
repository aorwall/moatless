//! PostgreSQL tests for record labels: a person's write, and resolving the
//! labels left unresolved.

use moatless_types::access_control::Isolation;
use sqlx::PgPool;

use super::{
    count_unresolved, label_page_records, label_written_by, stored_isolation, unresolved_writers,
};
use crate::task::test_support::seed_bare_task;

const WORKSPACE: &str = "ws_repo-x";

/// The `writer_task_id` and `sealed_profile` of the one `table` row `filter`
/// selects.
async fn label_of(pool: &PgPool, table: &str, filter: &str) -> (Option<String>, Option<String>) {
    let sql = format!("SELECT writer_task_id, sealed_profile FROM {table} WHERE {filter}");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `task-1` in [`WORKSPACE`] wrote an entry, an agent's and a person's
/// feedback, and an Artifact with one page record, all before labels existed.
async fn seed(pool: &PgPool) {
    seed_bare_task(pool, "task-1", "open").await;
    for statement in [
        "INSERT INTO memory_entries (entry_id, scope_kind, scope_id, key, summary, created_by_task_id) \
         VALUES ('m1', 'task', 'task-1', 'k', 's', 'task-1')",
        "INSERT INTO feedback (id, feedback_id, task_id, source, surface, comment, created_by) \
         VALUES (1, 'fb-agent', 'task-1', 'agent', 'task', 'c', 'u'), \
                (2, 'fb-user', 'task-1', 'user', 'task', 'c', 'u')",
        "INSERT INTO task_artifacts (artifact_id, task_id, slug, title) VALUES ('art', 'task-1', 's', 't')",
        "INSERT INTO record_collections (collection_id, scope_kind, scope_id, name, artifact_id) \
         VALUES ('art', 'artifact', 'art', '', 'art')",
        "INSERT INTO collection_records (collection_id, key, data, submitted_by) \
         VALUES ('art', 'k', '{}', 'reader')",
    ] {
        sqlx::query(statement).execute(pool).await.unwrap();
    }
}

#[sqlx::test]
async fn old_records_resolve_to_their_writers_isolation_once(pool: PgPool) {
    seed(&pool).await;
    let writers = unresolved_writers(&pool).await.unwrap();
    assert_eq!(writers.len(), 1);
    assert_eq!(writers[0].task_id, "task-1");
    assert_eq!(writers[0].workspace_id.as_deref(), Some(WORKSPACE));
    assert_eq!(stored_isolation(&writers[0]), None, "an uncompiled Task");
    assert_eq!(count_unresolved(&pool).await.unwrap(), 5);

    let sealed = Isolation::Sealed {
        profile: "prod".to_string(),
    };
    assert_eq!(label_written_by(&pool, "task-1", &sealed).await.unwrap(), 4);
    assert_eq!(label_page_records(&pool).await.unwrap(), 1);
    assert_eq!(label_written_by(&pool, "task-1", &sealed).await.unwrap(), 0);
    assert_eq!(label_page_records(&pool).await.unwrap(), 0);
    assert!(unresolved_writers(&pool).await.unwrap().is_empty());
    assert_eq!(count_unresolved(&pool).await.unwrap(), 0);

    let labelled = (Some("task-1".to_string()), Some("prod".to_string()));
    for table in ["memory_entries", "task_artifacts", "collection_records"] {
        assert_eq!(label_of(&pool, table, "TRUE").await, labelled, "{table}");
    }
    assert_eq!(
        label_of(&pool, "feedback", "feedback_id = 'fb-agent'").await,
        labelled
    );
    assert_eq!(
        label_of(&pool, "feedback", "feedback_id = 'fb-user'").await,
        (None, Some("prod".to_string())),
        "a person's feedback takes the isolation but no writer Task"
    );
}

#[sqlx::test]
async fn a_resolved_record_keeps_its_label(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    sqlx::query(
        "INSERT INTO memory_entries (entry_id, scope_kind, scope_id, key, summary, \
             created_by_task_id, writer_task_id, sealed_profile) \
         VALUES ('m1', 'task', 'task-1', 'k', 's', 'task-1', 'task-1', NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(unresolved_writers(&pool).await.unwrap().is_empty());
    let sealed = Isolation::Sealed {
        profile: "prod".to_string(),
    };
    assert_eq!(label_written_by(&pool, "task-1", &sealed).await.unwrap(), 0);
    assert_eq!(
        label_of(&pool, "memory_entries", "TRUE").await,
        (Some("task-1".to_string()), None)
    );
}

/// A replica predating labels inserts no label column, so the default
/// leaves its row unresolved, and an Unknown isolation keeps it so.
#[sqlx::test]
async fn a_record_a_replica_predating_labels_writes_stays_unresolved_until_resolved(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    sqlx::query(
        "INSERT INTO memory_entries (entry_id, scope_kind, scope_id, key, summary, created_by_task_id) \
         VALUES ('m1', 'task', 'task-1', 'k', 's', 'task-1')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        label_of(&pool, "memory_entries", "TRUE").await,
        (None, Some(String::new()))
    );
    assert_eq!(
        label_written_by(&pool, "task-1", &Isolation::Unknown)
            .await
            .unwrap(),
        0
    );
    assert_eq!(count_unresolved(&pool).await.unwrap(), 1);
    assert_eq!(
        label_written_by(&pool, "task-1", &Isolation::Trusted)
            .await
            .unwrap(),
        1
    );
    assert_eq!(count_unresolved(&pool).await.unwrap(), 0);
}

#[sqlx::test]
async fn a_writers_stored_access_resolves_its_records(pool: PgPool) {
    use moatless_access::{Profile, TaskAccess};

    seed(&pool).await;
    let sealed = TaskAccess::of_profile(Some(Profile {
        name: "prod",
        sealed: true,
        services: true,
        source_control: &[],
    }));
    sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = 'task-1'")
        .bind(sealed.to_stored())
        .execute(&pool)
        .await
        .unwrap();
    let writers = unresolved_writers(&pool).await.unwrap();
    assert_eq!(
        stored_isolation(&writers[0]),
        Some(Isolation::Sealed {
            profile: "prod".to_string()
        })
    );
}

/// A person writing through `task-1`, whose stored access is sealed on `prod`,
/// labels the write with that isolation and no writer; into a scope with no
/// Workspace, as trusted. A Sandbox's write keeps its own label.
#[sqlx::test]
async fn a_persons_write_takes_its_scopes_isolation_and_no_writer(pool: PgPool) {
    use moatless_access::{Profile, TaskAccess};
    use moatless_types::access_control::{Clearance, SandboxClearance, ScopeContext};
    use moatless_types::memory::MemoryScope;

    use super::{StoredLabel, label_write};
    use crate::task::operations::TaskCommands;

    seed_bare_task(&pool, "task-1", "open").await;
    seed_bare_task(&pool, "task-2", "open").await;
    let sealed = TaskAccess::of_profile(Some(Profile {
        name: "prod",
        sealed: true,
        services: true,
        source_control: &[],
    }));
    sqlx::query("UPDATE tasks SET access = $1 WHERE task_id = 'task-1'")
        .bind(sealed.to_stored())
        .execute(&pool)
        .await
        .unwrap();
    let tasks = TaskCommands::new(std::sync::Arc::new(crate::task::dao::store_over(&pool)));
    let person = ScopeContext::user("someone");
    let prod = Isolation::Sealed {
        profile: "prod".to_string(),
    };

    for kind in [None, Some(MemoryScope::Task), Some(MemoryScope::Loop)] {
        assert_eq!(
            label_write(&tasks, &person, "task-1", kind).await,
            StoredLabel::of(&prod, None),
            "{kind:?}"
        );
    }
    for kind in [
        MemoryScope::User,
        MemoryScope::Global,
        MemoryScope::Repository,
    ] {
        assert_eq!(
            label_write(&tasks, &person, "task-1", Some(kind)).await,
            StoredLabel::of(&Isolation::Trusted, None),
            "{kind:?}"
        );
    }
    assert_eq!(
        label_write(&tasks, &person, "task-2", None).await,
        StoredLabel::unresolved(),
        "a Task not yet compiled labels unresolved until the backfill resolves it"
    );
    let sandbox = person.with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx".to_string(),
        isolation: Isolation::Trusted,
        reach: Some(std::sync::Arc::from(vec!["task-1".to_string()])),
        breadth: moatless_types::access_control::Breadth::Reach,
        feedback_read: false,
        enforced: true,
    }));
    assert_eq!(
        label_write(&tasks, &sandbox, "task-1", Some(MemoryScope::User)).await,
        StoredLabel::of(&Isolation::Trusted, Some("sbx")),
        "a Sandbox writes as its token's Task, whatever Task it writes through"
    );
}

/// A Workspace on `profile`, as the resolver answers it.
fn workspace_on(id: &str, profile: Option<&str>) -> moatless_workspace_ports::ResolvedWorkspace {
    moatless_workspace_ports::ResolvedWorkspace {
        id: id.to_string(),
        name: id.to_string(),
        docker_image: None,
        docker_access: None,
        system_prompt: None,
        setup_commands: None,
        env_vars: None,
        resources: None,
        language_servers: None,
        profile: profile.map(str::to_string),
        node_selector: None,
        services: Vec::new(),
        run_as_user_id: None,
        deleted: false,
    }
}

/// Every Workspace on the Sealed profile `obs`.
fn sealed_workspaces() -> super::WorkspaceIsolation {
    let profiles = moatless_core::sandbox_profiles::SandboxProfiles::from_env(|key| match key {
        "SANDBOX_PROFILES" => Some(
            r#"{"obs":{"serviceAccount":"o","zone":{"gateway":"gw","gatewayHost":"obs-gateway.gw.svc.cluster.local",
                "clusterIp":"172.20.0.50","sealed":true}}}"#
                .to_string(),
        ),
        "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
        "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
        _ => None,
    })
    .expect("profiles load");
    let mut workspaces = moatless_workspace_ports::MockWorkspaceResolver::new();
    workspaces
        .expect_resolve()
        .returning(|id| Ok(Some(workspace_on(id, Some("obs")))));
    super::WorkspaceIsolation::new(std::sync::Arc::new(workspaces), profiles)
}

#[sqlx::test]
async fn a_persons_write_through_an_uncompiled_task_takes_its_workspaces_profile(pool: PgPool) {
    use moatless_types::access_control::ScopeContext;

    use super::{StoredLabel, label_write};
    use crate::task::operations::TaskCommands;

    seed_bare_task(&pool, "task-2", "open").await;
    let tasks = TaskCommands::new(std::sync::Arc::new(crate::task::dao::store_over(&pool)))
        .labelling_uncompiled(Some(sealed_workspaces()));
    let owner = ScopeContext::user("user-1");
    assert_eq!(
        label_write(&tasks, &owner, "task-2", None).await,
        StoredLabel::of(
            &Isolation::Sealed {
                profile: "obs".to_string()
            },
            None
        )
    );
    assert_eq!(
        label_write(&tasks, &ScopeContext::user("stranger"), "task-2", None).await,
        StoredLabel::unresolved(),
        "a Task the writer cannot read names no Workspace"
    );
}

/// A record outside a page, written before labels existed with no writer
/// stored, resolves from the Task that created its collection.
#[sqlx::test]
async fn a_scoped_collections_old_records_resolve_from_its_creating_task(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    for statement in [
        "INSERT INTO record_collections (collection_id, scope_kind, scope_id, name, created_by_task_id) \
         VALUES ('c1', 'workspace', 'ws-1', 'pr-review-state', 'task-1'), \
                ('c2', 'workspace', 'ws-1', 'by-a-person', NULL), \
                ('c3', 'repository', 'repo-x', 'shared', 'task-1')",
        "INSERT INTO collection_records (collection_id, key, data, submitted_by) \
         VALUES ('c1', 'k', '{}', 'user-1'), ('c2', 'k', '{}', 'user-1'), \
                ('c3', 'k', '{}', 'user-1')",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let writers = unresolved_writers(&pool).await.unwrap();
    assert_eq!(writers.len(), 1);
    assert_eq!(writers[0].task_id, "task-1");
    assert_eq!(
        label_written_by(&pool, "task-1", &Isolation::Trusted)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        label_of(&pool, "collection_records", "collection_id = 'c1'").await,
        (None, None),
        "the creator is labelled from but not stored as the writer"
    );
    for (collection, why) in [
        ("c2", "a collection no Task created stays unresolved"),
        ("c3", "a collection across Workspaces stays unresolved"),
    ] {
        assert_eq!(
            label_of(
                &pool,
                "collection_records",
                &format!("collection_id = '{collection}'")
            )
            .await,
            (None, Some(String::new())),
            "{why}"
        );
    }
    assert_eq!(count_unresolved(&pool).await.unwrap(), 2);
}

#[sqlx::test]
async fn each_unresolved_record_is_named_with_its_scope(pool: PgPool) {
    for statement in [
        "INSERT INTO record_collections (collection_id, scope_kind, scope_id, name) \
         VALUES ('c1', 'repository', 'repo-x', 'shared')",
        "INSERT INTO collection_records (collection_id, key, data, submitted_by) \
         VALUES ('c1', 'k', '{}', 'user-1')",
        "INSERT INTO memory_entries (entry_id, scope_kind, scope_id, key, summary) \
         VALUES ('e1', 'global', 'global', 'note', 's')",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let named: Vec<_> = super::unresolved_records(&pool, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.table_name, r.id, r.scope_kind, r.scope_id, r.name))
        .collect();
    let row = |t: &str, id: &str, kind: &str, scope: &str, name: &str| {
        (t.into(), id.into(), kind.into(), scope.into(), name.into())
    };
    assert_eq!(
        named,
        [
            row(
                "collection_records",
                "c1/k",
                "repository",
                "repo-x",
                "shared"
            ),
            row("memory_entries", "e1", "global", "global", "note"),
        ]
    );
    assert_eq!(super::unresolved_records(&pool, 1).await.unwrap().len(), 1);
}
