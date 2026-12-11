//! GitHub PR routing on top of provider connections, task loops, and task
//! bindings.

use std::collections::HashMap;
use std::fmt::Write as _;

use tracing::{debug, info, warn};

use moatless_adapter_model::binding::ADAPTER_EVENT_BINDING_ORIGIN;
use moatless_adapter_model::binding::CONNECTED_THREAD_BINDING_ORIGIN;
use moatless_adapter_model::binding::{
    BindReason, BindScope, closes_on_subject_close, hears_only_replies,
};
use moatless_adapter_model::error::AdapterError;
use moatless_adapter_model::loops::delivery_only_subscription;
use moatless_adapter_model::metrics::{inbound_reason, record_inbound};
use moatless_ports::task::{CloseReason, EventSubject, InboundTurn, TaskOpenError, TurnOrigin};
use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::AdapterConnection;
use moatless_types::adapter::AdapterKind;
use moatless_types::adapter::TaskBinding;
use moatless_types::adapter::{Audience, InboundMessage};
use moatless_types::loops::SubscriptionMatch;
use moatless_types::task::TaskStatus;

use super::config::{FilterKey, GithubPrRuleConfig};
use super::router::PullRequestRouter;
use super::subject::PullRequestSubject;

pub use super::subject::SUBJECT_KIND;
/// Label written to `task_inbox.external_adapter`. Matches the
/// `AdapterKind::PullRequest.as_str()` value so existing UI treats new rows the
/// same as the legacy ones.
pub const ADAPTER_LABEL: &str = AdapterKind::PullRequest.as_str();

pub const ORIGIN_ADAPTER_EVENT: &str = ADAPTER_EVENT_BINDING_ORIGIN;
const ORIGIN_CONNECTED_THREAD: &str = CONNECTED_THREAD_BINDING_ORIGIN;

/// Always prepended to the `append_system_prompt` of tasks created from a
/// GitHub PR event, so loop/trigger prompts don't have to restate the origin.
pub const PR_ORIGIN_CONTEXT: &str = "This task was created from a GitHub Pull Request.";

/// Metadata about a closed PR, carried by a close delivery.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PrCloseInfo {
    pub pr_number: u64,
    pub merged: bool,
    pub title: String,
    pub html_url: String,
    pub sender_login: String,
    #[serde(default)]
    pub pr_author_login: Option<String>,
    /// Absent on a GitHub close, whose loop's `owner/repo` names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<moatless_types::source_control::PullRequestRef>,
}

/// How a loop's attempt to start a Task on a pull request ended, for the
/// provider to show on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pickup {
    Started,
    /// No Task was opened; the reason is posted on the pull request, so it
    /// must be one a reader of the PR may see.
    Failed(String),
}

/// This adapter's [`delivery_only_subscription`]: the Subscription a PR event
/// delivers under when the connection has no matching trigger.
pub fn delivery_only_rule(
    connection: &AdapterConnection,
    repo_full_name: &str,
) -> SubscriptionMatch {
    delivery_only_subscription(connection, AdapterKind::PullRequest, repo_full_name)
}

/// The source matcher of an org's check-run trigger loop, which matches every
/// repository of `org` that has no loop of its own.
pub fn org_wildcard(org: &str) -> String {
    format!("{org}/*")
}

/// `rule` as it applies to `repo_full_name`.
///
/// An org wildcard loop's matcher is replaced by the repository: everything downstream reads `source_matcher`
/// as the event's `owner/repo`, and would otherwise fail to parse `owner/*`.
pub fn for_repository(mut rule: SubscriptionMatch, repo_full_name: &str) -> SubscriptionMatch {
    if rule.source_matcher.ends_with("/*") {
        rule.source_matcher = repo_full_name.to_string();
    }
    rule
}

/// Whether a closing pull request closes `binding`'s Task: one `rule` created,
/// or one whose active Binding opted in. A Task `moat gh pr create` connected
/// existed before the PR and must not close by default.
pub fn closes_with_pr(
    rule: &SubscriptionMatch,
    trigger_closes: bool,
    binding: &TaskBinding,
) -> bool {
    let created_by_trigger = binding.origin == ADAPTER_EVENT_BINDING_ORIGIN
        && binding.loop_id.as_deref() == Some(rule.id.as_str());
    (trigger_closes && created_by_trigger)
        || (binding.is_active() && closes_on_subject_close(binding))
}

/// What a bound Task can be told about its pull request. Approvals and passing
/// check suites are absent: [`FilterKey::mutes_unlooped_task`] withholds them.
const BOUND_TASK_EVENTS: &[&str] = &[
    "issue_comment",
    super::config::ISSUE_COMMENT_EDITED,
    "pull_request_review_comment",
    "pull_request_review",
    "check_run",
    super::config::MERGE_CONFLICT,
    super::config::PR_MERGED,
    super::config::POST_MERGE,
];

/// The [`BOUND_TASK_EVENTS`] that will reach `binding`'s Task, so the agent
/// waits for them rather than polling GitHub.
///
/// A Task `rule` opened hears what its loop's filters keep; a Task closing with
/// the pull request hears nothing after the merge.
pub fn notified_events(rule: Option<&SubscriptionMatch>, binding: &TaskBinding) -> Vec<String> {
    if !binding.is_active() {
        return Vec::new();
    }
    let own_loop = rule
        .filter(|rule| {
            binding.origin == ADAPTER_EVENT_BINDING_ORIGIN
                && binding.loop_id.as_deref() == Some(rule.id.as_str())
        })
        .map(GithubPrRuleConfig::from_rule);
    let closes = match rule {
        Some(rule) => closes_with_pr(rule, rule.close_task_on_close, binding),
        None => closes_on_subject_close(binding),
    };
    BOUND_TASK_EVENTS
        .iter()
        .filter(|event| {
            !(closes && [super::config::PR_MERGED, super::config::POST_MERGE].contains(event))
        })
        .filter(|event| {
            !own_loop
                .as_ref()
                .is_some_and(|config| config.mutes(&FilterKey::new(event, "")))
        })
        .map(|event| (*event).to_string())
        .collect()
}

/// The `metadata` key [`PullRequestRouter::close_subject`] sets on every
/// Binding of a closed pull request, and a `reopened` event clears.
const PR_CLOSED_KEY: &str = "pr_closed";

