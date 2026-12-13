//! Compiles each new Task's Task access from Helm's policies and what the
//! Task names: its Workspace, owner, run-as identity, Loop and parent.

use moatless_types::workspace::WorkspaceId;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_access::{DECISION_LOG, Isolation, Source, TaskAccess, Today, compile};
use moatless_core::access_policies::AccessPolicies;
use moatless_core::config::Config;
use moatless_identity::ports::UserDirectory;
use moatless_loops::loops::operations::Loops;
use moatless_tasks::task::access::{
    AccessCompileError, AccessCompiler, AccessSubject, Compiled, Stored, TaskAccesses,
};
use moatless_types::store::StoreError;
use moatless_types::user::UserRole;
use moatless_workspace_ports::WorkspaceResolver;

/// The host's [`AccessCompiler`].
pub(crate) struct PolicyCompiler {
    config: Arc<Config>,
    workspaces: Arc<dyn WorkspaceResolver>,
    users: Arc<UserDirectory>,
    loops: Arc<Loops>,
    accesses: TaskAccesses,
}

impl PolicyCompiler {
    pub(crate) fn from_ports(ports: &crate::compose::Ports, config: Arc<Config>) -> Self {
        Self {
            config,
            workspaces: ports.workspace_resolver.clone(),
            users: ports.user_directory.clone(),
            loops: ports.loop_graph.loops(),
            accesses: ports.task_graph.task_accesses(),
        }
    }

    fn policies(&self) -> &AccessPolicies {
        &self.config.access_policies
    }

    fn resolve(&self, name: &str, named_by: &str) -> Result<Source, AccessCompileError> {
        let resolved = self
            .policies()
            .policies()
            .named(name, named_by)
            .map_err(|e| refuse(named_by, e.to_string()))?;
        Ok(Source::policy(format!("{named_by} `{name}`"), resolved))
    }

    /// The policy `user_id` meets and whether it is an active admin; see
    /// [`AccessPolicies::user_policy`] for an account with none, which refuses.
    async fn user(&self, user_id: &str) -> Result<(String, bool), AccessCompileError> {
        let declaration = self.users.declaration(user_id).await?;
        let admin = declaration.as_ref().is_some_and(|d| d.admin);
        let built_in = declaration.as_ref().is_some_and(|d| d.built_in);
        let bot = declaration.as_ref().is_some_and(|d| d.bot);
        let role = if admin {
            UserRole::Admin
        } else {
            UserRole::User
        };
        let entry = declaration.as_ref().and_then(|d| d.entry.as_ref());
        let policy = self
            .policies()
            .user_policy(entry, built_in, bot, role)
            .map_err(|reason| refuse(&format!("user {user_id}"), reason))?;
        Ok((policy, admin))
    }

    async fn parent(&self, parent: &str) -> Result<TaskAccess, AccessCompileError> {
        parent_term(parent, self.accesses.stored_compiling(parent, self).await?)
    }
}

#[async_trait]
impl AccessCompiler for PolicyCompiler {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError> {
        let policies = self.policies();
        let workspace = self
            .workspaces
            .resolve(&WorkspaceId::new(subject.workspace_id.as_str()))
            .await?;
        let mut sources = vec![Source::ceiling(policies.policies().ceiling())];
        let workspace_policy =
            policies.workspace_policy_of(&self.config.declared_workspaces, &subject.workspace_id);
        sources.push(self.resolve(
            &workspace_policy,
            &format!("workspace {}", subject.workspace_id),
        )?);

        // Mirrors the sandbox row's `COALESCE(task, Workspace, owner)`.
        let run_as = subject
            .run_as_user_id
            .clone()
            .or_else(|| workspace.as_ref().and_then(|w| w.run_as_user_id.clone()))
            .or_else(|| subject.owner_user_id.clone());
        let mut admins = true;
        let people = [("owner", &subject.owner_user_id), ("run-as", &run_as)];
        for (role, user_id) in people {
            let Some(user_id) = user_id else {
                admins = false;
                continue;
            };
            let (policy, admin) = self.user(user_id).await?;
            admins &= admin;
            sources.push(self.resolve(&policy, &format!("{role} {user_id}"))?);
        }

