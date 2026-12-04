//! A pull request's replies, reactions and status through its source control
//! driver's `pull_requests` facet: every provider but GitHub, whose own API
//! workflows stay in `moatless-adapter-github-pr`.

use std::sync::Arc;

use moatless_adapter_model::binding::BindingContext;
use moatless_adapter_model::capabilities::{
    Adapter, AdapterBindingReply, AdapterBindingStatus, AdapterInboundPresentation,
    AdapterMessageReply, AdapterOutboundContent, AdapterReactions,
};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::outbound::OutboundReply;
use moatless_ports::identity::GitHostTokenError;
use moatless_ports::source_control::{
    NewInlineComment, PullRequestState, PullRequests, ReactionTarget, SourceControlDriver,
    SourceControlError,
};
use moatless_source_control::{SourceControlDrivers, credit_driver};
use moatless_types::access_control::Actor;
use moatless_types::adapter::{AdapterConnection, AdapterKind, ExternalStatus, TaskBinding};
use moatless_types::attribution::Attribution;
use moatless_types::loops::{LoopContext, SubscriptionMatch};
use moatless_types::pull_request_key::parse_pull_request_key;
use moatless_types::source_control::{PullRequestRef, SourceControlRepo};
use tracing::warn;

use super::external_id::{self, CommentTarget};
use super::reactions::reaction_content;
use super::subject::PullRequestSubject;

/// Pull requests on every host a [`SourceControlDrivers`] registry serves.
pub struct DriverPullRequestAdapter {
    drivers: Arc<SourceControlDrivers>,
}

/// One pull request as one user writes it.
struct Writer {
    pull_request: PullRequestRef,
    repo: SourceControlRepo,
    pulls: Arc<dyn PullRequests>,
    token: String,
    /// The writing user's profile link when the instance bot writes for them.
    credit: Option<String>,
}

impl Writer {
    /// `text` as this writer posts it, naming the user the bot writes for.
    fn body(&self, text: String) -> String {
        credit_driver(&text, self.credit.as_deref())
    }
}

impl DriverPullRequestAdapter {
    pub fn new(drivers: Arc<SourceControlDrivers>) -> Self {
        Self { drivers }
    }

    async fn driver(
        &self,
        pull_request: &PullRequestRef,
    ) -> Result<(Arc<SourceControlDriver>, Arc<dyn PullRequests>), AdapterError> {
        let driver = self
            .drivers
            .for_host(pull_request.provider, &pull_request.host)
            .await
            .map_err(source_control_error)?;
        let pulls = driver.pull_requests.clone().ok_or_else(|| {
            SharedAdapterError::BadRequest(format!(
                "pull requests on {} are not supported yet",
                driver.definition.label
            ))
        })?;
        Ok((driver, pulls))
    }

    /// `pull_request` written as `user_id`: as the instance bot crediting
    /// them when the driver's `write_token` picks it, else with their own
    /// credential.
    async fn writer(
        &self,
        pull_request: PullRequestRef,
        user_id: &str,
    ) -> Result<Writer, AdapterError> {
        let (driver, pulls) = self.driver(&pull_request).await?;
        let repo = pull_request.source_control_repo();
        let actor = Actor::of(user_id);
        let credentials = &driver.credentials;
        let (token, credit) = match credentials
            .write_token(&actor, &repo)
            .await
            .map_err(token_error)?
        {
            Some(bot) => {
                let attribution = Attribution::of_caller(user_id, None, None);
                let credit = match credentials.credited_login(&attribution).await {
                    Ok(login) => login.map(|(_, login)| credentials.profile_link(&login)),
                    Err(error) => {
                        warn!(%error, user_id, "Failed to look up whom a bot reply credits");
                        None
                    }
                };
                (bot.token, credit)
            }
            None => (
                credentials
                    .token(&actor, &repo)
                    .await
                    .map_err(token_error)?,
                None,
            ),
        };
        Ok(Writer {
            pull_request,
            repo,
            pulls,
            token,
            credit,
        })
    }

