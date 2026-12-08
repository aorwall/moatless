//! The connections Helm's `connections` declares, held in memory.

use std::sync::{PoisonError, RwLock};

use chrono::Utc;
use moatless_core::declared_connections::{DeclaredConnections, DeclaredProvider};
use moatless_types::access_control::Scope;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::store::StoreError;

use super::INSTANCE_CONNECTION;

/// One row per declared account: a github entry yields one per organization.
pub(crate) struct DeclaredSet {
    rows: RwLock<Vec<AdapterConnection>>,
}

impl DeclaredSet {
    pub(crate) fn from_config(declared: &DeclaredConnections) -> Self {
        let mut rows = Vec::new();
        for entry in &declared.entries {
            let row = |kind: AdapterKind,
                       connection_kind: &str,
                       account: &str,
                       secret: Option<&String>| {
                declared_row(&entry.key, kind, connection_kind, account, secret.cloned())
            };
            match &entry.provider {
                DeclaredProvider::Github(github) => {
                    rows.extend(github.organizations.iter().map(|org| {
                        row(
                            AdapterKind::Github,
                            "org_webhook",
                            &org.to_ascii_lowercase(),
                            github.webhook_secret.as_ref(),
                        )
                    }));
                }
                DeclaredProvider::Forgejo(forgejo) => rows.push(row(
                    AdapterKind::Forgejo,
                    INSTANCE_CONNECTION,
                    &forgejo.host,
                    Some(&forgejo.webhook_secret),
                )),
                DeclaredProvider::Slack(slack) => rows.push(row(
                    AdapterKind::Slack,
                    "events_api",
                    &slack.workspace,
                    None,
                )),
                DeclaredProvider::Linear(linear) => rows.push(row(
                    AdapterKind::Linear,
                    "workspace",
                    &linear.organization,
                    Some(&linear.webhook_secret),
                )),
            }
        }
        Self {
            rows: RwLock::new(rows),
        }
    }

    /// The first row under key `id`.
    pub(crate) fn by_id(&self, id: &str) -> Option<AdapterConnection> {
        self.find(|row| row.id == id)
    }

    /// A writer panicking mid-merge leaves a whole row, so a poisoned lock is
    /// still read.
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<AdapterConnection>> {
        self.rows.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn all(&self) -> Vec<AdapterConnection> {
        self.read().clone()
    }

    pub(crate) fn find(
        &self,
        pick: impl Fn(&AdapterConnection) -> bool,
    ) -> Option<AdapterConnection> {
        self.read().iter().find(|row| pick(row)).cloned()
    }

    pub(crate) fn by_account(&self, provider: &str, account: &str) -> Option<AdapterConnection> {
        self.find(|row| {
            row.adapter_kind.as_str() == provider && row.scope_value.eq_ignore_ascii_case(account)
        })
    }

    /// Makes `user_id` the `created_by` of every row under `key`: the user a
    /// delivery with no Subscription acts as.
    pub(crate) fn set_run_as(&self, key: &str, user_id: &str) {
        let mut rows = self.rows.write().unwrap_or_else(PoisonError::into_inner);
        for row in rows.iter_mut().filter(|row| row.id == key) {
            row.created_by = user_id.to_string();
        }
    }

    /// Merges `connection`'s `transport_config` into the declared row for its
    /// account, in this process only: every key a startup step or an install
    /// sets is one it sets again on the next start.
    pub(crate) fn merge_transport(
        &self,
        connection: &AdapterConnection,
    ) -> Result<AdapterConnection, StoreError> {
        let mut rows = self.rows.write().unwrap_or_else(PoisonError::into_inner);
        let row = rows
            .iter_mut()
            .find(|row| {
                row.adapter_kind == connection.adapter_kind
                    && row
                        .scope_value
                        .eq_ignore_ascii_case(&connection.scope_value)
            })
            .ok_or_else(|| {
                StoreError::new(format!(
                    "no {} connection for {} is declared in Helm's `connections`",
                    connection.adapter_kind.as_str(),
                    connection.scope_value
                ))
            })?;
        if let (Some(into), Some(from)) = (
            row.transport_config.as_object_mut(),
            connection.transport_config.as_object(),
        ) {
            into.extend(from.clone());
        }
        row.updated_at = Utc::now();
        Ok(row.clone())
    }
}

fn declared_row(
    key: &str,
    adapter_kind: AdapterKind,
    connection_kind: &str,
    account: &str,
    webhook_secret: Option<String>,
) -> AdapterConnection {
    let now = Utc::now();
    AdapterConnection {
        id: key.to_string(),
        adapter_kind,
        connection_kind: connection_kind.to_string(),
        scope_value: account.to_string(),
        credential_ref: None,
        webhook_secret,
        transport_config: serde_json::json!({}),
        created_by: "helm".to_string(),
        scope: Scope::Global,
        owner_user_id: None,
        created_at: now,
        updated_at: now,
    }
}

#[cfg(test)]
mod tests {
    use moatless_core::declared_connections::{
        DeclaredConnection, DeclaredConnections, DeclaredProvider, GithubConnection,
        SlackConnection,
    };
    use moatless_types::access_control::Scope;
    use moatless_types::adapter::AdapterKind;

    use super::DeclaredSet;

    fn entry(key: &str, provider: DeclaredProvider) -> DeclaredConnection {
        DeclaredConnection {
            key: key.into(),
            run_as: None,
            provider,
        }
    }

    fn declared() -> DeclaredSet {
        DeclaredSet::from_config(&DeclaredConnections {
            entries: vec![
                entry(
                    "github",
                    DeclaredProvider::Github(GithubConnection {
                        host: "github.com".into(),
                        organizations: vec!["Acme".into(), "widgets".into()],
                        webhook_secret: None,
                    }),
                ),
                entry(
                    "slack",
                    DeclaredProvider::Slack(SlackConnection {
                        workspace: "T1".into(),
                        bot_token: "unused".into(),
                        signing_secret: "unused".into(),
                    }),
                ),
            ],
        })
    }

    #[test]
    fn a_github_entry_is_one_global_row_per_organization_under_its_key() {
        let rows = declared().all();
        let github: Vec<_> = rows
            .iter()
            .filter(|row| row.adapter_kind == AdapterKind::Github)
            .map(|row| (row.id.as_str(), row.scope_value.as_str()))
            .collect();
        assert_eq!(github, [("github", "acme"), ("github", "widgets")]);
        assert!(rows.iter().all(|row| row.scope == Scope::Global));
        assert!(rows.iter().all(|row| row.created_by == "helm"));
    }

    #[test]
    fn an_account_matches_whatever_its_case() {
        let set = declared();
        assert_eq!(
            set.by_account("github", "ACME").map(|row| row.id),
            Some("github".into())
        );
        assert!(set.by_account("slack", "T2").is_none());
    }

    #[test]
    fn a_transport_merges_into_the_declared_row_and_an_undeclared_account_is_refused() {
        let set = declared();
        let mut install = set.by_account("slack", "T1").expect("declared");
        install.transport_config = serde_json::json!({ "app_key": "other" });
        set.merge_transport(&install).expect("declared account");
        assert_eq!(
            set.by_account("slack", "T1")
                .expect("declared")
                .transport_config,
            serde_json::json!({ "app_key": "other" })
        );

        install.scope_value = "T2".into();
        assert!(set.merge_transport(&install).is_err());
    }
}
