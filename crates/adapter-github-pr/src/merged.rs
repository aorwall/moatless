//! Merged-PR notification: candidate derivation and durable execution.
//!
//! Tells tasks still working a pull request that it landed. GitHub has no
//! `merged` action, so this derives from `pull_request` `closed` with
//! `merged: true`, gated by its own name ([`super::config::PR_MERGED`])
//! rather than the carrier's.
//!
//! Recipients are the Bindings auto-close does not own: auto-close winds its
//! own tasks down and appends its own notice ([`super::routing`]); this
//! notifies everyone else, so the two kinds never both deliver to one Task.

use std::fmt::Write;

use tracing::{debug, info};

use moatless_adapter_model::error::AdapterError;
use moatless_loops::adapters::subject_events::{SubjectEvent, route_subject_event};
use moatless_types::adapter::AdapterConnection;
use moatless_types::adapter::AdapterKind;
use moatless_types::adapter::TaskBinding;
use moatless_types::adapter::{Audience, InboundMessage};
use moatless_types::loops::SubscriptionMatch;

use super::delivery::ADAPTER;
use super::router::GithubPrInboundRouter;
use super::routing::{ADAPTER_LABEL, SUBJECT_KIND};
use super::subject::PullRequestSubject;

/// The merged pull request, as parsed from the webhook that announced it.
///
/// Serializable: carried as the payload of a `github.pr_merged` Adapter
/// delivery record (see [`super::delivery`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct MergedPr {
    pub(super) pr_number: u64,
    pub(super) title: String,
    pub(super) html_url: String,
    /// Login GitHub names as having merged it, falling back to the webhook
    /// sender when `merged_by` is absent.
    pub(super) merged_by: String,
    #[serde(default)]
    pub(super) pr_author_login: Option<String>,
    pub(super) base_ref: String,
    pub(super) head_ref: String,
    pub(super) merge_commit_sha: String,
}

/// Facts persisted for one durable merged-PR notification.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Execution {
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) merged: MergedPr,
}

/// Derive a merged-PR candidate from an event without I/O.
///
/// `closed` with `merged: false` is a pull request abandoned rather than
/// landed, and produces no candidate.
pub(super) fn candidate(event_type: &str, payload: &serde_json::Value) -> Option<MergedPr> {
    if event_type != "pull_request"
        || payload.get("action").and_then(serde_json::Value::as_str) != Some("closed")
    {
        return None;
    }
    let pr = payload.get("pull_request")?;
    if pr.get("merged").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let pr_number = pr.get("number").and_then(serde_json::Value::as_u64)?;
    let merged_by = pr
        .pointer("/merged_by/login")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            payload
                .pointer("/sender/login")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("")
        .to_string();

    Some(MergedPr {
        pr_number,
        title: string_at(pr, "/title"),
        html_url: string_at(pr, "/html_url"),
        merged_by,
        pr_author_login: super::webhook::pr_author_login(payload).map(str::to_string),
        base_ref: string_at(pr, "/base/ref"),
        head_ref: string_at(pr, "/head/ref"),
        merge_commit_sha: string_at(pr, "/merge_commit_sha"),
    })
}

