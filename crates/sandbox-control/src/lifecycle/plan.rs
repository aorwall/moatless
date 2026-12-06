//! Lifecycle-owned workspace-to-runtime plan knowledge.
//!
//! Repository seams stay behind the lifecycle module. Runtime adapters receive
//! this bundled dependency and ask it for a fresh provision request.

use std::sync::Arc;

use crate::auto_provision::{
    build_provision_request, build_repo_config_from_workspace, minimal_repo_config,
};
use crate::sizing::{ResizeView, ResourceOverride, SandboxSizing};
use moatless_core::sandbox_profiles::SandboxProfiles;
use moatless_ports::identity::CommitIdentity;
use moatless_sandbox_runtime::provisioning::ProvisionRequest;
use moatless_workspace_ports::WorkspaceResolver;

use super::dao::LifecycleDao;
use super::orchestrator::TaskIntent;
use moatless_sandbox_runtime::runtime::RuntimeError;
use moatless_sandbox_runtime::runtime::map_sandbox_error;

/// The three seams a fresh runtime plan is assembled from.
///
/// `sandboxes` is the sole source of a pod's shape, `workspaces` supplies run
/// configuration and repository placements, and `users` resolves the
/// platform-admin flag every plan is gated on, and `profiles` maps the
/// sandbox's granted or role-default profile to its identity.
#[derive(Clone)]
pub struct ProvisionDeps {
    sandboxes: Arc<dyn LifecycleDao>,
    workspaces: Arc<dyn WorkspaceResolver>,
    users: Arc<dyn CommitIdentity>,
    profiles: Arc<SandboxProfiles>,
    sizing: Arc<SandboxSizing>,
}

impl ProvisionDeps {
    pub(crate) fn new(
        sandboxes: Arc<dyn LifecycleDao>,
        workspaces: Arc<dyn WorkspaceResolver>,
        users: Arc<dyn CommitIdentity>,
        profiles: SandboxProfiles,
        sizing: SandboxSizing,
    ) -> Self {
        Self {
            sandboxes,
            workspaces,
            users,
            profiles: Arc::new(profiles),
            sizing: Arc::new(sizing),
        }
    }

    pub async fn build_request(&self, sandbox_id: &str) -> Result<ProvisionRequest, RuntimeError> {
        build_provision_request(
            self.sandboxes.as_ref(),
            self.workspaces.as_ref(),
            self.users.as_ref(),
            &self.profiles,
            &self.sizing,
            sandbox_id,
        )
        .await
        .map_err(map_sandbox_error)
    }

    /// The Sandbox's size inputs: its Workspace's run config, its stored
    /// override, its ceiling and whether a PVC backs it.
    pub async fn resize_view(&self, sandbox_id: &str) -> Result<ResizeView, RuntimeError> {
        let shape = self
            .sandboxes
            .sandbox_shape(sandbox_id)
            .await
            .map_err(|e| RuntimeError::Infrastructure(format!("read sandbox shape: {e}")))?
            .ok_or_else(|| RuntimeError::Rejected(format!("sandbox {sandbox_id} not found")))?;
        let workspace = self
            .workspaces
            .resolve(&shape.workspace_id)
            .await
            .map_err(|e| RuntimeError::Infrastructure(format!("read workspace run config: {e}")))?;
        let base = workspace.as_ref().map_or_else(
            || minimal_repo_config(&shape.workspace_id),
            build_repo_config_from_workspace,
        );
        Ok(ResizeView::new(
            self.sizing.clone(),
            base,
            shape.resource_override.map(|o| o.0),
        ))
    }

    /// Store the override every later plan applies. See
    /// [`LifecycleDao::set_resource_override`].
    pub async fn set_resource_override(
        &self,
        sandbox_id: &str,
        resource_override: Option<&ResourceOverride>,
    ) -> Result<(), RuntimeError> {
        self.sandboxes
            .set_resource_override(sandbox_id, resource_override)
            .await
            .map_err(|e| RuntimeError::Infrastructure(format!("record resource override: {e}")))
    }

    /// Record the service account `sandbox_id`'s pod is about to be built
    /// with. See [`LifecycleDao::record_service_account`].
    pub async fn record_service_account(
        &self,
        sandbox_id: &str,
        account: Option<&str>,
    ) -> Result<(), RuntimeError> {
        self.sandboxes
            .record_service_account(sandbox_id, account)
            .await
            .map_err(|e| {
                RuntimeError::Infrastructure(format!("record sandbox service account: {e}"))
            })
    }

