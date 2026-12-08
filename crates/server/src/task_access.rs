//! Compiles each new Task's Task access from Helm's policies and what the
//! Task names: its Workspace, owner, run-as identity, Loop and parent.

use std::sync::Arc;

use async_trait::async_trait;
use moatless_access::{DECISION_LOG, Source, TaskAccess, Today, compile};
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
        parent_term(parent, self.accesses.stored(parent).await?)
    }
}

#[async_trait]
impl AccessCompiler for PolicyCompiler {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError> {
        let policies = self.policies();
        let workspace = self.workspaces.resolve(&subject.workspace_id).await?;
        let mut sources = vec![Source::policy("ceiling", policies.policies().ceiling())];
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

        if let Some(loop_id) = &subject.loop_id {
            let stored = self
                .loops
                .policy(loop_id)
                .await
                .map_err(|e| StoreError::with_source("read the Loop's policy", e))?;
            let named = loop_policy(loop_id, stored, self.policies().loop_default());
            if let Some((policy, named_by)) = named {
                self.policies()
                    .check_placed(&policy, &named_by)
                    .map_err(|reason| refuse(&named_by, reason))?;
                sources.push(self.resolve(&policy, &named_by)?);
            }
        }

        if let Some(parent) = &subject.parent_task_id {
            let access = self.parent(parent).await?;
            sources.push(Source::parent(format!("parent task {parent}"), &access));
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
        let today = current.profile().map(str::to_string);
        let access = compile(&sources, current, |name| profiles.facts(name))
            .map_err(|e| refuse(&format!("task {}", subject.task_id), e.to_string()))?;
        Ok(Compiled { access, today })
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

/// Compile and store the access of every Task created before access was
/// compiled, closed ones too. Idempotent, and one replica at a time runs it.
pub(crate) async fn backfill(compiler: PolicyCompiler) {
    match compiler.accesses.backfill(&compiler).await {
        Ok(Some(done)) if done.refused > 0 => tracing::warn!(
            stored = done.stored,
            refused = done.refused,
            "Compiled the Task access of tasks; refused ones keep their Workspace's profile"
        ),
        Ok(Some(done)) if done.stored > 0 => {
            tracing::info!(stored = done.stored, "Compiled the Task access of tasks");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "Task access backfill failed; it reruns at the next start");
        }
    }
}

/// The policy a Loop's Tasks meet and what names it: the LOOP.md's `stored`
/// one, else the deployment's `default`.
fn loop_policy(
    loop_id: &str,
    stored: Option<String>,
    default: Option<&str>,
) -> Option<(String, String)> {
    match (stored, default) {
        (Some(policy), _) => Some((policy, format!("loop {loop_id}"))),
        (None, Some(policy)) => Some((
            policy.to_string(),
            format!("accessPolicies.loopDefault for loop {loop_id}"),
        )),
        (None, None) => None,
    }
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

    #[test]
    fn a_loop_naming_no_policy_meets_the_deployments_default() {
        let named = |stored: Option<&str>, default| {
            loop_policy("l1", stored.map(str::to_string), default).map(|(policy, _)| policy)
        };
        assert_eq!(named(Some("ops"), Some("bots")).as_deref(), Some("ops"));
        assert_eq!(named(None, Some("bots")).as_deref(), Some("bots"));
        assert_eq!(named(None, None), None);
    }
}
