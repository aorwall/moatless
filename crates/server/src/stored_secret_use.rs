//! The user and global secrets a Task's sandbox reads by name through
//! `moat secret run`, the one way either reaches a sandbox.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::http::StatusCode;
use moatless_access::{Operation, SecretScope};
use moatless_core::decision_log::Decision;
use moatless_core::http_auth::SandboxAccessReader;
use moatless_core::sandbox_profiles::SandboxProfiles;
use moatless_ports::identity::SecretResolver;
use moatless_sandbox_control::secrets::{is_withheld_from_sandbox, resolve_task_actor};
use moatless_types::access_control::Scope;
use moatless_types::workspace::WorkspaceId;
use moatless_workspace_ports::WorkspaceResolver;
use tracing::warn;

use crate::proxy::caller::SandboxScope;
use crate::sandbox::grpc_server::credentials::route_secret_keys;
use crate::task_secret_use::Refusal;

/// Reads stored secrets for the identity a Sandbox acts as.
pub struct StoredSecretAccess {
    secrets: Arc<dyn SecretResolver>,
    workspaces: Arc<dyn WorkspaceResolver>,
    profiles: SandboxProfiles,
    /// `None` with no sealed profile or access policy, so nothing is logged.
    accesses: Option<Arc<dyn SandboxAccessReader>>,
}

impl StoredSecretAccess {
    pub(crate) fn new(
        secrets: Arc<dyn SecretResolver>,
        workspaces: Arc<dyn WorkspaceResolver>,
        profiles: SandboxProfiles,
        accesses: Option<Arc<dyn SandboxAccessReader>>,
    ) -> Self {
        Self {
            secrets,
            workspaces,
            profiles,
            accesses,
        }
    }

    /// The value of each of `keys`, a user's secret before a global one, for
    /// the identity `sandbox` acts as. All or none: a refusal names every key
    /// it is about.
    pub(crate) async fn read(
        &self,
        sandbox: &SandboxScope,
        keys: &[String],
    ) -> Result<BTreeMap<String, String>, Refusal> {
        if keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.refuse_withheld(sandbox, keys).await?;
        let actor = resolve_task_actor(
            Some(&self.workspaces),
            Some(&sandbox.workspace),
            sandbox.run_as.as_deref(),
            &sandbox.user,
        )
        .await;
        let mut values = BTreeMap::new();
        let mut missing = Vec::new();
        for key in keys {
            match self.secrets.plaintext_one(actor.user_id(), key).await {
                Ok(Some(value)) => {
                    values.insert(key.clone(), value);
                }
                Ok(None) => missing.push(key.as_str()),
                Err(error) => {
                    warn!(%error, key, "Failed to read a stored secret");
                    return Err(unavailable("Failed to read the stored secrets"));
                }
            }
        }
        if !missing.is_empty() {
            return Err(not_found(&missing));
        }
        self.log_left_out_scopes(sandbox, actor.user_id(), &values)
            .await;
        Ok(values)
    }

