//! A driver's [`PullRequestEvent`] as what its bound Tasks hear: a message,
//! or the pull request closing.
//!
//! GitHub's webhook still builds its messages in `moatless-adapter-github-pr`;
//! this is the path for every provider whose `events` facet normalizes.

use std::fmt::Write as _;

use moatless_ports::source_control::{CiRun, PullRequestEvent, PullRequestEventKind, ReviewState};
use moatless_types::adapter::{AdapterKind, Audience, InboundMessage};
use moatless_types::loops::SubscriptionMatch;
use tracing::warn;

use moatless_adapter_model::error::AdapterError;
use moatless_types::adapter::AdapterConnection;

use super::config::{
    CHECK_RUN_TRIGGER, CreateOn, FilterKey, GithubPrRuleConfig, MERGE_CONFLICT, POST_MERGE,
    inbound_event,
};
use super::router::PullRequestRouter;
use super::routing::{Pickup, PrCloseInfo, delivery_only_rule};
use super::subject::PullRequestSubject;
use super::text::{
    CiRunText, ReviewCommentText, ci_run_text, issue_comment_text, pr_opened_text,
    review_comment_text,
};
use super::{external_id, reply_keys};
use moatless_loops::bindings::refusal_notice::RefusedSubject;

/// What one [`PullRequestEvent`] does to the Tasks bound to its pull request.
#[derive(Debug)]
pub enum Inbound {
    Message {
        message: Box<InboundMessage>,
        filter: FilterKey,
    },
    Close(PrCloseInfo),
    /// Nothing a bound Task is told about.
    Ignore,
}

/// A conclusion a CI run reports nothing about the change by: a run cancelled
/// by hand or by a newer push.
fn says_nothing(conclusion: &str) -> bool {
    matches!(conclusion, "cancelled" | "skipped")
}

/// What a finished CI run does under `rule`: opens the loop's Task when it is
/// the loop's trigger, and tells the Task that wrote the change of a failure,
/// on its head or on the base branch after the merge, and of a pass only
/// under `notify_on_success`.
/// `None` for a run nobody is told about.
fn ci_run_event(
    rule: &SubscriptionMatch,
    subject: &PullRequestSubject,
    ci: &CiRun,
) -> Option<(String, &'static str, Audience)> {
    let config = GithubPrRuleConfig::from_rule(rule);
    if !ci.post_merge
        && !rule.is_delivery_only()
        && config.create_on == CreateOn::CheckRun
        && config.check_run.matches_ci(&ci.name, &ci.conclusion)
    {
        return Some((
            external_id::check_run_trigger(subject, &ci.head_sha),
            CHECK_RUN_TRIGGER,
            Audience::Everyone,
        ));
    }
    if says_nothing(&ci.conclusion) {
        return None;
    }
    let failed = ci.conclusion != "success";
    if !failed && !config.notify_on_success {
        return None;
    }
    if ci.post_merge {
        let id = external_id::ci_post_merge(subject, &ci.head_sha, &ci.name);
        return Some((id, POST_MERGE, Audience::SubjectProducer));
    }
    let id = external_id::ci_run(subject, &ci.head_sha, &ci.name);
    let event_name = if failed { "check_run" } else { "check_suite" };
    Some((id, event_name, Audience::SubjectProducer))
}

