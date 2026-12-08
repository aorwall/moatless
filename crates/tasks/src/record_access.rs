//! The label each record stores for whoever wrote it.

use std::sync::Arc;

use moatless_core::db::DbPool;
use moatless_core::sandbox_profiles::SandboxProfiles;
use moatless_types::access_control::{
    Clearance, Isolation, RecordLabel, ScopeContext, UNRESOLVED_PROFILE,
};
use moatless_types::memory::MemoryScope;
use moatless_workspace_ports::WorkspaceResolver;

use crate::record_access_dao as dao;
use crate::task::operations::TaskCommands;

/// The clearance a record listing through a Task narrows to.
///
/// `own_loop` is that Task's Loop once the Task is in reach: a Sealed row in
/// its scope is read whoever wrote it, as `RecordGate::in_loop_of` reads it.
#[derive(Debug, Clone)]
pub struct Reader {
    pub clearance: Clearance,
    pub own_loop: Option<String>,
}

impl Reader {
    /// `ctx` reading through `task`.
    pub fn through(ctx: &ScopeContext, task: &crate::task::models::Task) -> Self {
        let reached = ctx
            .clearance
            .enforced_reach()
            .is_none_or(|reach| reach.contains(&task.task_id));
        Self {
            clearance: ctx.clearance.clone(),
            own_loop: task.loop_id.clone().filter(|_| reached),
        }
    }

    /// `clearance`, reading no Loop's scope past it.
    pub fn of(clearance: Clearance) -> Self {
        Self {
            clearance,
            own_loop: None,
        }
    }
}

/// A record's `writer_task_id` and `sealed_profile` columns, as
/// [`RecordLabel`] reads them.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StoredLabel {
    pub writer_task_id: Option<String>,
    pub sealed_profile: Option<String>,
}

impl StoredLabel {
    /// The label a write by `clearance`'s caller, as `writer_task_id`, stores:
    /// unresolved for a person, whom [`label_write`] labels instead.
    pub fn written_by(clearance: &Clearance, writer_task_id: &str) -> Self {
        clearance
            .label(writer_task_id)
            .map_or_else(Self::unresolved, |label| Self {
                writer_task_id: label.writer_task_id.map(str::to_string),
                sealed_profile: label.sealed_profile.map(str::to_string),
            })
    }

    /// A write `writer_task_id` makes, or a person when `None`, isolated as
    /// `isolation`.
    pub fn of(isolation: &Isolation, writer_task_id: Option<&str>) -> Self {
        Self {
            writer_task_id: writer_task_id.map(str::to_string),
            sealed_profile: isolation.label_profile().map(str::to_string),
        }
    }

    /// The label no Sandbox reads, which the startup backfill resolves.
    pub fn unresolved() -> Self {
        Self {
            writer_task_id: None,
            sealed_profile: Some(UNRESOLVED_PROFILE.to_string()),
        }
    }

    /// The label [`moatless_core::clearance::RecordGate::admits`] tests.
    pub fn get(&self) -> RecordLabel<'_> {
        RecordLabel {
            writer_task_id: self.writer_task_id.as_deref(),
            sealed_profile: self.sealed_profile.as_deref(),
        }
    }

    /// The narrower of `self` and `write`, which a row stores once `write`
    /// writes over or copies it; `None` (the write is refused) when they are
    /// Sealed on different profiles. [`narrowed_sql`] is its SQL form.
    ///
    /// A writing Task becomes the writer; a person keeps the stored one.
    pub fn narrowed(&self, write: &Self) -> Option<Self> {
        let sealed_profile = match (
            self.sealed_profile.as_deref(),
            write.sealed_profile.as_deref(),
        ) {
            (None, profile) | (profile, None) => profile,
            (Some(UNRESOLVED_PROFILE), _) | (_, Some(UNRESOLVED_PROFILE)) => {
                Some(UNRESOLVED_PROFILE)
            }
            (Some(stored), Some(written)) if stored == written => Some(stored),
            (Some(_), Some(_)) => return None,
        };
        Some(Self {
            writer_task_id: write
                .writer_task_id
                .clone()
                .or_else(|| self.writer_task_id.clone()),
            sealed_profile: sealed_profile.map(str::to_string),
        })
    }
}

