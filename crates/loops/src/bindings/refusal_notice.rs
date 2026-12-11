//! The notice a Loop firing that opened no Task posts on the subject that
//! fired it, so the person who asked sees why rather than silence.

use std::time::Duration;

use chrono::Utc;
use moatless_adapter_model::outbound::OutboundReply;
use moatless_types::adapter::AdapterConnection;
use moatless_types::adapter::TaskBinding;
use moatless_types::loops::SubscriptionMatch;
use moka::future::Cache;
use tracing::{info, warn};

use super::runtime::RoutingService;

/// How long one subject of one Loop gets no second notice: an edited message
/// or a webhook retry fires again, and each would otherwise post.
const QUIET: Duration = Duration::from_mins(10);

/// Most characters of the refusal reason a notice quotes.
const MAX_REASON_CHARS: usize = 300;

/// The subjects that got a notice within [`QUIET`], by `(loop, subject)`.
pub(crate) struct RefusalNotices(Cache<(String, String), ()>);

impl Default for RefusalNotices {
    fn default() -> Self {
        Self(
            Cache::builder()
                .time_to_live(QUIET)
                .max_capacity(10_000)
                .build(),
        )
    }
}

impl RefusalNotices {
    /// Whether `subject_key` of `loop_id` may get a notice now; true at most
    /// once per [`QUIET`].
    async fn first(&self, loop_id: &str, subject_key: &str) -> bool {
        let key = (loop_id.to_string(), subject_key.to_string());
        self.0.entry(key).or_insert(()).await.is_fresh()
    }

    /// Give back the slot [`Self::first`] took, for a notice that was not
    /// posted, so the next refusal tries again.
    async fn release(&self, loop_id: &str, subject_key: &str) {
        self.0
            .invalidate(&(loop_id.to_string(), subject_key.to_string()))
            .await;
    }
}

/// The subject a refused firing came from.
pub struct RefusedSubject<'a> {
    pub adapter_label: &'a str,
    pub subject_kind: &'a str,
    pub subject_key: &'a str,
    pub destination_config: &'a serde_json::Value,
}

impl RoutingService {
    /// Post on `subject` that `subscription` opened no Task, and `reason`.
    ///
    /// Best effort, as the Loop's run-as identity: a failure is logged, since
    /// the firing is already refused and a retry would refuse it again.
    pub async fn tell_refused(
        &self,
        connection: &AdapterConnection,
        subscription: &SubscriptionMatch,
        subject: RefusedSubject<'_>,
        reason: &str,
    ) {
        if !self
            .refusal_notices
            .first(&subscription.id, subject.subject_key)
            .await
        {
            return;
        }
        let release = || {
            self.refusal_notices
                .release(&subscription.id, subject.subject_key)
        };
        let Some(adapters) = self.adapters.as_deref() else {
            release().await;
            return;
        };
        let provider = match adapters.outbound_for_binding_reply_by_name(subject.adapter_label) {
            Ok(provider) => provider,
            Err(error) => {
                warn!(loop_id = %subscription.id, adapter = subject.adapter_label, %error, "No outbound reply to tell a subject its Loop firing was refused");
                release().await;
                return;
            }
        };
        let reply = OutboundReply {
            text: refusal_text(&subscription.name, reason),
            provenance: None,
            footer: None,
            author_user_id: subscription.run_as_user_id.clone(),
            is_error: true,
            files: Vec::new(),
            presentation: None,
        };
        let binding = transient_binding(connection, subscription, &subject);
        match provider
            .send_reply_for_binding(&binding, connection, Some(subscription), &reply)
            .await
        {
            Ok(_) => {
                info!(loop_id = %subscription.id, subject_key = subject.subject_key, "Told a subject its Loop firing was refused");
            }
            Err(error) => {
                warn!(loop_id = %subscription.id, subject_key = subject.subject_key, %error, "Failed to tell a subject its Loop firing was refused");
                release().await;
            }
        }
    }
}

/// The notice's text: the Loop and the refusal, cut to [`MAX_REASON_CHARS`].
pub(crate) fn refusal_text(loop_name: &str, reason: &str) -> String {
    let reason = reason.trim();
    let mut quoted: String = reason.chars().take(MAX_REASON_CHARS).collect();
    if quoted.len() < reason.len() {
        quoted.push('…');
    }
    format!(
        "Moatless could not start the `{loop_name}` task for this: {}",
        quoted.replace('\n', " ")
    )
}

/// A binding no row backs, naming the subject a reply goes to. Never
/// persisted: no Task exists to own it.
fn transient_binding(
    connection: &AdapterConnection,
    subscription: &SubscriptionMatch,
    subject: &RefusedSubject<'_>,
) -> TaskBinding {
    let now = Utc::now();
    TaskBinding {
        id: String::new(),
        task_id: String::new(),
        adapter_kind: connection.adapter_kind,
        subject_kind: subject.subject_kind.to_string(),
        subject_key: subject.subject_key.to_string(),
        connection_id: connection.id.clone(),
        loop_id: Some(subscription.id.clone()),
        destination_config: subject.destination_config.clone(),
        metadata: serde_json::json!({}),
        last_external_event_id: None,
        origin: String::new(),
        created_at: now,
        last_event_at: now,
        external_status: None,
        external_state_kind: None,
        external_status_raw: None,
        external_review_decision: None,
        external_mergeable_state: None,
        external_status_updated_at: None,
        state: moatless_types::adapter::BindingState::Inactive { at: None },
        watching: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notice_names_the_loop_and_cuts_a_long_reason_to_one_line() {
        let text = refusal_text(
            "triage",
            "loop l1: policy `unattended-prod` is not defined\nfix LOOP.md",
        );
        assert_eq!(
            text,
            "Moatless could not start the `triage` task for this: loop l1: policy \
             `unattended-prod` is not defined fix LOOP.md"
        );
        let long = refusal_text("triage", &"x".repeat(1000));
        assert!(long.ends_with('…'));
        assert!(long.chars().count() < 400);
    }

    #[tokio::test]
    async fn a_subject_gets_one_notice_per_quiet_window_unless_it_was_not_posted() {
        let notices = RefusalNotices::default();
        assert!(notices.first("l1", "s1").await);
        assert!(!notices.first("l1", "s1").await);
        assert!(notices.first("l1", "s2").await);
        assert!(notices.first("l2", "s1").await);
        notices.release("l1", "s1").await;
        assert!(notices.first("l1", "s1").await);
    }
}