/// `event` as [`Inbound`], attributed to `user_id`. `frontend_url` finds a
/// Task's own footer in a comment body, naming it as the author.
/// `delivery_id`, the webhook's, keys a review the driver found no id for.
pub fn inbound(
    event: &PullRequestEvent,
    delivery_id: Option<&str>,
    rule: &SubscriptionMatch,
    user_id: String,
    frontend_url: &str,
) -> Inbound {
    let subject = PullRequestSubject::from_ref(event.pull_request.clone());
    let provider = subject.provider();
    let number = subject.pr_number();
    let sender = event.sender.as_str();
    let message = |text: String, external_event_id: String, event_name: &str| InboundMessage {
        adapter_kind: AdapterKind::PullRequest,
        source_id: rule.source_matcher.clone(),
        thread_id: Some(number.to_string()),
        message_thread_id: number.to_string(),
        user_id: user_id.clone(),
        author: moatless_types::adapter::author_handle(sender),
        sender_external_id: None,
        requester: None,
        text,
        file_ids: Vec::new(),
        attachments: Vec::new(),
        thread_properties: subject.destination_config(None),
        adapter_context: serde_json::json!({}),
        external_event_id: Some(external_event_id),
        source_task_id: None,
        audience: Audience::Everyone,
        replies_to: Vec::new(),
        event: Some(inbound_event(event_name)),
    };
    let (mut message, event_name) = match &event.activity {
        PullRequestEventKind::Opened {
            head_ref, base_ref, ..
        } => {
            let author = event.author.as_deref().unwrap_or(sender);
            let text = pr_opened_text(
                number,
                &event.title,
                author,
                head_ref,
                base_ref,
                &event.html_url,
            );
            let msg = message(text, external_id::pr_opened(&subject), "pull_request");
            (msg, "pull_request")
        }
        PullRequestEventKind::Reopened => {
            let mut text = format!("**@{sender}** reopened PR #{number}\n");
            if !event.html_url.is_empty() {
                let _ = writeln!(text, "{}", event.html_url);
            }
            let msg = message(
                text,
                external_id::pr_event("reopened", &subject, None),
                "pull_request",
            );
            (msg, "pull_request")
        }
        PullRequestEventKind::CiRun(ci) => {
            let Some((external_event_id, event_name, audience)) = ci_run_event(rule, &subject, ci)
            else {
                return Inbound::Ignore;
            };
            let mut text = ci_run_text(&CiRunText {
                number,
                name: &ci.name,
                conclusion: &ci.conclusion,
                head_sha: &ci.head_sha,
                html_url: &ci.html_url,
                post_merge: ci.post_merge,
            });
            if event_name == CHECK_RUN_TRIGGER {
                text = format!(
                    "{}\n{text}",
                    pr_opened_text(
                        number,
                        &event.title,
                        event.author.as_deref().unwrap_or(sender),
                        "",
                        "",
                        &event.html_url,
                    )
                );
            }
            let mut msg = message(text, external_event_id, event_name);
            msg.audience = audience;
            (msg, event_name)
        }
        PullRequestEventKind::Closed { merged } => {
            return Inbound::Close(PrCloseInfo {
                pr_number: number,
                merged: *merged,
                title: event.title.clone(),
                html_url: event.html_url.clone(),
                sender_login: event.sender.clone(),
                pr_author_login: event.author.clone(),
                pull_request: Some(event.pull_request.clone()),
            });
        }
        // Ignored rather than delivered: the git proxy claims pushes on GitHub
        // only, whose webhooks do not come through here, so a Task's own push
        // would wake it as someone else's.
        PullRequestEventKind::Synchronized { .. } => return Inbound::Ignore,
        PullRequestEventKind::Comment(comment) => {
            let mut msg = message(
                issue_comment_text(sender, number, comment.id, &comment.body),
                external_id::issue_comment(provider, comment.id),
                "issue_comment",
            );
            msg.thread_properties["comment_id"] = serde_json::json!(comment.id);
            msg.source_task_id = moatless_adapter_model::footer::parse_task_id_from_body(
                frontend_url,
                &comment.body,
            );
            msg.replies_to =
                reply_keys::answered_by_conversation_comment(provider, &comment.body, sender);
            msg.adapter_context[reply_keys::OPENS_KEY] = serde_json::json!(
                reply_keys::opened_by_conversation_comment(provider, comment.id, &comment.body)
            );
            (msg, "issue_comment")
        }
        PullRequestEventKind::Review(review) => {
            let label = match review.state {
                ReviewState::Approved => "Approved",
                ReviewState::ChangesRequested => "Changes Requested",
                ReviewState::Commented => "Review Comment",
            };
            let body = if review.body.is_empty() {
                "_(no review comment)_"
            } else {
                review.body.as_str()
            };
            let (id_note, external_event_id) = match (review.id, delivery_id) {
                (Some(id), _) => (
                    format!(" (review id: {id})"),
                    external_id::review(provider, id),
                ),
                (None, Some(delivery)) => (
                    String::new(),
                    external_id::review_delivery(provider, delivery),
                ),
                (None, None) => return Inbound::Ignore,
            };
            let text = format!(
                "**@{sender}** — {label}{id_note}:\n\n{body}\n\n\
                 Read the pull request and its comments: `moat pr view {number}`"
            );
            let mut msg = message(text, external_event_id, "pull_request_review");
            msg.source_task_id =
                moatless_adapter_model::footer::parse_task_id_from_body(frontend_url, &review.body);
            (msg, "pull_request_review")
        }
        PullRequestEventKind::InlineComment(comment) => {
            let text = review_comment_text(&ReviewCommentText {
                sender,
                path: &comment.path,
                start_line: comment.start_line,
                line: comment.line,
                html_url: &comment.html_url,
                comment_id: comment.id,
                in_reply_to_id: comment.in_reply_to,
                body: &comment.body,
            });
            let mut msg = message(
                text,
                external_id::review_comment(provider, comment.id),
                "pull_request_review_comment",
            );
            msg.audience = Audience::ParentAuthor {
                parent_external_event_id: comment
                    .in_reply_to
                    .map(|id| external_id::review_comment(provider, id)),
            };
            msg.thread_properties["comment_id"] = serde_json::json!(comment.id);
            msg.thread_properties["review_id"] = serde_json::json!(comment.review_id);
            msg.thread_properties["path"] = serde_json::json!(comment.path);
            msg.thread_properties["line"] = serde_json::json!(comment.line);
            msg.source_task_id = moatless_adapter_model::footer::parse_task_id_from_body(
                frontend_url,
                &comment.body,
            );
            msg.replies_to = reply_keys::answered_by_review_comment(provider, comment.in_reply_to);
            msg.adapter_context[reply_keys::OPENS_KEY] = serde_json::json!(
                reply_keys::opened_by_review_comment(provider, comment.id, comment.in_reply_to)
            );
            (msg, "pull_request_review_comment")
        }
        PullRequestEventKind::MergeConflict { head_sha } => {
            let mut text = format!(
                "## ⚠️ Merge Conflicts on PR #{number}\n\n\
                 The head branch no longer merges cleanly into the base branch.\n"
            );
            if !event.html_url.is_empty() {
                let _ = writeln!(text, "**Link:** {}", event.html_url);
            }
            let _ = write!(
                text,
                "\nResolve the conflicts and push the fix. The pull request: `moat pr view {number}`\n"
            );
            let mut msg = message(
                text,
                external_id::merge_conflict(&subject, head_sha),
                MERGE_CONFLICT,
            );
            msg.audience = Audience::SubjectProducer;
            (msg, MERGE_CONFLICT)
        }
    };
    let mut filter = FilterKey::new(event_name, sender);
    filter.approval = matches!(
        &event.activity,
        PullRequestEventKind::Review(review) if review.state == ReviewState::Approved
    );
    message.event = Some(inbound_event(event_name));
    Inbound::Message {
        message: Box::new(message),
        filter,
    }
}