/// The `SET` list giving a row whose columns `stored` qualifies the
/// [`StoredLabel::narrowed`] label of a write binding `writer` and `profile`.
/// Pair it with [`narrowable_sql`] in the `WHERE`.
pub(crate) fn narrowed_sql(stored: &str, writer: &str, profile: &str) -> String {
    format!(
        "writer_task_id = COALESCE({writer}, {stored}writer_task_id), \
         sealed_profile = CASE WHEN {stored}sealed_profile IS NULL OR {profile} = '' \
         THEN {profile} ELSE {stored}sealed_profile END"
    )
}

/// The SQL condition under which [`StoredLabel::narrowed`] is not `None`.
pub(crate) fn narrowable_sql(stored: &str, profile: &str) -> String {
    format!(
        "({profile} IS NULL OR {stored}sealed_profile IS NULL OR {stored}sealed_profile = '' \
         OR {profile} = '' OR {stored}sealed_profile = {profile})"
    )
}

/// The label a write by `ctx` through the Task `task_id`, into a scope of
/// `kind`, stores: a Sandbox's own, written by its founding Task, else no
/// writer and the isolation of the Task's stored access, Trusted for a scope
/// with no Workspace, its Workspace's profile for an uncompiled Task, and
/// unresolved for a failed read.
pub(crate) async fn label_write(
    tasks: &TaskCommands,
    ctx: &ScopeContext,
    task_id: &str,
    kind: Option<MemoryScope>,
) -> StoredLabel {
    // The token's Sandbox, rather than `task_id`: a Sandbox may write through
    // a Task it created, whose own Sandbox must not then read the row.
    if let Clearance::Sandbox(sandbox) = &ctx.clearance {
        return StoredLabel::written_by(&ctx.clearance, &sandbox.sandbox_id);
    }
    if matches!(
        kind,
        Some(MemoryScope::Repository | MemoryScope::User | MemoryScope::Global)
    ) {
        return StoredLabel::of(&Isolation::Trusted, None);
    }
    let access = tasks.stored_access(task_id).await;
    if matches!(access, Ok(None)) {
        return StoredLabel::of(&tasks.uncompiled_isolation(task_id, ctx).await, None);
    }
    persons_label(access, task_id)
}

/// A person's write through a Task whose stored access read as `access`, as
/// [`label_write`] labels it.
pub(crate) fn persons_label(
    access: Result<Option<moatless_access::TaskAccess>, moatless_types::store::StoreError>,
    task_id: &str,
) -> StoredLabel {
    let isolation = match access {
        Ok(Some(access)) => moatless_core::clearance::isolation_of(&access),
        Ok(None) => Isolation::Unknown,
        Err(error) => {
            tracing::warn!(%error, task_id, "Could not read the task's access to label a write");
            Isolation::Unknown
        }
    };
    StoredLabel::of(&isolation, None)
}

/// The isolation of a Task not compiled yet, read from its Workspace's
/// Sandbox profile as `SandboxAccesses` reads such a Sandbox's access.
#[derive(Clone)]
pub struct WorkspaceIsolation {
    workspaces: Arc<dyn WorkspaceResolver>,
    profiles: SandboxProfiles,
}

impl WorkspaceIsolation {
    pub fn new(workspaces: Arc<dyn WorkspaceResolver>, profiles: SandboxProfiles) -> Self {
        Self {
            workspaces,
            profiles,
        }
    }

    /// The isolation of a Task in `workspace_id`: Unknown, which resolves
    /// nothing, with no Workspace or when it cannot be read.
    pub async fn of(&self, workspace_id: Option<&str>) -> Isolation {
        let Some(workspace_id) = workspace_id else {
            return Isolation::Unknown;
        };
        match self.workspaces.resolve(workspace_id).await {
            Ok(Some(workspace)) => moatless_core::clearance::isolation_of(
                &self.profiles.task_access(workspace.profile.as_deref()),
            ),
            Ok(None) => Isolation::Unknown,
            Err(error) => {
                tracing::warn!(%error, workspace_id, "Could not read a Workspace to label its records");
                Isolation::Unknown
            }
        }
    }
}

