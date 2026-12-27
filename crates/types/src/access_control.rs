//! Canonical access control: which identity acts, and what it may reach.
//!
//! [`ScopeContext`]'s policy is a pure function of `(user_id, is_admin)` ×
//! `(scope, owner, visibility)` with no database input; owner is
//! `COALESCE(owner_user_id, created_by)`. A Task has no scope column:
//! see [`ScopedResource::task`]. See [`ScopeContext::can_read`],
//! [`ScopeContext::can_write`] and [`ScopeContext::is_owner`] for the exact
//! rules.

#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        clippy::unwrap_used,
        reason = "unit tests assert exact policy cases, including the system bypass"
    )
)]

use crate::task::Visibility;

crate::string_enum!(
    /// Access scope for repositories, workspaces, integrations, and credentials.
    ///
    /// `global` is world-readable and admin-writable; `user` is owner-managed.
    /// A Task has no scope; its access is [`ScopedResource::task`].
    Scope {
        Global => "global",
        User => "user",
    }
);

// ---------------------------------------------------------------------------
// ScopedEntity — declares per-entity schema facts
// ---------------------------------------------------------------------------

/// Declares access-control schema properties for each entity type.
///
/// The entity determines whether `visibility = 'public'` bypasses scope checks
/// — callers never choose this themselves, eliminating a class of bugs.
#[derive(Debug, Clone, Copy)]
pub enum ScopedEntity {
    /// `tasks` table — has a `visibility` column and no `scope` column, so its
    /// filters name none.
    Task,
    /// `repositories` table — canonical scoped resource; no visibility bypass.
    Repository,
    /// Scoped tables without a `visibility` column.
    Resource,
}

// ---------------------------------------------------------------------------
// ScopedResource — canonical persisted shape
// ---------------------------------------------------------------------------

/// Canonical access-control fields for root scoped resources.
///
/// `owner_user_id` carries the effective owner: callers pass
/// `owner_user_id.or(created_by)` to preserve the legacy fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedResource {
    pub scope: Scope,
    pub owner_user_id: Option<String>,
    /// A Task's Reporter, who reads and writes it without owning it.
    pub reporter_user_id: Option<String>,
}

impl ScopedResource {
    pub fn new<U>(scope: Scope, owner_user_id: Option<U>) -> Self
    where
        U: Into<String>,
    {
        Self {
            scope,
            owner_user_id: owner_user_id.map(Into::into),
            reporter_user_id: None,
        }
    }

    pub fn borrowed(scope: Scope, owner_user_id: Option<&str>) -> Self {
        Self {
            scope,
            owner_user_id: owner_user_id.map(str::to_string),
            reporter_user_id: None,
        }
    }

    /// A Task, or the Sandbox of one: reached by its owner, its Reporter, an
    /// admin, or anyone while public.
    ///
    /// Neither table has a `scope` column, so `Scope::User` is built in. An
    /// unowned row (no `owner_user_id`, no `created_by`) names nobody, so only
    /// an admin reaches it, or anyone while it is public.
    pub fn task(owner_user_id: Option<&str>) -> Self {
        Self::borrowed(Scope::User, owner_user_id)
    }

    /// The same resource, with `reporter` granted read and write.
    #[must_use]
    pub fn reported_by(mut self, reporter: Option<&str>) -> Self {
        self.reporter_user_id = reporter.map(str::to_string);
        self
    }

    fn reported_by_user(&self, user_id: &str) -> bool {
        self.reporter_user_id.as_deref() == Some(user_id)
    }
}

// ---------------------------------------------------------------------------
// ScopeContext
// ---------------------------------------------------------------------------

/// Access context derived from the authenticated user.
///
/// Used by DAO methods to filter queries by scope.
#[derive(Debug, Clone)]
pub struct ScopeContext {
    pub user_id: String,
    pub is_admin: bool,
    pub clearance: Clearance,
}

