//! Helm's `accessPolicies` and `serviceAccounts`, read from
//! `ACCESS_POLICIES_JSON` and `SERVICE_ACCOUNTS_JSON`, beside the open
//! compatibility policies generated from today's `workspaces` entries and
//! role defaults.
//!
//! Declaring `accessPolicies` opts the deployment in: from then on every
//! `auth.users` entry names its policy. Until then each user takes its role's
//! compatibility policy, which restricts nothing.

use std::collections::BTreeMap;

use moatless_access::{
    COMPATIBILITY_PREFIX, Declared, Known, LeverKey, LeverRow, Names, Policies, PolicyBody,
    PolicyError, Value,
};
use moatless_types::user::{DeclaredUser, UserRole};
use moatless_workspace_types::config::WorkspaceConfig;
use serde::Deserialize;

use crate::declared_workspaces::DeclaredWorkspaces;
use crate::sandbox_profiles::SandboxProfiles;

/// `accessPolicies` as Helm writes it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
struct Declaration {
    ceiling: Option<PolicyBody>,
    #[serde(default)]
    policies: BTreeMap<String, PolicyBody>,
    /// The policy of the accounts the deployment seeds and `auth.users`
    /// never lists: the bootstrap admin and the `TEST_API_KEY` user.
    built_in_admins: Option<String>,
    /// The policy of a GitHub App bot whose `auth.users` entry names none, or
    /// that no entry lists; a bot entry's own `policy` wins.
    bots: Option<String>,
    /// The policy of a Loop whose LOOP.md names none.
    loop_default: Option<String>,
}

/// One `serviceAccounts` entry: the RBAC a zone calling the API server as it
/// holds. Declared and checked only; the chart still binds `kubernetes.access`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceAccount {
    #[serde(default)]
    pub cluster_rules: Vec<serde_json::Value>,
    #[serde(default)]
    pub namespace_rules: Vec<NamespaceRules>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

/// Rules a [`ServiceAccount`] holds in the namespaces it names.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamespaceRules {
    pub namespaces: Vec<String>,
    /// The pod security level those namespaces enforce; `restricted` is
    /// required once a rule creates pods.
    pub pod_security: Option<String>,
    #[serde(default)]
    pub rules: Vec<serde_json::Value>,
}

/// Every Access policy this deployment defines, and which one each declared
/// user and Workspace takes.
#[derive(Debug, Clone)]
pub struct AccessPolicies {
    policies: Policies,
    declared: bool,
    built_in_admins: Option<String>,
    bots: Option<String>,
    loop_default: Option<String>,
    service_accounts: BTreeMap<String, ServiceAccount>,
    config_hash: String,
}

/// Raise when `moatless_access::compile`, or how the host feeds it, changes
/// what one config compiles to: every stored Task access then recompiles.
const COMPILE_VERSION: u32 = 1;

/// The env vars a Task's access compiles from, besides the database.
const COMPILED_FROM: [&str; 6] = [
    "ACCESS_POLICIES_JSON",
    "SANDBOX_PROFILES",
    "SANDBOX_ROLE_DEFAULTS",
    "DECLARED_WORKSPACES_JSON",
    "WORKSPACE_DEFAULTS_JSON",
    "DECLARED_USERS_JSON",
];

/// A digest of [`COMPILED_FROM`]'s raw values as `env` reads them, and of
/// [`COMPILE_VERSION`]: see [`AccessPolicies::config_hash`].
pub fn config_hash(env: impl Fn(&str) -> Option<String>) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    hasher.update(COMPILE_VERSION.to_be_bytes());
    for key in COMPILED_FROM {
        hasher.update(key.as_bytes());
        match env(key) {
            Some(value) => {
                hasher.update([1]);
                hasher.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
                hasher.update(value.as_bytes());
            }
            None => hasher.update([0]),
        }
    }
    hasher.finalize()[..8]
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// A deployment that declares nothing: the role and default-Workspace
/// compatibility policies alone.
impl Default for AccessPolicies {
    fn default() -> Self {
        let compatibility = compatibility(&DeclaredWorkspaces::default());
        AccessPolicies {
            policies: Policies::new(Declared::default(), compatibility, Known::default())
                .unwrap_or_default(),
            declared: false,
            built_in_admins: None,
            bots: None,
            loop_default: None,
            service_accounts: BTreeMap::new(),
            config_hash: config_hash(|_| None),
        }
    }
}

/// The compatibility policy of the Workspace `ws_<key>`.
pub fn workspace_compatibility(key: &str) -> String {
    format!("{COMPATIBILITY_PREFIX}workspace:{key}")
}

/// The compatibility policy of every derived default Workspace.
pub const WORKSPACE_DEFAULT_COMPATIBILITY: &str = "compatibility:workspace-default";

