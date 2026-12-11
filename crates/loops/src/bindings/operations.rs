//! The Binding lifecycle, as a caller states it.
//!
//! [`Bindings`] is the one handle on the `task_bindings` table. Every write is
//! an intent — bind a subject to a task, record what arrived, record what the
//! provider now says — and each read is named for the question it answers.
//! [`crate::compose::loop_graph`] builds it.

use std::sync::Arc;

use chrono::Utc;
use moatless_access::{Operation, Place, SourceControlCapability, SourceControlProxy};
use moatless_adapter_model::binding::BindScope;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_core::decision_log::SandboxCaller;
use moatless_types::adapter::{AdapterConnection, AdapterKind, TaskBinding};
use moatless_types::loops::SubscriptionMatch;
use moatless_types::pull_request_key::{PULL_REQUEST_SUBJECT_KIND, parse_pull_request_key};
use moatless_types::source_control::PullRequestRef;

use crate::bindings::dao::{LoopRecentTaskRow, PgTaskBindingDao, TaskBindingInfo};

/// Whether `a` and `b` name one pull request; owner and repository match in
/// any case, as the hosts do.
fn names_one_pull_request(a: &PullRequestRef, b: &PullRequestRef) -> bool {
    a.provider == b.provider
        && a.number == b.number
        && a.host.eq_ignore_ascii_case(&b.host)
        && a.owner.eq_ignore_ascii_case(&b.owner)
        && a.repo.eq_ignore_ascii_case(&b.repo)
}

/// The Binding lifecycle over the private `task_bindings` store.
pub struct Bindings {
    store: Arc<PgTaskBindingDao>,
}

impl Bindings {
    pub(crate) fn new(store: Arc<PgTaskBindingDao>) -> Self {
        Self { store }
    }

    /// One Binding by id.
    pub async fn get(&self, id: &str) -> Result<Option<TaskBinding>, sqlx::Error> {
        self.store.find_by_id(id).await
    }