/// What a Sandbox caller reads beside the audience its filters test.
///
/// Deliberately no `Default`: a caller that states none would read as a person,
/// so a Sandbox's request would pass every gate unnoticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clearance {
    /// A person, or the system: the audience alone decides.
    Unnarrowed,
    /// A Sandbox, narrowed to its reach and to records its isolation reads.
    Sandbox(SandboxClearance),
}

/// A Sandbox's clearance, taken from its Task's access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxClearance {
    pub sandbox_id: String,
    pub isolation: Isolation,
    /// The Tasks it writes: its Members and every Task they created, read
    /// past its isolation too. `None` when they could not be read: it then
    /// writes no Task, and logs one `reach_unavailable` line.
    pub reach: Option<std::sync::Arc<[String]>>,
    /// Whether its access grants `feedback.handle`.
    pub feedback_handle: bool,
    /// Whether a policy granted `feedback.handle`, rather than open access
    /// holding it: only then does it list or set status past the audience.
    pub handles_all_feedback: bool,
    /// False while the data gate only logs what it would hide.
    pub enforced: bool,
    /// The logins whose linked writers it reads unwrapped, its access's
    /// `trustedSenders`; `None` is every linked writer.
    pub trusted_senders: Option<std::sync::Arc<[String]>>,
}

/// The `sealed_profile` of a row whose label is not resolved yet.
///
/// A replica predating labels wrote it, or a writer whose access could not
/// be read. No Sandbox reads it, and config refuses a profile with this name.
pub const UNRESOLVED_PROFILE: &str = "";

/// A Task's isolation class, which labels every record it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Isolation {
    Trusted,
    /// Its records are read only from a Sandbox on the same `profile`.
    Sealed {
        profile: String,
    },
    /// Its access could not be read. It reads no Sealed row, and labels what
    /// it writes [`UNRESOLVED_PROFILE`].
    Unknown,
}

impl Isolation {
    /// The class the decision log names.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::Sealed { .. } => "sealed",
            Self::Unknown => "unknown",
        }
    }

    /// The profile whose Sealed rows it reads: `None` unless Sealed.
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Sealed { profile } => Some(profile),
            Self::Trusted | Self::Unknown => None,
        }
    }

    /// The `sealed_profile` a record it writes stores.
    pub fn label_profile(&self) -> Option<&str> {
        match self {
            Self::Trusted => None,
            Self::Sealed { profile } => Some(profile),
            Self::Unknown => Some(UNRESOLVED_PROFILE),
        }
    }
}

/// The label a record stores for whoever wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordLabel<'a> {
    /// `None` for a person's write, which carries its scope's isolation.
    pub writer_task_id: Option<&'a str>,
    /// `None` for Trusted, a profile for Sealed on it, and
    /// [`UNRESOLVED_PROFILE`] for a label no Sandbox reads.
    pub sealed_profile: Option<&'a str>,
}

impl Clearance {
    /// The Task ids a scoped query binds: `None` reads every Task the
    /// audience reads, as a person and a log-only Sandbox do. An enforced
    /// Sandbox whose reach is unavailable binds none.
    pub fn enforced_reach(&self) -> Option<&[String]> {
        match self {
            Self::Sandbox(sandbox) if sandbox.enforced => {
                Some(sandbox.reach.as_deref().unwrap_or_default())
            }
            _ => None,
        }
    }

    /// The isolation a scoped Task read admits past [`Self::enforced_reach`],
    /// as `moatless_core::db::access_control::isolation_filter` reads it:
    /// `None` admits none, as for an Unknown Sandbox.
    pub fn enforced_isolation(&self) -> Option<serde_json::Value> {
        let Self::Sandbox(sandbox) = self else {
            return None;
        };
        if !sandbox.enforced || sandbox.isolation == Isolation::Unknown {
            return None;
        }
        Some(serde_json::json!({ "profile": sandbox.isolation.profile() }))
    }

