//! The pull request inbound-routing service.
//!
//! Everything a pull request webhook does after admission reads a wide set of
//! task, routing, message, and binding ports — not adapter infrastructure,
//! so they don't belong on an adapter or threaded through delivery closures.
//!
//! Built once at compose from the composition root's ports; every port here
//! is a downward edge, not the upward reach into `AppState`.

use std::sync::Arc;

use moatless_adapter_model::connections::ConnectionLookup;
use moatless_adapter_model::loops::LoopReader;
use moatless_loops::bindings::operations::Bindings;
use moatless_loops::bindings::runtime::RoutingService;
use moatless_ports::identity::ProviderIdentityLink;
use moatless_ports::task::MessageAcceptor;
use moatless_ports::task::RelationRecorder;
use moatless_ports::task::TaskFinisher;
use moatless_ports::task::TaskOpener;
use moatless_ports::task::TaskReader;

use moatless_adapter_model::capabilities::AdapterInboundPresentation;

/// Constructed-once inbound-routing service for pull request events. Holds
/// the downward ports the delivery handlers read; see the module doc.
pub struct PullRequestRouter {
    /// Per-provider connection records — resolves a delivery to its connection.
    pub adapter_connections: Arc<dyn ConnectionLookup>,
    /// Subscription/trigger lookup — resolves a delivery to its trigger.
    pub loops: Arc<dyn LoopReader>,
    /// Task↔subject bindings — selection, upsert, sibling guard, cursor bumps.
    pub task_bindings: Arc<Bindings>,
    /// Resolves an inbound GitHub handle to the system user it belongs to.
    pub users: Arc<dyn ProviderIdentityLink>,
    /// Generic fan-out + external-id aliasing.
    pub routing: Arc<RoutingService>,
    /// Records the related-to relation on review-task spawn.
    pub task_relations: Arc<dyn RelationRecorder>,
    /// Task rows — the close pre-check (already-closed / not-found skip).
    pub tasks: Arc<dyn TaskReader>,
    /// The shared task-creation spine (review-task spawn).
    pub task_creation: Arc<dyn TaskOpener>,
    /// Delivers the PR-close notice into a bound task's chat.
    pub message_send: Arc<dyn MessageAcceptor>,
    /// Terminal close (update Closed → remove sandbox → deactivate → publish),
    /// which [`close_subject`](Self::close_subject) delegates to with an
    /// enriched close event.
    pub task_closer: Arc<dyn TaskFinisher>,
    /// The reply instructions a Task a loop opens starts with; `None` when no
    /// pull request adapter is configured.
    pub presentation: Option<Arc<dyn AdapterInboundPresentation>>,
}

impl PullRequestRouter {
    /// Wire the router from the composition root's ports.
    #[expect(
        clippy::too_many_arguments,
        reason = "the inbound-routing substrate is genuinely wide — eleven downward ports the delivery handlers read. Bundling them into a sub-struct would only shuffle the same fields behind a one-use type; the width is paid once here at construction rather than threaded through register, every delivery closure, and every handler, which is the whole point of a constructed-once service."
    )]
    pub fn new(
        adapter_connections: Arc<dyn ConnectionLookup>,
        loops: Arc<dyn LoopReader>,
        task_bindings: Arc<Bindings>,
        users: Arc<dyn ProviderIdentityLink>,
        routing: Arc<RoutingService>,
        task_relations: Arc<dyn RelationRecorder>,
        tasks: Arc<dyn TaskReader>,
        task_creation: Arc<dyn TaskOpener>,
        message_send: Arc<dyn MessageAcceptor>,
        task_closer: Arc<dyn TaskFinisher>,
        presentation: Option<Arc<dyn AdapterInboundPresentation>>,
    ) -> Self {
        Self {
            adapter_connections,
            loops,
            task_bindings,
            users,
            routing,
            task_relations,
            tasks,
            task_creation,
            message_send,
            task_closer,
            presentation,
        }
    }
}
