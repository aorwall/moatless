//! SQL predicates for the shared access policy.
//!
//! A Task has no `scope` column: its rows are reached by owner, Reporter,
//! admin or public visibility, which [`access_filter`], [`write_filter`] and
//! [`owner_filter`] spell with no scope term. Every other entity keeps one.
//! A Task filter also takes the caller's clearance, [`clearance_filter`].

use moatless_types::access_control::ScopedEntity;

fn has_visibility(entity: ScopedEntity) -> bool {
    matches!(entity, ScopedEntity::Task)
}

/// The Task arms that grant read and write but not ownership: a public Task,
/// and a Task whose Reporter is the caller.
fn task_arms(entity: ScopedEntity, prefix: &str, user_param: usize) -> String {
    if has_visibility(entity) {
        format!(" OR {prefix}visibility = 'public' OR {prefix}reporter_user_id = ${user_param}")
    } else {
        String::new()
    }
}

/// The owner term: `user`-scoped and owned by the caller, or just owned by the
/// caller on a Task, whose table has no `scope` column.
fn owned_by(entity: ScopedEntity, prefix: &str, user_param: usize) -> String {
    let owner = format!("COALESCE({prefix}owner_user_id, {prefix}created_by) = ${user_param}");
    if has_visibility(entity) {
        owner
    } else {
        format!("({prefix}scope = 'user' AND {owner})")
    }
}

/// The reach term over the Task id column `column`, bound at `param` from
/// `Clearance::enforced_reach`. A NULL bind reads every Task.
pub fn clearance_filter(column: &str, param: usize) -> String {
    format!("(${param}::text[] IS NULL OR {column} = ANY(${param}::text[]))")
}

/// The Tasks of the `tasks` row aliased `prefix` a Sandbox reads past its
/// reach: Trusted ones from a Trusted Sandbox, ones Sealed on its profile from
/// a Sealed one.
///
/// Bound at `param` from `Clearance::enforced_isolation`; a NULL bind, or a
/// Task with no compiled access, reads none.
pub fn isolation_filter(prefix: &str, param: usize) -> String {
    let profile = format!("${param}::jsonb->>'profile'");
    let sealed = format!("jsonb_typeof({prefix}access->'sealed')");
    format!(
        "(${param}::jsonb IS NOT NULL AND {prefix}access IS NOT NULL \
         AND CASE WHEN {profile} IS NULL THEN {sealed} IS DISTINCT FROM 'object' \
         ELSE {sealed} = 'object' AND {prefix}access->>'profile' = {profile} END)"
    )
}

/// The audience term `audience`, narrowed by a Sandbox's reach on a Task and,
/// when `broad`, widened again by its [`isolation_filter`]; the next free
/// parameter follows `start`'s two, three or four.
fn with_clearance(
    entity: ScopedEntity,
    prefix: &str,
    start: usize,
    audience: String,
    broad: bool,
) -> AccessFilter {
    if !has_visibility(entity) {
        return AccessFilter {
            sql: audience,
            next_param: start + 2,
            broad: false,
        };
    }
    let reach = clearance_filter(&format!("{prefix}task_id"), start + 2);
    if broad {
        let isolation = isolation_filter(prefix, start + 3);
        AccessFilter {
            sql: format!("({audience} AND ({reach} OR {isolation}))"),
            next_param: start + 4,
            broad,
        }
    } else {
        AccessFilter {
            sql: format!("({audience} AND {reach})"),
            next_param: start + 3,
            broad,
        }
    }
}

/// Access-control predicate and the next positional parameter index.
pub struct AccessFilter {
    sql: String,
    next_param: usize,
    broad: bool,
}

impl AccessFilter {
    /// The SQL WHERE clause fragment (e.g. `($1 OR visibility = 'public' OR
    /// ...)`).
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Next available positional parameter index after this filter's params.
    pub fn next_param(&self) -> usize {
        self.next_param
    }

    /// Whether it binds `Clearance::enforced_isolation` after the reach: a
    /// Task read does, and a write never, since isolation widens no write.
    pub fn broad(&self) -> bool {
        self.broad
    }
}

/// Build a read SQL filter for the given entity, using positional parameters
/// from `start`: `is_admin`, `user_id`, and on a Task a Sandbox's reach and
/// isolation, bound from `ScopeContext`.
///
/// `prefix` is the table alias (e.g. `"t."`); the entity decides whether
/// [`task_arms`] are included, and whether a `global` scope reads for everyone.
pub fn access_filter(entity: ScopedEntity, prefix: &str, start: usize) -> AccessFilter {
    with_clearance(entity, prefix, start, audience(entity, prefix, start), true)
}