    /// Whether it lists and sets feedback past the audience, as an admin does:
    /// see [`SandboxClearance::handles_all_feedback`]. Its isolation still
    /// filters the rows.
    pub fn handles_all_feedback(&self) -> bool {
        matches!(self, Self::Sandbox(sandbox) if sandbox.handles_all_feedback)
    }

    /// The profile of a Sealed Sandbox, whose Sealed records it reads.
    pub fn sealed_profile(&self) -> Option<&str> {
        match self {
            Self::Sandbox(sandbox) => sandbox.isolation.profile(),
            Self::Unnarrowed => None,
        }
    }

    /// Whether every external word reaches this caller as data: a Sealed
    /// Sandbox's, and one whose access did not read. Not a data-gate rule, so
    /// it holds while the gate only logs.
    pub fn reads_external_as_data(&self) -> bool {
        match self {
            Self::Sandbox(sandbox) => sandbox.isolation != Isolation::Trusted,
            Self::Unnarrowed => false,
        }
    }

    /// The logins whose linked writers this caller reads unwrapped; `None` is
    /// every linked writer. An [`Isolation::Unknown`] Sandbox, whose access
    /// did not read, trusts no one.
    pub fn trusted_senders(&self) -> Option<&[String]> {
        match self {
            Self::Sandbox(sandbox) if sandbox.isolation == Isolation::Unknown => Some(&[]),
            Self::Sandbox(sandbox) => sandbox.trusted_senders.as_deref(),
            Self::Unnarrowed => None,
        }
    }

    /// The Sandbox clearance whose hidden rows the data gate logs.
    pub fn logged(&self) -> Option<&SandboxClearance> {
        match self {
            Self::Sandbox(sandbox) if !sandbox.enforced => Some(sandbox),
            _ => None,
        }
    }

    /// The label a record this caller writes as `writer_task_id` stores:
    /// `None` for a person or the system.
    pub fn label<'a>(&'a self, writer_task_id: &'a str) -> Option<RecordLabel<'a>> {
        match self {
            Self::Unnarrowed => None,
            Self::Sandbox(sandbox) => Some(RecordLabel {
                writer_task_id: Some(writer_task_id),
                sealed_profile: sandbox.isolation.label_profile(),
            }),
        }
    }
}

impl ScopeContext {
    /// Reserved user id for the internal system principal.
    pub const SYSTEM_USER_ID: &'static str = "system";

    /// Full-access context for an internal system caller: `is_admin = true`
    /// matches every row.
    ///
    /// Each call site is a deliberate bypass; `clippy.toml`'s
    /// `disallowed-methods` refuses one without an `#[expect(...)]` whose
    /// `reason` names why no caller scope applies.
    pub fn system() -> Self {
        Self {
            user_id: Self::SYSTEM_USER_ID.to_string(),
            is_admin: true,
            clearance: Clearance::Unnarrowed,
        }
    }

    /// Context for `user_id`, admin when `is_admin` is set, narrowed to
    /// `clearance` as [`Self::with_clearance`] does. A request that a Sandbox
    /// can make takes this one, rather than [`Self::user`] or [`Self::admin`].
    pub fn new(user_id: impl Into<String>, is_admin: bool, clearance: Clearance) -> Self {
        Self {
            user_id: user_id.into(),
            is_admin,
            clearance: Clearance::Unnarrowed,
        }
        .with_clearance(clearance)
    }

    /// The same caller, narrowed to `clearance`. An enforced Sandbox
    /// clearance also drops `is_admin`: a driver's role never reaches a
    /// Sandbox.
    #[must_use]
    pub fn with_clearance(mut self, clearance: Clearance) -> Self {
        if clearance.enforced_reach().is_some() {
            self.is_admin = false;
        }
        self.clearance = clearance;
        self
    }

    /// Non-admin context for the person `user_id`, or for backend work that
    /// runs as them: [`Clearance::Unnarrowed`].
    pub fn user(user_id: impl Into<String>) -> Self {
        Self::new(user_id, false, Clearance::Unnarrowed)
    }