    pub async fn sandbox_id_for_task(&self, task_id: &str) -> Result<String, RuntimeError> {
        Ok(self.intent(task_id).await?.sandbox_id)
    }

    pub async fn expected_sandbox_image(
        &self,
        task_id: &str,
        default_image: &str,
    ) -> Result<String, RuntimeError> {
        let workspace_id = self.intent(task_id).await?.workspace_id;
        let image = self
            .workspaces
            .resolve(&workspace_id)
            .await
            .map_err(|e| RuntimeError::Infrastructure(format!("read workspace image config: {e}")))?
            .and_then(|workspace| workspace.docker_image)
            .filter(|image| !image.is_empty());
        Ok(image.unwrap_or_else(|| default_image.to_string()))
    }

    /// The Task's Sandbox membership. A Task with no row is `Rejected`: the
    /// caller named something that is not a member of anything.
    async fn intent(&self, task_id: &str) -> Result<TaskIntent, RuntimeError> {
        self.sandboxes
            .load(task_id)
            .await
            .map_err(|e| RuntimeError::Infrastructure(format!("read sandbox membership: {e}")))?
            .ok_or_else(|| RuntimeError::Rejected(format!("task {task_id} not found")))
    }
}

#[cfg(all(test, feature = "db-tests"))]
mod db_tests {
    use super::super::test_support::seed_task_with;
    use super::*;
    use moatless_sandbox_runtime::runtime::ErrorClass;
    use sqlx::PgPool;

    /// Assemble deps over a test pool through the crate's own composition root.
    fn deps_from_pool(pool: &PgPool) -> ProvisionDeps {
        let catalog = moatless_workspaces::compose::test_catalog(pool.clone());
        catalog.seed(
            moatless_workspaces::test_support::make_workspace_row("ws_repo-x", "user-1"),
            Vec::new(),
        );
        crate::compose::sandbox_graph(pool.clone()).provision_deps(
            moatless_workspaces::compose::workspace_resolver(pool.clone(), catalog),
            // The seeded task is user-scoped and owned by its creator, so the
            // control gate never reaches for the platform-admin flag.
            Arc::new(non_admin()),
            SandboxProfiles::default(),
            SandboxSizing::default(),
        )
    }

    /// A `CommitIdentity` that grants nobody platform admin.
    fn non_admin() -> moatless_ports::identity::MockCommitIdentity {
        let mut users = moatless_ports::identity::MockCommitIdentity::new();
        users.expect_is_platform_admin().returning(|_| Ok(false));
        users
    }

    #[sqlx::test]
    async fn bad_plan_is_permanent_rejected(pool: PgPool) {
        seed_task_with(&pool, "t1", "open", "running").await;
        let deps = deps_from_pool(&pool);
        moatless_workspaces::compose::test_catalog(pool.clone()).seed_repo(
            moatless_workspaces::test_support::make_workspace_repo_row(
                "wr-gone",
                "ws_repo-x",
                "repo-gone",
                true,
                0,
            ),
        );
        let error = deps
            .build_request("t1")
            .await
            .expect_err("a placement naming a missing repository is an unbuildable plan");
        assert!(matches!(error, RuntimeError::Rejected(_)), "got {error:?}");
        assert_eq!(error.class(), ErrorClass::Permanent);
    }

    #[sqlx::test]
    async fn a_workspace_placing_no_repository_plans_an_empty_checkout(pool: PgPool) {
        seed_task_with(&pool, "t1", "open", "running").await;
        let request = deps_from_pool(&pool)
            .build_request("t1")
            .await
            .expect("a workspace with no placements still provisions");
        assert!(request.plan.repos.is_empty());
        assert_eq!(request.plan.git_clone_url, "");
    }

    #[sqlx::test]
    async fn a_recorded_service_account_reads_back_on_the_shape(pool: PgPool) {
        seed_task_with(&pool, "t1", "open", "running").await;
        let deps = deps_from_pool(&pool);
        let account = || async {
            deps.sandboxes
                .sandbox_shape("t1")
                .await
                .expect("read the shape")
                .expect("the seeded sandbox has a row")
                .service_account
        };
        assert_eq!(account().await, None);
        deps.record_service_account("t1", Some("moatless-ops"))
            .await
            .expect("record the account");
        assert_eq!(account().await.as_deref(), Some("moatless-ops"));
        deps.record_service_account("t1", None)
            .await
            .expect("clear the account");
        assert_eq!(account().await, None);
    }
}