/// [`access_filter`] without a Sandbox's reach, for a query that reads a
/// Task's audience to admit a record on it; pair it with [`label_filter`].
pub fn audience_filter(entity: ScopedEntity, prefix: &str, start: usize) -> AccessFilter {
    AccessFilter {
        sql: audience(entity, prefix, start),
        next_param: start + 2,
        broad: false,
    }
}

fn audience(entity: ScopedEntity, prefix: &str, start: usize) -> String {
    let (p1, p2) = (start, start + 1);
    let vis = task_arms(entity, prefix, p2);
    let owner = owned_by(entity, prefix, p2);
    let global = if has_visibility(entity) {
        String::new()
    } else {
        format!(" OR {prefix}scope = 'global'")
    };
    format!("(${p1}{vis}{global} OR {owner})")
}

/// The SQL form of [`crate::clearance::RecordGate::admits`] over a record's
/// label columns.
///
/// `start` binds `Clearance::enforced_reach`, whose NULL reads every row,
/// `start + 1` `Clearance::sealed_profile`. A Sandbox reads no row labelled
/// [`moatless_types::access_control::UNRESOLVED_PROFILE`].
pub fn label_filter(prefix: &str, start: usize) -> AccessFilter {
    let (reach, profile) = (start, start + 1);
    AccessFilter {
        broad: false,
        sql: format!(
            "(${reach}::text[] IS NULL OR {prefix}sealed_profile IS NULL \
             OR ({prefix}sealed_profile <> '' AND {prefix}sealed_profile = ${profile}::text))"
        ),
        next_param: start + 2,
    }
}

/// Build a write (mutation) SQL filter, with [`access_filter`]'s parameters.
///
/// [`owner_filter`] plus [`task_arms`], which the entity gates exactly as
/// [`access_filter`] does. Embedding it in a mutation's `WHERE` makes check and
/// write atomic, with `rows_affected == 0` mapping to `NotFound`.
pub fn write_filter(entity: ScopedEntity, prefix: &str, start: usize) -> AccessFilter {
    let (p1, p2) = (start, start + 1);
    let vis = task_arms(entity, prefix, p2);
    let owner = owned_by(entity, prefix, p2);
    with_clearance(
        entity,
        prefix,
        start,
        format!("(${p1}{vis} OR {owner})"),
        false,
    )
}