    async fn post_comment(
        &self,
        binding: &TaskBinding,
        rule: Option<&SubscriptionMatch>,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        let writer = self.binding_writer(binding, rule, message).await?;
        let posted = writer
            .pulls
            .comment(
                &writer.repo,
                writer.pull_request.number,
                &writer.body(body(message)),
                &writer.token,
            )
            .await
            .map_err(source_control_error)?;
        Ok(Some(external_id::issue_comment(
            writer.pull_request.provider,
            posted.id,
        )))
    }

    async fn binding_writer(
        &self,
        binding: &TaskBinding,
        rule: Option<&SubscriptionMatch>,
        message: &OutboundReply,
    ) -> Result<Writer, AdapterError> {
        let subject = PullRequestSubject::from_binding(binding)?;
        let user_id = message
            .author_user_id
            .as_deref()
            .or_else(|| rule.map(SubscriptionMatch::effective_user_id))
            .ok_or_else(|| {
                SharedAdapterError::BadRequest(
                    "a pull request reply needs the Task's owner to write as".into(),
                )
            })?;
        self.writer(subject.pull_request().clone(), user_id).await
    }
}

/// The reply body with the `Moatless task:` footer, which names the Task when
/// the comment's webhook comes back.
fn body(message: &OutboundReply) -> String {
    let mut body = message.text.clone();
    if let Some(footer) = &message.footer {
        body.push_str(footer);
    }
    body
}

fn source_control_error(error: SourceControlError) -> AdapterError {
    match error {
        SourceControlError::Unsupported { .. } | SourceControlError::UnsupportedVersion { .. } => {
            SharedAdapterError::BadRequest(error.to_string()).into()
        }
        other => SharedAdapterError::AdapterApi(other.to_string()).into(),
    }
}

fn token_error(error: GitHostTokenError) -> AdapterError {
    SharedAdapterError::AdapterApi(error.to_string()).into()
}

fn reaction_target(target_external_id: &str) -> Result<ReactionTarget, AdapterError> {
    match external_id::comment_target_from_id(target_external_id) {
        Some(CommentTarget::Issue(id)) => Ok(ReactionTarget::Comment(id)),
        Some(CommentTarget::Review(id)) => Ok(ReactionTarget::InlineComment(id)),
        None => Err(SharedAdapterError::BadRequest(format!(
            "reaction target `{target_external_id}` must be a <provider>:ic:<id> or <provider>:rc:<id> id"
        ))
        .into()),
    }
}

impl Adapter for DriverPullRequestAdapter {
    fn adapter_kind(&self) -> AdapterKind {
        AdapterKind::PullRequest
    }
}

impl AdapterOutboundContent for DriverPullRequestAdapter {
    /// Forgejo stores a comment body as `TEXT`; this leaves room for the footer
    /// as GitHub's limit does.
    fn max_message_length(&self) -> usize {
        65_000
    }
}

#[async_trait::async_trait]
impl AdapterBindingReply for DriverPullRequestAdapter {
    async fn send_reply(
        &self,
        _thread: &BindingContext,
        _config: &LoopContext,
        _message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        Err(SharedAdapterError::BadRequest(
            "pull requests reply through send_reply_for_binding".into(),
        )
        .into())
    }

    async fn send_reply_for_binding(
        &self,
        binding: &TaskBinding,
        _connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        self.post_comment(binding, rule, message).await
    }
}

