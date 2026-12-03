//! The one Adapter registered for pull requests, handing each call to its
//! provider's implementation by the pull request it names.

use std::collections::HashMap;
use std::sync::Arc;

use moatless_adapter_model::binding::BindingContext;
use moatless_adapter_model::capabilities::{
    Adapter, AdapterBindingReply, AdapterBindingStatus, AdapterInboundPresentation,
    AdapterMessageReply, AdapterOutboundContent, AdapterReactions,
};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::outbound::OutboundReply;
use moatless_adapter_model::registry::Adapters;
use moatless_types::adapter::{
    AdapterConnection, AdapterKind, ExternalStatus, InboundMessage, TaskBinding,
};
use moatless_types::loops::{LoopContext, SubscriptionMatch};
use moatless_types::pull_request_key::parse_pull_request_key;
use moatless_types::source_control::SourceControlProviderKind;

use super::subject::PullRequestSubject;

/// What one provider implements of a pull request Adapter.
#[derive(Clone)]
pub struct ProviderPullRequests {
    binding_reply: Arc<dyn AdapterBindingReply>,
    message_reply: Arc<dyn AdapterMessageReply>,
    reactions: Arc<dyn AdapterReactions>,
    presentation: Arc<dyn AdapterInboundPresentation>,
    status: Arc<dyn AdapterBindingStatus>,
}

impl ProviderPullRequests {
    pub fn of<T>(provider: Arc<T>) -> Self
    where
        T: AdapterBindingReply
            + AdapterMessageReply
            + AdapterReactions
            + AdapterInboundPresentation
            + AdapterBindingStatus
            + 'static,
    {
        Self {
            binding_reply: provider.clone(),
            message_reply: provider.clone(),
            reactions: provider.clone(),
            presentation: provider.clone(),
            status: provider,
        }
    }
}

/// Every provider's pull requests behind [`AdapterKind::PullRequest`].
///
/// Connections stay one kind per provider (`github`, `forgejo`), so this
/// answers to each provider's connection key; GitHub's is the primary one,
/// which every Subscription written before other providers names.
pub struct PullRequestAdapter {
    providers: HashMap<SourceControlProviderKind, ProviderPullRequests>,
}

impl PullRequestAdapter {
    /// `github` serves GitHub; `others` the providers whose drivers serve
    /// pull requests.
    pub fn new(
        github: ProviderPullRequests,
        others: impl IntoIterator<Item = (SourceControlProviderKind, ProviderPullRequests)>,
    ) -> Self {
        let mut providers: HashMap<_, _> = others.into_iter().collect();
        providers.insert(SourceControlProviderKind::Github, github);
        Self { providers }
    }

    /// Register this Adapter's capabilities under [`AdapterKind::PullRequest`].
    pub fn register_into(self: Arc<Self>, adapters: &mut Adapters) {
        let kind = AdapterKind::PullRequest;
        adapters.register_trait_object(self.clone());
        adapters.register_binding_reply(self.clone());
        adapters.register_message_reply(self.clone());
        adapters.register_reactions(self.clone());
        adapters.register_inbound_presentation(kind, self.clone());
        adapters.register_binding_status(kind, self);
    }

    fn provider(
        &self,
        kind: SourceControlProviderKind,
    ) -> Result<&ProviderPullRequests, AdapterError> {
        self.providers.get(&kind).ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("pull requests on {kind} are not supported"))
                .into()
        })
    }

    fn github(&self) -> &ProviderPullRequests {
        &self.providers[&SourceControlProviderKind::Github]
    }

    /// The provider a subject key names; a legacy `owner/repo#N` key is
    /// GitHub's.
    fn by_subject_key(&self, subject_key: &str) -> Result<&ProviderPullRequests, AdapterError> {
        let kind = parse_pull_request_key(subject_key)
            .map_or(SourceControlProviderKind::Github, |pr| pr.provider);
        self.provider(kind)
    }

    /// The provider an external id is led by; GitHub's for one led by none.
    fn by_external_id(&self, external_id: &str) -> &ProviderPullRequests {
        external_id
            .split_once(':')
            .and_then(|(prefix, _)| prefix.parse::<SourceControlProviderKind>().ok())
            .and_then(|kind| self.providers.get(&kind))
            .unwrap_or_else(|| self.github())
    }

    fn by_message(&self, msg: &InboundMessage) -> &ProviderPullRequests {
        PullRequestSubject::parse(&msg.thread_properties)
            .ok()
            .and_then(|subject| self.providers.get(&subject.provider()))
            .unwrap_or_else(|| self.github())
    }
}

impl Adapter for PullRequestAdapter {
    fn adapter_kind(&self) -> AdapterKind {
        AdapterKind::PullRequest
    }

    fn connection_provider_key(&self) -> &'static str {
        SourceControlProviderKind::Github.as_str()
    }

    fn connection_provider_keys(&self) -> Vec<&'static str> {
        let mut keys = vec![self.connection_provider_key()];
        keys.extend(
            self.providers
                .keys()
                .map(|kind| kind.as_str())
                .filter(|key| *key != self.connection_provider_key()),
        );
        keys
    }
}