fn pr_is_closed(binding: &TaskBinding) -> bool {
    binding
        .metadata
        .get(PR_CLOSED_KEY)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// How many of the Task's Bindings, `binding` included, keep it open when
/// `binding`'s pull request closes.
///
/// Every row counts for a Task that did not opt in. An opted-in Task stays open
/// only for another active pull request not yet closed: a Slack or Linear
/// thread it was started from must not keep it open forever.
fn bindings_holding_open(binding: &TaskBinding, rows: &[TaskBinding]) -> usize {
    if !closes_on_subject_close(binding) {
        return rows.len();
    }
    let open_prs = rows.iter().filter(|row| {
        row.id != binding.id
            && row.is_active()
            && row.adapter_kind == binding.adapter_kind
            && row.subject_kind == moatless_types::pull_request_key::PULL_REQUEST_SUBJECT_KIND
            && !pr_is_closed(row)
    });
    1 + open_prs.count()
}

/// Whether the event `external_event_id` names opens a Task under `rule`.
///
/// That is an opening or reopening, or the check run a `create_on: check_run`
/// loop waits for, that the loop does not mute. With no `rule`, whether it is
/// an opening.
pub fn opens_task(
    external_event_id: Option<&str>,
    rule: Option<&SubscriptionMatch>,
    filter: &FilterKey,
) -> bool {
    use super::{config::CreateOn, external_id as id};
    let Some(event) = external_event_id else {
        return false;
    };
    let opening = id::is_opened(event) || id::is_reopened(event);
    let Some(rule) = rule else {
        return opening;
    };
    let config = GithubPrRuleConfig::from_rule(rule);
    let wanted = if id::is_check_run_trigger(event) {
        CreateOn::CheckRun
    } else if opening {
        CreateOn::PrOpened
    } else {
        return false;
    };
    !rule.is_delivery_only() && config.create_on == wanted && !config.mutes(filter)
}

/// What the event says of the task named as its author: that it opened the
/// pull request, pushed to it or edited it, or else commented, with what a
/// reply to that comment carries.
fn origin_scope(msg: &InboundMessage) -> BindScope {
    let event_id = msg.external_event_id.as_deref().unwrap_or_default();
    if super::external_id::is_opened(event_id) {
        return BindScope::because(BindReason::Creator);
    }
    if super::external_id::is_synchronize(event_id) || super::external_id::is_edited(event_id) {
        return BindScope::because(BindReason::Contributor);
    }
    let reply_keys = msg
        .adapter_context
        .get(super::reply_keys::OPENS_KEY)
        .and_then(serde_json::Value::as_array)
        .map_or_default(|keys| {
            keys.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        });
    BindScope {
        reason: Some(BindReason::Commenter),
        reply_keys,
        close_on_subject_close: false,
    }
}

impl PullRequestRouter {
    /// Route an inbound GitHub PR message to tasks bound to its pull request.
    ///
    /// Assembles the bindings — attaching the author's task, spawning the
    /// review task a fresh open PR calls for — but
    /// [`moatless_loops::bindings::runtime::fan_out`] decides who receives it,
    /// by audience.
    pub async fn route_event(
        &self,
        connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        filter: &FilterKey,
        mut msg: InboundMessage,
    ) -> Result<Option<Pickup>, AdapterError> {
        if let Some(rule) = rule
            && !rule.active
        {
            debug!(
                subscription_id = %rule.id,
                source_matcher = %rule.source_matcher,
                "Ignoring GitHub PR message: task trigger inactive"
            );
            record_inbound(
                ADAPTER_LABEL,
                "ignored",
                inbound_reason::INACTIVE_RULE,
                &rule.id,
                &connection.id,
            );
            return Ok(None);
        }

        let subject = PullRequestSubject::from_thread_properties(&msg.thread_properties)?;
        let subject_key = subject.key();
        let binding_provider = subject.binding_provider();
        let mut pickup = None;
        // The repository this event happened in, spelled the way the outbound
        // recorder spells it (`api_routes::note_external_event`), so a task's
        // own claim is found under the same name it was filed under. Read off
        // the subject rather than the trigger, which is configuration.
        let source_name = format!("{}/{}", subject.owner(), subject.repo());
        let binding_repo = self.task_bindings.clone();

        let event_subject = EventSubject {
            adapter: ADAPTER_LABEL,
            source_name: &source_name,
            subject_key: &subject_key,
        };
        let mut origin_task_id = self.routing.made_by(&msg, event_subject).await?;
        // A review written through the proxy is recorded by its id alone,
        // while its inline comments arrive one by one; without this each one
        // echoes back to the Task that wrote the review.
        if origin_task_id.is_none()
            && let Some(review_id) = msg.thread_properties["review_id"].as_u64()
        {
            let mut by_review = msg.clone();
            by_review.external_event_id =
                Some(super::external_id::review(subject.provider(), review_id));
            origin_task_id = self.routing.made_by(&by_review, event_subject).await?;
        }

        let echo_of = moatless_loops::bindings::runtime::echo_of(origin_task_id.as_deref(), &msg)
            .map(str::to_string);

        // Tasks post as their owner, so a sender match on a task's own
        // comment would make every task of that owner answer a commenter
        // who mentioned the owner.
        if echo_of.is_some() {
            msg.replies_to
                .retain(|key| !super::reply_keys::is_addressed(key));
        }

        let mut bindings = binding_repo
            .for_subject(binding_provider, SUBJECT_KIND, &subject_key)
            .await?;

        // Skip bindings whose task has closed — a closed task is terminal and must
        // not be resurrected by a new PR comment. (A fresh binding for the
        // originating task is re-added active just below.)
        bindings.retain(TaskBinding::is_active);

        // If the originating task isn't subscribed yet (e.g. agent ran
        // `gh pr comment` from a task that never connected to the PR), attach a
        // binding so future events fan out to it too. A bound task's comment
        // still writes, to record what a reply to it will carry.
        if let Some(origin_task_id) = origin_task_id.as_deref() {
            let scope = origin_scope(&msg);
            let bound_at = bindings.iter().position(|s| s.task_id == origin_task_id);
            let widens = |bound: &TaskBinding| {
                !scope.reply_keys.is_empty()
                    || (hears_only_replies(bound) && scope.reason > BindReason::of(bound))
            };
            if bound_at.is_none_or(|at| widens(&bindings[at])) {
                match self
                    .upsert_binding(
                        connection,
                        rule,
                        origin_task_id,
                        &msg.thread_properties,
                        ORIGIN_CONNECTED_THREAD,
                        &scope,
                    )
                    .await
                {
                    Ok(s) => match bound_at {
                        Some(at) => bindings[at] = s,
                        None => bindings.push(s),
                    },
                    Err(e) => {
                        warn!(
                            task_id = %origin_task_id,
                            subject_key = %subject_key,
                            error = %e,
                            "Failed to attach binding for origin task"
                        );
                    }
                }
            }
        }

        if msg
            .external_event_id
            .as_deref()
            .is_some_and(super::external_id::is_reopened)
        {
            self.clear_pr_closed(&bindings).await;
        }

        // Capture the earliest binding (if any) so we can wire a `related_to`
        // relation when a brand-new task is spawned from this PR event.
        let originator_binding_summary: Option<(String, String)> =
            bindings.first().map(|b| (b.task_id.clone(), b.id.clone()));

        // Only `pull_request` `opened` / `reopened` events spawn a review task.
        // Comments, reviews, check_runs etc. only deliver to existing bindings.
        // Origin is irrelevant here: an agent-created PR still gets a review task,
        // and a task never receives back an event it is named as the author of.
        let is_pr_open_event = opens_task(msg.external_event_id.as_deref(), rule, filter);

        // The binding of a task this very event created, so the shared router can
        // tell it apart from one that was already bound.
        let mut new_task_binding_id: Option<String> = None;

        // Spawning a review task needs a real trigger (repo, agent, prompt config
        // a bare connection doesn't carry). Without one we still deliver to any
        // existing bindings above — we just don't create a new task.
        if is_pr_open_event {
            let has_provider_event_task = binding_repo
                .adapter_event_binding(binding_provider, SUBJECT_KIND, &subject_key)
                .await?
                .is_some();
            if let (false, Some(rule)) = (has_provider_event_task, rule) {
                // `moat gh pr create` upserts a connected_thread binding for
                // the originating task when creating the PR, so by `pr_opened`
                // the earliest binding is the originator. Link the new review
                // task to it as a `related_to` peer — it shares the
                // subject_key, not a parent/child.
                let related = originator_binding_summary
                    .as_ref()
                    .map(|(task_id, binding_id)| moatless_types::task::RelatedTask {
                        related_task_id: task_id.clone(),
                        context: serde_json::json!({
                            "via": "github_pr_webhook",
                            "adapter": binding_provider,
                            "subject_kind": SUBJECT_KIND,
                            "subject_key": subject_key,
                            "origin_binding_id": binding_id,
                        }),
                    });
                // The service owns insert + preflight + provision.
                match self.create_provider_event_task(rule, &msg).await {
                    Ok(task_id) => {
                        if let Some(ref r) = related {
                            self.task_relations.record_related_to(&task_id, r).await;
                        }

                        let binding = self
                            .upsert_binding(
                                connection,
                                Some(rule),
                                &task_id,
                                &msg.thread_properties,
                                ORIGIN_ADAPTER_EVENT,
                                &BindScope::default(),
                            )
                            .await?;

                        info!(
                            task_id = %task_id,
                            subscription_id = %rule.id,
                            subject_key = %subject_key,
                            "Created provider event task for GitHub PR binding"
                        );

                        new_task_binding_id = Some(binding.id.clone());
                        bindings.insert(0, binding);
                        pickup = Some(Pickup::Started);
                    }
                    // Preflight is permanent: no redelivery fixes a bad token,
                    // and retrying only accumulates errored rows. The service
                    // already marked the task errored, so this degrades: skip
                    // the new-task binding/delivery and fall through to the
                    // existing bindings.
                    Err(TaskOpenError::Refused(reason)) => {
                        warn!(
                            subscription_id = %rule.id,
                            subject_key = %subject_key,
                            error = %reason,
                            "GitHub PR review task failed preflight; skipping new-task delivery"
                        );
                        pickup = Some(Pickup::Failed(reason.to_string()));
                    }
                    // Transient failures (DB blip, short-id exhaustion) must surface
                    // so the webhook 5xx's and GitHub redelivers, rather than
                    // silently dropping the PR event.
                    Err(other) => {
                        return Err(AdapterError::task_handoff(
                            "open a task from a provider event",
                            other,
                        ));
                    }
                }
            } else if rule.is_none() {
                debug!(
                    subject_key = %subject_key,
                    "PR opened but no trigger for this repo — not creating a review task; \
                     delivering to existing bindings only"
                );
            }
        }

        // A Binding whose watch was turned off in T3 stays linked and keeps its
        // status, but no event on the pull request wakes its Task. Filtered
        // here, after the origin attach above, so a muted origin is not bound
        // a second time.
        let bound = bindings.len();
        bindings.retain(|b| b.watching);
        let bindings = self.unmuted(rule, filter, bindings).await?;
        if bindings.is_empty() && bound > 0 {
            debug!(
                subject_key = %subject_key,
                muted = bound,
                "Every binding on this pull request has its watch off or withholds this event; nothing to deliver"
            );
            return Ok(None);
        }

        // Nothing bound to this PR means nothing is owed: every task working
        // it has closed. Unlike an empty recipient set on a subject that does
        // carry bindings, this is not a loss.
        if bindings.is_empty() {
            debug!(
                subject_key = %subject_key,
                "No active bindings on this pull request; nothing to deliver"
            );
            return Ok(None);
        }

        // Metering and message labelling need a route; a repo with no trigger of
        // its own routes under the delivery-only one owned by routing.
        let delivery_rule = rule.cloned().unwrap_or_else(|| {
            let repository = moatless_types::pull_request_key::parse_pull_request_key(&subject_key)
                .map_or_else(|| subject_key.clone(), |pr| pr.repository());
            delivery_only_rule(connection, &repository)
        });

        moatless_loops::adapters::subject_events::route_subject_event(
            &self.routing,
            connection,
            &delivery_rule,
            &msg,
            moatless_loops::adapters::subject_events::SubjectEvent {
                adapter_label: ADAPTER_LABEL,
                binding_provider,
                subject_kind: SUBJECT_KIND,
                subject_key: &subject_key,
                bindings,
                made_by: echo_of.as_deref(),
                new_task_binding_id: new_task_binding_id.as_deref(),
            },
        )
        .await?;
        Ok(pickup)
    }

    /// `bindings` less those of Tasks a loop opened whose own loop filters
    /// `filter` out, and those of every other Task when
    /// [`FilterKey::mutes_unlooped_task`]. No loop's filters reach a Task it
    /// did not open; see [`super::config::GithubPrRuleConfig::mutes`].
    pub async fn unmuted(
        &self,
        rule: Option<&SubscriptionMatch>,
        filter: &FilterKey,
        bindings: Vec<TaskBinding>,
    ) -> Result<Vec<TaskBinding>, AdapterError> {
        let mut configs: HashMap<String, Option<GithubPrRuleConfig>> = HashMap::new();
        let mut kept = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let Some(loop_id) = binding
                .loop_id
                .clone()
                .filter(|_| binding.origin == ORIGIN_ADAPTER_EVENT)
            else {
                if filter.mutes_unlooped_task() {
                    info!(
                        task_id = %binding.task_id,
                        event = %filter.event,
                        sender = %filter.sender,
                        "Withheld a GitHub event from a Task no loop opened: an approval or a passing check suite"
                    );
                    record_inbound(
                        ADAPTER_LABEL,
                        "ignored",
                        inbound_reason::UNLOOPED_QUIET,
                        binding.loop_id.as_deref().unwrap_or(""),
                        &binding.connection_id,
                    );
                    continue;
                }
                kept.push(binding);
                continue;
            };
            if !configs.contains_key(&loop_id) {
                let config = match rule.filter(|rule| rule.id == loop_id) {
                    Some(rule) => Some(GithubPrRuleConfig::from_rule(rule)),
                    None => self
                        .loops
                        .subscription(&loop_id)
                        .await?
                        .map(|rule| GithubPrRuleConfig::from_rule(&rule)),
                };
                configs.insert(loop_id.clone(), config);
            }
            if configs[&loop_id]
                .as_ref()
                .is_some_and(|config| config.mutes(filter))
            {
                info!(
                    task_id = %binding.task_id,
                    loop_id = %loop_id,
                    event = %filter.event,
                    sender = %filter.sender,
                    "Withheld a GitHub event from a loop's Task: its loop filters the event out"
                );
                record_inbound(
                    ADAPTER_LABEL,
                    "ignored",
                    inbound_reason::LOOP_FILTERED,
                    &loop_id,
                    &binding.connection_id,
                );
                continue;
            }
            kept.push(binding);
        }
        Ok(kept)
    }

    /// Close the Tasks [`closes_with_pr`] picks for this pull request.
    pub async fn close_subject(
        &self,
        rule: &SubscriptionMatch,
        info: &PrCloseInfo,
        trigger_closes: bool,
    ) -> Result<(), AdapterError> {
        let pr_number = info.pr_number;
        let subject = match &info.pull_request {
            Some(pull_request) => PullRequestSubject::from_ref(pull_request.clone()),
            None => PullRequestSubject::from_source_and_number(&rule.source_matcher, pr_number)?,
        };
        let subject_key = subject.key();

        let bindings_repo = self.task_bindings.clone();
        let all = bindings_repo
            .for_subject(subject.binding_provider(), SUBJECT_KIND, &subject_key)
            .await?;
        // Every Binding is marked, opted in or not, and before any Task's
        // siblings are read: an unmarked closed PR would hold an opted-in Task
        // open forever, and of two PRs closing at once one must see the other.
        let mark = serde_json::json!({ PR_CLOSED_KEY: true });
        for binding in &all {
            if let Err(e) = bindings_repo.merge_metadata(&binding.id, &mark).await {
                warn!(binding_id = %binding.id, error = %e, "Failed to mark the pull request closed on its binding");
            }
        }
        let bindings = all
            .into_iter()
            .filter(|b| closes_with_pr(rule, trigger_closes, b))
            .collect::<Vec<_>>();

        for binding in bindings {
            let task_id = &binding.task_id;

            #[expect(
                clippy::disallowed_methods,
                reason = "the PR close handler has no caller identity"
            )]
            let sys = ScopeContext::system();
            match self.tasks.describe(task_id, &sys).await {
                Ok(Some(task)) if task.status == TaskStatus::Closed => {
                    debug!(task_id, pr_number, "Task already closed, skipping");
                    continue;
                }
                Ok(None) => {
                    warn!(task_id, pr_number, "Task not found for PR close");
                    continue;
                }
                Err(e) => {
                    warn!(task_id, pr_number, error = %e, "Failed to fetch task for PR close");
                    continue;
                }
                _ => {}
            }

            let siblings_count = match bindings_repo.for_task(task_id).await {
                Ok(rows) => bindings_holding_open(&binding, &rows),
                Err(e) => {
                    warn!(task_id = %task_id, pr_number, error = %e, "Failed to look up sibling bindings — skipping auto-close");
                    continue;
                }
            };

            self.notify_and_maybe_close_for_pr(rule, info, &subject, &binding, siblings_count)
                .await;
        }

        Ok(())
    }

    /// Clear [`PR_CLOSED_KEY`] from the Bindings of a reopened pull request, so
    /// it holds its opted-in Task open again.
    async fn clear_pr_closed(&self, bindings: &[TaskBinding]) {
        let clear = serde_json::json!({ PR_CLOSED_KEY: false });
        for binding in bindings.iter().filter(|b| pr_is_closed(b)) {
            if let Err(e) = self.task_bindings.merge_metadata(&binding.id, &clear).await {
                warn!(binding_id = %binding.id, error = %e, "Failed to clear the closed mark on a reopened pull request");
            }
        }
    }

    /// Deliver the PR-close notice, then close the Task — unless a sibling
    /// Binding survives it.
    ///
    /// The notice runs first: `send.rs` drops messages to `Closed` tasks. It
    /// wakes only a spared opted-in Task, whose merged notice `auto_close_owns`
    /// withheld; a closing Task's sandbox is being torn down.
    async fn notify_and_maybe_close_for_pr(
        &self,
        rule: &SubscriptionMatch,
        info: &PrCloseInfo,
        subject: &PullRequestSubject,
        binding: &TaskBinding,
        siblings_count: usize,
    ) {
        let task_id = &binding.task_id;
        let pr_number = info.pr_number;

        let closing = siblings_count <= 1;
        let close_msg = self
            .build_close_inbound_message(subject, rule, info, closing)
            .await;
        let resume = !closing && closes_on_subject_close(binding);
        if let Err(e) = self
            .append_to_binding(rule, binding, &close_msg, resume)
            .await
        {
            warn!(
                task_id = %task_id,
                pr_number,
                error = %e,
                "Failed to append PR-close message to task — proceeding with close"
            );
        }

        if !closing {
            info!(
                task_id = %task_id,
                pr_number,
                other_binding_count = siblings_count - 1,
                "PR closed but task has other connected bindings — leaving task open"
            );
            return;
        }

        // Terminate through the shared closer: it persists `Closed` before
        // the slow teardown, so a racing `auto_provision` sees `Closed` and
        // bails, then removes the sandbox, deactivates bindings, and
        // publishes the event. The close-ports live on `TaskCloser`, not
        // this router; only the close event below is github_pr's own.
        let close_reason = CloseReason {
            actor: moatless_types::agent::AgentProfile::ClaudeCode
                .as_str()
                .to_string(),
            payload: serde_json::json!({ "reason": "pr_closed", "pr_number": pr_number }),
        };
        if let Err(e) = self.task_closer.close(task_id, close_reason).await {
            warn!(task_id = %task_id, error = %e, "Failed to close task on PR close");
            return;
        }

        info!(task_id = %task_id, pr_number, "Task closed due to PR close");
    }

    /// Build the synthetic `InboundMessage` reporting that a task's PR
    /// closed/merged, with a footer naming whether this Task auto-closes for
    /// it or stays open for a surviving sibling Binding.
    ///
    /// Mirrors the shape of a `pull_request.opened` inbound message so the UI
    /// renders it identically.
    async fn build_close_inbound_message(
        &self,
        subject: &PullRequestSubject,
        rule: &SubscriptionMatch,
        info: &PrCloseInfo,
        closing: bool,
    ) -> InboundMessage {
        let status = if info.merged {
            "Merged"
        } else {
            "Closed without merging"
        };

        let mut text = format!(
            "## Pull Request Closed: #{pr_number}\n\n\
             **Title:** {title}\n\
             **Status:** {status}\n",
            pr_number = info.pr_number,
            title = info.title,
        );
        // Empty for a close the reconciliation poll recovered: a read of the
        // pull request does not name who closed it.
        if !info.sender_login.is_empty() {
            let _ = writeln!(text, "**Closed by:** @{}", info.sender_login);
        }
        if !info.html_url.is_empty() {
            let _ = writeln!(text, "**Link:** {}", info.html_url);
        }
        text.push_str(if closing {
            "\n_Task auto-closed because the PR was closed._"
        } else {
            "\n_Task left open: it has other connected bindings._"
        });

        let user_id = super::sender::resolve_sender_user(
            &subject.identity_key(),
            &info.sender_login,
            info.pr_author_login.as_deref(),
            rule,
            self.users.as_ref(),
        )
        .await;

        InboundMessage {
            adapter_kind: AdapterKind::PullRequest,
            source_id: rule.source_matcher.clone(),
            thread_id: None, // skip thread-context fetch (matches `opened`)
            message_thread_id: info.pr_number.to_string(),
            user_id,
            author: moatless_types::adapter::author_handle(&info.sender_login),
            sender_external_id: None,
            requester: None,
            text,
            file_ids: vec![],
            attachments: Vec::new(),
            thread_properties: subject.destination_config(None),
            adapter_context: serde_json::json!({}),
            external_event_id: Some(super::external_id::pr_event("closed", subject, None)),
            source_task_id: None,
            audience: Audience::Everyone,
            replies_to: Vec::new(),
            event: Some(super::config::inbound_event("pull_request")),
        }
    }

    /// Upsert a pull request binding through the shared spine.
    ///
    /// Parses PR coordinates from `thread_properties` into the destination
    /// config; PR bindings never seed a cursor, so `last_external_event_id` is
    /// always `None`.
    async fn upsert_binding(
        &self,
        connection: &AdapterConnection,
        rule: Option<&SubscriptionMatch>,
        task_id: &str,
        thread_properties: &serde_json::Value,
        origin: &str,
        scope: &BindScope,
    ) -> Result<TaskBinding, AdapterError> {
        let subject = PullRequestSubject::from_thread_properties(thread_properties)?;
        let subject_key = subject.key();
        let destination_config = subject.destination_config(None);

        self.task_bindings
            .bind(
                connection,
                rule,
                task_id,
                subject.binding_provider(),
                SUBJECT_KIND,
                &subject_key,
                destination_config,
                origin,
                None,
                scope,
            )
            .await
    }

    /// Translate a GitHub PR provider event into a [`NewTaskRequest`] for the
    /// task opener; binding upsert and first-message delivery stay with the
    /// caller ([`route_event`]).
    ///
    /// Returns the raw [`TaskOpenError`]: a permanent failure (`Preflight`) vs.
    /// a transient one that should 5xx so GitHub retries.
    async fn create_provider_event_task(
        &self,
        rule: &SubscriptionMatch,
        msg: &InboundMessage,
    ) -> Result<String, TaskOpenError> {
        // Compose the shared spine's task-creation entry point. GitHub-specific
        // inputs: the `PR_ORIGIN_CONTEXT` prelude, the deployment's adapter
        // task visibility, and `source_matcher` metadata.
        // `related_to` is recorded by the caller after creation; the first
        // message is delivered through the binding.
        let config = moatless_adapter_model::loops::subscription_context(rule);
        // Self-resolve: github_pr's reply instructions are its own constant, so
        // read them off this adapter rather than the registry of all providers,
        // and pass them to the firing entry point as a value.
        let reply_instructions = match self.presentation.as_ref() {
            Some(presentation) => presentation.reply_instructions().await,
            None => None,
        };
        let outcome = moatless_loops::loops::firing::inbound::create_task_from_loop(
            self.task_creation.as_ref(),
            &config,
            moatless_loops::loops::firing::inbound::CreateTaskParams {
                name: rule.task_name.clone(),
                description: moatless_loops::bindings::outbound::truncate_text(&msg.text, 200),
                visibility: self.routing.adapter_task_visibility(),
                origin_prelude: Some(PR_ORIGIN_CONTEXT),
                reply_instructions,
                related_to: None,
                event_metadata: serde_json::json!({
                    "adapter": ADAPTER_LABEL,
                    "source_matcher": rule.source_matcher,
                }),
                requested_by: None,
            },
        )
        .await?;

        let task_id = outcome.task_id;
        info!(task_id = %task_id, subscription_id = %rule.id, "Created task from GitHub PR provider event");
        Ok(task_id)
    }

    /// Append a message to a bound task's chat without waking it.
    ///
    /// The one GitHub PR delivery that does not route: the PR-close notice must
    /// land while the task is still `Open` (`send.rs` drops inbound messages on
    /// a `Closed` task) without waking an agent on a sandbox about to be torn
    /// down. Everything else goes through [`route_event`].
    async fn append_to_binding(
        &self,
        rule: &SubscriptionMatch,
        binding: &TaskBinding,
        msg: &InboundMessage,
        resume: bool,
    ) -> Result<(), AdapterError> {
        self.message_send
            .accept(InboundTurn {
                task_id: binding.task_id.clone(),
                text: msg.text.clone(),
                file_ids: msg.file_ids.clone(),
                resume,
                origin: TurnOrigin {
                    event_id: msg.external_event_id.clone(),
                    adapter: Some(ADAPTER_LABEL.to_string()),
                    subject_key: Some(binding.subject_key.clone()),
                    source_name: Some(rule.source_matcher.clone()),
                    author: msg.author.clone(),
                    sender_id: None,
                },
                sent_by: Some(msg.user_id.clone()),
                skills: Vec::new(),
            })
            .await
            // Logged once at the transport boundary by `AdapterError::into_response`.
            .map_err(|e| AdapterError::task_handoff("deliver a provider turn to a task", e))?;

        if let Err(e) = self
            .task_bindings
            .record_inbound_event(binding, msg.external_event_id.as_deref())
            .await
        {
            warn!(
                binding_id = %binding.id,
                error = %e,
                "Failed to record the inbound event on binding"
            );
        }

        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use chrono::Utc;
    use moatless_types::access_control::Scope;
    use moatless_types::adapter::AdapterConnection;
    use moatless_types::adapter::AdapterKind;

    use super::delivery_only_rule;
    use super::origin_scope;
    use moatless_adapter_model::binding::BindReason;
    use moatless_types::adapter::{Audience, InboundMessage};

    fn authored(external_event_id: &str, adapter_context: serde_json::Value) -> InboundMessage {
        InboundMessage {
            adapter_kind: AdapterKind::PullRequest,
            source_id: "acme/widgets".into(),
            thread_id: None,
            message_thread_id: "7".into(),
            user_id: "u_1".into(),
            author: None,
            sender_external_id: None,
            requester: None,
            text: String::new(),
            file_ids: vec![],
            attachments: Vec::new(),
            thread_properties: serde_json::json!({}),
            adapter_context,
            external_event_id: Some(external_event_id.into()),
            source_task_id: Some("t_1".into()),
            audience: Audience::Everyone,
            replies_to: Vec::new(),
            event: None,
        }
    }

    /// The event a task is named as the author of says why it is bound: the
    /// pull request it opened, pushed to or commented on.
    #[test]
    fn the_authored_event_names_the_bind_reason() {
        assert_eq!(
            origin_scope(&authored(
                "github:pr:opened:acme/widgets#7",
                serde_json::json!({})
            ))
            .reason,
            Some(BindReason::Creator)
        );
        assert_eq!(
            origin_scope(&authored(
                "github:pr:synchronize:acme/widgets#7:abc",
                serde_json::json!({})
            ))
            .reason,
            Some(BindReason::Contributor)
        );
        let comment = origin_scope(&authored(
            "github:ic:5",
            serde_json::json!({ crate::reply_keys::OPENS_KEY: ["github:ic:5"] }),
        ));
        assert_eq!(comment.reason, Some(BindReason::Commenter));
        assert_eq!(comment.reply_keys, vec!["github:ic:5".to_string()]);
    }

    fn connection(owner_user_id: Option<&str>) -> AdapterConnection {
        let now = Utc::now();
        AdapterConnection {
            id: "pc_org".to_string(),
            adapter_kind: AdapterKind::Github,
            connection_kind: "org_webhook".to_string(),
            scope_value: "acme".to_string(),
            credential_ref: None,
            webhook_secret: Some("s3cr3t".to_string()),
            transport_config: serde_json::json!({}),
            created_by: "u_installer".to_string(),
            scope: Scope::User,
            owner_user_id: owner_user_id.map(str::to_string),
            created_at: now,
            updated_at: now,
        }
    }

    /// Builds a full `PullRequestRouter` for the method below, the one
    /// that reads every field. Every port it skips is wired to a lazily
    /// connected pool or an unused mock — no live Postgres needed.
    pub(crate) mod notify_and_maybe_close_tests {
        use std::sync::Arc;

        use async_trait::async_trait;
        use chrono::Utc;
        use sqlx::postgres::PgPoolOptions;

        use moatless_adapter_model::compose::adapter_connections;
        use moatless_ports::identity::MockProviderIdentityLink;
        use moatless_ports::sandbox::SandboxWaker;
        use moatless_ports::task::{
            MockMessageAcceptor, MockRelationRecorder, MockTaskFinisher, MockTaskOpener,
            MockTaskReader, MockTranscriptAppend,
        };
        use moatless_types::access_control::Scope;
        use moatless_types::adapter::MessageBufferConfig;
        use moatless_types::agent::AgentProfile;
        use moatless_types::loops::RoutingMode;

        use super::super::*;

        /// Never dispatched by `notify_and_maybe_close_for_pr`: the field only
        /// exists to satisfy `RoutingInputs`, which this test's unused
        /// `RoutingService` needs to type-check.
        struct UnusedWaker;

        #[async_trait]
        impl SandboxWaker for UnusedWaker {
            async fn wake(&self, _task_id: &str) -> Result<(), String> {
                panic!("not exercised by notify_and_maybe_close_for_pr")
            }
        }

        /// A pool that never connects: every field unread by
        /// `notify_and_maybe_close_for_pr` stays this cheap. Its one write,
        /// `record_inbound_event` inside `append_to_binding`, already
        /// tolerates failure (`warn!` then `Ok(())` either way), so a refused
        /// loopback connection is as good as a real table.
        fn unconnected_pool() -> sqlx::PgPool {
            PgPoolOptions::new()
                .acquire_timeout(std::time::Duration::from_millis(100))
                .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/postgres")
                .expect("lazy connect never dials out")
        }

        fn rule(close_task_on_close: bool) -> SubscriptionMatch {
            SubscriptionMatch {
                name: "test-loop".to_string(),
                id: "ir_1".into(),
                adapter_kind: AdapterKind::Github,
                connection_id: "pc_test".into(),
                source_matcher: "soaplabs/repo".into(),
                source_name: None,
                routing_mode: RoutingMode::BySubject,
                event_filter: serde_json::json!([]),
                workspace_id: "ws-1".into(),
                prompt_template: None,
                task_name: None,
                tag_ids: vec![],
                memory_preload: Vec::new(),
                agent_properties: Default::default(),
                skills: Vec::new(),
                run_as_user_id: Some("alice".into()),
                agent_profile: AgentProfile::ClaudeCode,
                model: None,
                close_after_settled_days: None,
                settle_after_hours: None,
                node_selector: None,
                stop_when_done: None,
                room: None,
                message_buffer_seconds: None,
                allow_direct_send: false,
                adapter_config: None,
                ongoing_task_id: None,
                close_task_on_close,
                notify_on_success: false,
                active: true,
                created_by: "alice".into(),
                scope: Scope::User,
                owner_user_id: Some("alice".into()),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        }

        fn binding() -> TaskBinding {
            TaskBinding {
                id: "tb_1".into(),
                task_id: "task-1".into(),
                adapter_kind: AdapterKind::PullRequest,
                subject_kind: SUBJECT_KIND.into(),
                subject_key: "soaplabs/repo#42".into(),
                connection_id: "pc_test".into(),
                loop_id: Some("ir_1".into()),
                destination_config: serde_json::json!({}),
                metadata: serde_json::json!({}),
                last_external_event_id: None,
                origin: ADAPTER_EVENT_BINDING_ORIGIN.into(),
                created_at: Utc::now(),
                last_event_at: Utc::now(),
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

        fn close_info() -> PrCloseInfo {
            PrCloseInfo {
                pr_number: 42,
                merged: false,
                title: "feat: land it".into(),
                html_url: "https://github.com/soaplabs/repo/pull/42".into(),
                sender_login: "octocat".into(),
                pr_author_login: None,
                pull_request: None,
            }
        }

        /// `message_send` and `task_closer` carry the test's assertions; every
        /// other port is real-but-unqueried (the DB ones) or a mock with no
        /// expectations (never called on this path).
        fn router(
            message_send: MockMessageAcceptor,
            task_closer: MockTaskFinisher,
        ) -> PullRequestRouter {
            router_opening(
                message_send,
                task_closer,
                MockTaskOpener::new(),
                moatless_types::task::Visibility::Public,
            )
        }

        fn router_opening(
            message_send: MockMessageAcceptor,
            task_closer: MockTaskFinisher,
            task_creation: MockTaskOpener,
            adapter_task_visibility: moatless_types::task::Visibility,
        ) -> PullRequestRouter {
            let pool = unconnected_pool();
            let connections = adapter_connections(pool.clone(), &Default::default());
            let loop_graph = moatless_loops::compose::loop_graph(pool);

            let mut users = MockProviderIdentityLink::new();
            users.expect_user_with_login().returning(|_, _| Ok(None));

            let routing = loop_graph.routing(moatless_loops::compose::RoutingInputs {
                adapter_connections: connections.routing(),
                own_events: Arc::new(moatless_loops::bindings::own_events::OwnEvents::new(
                    Arc::new(MockTranscriptAppend::new()),
                    None,
                )),
                tasks: Arc::new(MockTaskReader::new()),
                task_creation: Arc::new(MockTaskOpener::new()),
                message_send: Arc::new(MockMessageAcceptor::new()),
                sandbox_waker: Arc::new(UnusedWaker),
                adapters: None,
                message_buffer: MessageBufferConfig::default(),
                adapter_task_visibility,
            });

            PullRequestRouter::new(
                connections.routing(),
                loop_graph.loop_reader(),
                loop_graph.bindings(),
                Arc::new(users),
                routing,
                Arc::new(MockRelationRecorder::new()),
                Arc::new(MockTaskReader::new()),
                Arc::new(task_creation),
                Arc::new(message_send),
                Arc::new(task_closer),
                None,
            )
        }

        /// `adapters.taskVisibility: private` opens a pull request Task owned
        /// by its Loop's run-as, so preflight and the pod gate admit it.
        #[tokio::test]
        async fn a_private_deployment_opens_a_private_pull_request_task() {
            use moatless_types::task::Visibility;

            let mut opener = MockTaskOpener::new();
            opener
                .expect_open()
                .withf(|req| {
                    req.visibility == Visibility::Private
                        && req.created_by.as_deref() == Some("alice")
                        && req.run_as_user_id.as_deref() == Some("alice")
                })
                .returning(|_| {
                    Ok(moatless_ports::task::TaskOpened {
                        task_id: "task-9".into(),
                        provision: moatless_ports::task::SandboxProvision::Started,
                    })
                });
            let router = router_opening(
                MockMessageAcceptor::new(),
                MockTaskFinisher::new(),
                opener,
                Visibility::Private,
            );
            let msg = InboundMessage {
                adapter_kind: AdapterKind::PullRequest,
                source_id: "soaplabs/repo".into(),
                thread_id: None,
                message_thread_id: "42".into(),
                user_id: "octocat".into(),
                author: None,
                sender_external_id: None,
                requester: None,
                text: "review this".into(),
                file_ids: vec![],
                attachments: Vec::new(),
                thread_properties: serde_json::json!({}),
                adapter_context: serde_json::json!({}),
                external_event_id: None,
                source_task_id: None,
                audience: moatless_types::adapter::Audience::Everyone,
                replies_to: Vec::new(),
                event: None,
            };

            let task_id = router
                .create_provider_event_task(&rule(true), &msg)
                .await
                .expect("the opener accepts the task");

            assert_eq!(task_id, "task-9");
        }

        /// A loop's filters withhold an event from the Tasks it opened and from
        /// no other: the Task that wrote the pull request still hears its CI
        /// fail.
        #[tokio::test]
        async fn a_loops_filters_withhold_events_only_from_its_own_tasks() {
            let mut rule = rule(true);
            rule.adapter_config = Some(serde_json::json!({"ignored_events": ["check_run"]}));
            let author = TaskBinding {
                id: "tb_2".into(),
                task_id: "task-2".into(),
                origin: CONNECTED_THREAD_BINDING_ORIGIN.into(),
                ..binding()
            };

            let kept = router(MockMessageAcceptor::new(), MockTaskFinisher::new())
                .unmuted(
                    Some(&rule),
                    &crate::config::FilterKey::new("check_run", "moatless-soap[bot]"),
                    vec![binding(), author],
                )
                .await
                .expect("the loop is the rule, so nothing is read");

            let kept: Vec<&str> = kept.iter().map(|b| b.task_id.as_str()).collect();
            assert_eq!(kept, ["task-2"]);
        }

        /// An approval or a passing check suite reaches only Tasks a loop
        /// opened, whose loop decides; the author's Task hears neither, but
        /// still hears a change request.
        #[tokio::test]
        async fn approvals_and_passing_suites_skip_tasks_no_loop_opened() {
            let author = TaskBinding {
                id: "tb_2".into(),
                task_id: "task-2".into(),
                origin: CONNECTED_THREAD_BINDING_ORIGIN.into(),
                ..binding()
            };
            let router = router(MockMessageAcceptor::new(), MockTaskFinisher::new());
            let recipients = |filter: crate::config::FilterKey| {
                let bindings = vec![binding(), author.clone()];
                let router = &router;
                let rule = rule(true);
                async move {
                    router
                        .unmuted(Some(&rule), &filter, bindings)
                        .await
                        .expect("the loop is the rule, so nothing is read")
                        .into_iter()
                        .map(|b| b.task_id)
                        .collect::<Vec<_>>()
                }
            };
            let approval = crate::config::FilterKey {
                approval: true,
                ..crate::config::FilterKey::new("pull_request_review", "soap-reviewer[bot]")
            };

            assert_eq!(recipients(approval).await, ["task-1"]);
            assert_eq!(
                recipients(crate::config::FilterKey::new(
                    "check_suite",
                    "github-actions[bot]"
                ))
                .await,
                ["task-1"]
            );
            assert_eq!(
                recipients(crate::config::FilterKey::new(
                    crate::config::REVIEW_VERDICT,
                    "soap-reviewer[bot]"
                ))
                .await,
                ["task-1", "task-2"]
            );
        }

        /// A trigger's close reaches the Tasks it created; a Task connected to
        /// the pull request closes only when its Binding opted in.
        #[test]
        fn a_pr_close_reaches_the_triggers_tasks_and_opted_in_bindings() {
            let rule = rule(true);
            let created = binding();
            assert!(closes_with_pr(&rule, true, &created));
            assert!(!closes_with_pr(&rule, false, &created));

            let mut connected = TaskBinding {
                origin: CONNECTED_THREAD_BINDING_ORIGIN.into(),
                loop_id: Some("ir_1".into()),
                ..binding()
            };
            assert!(!closes_with_pr(&rule, true, &connected));
            connected.metadata = serde_json::json!({ "close_on_subject_close": true });
            assert!(closes_with_pr(&rule, false, &connected));
            connected.state = moatless_types::adapter::BindingState::Inactive { at: None };
            assert!(!closes_with_pr(&rule, true, &connected));
        }

        /// What `moat gh pr create` reports: a connected Task hears the merge
        /// and its post-merge pipeline unless it closes with the PR, and a
        /// loop's own Task hears only what its filters keep.
        #[test]
        fn a_bound_task_is_told_which_events_reach_it() {
            let connected = TaskBinding {
                origin: CONNECTED_THREAD_BINDING_ORIGIN.into(),
                loop_id: None,
                ..binding()
            };
            let all = notified_events(None, &connected);
            assert!(all.contains(&"check_run".to_string()));
            assert!(all.contains(&"pr_merged".to_string()));
            assert!(all.contains(&"post_merge".to_string()));

            let closing = TaskBinding {
                metadata: serde_json::json!({ "close_on_subject_close": true }),
                ..connected.clone()
            };
            let heard = notified_events(Some(&rule(false)), &closing);
            assert!(heard.contains(&"check_run".to_string()));
            assert!(!heard.contains(&"pr_merged".to_string()));
            assert!(!heard.contains(&"post_merge".to_string()));

            let mut filtering = rule(false);
            filtering.adapter_config =
                Some(serde_json::json!({ "ignored_events": ["post_merge"] }));
            assert!(!notified_events(Some(&filtering), &binding()).contains(&"post_merge".into()));
            assert!(notified_events(Some(&filtering), &connected).contains(&"post_merge".into()));

            let inactive = TaskBinding {
                state: moatless_types::adapter::BindingState::Inactive { at: None },
                ..connected
            };
            assert!(notified_events(None, &inactive).is_empty());
        }

        /// The bug this guards: a spared Task must still hear its PR closed
        /// — `close_subject` used to build and discard the notice before the
        /// sibling check ran — and the text must say it stayed open, not
        /// that it auto-closed, which a call-count assertion cannot see.
        #[tokio::test]
        async fn a_spared_task_still_receives_the_close_notice() {
            let mut message_send = MockMessageAcceptor::new();
            message_send
                .expect_accept()
                .withf(|turn: &InboundTurn| {
                    turn.text
                        .contains("Task left open: it has other connected bindings.")
                        && !turn.text.contains("auto-closed")
                })
                .times(1)
                .returning(|_| Ok(()));
            let mut task_closer = MockTaskFinisher::new();
            task_closer.expect_close().never();

            let router = router(message_send, task_closer);
            router
                .notify_and_maybe_close_for_pr(
                    &rule(true),
                    &close_info(),
                    &PullRequestSubject::github("soaplabs", "repo", 7),
                    &binding(),
                    2, // a sibling Binding survives the close
                )
                .await;
        }

        /// An opted-in Task closes with its last open pull request, whatever
        /// else it is bound to; one that did not opt in counts every Binding.
        #[test]
        fn only_an_open_pull_request_holds_an_opted_in_task_open() {
            let pr = |id: &str, key: &str, metadata: serde_json::Value| TaskBinding {
                id: id.into(),
                adapter_kind: AdapterKind::Github,
                subject_key: key.into(),
                origin: CONNECTED_THREAD_BINDING_ORIGIN.into(),
                metadata,
                ..binding()
            };
            let opted = serde_json::json!({ "close_on_subject_close": true });
            let closing = pr("tb_a", "soaplabs/repo#1", opted.clone());
            let slack = TaskBinding {
                id: "tb_slack".into(),
                adapter_kind: AdapterKind::Slack,
                subject_kind: "thread".into(),
                ..binding()
            };
            let closed = pr(
                "tb_b",
                "soaplabs/repo#2",
                serde_json::json!({ "pr_closed": true }),
            );
            let open = pr("tb_c", "soaplabs/repo#3", serde_json::json!({}));
            let reopened = pr(
                "tb_d",
                "soaplabs/repo#4",
                serde_json::json!({ "pr_closed": false }),
            );

            let rows = [closing.clone(), slack.clone(), closed.clone()];
            assert_eq!(bindings_holding_open(&closing, &rows), 1);
            let rows = [closing.clone(), slack.clone(), closed, open, reopened];
            assert_eq!(bindings_holding_open(&closing, &rows), 3);

            let not_opted = pr("tb_a", "soaplabs/repo#1", serde_json::json!({}));
            assert_eq!(
                bindings_holding_open(&not_opted, &[not_opted.clone(), slack]),
                2
            );
        }

        /// An opted-in Task spared by a sibling Binding is woken by the close
        /// notice, since the merged notice skipped it; a trigger's Task is not.
        #[tokio::test]
        async fn a_spared_opted_in_task_is_woken_by_the_close_notice() {
            for (opted_in, wakes) in [(true, true), (false, false)] {
                let mut message_send = MockMessageAcceptor::new();
                message_send
                    .expect_accept()
                    .withf(move |turn: &InboundTurn| turn.resume == wakes)
                    .times(1)
                    .returning(|_| Ok(()));
                let mut task_closer = MockTaskFinisher::new();
                task_closer.expect_close().never();
                let mut bound = binding();
                if opted_in {
                    bound.origin = CONNECTED_THREAD_BINDING_ORIGIN.into();
                    bound.metadata = serde_json::json!({ "close_on_subject_close": true });
                }

                router(message_send, task_closer)
                    .notify_and_maybe_close_for_pr(
                        &rule(true),
                        &close_info(),
                        &PullRequestSubject::github("soaplabs", "repo", 7),
                        &bound,
                        2,
                    )
                    .await;
            }
        }

        /// The Task with no surviving sibling still gets both: the notice,
        /// worded as a close, and the close itself.
        #[tokio::test]
        async fn a_sole_binding_is_notified_and_closed() {
            let mut message_send = MockMessageAcceptor::new();
            message_send
                .expect_accept()
                .withf(|turn: &InboundTurn| {
                    turn.text
                        .contains("Task auto-closed because the PR was closed.")
                        && !turn.text.contains("left open")
                })
                .times(1)
                .returning(|_| Ok(()));
            let mut task_closer = MockTaskFinisher::new();
            task_closer.expect_close().times(1).returning(|_, _| Ok(()));

            let router = router(message_send, task_closer);
            router
                .notify_and_maybe_close_for_pr(
                    &rule(true),
                    &close_info(),
                    &PullRequestSubject::github("soaplabs", "repo", 7),
                    &binding(),
                    1, // no sibling — the only Binding on this subject
                )
                .await;
        }
    }

    #[test]
    fn an_org_wildcard_rule_names_the_events_repository() {
        let mut rule = delivery_only_rule(&connection(None), "acme/*");
        rule.source_matcher = super::org_wildcard("acme");
        assert_eq!(
            super::for_repository(rule.clone(), "acme/widget").source_matcher,
            "acme/widget"
        );
        rule.source_matcher = "acme/gadget".to_string();
        assert_eq!(
            super::for_repository(rule, "acme/widget").source_matcher,
            "acme/gadget",
            "an exact rule keeps its own matcher"
        );
    }

    #[test]
    fn only_an_opening_the_loop_acts_on_opens_a_task() {
        let mut rule = delivery_only_rule(&connection(None), "acme/widget");
        let filter = super::FilterKey::new("pull_request", "octocat");
        let opened = Some("github:pr:opened:acme/widget#7");
        let triggered = Some("forgejo:pr:check_run_trigger:acme/widget#7:abc");
        assert!(!super::opens_task(opened, Some(&rule), &filter), "no loop");
        rule.id = "loop-1".into();
        assert!(!super::opens_task(triggered, Some(&rule), &filter));

        assert!(super::opens_task(opened, Some(&rule), &filter));
        assert!(!super::opens_task(
            Some("github:ic:42"),
            Some(&rule),
            &filter
        ));
        rule.adapter_config = Some(serde_json::json!({"create_on": "check_run"}));
        assert!(!super::opens_task(opened, Some(&rule), &filter));
        assert!(super::opens_task(triggered, Some(&rule), &filter));
    }

    #[test]
    fn a_delivery_only_rule_cannot_create_tasks() {
        let rule = delivery_only_rule(&connection(Some("u_owner")), "acme/widget");

        assert!(rule.active);
        assert!(rule.workspace_id.is_empty());
        assert!(rule.prompt_template.is_none());
        assert_eq!(rule.event_filter, serde_json::json!([]));
        assert_eq!(rule.source_matcher, "acme/widget");
        assert_eq!(rule.connection_id, "pc_org");
        assert_eq!(rule.run_as_user_id.as_deref(), Some("u_owner"));
    }

    #[test]
    fn an_unowned_connection_still_names_a_run_as_user() {
        let rule = delivery_only_rule(&connection(None), "acme/widget");

        assert_eq!(
            rule.effective_user_id(),
            "u_installer",
            "an org connection owned by nobody must not panic every reader"
        );
    }
}