    /// Admin context for the person `user_id`, or for backend work that runs as
    /// them, which reads and writes every row: [`Clearance::Unnarrowed`].
    pub fn admin(user_id: impl Into<String>) -> Self {
        Self::new(user_id, true, Clearance::Unnarrowed)
    }

    /// Check if this context can read a resource with the given scope.
    ///
    /// Task visibility is not an input here: the public-task read arm lives in
    /// the persistence filter and in callers that already hold the row.
    pub fn can_read(&self, resource: &ScopedResource) -> bool {
        if self.is_admin || resource.reported_by_user(&self.user_id) {
            return true;
        }
        match resource.scope {
            Scope::Global => true,
            Scope::User => resource
                .owner_user_id
                .as_deref()
                .is_some_and(|oid| oid == self.user_id),
        }
    }

    /// Check if this context can write (change or operate) a resource.
    ///
    /// Ownership, plus the public-task and Reporter arms. `visibility` is
    /// `None` for every entity but a Task.
    pub fn can_write(&self, resource: &ScopedResource, visibility: Option<Visibility>) -> bool {
        visibility == Some(Visibility::Public)
            || resource.reported_by_user(&self.user_id)
            || self.is_owner(resource)
    }

    /// Its owner on a `user` row, or an admin. Gates what write must not reach
    /// on a public Task: deleting it, removing its Sandbox, changing its
    /// visibility, and following a Script's output — the last no isolation,
    /// since a writer reaches the same Sandbox through file writes and turns.
    pub fn is_owner(&self, resource: &ScopedResource) -> bool {
        if self.is_admin {
            return true;
        }
        resource.scope == Scope::User
            && resource
                .owner_user_id
                .as_deref()
                .is_some_and(|oid| oid == self.user_id)
    }

    /// Check if this context can create a resource with the requested scope.
    ///
    /// Global requires admin; user-scoped resources must be owned by the
    /// caller.
    pub fn can_create_scope(&self, scope: Scope, owner_user_id: Option<&str>) -> bool {
        if self.is_admin {
            return true;
        }
        match scope {
            Scope::Global => false,
            Scope::User => owner_user_id.is_some_and(|oid| oid == self.user_id),
        }
    }

    /// Semantic gate for task/sandbox creation from a repository.
    ///
    /// Delegates to repository read access today; call sites use this method
    /// anyway so future policy can diverge without hunting for generic reads.
    pub fn can_use_repository(&self, repository: &ScopedResource) -> bool {
        self.can_read(repository)
    }

    /// Whether this context may start work that acts as `target_user_id`.
    ///
    /// Acting as yourself is always allowed; acting as another is an admin
    /// power over a bot only, since a bot has no session for an admin to
    /// borrow.
    pub fn can_run_as(&self, target_user_id: &str, target_is_bot: bool) -> bool {
        self.user_id == target_user_id || (self.is_admin && target_is_bot)
    }
}

// ---------------------------------------------------------------------------
// Actor — the identity a call acts as
// ---------------------------------------------------------------------------

/// The identity a git-host call is made as.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Actor {
    user_id: String,
    /// The person whose work this identity runs, when the two differ.
    person: Option<String>,
}

impl Actor {
    /// A user id chosen by a rule this band cannot express — the GitHub PR
    /// Adapter's outbound precedence and webhook sender mapping, both in
    /// `adapter-github-pr/src/auth.rs`.
    pub fn of(user_id: impl Into<String>) -> Self {
        Self {
            user_id: user_id.into(),
            person: None,
        }
    }

    /// The caller of a request. An admin acts as themselves, never as the owner
    /// of what they are looking at.
    pub fn caller(ctx: &ScopeContext) -> Self {
        Self::of(ctx.user_id.clone())
    }

