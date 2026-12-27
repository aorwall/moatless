//! The one verification layer every task-scoped RPC here goes through.

use std::sync::Arc;

use tonic::{Request, Status};
use tracing::warn;

use moatless_types::access_control::{Clearance, ScopeContext};
use moatless_types::task::TaskStatus;

use moatless_core::sandbox_jwt as jwt;
use moatless_ports::identity::CommitIdentity;
use moatless_tasks::task::operations::TaskCommands;

use crate::proxy::caller::{CallerError, SandboxCallers};
use crate::sandbox_access::SandboxAccesses;

/// A resolved authorization to act on one task over the sandbox gRPC API.
///
/// Produced by [`SandboxAuthorizer`]; its `ctx` is what a handler runs its
/// scoped DB work as.
#[derive(Debug)]
pub(crate) struct TaskGrant {
    /// The sandbox the task is a member of.
    pub sandbox_id: String,
    /// The caller's scope context (user id + platform-admin flag).
    pub ctx: ScopeContext,
    /// The caller's login. Empty for the dev bypass.
    pub login: String,
    /// The token generation the caller's token carries, which is current.
    pub token_generation: i64,
}

/// Token-level verdict from verifying a bearer token's signature, before the
/// DB-backed task-grant resolution in [`SandboxAuthorizer::resolve_grant`].
pub(super) enum VerifiedToken {
    /// Test-only bypass. Constructed only via
    /// [`SandboxAuthorizer::dev_unauthenticated`], so the bypass has one
    /// origin.
    #[cfg(any(test, feature = "db-tests"))]
    DevBypass,
    /// A token carrying a `taskId` claim (the post-binding norm). The claim is
    /// authoritative; the request's `task_id` must equal it.
    TaskBound {
        claims: jwt::UserTokenClaims,
        task_id: String,
    },
    /// A token carrying a `sandboxId` claim. The requested task must be a
    /// member of that sandbox.
    SandboxBound {
        claims: jwt::UserTokenClaims,
        sandbox_id: String,
    },
}

/// The single verification layer for the sandbox gRPC API.
///
/// Every RPC begins at [`authorize`](Self::authorize), or
/// [`authorize_bootstrap`](Self::authorize_bootstrap) for the one
/// `GetCredentials` exception.
pub struct SandboxAuthorizer {
    key: TokenKey,
    /// Task DAO, for the control gate.
    tasks: Option<Arc<TaskCommands>>,
    /// The platform-admin lookup behind the control gate.
    users: Option<Arc<dyn CommitIdentity>>,
    /// Where a granted call's decision-log line goes; `None` logs nothing, as
    /// with no sealed profile.
    accesses: Option<Arc<SandboxAccesses>>,
    /// What a Sandbox caller's clearance is read from; `None` leaves it unread.
    clearance: Option<Arc<SandboxAccesses>>,
}

/// What a bearer token is verified by.
enum TokenKey {
    /// Every token, its generation and its driver, refusing all of them in a
    /// deployment with no `TASK_TOKEN_SECRET`.
    Callers(Arc<SandboxCallers>),
    /// Every caller is trusted with a system-scope grant for the task it names.
    #[cfg(any(test, feature = "db-tests"))]
    DevBypass,
}

impl SandboxAuthorizer {
    /// Production constructor: verify every token through `callers`.
    pub(crate) fn new(
        callers: Arc<SandboxCallers>,
        tasks: Option<Arc<TaskCommands>>,
        users: Option<Arc<dyn CommitIdentity>>,
    ) -> Self {
        Self {
            key: TokenKey::Callers(callers),
            tasks,
            users,
            accesses: None,
            clearance: None,
        }
    }

    /// Log each granted call's [`moatless_access::decide`] verdict to `accesses`.
    pub(crate) fn with_access(mut self, accesses: Option<Arc<SandboxAccesses>>) -> Self {
        self.accesses = accesses;
        self
    }

    /// Read each Sandbox caller's clearance from `accesses`.
    pub(crate) fn with_clearance(mut self, accesses: Arc<SandboxAccesses>) -> Self {
        self.clearance = Some(accesses);
        self
    }

