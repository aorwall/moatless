//! Identity's side of the seams declared in `moatless_ports::identity`.
//!
//! Each adapter wraps one store and narrows it to the values a peer crate
//! reads, converting `sqlx::Error` into a `StoreError` that boxes it. The
//! composition root builds these once and hands out the port a consumer needs.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_adapter_model::apps::{AdapterAppReader, AdapterAppSecrets};
use moatless_core::declared_connections::{DeclaredConnection, DeclaredConnections};
use moatless_ports::identity::{
    AppCredentials, AppToken, CodexScopeReader, CommitIdentity, GitIdentity, HarnessCredentials,
    LinkedUser, ProviderIdentityLink, RunAsUser, SecretCatalog, SecretResolver, UserDisplay,
    UserResolver,
};
use moatless_types::access_control::ScopeContext;
use moatless_types::agent::CodexScope;
use moatless_types::store::StoreError;
use uuid::Uuid;

use crate::auth::access::UserAccess;
use crate::auth::provider_token_dao::ProviderTokenDao;
use crate::auth::users::User;
use crate::auth::users_dao::UserDao;
use crate::secret::service::SecretService;

/// The `users` table, narrowed to the four identity ports peers read.
///
/// Also holds the token store: `ProviderIdentityLink` answers "who is behind
/// this provider account" from two places — the directory link a person
/// establishes, and the account behind a stored credential.
pub struct UserDirectory {
    users: Arc<dyn UserDao>,
    tokens: Arc<dyn ProviderTokenDao>,
    access: Arc<UserAccess>,
}

/// Where a login stops on the way to its account at a provider.
///
/// The two failures are separate facts: a login nobody holds, and a user who
/// holds no id at that provider.
#[derive(Debug, Clone)]
pub enum ProviderAccount {
    NoUser,
    Unlinked,
    Linked(String),
}

impl UserDirectory {
    pub(crate) fn new(
        users: Arc<dyn UserDao>,
        tokens: Arc<dyn ProviderTokenDao>,
        access: Arc<UserAccess>,
    ) -> Self {
        Self {
            users,
            tokens,
            access,
        }
    }

    /// The one [`UserAccess`] of this process; authentication shares it.
    pub fn access(&self) -> Arc<UserAccess> {
        self.access.clone()
    }

    /// The id of the account that signs in as `key`, a `provider|subject`
    /// sign-in key; `None` before that account exists.
    pub async fn user_id_by_sign_in_key(&self, key: &str) -> Result<Option<Uuid>, StoreError> {
        let Some((provider, subject)) = key.split_once('|') else {
            return Ok(None);
        };
        self.users
            .find_user_by_sign_in_key(provider, subject)
            .await
            .map(|user| user.map(|user| user.id))
            .map_err(|e| StoreError::with_source(format!("read the user signing in as {key}"), e))
    }

    /// Every bot user's id, keyed by the GitHub App key its `bot:` provider id
    /// names.
    pub async fn bot_users_by_app_key(&self) -> Result<HashMap<String, String>, StoreError> {
        self.users
            .list_bot_users_by_app_key()
            .await
            .map_err(|e| StoreError::with_source("list the bot users by app key", e))
    }

    /// The id of the user signing in as `provider|subject`.
    pub async fn user_id_for_sign_in_key(&self, key: &str) -> Result<Option<String>, StoreError> {
        let Some((provider, subject)) = key.split_once('|') else {
            return Ok(None);
        };
        self.users
            .find_user_by_sign_in_key(provider, subject)
            .await
            .map(|user| user.map(|user| user.id.to_string()))
            .map_err(|e| StoreError::with_source(format!("find the user signing in as {key}"), e))
    }

    /// The id a user known by `login` holds at `provider`.
    pub async fn provider_account_for_login(
        &self,
        provider: &str,
        login: &str,
    ) -> Result<ProviderAccount, StoreError> {
        let Some(user) =
            self.users.get_user_by_login(login).await.map_err(|e| {
                StoreError::with_source(format!("read the user with login {login}"), e)
            })?
        else {
            return Ok(ProviderAccount::NoUser);
        };
        let id = self.access.id_at(&user.id, provider).await.map_err(|e| {
            StoreError::with_source(
                format!("read the {provider} id for user with login {login}"),
                e,
            )
        })?;
        Ok(match id {
            Some(id) => ProviderAccount::Linked(id),
            None => ProviderAccount::Unlinked,
        })
    }

