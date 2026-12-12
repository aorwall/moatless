//! The Binding domain's implementations of the read seams it answers.
//!
//! An Adapter that only *asks about* Bindings reads [`BindingProbe`]
//! (`moatless_adapter_model::binding`); [`BindingDirectory`] answers it over
//! the Binding handle it holds. An Adapter that *drives* the lifecycle —
//! `adapter-github-pr`, `adapter-linear` — holds [`Bindings`] itself instead.
//! The Task band, below this crate, reaches Binding through
//! `moatless_tasks::task::bindings::TaskBindings`, implemented at the bottom of
//! this file.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_adapter_model::binding::BindingProbe;
use moatless_api_schemas::bindings::TaskBindingSummary;
use moatless_tasks::action::ports::TaskSlackConversations;
use moatless_tasks::task::bindings::TaskBindings;
use moatless_types::action_notice::SlackConversation;
use moatless_types::adapter::{AdapterKind, TaskBinding};
use moatless_types::store::StoreError;

use crate::bindings::operations::Bindings;
use crate::loops::dao::LoopDao;

/// The Binding store and the Loops that label its rows, behind the two seams a
/// crate that does not drive the Binding lifecycle reads: [`BindingProbe`] and
/// [`TaskBindings`].
pub struct BindingDirectory {
    bindings: Arc<Bindings>,
    loops: Arc<LoopDao>,
}

impl BindingDirectory {
    pub(crate) fn new(bindings: Arc<Bindings>, loops: Arc<LoopDao>) -> Self {
        Self { bindings, loops }
    }