        // Today's rule, as `apply_profile` picks it: the Workspace's profile,
        // else the role default, `admin` only for a private non-Loop Task
        // whose people are all admins.
        let profiles = &self.config.sandbox.profiles;
        let admin = admins && subject.loop_id.is_none() && !subject.public;
        let workspace_profile = workspace.and_then(|w| w.profile);
        let role_default = profiles.role_defaults().for_role(admin);
        let current = match (&workspace_profile, role_default) {
            (Some(name), _) => Today::Workspace(name),
            (None, Some(name)) => Today::RoleDefault(name),
            (None, None) => Today::None,
        };

        if let Some(loop_id) = &subject.loop_id {
            let stored = self
                .loops
                .policy(loop_id)
                .await
                .map_err(|e| StoreError::with_source("read the Loop's policy", e))?;
            let family = policies.workspace_family(&workspace_policy, current.profile());
            if let Some(source) = loop_source(policies, loop_id, stored, family)? {
                sources.push(source);
            }
        }

        if let Some(parent) = &subject.parent_task_id {
            let access = self.parent(parent).await?;
            sources.push(Source::parent(format!("parent task {parent}"), &access));
        }

        let today = current.profile().map(str::to_string);
        let access = compile(&sources, current, |name| profiles.facts(name))
            .map_err(|e| refuse(&format!("task {}", subject.task_id), e.to_string()))?;
        Ok(Compiled { access, today })
    }

    fn config_hash(&self) -> &str {
        self.policies().config_hash()
    }
}

/// The access term of `parent`, whose `tasks.access` is `stored`. A parent
/// without one, or with one that does not read, refuses: a child never runs
/// wider than a parent whose access is unknown.
fn parent_term(parent: &str, stored: Stored) -> Result<TaskAccess, AccessCompileError> {
    let named_by = format!("parent task {parent}");
    match stored {
        Stored::Compiled(access) => Ok(*access),
        Stored::Uncompiled => Err(refuse(
            &named_by,
            "its access is not computed yet; the startup backfill fills it".into(),
        )),
        Stored::Unreadable(reason) => Err(refuse(
            &named_by,
            format!("its stored access does not read: {reason}"),
        )),
    }
}

/// A refusal of the Task's access, logged on the decision log: a source
/// `named_by` names does not resolve, so the Task is not created.
fn refuse(named_by: &str, reason: String) -> AccessCompileError {
    tracing::warn!(
        target: DECISION_LOG,
        verdict = "refused",
        named_by,
        %reason,
        "Task access refused"
    );
    AccessCompileError::Refused(format!("{named_by}: {reason}"))
}

/// Compile the access of every open Task again from today's config, and of
/// every Task with none. One replica at a time runs it, at each start: a
/// config change here is always a restart, so nothing detects one.
pub(crate) async fn backfill(compiler: PolicyCompiler) {
    match compiler.accesses.backfill(&compiler).await {
        Ok(Some(done)) if done.refused > 0 => tracing::warn!(
            stored = done.stored,
            changed = done.changed,
            cleared = done.cleared,
            refused = done.refused,
            "Compiled the Task access of tasks; refused open ones are cleared and read their Workspace's profile"
        ),
        Ok(Some(done)) => tracing::info!(
            stored = done.stored,
            changed = done.changed,
            "Compiled the Task access of tasks"
        ),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, "Task access backfill failed; it reruns at the next start");
        }
    }
}