    /// The user's `key` entry of their own settings; `None` when unset or when
    /// no such user exists.
    pub async fn settings_entry(
        &self,
        user_id: &Uuid,
        key: &str,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        self.users.settings_entry(user_id, key).await.map_err(|e| {
            StoreError::with_source(format!("read the {key} settings of user {user_id}"), e)
        })
    }

    /// See [`UserDao::merge_settings_entry`].
    pub async fn merge_settings_entry(
        &self,
        user_id: &Uuid,
        key: &str,
        patch: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        self.users
            .merge_settings_entry(user_id, key, patch)
            .await
            .map_err(|e| {
                StoreError::with_source(format!("write the {key} settings of user {user_id}"), e)
            })
    }

    /// Resolve an actor id string to its row. A string that is neither a uuid
    /// nor a legacy provider id is an error, so callers can tell it apart from
    /// a user that does not exist.
    async fn actor(&self, user_id: &str) -> Result<Option<User>, StoreError> {
        let Ok(uuid) = user_id.parse::<Uuid>() else {
            return Err(StoreError::new(format!("'{user_id}' is not a user id")));
        };
        self.users
            .get_user(&uuid)
            .await
            .map_err(|e| StoreError::with_source(format!("look up user {user_id}"), e))
    }
}

/// A [`UserDirectory`] that answers [`UserDirectory::bot_users_by_app_key`]
/// with `bot_users` and reaches no database, for a consumer's tests.
#[cfg(any(test, feature = "test-support"))]
pub fn user_directory_over_bot_users(bot_users: HashMap<String, String>) -> Arc<UserDirectory> {
    let mut users = crate::auth::users_dao::MockUserDao::new();
    users
        .expect_list_bot_users_by_app_key()
        .returning(move || Ok(bot_users.clone()));
    let users: Arc<dyn UserDao> = Arc::new(users);
    let access = Arc::new(UserAccess::new(
        Arc::new(crate::auth::declared::DeclaredUsers::default()),
        users.clone(),
        1,
    ));
    Arc::new(UserDirectory::new(
        users,
        Arc::new(crate::auth::test_support::StubProviderTokens::default()),
        access,
    ))
}

fn display_name(user: User) -> String {
    user.name.unwrap_or(user.login)
}

#[async_trait]
impl UserDisplay for UserDirectory {
    async fn names(&self, user_ids: &[Uuid]) -> Result<HashMap<Uuid, String>, StoreError> {
        if user_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let users = self
            .users
            .get_users_by_ids(user_ids)
            .await
            .map_err(|e| StoreError::with_source("batch look up user display names", e))?;
        Ok(users.into_iter().map(|u| (u.id, display_name(u))).collect())
    }

    async fn name(&self, user_id: &Uuid) -> Result<Option<String>, StoreError> {
        let user = self
            .users
            .get_user(user_id)
            .await
            .map_err(|e| StoreError::with_source(format!("look up user {user_id}"), e))?;
        Ok(user.map(display_name))
    }

    async fn email(&self, user_id: &Uuid) -> Result<Option<String>, StoreError> {
        let user = self
            .users
            .get_user(user_id)
            .await
            .map_err(|e| StoreError::with_source(format!("look up user {user_id}"), e))?;
        Ok(user.and_then(|u| u.email))
    }
}

#[async_trait]
impl UserResolver for UserDirectory {
    async fn canonical_id(&self, reference: &str) -> Result<Option<Uuid>, StoreError> {
        let user = match reference.parse::<Uuid>() {
            Ok(id) => self.users.get_user(&id).await,
            Err(_) => self.users.find_user_by_legacy_id(reference).await,
        }
        .map_err(|e| StoreError::with_source(format!("resolve user reference {reference}"), e))?;
        Ok(user.map(|u| u.id))
    }