    /// Refuses what no sandbox may hold: any stored secret in a sealed zone,
    /// the name of a route secret, whose stored value would reach the gateway
    /// past the route's rules, and an [`is_withheld_from_sandbox`] name.
    async fn refuse_withheld(
        &self,
        sandbox: &SandboxScope,
        keys: &[String],
    ) -> Result<(), Refusal> {
        let profile = self
            .workspaces
            .resolve(&WorkspaceId::new(&sandbox.workspace))
            .await
            .map_err(|error| {
                warn!(%error, workspace_id = %sandbox.workspace, "Failed to read the workspace's granted profile");
                unavailable("Failed to read the workspace's profile")
            })?
            .and_then(|workspace| workspace.profile);
        // A role default is never sealed, so the grant alone decides.
        let sealed = profile
            .as_deref()
            .and_then(|name| self.profiles.zone(name))
            .is_some_and(|zone| zone.sealed);
        if sealed {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "No task secret {} on this task, and a sealed zone reads no user or global \
                     secret; ask for it with `moat secret request`",
                    keys.join(", ")
                ),
            ));
        }
        let routed = route_secret_keys(&self.profiles, profile.as_deref());
        let named = |refused: &dyn Fn(&str) -> bool| {
            let names: Vec<&str> = keys
                .iter()
                .map(String::as_str)
                .filter(|key| refused(key))
                .collect();
            (!names.is_empty()).then(|| names.join(", "))
        };
        if let Some(names) = named(&|key| routed.contains_key(key)) {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "{names} is a route secret: its placeholder is already in the environment, \
                     and the gateway puts the value in its place"
                ),
            ));
        }
        if let Some(names) = named(&is_withheld_from_sandbox) {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "{names} never reaches a sandbox from the stored secrets: the backend holds \
                     it for its own proxies, or it controls how a process starts"
                ),
            ));
        }
        Ok(())
    }

    /// Writes a `Secrets` decision line for each scope the Task's `secrets`
    /// lever leaves out that answered a key in `values`, naming those keys as
    /// its place. Log-only, like the lockdown: the values still go out.
    async fn log_left_out_scopes(
        &self,
        sandbox: &SandboxScope,
        user_id: &str,
        values: &BTreeMap<String, String>,
    ) {
        let Some(accesses) = &self.accesses else {
            return;
        };
        let access = match accesses.access(&sandbox.sandbox).await {
            Ok(access) => access,
            Err(error) => {
                warn!(%error, sandbox_id = %sandbox.sandbox, "Could not read the sandbox's Task access");
                return;
            }
        };
        if access.secret_scopes().len() == SecretScope::ALL.len() {
            return;
        }
        let origins = match self.secrets.origins(user_id).await {
            Ok(origins) => origins,
            Err(error) => {
                warn!(%error, sandbox_id = %sandbox.sandbox, "Could not read which scopes answer the task's secrets");
                return;
            }
        };
        for (scope, keys) in left_out_scopes(&access, &origins, values) {
            let operation = Operation::Secret(scope);
            Decision {
                gate: "rest",
                sandbox_id: &sandbox.sandbox,
                task_id: sandbox.task.as_deref(),
                access: &access,
                operation,
            }
            .record_at(
                &keys.join(","),
                &moatless_access::decide(&access, operation),
                false,
            );
        }
    }
}

/// The keys in `values` that each scope `access` leaves out answers, by
/// `origins`; a scope that answers none is absent.
fn left_out_scopes<'a>(
    access: &moatless_access::TaskAccess,
    origins: &HashMap<String, Scope>,
    values: &'a BTreeMap<String, String>,
) -> Vec<(SecretScope, Vec<&'a str>)> {
    let granted = access.secret_scopes();
    [
        (SecretScope::User, Scope::User),
        (SecretScope::Team, Scope::Global),
    ]
    .into_iter()
    .filter(|(scope, _)| !granted.contains(scope))
    .filter_map(|(scope, stored)| {
        let keys: Vec<&str> = values
            .keys()
            .filter(|key| origins.get(key.as_str()) == Some(&stored))
            .map(String::as_str)
            .collect();
        (!keys.is_empty()).then_some((scope, keys))
    })
    .collect()
}

fn unavailable(message: &str) -> Refusal {
    (StatusCode::SERVICE_UNAVAILABLE, message.to_string())
}

/// The 404 for keys that are neither on the Task nor stored.
fn not_found(missing: &[&str]) -> Refusal {
    (
        StatusCode::NOT_FOUND,
        format!(
            "No task, user or global secret {}; ask for it with `moat secret request`",
            missing.join(", ")
        ),
    )
}

#[cfg(test)]
mod tests {
    use moatless_ports::identity::MockSecretResolver;
    use moatless_types::attribution::Attribution;
    use moatless_types::store::StoreError;
    use moatless_workspace_ports::{MockWorkspaceResolver, ResolvedWorkspace};

    use super::*;

