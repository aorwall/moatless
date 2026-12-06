//! The external systems a deployment declares in Helm's `connections`, read
//! from `DECLARED_CONNECTIONS_JSON`.
//!
//! The chart replaces each `<name>SecretRef` with `<name>Env`, naming the env
//! var it fills from that Secret, so this module reads every secret through
//! `read`.

use std::collections::HashSet;

use moatless_types::user::DeclaredUser;
use serde::Deserialize;

use crate::config::ConfigError;

/// Every declared connection, secrets read.
#[derive(Clone, Default)]
pub struct DeclaredConnections {
    pub entries: Vec<DeclaredConnection>,
}

/// One external system: its key, the ids it replaced, and its provider's
/// fields.
#[derive(Clone)]
pub struct DeclaredConnection {
    /// The connection id Loops, bindings and events name.
    pub key: String,
    /// Ids rows may still name; rewritten to `key` once at startup.
    pub previous_ids: Vec<String>,
    /// Who a task opened by an event with no Loop runs as.
    pub run_as: Option<UserRef>,
    pub provider: DeclaredProvider,
}

/// A user an entry names, matched against `auth.users`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserRef {
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub bot: Option<moatless_types::user::DeclaredBot>,
}

impl UserRef {
    /// The `auth.users` sign-in key this ref names.
    pub fn sign_in_key(&self) -> Option<String> {
        DeclaredUser {
            identity: self.identity.clone(),
            bot: self.bot.clone(),
            ..Default::default()
        }
        .sign_in_key()
    }
}

/// A provider's own fields.
#[derive(Clone)]
pub enum DeclaredProvider {
    Github(GithubConnection),
    Forgejo(ForgejoConnection),
    Slack(SlackConnection),
    Linear(LinearConnection),
}

#[derive(Clone)]
pub struct GithubConnection {
    pub host: String,
    /// The owners whose events route here.
    pub organizations: Vec<String>,
    pub webhook_secret: Option<String>,
}

#[derive(Clone)]
pub struct ForgejoConnection {
    pub host: String,
    pub oauth: Option<ForgejoOAuth>,
    pub bot: Option<ForgejoBot>,
    pub webhook_secret: String,
    /// Hook targets, checked at startup.
    pub organizations: Vec<String>,
    pub ca_bundle_pem: Option<String>,
}

#[derive(Clone)]
pub struct ForgejoOAuth {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Clone)]
pub struct ForgejoBot {
    pub user: UserRef,
    pub token: String,
}

#[derive(Clone)]
pub struct SlackConnection {
    pub workspace: String,
    pub bot_token: String,
    pub signing_secret: String,
}

#[derive(Clone)]
pub struct LinearConnection {
    pub organization: String,
    pub oauth: LinearOAuth,
    pub webhook_secret: String,
}

#[derive(Clone)]
pub struct LinearOAuth {
    pub callback_url: String,
    pub client_id: String,
    pub client_secret: String,
    /// Points every Linear client at another host; tests only.
    pub api_base_url: Option<String>,
}

impl DeclaredConnection {
    /// The provider name rows and routes use.
    pub fn provider_name(&self) -> &'static str {
        match self.provider {
            DeclaredProvider::Github(_) => "github",
            DeclaredProvider::Forgejo(_) => "forgejo",
            DeclaredProvider::Slack(_) => "slack",
            DeclaredProvider::Linear(_) => "linear",
        }
    }
}

impl DeclaredConnections {
    /// The entries of one provider.
    pub fn of<'a, T: 'a>(
        &'a self,
        pick: impl Fn(&'a DeclaredProvider) -> Option<&'a T> + 'a,
    ) -> impl Iterator<Item = (&'a DeclaredConnection, &'a T)> + 'a {
        self.entries
            .iter()
            .filter_map(move |entry| pick(&entry.provider).map(|p| (entry, p)))
    }

    pub fn slack(&self) -> impl Iterator<Item = (&DeclaredConnection, &SlackConnection)> {
        self.of(|p| match p {
            DeclaredProvider::Slack(s) => Some(s),
            _ => None,
        })
    }

    pub fn linear(&self) -> impl Iterator<Item = (&DeclaredConnection, &LinearConnection)> {
        self.of(|p| match p {
            DeclaredProvider::Linear(l) => Some(l),
            _ => None,
        })
    }

    pub fn github(&self) -> impl Iterator<Item = (&DeclaredConnection, &GithubConnection)> {
        self.of(|p| match p {
            DeclaredProvider::Github(g) => Some(g),
            _ => None,
        })
    }

    pub fn forgejo(&self) -> impl Iterator<Item = (&DeclaredConnection, &ForgejoConnection)> {
        self.of(|p| match p {
            DeclaredProvider::Forgejo(f) => Some(f),
            _ => None,
        })
    }
}