impl PullRequestRouter {
    /// The loop `connection` delivers `repository`'s (`owner/repo`) events
    /// to: the oldest runnable one synced for it against this connection.
    async fn loop_for(
        &self,
        connection: &AdapterConnection,
        repository: &str,
    ) -> Result<Option<SubscriptionMatch>, AdapterError> {
        Ok(self
            .loops
            .subscriptions_for_source(connection.adapter_kind.as_str(), repository)
            .await
            .map_err(moatless_adapter_model::error::SharedAdapterError::from)?
            .into_iter()
            .find(|rule| rule.connection_id == connection.id))
    }

    /// Deliver `event` to the Tasks bound to its pull request under
    /// `connection`, opening one when the repository's loop is triggered by
    /// it. `delivery_id` is the webhook's, `None` for a polled event; see
    /// [`inbound`].
    pub async fn deliver(
        &self,
        connection: &AdapterConnection,
        event: &PullRequestEvent,
        delivery_id: Option<&str>,
        frontend_url: &str,
    ) -> Result<(), AdapterError> {
        let pull_request = &event.pull_request;
        let repository = format!("{}/{}", pull_request.owner, pull_request.repo);
        let rule = match self.loop_for(connection, &repository).await? {
            Some(rule) => rule,
            None => delivery_only_rule(connection, &repository),
        };
        let subject = PullRequestSubject::from_ref(pull_request.clone());
        let user_id = super::sender::resolve_sender_user(
            &subject.identity_key(),
            &event.sender,
            event.author.as_deref(),
            &rule,
            self.users.as_ref(),
        )
        .await;
        match inbound(event, delivery_id, &rule, user_id, frontend_url) {
            Inbound::Message { message, filter } => {
                if let Some(Pickup::Failed(reason)) = self
                    .route_event(connection, Some(&rule), &filter, *message)
                    .await?
                {
                    warn!(
                        loop_id = %rule.id,
                        pull_request = %pull_request.repository(),
                        number = pull_request.number,
                        %reason,
                        "A loop could not open a Task for a pull request event"
                    );
                    self.routing
                        .tell_refused(
                            connection,
                            &rule,
                            RefusedSubject {
                                adapter_label: subject.binding_provider(),
                                subject_kind: super::routing::SUBJECT_KIND,
                                subject_key: &subject.key(),
                                destination_config: &subject.destination_config(None),
                            },
                            &reason,
                        )
                        .await;
                }
            }
            Inbound::Close(info) => self.close_subject(&rule, &info, false).await?,
            Inbound::Ignore => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use moatless_ports::source_control::InlineComment;
    use moatless_types::source_control::{PullRequestRef, SourceControlProviderKind};

    use super::*;

    fn event(activity: PullRequestEventKind) -> PullRequestEvent {
        PullRequestEvent {
            pull_request: PullRequestRef {
                provider: SourceControlProviderKind::Forgejo,
                host: "git.example.com".into(),
                owner: "o".into(),
                repo: "r".into(),
                number: 7,
            },
            sender: "alice".into(),
            author: Some("bot".into()),
            title: "feat: x".into(),
            html_url: "https://git.example.com/o/r/pulls/7".into(),
            activity,
        }
    }

    fn rule() -> SubscriptionMatch {
        let connection = moatless_adapter_model::test_support::connection(
            "conn",
            AdapterKind::Forgejo,
            "git.example.com",
        );
        super::super::routing::delivery_only_rule(&connection, "o/r")
    }

    #[test]
    fn an_inline_comment_carries_its_line_and_forgejo_ids() {
        let Inbound::Message { message, filter } = inbound(
            &event(PullRequestEventKind::InlineComment(InlineComment {
                id: 41,
                review_id: Some(9),
                path: "src/lib.rs".into(),
                line: Some(12),
                start_line: None,
                body: "rename this".into(),
                html_url: String::new(),
                in_reply_to: None,
                created_at: None,
            })),
            None,
            &rule(),
            "u1".into(),
            "https://app",
        ) else {
            panic!("expected a message");
        };
        assert_eq!(message.external_event_id.as_deref(), Some("forgejo:rc:41"));
        assert_eq!(message.thread_properties["path"], "src/lib.rs");
        assert_eq!(message.thread_properties["line"], 12);
        assert_eq!(message.thread_properties["host"], "git.example.com");
        assert!(message.text.contains("`src/lib.rs` (line 12)"));
        assert_eq!(filter.event, "pull_request_review_comment");
        let subject = PullRequestSubject::from_thread_properties(&message.thread_properties)
            .expect("the message names its pull request");
        assert_eq!(subject.key(), "forgejo:git.example.com/o/r#7");
    }

    #[test]
    fn a_passing_run_is_heard_only_under_notify_on_success_even_after_a_merge() {
        let subject =
            PullRequestSubject::from_ref(event(PullRequestEventKind::Reopened).pull_request);
        let run = |conclusion: &str, post_merge| CiRun {
            id: 1,
            name: "ci.yml".into(),
            conclusion: conclusion.into(),
            head_sha: "abc".into(),
            html_url: String::new(),
            post_merge,
        };
        let mut rule = rule();
        let heard = |rule: &SubscriptionMatch, conclusion: &str, post_merge| {
            ci_run_event(rule, &subject, &run(conclusion, post_merge)).map(|event| event.1)
        };
        assert_eq!(heard(&rule, "success", true), None);
        assert_eq!(heard(&rule, "success", false), None);
        assert_eq!(heard(&rule, "failure", true), Some(POST_MERGE));
        rule.notify_on_success = true;
        assert_eq!(heard(&rule, "success", true), Some(POST_MERGE));
        assert_eq!(heard(&rule, "success", false), Some("check_suite"));
    }

    #[test]
    fn a_closed_pull_request_closes_with_its_coordinates() {
        let Inbound::Close(info) = inbound(
            &event(PullRequestEventKind::Closed { merged: true }),
            None,
            &rule(),
            "u1".into(),
            "https://app",
        ) else {
            panic!("expected a close");
        };
        assert!(info.merged);
        assert_eq!(info.pull_request.map(|pr| pr.number), Some(7));
    }

    #[test]
    fn a_comment_with_a_task_footer_names_its_task() {
        let Inbound::Message { message, .. } = inbound(
            &event(PullRequestEventKind::Comment(
                moatless_ports::source_control::ConversationComment {
                    id: 5,
                    body: "done\n\n---\nMoatless task: [t](https://app/tasks/task-1)".into(),
                    html_url: String::new(),
                    created_at: None,
                },
            )),
            None,
            &rule(),
            "u1".into(),
            "https://app",
        ) else {
            panic!("expected a message");
        };
        assert_eq!(message.source_task_id.as_deref(), Some("task-1"));
        assert_eq!(message.external_event_id.as_deref(), Some("forgejo:ic:5"));
    }

    fn unmatched_review(body: &str) -> PullRequestEvent {
        event(PullRequestEventKind::Review(
            moatless_ports::source_control::Review {
                id: None,
                state: ReviewState::Commented,
                body: body.into(),
                html_url: String::new(),
                submitted_at: None,
            },
        ))
    }

    fn external_id_of(inbound: Inbound) -> Option<String> {
        match inbound {
            Inbound::Message { message, .. } => message.external_event_id,
            _ => None,
        }
    }

    /// Two reviews the driver found no id for stay two inbox rows.
    #[test]
    fn reviews_without_an_id_are_keyed_by_their_own_delivery() {
        let first = inbound(
            &unmatched_review("a"),
            Some("d-1"),
            &rule(),
            "u1".into(),
            "https://app",
        );
        let second = inbound(
            &unmatched_review("b"),
            Some("d-2"),
            &rule(),
            "u1".into(),
            "https://app",
        );
        assert_eq!(
            external_id_of(first).as_deref(),
            Some("forgejo:rv-delivery:d-1")
        );
        assert_eq!(
            external_id_of(second).as_deref(),
            Some("forgejo:rv-delivery:d-2")
        );
        assert!(matches!(
            inbound(
                &unmatched_review("c"),
                None,
                &rule(),
                "u1".into(),
                "https://app"
            ),
            Inbound::Ignore
        ));
    }

    #[test]
    fn a_push_through_the_events_facet_is_not_delivered() {
        assert!(matches!(
            inbound(
                &event(PullRequestEventKind::Synchronized {
                    head_sha: "abc1234".into()
                }),
                None,
                &rule(),
                "u1".into(),
                "https://app",
            ),
            Inbound::Ignore
        ));
    }
}