impl AdapterOutboundContent for PullRequestAdapter {
    fn max_message_length(&self) -> usize {
        self.providers
            .values()
            .map(|p| p.binding_reply.max_message_length())
            .min()
            .unwrap_or(65_000)
    }
}

#[async_trait::async_trait]
impl AdapterBindingReply for PullRequestAdapter {
    async fn send_reply(
        &self,
        thread: &BindingContext,
        config: &LoopContext,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        self.by_subject_key(&thread.subject_key)?
            .binding_reply
            .send_reply(thread, config, message)
            .await
    }

    async fn send_reply_for_binding(
        &self,
        binding: &TaskBinding,
        connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        self.by_subject_key(&binding.subject_key)?
            .binding_reply
            .send_reply_for_binding(binding, connection, rule, message)
            .await
    }
}

#[async_trait::async_trait]
impl AdapterMessageReply for PullRequestAdapter {
    async fn reply_to_message(
        &self,
        binding: &TaskBinding,
        connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        target_external_id: &str,
        message: &OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        self.by_subject_key(&binding.subject_key)?
            .message_reply
            .reply_to_message(binding, connection, rule, target_external_id, message)
            .await
    }
}

#[async_trait::async_trait]
impl AdapterReactions for PullRequestAdapter {
    async fn add_reaction(
        &self,
        binding: &BindingContext,
        acting_user_id: &str,
        target_external_id: &str,
        emoji: &str,
    ) -> Result<Option<String>, AdapterError> {
        self.by_subject_key(&binding.subject_key)?
            .reactions
            .add_reaction(binding, acting_user_id, target_external_id, emoji)
            .await
    }

    async fn remove_reaction(
        &self,
        binding: &BindingContext,
        acting_user_id: &str,
        target_external_id: &str,
        emoji: &str,
    ) -> Result<(), AdapterError> {
        self.by_subject_key(&binding.subject_key)?
            .reactions
            .remove_reaction(binding, acting_user_id, target_external_id, emoji)
            .await
    }
}

#[async_trait::async_trait]
impl AdapterInboundPresentation for PullRequestAdapter {
    fn external_id_aliases(&self, external_id: &str) -> Vec<String> {
        self.by_external_id(external_id)
            .presentation
            .external_id_aliases(external_id)
    }

    fn names_producer(&self, external_id: &str) -> bool {
        self.by_external_id(external_id)
            .presentation
            .names_producer(external_id)
    }

    fn inbound_message_prefix(&self, msg: &InboundMessage) -> Option<String> {
        self.by_message(msg)
            .presentation
            .inbound_message_prefix(msg)
    }

    /// GitHub's notes, plus a section for each other provider's differences:
    /// a Task's prompt is written before it knows which provider it serves.
    async fn reply_instructions(&self) -> Option<String> {
        let mut notes = self.github().presentation.reply_instructions().await;
        if self.providers.len() > 1 {
            let other = "\n\n## Pull requests on other hosts (Forgejo)\n\
                 - Read and write them with `moat pr` (`moat pr view <number>`, \
                   `moat pr comment <number> --body \"…\"`), not `moat gh`.\n\
                 - Forgejo has no threaded replies: `moat messages reply` to an \
                   inline comment posts a new inline comment on the same file \
                   and line, and threads cannot be resolved.";
            notes = Some(notes.unwrap_or_default() + other);
        }
        notes
    }

    fn thread_reply_hint(&self, msg: &InboundMessage) -> Option<String> {
        self.by_message(msg).presentation.thread_reply_hint(msg)
    }

    async fn fetch_context(
        &self,
        thread: &BindingContext,
        config: &LoopContext,
        limit: usize,
        exclude_external_ids: &[String],
    ) -> Result<Option<String>, AdapterError> {
        self.by_subject_key(&thread.subject_key)?
            .presentation
            .fetch_context(thread, config, limit, exclude_external_ids)
            .await
    }
}

#[async_trait::async_trait]
impl AdapterBindingStatus for PullRequestAdapter {
    fn binding_status_key(&self, binding: &TaskBinding) -> Option<String> {
        self.by_subject_key(&binding.subject_key)
            .ok()?
            .status
            .binding_status_key(binding)
    }

    fn binding_label_and_url(&self, binding: &TaskBinding) -> (String, Option<String>) {
        match self.by_subject_key(&binding.subject_key) {
            Ok(provider) => provider.status.binding_label_and_url(binding),
            Err(_) => (binding.subject_key.clone(), None),
        }
    }

    /// Both providers name a finished pull request `merged` or `closed`.
    fn is_terminal_state_kind(&self, state_kind: &str) -> bool {
        self.github().status.is_terminal_state_kind(state_kind)
    }

    fn persisted_status_is_complete(&self, binding: &TaskBinding) -> bool {
        self.by_subject_key(&binding.subject_key)
            .is_ok_and(|provider| provider.status.persisted_status_is_complete(binding))
    }

    async fn fetch_binding_status(
        &self,
        binding: &TaskBinding,
        acting_user: &str,
    ) -> Option<ExternalStatus> {
        self.by_subject_key(&binding.subject_key)
            .ok()?
            .status
            .fetch_binding_status(binding, acting_user)
            .await
    }
}