    /// The owner of a scoped resource — a Task, say.
    ///
    /// Reads [`ScopedResource::owner_user_id`], filled from `owner_user_id`
    /// falling back to `created_by`, so this cannot drift from
    /// `Task::scoped_resource`.
    pub fn owner_of(resource: &ScopedResource) -> Option<Self> {
        resource
            .owner_user_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(Self::of)
    }

    /// The identity a Workspace runs as, falling back to the owner of the work.
    ///
    /// A Workspace names the account its Tasks act as, so it outranks whoever
    /// started the Task.
    pub fn run_as(workspace_run_as_user_id: Option<&str>, owner: Option<Self>) -> Option<Self> {
        workspace_run_as_user_id
            .filter(|id| !id.is_empty())
            .map(Self::of)
            .or(owner)
    }

    /// The same identity, running work owned by `person`.
    ///
    /// A `person` equal to the identity itself, or empty, is no person: the
    /// identity already acts with that person's own access.
    #[must_use]
    pub fn on_behalf_of(mut self, person: Option<&str>) -> Self {
        self.person = person
            .filter(|id| !id.is_empty() && *id != self.user_id)
            .map(ToOwned::to_owned);
        self
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// The person whose repository access caps a token minted for this
    /// identity, if it runs someone else's work.
    pub fn person(&self) -> Option<&str> {
        self.person.as_deref()
    }
}

impl std::fmt::Display for Actor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_id)
    }
}

// ---------------------------------------------------------------------------
// AccessControlError
// ---------------------------------------------------------------------------