    const ZONES: &str = r#"{
        "sealed":{"serviceAccount":"o","zone":{"gateway":"gw","gatewayHost":"g","clusterIp":"172.20.0.50","sealed":true}},
        "team":{"serviceAccount":"t","zone":{"gateway":"gw","gatewayHost":"g","clusterIp":"172.20.0.51",
            "caConfigMap":"ca","hostAliases":["api.example.com"],
            "routeSecrets":[{"host":"api.example.com","key":"ROUTED","secretRef":{"name":"s","key":"k"}}]}}}"#;

    fn sandbox(run_as: Option<&str>) -> SandboxScope {
        SandboxScope {
            sandbox: "sandbox-a".to_string(),
            token_user: "driver".to_string(),
            user: "driver".to_string(),
            workspace: "ws-1".to_string(),
            run_as: run_as.map(str::to_string),
            attribution: Attribution::default(),
            task: Some("sandbox-a".to_string()),
        }
    }

    fn workspaces(profile: Option<&str>) -> Arc<dyn WorkspaceResolver> {
        let profile = profile.map(str::to_string);
        let mut workspaces = MockWorkspaceResolver::new();
        workspaces.expect_resolve().returning(move |id| {
            Ok(Some(ResolvedWorkspace {
                id: id.clone(),
                name: "ws".to_string(),
                docker_image: None,
                docker_access: None,
                system_prompt: None,
                setup_commands: None,
                env_vars: None,
                resources: None,
                language_servers: None,
                profile: profile.clone(),
                node_selector: None,
                run_as_user_id: None,
                deleted: false,
            }))
        });
        Arc::new(workspaces)
    }

    /// Answers every key but `ABSENT` with `<user>:<key>`.
    fn access(workspaces: Arc<dyn WorkspaceResolver>) -> StoredSecretAccess {
        let mut secrets = MockSecretResolver::new();
        secrets
            .expect_plaintext_one()
            .returning(|user, key| Ok((key != "ABSENT").then(|| format!("{user}:{key}"))));
        let profiles = SandboxProfiles::from_env(|key| match key {
            "SANDBOX_PROFILES" => Some(ZONES.to_string()),
            "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
            _ => None,
        })
        .unwrap();
        StoredSecretAccess::new(Arc::new(secrets), workspaces, profiles, None)
    }

    async fn read(
        profile: Option<&str>,
        run_as: Option<&str>,
        keys: &[&str],
    ) -> Result<BTreeMap<String, String>, Refusal> {
        let keys: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
        access(workspaces(profile))
            .read(&sandbox(run_as), &keys)
            .await
    }

    #[tokio::test]
    async fn a_stored_secret_is_read_as_the_identity_the_sandbox_acts_as() {
        let own = read(None, None, &["DB_PASSWORD"]).await.unwrap();
        assert_eq!(own["DB_PASSWORD"], "driver:DB_PASSWORD");
        let run_as = read(Some("team"), Some("bot"), &["DB_PASSWORD"])
            .await
            .unwrap();
        assert_eq!(run_as["DB_PASSWORD"], "bot:DB_PASSWORD");
    }

    #[tokio::test]
    async fn a_key_stored_nowhere_fails_the_whole_read_and_is_named() {
        let (status, message) = read(None, None, &["DB_PASSWORD", "ABSENT"])
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(message.contains("ABSENT"), "{message}");
        assert!(!message.contains("DB_PASSWORD"), "{message}");
    }

    #[tokio::test]
    async fn a_sealed_zone_reads_no_stored_secret() {
        let (status, _) = read(Some("sealed"), None, &["DB_PASSWORD"])
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_route_secrets_name_is_refused_only_in_its_zone() {
        let (status, message) = read(Some("team"), None, &["ROUTED"]).await.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(message.contains("placeholder"), "{message}");
        assert!(read(None, None, &["ROUTED"]).await.is_ok());
    }

    #[tokio::test]
    async fn a_name_no_sandbox_may_hold_is_refused() {
        for key in [
            "GITHUB_TOKEN",
            "GITLAB_TOKEN",
            "FORGEJO_TOKEN_GIT_2EACME_2EDEV",
            "ANTHROPIC_API_KEY",
            "TASK_TOKEN_SECRET",
            "BASH_ENV",
        ] {
            let (status, message) = read(None, None, &["DB_PASSWORD", key]).await.unwrap_err();
            assert_eq!(status, StatusCode::FORBIDDEN, "{key}");
            assert!(message.starts_with(key), "{message}");
        }
    }

    #[tokio::test]
    async fn an_unreadable_workspace_fails_rather_than_reading_secrets() {
        let mut failing = MockWorkspaceResolver::new();
        failing
            .expect_resolve()
            .returning(|_| Err(StoreError::new("down")));
        let (status, _) = access(Arc::new(failing))
            .read(&sandbox(None), &["DB_PASSWORD".to_string()])
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn a_left_out_scope_names_only_the_keys_it_answers() {
        let access = |scopes: serde_json::Value| {
            moatless_access::TaskAccess::from_stored(&serde_json::json!({
                "levers": {"secrets": scopes},
                "version": 1,
            }))
            .expect("a stored access")
        };
        let origins = HashMap::from([
            ("MINE".to_string(), Scope::User),
            ("SHARED".to_string(), Scope::Global),
            ("NOT_READ".to_string(), Scope::Global),
        ]);
        let values = BTreeMap::from([
            ("MINE".to_string(), "v".to_string()),
            ("SHARED".to_string(), "v".to_string()),
        ]);
        assert_eq!(
            left_out_scopes(&access(serde_json::json!(["task"])), &origins, &values),
            vec![
                (SecretScope::User, vec!["MINE"]),
                (SecretScope::Team, vec!["SHARED"]),
            ]
        );
        assert!(left_out_scopes(&access(serde_json::json!("any")), &origins, &values).is_empty());
    }
}
