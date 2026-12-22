use async_trait::async_trait;
use moatless_types::access_control::Actor;
use moatless_types::attribution::Attribution;
use moatless_types::source_control::{SourceControlAccount, SourceControlProviderKind};
use moatless_types::store::StoreError;

use super::GitIdentity;

/// Why an identity has no usable token for a repository.
///
/// [`Self::NoCredential`] is the only "not connected" answer; a dangling
/// `secret_ref`, an unknown App key, or an unusable stored key is
/// [`Self::Broken`] instead, so breakage surfaces rather than looking
/// anonymous.
#[derive(Debug, thiserror::Error)]
pub enum GitHostTokenError {
    #[error("{actor} has not connected {provider}{}", host.as_deref().map_or(String::new(), |h| format!(" at {h}")))]
    NoCredential {
        actor: Actor,
        provider: SourceControlProviderKind,
        /// Which instance of a self-hostable `provider` is unconnected. `None`
        /// for a provider with one host, and for a credential resolved without
        /// naming a repository.
        host: Option<String>,
    },

    #[error("{actor}'s credential cannot access {account}")]
    Forbidden {
        actor: Actor,
        account: Box<SourceControlAccount>,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    #[error("{actor}'s {provider} credential is unusable: {source}")]
    Broken {
        actor: Actor,
        provider: SourceControlProviderKind,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    #[error(transparent)]
    Store(#[from] StoreError),
}

/// A token that writes to one GitHub repository as the App its driver signed in
/// through, so GitHub shows the App, not the driver, as the actor.
///
/// GitHub records no driver on what an App writes: a write that posts text
/// credits the person [`GitHostTokenIssuer::credited_github_login`] names in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWriteToken {
    pub token: String,
}

/// The one way to a git-host token.
///
/// Only two credentials are ever tried, at any scope: the actor's Workspace pin
/// (which outranks the identity's own) and the actor's own; the returned string
/// is never a placeholder or empty, and must never be cached, since freshness
/// is handled behind the port.
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait GitHostTokenIssuer: Send + Sync {
    /// The token `actor` presents for the selected account or instance.
    async fn token(
        &self,
        actor: &Actor,
        account: &SourceControlAccount,
    ) -> Result<String, GitHostTokenError>;

    /// Whether `actor`'s GitHub credential is usable, with no repository in
    /// hand to name.
    ///
    /// For reporting connection state only — real calls go through
    /// [`Self::token`] — and answers for the credential `actor` would
    /// actually present, so one missing row kind can't read as "not connected".
    async fn github_is_usable(&self, actor: &Actor) -> Result<(), GitHostTokenError>;

    /// The App's token, capped by `actor`'s role, that every GitHub write a
    /// Task makes to `owner/repository` is sent with. `Ok(None)` means write
    /// with [`Self::token`]: not an App sign-in, a run-as acting for a person,
    /// or a failed mint. `Forbidden` is a driver below write access or an
    /// owner without the App, where their own token could not write either.
    async fn github_app_write(
        &self,
        _actor: &Actor,
        _owner: &str,
        _repository: &str,
    ) -> Result<Option<AppWriteToken>, GitHostTokenError> {
        Ok(None)
    }

    /// The login App's default installation token, else one per installation,
    /// for reading which repository a GraphQL node belongs to, or GitHub's
    /// public schema; empty with no App. Never send a write with one: no
    /// person's role caps it.
    async fn github_app_lookup_tokens(&self) -> Vec<String> {
        Vec::new()
    }

    /// The git author of commits `actor` makes for `owner/repository`: the
    /// bot of the App when [`Self::github_app_write`] pushes them.
    ///
    /// `Ok(None)` when that push would present `actor`'s own token instead.
    async fn github_app_commit_author(
        &self,
        _actor: &Actor,
        _owner: &str,
        _repository: &str,
    ) -> Result<Option<GitIdentity>, GitHostTokenError> {
        Ok(None)
    }

    /// `user_id`'s `{id}+{login}@users.noreply.github.com`, which GitHub links
    /// to their account whatever emails they have verified; `Ok(None)` when
    /// they have not connected GitHub.
    async fn github_noreply_email(&self, _user_id: &str) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    /// The login `user_id` connected `account` as, recorded when their
    /// credential could read who it belongs to; `Ok(None)` when it could not,
    /// or they have not connected it.
    async fn linked_login(
        &self,
        _user_id: &str,
        _account: &SourceControlAccount,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    /// The first person `attribution` credits who signed in to GitHub as
    /// themselves, as `(user_id, login)`: whom a GitHub write names as the
    /// human behind it. A bot connected through an App installation has no
    /// login of its own and is skipped.
    async fn credited_github_login(
        &self,
        _attribution: &Attribution,
    ) -> Result<Option<(String, String)>, StoreError> {
        Ok(None)
    }
}
