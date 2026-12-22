//! Records the commits a push put on a GitHub branch as its Task's own, so
//! their `synchronize` webhook is not delivered back to the Task.

use std::sync::Arc;

use moatless_adapter_github_pr::own_event::{self, Made};
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_types::source_control::SourceControlProviderKind;

/// Claims commits on one github.com repository for one Task.
///
/// Claim a commit only once the host reports the ref update that carries it:
/// the client's command list alone would let a sandbox claim any commit, and
/// so keep another author's push from the Tasks that should hear it.
#[derive(Clone)]
pub(super) struct PushClaim {
    pub(super) own_events: Arc<OwnEvents>,
    pub(super) task_id: String,
    pub(super) owner: String,
    pub(super) repo: String,
}

impl PushClaim {
    pub(super) async fn claim(&self, sha: &str) {
        self.own_events
            .record_best_effort(
                &self.task_id,
                own_event::event(
                    SourceControlProviderKind::Github,
                    &self.owner,
                    &self.repo,
                    &Made::Push(sha.to_string()),
                ),
            )
            .await;
    }
}
