//! The GitHub PR inbound-routing service: the shared pull request router, and
//! the GitHub-only ports its check-run and merge workflows read.

use std::ops::Deref;
use std::sync::Arc;

use moatless_adapter_model::error::AdapterError;
use moatless_adapter_pull_request::config::FilterKey;
use moatless_adapter_pull_request::router::PullRequestRouter;
use moatless_adapter_pull_request::subject::PullRequestSubject;
use moatless_types::adapter::{AdapterConnection, InboundMessage};
use moatless_types::loops::SubscriptionMatch;

use super::adapter::GithubPrAdapter;
use super::check_run_trigger::TriggerWorkspaces;

/// Constructed-once inbound-routing service for the GitHub PR adapter.
pub struct GithubPrInboundRouter {
    shared: Arc<PullRequestRouter>,
    /// Finds or creates the Workspace a check-run trigger's Task runs in.
    pub(super) trigger_workspaces: Arc<dyn TriggerWorkspaces>,
    /// The concrete adapter — `Some` when GitHub PR is configured. Source of
    /// the merge / post-merge credential and the pickup reaction.
    pub(super) adapter: Option<Arc<GithubPrAdapter>>,
}

impl GithubPrInboundRouter {
    pub fn new(
        shared: Arc<PullRequestRouter>,
        trigger_workspaces: Arc<dyn TriggerWorkspaces>,
        adapter: Option<Arc<GithubPrAdapter>>,
    ) -> Self {
        Self {
            shared,
            trigger_workspaces,
            adapter,
        }
    }

    /// [`PullRequestRouter::route_event`], then the pickup it reports shown
    /// on the pull request.
    pub(super) async fn route_event(
        &self,
        connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        filter: &FilterKey,
        msg: InboundMessage,
    ) -> Result<(), AdapterError> {
        let subject = PullRequestSubject::from_thread_properties(&msg.thread_properties)?;
        let pickup = self
            .shared
            .route_event(connection, rule, filter, msg)
            .await?;
        if let (Some(pickup), Some(rule)) = (pickup, rule) {
            self.announce_pickup(rule, &subject, &pickup).await;
        }
        Ok(())
    }
}

impl Deref for GithubPrInboundRouter {
    type Target = PullRequestRouter;

    fn deref(&self) -> &PullRequestRouter {
        &self.shared
    }
}