    /// Test constructor: every request is trusted and mapped to a system-scope
    /// grant for whatever task it names. The only place the bypass is built.
    #[cfg(any(test, feature = "db-tests"))]
    pub(crate) fn dev_unauthenticated(
        tasks: Option<Arc<TaskCommands>>,
        users: Option<Arc<dyn CommitIdentity>>,
    ) -> Self {
        Self {
            key: TokenKey::DevBypass,
            tasks,
            users,
            accesses: None,
            clearance: None,
        }
    }

    /// The verifier behind a token-bearing grant; the dev bypass checks no
    /// generation, so it never asks.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "only a build with `DevBypass` returns the error"
    )]
    fn callers(&self) -> Result<&SandboxCallers, Status> {
        match &self.key {
            TokenKey::Callers(callers) => Ok(callers),
            #[cfg(any(test, feature = "db-tests"))]
            TokenKey::DevBypass => Err(Status::internal("Token generations not configured")),
        }
    }

    /// Extract and verify the bearer token from request metadata.
    ///
    /// `allow_bootstrap` is set only for `GetCredentials`; the grant is
    /// resolved separately by [`resolve_grant`](Self::resolve_grant) since a
    /// streaming RPC's `task_id` arrives in-band, not yet known here.
    pub(super) fn verify_token<T>(
        &self,
        request: &Request<T>,
        allow_bootstrap: bool,
    ) -> Result<VerifiedToken, Status> {
        #[allow(
            clippy::infallible_destructuring_match,
            reason = "a build with `DevBypass` has a second arm"
        )]
        let callers = match &self.key {
            TokenKey::Callers(callers) => callers,
            #[cfg(any(test, feature = "db-tests"))]
            TokenKey::DevBypass => return Ok(VerifiedToken::DevBypass),
        };

        let auth_header = request
            .metadata()
            .get("authorization")
            .ok_or_else(|| Status::unauthenticated("Missing authorization header"))?
            .to_str()
            .map_err(|_| Status::unauthenticated("Invalid authorization header"))?;
        let token = auth_header
            .strip_prefix("Bearer ")
            .ok_or_else(|| Status::unauthenticated("Invalid authorization format"))?;

        let claims = callers
            .claims(token, allow_bootstrap)
            .map_err(|e| match e {
                CallerError::Upstream(e) => Status::unavailable(e),
                CallerError::Unauthorized(_) | CallerError::SandboxGone => {
                    Status::unauthenticated(e.to_string())
                }
            })?;

        if let Some(sandbox_id) = claims.sandbox_id.clone() {
            return Ok(VerifiedToken::SandboxBound { claims, sandbox_id });
        }
        match claims.task_id.clone() {
            Some(task_id) => Ok(VerifiedToken::TaskBound { claims, task_id }),
            None => Err(Status::unauthenticated(
                "Token missing sandbox binding (sandboxId claim)",
            )),
        }
    }

    /// Resolve a verified token to a [`TaskGrant`] for `request_task_id`,
    /// refusing a token from an older generation of the granted Sandbox, or
    /// one minted for anyone but its driver.
    pub(super) async fn resolve_grant(
        &self,
        verified: VerifiedToken,
        request_task_id: &str,
    ) -> Result<TaskGrant, Status> {
        let generation = match &verified {
            #[cfg(any(test, feature = "db-tests"))]
            VerifiedToken::DevBypass => None,
            VerifiedToken::TaskBound { claims, .. }
            | VerifiedToken::SandboxBound { claims, .. } => Some(claims.generation),
        };
        let grant = self.resolve_membership(verified, request_task_id).await?;
        if let Some(generation) = generation {
            self.require_current_generation(&grant, generation).await?;
            self.require_driver(&grant).await?;
        }
        Ok(grant)
    }

    /// Require the grant's user to be the one the Sandbox's tokens are minted
    /// for: its driver, else its owner. A global Sandbox with neither passes
    /// deliberately, leaving the write check alone to decide: refusing would
    /// lock out every token of a Sandbox no person owns.
    async fn require_driver(&self, grant: &TaskGrant) -> Result<(), Status> {
        let token_user = self
            .callers()?
            .driver(&grant.sandbox_id)
            .await
            .map_err(|e| {
                warn!(error = %e, sandbox_id = %grant.sandbox_id, "Failed to read the sandbox driver");
                Status::unavailable("Failed to read the sandbox driver")
            })?;
        match token_user {
            Some(driver) if driver != grant.ctx.user_id => {
                warn!(
                    sandbox_id = %grant.sandbox_id,
                    user_id = %grant.ctx.user_id,
                    driver = %driver,
                    "Rejected sandbox gRPC call: caller is not the sandbox's driver"
                );
                Err(Status::unauthenticated("Token has been superseded"))
            }
            _ => Ok(()),
        }
    }

    async fn require_current_generation(
        &self,
        grant: &TaskGrant,
        generation: i64,
    ) -> Result<(), Status> {
        self.callers()?
            .require_current(&grant.sandbox_id, generation)
            .await
            .map_err(|e| {
                warn!(
                    error = %e,
                    sandbox_id = %grant.sandbox_id,
                    presented = generation,
                    "Rejected sandbox gRPC call: token generation not current"
                );
                match e {
                    jwt::GenerationError::Lookup(_) => {
                        Status::unavailable("Failed to read the token generation")
                    }
                    jwt::GenerationError::Stale { .. } | jwt::GenerationError::NoSandbox => {
                        Status::unauthenticated("Token has been superseded")
                    }
                }
            })
    }

    async fn resolve_membership(
        &self,
        verified: VerifiedToken,
        request_task_id: &str,
    ) -> Result<TaskGrant, Status> {
        match verified {
            #[cfg(any(test, feature = "db-tests"))]
            VerifiedToken::DevBypass => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "dev-only grant from `SandboxAuthorizer::dev_unauthenticated`"
                )]
                let ctx = ScopeContext::system();
                Ok(TaskGrant {
                    sandbox_id: request_task_id.to_string(),
                    ctx,
                    login: String::new(),
                    token_generation: 0,
                })
            }
            VerifiedToken::TaskBound { claims, task_id } => {
                if task_id != request_task_id {
                    warn!(
                        claim_task_id = %task_id,
                        request_task_id,
                        user_id = %claims.user_id,
                        "Rejected sandbox gRPC call: token task binding does not match request"
                    );
                    return Err(Status::permission_denied(
                        "Token is not valid for this task",
                    ));
                }
                self.resolve_write(&claims, request_task_id).await
            }
            VerifiedToken::SandboxBound { claims, sandbox_id } => {
                self.resolve_sandbox_membership(&claims, request_task_id, &sandbox_id)
                    .await
            }
        }
    }

    /// Verify + resolve in one step: the standard entrypoint for task-scoped
    /// RPCs.
    pub(super) async fn authorize<T>(
        &self,
        request: &Request<T>,
        request_task_id: &str,
    ) -> Result<TaskGrant, Status> {
        let verified = self.verify_token(request, false)?;
        let grant = self.resolve_grant(verified, request_task_id).await?;
        self.record(request.extensions().get(), &grant, request_task_id)
            .await;
        Ok(grant)
    }

    /// Like [`authorize`](Self::authorize) but also accepts the bootstrap token
    /// and refuses a closed Task — used by `GetCredentials` alone.
    pub(super) async fn authorize_bootstrap<T>(
        &self,
        request: &Request<T>,
        request_task_id: &str,
    ) -> Result<TaskGrant, Status> {
        let verified = self.verify_token(request, true)?;
        let grant = self.resolve_grant(verified, request_task_id).await?;
        self.require_live_sandbox(&grant, request_task_id).await?;
        self.record(request.extensions().get(), &grant, request_task_id)
            .await;
        Ok(grant)
    }

    /// Refuse credentials to `task_id` once it is closed, unless another Member
    /// Task of its Sandbox is live: a shared pod renews under its founding
    /// Task's id for as long as it runs, so refusing on that Task's status
    /// alone would end the credentials of every Member still working.
    async fn require_live_sandbox(&self, grant: &TaskGrant, task_id: &str) -> Result<(), Status> {
        let Some(tasks) = self.tasks.as_ref() else {
            return Ok(());
        };
        let unreadable = |error: sqlx::Error| {
            warn!(%error, task_id, "Failed to read whether the task is closed");
            Status::unavailable("Failed to read the task's status")
        };
        let closed = tasks
            .find_by_id(task_id, &grant.ctx)
            .await
            .map_err(unreadable)?
            .is_some_and(|task| task.status == TaskStatus::Closed);
        if !closed
            || !tasks
                .list_sandbox_members(std::slice::from_ref(&grant.sandbox_id))
                .await
                .map_err(unreadable)?
                .is_empty()
        {
            return Ok(());
        }
        warn!(task_id, sandbox_id = %grant.sandbox_id, "Refused credentials for a closed task");
        Err(Status::permission_denied("The task is closed"))
    }

    /// Writes the decision-log line for the call's `operation`, which
    /// [`super::calls::mark`] named. Refuses nothing: the lockdown is
    /// log-only for one release.
    pub(super) async fn record(
        &self,
        operation: Option<&moatless_access::Operation>,
        grant: &TaskGrant,
        task_id: &str,
    ) {
        let (Some(accesses), Some(operation)) = (&self.accesses, operation) else {
            return;
        };
        // `decide` permits every `Own` read and drive, so its line is a `debug`
        // allow: skip the store read on the event stream unless it is shown.
        let own = matches!(
            operation,
            moatless_access::Operation::ReadTask(moatless_access::Target::Own)
                | moatless_access::Operation::DriveTask(moatless_access::Target::Own)
        );
        if own && !tracing::enabled!(target: moatless_access::DECISION_LOG, tracing::Level::DEBUG) {
            return;
        }
        accesses
            .log_sandbox("grpc", &grant.sandbox_id, task_id, *operation)
            .await;
    }

    /// The DB-backed write gate: load the task through the caller's scoped read
    /// (an invisible task is a plain `NotFound`), then require `ctx.can_write`.
    /// [`require_driver`](Self::require_driver) narrows a public task's
    /// writers to the one whose credentials the pod holds.
    async fn resolve_write(
        &self,
        claims: &jwt::UserTokenClaims,
        task_id: &str,
    ) -> Result<TaskGrant, Status> {
        let tasks = self
            .tasks
            .as_ref()
            .ok_or_else(|| Status::internal("Tasks repository not configured"))?;

        // The token names only the Task, so the Task names the Sandbox.
        let driver = self.driver_scope(claims).await?;
        let task = tasks
            .find_by_id(task_id, &driver)
            .await
            .map_err(|e| {
                warn!(error = %e, task_id, "resolve_write: task lookup failed");
                Status::internal("Failed to load task")
            })?
            .ok_or_else(|| Status::not_found("Task not found"))?;
        let ctx = driver.with_clearance(self.clearance_of(task.sandbox_id()).await);

        if ctx.can_write(&task.scoped_resource(), Some(task.visibility)) {
            Ok(TaskGrant {
                sandbox_id: task.sandbox_id().to_string(),
                login: claims.login.clone(),
                ctx,
                token_generation: claims.generation,
            })
        } else {
            warn!(
                task_id,
                user_id = %claims.user_id,
                "Rejected sandbox gRPC call: caller not authorized for task"
            );
            Err(Status::permission_denied("Not authorized for this task"))
        }
    }

    async fn resolve_sandbox_membership(
        &self,
        claims: &jwt::UserTokenClaims,
        task_id: &str,
        sandbox_id: &str,
    ) -> Result<TaskGrant, Status> {
        let tasks = self
            .tasks
            .as_ref()
            .ok_or_else(|| Status::internal("Tasks repository not configured"))?;

        let ctx = self
            .driver_scope(claims)
            .await?
            .with_clearance(self.clearance_of(sandbox_id).await);
        let task = tasks
            .find_by_id(task_id, &ctx)
            .await
            .map_err(|e| {
                warn!(error = %e, task_id, sandbox_id, "resolve_sandbox_membership: task lookup failed");
                Status::permission_denied("Sandbox membership could not be confirmed")
            })?
            .ok_or_else(|| Status::permission_denied("Task is not a member of this sandbox"))?;

        let task_sandbox_id = task.sandbox_id();
        if task_sandbox_id != sandbox_id {
            warn!(
                task_id,
                task_sandbox_id,
                claim_sandbox_id = %sandbox_id,
                user_id = %claims.user_id,
                "Rejected sandbox gRPC call: token sandbox binding does not match task membership"
            );
            return Err(Status::permission_denied(
                "Token is not valid for this task's sandbox",
            ));
        }
        if !ctx.can_write(&task.scoped_resource(), Some(task.visibility)) {
            return Err(Status::permission_denied("Not authorized for this task"));
        }

        Ok(TaskGrant {
            sandbox_id: sandbox_id.to_string(),
            login: claims.login.clone(),
            ctx,
            token_generation: claims.generation,
        })
    }

    /// The token's driver, before their Sandbox's clearance narrows them. The
    /// sandbox JWT carries only `user_id`/`login`; the platform-admin flag
    /// requires one DB lookup.
    async fn driver_scope(&self, claims: &jwt::UserTokenClaims) -> Result<ScopeContext, Status> {
        let user_uuid = claims
            .user_id
            .parse::<uuid::Uuid>()
            .map_err(|_| Status::unauthenticated("Invalid user id in token"))?;
        Ok(ScopeContext::new(
            claims.user_id.clone(),
            self.user_is_admin(&user_uuid).await,
            Clearance::Unnarrowed,
        ))
    }

    async fn clearance_of(&self, sandbox_id: &str) -> Clearance {
        match &self.clearance {
            Some(accesses) => moatless_core::clearance::read(accesses.as_ref(), sandbox_id).await,
            None => moatless_core::clearance::unread(sandbox_id),
        }
    }

    /// Platform-admin check for the control gate. Missing repo or a lookup
    /// error is treated as "not admin" (fail closed).
    async fn user_is_admin(&self, user_id: &uuid::Uuid) -> bool {
        match self.users.as_ref() {
            Some(users) => matches!(
                users.is_platform_admin(&user_id.to_string()).await,
                Ok(true)
            ),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::claims_for;
    use super::super::test_support::service_with;
    use super::super::test_support::task_fixture;
    use super::super::test_support::tasks_returning;
    use super::super::test_support::uid;
    use super::super::test_support::users_admin;
    use super::super::test_support::users_regular;
    use super::*;

    // The scoped read's SQL filter is covered by `scope.rs` tests; these
    // exercise the control-gate composition and the token binding check.

    use moatless_types::task::Visibility;

    #[tokio::test]
    async fn assert_task_access_allows_user_task_for_owner() {
        let svc = service_with(
            tasks_returning(Some(task_fixture(Some("owner")))),
            users_regular(),
        );
        assert!(
            svc.authorizer
                .resolve_write(&claims_for("owner"), "task-1")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn assert_task_access_denies_user_task_for_non_owner() {
        // A user-scoped task belongs only to its owner; a different caller with a
        // valid JWT must be rejected even though the token itself is genuine.
        let svc = service_with(
            tasks_returning(Some(task_fixture(Some("owner")))),
            users_regular(),
        );
        let err = svc
            .authorizer
            .resolve_write(&claims_for("attacker"), "task-1")
            .await
            .expect_err("non-owner must be denied");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    /// Public visibility grants write; which writer holds the pod is
    /// [`SandboxAuthorizer::require_driver`]'s question, tested below.
    #[tokio::test]
    async fn assert_task_access_public_visibility_grants_write() {
        let mut task = task_fixture(Some("owner"));
        task.visibility = Visibility::Public;
        let svc = service_with(tasks_returning(Some(task)), users_regular());
        assert!(
            svc.authorizer
                .resolve_write(&claims_for("stranger"), "task-1")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn assert_task_access_ownerless_task_requires_admin() {
        // A task with no owner is controlled by admins alone.
        let denied = service_with(tasks_returning(Some(task_fixture(None))), users_regular());
        let err = denied
            .authorizer
            .resolve_write(&claims_for("stranger"), "task-1")
            .await
            .expect_err("non-admin must not control an ownerless task");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        let allowed = service_with(tasks_returning(Some(task_fixture(None))), users_admin());
        assert!(
            allowed
                .authorizer
                .resolve_write(&claims_for("admin"), "task-1")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn assert_task_access_admin_bypasses_ownership() {
        // A platform admin controls any task, even one they don't own.
        let svc = service_with(
            tasks_returning(Some(task_fixture(Some("other-user")))),
            users_admin(),
        );
        assert!(
            svc.authorizer
                .resolve_write(&claims_for("admin"), "task-1")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn assert_task_access_missing_task_is_not_found() {
        // Covers both a nonexistent task and one the scoped read filtered out —
        // an invisible task is indistinguishable from a missing one, like the
        // HTTP 404.
        let svc = service_with(tasks_returning(None), users_regular());
        let err = svc
            .authorizer
            .resolve_write(&claims_for("anyone"), "ghost")
            .await
            .expect_err("missing task must error");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    /// Build a `TaskBound` verdict for the given owner + claimed task, as
    /// `verify_token` would produce from a task-bound JWT.
    fn task_bound(user_id: &str, claim_task_id: &str) -> VerifiedToken {
        let mut claims = claims_for(user_id);
        claims.task_id = Some(claim_task_id.to_string());
        VerifiedToken::TaskBound {
            claims,
            task_id: claim_task_id.to_string(),
        }
    }

    #[tokio::test]
    async fn task_bound_token_mismatch_is_denied() {
        // A token minted for task-1 must not act on task-2, even if its user
        // owns task-2 — the binding is the first, request-independent gate. The
        // control check never runs (no task load), so the repo returns nothing.
        let svc = service_with(tasks_returning(None), users_regular());
        let err = svc
            .authorizer
            .resolve_grant(task_bound("owner", "task-1"), "task-2")
            .await
            .expect_err("token bound to a different task must be denied");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn task_bound_token_match_allows_owner() {
        // Matching binding + owner control → granted, with the sandbox binding
        // echoed back on the grant.
        let grant = owner_task_at_generation(0)
            .resolve_grant(task_bound("owner", "task-1"), "task-1")
            .await
            .expect("matching binding + owner must be granted");
        assert_eq!(grant.sandbox_id, "task-1");
        assert!(
            matches!(&grant.ctx.clearance, Clearance::Sandbox(s) if s.sandbox_id == "task-1"),
            "a token naming only its Task is still a Sandbox's"
        );
    }

    #[tokio::test]
    async fn without_a_secret_every_caller_is_refused() {
        let authorizer = SandboxAuthorizer::new(
            callers(None, jwt::StaticTokenGenerations::default()),
            None,
            None,
        );
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("authorization", "Bearer anything".parse().unwrap());

        let err = authorizer
            .verify_token(&request, true)
            .err()
            .expect("no secret must not trust the caller");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }

    /// An enforcing authorizer over `owner`'s `task-1`, its own Sandbox at
    /// `generation`.
    fn owner_task_at_generation(generation: i64) -> SandboxAuthorizer {
        task_driven_by(Visibility::Private, generation, "owner")
    }

    /// An enforcing authorizer over `owner`'s `task-1` at `generation`, its
    /// tokens minted for `driver`.
    fn task_driven_by(visibility: Visibility, generation: i64, driver: &str) -> SandboxAuthorizer {
        let users: Arc<dyn CommitIdentity> = Arc::new(users_regular());
        let mut task = task_fixture(Some("owner"));
        task.visibility = visibility;
        SandboxAuthorizer::new(
            callers(
                Some("secret".into()),
                jwt::StaticTokenGenerations::one("task-1", generation, &uid(driver).to_string()),
            ),
            Some(tasks_returning(Some(task))),
            Some(users),
        )
    }

    /// Callers whose Sandbox rows are never read: the authorizer asks them
    /// only for claims, generations and drivers.
    fn callers(
        keys: Option<moatless_core::token_keys::TokenKeys>,
        generations: jwt::StaticTokenGenerations,
    ) -> Arc<SandboxCallers> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        Arc::new(SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(generations),
            keys,
        ))
    }

    fn sandbox_bound(user_id: &str, generation: i64) -> VerifiedToken {
        let mut claims = claims_for(user_id);
        claims.sandbox_id = Some("task-1".to_string());
        claims.generation = generation;
        VerifiedToken::SandboxBound {
            claims,
            sandbox_id: "task-1".to_string(),
        }
    }

    #[tokio::test]
    async fn a_token_from_an_older_generation_is_refused() {
        let authorizer = owner_task_at_generation(2);

        let err = authorizer
            .resolve_grant(sandbox_bound("owner", 1), "task-1")
            .await
            .expect_err("a superseded token must be refused");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        let grant = authorizer
            .resolve_grant(sandbox_bound("owner", 2), "task-1")
            .await
            .expect("a current token is granted");
        assert_eq!(grant.token_generation, 2);
    }

    /// `GetCredentials` for `owner`'s closed `task-1`, whose Sandbox has
    /// `live_members`.
    async fn renew_closed(live_members: &[(&str, &str)]) -> Result<TaskGrant, Status> {
        let mut task = task_fixture(Some("owner"));
        task.status = TaskStatus::Closed;
        let owner = uid("owner").to_string();
        let authorizer = SandboxAuthorizer::new(
            callers(
                Some("secret".into()),
                jwt::StaticTokenGenerations::one("task-1", 0, &owner),
            ),
            Some(
                moatless_tasks::task::test_support::ScriptedTasks::new()
                    .holding(Some(task))
                    .live_members(live_members)
                    .commands()
                    .0,
            ),
            Some(Arc::new(users_regular())),
        );
        let token =
            jwt::generate_user_auth_token(&owner, "owner", "task-1", 0, &"secret".into(), 600)
                .unwrap();
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        authorizer.authorize_bootstrap(&request, "task-1").await
    }

    #[tokio::test]
    async fn a_closed_task_renews_only_for_a_live_member_of_its_sandbox() {
        let refused = renew_closed(&[]).await.expect_err("closed");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied);
        assert!(renew_closed(&[("member", "task-1")]).await.is_ok());
    }

    /// Over the row a completed stop leaves, which `token_generation`'s own db
    /// tests in `moatless-sandbox-control` prove the stop writes.
    #[cfg(feature = "db-tests")]
    #[sqlx::test]
    async fn a_stopped_tasks_token_fails_rest_and_get_credentials(pool: sqlx::PgPool) {
        use moatless_core::http_auth::UserTokenVerifier;

        let owner = uid("owner").to_string();
        sqlx::query(
            "INSERT INTO sandboxes (sandbox_id, workspace_id, owner_user_id,
                 run_as_user_id, agent_profile, token_generation, previous_tokens_until)
             VALUES ('task-1', 'ws-x', $1, $1, 'claude-code', 1, NOW() + interval '1 minute')",
        )
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        let callers = || {
            // A graph per check, so none answers from a cached generation.
            let graph = moatless_sandbox_control::compose::sandbox_graph(pool.clone());
            Arc::new(SandboxCallers::new(
                graph.sandbox_ingress(),
                graph.token_generations(),
                Some("secret".into()),
            ))
        };
        let token =
            jwt::generate_user_auth_token(&owner, "owner", "task-1", 0, &"secret".into(), 600)
                .unwrap();
        let get_credentials = async |callers: Arc<SandboxCallers>| {
            let authorizer = SandboxAuthorizer::new(
                callers,
                Some(tasks_returning(Some(task_fixture(Some("owner"))))),
                Some(Arc::new(users_regular())),
            );
            let mut request = Request::new(());
            request
                .metadata_mut()
                .insert("authorization", format!("Bearer {token}").parse().unwrap());
            authorizer.authorize_bootstrap(&request, "task-1").await
        };

        assert!(callers().verify_user_token(&token).await.is_ok());
        assert!(get_credentials(callers()).await.is_ok());

        sqlx::query("UPDATE sandboxes SET previous_tokens_until = NOW() - interval '1 second'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(callers().verify_user_token(&token).await.is_err());
        let refused = get_credentials(callers()).await.expect_err("stopped");
        assert_eq!(refused.code(), tonic::Code::Unauthenticated);
    }

    /// The done-when of drivers: once `visitor` drives `owner`'s public task,
    /// the owner's token at the same generation no longer reaches the pod.
    #[tokio::test]
    async fn only_the_driver_of_a_public_task_is_granted() {
        let authorizer = task_driven_by(Visibility::Public, 3, "visitor");

        let grant = authorizer
            .resolve_grant(sandbox_bound("visitor", 3), "task-1")
            .await
            .expect("the driver is granted");
        assert_eq!(grant.ctx.user_id, uid("visitor").to_string());

        for other in ["owner", "stranger"] {
            let err = authorizer
                .resolve_grant(sandbox_bound(other, 3), "task-1")
                .await
                .expect_err("anyone but the driver is refused");
            assert_eq!(err.code(), tonic::Code::Unauthenticated);
        }
    }
}