impl std::fmt::Debug for DeclaredConnections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(
                self.entries
                    .iter()
                    .map(|e| format!("{}:{}", e.provider_name(), e.key)),
            )
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "provider",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum RawEntry {
    Github {
        key: String,
        #[serde(default)]
        previous_ids: Vec<String>,
        #[serde(default)]
        run_as: Option<UserRef>,
        #[serde(default = "github_host")]
        host: String,
        #[serde(default)]
        organizations: Vec<String>,
        #[serde(default)]
        webhook_env: Option<String>,
        /// Read by `crate::declared_github_apps` into `AuthConfig`.
        #[serde(default)]
        apps: Vec<crate::declared_github_apps::DeclaredGitHubApp>,
    },
    Forgejo {
        key: String,
        #[serde(default)]
        previous_ids: Vec<String>,
        #[serde(default)]
        run_as: Option<UserRef>,
        host: String,
        #[serde(default)]
        oauth: Option<RawForgejoOAuth>,
        #[serde(default)]
        bot: Option<RawForgejoBot>,
        webhook_env: String,
        #[serde(default)]
        organizations: Vec<String>,
        #[serde(default)]
        ca_bundle: Option<String>,
    },
    Slack {
        key: String,
        #[serde(default)]
        previous_ids: Vec<String>,
        #[serde(default)]
        run_as: Option<UserRef>,
        workspace: String,
        bot_token_env: String,
        signing_secret_env: String,
    },
    Linear {
        key: String,
        #[serde(default)]
        previous_ids: Vec<String>,
        #[serde(default)]
        run_as: Option<UserRef>,
        organization: String,
        oauth: RawLinearOAuth,
        webhook_env: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawForgejoOAuth {
    client_id: String,
    client_secret_env: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawForgejoBot {
    user: UserRef,
    token_env: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawLinearOAuth {
    callback_url: String,
    client_id_env: String,
    client_secret_env: String,
    #[serde(default)]
    api_base_url: Option<String>,
}

fn github_host() -> String {
    "github.com".to_string()
}

/// Parse `DECLARED_CONNECTIONS_JSON`, reading each secret from the env var its
/// `…Env` names through `read`, and each user ref against `users`.
///
/// Every flaw fails the load rather than dropping the entry: a connection read
/// as absent drops every event it would have routed, silently.
pub fn parse(
    raw: Option<&str>,
    users: &[DeclaredUser],
    read: impl Fn(&str) -> Option<String>,
) -> Result<DeclaredConnections, ConfigError> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(DeclaredConnections::default());
    };
    let raw: Vec<RawEntry> = serde_json::from_str(raw)
        .map_err(|e| invalid(format!("not a list of connections: {e}")))?;
    let declared_users: HashSet<String> =
        users.iter().filter_map(DeclaredUser::sign_in_key).collect();
    let mut ids = HashSet::new();
    let mut accounts = HashSet::new();
    let mut entries = Vec::with_capacity(raw.len());
    for entry in raw {
        let entry = resolve(entry, &read)?;
        for id in std::iter::once(&entry.key).chain(&entry.previous_ids) {
            if id.trim().is_empty() {
                return Err(invalid(format!("`{}` has an empty id", entry.key)));
            }
            if !ids.insert(id.clone()) {
                return Err(invalid(format!("id `{id}` is declared twice")));
            }
        }
        for account in accounts_of(&entry) {
            if !accounts.insert((entry.provider_name(), account.to_ascii_lowercase())) {
                return Err(invalid(format!(
                    "{} account `{account}` is declared twice",
                    entry.provider_name()
                )));
            }
        }
        for user in user_refs(&entry) {
            let key = user.sign_in_key().ok_or_else(|| {
                invalid(format!(
                    "`{}` names a user ref with neither or both of identity and bot",
                    entry.key
                ))
            })?;
            if !declared_users.contains(&key) {
                return Err(invalid(format!(
                    "`{}` names `{key}`, which auth.users does not declare",
                    entry.key
                )));
            }
        }
        entries.push(entry);
    }
    Ok(DeclaredConnections { entries })
}

/// The github entries' `apps`, in declaration order, for
/// `crate::declared_github_apps`.
pub fn github_apps(
    raw: Option<&str>,
) -> Result<Vec<crate::declared_github_apps::DeclaredGitHubApp>, ConfigError> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(vec![]);
    };
    let raw: Vec<RawEntry> = serde_json::from_str(raw)
        .map_err(|e| invalid(format!("not a list of connections: {e}")))?;
    Ok(raw
        .into_iter()
        .flat_map(|entry| match entry {
            RawEntry::Github { apps, .. } => apps,
            _ => vec![],
        })
        .collect())
}