/// Why an access-control decision refused.
#[derive(Debug, thiserror::Error)]
pub enum AccessControlError {
    #[error("Bad request: {0}")]
    BadRequest(String),
    #[error("Forbidden: {0}")]
    Forbidden(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(enforced: bool) -> Clearance {
        Clearance::Sandbox(SandboxClearance {
            sandbox_id: "sbx".to_string(),
            isolation: Isolation::Sealed {
                profile: "p".to_string(),
            },
            reach: Some(std::sync::Arc::from(vec!["own".to_string()])),
            feedback_handle: false,
            handles_all_feedback: false,
            enforced,
            trusted_senders: Default::default(),
        })
    }

    fn isolated(isolation: Isolation, enforced: bool) -> Clearance {
        let Clearance::Sandbox(mut clearance) = sandbox(enforced) else {
            unreachable!()
        };
        clearance.isolation = isolation;
        Clearance::Sandbox(clearance)
    }

    #[test]
    fn only_an_enforced_sandbox_of_a_known_isolation_binds_it() {
        assert_eq!(sandbox(false).enforced_isolation(), None);
        assert_eq!(Clearance::Unnarrowed.enforced_isolation(), None);
        assert_eq!(
            sandbox(true).enforced_isolation(),
            Some(serde_json::json!({"profile": "p"}))
        );
        assert_eq!(
            isolated(Isolation::Trusted, true).enforced_isolation(),
            Some(serde_json::json!({"profile": null}))
        );
        assert_eq!(
            isolated(Isolation::Unknown, true).enforced_isolation(),
            None
        );
    }

    #[test]
    fn only_an_enforced_sandbox_clearance_binds_its_reach() {
        assert_eq!(Clearance::Unnarrowed.enforced_reach(), None);
        assert_eq!(sandbox(false).enforced_reach(), None);
        assert_eq!(
            sandbox(true).enforced_reach(),
            Some(&["own".to_string()][..])
        );
        assert!(sandbox(false).logged().is_some());
        assert!(sandbox(true).logged().is_none());
    }

    #[test]
    fn only_a_sandbox_a_policy_granted_feedback_handle_handles_all_feedback() {
        assert!(!Clearance::Unnarrowed.handles_all_feedback());
        assert!(!sandbox(true).handles_all_feedback());
        let Clearance::Sandbox(mut granted) = sandbox(false) else {
            unreachable!()
        };
        granted.feedback_handle = true;
        assert!(!Clearance::Sandbox(granted.clone()).handles_all_feedback());
        granted.handles_all_feedback = true;
        assert!(Clearance::Sandbox(granted).handles_all_feedback());
    }

    #[test]
    fn only_a_sandbox_labels_what_it_writes() {
        assert_eq!(Clearance::Unnarrowed.label("own"), None);
        assert_eq!(
            sandbox(false).label("own"),
            Some(RecordLabel {
                writer_task_id: Some("own"),
                sealed_profile: Some("p"),
            })
        );
    }

    #[test]
    fn an_unknown_sandbox_labels_unresolved_and_an_unread_reach_binds_no_task() {
        let Clearance::Sandbox(mut unknown) = sandbox(true) else {
            unreachable!()
        };
        unknown.isolation = Isolation::Unknown;
        unknown.reach = None;
        let unknown = Clearance::Sandbox(unknown);
        assert_eq!(unknown.sealed_profile(), None);
        assert_eq!(
            unknown.label("own").map(|l| l.sealed_profile),
            Some(Some(UNRESOLVED_PROFILE))
        );
        assert_eq!(unknown.enforced_reach(), Some(&[][..]));
    }

    #[test]
    fn an_enforced_sandbox_clearance_drops_the_drivers_admin_role() {
        assert!(
            !ScopeContext::admin("a")
                .with_clearance(sandbox(true))
                .is_admin
        );
        assert!(
            ScopeContext::admin("a")
                .with_clearance(sandbox(false))
                .is_admin
        );
    }

    #[test]
    fn scope_serde_roundtrip() {
        assert_eq!(serde_json::to_string(&Scope::Global).unwrap(), "\"global\"");
        assert_eq!(serde_json::to_string(&Scope::User).unwrap(), "\"user\"");

        let parsed: Scope = serde_json::from_str("\"user\"").unwrap();
        assert_eq!(parsed, Scope::User);
        assert!(serde_json::from_str::<Scope>("\"team\"").is_err());
    }

    #[test]
    fn scope_try_from() {
        assert_eq!(Scope::try_from("global"), Ok(Scope::Global));
        assert_eq!(Scope::try_from("user"), Ok(Scope::User));
        assert!(Scope::try_from("team").is_err());
        assert!(Scope::try_from("invalid").is_err());
    }

    #[test]
    fn scope_try_from_owned_string() {
        // The owned form is what a persisted column is read back through.
        assert_eq!(Scope::try_from("global".to_string()), Ok(Scope::Global));
        assert_eq!(Scope::try_from("user".to_string()), Ok(Scope::User));
        assert!(Scope::try_from("team".to_string()).is_err());
    }

    #[test]
    fn system_context_matches_every_scope() {
        let ctx = ScopeContext::system();
        assert!(ctx.is_admin);
        assert_eq!(ctx.user_id, ScopeContext::SYSTEM_USER_ID);
        // is_admin short-circuits every read/write policy, so the system
        // principal can reach any scoped row regardless of owner.
        assert!(ctx.can_read(&ScopedResource::borrowed(Scope::User, Some("someone"))));
        assert!(ctx.can_write(&ScopedResource::borrowed(Scope::Global, None), None));
    }

    #[test]
    fn a_reporter_reads_and_writes_without_owning() {
        let task =
            ScopedResource::borrowed(Scope::User, Some("loop-user")).reported_by(Some("ada"));
        let ada = ScopeContext::user("ada");
        assert!(ada.can_read(&task));
        assert!(ada.can_write(&task, Some(Visibility::Private)));
        assert!(!ada.is_owner(&task));
        assert!(!ScopeContext::user("bob").can_read(&task));
    }

    #[test]
    fn create_policy_requires_admin_for_global_and_self_for_user() {
        let ctx = ScopeContext::user("u1");
        assert!(ctx.can_create_scope(Scope::User, Some("u1")));
        assert!(!ctx.can_create_scope(Scope::User, Some("u2")));
        assert!(!ctx.can_create_scope(Scope::User, None));
        assert!(!ctx.can_create_scope(Scope::Global, None));

        let admin = ScopeContext::admin("root");
        assert!(admin.can_create_scope(Scope::Global, None));
    }

    #[test]
    fn run_as_allows_self_or_an_admin_over_a_bot() {
        let user = ScopeContext::user("u1");
        let admin = ScopeContext {
            is_admin: true,
            ..user.clone()
        };

        assert!(user.can_run_as("u1", false));
        assert!(!user.can_run_as("u2", false));
        assert!(!user.can_run_as("bot", true), "a bot needs admin too");

        assert!(admin.can_run_as("bot", true));
        assert!(
            !admin.can_run_as("u2", false),
            "an admin may not borrow a person's account"
        );
    }

    #[test]
    fn repository_use_delegates_to_read_policy() {
        let ctx = ScopeContext::user("u1");

        for resource in [
            ScopedResource::borrowed(Scope::Global, None),
            ScopedResource::borrowed(Scope::User, Some("u1")),
            ScopedResource::borrowed(Scope::User, Some("u2")),
        ] {
            assert_eq!(ctx.can_use_repository(&resource), ctx.can_read(&resource));
        }
    }

    #[test]
    fn missing_owner_is_denied_for_user_scope() {
        let ctx = ScopeContext::user("u1");
        let ownerless = ScopedResource::borrowed(Scope::User, None);

        assert!(!ctx.can_read(&ownerless));
        assert!(!ctx.can_write(&ownerless, None));
        assert!(!ctx.is_owner(&ownerless));
    }

    #[test]
    fn write_follows_visibility_where_ownership_does_not() {
        let stranger = ScopeContext::user("stranger");
        let owned = ScopedResource::borrowed(Scope::User, Some("owner"));

        assert!(stranger.can_write(&owned, Some(Visibility::Public)));
        assert!(!stranger.can_write(&owned, Some(Visibility::Private)));
        assert!(!stranger.can_write(&owned, None));
        assert!(!stranger.is_owner(&owned));

        // An unowned row names nobody to match, so write still follows
        // visibility and ownership has no path at all.
        let unowned = ScopedResource::borrowed(Scope::User, None);
        assert!(stranger.can_write(&unowned, Some(Visibility::Public)));
        assert!(!stranger.is_owner(&unowned));
    }

    // -- policy matrix --
    //
    // Exhaustive allow/deny table over actor × owned/unowned Task × visibility ×
    // action. This test IS the policy's documentation: any behavioral change
    // to access control must show up as a diff in the expected table below.

    #[test]
    fn policy_matrix() {
        let owner = "owner";

        let actors: Vec<(&str, ScopeContext)> = vec![
            ("owner", ScopeContext::user(owner)),
            ("other", ScopeContext::user("other")),
            ("admin", ScopeContext::admin("root")),
        ];

        let tasks = [
            ("owned", ScopedResource::task(Some(owner))),
            ("unowned", ScopedResource::task(None)),
        ];

        let verdict = |allowed: bool| if allowed { "allow" } else { "deny" };
        let mut lines = Vec::new();
        for (kind, task) in &tasks {
            for visibility in [Visibility::Private, Visibility::Public] {
                let public = visibility == Visibility::Public;
                for (actor_name, ctx) in &actors {
                    // read: pure policy plus the SQL filter's public-task arm.
                    let read = ctx.can_read(task) || public;
                    // write: messages, turns, the Sandbox, the Task's own
                    // fields. Visibility grants it.
                    let write = ctx.can_write(task, Some(visibility));
                    // owner: delete, cleanup, visibility, the terminal. It
                    // never follows from visibility.
                    let owns = ctx.is_owner(task);
                    lines.push(format!(
                        "{kind:<7} {vis:<7} {actor_name:<5} \
                         read={} write={} owner={}",
                        verdict(read),
                        verdict(write),
                        verdict(owns),
                        vis = if public { "public" } else { "private" },
                    ));
                }
            }
        }

        let expected = "\
owned   private owner read=allow write=allow owner=allow
owned   private other read=deny write=deny owner=deny
owned   private admin read=allow write=allow owner=allow
owned   public  owner read=allow write=allow owner=allow
owned   public  other read=allow write=allow owner=deny
owned   public  admin read=allow write=allow owner=allow
unowned private owner read=deny write=deny owner=deny
unowned private other read=deny write=deny owner=deny
unowned private admin read=allow write=allow owner=allow
unowned public  owner read=allow write=allow owner=deny
unowned public  other read=allow write=allow owner=deny
unowned public  admin read=allow write=allow owner=allow";
        assert_eq!(lines.join("\n"), expected);
    }

    // -- actor --

    #[test]
    fn a_caller_acts_as_themselves_even_as_admin() {
        let ctx = ScopeContext::admin("admin");
        assert_eq!(Actor::caller(&ctx).user_id(), "admin");
    }

    #[test]
    fn owner_of_falls_back_to_created_by_through_scoped_resource() {
        // `Task::scoped_resource` is `owner_user_id.or(created_by)`, so a row
        // predating `owner_user_id` still names an identity here.
        let backfilled = ScopedResource::borrowed(Scope::User, Some("creator"));
        assert_eq!(
            Actor::owner_of(&backfilled),
            Some(Actor::of("creator")),
            "a resource carrying only created_by must still name an actor"
        );

        let ownerless = ScopedResource::borrowed(Scope::Global, None);
        assert_eq!(Actor::owner_of(&ownerless), None);
    }

    #[test]
    fn a_workspace_run_as_identity_outranks_the_owner() {
        let owner = Some(Actor::of("starter"));
        assert_eq!(
            Actor::run_as(Some("bot"), owner.clone()),
            Some(Actor::of("bot"))
        );
        assert_eq!(Actor::run_as(None, owner.clone()), owner);
        assert_eq!(
            Actor::run_as(Some(""), owner.clone()),
            owner,
            "an empty column is not a named identity"
        );
        assert_eq!(Actor::run_as(None, None), None);
    }

    #[test]
    fn an_identity_running_its_own_work_has_no_person() {
        assert_eq!(
            Actor::of("bot").on_behalf_of(Some("ada")).person(),
            Some("ada")
        );
        assert_eq!(Actor::of("ada").on_behalf_of(Some("ada")).person(), None);
        assert_eq!(Actor::of("bot").on_behalf_of(Some("")).person(), None);
        assert_eq!(Actor::of("bot").on_behalf_of(None).person(), None);
    }
}

/// The scope and owner a new row is created with.
///
/// arch-allow(floor-type-admission): consumers reach it only through
/// `resolve_scope_for_create`'s result and never name it.
#[derive(Debug, Clone)]
pub struct ResolvedScope {
    pub scope: Scope,
    pub owner_user_id: Option<String>,
}

/// Resolve the scope for a new resource: defaults to `User` owned by the
/// caller; requesting `Global` requires admin.
pub fn resolve_scope_for_create(
    ctx: &ScopeContext,
    requested_scope: Option<Scope>,
) -> Result<ResolvedScope, AccessControlError> {
    let scope = requested_scope.unwrap_or(Scope::User);
    let owner_user_id = (scope == Scope::User).then(|| ctx.user_id.clone());

    if !ctx.can_create_scope(scope, owner_user_id.as_deref()) {
        return Err(AccessControlError::Forbidden(format!(
            "Cannot create {scope} scoped resources"
        )));
    }

    Ok(ResolvedScope {
        scope,
        owner_user_id,
    })
}

pub fn ensure_can_use_repository(
    ctx: &ScopeContext,
    repository: &ScopedResource,
) -> Result<(), AccessControlError> {
    if ctx.can_use_repository(repository) {
        Ok(())
    } else {
        Err(AccessControlError::Forbidden(
            "No access to repository".to_string(),
        ))
    }
}