    async fn run_as_target(&self, reference: &str) -> Result<Option<RunAsUser>, StoreError> {
        // A login is tried only when the reference is not a uuid, so a login
        // shaped like one still resolves to the row it names.
        let user = match reference.parse::<Uuid>() {
            Ok(id) => self.users.get_user(&id).await,
            Err(_) => self.users.get_user_by_login(reference).await,
        }
        .map_err(|e| StoreError::with_source(format!("resolve run-as target {reference}"), e))?;
        Ok(user.map(|u| RunAsUser {
            id: u.id,
            login: u.login,
            is_bot: u.is_bot,
        }))
    }
}

#[async_trait]
impl CommitIdentity for UserDirectory {
    async fn git_identity(&self, user_id: &str) -> Result<Option<GitIdentity>, StoreError> {
        Ok(self.actor(user_id).await?.map(|u| GitIdentity {
            is_bot: u.is_bot,
            login: u.login,
            name: u.name,
            email: u.email,
        }))
    }

    async fn is_platform_admin(&self, user_id: &str) -> Result<bool, StoreError> {
        let Some(user) = self.actor(user_id).await? else {
            return Ok(false);
        };
        let access = self
            .access
            .of(&user.id)
            .await
            .map_err(|e| StoreError::with_source(format!("read the access of {user_id}"), e))?;
        Ok(access.is_active() && access.is_admin())
    }
}

/// What Task access reads of one account: its `auth.users` entry, if any,
/// whether it is an active platform admin, whether it is a built-in one, and
/// whether it is a GitHub App bot.
#[derive(Debug, Clone)]
pub struct AccountDeclaration {
    pub entry: Option<moatless_types::user::DeclaredUser>,
    pub admin: bool,
    pub built_in: bool,
    pub bot: bool,
}

impl UserDirectory {
    /// See [`AccountDeclaration`]; `None` for a reference no account has,
    /// including one that is not a uuid, such as the `system` sentinel.
    pub async fn declaration(
        &self,
        user_id: &str,
    ) -> Result<Option<AccountDeclaration>, StoreError> {
        if user_id.parse::<Uuid>().is_err() {
            return Ok(None);
        }
        let Some(user) = self.actor(user_id).await? else {
            return Ok(None);
        };
        let context = || format!("read the declaration of {user_id}");
        let access = self
            .access
            .of(&user.id)
            .await
            .map_err(|e| StoreError::with_source(context(), e))?;
        let (entry, built_in) = self
            .access
            .entry(&user.id)
            .await
            .map_err(|e| StoreError::with_source(context(), e))?;
        Ok(Some(AccountDeclaration {
            entry,
            admin: access.is_active() && access.is_admin(),
            built_in,
            bot: user.is_bot,
        }))
    }
}

/// The `provider_tokens` table, narrowed to the access tokens an agent harness
/// runs with.
pub struct HarnessTokens {
    tokens: Arc<dyn ProviderTokenDao>,
}

impl HarnessTokens {
    pub(crate) fn new(tokens: Arc<dyn ProviderTokenDao>) -> Self {
        Self { tokens }
    }
}

#[async_trait]
impl HarnessCredentials for HarnessTokens {
    async fn codex_blob(&self, scope: &CodexScope) -> Result<Option<String>, StoreError> {
        let row = self
            .tokens
            .find_codex_blob(scope)
            .await
            .map_err(|e| StoreError::with_source(format!("read codex blob at {scope}"), e))?;
        Ok(row.map(|r| r.access_token))
    }

    async fn provider_token(
        &self,
        user_id: &str,
        provider: &str,
    ) -> Result<Option<String>, StoreError> {
        let row = self
            .tokens
            .find_provider_token(user_id, provider)
            .await
            .map_err(|e| {
                StoreError::with_source(format!("read {provider} token for user {user_id}"), e)
            })?;
        Ok(row.map(|r| r.access_token))
    }
}