fn resolve(
    entry: RawEntry,
    read: &impl Fn(&str) -> Option<String>,
) -> Result<DeclaredConnection, ConfigError> {
    let (key, previous_ids, run_as, provider) = match entry {
        RawEntry::Github {
            key,
            previous_ids,
            run_as,
            host,
            organizations,
            webhook_env,
            apps: _,
        } => {
            let webhook_secret = webhook_env
                .map(|env| secret(&key, "webhookSecretRef", &env, read))
                .transpose()?;
            let github = GithubConnection {
                host: required(&key, "host", host)?,
                organizations: names(&key, organizations)?,
                webhook_secret,
            };
            (key, previous_ids, run_as, DeclaredProvider::Github(github))
        }
        RawEntry::Forgejo {
            key,
            previous_ids,
            run_as,
            host,
            oauth,
            bot,
            webhook_env,
            organizations,
            ca_bundle,
        } => {
            let oauth = oauth
                .map(|o| {
                    Ok::<_, ConfigError>(ForgejoOAuth {
                        client_id: required(&key, "oauth.clientId", o.client_id)?,
                        client_secret: secret(
                            &key,
                            "oauth.clientSecretSecretRef",
                            &o.client_secret_env,
                            read,
                        )?,
                    })
                })
                .transpose()?;
            let bot = bot
                .map(|b| {
                    Ok::<_, ConfigError>(ForgejoBot {
                        token: secret(&key, "bot.tokenSecretRef", &b.token_env, read)?,
                        user: b.user,
                    })
                })
                .transpose()?;
            let forgejo = ForgejoConnection {
                host: required(&key, "host", host)?.to_ascii_lowercase(),
                oauth,
                bot,
                webhook_secret: secret(&key, "webhookSecretRef", &webhook_env, read)?,
                organizations: names(&key, organizations)?,
                ca_bundle_pem: ca_bundle.filter(|pem| !pem.trim().is_empty()),
            };
            (
                key,
                previous_ids,
                run_as,
                DeclaredProvider::Forgejo(forgejo),
            )
        }
        RawEntry::Slack {
            key,
            previous_ids,
            run_as,
            workspace,
            bot_token_env,
            signing_secret_env,
        } => {
            let slack = SlackConnection {
                workspace: required(&key, "workspace", workspace)?,
                bot_token: secret(&key, "botTokenSecretRef", &bot_token_env, read)?,
                signing_secret: secret(&key, "signingSecretSecretRef", &signing_secret_env, read)?,
            };
            (key, previous_ids, run_as, DeclaredProvider::Slack(slack))
        }
        RawEntry::Linear {
            key,
            previous_ids,
            run_as,
            organization,
            oauth,
            webhook_env,
        } => {
            let linear = LinearConnection {
                organization: required(&key, "organization", organization)?,
                oauth: LinearOAuth {
                    callback_url: required(&key, "oauth.callbackUrl", oauth.callback_url)?,
                    client_id: secret(&key, "oauth.clientIdSecretRef", &oauth.client_id_env, read)?,
                    client_secret: secret(
                        &key,
                        "oauth.clientSecretSecretRef",
                        &oauth.client_secret_env,
                        read,
                    )?,
                    api_base_url: oauth.api_base_url.filter(|u| !u.trim().is_empty()),
                },
                webhook_secret: secret(&key, "webhookSecretRef", &webhook_env, read)?,
            };
            (key, previous_ids, run_as, DeclaredProvider::Linear(linear))
        }
    };
    Ok(DeclaredConnection {
        key: key.trim().to_string(),
        previous_ids,
        run_as,
        provider,
    })
}

/// The accounts no two entries of one provider may share.
fn accounts_of(entry: &DeclaredConnection) -> Vec<&str> {
    match &entry.provider {
        DeclaredProvider::Github(g) => g.organizations.iter().map(String::as_str).collect(),
        DeclaredProvider::Forgejo(f) => vec![f.host.as_str()],
        DeclaredProvider::Slack(s) => vec![s.workspace.as_str()],
        DeclaredProvider::Linear(l) => vec![l.organization.as_str()],
    }
}

fn user_refs(entry: &DeclaredConnection) -> Vec<&UserRef> {
    let bot = match &entry.provider {
        DeclaredProvider::Forgejo(ForgejoConnection { bot: Some(bot), .. }) => Some(&bot.user),
        _ => None,
    };
    entry.run_as.iter().chain(bot).collect()
}

fn required(key: &str, field: &str, value: String) -> Result<String, ConfigError> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(invalid(format!("`{key}` has an empty {field}")));
    }
    Ok(value)
}

fn names(key: &str, values: Vec<String>) -> Result<Vec<String>, ConfigError> {
    values
        .into_iter()
        .map(|v| required(key, "organization", v))
        .collect()
}

fn secret(
    key: &str,
    field: &str,
    env: &str,
    read: &impl Fn(&str) -> Option<String>,
) -> Result<String, ConfigError> {
    read(env).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
        invalid(format!(
            "`{key}`'s {field} names env var `{env}`, which is unset or empty"
        ))
    })
}

fn invalid(reason: String) -> ConfigError {
    ConfigError::Invalid(format!("DECLARED_CONNECTIONS_JSON: {reason}"))
}

#[cfg(test)]
mod tests;