/// The compatibility policy of a user of `role` in a deployment that
/// declares no `accessPolicies`.
pub fn role_compatibility(role: UserRole) -> String {
    let role = match role {
        UserRole::Admin => "admin",
        UserRole::User => "user",
    };
    format!("{COMPATIBILITY_PREFIX}role:{role}")
}

impl AccessPolicies {
    /// Read `accessPolicies` (`access`) and `serviceAccounts` (`accounts`),
    /// blank meaning unset, and check every reference to them.
    pub fn load(
        access: Option<&str>,
        accounts: Option<&str>,
        users: &[DeclaredUser],
        workspaces: &DeclaredWorkspaces,
        profiles: &SandboxProfiles,
    ) -> Result<AccessPolicies, String> {
        let declaration: Option<Declaration> = non_blank(access)
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| format!("ACCESS_POLICIES_JSON: {e}"))?;
        let service_accounts: BTreeMap<String, ServiceAccount> = non_blank(accounts)
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| format!("SERVICE_ACCOUNTS_JSON: {e}"))?
            .unwrap_or_default();
        check_service_accounts(&service_accounts, profiles)?;
        let declared = declaration.is_some();
        let declaration = declaration.unwrap_or_default();
        if declared && declaration.policies.is_empty() {
            return Err(
                "ACCESS_POLICIES_JSON: accessPolicies declares no policy, so no \
                        account could open a Task: declare at least one under `policies`"
                    .to_string(),
            );
        }
        let built_in_admins = declaration.built_in_admins.clone();
        let bots = declaration.bots.clone();
        let loop_default = declaration.loop_default.clone();
        let known = Known {
            profiles: profiles
                .iter()
                .map(|(name, p)| (name.to_string(), p.isolation()))
                .collect(),
        };
        let policies = Policies::new(
            Declared {
                ceiling: declaration.ceiling,
                policies: declaration.policies,
            },
            compatibility(workspaces),
            known,
        )
        .map_err(|e| format!("ACCESS_POLICIES_JSON: {e}"))?;
        let this = AccessPolicies {
            policies,
            declared,
            built_in_admins,
            bots,
            loop_default,
            service_accounts,
            config_hash: config_hash(|_| None),
        };
        this.check_users(users)?;
        this.check_workspaces(workspaces)?;
        // Deliberately not `check_placed`: a mixing default is cut to the
        // Workspace's family per Task, see `loop_default_in`.
        if let Some(name) = &this.loop_default {
            this.policies
                .named(name, "accessPolicies.loopDefault")
                .map_err(|e| format!("ACCESS_POLICIES_JSON: {e}"))?;
        }
        Ok(this)
    }

    fn check_users(&self, users: &[DeclaredUser]) -> Result<(), String> {
        let defaults = [
            (&self.built_in_admins, "accessPolicies.builtInAdmins"),
            (&self.bots, "accessPolicies.bots"),
        ];
        for (name, named_by) in defaults {
            if let Some(name) = name
                && self.account_policy(name).is_none()
            {
                return Err(format!(
                    "ACCESS_POLICIES_JSON: {}",
                    PolicyError::UnknownPolicy {
                        name: name.clone(),
                        named_by: named_by.to_string(),
                    }
                ));
            }
        }
        if self.declared && users.is_empty() && self.built_in_admins.is_none() {
            return Err(
                "ACCESS_POLICIES_JSON: accessPolicies is declared but neither \
                        auth.users nor accessPolicies.builtInAdmins names a policy, so no \
                        account could open a Task"
                    .to_string(),
            );
        }
        for user in users {
            let key = user.sign_in_key().unwrap_or_default();
            match &user.policy {
                Some(name) if self.account_policy(name).is_none() => {
                    return Err(format!(
                        "DECLARED_USERS_JSON: {}",
                        PolicyError::UnknownPolicy {
                            name: name.clone(),
                            named_by: format!("auth.users `{key}`"),
                        }
                    ));
                }
                None if self.declared && !(user.bot.is_some() && self.bots.is_some()) => {
                    return Err(format!(
                        "DECLARED_USERS_JSON: auth.users `{key}` names no policy, and every \
                         user needs one once accessPolicies is declared"
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn check_workspaces(&self, workspaces: &DeclaredWorkspaces) -> Result<(), String> {
        let named = workspaces
            .entries
            .iter()
            .map(|w| (format!("workspaces `{}`", w.key), &w.policy))
            .chain([("workspaceDefaults".to_string(), &workspaces.defaults.policy)]);
        for (label, policy) in named {
            if let Some(policy) = policy {
                self.check_placed(policy, &label)
                    .map_err(|e| format!("DECLARED_WORKSPACES_JSON: {e}"))?;
            }
        }
        Ok(())
    }

    /// Check that the policy `name`, which the Workspace or Loop `named_by`
    /// names, exists and does not mix Sealed and Trusted profiles
    /// ([`moatless_access::Policies::check_placed`]).
    pub fn check_placed(&self, name: &str, named_by: &str) -> Result<(), String> {
        self.policies
            .check_placed(name, named_by)
            .map_err(|e| e.to_string())
    }

    /// The policy every Task of a Loop whose LOOP.md names no `policy` meets:
    /// `accessPolicies.loopDefault`, else none. It may mix isolation; a Task
    /// meets it through [`Self::loop_default_in`].
    pub fn loop_default(&self) -> Option<&str> {
        self.loop_default.as_deref()
    }

    /// `accessPolicies.loopDefault`, which `named_by` applies, cut to the
    /// profiles of `family`: [`Self::workspace_family`] of the Task's
    /// Workspace. `None` when no default is declared.
    pub fn loop_default_in(
        &self,
        family: moatless_access::Isolation,
        named_by: &str,
    ) -> Option<Result<moatless_access::Resolved, String>> {
        let name = self.loop_default.as_deref()?;
        Some(
            self.policies
                .in_family(name, named_by, family)
                .map_err(|e| e.to_string()),
        )
    }

    /// The isolation family of a Task on a Workspace whose policy is
    /// `workspace_policy` and whose Sandbox would run on `profile`: the
    /// policy's, else the profile's, else Trusted, as an unprofiled pod is.
    pub fn workspace_family(
        &self,
        workspace_policy: &str,
        profile: Option<&str>,
    ) -> moatless_access::Isolation {
        self.policies
            .policy_isolation(workspace_policy)
            .or_else(|| profile.and_then(|p| self.policies.isolation(p)))
            .unwrap_or(moatless_access::Isolation::Trusted)
    }

    /// The isolation class of the policy `name`, as `explain` shows it.
    pub fn isolation(&self, name: &str) -> Option<moatless_access::Isolation> {
        self.policies.policy_isolation(name)
    }

    pub fn policies(&self) -> &Policies {
        &self.policies
    }

    /// True iff Helm declares `accessPolicies`.
    pub fn declared(&self) -> bool {
        self.declared
    }

    /// The [`config_hash`] of the env these policies were loaded beside; a
    /// stored Task access under another one is compiled again.
    pub fn config_hash(&self) -> &str {
        &self.config_hash
    }

    /// These policies, loaded from an env whose [`config_hash`] is `hash`.
    #[must_use]
    pub fn with_config_hash(mut self, hash: String) -> Self {
        self.config_hash = hash;
        self
    }

    /// Why a `LOOP.md`'s `policy` is unusable: an account rule, as on
    /// `auth.users`, then [`Self::check_placed`].
    pub fn check_loop_policy(&self, name: &str, named_by: &str) -> Result<(), String> {
        if self.declared && name.starts_with(COMPATIBILITY_PREFIX) {
            return Err(format!(
                "{named_by} names `{name}`, a generated policy only a deployment that \
                 declares no accessPolicies takes"
            ));
        }
        self.check_placed(name, named_by)
    }

    pub fn service_accounts(&self) -> &BTreeMap<String, ServiceAccount> {
        &self.service_accounts
    }

    /// The policy an account may name: once `accessPolicies` is declared, a
    /// declared one only, never a generated `compatibility:` one.
    fn account_policy(&self, name: &str) -> Option<&moatless_access::Resolved> {
        if self.declared && name.starts_with(COMPATIBILITY_PREFIX) {
            return None;
        }
        self.policies.get(name)
    }

    /// The policy an account's Tasks meet. `entry` is its `auth.users` entry,
    /// `built_in` whether the deployment seeds it and `bot` whether it is a
    /// GitHub App bot; `role` applies only while `accessPolicies` is
    /// undeclared. An account with no policy once it is declared is refused,
    /// never read as open.
    pub fn user_policy(
        &self,
        entry: Option<&DeclaredUser>,
        built_in: bool,
        bot: bool,
        role: UserRole,
    ) -> Result<String, String> {
        if let Some(name) = entry.and_then(|e| e.policy.as_ref()) {
            return Ok(name.clone());
        }
        if !self.declared {
            return Ok(role_compatibility(
                entry.map_or(role, DeclaredUser::effective_role),
            ));
        }
        if bot && let Some(name) = &self.bots {
            return Ok(name.clone());
        }
        match (&self.built_in_admins, entry) {
            (Some(name), None) if built_in => Ok(name.clone()),
            (_, Some(entry)) => Err(format!(
                "auth.users `{}` names no policy",
                entry.sign_in_key().unwrap_or_default()
            )),
            _ => Err("the account is not in auth.users, so it has no Access policy".to_string()),
        }
    }

    /// The policy a Task on the Workspace `entry` meets: the entry's own,
    /// else its compatibility policy.
    pub fn workspace_policy(&self, entry: &WorkspaceConfig, derived: bool) -> String {
        entry.policy.clone().unwrap_or_else(|| {
            if derived {
                WORKSPACE_DEFAULT_COMPATIBILITY.to_string()
            } else {
                workspace_compatibility(&entry.key)
            }
        })
    }

    /// The policy a Task on the Workspace `id` meets: its declared entry's,
    /// matched on `ws_<key>`, else the derived defaults' policy, which also
    /// binds a Workspace no entry declares.
    pub fn workspace_policy_of(&self, workspaces: &DeclaredWorkspaces, id: &str) -> String {
        let declared = workspaces
            .entries
            .iter()
            .find(|w| moatless_types::workspace::WorkspaceId::declared(&w.key).as_str() == id);
        match declared {
            Some(entry) => self.workspace_policy(entry, false),
            None => workspaces
                .defaults
                .policy
                .clone()
                .unwrap_or_else(|| WORKSPACE_DEFAULT_COMPATIBILITY.to_string()),
        }
    }

    /// Each lever of the policy `name` and where it came from; `None` for a
    /// name no policy has.
    pub fn explain(&self, name: &str) -> Option<Vec<LeverRow>> {
        self.policies.get(name).map(moatless_access::Resolved::rows)
    }
}

fn non_blank(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|r| !r.is_empty())
}

/// One open policy per `workspaces` entry, naming its profile if it has one,
/// one for the derived defaults, and one per role, which restrict nothing.
fn compatibility(workspaces: &DeclaredWorkspaces) -> BTreeMap<String, PolicyBody> {
    let profile = |p: &Option<String>| {
        p.iter()
            .map(|name| {
                let names = Names::Only([name.clone()].into());
                (LeverKey::Profiles, Value::Set(names))
            })
            .collect::<Vec<_>>()
    };
    workspaces
        .entries
        .iter()
        .map(|w| {
            (
                workspace_compatibility(&w.key),
                PolicyBody::of(profile(&w.profile)),
            )
        })
        .chain([
            (
                WORKSPACE_DEFAULT_COMPATIBILITY.to_string(),
                PolicyBody::default(),
            ),
            (role_compatibility(UserRole::Admin), PolicyBody::default()),
            (role_compatibility(UserRole::User), PolicyBody::default()),
        ])
        .collect()
}

fn check_service_accounts(
    accounts: &BTreeMap<String, ServiceAccount>,
    profiles: &SandboxProfiles,
) -> Result<(), String> {
    for (name, account) in accounts {
        if let Some(index) = account.cluster_rules.iter().position(creates_pods) {
            return Err(format!(
                "SERVICE_ACCOUNTS_JSON: {name}.clusterRules[{index}] creates pods in every \
                 namespace, where no podSecurity applies: grant it under namespaceRules"
            ));
        }
        for (index, scope) in account.namespace_rules.iter().enumerate() {
            let at = format!("SERVICE_ACCOUNTS_JSON: {name}.namespaceRules[{index}]");
            if scope.namespaces.iter().all(|n| n.trim().is_empty()) {
                return Err(format!("{at} names no namespace"));
            }
            if scope.rules.iter().any(creates_pods)
                && scope.pod_security.as_deref() != Some("restricted")
            {
                return Err(format!(
                    "{at} creates pods, so it needs podSecurity: restricted: a pod it creates \
                     could otherwise mount the node"
                ));
            }
        }
    }
    for (profile, p) in profiles.iter() {
        if let Some(account) = &p.kubernetes_service_account
            && !accounts.contains_key(account)
        {
            return Err(format!(
                "SANDBOX_PROFILES: {profile} names kubernetes.serviceAccount `{account}`, which \
                 serviceAccounts does not define"
            ));
        }
    }
    Ok(())
}

/// True iff the RBAC `rule` lets its holder create pods or anything that
/// makes them.
fn creates_pods(rule: &serde_json::Value) -> bool {
    let list = |key: &str| -> Vec<&str> {
        rule.get(key)
            .and_then(serde_json::Value::as_array)
            .map_or_default(|a| a.iter().filter_map(serde_json::Value::as_str).collect())
    };
    let makes_pods = [
        "*",
        "pods",
        "replicationcontrollers",
        "deployments",
        "replicasets",
        "statefulsets",
        "daemonsets",
        "jobs",
        "cronjobs",
    ];
    let writes = ["*", "create", "update", "patch"];
    list("resources").iter().any(|r| makes_pods.contains(r))
        && list("verbs").iter().any(|v| writes.contains(v))
}

#[cfg(test)]
#[path = "access_policies/tests.rs"]
mod tests;