#[async_trait::async_trait]
impl AdapterMessageReply for DriverPullRequestAdapter {
    /// An inline comment is answered with a new inline comment on its path and
    /// line, since these providers have no in-thread reply
    /// (`Capabilities::reply_in_thread`); anything else, top-level.
    async fn reply_to_message(
        &self,
        binding: &TaskBinding,
        _connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        target_external_id: &str,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        let Some(CommentTarget::Review(comment_id)) =
            external_id::comment_target_from_id(target_external_id)
        else {
            return self.post_comment(binding, rule, message).await;
        };
        let writer = self.binding_writer(binding, rule, message).await?;
        let number = writer.pull_request.number;
        let target = writer
            .pulls
            .inline_comment(&writer.repo, number, None, comment_id, &writer.token)
            .await
            .map_err(source_control_error)?;
        let Some((path, line)) = target.and_then(|c| c.line.map(|line| (c.path, line))) else {
            // A comment on a removed line, or one deleted since, has no line
            // to answer on.
            return self.post_comment(binding, rule, message).await;
        };
        let posted = writer
            .pulls
            .review_comment(
                &writer.repo,
                number,
                &NewInlineComment {
                    path,
                    line,
                    body: writer.body(body(message)),
                },
                &writer.token,
            )
            .await
            .map_err(source_control_error)?;
        Ok(Some(external_id::review_comment(
            writer.pull_request.provider,
            posted.id,
        )))
    }
}

#[async_trait::async_trait]
impl AdapterReactions for DriverPullRequestAdapter {
    async fn add_reaction(
        &self,
        binding: &BindingContext,
        acting_user_id: &str,
        target_external_id: &str,
        emoji: &str,
    ) -> Result<Option<String>, AdapterError> {
        let target = reaction_target(target_external_id)?;
        let content = reaction_content(emoji)?;
        let pull_request = parse_pull_request_key(&binding.subject_key).ok_or_else(|| {
            SharedAdapterError::BadRequest(format!(
                "`{}` names no pull request",
                binding.subject_key
            ))
        })?;
        let writer = self.writer(pull_request, acting_user_id).await?;
        writer
            .pulls
            .react(&writer.repo, target, content, &writer.token)
            .await
            .map_err(source_control_error)?;
        Ok(None)
    }

    async fn remove_reaction(
        &self,
        _binding: &BindingContext,
        _acting_user_id: &str,
        _target_external_id: &str,
        _emoji: &str,
    ) -> Result<(), AdapterError> {
        Err(SharedAdapterError::BadRequest(
            "removing a reaction is supported on GitHub pull requests only".into(),
        )
        .into())
    }
}

#[async_trait::async_trait]
impl AdapterInboundPresentation for DriverPullRequestAdapter {
    fn external_id_aliases(&self, external_id: &str) -> Vec<String> {
        external_id::aliases(external_id)
    }
}

#[async_trait::async_trait]
impl AdapterBindingStatus for DriverPullRequestAdapter {
    fn binding_label_and_url(&self, binding: &TaskBinding) -> (String, Option<String>) {
        let url = binding
            .destination_config
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let label = parse_pull_request_key(&binding.subject_key).map_or_else(
            || binding.subject_key.clone(),
            |pr| format!("{}#{}", pr.repository(), pr.number),
        );
        (label, url)
    }

    fn is_terminal_state_kind(&self, state_kind: &str) -> bool {
        super::subject::TERMINAL_STATE_KINDS.contains(&state_kind)
    }

    async fn fetch_binding_status(
        &self,
        binding: &TaskBinding,
        acting_user: &str,
    ) -> Option<ExternalStatus> {
        let pull_request = parse_pull_request_key(&binding.subject_key)?;
        let read = async {
            let writer = self.writer(pull_request, acting_user).await?;
            writer
                .pulls
                .get(
                    &writer.repo,
                    writer.pull_request.number,
                    Some(&writer.token),
                )
                .await
                .map_err(source_control_error)
        };
        let pr = match read.await {
            Ok(pr) => pr?,
            Err(error) => {
                warn!(binding_id = %binding.id, %error, "Failed to read a pull request's live status");
                return None;
            }
        };
        let state_kind = match pr.state {
            PullRequestState::Open if pr.draft => "draft",
            state => state.as_str(),
        };
        Some(ExternalStatus {
            status: Some(state_kind.to_string()),
            state_kind: Some(state_kind.to_string()),
            raw: serde_json::json!({
                "title": pr.title,
                "url": pr.html_url,
                "state": pr.state.as_str(),
                "merged": pr.state == PullRequestState::Merged,
                "draft": pr.draft,
                "baseRef": pr.base_ref,
                "headRef": pr.head_ref,
            }),
        })
    }
}