#[async_trait]
impl ProviderIdentityLink for UserDirectory {
    async fn user_at(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<Option<LinkedUser>, StoreError> {
        let Some(key) = self.access.declared().key_at(provider, provider_user_id) else {
            return Ok(None);
        };
        let (sign_in_provider, subject) = key.split_once('|').unwrap_or_default();
        let user = self
            .users
            .find_user_by_sign_in_key(sign_in_provider, subject)
            .await
            .map_err(|e| {
                StoreError::with_source(
                    format!("read the user at {provider}:{provider_user_id}"),
                    e,
                )
            })?;
        let Some(user) = user else {
            return Ok(None);
        };
        let access = self.access.of(&user.id).await.map_err(|e| {
            StoreError::with_source(format!("read the access of user {}", user.id), e)
        })?;
        Ok(access.is_active().then_some(LinkedUser {
            id: user.id,
            login: user.login,
        }))
    }

    async fn user_by_email(&self, email: &str) -> Result<Option<LinkedUser>, StoreError> {
        let user = self
            .users
            .find_user_by_email(email)
            .await
            .map_err(|e| StoreError::with_source("read the user at an email address", e))?;
        let Some(user) = user else {
            return Ok(None);
        };
        let access = self.access.of(&user.id).await.map_err(|e| {
            StoreError::with_source(format!("read the access of user {}", user.id), e)
        })?;
        Ok(access.is_active().then_some(LinkedUser {
            id: user.id,
            login: user.login,
        }))
    }

    async fn provider_id_for_login(
        &self,
        provider: &str,
        login: &str,
    ) -> Result<Option<String>, StoreError> {
        let Some(user) =
            self.users.get_user_by_login(login).await.map_err(|e| {
                StoreError::with_source(format!("read the user with login {login}"), e)
            })?
        else {
            return Ok(None);
        };
        self.access.id_at(&user.id, provider).await.map_err(|e| {
            StoreError::with_source(
                format!("read the {provider} id for user with login {login}"),
                e,
            )
        })
    }

    async fn provider_id_for_user(
        &self,
        provider: &str,
        user_id: &Uuid,
    ) -> Result<Option<String>, StoreError> {
        self.access.id_at(user_id, provider).await.map_err(|e| {
            StoreError::with_source(format!("read the {provider} id for user {user_id}"), e)
        })
    }

    async fn user_who_connected(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<Option<String>, StoreError> {
        self.tokens
            .find_user_by_provider_account(provider, provider_user_id)
            .await
            .map_err(|e| {
                StoreError::with_source(
                    format!("read the user who connected {provider}:{provider_user_id}"),
                    e,
                )
            })
    }

    async fn user_with_login(
        &self,
        provider: &str,
        login: &str,
    ) -> Result<Option<String>, StoreError> {
        self.tokens
            .find_user_by_provider_login(provider, login)
            .await
            .map_err(|e| {
                StoreError::with_source(
                    format!("read the user who connected as {provider}:{login}"),
                    e,
                )
            })
    }
}

#[async_trait]
impl AppCredentials for HarnessTokens {
    async fn app_token(&self, provider: &str) -> Result<Option<AppToken>, StoreError> {
        let row =
            self.tokens.find_app_token(provider).await.map_err(|e| {
                StoreError::with_source(format!("read the {provider} app token"), e)
            })?;
        Ok(row.map(|row| AppToken {
            access_token: row.access_token,
            refresh_token: row.refresh_token,
            token_type: row.token_type,
            expires_at: row.expires_at,
            metadata: row.metadata,
        }))
    }

    async fn store_app_token(&self, provider: &str, token: &AppToken) -> Result<(), StoreError> {
        self.tokens
            .upsert_app_token(
                provider,
                &token.access_token,
                token.refresh_token.as_deref(),
                token.token_type.as_deref(),
                token.metadata.as_ref(),
                token.expires_at,
            )
            .await
            .map_err(|e| StoreError::with_source(format!("write the {provider} app token"), e))
    }
}

#[async_trait]
impl CodexScopeReader for HarnessTokens {
    async fn healthy_scopes(&self) -> Result<Vec<CodexScope>, StoreError> {
        self.tokens
            .healthy_codex_scopes()
            .await
            .map_err(|e| StoreError::with_source("list the healthy codex scopes", e))
    }
}

/// The `secrets` table is behind [`SecretService`], which owns the scope walk,
/// the envelope decrypt and the use-marking. Both seams narrow that service
/// rather than the store, so a peer never gets a path around the walk.
#[async_trait]
impl SecretResolver for SecretService {
    async fn plaintext(&self, user_id: &str) -> Result<HashMap<String, String>, StoreError> {
        self.resolve_accessible_plaintext(user_id)
            .await
            .map_err(|e| StoreError::with_source(format!("resolve secrets for {user_id}"), e))
    }

    async fn plaintext_one(&self, user_id: &str, key: &str) -> Result<Option<String>, StoreError> {
        self.resolve_one(user_id, key)
            .await
            .map_err(|e| StoreError::with_source(format!("resolve {key} for {user_id}"), e))
    }

    async fn origins(
        &self,
        user_id: &str,
    ) -> Result<HashMap<String, moatless_types::access_control::Scope>, StoreError> {
        self.answering_scopes(user_id)
            .await
            .map_err(|e| StoreError::with_source(format!("list the secret scopes of {user_id}"), e))
    }
}

#[async_trait]
impl SecretCatalog for SecretService {
    async fn list(&self, ctx: &ScopeContext) -> Result<Vec<String>, StoreError> {
        self.visible_keys(ctx)
            .await
            .map_err(|e| StoreError::with_source("list the visible secret keys", e))
    }
}

/// The Slack and Linear credentials Helm's `connections` declares, as the
/// one read an Adapter makes.
///
/// An `app_key` names an entry by its key; `default`, which a connection naming
/// none reads, is the provider's first entry.
pub struct AdapterApps {
    connections: Arc<DeclaredConnections>,
}

impl AdapterApps {
    pub fn new(connections: Arc<DeclaredConnections>) -> Self {
        Self { connections }
    }

    fn pick<'a, T>(
        mut entries: impl Iterator<Item = (&'a DeclaredConnection, &'a T)>,
        app_key: &str,
    ) -> Option<(&'a DeclaredConnection, &'a T)> {
        if app_key == moatless_adapter_model::apps::DEFAULT_APP_KEY {
            entries.next()
        } else {
            entries.find(|(entry, _)| entry.key == app_key)
        }
    }
}

#[async_trait]
impl AdapterAppReader for AdapterApps {
    async fn app(
        &self,
        adapter_kind: &str,
        app_key: &str,
    ) -> Result<Option<AdapterAppSecrets>, StoreError> {
        let app = |secrets: &[(&str, &str)], config: serde_json::Value| AdapterAppSecrets {
            app_key: app_key.to_string(),
            secrets: secrets
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect::<HashMap<_, _>>(),
            config,
        };
        Ok(match adapter_kind {
            "slack" => Self::pick(self.connections.slack(), app_key).map(|(_, slack)| {
                app(
                    &[
                        ("bot_token", &slack.bot_token),
                        ("signing_secret", &slack.signing_secret),
                    ],
                    serde_json::json!({}),
                )
            }),
            "linear" => Self::pick(self.connections.linear(), app_key).map(|(_, linear)| {
                app(
                    &[
                        ("webhook_secret", &linear.webhook_secret),
                        ("oauth_client_id", &linear.oauth.client_id),
                        ("oauth_client_secret", &linear.oauth.client_secret),
                    ],
                    serde_json::json!({
                        "oauth_callback_url": linear.oauth.callback_url,
                        "api_base_url": linear.oauth.api_base_url,
                    }),
                )
            }),
            _ => None,
        })
    }
}

#[cfg(test)]
mod declaration_tests {
    use super::*;

    #[tokio::test]
    async fn a_reference_that_is_not_a_uuid_has_no_declaration() {
        let users = user_directory_over_bot_users(HashMap::new());
        for id in ["system", "user-1"] {
            assert!(users.declaration(id).await.expect("not an error").is_none());
        }
    }
}