fn string_at(value: &serde_json::Value, pointer: &str) -> String {
    value
        .pointer(pointer)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Render the merged-PR notification body. `post_merge_follows` adds that the
/// pipeline result is still to come: an agent told only of the merge watches
/// the runs itself.
pub(super) fn merged_text(
    merged: &MergedPr,
    owner: &str,
    repo: &str,
    post_merge_follows: bool,
) -> String {
    let mut text = format!(
        "## ✅ Pull Request Merged: {owner}/{repo}#{pr_number}\n\n\
         **Title:** {title}\n",
        pr_number = merged.pr_number,
        title = merged.title,
    );
    if !merged.merged_by.is_empty() {
        let _ = writeln!(text, "**Merged by:** @{}", merged.merged_by);
    }
    if !merged.head_ref.is_empty() && !merged.base_ref.is_empty() {
        let _ = writeln!(
            text,
            "**Branch:** {} → {}",
            merged.head_ref, merged.base_ref
        );
    }
    if !merged.merge_commit_sha.is_empty() {
        let short = &merged.merge_commit_sha[..7.min(merged.merge_commit_sha.len())];
        let _ = writeln!(text, "**Merge commit:** `{short}`");
    }
    if !merged.html_url.is_empty() {
        let _ = writeln!(text, "**Link:** {}", merged.html_url);
    }
    if post_merge_follows {
        text.push_str(
            "\nA message with the post-merge pipeline result follows: one when every \
             workflow on the merge commit passes, or one per run that fails. Wait for it \
             rather than watching runs with `gh run watch`.\n",
        );
    }
    text
}

/// Whether `binding`'s Task also hears the post-merge pipeline result.
fn hears_post_merge(rule: &SubscriptionMatch, binding: &TaskBinding) -> bool {
    super::routing::notified_events(Some(rule), binding)
        .iter()
        .any(|event| event == super::config::POST_MERGE)
}

/// True when the PR close owns this Binding's Task.
///
/// [`GithubPrInboundRouter::close_subject`] delivers its own close notice to
/// each Task it reaches, so a merged notice here would tell the Task twice.
fn auto_close_owns(rule: &SubscriptionMatch, binding: &TaskBinding) -> bool {
    super::routing::closes_with_pr(rule, rule.close_task_on_close, binding)
}

impl GithubPrInboundRouter {
    /// Execute one durable merged-PR notification.
    ///
    /// Needs no GitHub credential (everything is already in the admitting
    /// webhook). A pull request with no Task left to tell is a skip, not a
    /// failure; a failed delivery retries, deduped by the per-Binding receipt
    /// keyed on [`super::external_id::pr_merged`].
    pub(super) async fn run_pr_merged(
        &self,
        connection: &AdapterConnection,
        rule: &SubscriptionMatch,
        filter: &crate::config::FilterKey,
        execution: &Execution,
    ) -> Result<(), AdapterError> {
        let merged = &execution.merged;
        let subject_key =
            PullRequestSubject::github(&execution.owner, &execution.repo, merged.pr_number).key();

        let recipients: Vec<TaskBinding> = self
            .task_bindings
            .for_subject(ADAPTER, SUBJECT_KIND, &subject_key)
            .await?
            .into_iter()
            .filter(|binding| binding.is_active() && !auto_close_owns(rule, binding))
            .collect();
        let recipients = self.unmuted(Some(rule), filter, recipients).await?;
        if recipients.is_empty() {
            debug!(
                subject_key,
                "No task to tell about the merge; skipping merged-PR notice"
            );
            return Ok(());
        }

        let user_id = moatless_adapter_pull_request::sender::resolve_sender_user(
            super::delivery::ADAPTER,
            &merged.merged_by,
            merged.pr_author_login.as_deref(),
            rule,
            self.users.as_ref(),
        )
        .await;
        let (told, untold): (Vec<_>, Vec<_>) = recipients
            .into_iter()
            .partition(|binding| hears_post_merge(rule, binding));
        for (post_merge_follows, bindings) in [(true, told), (false, untold)] {
            if bindings.is_empty() {
                continue;
            }
            let notice = InboundMessage {
                adapter_kind: AdapterKind::PullRequest,
                source_id: rule.source_matcher.clone(),
                thread_id: Some(merged.pr_number.to_string()),
                message_thread_id: merged.pr_number.to_string(),
                user_id: user_id.clone(),
                author: moatless_types::adapter::author_handle(&merged.merged_by),
                sender_external_id: None,
                requester: None,
                text: merged_text(
                    merged,
                    &execution.owner,
                    &execution.repo,
                    post_merge_follows,
                ),
                file_ids: vec![],
                attachments: Vec::new(),
                thread_properties: serde_json::json!({
                    "owner": execution.owner,
                    "repo": execution.repo,
                    "pr_number": merged.pr_number,
                }),
                adapter_context: serde_json::json!({}),
                external_event_id: Some(super::external_id::pr_merged(
                    &PullRequestSubject::github(
                        &execution.owner,
                        &execution.repo,
                        merged.pr_number,
                    ),
                )),
                source_task_id: None,
                audience: Audience::Everyone,
                replies_to: Vec::new(),
                event: Some(super::config::inbound_event(super::config::PR_MERGED)),
            };
            info!(
                subject_key,
                recipients = bindings.len(),
                post_merge_follows,
                "Delivering merged-PR notification"
            );
            route_subject_event(
                &self.routing,
                connection,
                rule,
                &notice,
                SubjectEvent {
                    adapter_label: ADAPTER_LABEL,
                    binding_provider: ADAPTER,
                    subject_kind: SUBJECT_KIND,
                    subject_key: &subject_key,
                    bindings,
                    made_by: None,
                    new_task_binding_id: None,
                },
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use moatless_adapter_model::binding::ADAPTER_EVENT_BINDING_ORIGIN;
    use moatless_types::access_control::Scope;
    use moatless_types::adapter::AdapterKind;
    use moatless_types::loops::RoutingMode;

    use super::*;

    fn closed_payload(merged: bool, merged_by: Option<&str>) -> serde_json::Value {
        let mut pr = serde_json::json!({
            "number": 42,
            "title": "feat: land it",
            "html_url": "https://github.com/soaplabs/repo/pull/42",
            "merged": merged,
            "merge_commit_sha": "abcdef0123456789",
            "base": {"ref": "main"},
            "head": {"ref": "feature"},
        });
        if let Some(login) = merged_by {
            pr["merged_by"] = serde_json::json!({"login": login});
        }
        serde_json::json!({
            "action": "closed",
            "sender": {"login": "webhook-sender"},
            "pull_request": pr,
        })
    }

    fn rule(id: &str, close_task_on_close: bool) -> SubscriptionMatch {
        SubscriptionMatch {
            name: "test-loop".to_string(),
            id: id.into(),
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
            agent_profile: moatless_types::agent::AgentProfile::ClaudeCode,
            model: None,
            close_after_settled_days: None,
            settle_after_hours: None,
            node_selector: None,
            stop_when_done: None,
            room: None,
            message_buffer_seconds: None,
            output_schema: None,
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

    fn binding(origin: &str, loop_id: Option<&str>) -> TaskBinding {
        TaskBinding {
            id: "tb_1".into(),
            task_id: "task-1".into(),
            adapter_kind: AdapterKind::PullRequest,
            subject_kind: SUBJECT_KIND.into(),
            subject_key: "soaplabs/repo#42".into(),
            connection_id: "pc_test".into(),
            loop_id: loop_id.map(str::to_string),
            destination_config: serde_json::json!({}),
            metadata: serde_json::json!({}),
            last_external_event_id: None,
            origin: origin.into(),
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

    #[test]
    fn only_a_landed_pull_request_is_a_candidate() {
        let merged = candidate("pull_request", &closed_payload(true, Some("alice")))
            .expect("a merged close is a candidate");
        assert_eq!(merged.pr_number, 42);
        assert_eq!(merged.merged_by, "alice");
        assert_eq!(merged.base_ref, "main");
        assert_eq!(merged.head_ref, "feature");
        assert_eq!(merged.merge_commit_sha, "abcdef0123456789");

        // Abandoned, not landed.
        assert!(candidate("pull_request", &closed_payload(false, Some("alice"))).is_none());
        // Every other action and event on the same payload shape.
        for (event_type, action) in [
            ("pull_request", "opened"),
            ("pull_request", "synchronize"),
            ("pull_request_review", "closed"),
            ("issue_comment", "closed"),
        ] {
            let mut payload = closed_payload(true, Some("alice"));
            payload["action"] = serde_json::json!(action);
            assert!(
                candidate(event_type, &payload).is_none(),
                "{event_type}/{action}"
            );
        }
    }

    #[test]
    fn the_webhook_sender_stands_in_for_an_absent_merged_by() {
        let merged =
            candidate("pull_request", &closed_payload(true, None)).expect("still a candidate");
        assert_eq!(merged.merged_by, "webhook-sender");
    }

    #[test]
    fn merged_text_names_the_pull_request_and_omits_what_the_payload_lacks() {
        let merged = candidate("pull_request", &closed_payload(true, Some("alice")))
            .expect("a merged close is a candidate");
        let text = merged_text(&merged, "soaplabs", "repo", false);
        assert!(text.contains("## ✅ Pull Request Merged: soaplabs/repo#42"));
        assert!(text.contains("**Title:** feat: land it"));
        assert!(text.contains("**Merged by:** @alice"));
        assert!(text.contains("**Branch:** feature → main"));
        assert!(text.contains("**Merge commit:** `abcdef0`"));
        assert!(text.contains("**Link:** https://github.com/soaplabs/repo/pull/42"));

        let bare = MergedPr {
            html_url: String::new(),
            merged_by: String::new(),
            base_ref: String::new(),
            head_ref: String::new(),
            merge_commit_sha: String::new(),
            ..merged
        };
        let text = merged_text(&bare, "soaplabs", "repo", false);
        assert!(text.contains("## ✅ Pull Request Merged: soaplabs/repo#42"));
        for absent in [
            "**Merged by:**",
            "**Branch:**",
            "**Merge commit:**",
            "**Link:**",
        ] {
            assert!(!text.contains(absent), "{absent}");
        }
    }

    #[test]
    fn a_task_that_hears_the_pipeline_result_is_told_to_wait_for_it() {
        let merged = candidate("pull_request", &closed_payload(true, Some("alice")))
            .expect("a merged close is a candidate");
        assert!(
            merged_text(&merged, "soaplabs", "repo", true)
                .contains("Wait for it rather than watching runs with `gh run watch`.")
        );
        assert!(!merged_text(&merged, "soaplabs", "repo", false).contains("gh run watch"));

        let mut filtering = rule("ir_1", false);
        filtering.adapter_config = Some(serde_json::json!({ "ignored_events": ["post_merge"] }));
        let own = binding(ADAPTER_EVENT_BINDING_ORIGIN, Some("ir_1"));
        assert!(!hears_post_merge(&filtering, &own));
        assert!(hears_post_merge(
            &filtering,
            &binding("connected_thread", None)
        ));
        assert!(hears_post_merge(&rule("ir_1", false), &own));
    }

    /// The recipient split is what keeps this kind and `github.close`
    /// independent of the order they run in, so it is asserted on the predicate
    /// rather than left to the two handlers to agree on at runtime.
    #[test]
    fn auto_close_owns_only_the_tasks_its_own_trigger_created() {
        let closing = rule("ir_1", true);
        assert!(auto_close_owns(
            &closing,
            &binding(ADAPTER_EVENT_BINDING_ORIGIN, Some("ir_1"))
        ));
        // A task that connected itself to the pull request, e.g. by opening it.
        assert!(!auto_close_owns(
            &closing,
            &binding("connected_thread", Some("ir_1"))
        ));
        // Another trigger's task; this one is not closing it.
        assert!(!auto_close_owns(
            &closing,
            &binding(ADAPTER_EVENT_BINDING_ORIGIN, Some("ir_2"))
        ));
        // A trigger that leaves its tasks open closes nothing, so it owns none
        // of them and every binding hears about the merge.
        let keeping = rule("ir_1", false);
        assert!(!auto_close_owns(
            &keeping,
            &binding(ADAPTER_EVENT_BINDING_ORIGIN, Some("ir_1"))
        ));
    }

    /// `moat gh pr create --close-task-on-close` hands the Task to the close,
    /// under any trigger or none.
    #[test]
    fn the_close_owns_an_opted_in_binding_while_it_is_active() {
        let mut opted_in = binding("connected_thread", None);
        opted_in.metadata = serde_json::json!({ "close_on_subject_close": true });
        assert!(auto_close_owns(&rule("ir_1", false), &opted_in));
        assert!(auto_close_owns(&rule("ir_1", true), &opted_in));
        opted_in.state = moatless_types::adapter::BindingState::Inactive { at: None };
        assert!(!auto_close_owns(&rule("ir_1", true), &opted_in));
    }
}
