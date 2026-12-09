//! The sandbox a presented task token speaks for.
//!
//! The one place a task token is verified, which `token-owner` in
//! `tooling/arch-rules` holds.

use moatless_core::token_keys::TokenKeys;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_core::http_auth::{TokenVerifyError, UserTokenVerifier, VerifiedUserToken};
use moatless_core::sandbox_jwt::{
    GenerationError, TokenGenerations, UserTokenClaims, check_generation,
    verify_bootstrap_or_user_token, verify_user_auth_token,
};
use moatless_types::attribution::Attribution;
use moatless_types::store::StoreError;
use tracing::warn;

use crate::sandbox::lifecycle::SandboxIngress;

/// The sandbox a verified task token was minted for, and the identities a
/// credential for it resolves against.
#[derive(Debug, Clone)]
pub struct SandboxScope {
    pub sandbox: String,
    /// The token's own `userId`, the Sandbox's driver when it was minted.
    pub token_user: String,
    /// The Sandbox's driver, else its owner, which a run-as identity
    /// overrides.
    pub user: String,
    pub workspace: String,
    /// The run-as identity the Sandbox row pins, ahead of the Workspace's.
    pub run_as: Option<String>,
    /// The service account the Sandbox row records for its pod, which a
    /// service-proxy rule's `serviceAccounts` matches. `None` for the default.
    pub service_account: Option<String>,
    /// Who a write from the Sandbox credits.
    pub attribution: Attribution,
    /// The Task a write from the Sandbox is recorded for: the token's
    /// `taskId`, else the founding Task, whose id the Sandbox takes, even when
    /// a Member Task made the write.
    pub task: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallerError {
    /// Every rejection of the caller's own task token.
    #[error("{0}")]
    Unauthorized(String),
    /// The token verified, but its Sandbox row is gone.
    #[error("The task token names a sandbox that no longer exists")]
    SandboxGone,
    /// A store failed; the caller's request may succeed later.
    #[error("{0}")]
    Upstream(String),
}

/// Verifies task tokens for every way a pod reaches the backend: REST, each
/// proxy and sandbox gRPC.
pub struct SandboxCallers {
    sandboxes: Arc<SandboxIngress>,
    token_generations: Arc<dyn TokenGenerations>,
    /// `None` in a deployment that mints no task tokens, which refuses every
    /// proxied request rather than admitting an unverifiable one.
    task_token_keys: Option<TokenKeys>,
}

impl SandboxCallers {
    pub(crate) fn new(
        sandboxes: Arc<SandboxIngress>,
        token_generations: Arc<dyn TokenGenerations>,
        task_token_keys: Option<TokenKeys>,
    ) -> Self {
        Self {
            sandboxes,
            token_generations,
            task_token_keys,
        }
    }

    /// Verify `task_token`, at its Sandbox's current generation, and read the
    /// Sandbox it was minted for.
    pub async fn authenticate(
        &self,
        task_token: Option<&str>,
    ) -> Result<SandboxScope, CallerError> {
        let task_token = task_token
            .ok_or_else(|| CallerError::Unauthorized("No task token was presented".to_string()))?;
        let (claims, sandbox_id) = self.current(task_token).await?;
        self.scope(sandbox_id, Some(claims.user_id), claims.task_id)
            .await
    }

    /// The claims of a signed, unexpired task token, before any Sandbox read.
    /// `bootstrap` also admits the short-lived token only `GetCredentials`
    /// takes.
    pub(crate) fn claims(
        &self,
        task_token: &str,
        bootstrap: bool,
    ) -> Result<UserTokenClaims, CallerError> {
        let keys = self.task_token_keys.as_ref().ok_or_else(|| {
            CallerError::Unauthorized(
                "This deployment verifies no task tokens, so it proxies no sandbox traffic"
                    .to_string(),
            )
        })?;
        let verify = if bootstrap {
            verify_bootstrap_or_user_token
        } else {
            verify_user_auth_token
        };
        verify(task_token, keys)
            .map_err(|e| CallerError::Unauthorized(format!("Invalid task token: {e}")))
    }

    /// Refuse `generation` unless it is `sandbox_id`'s current one.
    pub(crate) async fn require_current(
        &self,
        sandbox_id: &str,
        generation: i64,
    ) -> Result<(), GenerationError> {
        check_generation(self.token_generations.as_ref(), sandbox_id, generation).await
    }

    /// The user `sandbox_id`'s current tokens are minted for: its driver, else
    /// its owner.
    pub(crate) async fn driver(&self, sandbox_id: &str) -> Result<Option<String>, StoreError> {
        self.token_generations.token_user(sandbox_id).await
    }

    /// A task token's claims, and the Sandbox it names at its current
    /// generation.
    async fn current(&self, task_token: &str) -> Result<(UserTokenClaims, String), CallerError> {
        let claims = self.claims(task_token, false)?;
        // `generate_user_auth_token` binds the token to a Sandbox, not to a
        // Task: a shared Sandbox runs several Member tasks off one pod.
        let sandbox_id = claims.sandbox_id.clone().ok_or_else(|| {
            CallerError::Unauthorized("The task token names no sandbox".to_string())
        })?;
        self.require_current(&sandbox_id, claims.generation)
            .await
            .map_err(|e| match e {
                GenerationError::Stale { .. } | GenerationError::NoSandbox => {
                    CallerError::Unauthorized(e.to_string())
                }
                GenerationError::Lookup(_) => CallerError::Upstream(e.to_string()),
            })?;
        Ok((claims, sandbox_id))
    }

