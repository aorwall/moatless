//! Forgejo's `credentials` facet: one bot per instance, crediting its driver.
//!
//! The bot is the instance connection's `bot_user_id`. A Task's writes go out
//! as the bot only when its driver could make them with their own token, the
//! way a GitHub App write is capped by its driver's role.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_ports::identity::{AppWriteToken, GitHostTokenError, GitHostTokenIssuer, GitIdentity};
use moatless_ports::source_control::ProviderCredentials;
use moatless_types::access_control::Actor;
use moatless_types::attribution::Attribution;
use moatless_types::source_control::{SourceControlAccount, SourceControlRepo};
use moatless_types::store::StoreError;
use tracing::warn;

use crate::client::ForgejoClient;

/// Reads the user id of a host's instance bot; `Ok(None)` when its
/// connection names none.
pub type InstanceBots = Arc<
    dyn Fn(
            String,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<Option<String>, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

/// A repository's credential is the one its host's instance issues.
pub(crate) struct ForgejoCredentials {
    pub(crate) tokens: Arc<dyn GitHostTokenIssuer>,
    pub(crate) client: ForgejoClient,
    pub(crate) bots: InstanceBots,
}

impl ForgejoCredentials {
    fn instance(&self) -> SourceControlAccount {
        SourceControlAccount::Forgejo {
            host: self.client.host().to_string(),
        }
    }

    /// The instance bot's user id, unless there is none or it is `actor`.
    async fn bot_for(&self, actor: &Actor) -> Option<String> {
        if actor.person().is_some() {
            return None;
        }
        match (self.bots)(self.client.host().to_string()).await {
            Ok(bot) => bot.filter(|bot| !bot.is_empty() && bot != actor.user_id()),
            Err(error) => {
                warn!(%error, host = self.client.host(), "Failed to read a Forgejo instance's bot; writing as the actor");
                None
            }
        }
    }

    /// The login the bot signs in as.
    async fn bot_login(&self, bot: &str) -> Result<String, GitHostTokenError> {
        let broken = |source: Box<dyn std::error::Error + Send + Sync>| GitHostTokenError::Broken {
            actor: Actor::of(bot),
            provider: moatless_types::source_control::SourceControlProviderKind::Forgejo,
            source,
        };
        if let Some(login) = self.tokens.linked_login(bot, &self.instance()).await? {
            return Ok(login);
        }
        let token = self.tokens.token(&Actor::of(bot), &self.instance()).await?;
        match self.client.user(&token).await {
            Ok(Some(user)) => Ok(user.login),
            Ok(None) => Err(broken(
                "the bot's token may not read its own account (`read:user`)".into(),
            )),
            Err(e) => Err(broken(Box::new(e))),
        }
    }

    /// The address Forgejo links to `login` whatever emails they verified,
    /// under the default `NO_REPLY_ADDRESS` of `noreply.{domain}`.
    fn noreply(&self, login: &str) -> String {
        let host = self.client.host();
        let domain = host.rsplit_once(':').map_or(host, |(domain, _)| domain);
        format!("{login}@noreply.{domain}")
    }
}

#[async_trait]
impl ProviderCredentials for ForgejoCredentials {
    fn account(&self, repo: &SourceControlRepo) -> SourceControlAccount {
        SourceControlAccount::Forgejo {
            host: repo.host().to_string(),
        }
    }

    async fn token(
        &self,
        actor: &Actor,
        repo: &SourceControlRepo,
    ) -> Result<String, GitHostTokenError> {
        self.tokens.token(actor, &self.account(repo)).await
    }

    async fn write_token(
        &self,
        actor: &Actor,
        repo: &SourceControlRepo,
    ) -> Result<Option<AppWriteToken>, GitHostTokenError> {
        let Some(bot) = self.bot_for(actor).await else {
            return Ok(None);
        };
        let own = match self.token(actor, repo).await {
            Ok(token) => token,
            Err(GitHostTokenError::NoCredential { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        match self.client.can_push(&own, repo.owner(), repo.name()).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(GitHostTokenError::Forbidden {
                    actor: actor.clone(),
                    account: Box::new(self.account(repo)),
                    source: format!("{actor} may not push to {repo}").into(),
                });
            }
            Err(error) => {
                warn!(%error, %repo, "Failed to read a driver's Forgejo permissions; writing as the actor");
                return Ok(None);
            }
        }
        match self
            .tokens
            .token(&Actor::of(&bot), &self.account(repo))
            .await
        {
            Ok(token) => Ok(Some(AppWriteToken { token })),
            Err(error) => {
                warn!(%error, %repo, bot, "No Forgejo bot token for a write; writing as the actor");
                Ok(None)
            }
        }
    }

    async fn commit_author(
        &self,
        actor: &Actor,
        repo: &SourceControlRepo,
    ) -> Result<Option<GitIdentity>, GitHostTokenError> {
        if self.write_token(actor, repo).await?.is_none() {
            return Ok(None);
        }
        let Some(bot) = self.bot_for(actor).await else {
            return Ok(None);
        };
        let login = self.bot_login(&bot).await?;
        Ok(Some(GitIdentity {
            is_bot: true,
            name: Some(login.clone()),
            email: Some(self.noreply(&login)),
            login,
        }))
    }

    async fn credited_login(
        &self,
        attribution: &Attribution,
    ) -> Result<Option<(String, String)>, StoreError> {
        for person in attribution.credited() {
            if let Some(login) = self.tokens.linked_login(person, &self.instance()).await? {
                return Ok(Some((person.to_string(), login)));
            }
        }
        Ok(None)
    }

    fn profile_link(&self, login: &str) -> String {
        format!("[@{login}](https://{}/{login})", self.client.host())
    }

    async fn co_author_email(&self, user_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .tokens
            .linked_login(user_id, &self.instance())
            .await?
            .map(|login| self.noreply(&login)))
    }
}
