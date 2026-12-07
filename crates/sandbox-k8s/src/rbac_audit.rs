//! Startup audit of the RBAC that reaches a `ServiceAccount` in the sandbox
//! namespace, whoever made the binding.
//!
//! A binding reaches an account by naming it (as a `ServiceAccount` or as its
//! `User` name), or through a group:
//! `system:serviceaccounts:<namespace>`, `system:serviceaccounts` or
//! `system:authenticated`. A binding that reaches `default` or the floor
//! account (`K8S_SANDBOX_SERVICE_ACCOUNT`) is refused: either holds RBAC no
//! sandbox profile declared.

use k8s_openapi::api::authentication::v1::SelfSubjectReview;
use k8s_openapi::api::rbac::v1::{ClusterRoleBinding, RoleBinding, RoleRef, Subject};
use kube::api::{Api, ListParams, PostParams};
use tracing::{info, warn};

use super::client::K8sClient;
use moatless_core::config::Config;

/// The `ClusterRoles` Kubernetes itself binds to `system:authenticated` or
/// `system:serviceaccounts`; they grant discovery only, so the audit lists
/// them but refuses none.
const BUILT_IN_DISCOVERY_ROLES: [&str; 4] = [
    "system:basic-user",
    "system:discovery",
    "system:public-info-viewer",
    "system:service-account-issuer-discovery",
];

/// How a binding reaches the sandbox namespace's accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reach {
    /// It names this account.
    Account(String),
    /// `system:serviceaccounts:<namespace>`: every account in the namespace.
    NamespaceGroup,
    /// `system:serviceaccounts`: every account in the cluster.
    AllServiceAccounts,
    /// `system:authenticated`: everyone who signs in, accounts included.
    AllAuthenticated,
}

/// One binding subject that reaches the sandbox namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    /// `<namespace>/<name>` for a `RoleBinding`, `<name>` for a
    /// `ClusterRoleBinding`.
    pub(crate) binding: String,
    /// `<kind>/<name>` of the role it binds.
    pub(crate) role: String,
    pub(crate) reach: Reach,
    /// It reaches `default` or the floor account.
    pub(crate) refused: bool,
}

/// What [`audit`] compares a binding against.
pub(crate) struct AuditScope<'a> {
    /// The sandbox namespace.
    pub(crate) namespace: &'a str,
    /// `default` and the floor account, less the backend's own account: a
    /// chart without `kubernetes.sandboxServiceAccount` runs sandboxes as the
    /// backend's account, whose bindings are the chart's to make.
    pub(crate) refused_accounts: Vec<String>,
}