    /// The Sandbox `task_token` was minted for, at its current generation.
    pub(crate) async fn sandbox_of(&self, task_token: &str) -> Result<String, CallerError> {
        Ok(self.current(task_token).await?.1)
    }

    /// Read the Sandbox `sandbox_id` names, for a caller identified by its pod
    /// rather than a task token: an egress zone's gateway.
    pub async fn sandbox(&self, sandbox_id: &str) -> Result<SandboxScope, CallerError> {
        self.scope(sandbox_id.to_string(), None, None).await
    }

    /// `token_user` is the presented token's user; without a token the
    /// Sandbox's acting user stands in, and a Sandbox with none is refused.
    async fn scope(
        &self,
        sandbox_id: String,
        token_user: Option<String>,
        task_id: Option<String>,
    ) -> Result<SandboxScope, CallerError> {
        let workspace_id = self
            .sandboxes
            .workspace_id(&sandbox_id)
            .await
            .map_err(|e| {
                warn!(error = %e, sandbox_id, "Failed to read the sandbox for a proxied request");
                CallerError::Upstream("Failed to read the sandbox".to_string())
            })?
            .ok_or(CallerError::SandboxGone)?;
        // Fails closed rather than degrading to the token's user: that is the
        // driver only while the read agrees.
        let identity = self
            .sandboxes
            .identity(&sandbox_id)
            .await
            .map_err(|e| {
                warn!(error = %e, sandbox_id, "Failed to read the sandbox identity");
                CallerError::Upstream("Failed to read the sandbox".to_string())
            })?
            .unwrap_or_default();
        let token_user = token_user
            .or_else(|| identity.acting_user_id.clone())
            .ok_or_else(|| CallerError::Unauthorized("The sandbox acts for no user".to_string()))?;
        Ok(SandboxScope {
            attribution: identity.attribution(),
            user: identity
                .acting_user_id
                .unwrap_or_else(|| token_user.clone()),
            token_user,
            task: recorded_task(task_id, &sandbox_id),
            sandbox: sandbox_id,
            workspace: workspace_id,
            run_as: identity.pinned_run_as,
            service_account: identity.service_account,
        })
    }
}

/// The REST middleware's `X-User-Token`, verified without a Sandbox read.
#[async_trait]
impl UserTokenVerifier for SandboxCallers {
    async fn verify_user_token(&self, token: &str) -> Result<VerifiedUserToken, TokenVerifyError> {
        if self.task_token_keys.is_none() {
            return Err(TokenVerifyError::NotConfigured);
        }
        let (claims, sandbox_id) = self
            .current(token)
            .await
            .map_err(|e| TokenVerifyError::Invalid(e.to_string()))?;
        Ok(VerifiedUserToken {
            user_id: claims.user_id,
            login: claims.login,
            sandbox_id,
        })
    }
}

/// [`SandboxScope::task`] for a token naming `task_id` and `sandbox_id`.
///
/// `generate_user_auth_token` mints no `taskId`: without the fallback neither
/// proxy records what a Task made, and every push and comment it makes is
/// delivered back to it as someone else's.
fn recorded_task(task_id: Option<String>, sandbox_id: &str) -> Option<String> {
    task_id.or_else(|| Some(sandbox_id.to_string()))
}

#[cfg(test)]
mod tests {
    use moatless_core::sandbox_jwt::{StaticTokenGenerations, generate_user_auth_token};

    use super::*;

    const TTL: u64 = 600;

    /// Callers over `task-1` at `generation`, whose Sandbox row is never read.
    fn callers(keys: Option<TokenKeys>, generation: i64) -> SandboxCallers {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        SandboxCallers::new(
            moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
            Arc::new(StaticTokenGenerations::one(
                "task-1", generation, "user-456",
            )),
            keys,
        )
    }

    fn token(generation: i64) -> String {
        generate_user_auth_token(
            "user-456",
            "john",
            "task-1",
            generation,
            &"secret".into(),
            TTL,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn the_user_token_port_maps_outcomes_to_the_extractor_error() {
        assert!(matches!(
            callers(None, 0).verify_user_token("anything").await,
            Err(TokenVerifyError::NotConfigured)
        ));

        let callers = callers(Some("secret".into()), 0);
        let verified = callers.verify_user_token(&token(0)).await.unwrap();
        assert_eq!(verified.user_id, "user-456");
        assert_eq!(verified.login, "john");
        assert_eq!(verified.sandbox_id, "task-1");
        assert!(matches!(
            callers.verify_user_token("not-a-jwt").await,
            Err(TokenVerifyError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn the_user_token_port_refuses_an_older_generation() {
        let callers = callers(Some("secret".into()), 2);
        assert!(matches!(
            callers.verify_user_token(&token(1)).await,
            Err(TokenVerifyError::Invalid(_))
        ));
        assert!(callers.verify_user_token(&token(2)).await.is_ok());
    }

    #[test]
    fn a_minted_task_token_records_writes_for_the_founding_task() {
        let token =
            generate_user_auth_token("user-1", "user", "task-1", 0, &"secret".into(), 600).unwrap();
        let claims = verify_user_auth_token(&token, &"secret".into()).unwrap();
        let sandbox_id = claims.sandbox_id.unwrap();
        assert_eq!(
            recorded_task(claims.task_id, &sandbox_id).as_deref(),
            Some("task-1")
        );
        assert_eq!(
            recorded_task(Some("member-1".into()), &sandbox_id).as_deref(),
            Some("member-1")
        );
    }
}