    async fn on_subject(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Vec<TaskBinding>, StoreError> {
        self.bindings
            .for_subject(adapter_kind, subject_kind, subject_key)
            .await
            .map_err(|e| {
                StoreError::with_source(format!("read bindings on {adapter_kind}:{subject_key}"), e)
            })
    }
}

#[async_trait]
impl BindingProbe for BindingDirectory {
    async fn is_bound(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<bool, StoreError> {
        Ok(!self
            .on_subject(adapter_kind, subject_kind, subject_key)
            .await?
            .is_empty())
    }

    async fn is_actively_bound(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<bool, StoreError> {
        Ok(self
            .on_subject(adapter_kind, subject_kind, subject_key)
            .await?
            .iter()
            .any(TaskBinding::is_active))
    }
}

#[async_trait]
impl TaskBindings for BindingDirectory {
    async fn summaries(&self, task_id: &str) -> Result<Vec<TaskBindingSummary>, StoreError> {
        let bindings =
            self.bindings.for_task(task_id).await.map_err(|e| {
                StoreError::with_source(format!("read bindings on task {task_id}"), e)
            })?;

        let mut summaries = Vec::with_capacity(bindings.len());
        for binding in &bindings {
            // A Loop that cannot be read labels the Binding from itself rather
            // than dropping it: the Binding is what the caller asked about.
            let subscription = match binding.loop_id.as_deref() {
                Some(loop_id) => self
                    .loops
                    .find_subscription_by_id(loop_id)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            summaries.push(summarize(binding, subscription.as_ref()));
        }
        Ok(summaries)
    }

    async fn list_summaries(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, Vec<TaskBindingSummary>>, StoreError> {
        let rows = self
            .bindings
            .labels_for_tasks(task_ids)
            .await
            .map_err(|e| StoreError::with_source("batch read task bindings", e))?;

        let mut out: HashMap<String, Vec<TaskBindingSummary>> = HashMap::new();
        for row in rows {
            out.entry(row.task_id)
                .or_default()
                .push(TaskBindingSummary {
                    loop_id: row.loop_id,
                    adapter_kind: moatless_types::adapter::AdapterKind::parse_or_webhook(
                        &row.adapter_kind,
                    ),
                    source_id: row.source_id,
                    source_name: row.source_name,
                    external_thread_id: None,
                    subject_key: None,
                    binding_id: None,
                    origin: None,
                    last_event_at: None,
                });
        }
        Ok(out)
    }

    async fn deactivate_for_task(&self, task_id: &str) -> Result<u64, StoreError> {
        self.bindings
            .deactivate_for_task(task_id)
            .await
            .map_err(|e| {
                StoreError::with_source(format!("deactivate bindings on task {task_id}"), e)
            })
    }
}

#[async_trait]
impl TaskSlackConversations for BindingDirectory {
    async fn of_task(&self, task_id: &str) -> Result<Vec<SlackConversation>, StoreError> {
        let mut bindings =
            self.bindings.for_task(task_id).await.map_err(|e| {
                StoreError::with_source(format!("read bindings on task {task_id}"), e)
            })?;
        bindings.sort_by_key(|binding| std::cmp::Reverse(binding.last_event_at));
        Ok(bindings.iter().filter_map(slack_conversation).collect())
    }
}

/// The Slack conversation an active Slack thread or Task Room Binding holds.
/// Reads the `destination_config` keys `adapter-slack`'s `subject.rs` writes.
fn slack_conversation(binding: &TaskBinding) -> Option<SlackConversation> {
    if binding.adapter_kind != AdapterKind::Slack || !binding.is_active() {
        return None;
    }
    let field = |key: &str| {
        binding
            .destination_config
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(String::from)
    };
    let thread_ts = match binding.subject_kind.as_str() {
        "slack_thread" => Some(field("thread_ts")?),
        "slack_channel" => None,
        _ => return None,
    };
    Some(SlackConversation {
        connection: binding.connection_id.clone(),
        channel: field("channel")?,
        thread_ts,
    })
}

/// One Binding as the API presents it, labelled by the Loop that owns it.
fn summarize(
    binding: &TaskBinding,
    subscription: Option<&moatless_types::loops::SubscriptionMatch>,
) -> TaskBindingSummary {
    let source_id = subscription.map_or_else(
        || binding.subject_key.clone(),
        |subscription| subscription.source_matcher.clone(),
    );
    let field = |key: &str| binding.destination_config.get(key);
    let external_thread_id = match binding.adapter_kind {
        AdapterKind::Github | AdapterKind::Forgejo | AdapterKind::PullRequest => field("pr_number")
            .and_then(serde_json::Value::as_u64)
            .map(|n| n.to_string()),
        AdapterKind::Slack => field("thread_ts")
            .and_then(serde_json::Value::as_str)
            .map(String::from),
        AdapterKind::Linear => field("issue_id")
            .and_then(serde_json::Value::as_str)
            .map(String::from),
        AdapterKind::Webhook => None,
    };

    TaskBindingSummary {
        loop_id: subscription.map_or_default(|subscription| subscription.id.clone()),
        adapter_kind: binding.adapter_kind,
        source_id: source_id.clone(),
        source_name: Some(source_id),
        external_thread_id,
        subject_key: Some(binding.subject_key.clone()),
        binding_id: Some(binding.id.clone()),
        origin: Some(binding.origin.clone()),
        last_event_at: Some(binding.last_event_at.to_rfc3339()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(adapter_kind: AdapterKind, destination_config: serde_json::Value) -> TaskBinding {
        let now = chrono::Utc::now();
        TaskBinding {
            id: "ts_1".to_string(),
            task_id: "task_1".to_string(),
            adapter_kind,
            subject_kind: "pull_request".to_string(),
            subject_key: "key".to_string(),
            connection_id: "conn_1".to_string(),
            loop_id: None,
            destination_config,
            metadata: serde_json::json!({}),
            last_external_event_id: None,
            origin: "test".to_string(),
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
        }
    }

    #[test]
    fn every_threaded_adapter_reports_its_thread_id() {
        let pr = serde_json::json!({"owner": "o", "repo": "r", "pr_number": 7});
        for kind in [
            AdapterKind::Github,
            AdapterKind::Forgejo,
            AdapterKind::PullRequest,
        ] {
            let summary = summarize(&binding(kind, pr.clone()), None);
            assert_eq!(summary.external_thread_id.as_deref(), Some("7"), "{kind}");
        }
        let slack = binding(AdapterKind::Slack, serde_json::json!({"thread_ts": "1.2"}));
        assert_eq!(
            summarize(&slack, None).external_thread_id.as_deref(),
            Some("1.2")
        );
        let linear = binding(
            AdapterKind::Linear,
            serde_json::json!({"issue_id": "iss-1"}),
        );
        assert_eq!(
            summarize(&linear, None).external_thread_id.as_deref(),
            Some("iss-1")
        );
    }

    #[test]
    fn a_task_is_in_slack_only_where_an_active_slack_thread_or_room_binding_puts_it() {
        let mut thread = binding(
            AdapterKind::Slack,
            serde_json::json!({"channel": "C0ALERTS1", "thread_ts": "1.2", "ts": "1.3"}),
        );
        thread.subject_kind = "slack_thread".to_string();
        assert_eq!(
            slack_conversation(&thread),
            Some(SlackConversation {
                connection: "conn_1".to_string(),
                channel: "C0ALERTS1".to_string(),
                thread_ts: Some("1.2".to_string()),
            })
        );
        let mut room = binding(
            AdapterKind::Slack,
            serde_json::json!({"channel": "C0ROOM001", "team_id": "T1"}),
        );
        room.subject_kind = "slack_channel".to_string();
        assert_eq!(
            slack_conversation(&room).map(|c| (c.channel, c.thread_ts)),
            Some(("C0ROOM001".to_string(), None))
        );

        let mut ended = thread.clone();
        ended.state = moatless_types::adapter::BindingState::Inactive { at: None };
        let mut no_thread = thread.clone();
        no_thread.destination_config = serde_json::json!({"channel": "C0ALERTS1"});
        let pull_request = binding(
            AdapterKind::Github,
            serde_json::json!({"channel": "C0ALERTS1", "thread_ts": "1.2"}),
        );
        for other in [ended, no_thread, pull_request] {
            assert_eq!(slack_conversation(&other), None);
        }
    }
}