/// The term a Loop's Task meets: the LOOP.md's `stored` policy, which must
/// pass [`AccessPolicies::check_loop_policy`], else
/// `accessPolicies.loopDefault` cut to `family`, the Workspace's, so the
/// decision log shows a single-family Loop policy.
fn loop_source(
    policies: &AccessPolicies,
    loop_id: &str,
    stored: Option<String>,
    family: Isolation,
) -> Result<Option<Source>, AccessCompileError> {
    if let Some(policy) = stored {
        let named_by = format!("loop {loop_id}");
        policies
            .check_loop_policy(&policy, &named_by)
            .map_err(|reason| refuse(&named_by, reason))?;
        let resolved = policies
            .policies()
            .named(&policy, &named_by)
            .map_err(|e| refuse(&named_by, e.to_string()))?;
        return Ok(Some(Source::policy(
            format!("{named_by} `{policy}`"),
            resolved,
        )));
    }
    let named_by = format!("accessPolicies.loopDefault for loop {loop_id}");
    let Some(resolved) = policies.loop_default_in(family, &named_by) else {
        return Ok(None);
    };
    let resolved = resolved.map_err(|reason| refuse(&named_by, reason))?;
    let name = policies.loop_default().unwrap_or_default();
    Ok(Some(Source::policy(
        format!("{named_by} `{name}`, {} profiles", family.as_str()),
        &resolved,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parent_without_a_readable_access_refuses_its_child() {
        for stored in [Stored::Uncompiled, Stored::Unreadable("version 2".into())] {
            let refused = parent_term("p1", stored);
            assert!(
                matches!(&refused, Err(AccessCompileError::Refused(m)) if m.starts_with("parent task p1")),
                "{refused:?}"
            );
        }
        let waiting = parent_term("p1", Stored::Uncompiled);
        assert!(
            matches!(&waiting, Err(AccessCompileError::Refused(m)) if m.contains("not computed yet")),
            "the 403 names the cause: {waiting:?}"
        );
        let open = TaskAccess::open();
        assert_eq!(
            parent_term("p1", Stored::Compiled(Box::new(open.clone()))).ok(),
            Some(open)
        );
    }

    /// `mixed` lists a Trusted and a Sealed profile; `ops` only the Trusted.
    fn policies(loop_default: Option<&str>) -> AccessPolicies {
        let zone = |sealed: bool, ip: &str| {
            serde_json::json!({"gateway": format!("g{ip}"), "gatewayHost": "gw.example.internal",
                "clusterIp": format!("10.0.0.{ip}"), "sealed": sealed})
        };
        let env = |key: &str| match key {
            "SANDBOX_PROFILES" => Some(
                serde_json::json!({
                    "nonprod": {"serviceAccount": "sa-nonprod", "zone": zone(false, "11")},
                    "prod": {"serviceAccount": "sa-prod", "zone": zone(true, "12")},
                })
                .to_string(),
            ),
            "K8S_BACKEND_SERVICE_IP" => Some("10.0.0.2".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("token".to_string()),
            _ => None,
        };
        let profiles =
            moatless_core::sandbox_profiles::SandboxProfiles::from_env(env).expect("profiles load");
        let mut access = serde_json::json!({"builtInAdmins": "ops", "policies": {
            "mixed": {"profiles": ["nonprod", "prod"]}, "ops": {"profiles": ["nonprod"]}}});
        if let Some(name) = loop_default {
            access["loopDefault"] = serde_json::json!(name);
        }
        AccessPolicies::load(
            Some(&access.to_string()),
            None,
            &[],
            &Default::default(),
            &profiles,
        )
        .expect("policies load")
    }

    #[test]
    fn a_loops_own_policy_wins_and_must_not_mix_while_the_default_is_cut() {
        let with_default = policies(Some("mixed"));
        let source = |policies: &AccessPolicies, stored: Option<&str>| {
            loop_source(
                policies,
                "l1",
                stored.map(str::to_string),
                Isolation::Trusted,
            )
        };
        let refused = source(&with_default, Some("mixed"));
        assert!(
            matches!(&refused, Err(AccessCompileError::Refused(m)) if m.starts_with("loop l1")),
            "a mixing LOOP.md policy is refused, not cut: {refused:?}"
        );
        let own = source(&with_default, Some("ops")).expect("compiles");
        assert_eq!(own.map(|s| s.label).as_deref(), Some("loop l1 `ops`"));
        let default = source(&with_default, None)
            .expect("compiles")
            .expect("the default applies");
        assert_eq!(
            default.label,
            "accessPolicies.loopDefault for loop l1 `mixed`, trusted profiles"
        );
        assert_eq!(
            default
                .levers
                .get(moatless_access::LeverKey::Profiles)
                .display(moatless_access::LeverKey::Profiles),
            "nonprod"
        );
        let none = source(&policies(None), None).expect("compiles");
        assert!(none.is_none());
    }

    #[test]
    fn a_loops_own_policy_is_never_a_generated_one_once_policies_are_declared() {
        let refused = loop_source(
            &policies(None),
            "l1",
            Some("compatibility:role:user".into()),
            Isolation::Trusted,
        );
        assert!(
            matches!(&refused, Err(AccessCompileError::Refused(m)) if m.contains("generated policy")),
            "{refused:?}"
        );
    }
}