    /// Every Binding on a subject, oldest first.
    pub async fn for_subject(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Vec<TaskBinding>, sqlx::Error> {
        self.store
            .find_by_subject(adapter_kind, subject_kind, subject_key)
            .await
    }

    /// The active Binding a Task other than `task_id` holds on a subject.
    pub async fn held_by_another(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
        task_id: &str,
    ) -> Result<Option<TaskBinding>, sqlx::Error> {
        Ok(self
            .for_subject(adapter_kind, subject_kind, subject_key)
            .await?
            .into_iter()
            .find(|b| b.is_active() && b.task_id != task_id))
    }

    /// Every active, watching Binding on a subject of `subject_kinds`, oldest
    /// first.
    pub async fn watched(&self, subject_kinds: &[&str]) -> Result<Vec<TaskBinding>, sqlx::Error> {
        self.store.find_watched(subject_kinds).await
    }

    /// Every Binding a Task carries, oldest first.
    pub async fn for_task(&self, task_id: &str) -> Result<Vec<TaskBinding>, sqlx::Error> {
        self.store.find_by_task_id(task_id).await
    }

    /// Whether `task_id` holds an active Binding on `pull_request`, by either
    /// key form [`moatless_types::pull_request_key`] reads.
    pub async fn holds_pull_request(
        &self,
        task_id: &str,
        pull_request: &PullRequestRef,
    ) -> Result<bool, sqlx::Error> {
        Ok(self.for_task(task_id).await?.iter().any(|b| {
            b.is_active()
                && b.subject_kind == PULL_REQUEST_SUBJECT_KIND
                && parse_pull_request_key(&b.subject_key)
                    .is_some_and(|held| names_one_pull_request(&held, pull_request))
        }))
    }

    /// Logs, as `gate`, whether a Sealed `caller` writes to a pull request it
    /// holds; a Trusted caller costs no lookup. The verdict is not enforced.
    pub async fn log_pull_request_write(
        &self,
        caller: Option<&SandboxCaller>,
        gate: &'static str,
        pull_request: &PullRequestRef,
    ) {
        let write = Operation::SourceControlWrite(SourceControlCapability::PullRequests);
        self.log_on_pull_request(caller, gate, write, pull_request)
            .await;
    }

    /// [`Self::log_pull_request_write`] for a read of `pull_request`.
    pub async fn log_pull_request_read(
        &self,
        caller: Option<&SandboxCaller>,
        gate: &'static str,
        pull_request: &PullRequestRef,
    ) {
        let read = Operation::SourceControl(SourceControlProxy::PullRequests);
        self.log_on_pull_request(caller, gate, read, pull_request)
            .await;
    }

    async fn log_on_pull_request(
        &self,
        caller: Option<&SandboxCaller>,
        gate: &'static str,
        operation: Operation,
        pull_request: &PullRequestRef,
    ) {
        let Some(caller) = caller.filter(|c| c.access.is_sealed()) else {
            return;
        };
        let own = self
            .holds_pull_request(&caller.sandbox_id, pull_request)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, gate, "pull request ownership lookup failed");
                false
            });
        let _ = caller.decide_at(gate, operation, Place::PullRequest { own });
    }

    /// The Binding that joins one Task to one subject.
    pub async fn for_task_and_subject(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Option<TaskBinding>, sqlx::Error> {
        self.store
            .find_by_task_id_and_subject(task_id, adapter_kind, subject_kind, subject_key)
            .await
    }

    /// The oldest Binding on a subject whose Task an Adapter event created.
    pub async fn adapter_event_binding(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Option<TaskBinding>, sqlx::Error> {
        self.store
            .find_provider_event_created_for_subject(adapter_kind, subject_kind, subject_key)
            .await
    }

    /// Bindings, active or not, whose `destination_config` holds `field_value`
    /// under `field_name` (e.g. Linear `issue_id`); a caller wanting live ones
    /// checks `active`. An unwhitelisted `field_name` errors.
    pub async fn by_destination_field(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        field_name: &str,
        field_value: &str,
    ) -> Result<Vec<TaskBinding>, sqlx::Error> {
        self.store
            .find_by_destination_field(adapter_kind, subject_kind, field_name, field_value)
            .await
    }

    /// The most recent Tasks a Loop spawned, each with its first Binding.
    pub(crate) async fn recent_for_loop(
        &self,
        loop_id: &str,
        limit: i64,
    ) -> Result<Vec<LoopRecentTaskRow>, sqlx::Error> {
        self.store.find_recent_for_loop(loop_id, limit).await
    }

    /// The Loop label each Binding of these Tasks carries.
    pub(crate) async fn labels_for_tasks(
        &self,
        task_ids: &[String],
    ) -> Result<Vec<TaskBindingInfo>, sqlx::Error> {
        self.store.get_bindings_for_tasks(task_ids).await
    }

    /// Bind a subject to a Task, or fold this identity into the Binding that
    /// already joins the two. `loop_id`, `last_external_event_id`,
    /// `last_event_at` and `scope` only ever move forward, so a re-bind never
    /// drops what an earlier one recorded.
    #[expect(
        clippy::too_many_arguments,
        reason = "ten binding-identity data parameters; there is no port bundle \
                  to hoist, so the width is the binding's own identity"
    )]
    pub async fn bind(
        &self,
        connection: &AdapterConnection,
        subscription: Option<&SubscriptionMatch>,
        task_id: &str,
        provider: &str,
        subject_kind: &str,
        subject_key: &str,
        destination_config: serde_json::Value,
        origin: &str,
        last_external_event_id: Option<String>,
        scope: &BindScope,
    ) -> Result<TaskBinding, AdapterError> {
        let adapter_kind = AdapterKind::parse(provider).ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("unknown adapter kind `{provider}`"))
        })?;
        let now = Utc::now();
        let filter_uid = destination_config
            .get("filter_user_id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let mut metadata = serde_json::Map::from_iter([("filter_user_id".into(), filter_uid)]);
        scope.write_into(&mut metadata);
        let binding = TaskBinding {
            id: format!("ts_{}", uuid::Uuid::new_v4()),
            task_id: task_id.to_string(),
            adapter_kind,
            subject_kind: subject_kind.to_string(),
            subject_key: subject_key.to_string(),
            connection_id: connection.id.clone(),
            loop_id: subscription.map(|r| r.id.clone()),
            destination_config,
            metadata: metadata.into(),
            last_external_event_id,
            origin: origin.to_string(),
            created_at: now,
            last_event_at: now,
            external_status: None,
            external_state_kind: None,
            external_status_raw: None,
            external_review_decision: None,
            external_mergeable_state: None,
            external_status_updated_at: None,
            state: moatless_types::adapter::BindingState::Active,
            watching: true,
        };
        Ok(self.store.upsert(&binding).await?)
    }

    /// Write a Binding whose identity the caller already assembled.
    pub(crate) async fn upsert(&self, row: &TaskBinding) -> Result<TaskBinding, sqlx::Error> {
        self.store.upsert(row).await
    }

    /// Record that an inbound event reached this Binding's Task. An event that
    /// names itself also advances the replay cursor, so context replay can skip
    /// what the agent itself posted; one that does not only bumps
    /// `last_event_at`.
    pub async fn record_inbound_event(
        &self,
        binding: &TaskBinding,
        external_event_id: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        match external_event_id {
            Some(external_event_id) => self.advance_cursor(&binding.id, external_event_id).await,
            None => self.store.touch_last_event(&binding.id).await,
        }
    }

    /// Stamp the latest external id seen on this Binding, and bump
    /// `last_event_at` with it.
    pub(crate) async fn advance_cursor(
        &self,
        id: &str,
        external_event_id: &str,
    ) -> Result<(), sqlx::Error> {
        self.store.touch_cursor(id, external_event_id).await
    }

    /// Record what the provider now says about the connected subject. Leaves
    /// `destination_config` untouched, which [`Self::bind`] would clobber.
    pub async fn record_external_status(
        &self,
        id: &str,
        status: Option<&str>,
        state_kind: Option<&str>,
        raw: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        self.store
            .update_external_status(id, status, state_kind, raw)
            .await
    }

    /// [`Self::record_external_status`], except a key `raw` omits keeps its
    /// persisted value rather than being dropped.
    pub async fn merge_external_status(
        &self,
        id: &str,
        status: Option<&str>,
        state_kind: Option<&str>,
        raw: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        self.store
            .merge_external_status(id, status, state_kind, raw)
            .await
    }

    /// Record the pull request's latest review decision.
    pub async fn record_review_decision(
        &self,
        id: &str,
        review_decision: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        self.store.update_review_decision(id, review_decision).await
    }

    /// Record the pull request's mergeable state.
    pub async fn record_mergeable_state(
        &self,
        id: &str,
        mergeable_state: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        self.store.update_mergeable_state(id, mergeable_state).await
    }

    /// Merge `patch`'s top-level keys into the Binding's `metadata`, for an
    /// Adapter's own state. [`Self::bind`] keeps keys it does not write.
    pub async fn merge_metadata(
        &self,
        id: &str,
        patch: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        self.store.merge_metadata(id, patch).await
    }

    /// Record that this Binding's thread has carried a task-provenance footer,
    /// so later replies in the same thread do not repeat it.
    pub async fn mark_task_link_sent(&self, id: &str) -> Result<(), sqlx::Error> {
        self.store.mark_task_link_sent(id).await
    }

    /// Put the Binding joining this Task to this subject back to routing;
    /// reports whether the row changed.
    ///
    /// [`Bindings::bind`] upserts without touching `active`, so re-binding a
    /// subject a closed Task released ([`Bindings::deactivate_for_task`])
    /// needs this to start routing again.
    pub async fn activate(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<bool, sqlx::Error> {
        self.store
            .activate_for_subject(task_id, adapter_kind, subject_kind, subject_key)
            .await
    }

    /// Set whether this Task's Binding to this subject wakes it. `None` when
    /// the Task is not bound to the subject, else whether the row changed.
    pub async fn set_watching(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
        watching: bool,
    ) -> Result<Option<bool>, sqlx::Error> {
        self.store
            .set_watching_for_subject(task_id, adapter_kind, subject_kind, subject_key, watching)
            .await
    }

    /// Release one subject from a Task, deleting the Binding that joined them;
    /// reports whether a row went. Idempotent: a second call reports `false`.
    ///
    /// The inverse of [`Bindings::bind`], not a single-subject
    /// [`Bindings::deactivate_for_task`]: a later [`Bindings::bind`] starts a
    /// live Binding rather than reviving this one's cursor and status.
    pub async fn unbind(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<bool, sqlx::Error> {
        self.store
            .delete_for_subject(task_id, adapter_kind, subject_kind, subject_key)
            .await
    }

    /// Stop every still-active Binding of a closed Task from routing, and
    /// return how many changed. Idempotent: a second call reports 0.
    pub async fn deactivate_for_task(&self, task_id: &str) -> Result<u64, sqlx::Error> {
        self.store.deactivate_by_task(task_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_types::source_control::{GITHUB_HOST, SourceControlProviderKind};

    fn widgets(number: u64) -> PullRequestRef {
        PullRequestRef {
            provider: SourceControlProviderKind::Github,
            host: GITHUB_HOST.to_string(),
            owner: "Acme".to_string(),
            repo: "Widgets".to_string(),
            number,
        }
    }

    #[test]
    fn a_held_key_in_either_form_names_the_pull_request_in_any_case() {
        for key in ["github:github.com/acme/widgets#7", "acme/widgets#7"] {
            let held = parse_pull_request_key(key).unwrap();
            assert!(names_one_pull_request(&held, &widgets(7)), "{key}");
            assert!(!names_one_pull_request(&held, &widgets(8)), "{key}");
        }
    }
}