/// A Task that wrote records whose label is unresolved, with its stored
/// access and its Workspace, which resolve it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UnresolvedWriter {
    pub task_id: String,
    pub workspace_id: Option<String>,
    pub access: Option<serde_json::Value>,
}

/// The Tasks whose records carry an unresolved label: written before
/// migration `0283`, by a replica predating it, or by a writer whose access
/// could not be read.
///
/// A record outside a page with no writer stored names the Task that
/// created its collection, only when that is a `task` or `workspace` one:
/// other scopes' writers may run on another profile than their creator.
pub async fn unresolved_writers(pool: &DbPool) -> Result<Vec<UnresolvedWriter>, sqlx::Error> {
    dao::unresolved_writers(pool).await
}

/// Resolves the labels of the records `writer` wrote to `isolation`, and
/// returns how many. An [`Isolation::Unknown`] leaves them unresolved.
pub async fn label_written_by(
    pool: &DbPool,
    writer: &str,
    isolation: &Isolation,
) -> Result<u64, sqlx::Error> {
    if *isolation == Isolation::Unknown {
        return Ok(0);
    }
    dao::label_written_by(pool, writer, isolation.label_profile()).await
}

/// The isolation `writer`'s records resolve to from its stored access alone:
/// `None` when it has none, and [`Isolation::Unknown`] when it does not parse.
pub fn stored_isolation(writer: &UnresolvedWriter) -> Option<Isolation> {
    let stored = writer.access.as_ref()?;
    Some(
        moatless_access::TaskAccess::from_stored(stored).map_or(Isolation::Unknown, |access| {
            moatless_core::clearance::isolation_of(&access)
        }),
    )
}

/// Gives each unresolved page record its Artifact's label, once resolved.
///
/// It spans every Workspace, so call it once, after [`label_written_by`],
/// which resolves a record outside a page as [`unresolved_writers`] names.
pub async fn label_page_records(pool: &DbPool) -> Result<u64, sqlx::Error> {
    dao::label_page_records(pool).await
}

/// How many rows still carry an unresolved label, across every labelled
/// table.
pub async fn count_unresolved(pool: &DbPool) -> Result<i64, sqlx::Error> {
    dao::count_unresolved(pool).await
}

/// A row whose label is still unresolved, named for an admin to relabel by
/// hand: `id` is `collection_id/key` for a collection record.
#[derive(Debug, sqlx::FromRow)]
pub struct UnresolvedRecord {
    pub table_name: String,
    pub id: String,
    pub scope_kind: String,
    pub scope_id: String,
    /// The memory key or collection name; empty for feedback and Artifacts.
    pub name: String,
}

/// The first `limit` rows [`count_unresolved`] counts, by table and id.
pub async fn unresolved_records(
    pool: &DbPool,
    limit: i64,
) -> Result<Vec<UnresolvedRecord>, sqlx::Error> {
    dao::unresolved_records(pool, limit).await
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "record_access_db_tests.rs"]
mod record_access_db_tests;

#[cfg(test)]
mod tests {
    use super::StoredLabel;

    fn label(writer: Option<&str>, profile: Option<&str>) -> StoredLabel {
        StoredLabel {
            writer_task_id: writer.map(str::to_string),
            sealed_profile: profile.map(str::to_string),
        }
    }

    #[test]
    fn a_write_never_lets_more_sandboxes_read_a_row() {
        let prod = label(Some("a"), Some("prod"));
        assert_eq!(
            label(Some("a"), None).narrowed(&label(Some("b"), Some("prod"))),
            Some(label(Some("b"), Some("prod")))
        );
        assert_eq!(
            prod.narrowed(&label(Some("b"), None)),
            Some(label(Some("b"), Some("prod")))
        );
        assert_eq!(
            prod.narrowed(&label(None, None)),
            Some(prod.clone()),
            "a person keeps the stored writer"
        );
        assert_eq!(prod.narrowed(&label(Some("b"), Some("staging"))), None);
        assert_eq!(
            prod.narrowed(&StoredLabel::unresolved()),
            Some(label(Some("a"), Some("")))
        );
        assert_eq!(
            StoredLabel::unresolved().narrowed(&label(Some("b"), Some("prod"))),
            Some(label(Some("b"), Some("")))
        );
    }
}