impl AuditScope<'_> {
    /// Matches a subject the way the RBAC authorizer does. `binding_namespace`
    /// is `None` for a `ClusterRoleBinding`.
    fn reach(&self, subject: &Subject, binding_namespace: Option<&str>) -> Option<Reach> {
        match subject.kind.as_str() {
            // The authorizer puts a namespace-less account in the binding's namespace.
            "ServiceAccount"
                if subject
                    .namespace
                    .as_deref()
                    .filter(|ns| !ns.is_empty())
                    .or(binding_namespace)
                    == Some(self.namespace) =>
            {
                Some(Reach::Account(subject.name.clone()))
            }
            // A `User` matches the caller's username, an account's included.
            "User" => subject
                .name
                .strip_prefix("system:serviceaccount:")
                .and_then(|rest| rest.split_once(':'))
                .filter(|(ns, _)| *ns == self.namespace)
                .map(|(_, name)| Reach::Account(name.to_string())),
            "Group" => match subject.name.as_str() {
                "system:serviceaccounts" => Some(Reach::AllServiceAccounts),
                "system:authenticated" => Some(Reach::AllAuthenticated),
                name if name.strip_prefix("system:serviceaccounts:") == Some(self.namespace) => {
                    Some(Reach::NamespaceGroup)
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn refuses(&self, reach: &Reach, role: &RoleRef) -> bool {
        match reach {
            Reach::Account(name) => self.refused_accounts.iter().any(|a| a == name),
            _ => {
                !(role.kind == "ClusterRole"
                    && BUILT_IN_DISCOVERY_ROLES.contains(&role.name.as_str()))
            }
        }
    }

    fn grants(
        &self,
        binding: String,
        binding_namespace: Option<&str>,
        role: &RoleRef,
        subjects: Option<&Vec<Subject>>,
    ) -> Vec<Grant> {
        subjects
            .into_iter()
            .flatten()
            .filter_map(|subject| {
                let reach = self.reach(subject, binding_namespace)?;
                Some(Grant {
                    binding: binding.clone(),
                    role: format!("{}/{}", role.kind, role.name),
                    refused: self.refuses(&reach, role),
                    reach,
                })
            })
            .collect()
    }
}

/// Every subject of `role_bindings` and `cluster_role_bindings` that reaches
/// an account in `scope.namespace`, in input order.
pub(crate) fn audit(
    scope: &AuditScope<'_>,
    role_bindings: &[RoleBinding],
    cluster_role_bindings: &[ClusterRoleBinding],
) -> Vec<Grant> {
    let namespaced = role_bindings.iter().flat_map(|b| {
        let binding = format!(
            "{}/{}",
            b.metadata.namespace.as_deref().unwrap_or_default(),
            b.metadata.name.as_deref().unwrap_or_default()
        );
        scope.grants(
            binding,
            b.metadata.namespace.as_deref(),
            &b.role_ref,
            b.subjects.as_ref(),
        )
    });
    let cluster = cluster_role_bindings.iter().flat_map(|b| {
        let binding = b.metadata.name.clone().unwrap_or_default();
        scope.grants(binding, None, &b.role_ref, b.subjects.as_ref())
    });
    namespaced.chain(cluster).collect()
}

/// Lists every binding that reaches the sandbox namespace's accounts and logs
/// each refused one at `WARN`.
///
/// Log-only: startup goes on whatever it finds, when the backend cannot list
/// bindings, and after [`AUDIT_TIMEOUT`].
pub async fn log_rbac_audit(k8s: &K8sClient, config: &Config) {
    if tokio::time::timeout(AUDIT_TIMEOUT, run_audit(k8s, config))
        .await
        .is_err()
    {
        warn!("RBAC audit skipped: listing bindings took over {AUDIT_TIMEOUT:?}");
    }
}

/// How long the audit may hold up startup.
const AUDIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

async fn run_audit(k8s: &K8sClient, config: &Config) {
    let role_bindings = Api::<RoleBinding>::all(k8s.client.clone())
        .list(&ListParams::default())
        .await;
    let cluster_role_bindings = Api::<ClusterRoleBinding>::all(k8s.client.clone())
        .list(&ListParams::default())
        .await;
    let (role_bindings, cluster_role_bindings) = match (role_bindings, cluster_role_bindings) {
        (Ok(rb), Ok(crb)) => (rb.items, crb.items),
        (Err(e), _) | (_, Err(e)) => {
            warn!(error = %e, "RBAC audit skipped: the backend cannot list RoleBindings and ClusterRoleBindings");
            return;
        }
    };
    let own = own_account(k8s).await;
    let refused_accounts = std::iter::once("default".to_string())
        .chain(config.sandbox.service_account_name.clone())
        .filter(|account| own.as_deref() != Some(account.as_str()))
        .collect();
    let scope = AuditScope {
        namespace: k8s.namespace.as_str(),
        refused_accounts,
    };
    let grants = audit(&scope, &role_bindings, &cluster_role_bindings);
    for grant in &grants {
        if grant.refused {
            warn!(
                binding = %grant.binding,
                role = %grant.role,
                reach = ?grant.reach,
                "RBAC audit: a binding reaches the default or floor ServiceAccount of the sandbox namespace"
            );
        }
    }
    info!(
        namespace = %scope.namespace,
        grants = grants.len(),
        refused = grants.iter().filter(|g| g.refused).count(),
        "RBAC audit done"
    );
}

/// The backend's own `ServiceAccount` name in the sandbox namespace, from a
/// `SelfSubjectReview`, which every signed-in caller may create.
async fn own_account(k8s: &K8sClient) -> Option<String> {
    let review = Api::<SelfSubjectReview>::all(k8s.client.clone())
        .create(&PostParams::default(), &SelfSubjectReview::default())
        .await
        .inspect_err(
            |e| warn!(error = %e, "RBAC audit: cannot tell the backend's own ServiceAccount"),
        )
        .ok()?;
    let username = review.status?.user_info?.username?;
    let rest = username.strip_prefix("system:serviceaccount:")?;
    let (namespace, name) = rest.split_once(':')?;
    (namespace == k8s.namespace.as_str()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    fn scope() -> AuditScope<'static> {
        AuditScope {
            namespace: "moatless",
            refused_accounts: vec!["default".to_string(), "moatless-sandbox".to_string()],
        }
    }

    fn role(kind: &str, name: &str) -> RoleRef {
        RoleRef {
            api_group: "rbac.authorization.k8s.io".to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
        }
    }

    fn account(namespace: &str, name: &str) -> Subject {
        Subject {
            kind: "ServiceAccount".to_string(),
            name: name.to_string(),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        }
    }

    fn group(name: &str) -> Subject {
        Subject {
            kind: "Group".to_string(),
            name: name.to_string(),
            api_group: Some("rbac.authorization.k8s.io".to_string()),
            ..Default::default()
        }
    }

    fn role_binding(
        namespace: &str,
        name: &str,
        role_ref: RoleRef,
        subject: Subject,
    ) -> RoleBinding {
        RoleBinding {
            metadata: ObjectMeta {
                namespace: Some(namespace.to_string()),
                name: Some(name.to_string()),
                ..Default::default()
            },
            role_ref,
            subjects: Some(vec![subject]),
        }
    }

    fn cluster_binding(name: &str, role_ref: RoleRef, subject: Subject) -> ClusterRoleBinding {
        ClusterRoleBinding {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                ..Default::default()
            },
            role_ref,
            subjects: Some(vec![subject]),
        }
    }

    fn one(rb: &[RoleBinding], crb: &[ClusterRoleBinding]) -> Grant {
        let grants = audit(&scope(), rb, crb);
        assert_eq!(grants.len(), 1, "{grants:?}");
        grants.into_iter().next().unwrap()
    }

    #[test]
    fn a_binding_naming_default_is_refused() {
        let grant = one(
            &[role_binding(
                "soap-dev",
                "troubleshoot",
                role("Role", "troubleshoot"),
                account("moatless", "default"),
            )],
            &[],
        );
        assert_eq!(grant.binding, "soap-dev/troubleshoot");
        assert_eq!(grant.role, "Role/troubleshoot");
        assert_eq!(grant.reach, Reach::Account("default".to_string()));
        assert!(grant.refused);
    }

    #[test]
    fn a_binding_naming_the_floor_account_is_refused() {
        let grant = one(
            &[],
            &[cluster_binding(
                "health-check-nodes",
                role("ClusterRole", "health-check-nodes"),
                account("moatless", "moatless-sandbox"),
            )],
        );
        assert_eq!(grant.binding, "health-check-nodes");
        assert!(grant.refused);
    }

    #[test]
    fn a_binding_naming_a_profile_account_is_listed_not_refused() {
        let grant = one(
            &[role_binding(
                "soap",
                "moatless-nonprod",
                role("Role", "moatless-nonprod"),
                account("moatless", "moatless-nonprod"),
            )],
            &[],
        );
        assert_eq!(grant.reach, Reach::Account("moatless-nonprod".to_string()));
        assert!(!grant.refused);
    }

    #[test]
    fn the_namespace_group_reaches_default_so_is_refused() {
        let grant = one(
            &[role_binding(
                "soap-preview-x",
                "moatless-preview-admin",
                role("ClusterRole", "admin"),
                group("system:serviceaccounts:moatless"),
            )],
            &[],
        );
        assert_eq!(grant.reach, Reach::NamespaceGroup);
        assert!(grant.refused);
    }

    #[test]
    fn every_service_account_group_is_refused_unless_built_in() {
        let grant = one(
            &[],
            &[cluster_binding(
                "wide",
                role("ClusterRole", "view"),
                group("system:serviceaccounts"),
            )],
        );
        assert_eq!(grant.reach, Reach::AllServiceAccounts);
        assert!(grant.refused);

        let grant = one(
            &[],
            &[cluster_binding(
                "system:service-account-issuer-discovery",
                role("ClusterRole", "system:service-account-issuer-discovery"),
                group("system:serviceaccounts"),
            )],
        );
        assert!(!grant.refused);
    }

    #[test]
    fn the_authenticated_group_is_refused_unless_built_in() {
        let grant = one(
            &[],
            &[cluster_binding(
                "wide",
                role("ClusterRole", "view"),
                group("system:authenticated"),
            )],
        );
        assert_eq!(grant.reach, Reach::AllAuthenticated);
        assert!(grant.refused);

        let grant = one(
            &[],
            &[cluster_binding(
                "system:discovery",
                role("ClusterRole", "system:discovery"),
                group("system:authenticated"),
            )],
        );
        assert!(!grant.refused);
    }

    #[test]
    fn a_role_binding_account_without_a_namespace_is_in_the_binding_namespace() {
        let mut subject = account("moatless", "default");
        subject.namespace = None;
        let grant = one(
            &[role_binding(
                "moatless",
                "local",
                role("Role", "x"),
                subject.clone(),
            )],
            &[],
        );
        assert_eq!(grant.reach, Reach::Account("default".to_string()));
        assert!(grant.refused);
        assert!(
            audit(
                &scope(),
                &[role_binding(
                    "soap",
                    "elsewhere",
                    role("Role", "x"),
                    subject
                )],
                &[]
            )
            .is_empty()
        );
    }

    #[test]
    fn a_user_named_as_a_service_account_reaches_it() {
        let user = |name: &str| Subject {
            kind: "User".to_string(),
            name: name.to_string(),
            api_group: Some("rbac.authorization.k8s.io".to_string()),
            ..Default::default()
        };
        let grant = one(
            &[],
            &[cluster_binding(
                "as-user",
                role("ClusterRole", "view"),
                user("system:serviceaccount:moatless:default"),
            )],
        );
        assert_eq!(grant.reach, Reach::Account("default".to_string()));
        assert!(grant.refused);
        assert!(
            audit(
                &scope(),
                &[],
                &[cluster_binding(
                    "other",
                    role("ClusterRole", "view"),
                    user("system:serviceaccount:soap:default")
                )]
            )
            .is_empty()
        );
    }

    #[test]
    fn subjects_outside_the_sandbox_namespace_are_not_listed() {
        let rb = [
            role_binding(
                "moatless",
                "traefik",
                role("Role", "traefik"),
                account("traefik", "traefik"),
            ),
            role_binding(
                "soap",
                "other",
                role("Role", "x"),
                group("system:serviceaccounts:soap"),
            ),
            role_binding(
                "soap",
                "user",
                role("Role", "x"),
                Subject {
                    kind: "User".to_string(),
                    name: "default".to_string(),
                    ..Default::default()
                },
            ),
        ];
        assert!(audit(&scope(), &rb, &[]).is_empty());
    }
}