/// Build an ownership SQL filter, with [`access_filter`]'s parameters.
///
/// The SQL form of `ScopeContext::is_owner`. Public visibility and the
/// Reporter never widen it, so it takes the entity only for the scope term.
pub fn owner_filter(entity: ScopedEntity, prefix: &str, start: usize) -> AccessFilter {
    let (p1, p2) = (start, start + 1);
    let owner = owned_by(entity, prefix, p2);
    with_clearance(entity, prefix, start, format!("(${p1} OR {owner})"), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_types::access_control::ScopeContext;

    #[test]
    fn access_filter_task_names_no_scope() {
        let f = access_filter(ScopedEntity::Task, "", 1);
        assert_eq!(
            f.sql(),
            format!(
                "(($1 OR visibility = 'public' OR reporter_user_id = $2 \
                 OR COALESCE(owner_user_id, created_by) = $2) \
                 AND (($3::text[] IS NULL OR task_id = ANY($3::text[])) OR {}))",
                isolation_filter("", 4)
            )
        );
        assert_eq!(f.next_param(), 5);
        assert!(f.broad());
    }

    #[test]
    fn an_isolation_reads_a_task_of_the_same_class_and_profile() {
        assert_eq!(
            isolation_filter("t.", 4),
            "($4::jsonb IS NOT NULL AND t.access IS NOT NULL \
             AND CASE WHEN $4::jsonb->>'profile' IS NULL \
             THEN jsonb_typeof(t.access->'sealed') IS DISTINCT FROM 'object' \
             ELSE jsonb_typeof(t.access->'sealed') = 'object' \
             AND t.access->>'profile' = $4::jsonb->>'profile' END)"
        );
    }

    #[test]
    fn access_filter_repository_excludes_visibility() {
        let f = access_filter(ScopedEntity::Repository, "", 2);
        assert_eq!(
            f.sql(),
            "($2 OR scope = 'global' \
             OR (scope = 'user' AND COALESCE(owner_user_id, created_by) = $3))"
        );
        assert_eq!(f.next_param(), 4);
    }

    #[test]
    fn access_filter_resource_no_visibility() {
        let f = access_filter(ScopedEntity::Resource, "", 1);
        assert_eq!(
            f.sql(),
            "($1 OR scope = 'global' \
             OR (scope = 'user' AND COALESCE(owner_user_id, created_by) = $2))"
        );
        assert_eq!(f.next_param(), 3);
    }

    #[test]
    fn access_filter_with_table_prefix() {
        let f = access_filter(ScopedEntity::Task, "t.", 1);
        assert_eq!(
            f.sql(),
            format!(
                "(($1 OR t.visibility = 'public' OR t.reporter_user_id = $2 \
                 OR COALESCE(t.owner_user_id, t.created_by) = $2) \
                 AND (($3::text[] IS NULL OR t.task_id = ANY($3::text[])) OR {}))",
                isolation_filter("t.", 4)
            )
        );
    }

    #[test]
    fn owner_filter_admin_or_owner_only() {
        let f = owner_filter(ScopedEntity::Resource, "", 1);
        assert_eq!(
            f.sql(),
            "($1 OR (scope = 'user' AND COALESCE(owner_user_id, created_by) = $2))"
        );
        assert_eq!(f.next_param(), 3);
    }

    #[test]
    fn owner_filter_task_names_no_scope() {
        let f = owner_filter(ScopedEntity::Task, "t.", 3);
        assert_eq!(
            f.sql(),
            "(($3 OR COALESCE(t.owner_user_id, t.created_by) = $4) \
             AND ($5::text[] IS NULL OR t.task_id = ANY($5::text[])))"
        );
        assert_eq!(f.next_param(), 6);
    }

    #[test]
    fn write_filter_task_is_the_read_rule_without_its_isolation() {
        let f = write_filter(ScopedEntity::Task, "", 1);
        assert_eq!(
            f.sql(),
            "(($1 OR visibility = 'public' OR reporter_user_id = $2 \
             OR COALESCE(owner_user_id, created_by) = $2) \
             AND ($3::text[] IS NULL OR task_id = ANY($3::text[])))"
        );
        assert_eq!(f.next_param(), 4);
        assert!(!f.broad());
        assert!(!owner_filter(ScopedEntity::Task, "", 1).broad());
    }

    #[test]
    fn write_filter_without_visibility_is_the_owner_fragment() {
        // Only a Task is public. On every other entity the two coincide, and
        // the fragment must not name a column the table does not have.
        for entity in [ScopedEntity::Repository, ScopedEntity::Resource] {
            assert_eq!(
                write_filter(entity, "t.", 3).sql(),
                owner_filter(entity, "t.", 3).sql()
            );
        }
    }

    #[test]
    fn system_access_filter_admin_param_is_true() {
        // The filter's first positional param is `is_admin`; for the system
        // principal it binds `true`, which makes the whole disjunct match all
        // rows — identical semantics to an unscoped `SELECT ... WHERE id = $1`.
        #[expect(
            clippy::disallowed_methods,
            reason = "the test exercises the internal principal"
        )]
        let ctx = ScopeContext::system();
        assert!(ctx.is_admin);
        assert_eq!(ctx.clearance.enforced_reach(), None);
        let f = access_filter(ScopedEntity::Task, "", 1);
        assert!(f.sql().starts_with("(($1 OR"));
    }

    #[test]
    fn only_a_task_filter_takes_a_clearance() {
        for entity in [ScopedEntity::Repository, ScopedEntity::Resource] {
            assert!(!access_filter(entity, "", 1).sql().contains("ANY("));
        }
        for filter in [access_filter, write_filter, owner_filter] {
            assert!(
                filter(ScopedEntity::Task, "", 1)
                    .sql()
                    .contains("task_id = ANY($3")
            );
        }
    }

    #[test]
    fn an_audience_filter_takes_no_reach() {
        let f = audience_filter(ScopedEntity::Task, "t.", 1);
        assert!(!f.sql().contains("ANY("));
        assert_eq!(f.next_param(), 3);
    }

    #[test]
    fn a_label_filter_reads_trusted_rows_and_sealed_ones_on_the_readers_profile() {
        let f = label_filter("f.", 3);
        assert_eq!(
            f.sql(),
            "($3::text[] IS NULL OR f.sealed_profile IS NULL \
             OR (f.sealed_profile <> '' AND f.sealed_profile = $4::text))"
        );
        assert_eq!(f.next_param(), 5);
    }
}
