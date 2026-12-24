//! Where a Message came from, for the Messages that came from outside T3.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::transcript::TranscriptMessage;
use moatless_types::adapter::{AdapterKind, SCHEDULED_ORIGIN};
use moatless_types::pull_request_key::parse_pull_request_key;

/// What the projection needs to say where a Message came from, beyond the
/// Message row itself: the deployment's own address, for a link back into
/// Moatless, and the names of the Tasks the thread names (those that wrote its
/// Messages, answered its questions or stopped its turns), of which only the
/// ones this reader may see are here.
pub(crate) struct OriginContext<'a> {
    pub frontend_url: &'a str,
    pub source_task_names: &'a HashMap<String, String>,
}

/// The `kind` T3's origin chip knows a GitHub pull request by, whose row's
/// `external_adapter` is `pull_request`.
///
/// arch-allow(duplicate-constant-value): T3's chip vocabulary, not the legacy subject kind.
const GITHUB_PR_CHIP: &str = "github_pr";

/// `task_id` as an `OrchestrationV2ThreadReference`, or `None` for a Task the
/// reader cannot see: neither its id nor its title may reach them.
pub(super) fn thread_reference(
    task_id: Option<&str>,
    origins: &OriginContext<'_>,
) -> Option<Value> {
    let task_id = task_id?;
    let name = origins.source_task_names.get(task_id)?;
    let mut reference = json!({ "threadId": task_id });
    if !name.trim().is_empty() {
        reference["title"] = json!(name);
    }
    Some(reference)
}

/// Where one Message came from, or `None` when it came from inside T3.
///
/// The first arm that matches wins: a Message authored by another Task is a
/// task origin even where it also carries adapter columns.
pub(super) fn message_origin(
    message: &TranscriptMessage,
    origins: &OriginContext<'_>,
) -> Option<Value> {
    if let Some(source_task_id) = message.source_task_id.as_deref() {
        let name = origins.source_task_names.get(source_task_id);
        return Some(json!({
            "kind": "task",
            "label": name,
            // A Task the reader cannot see yields no name and no link: a link
            // they could not follow would be worse than none.
            "url": name.map(|_| format!(
                "{}/tasks/{source_task_id}",
                origins.frontend_url.trim_end_matches('/')
            )),
            "user": Value::Null
        }));
    }
    let adapter = message.external_adapter.as_deref()?;
    // The handle the external system knows the writer by, or — on a row written
    // before that was captured — the Moatless user the send resolved to.
    let author = message
        .external_author
        .as_deref()
        .or(message.sent_by_name.as_deref());
    if adapter == SCHEDULED_ORIGIN {
        // No link: a Loop is configured with the moat CLI and in git, and T3
        // Code has no Loop page for one to open.
        return Some(json!({
            "kind": adapter,
            "label": message.loop_name.as_deref(),
            "url": Value::Null,
            "user": author
        }));
    }
    if AdapterKind::parse(adapter) == Some(AdapterKind::PullRequest) {
        let pull_request = message
            .external_subject_key
            .as_deref()
            .and_then(parse_pull_request_key);
        // The provider is the chip: a non-GitHub one falls back to its name.
        let github = moatless_source_control_github::definition();
        let kind = match &pull_request {
            Some(pr) if pr.provider != github.kind => pr.provider.as_str(),
            _ => GITHUB_PR_CHIP,
        };
        let label = pull_request
            .map(|pr| format!("{}#{}", pr.repository(), pr.number))
            .or_else(|| message.external_subject_key.clone())
            .or_else(|| message.external_source_name.clone());
        return Some(json!({
            "kind": kind,
            "label": label,
            "url": github_pr_url(
                message.external_subject_key.as_deref(),
                message.external_event_id.as_deref()
            ),
            "user": author
        }));
    }
    // The Binding's own name for the subject first: `external_source_name` is
    // whatever matched the subscription, which for Linear is a team id.
    Some(json!({
        "kind": adapter,
        "label": message
            .binding_label
            .as_deref()
            .or(message.external_source_name.as_deref()),
        "url": message.binding_url.as_deref(),
        "user": author
    }))
}

/// The URL a GitHub pull-request comment opens at, from its subject key.
///
/// The subject key carries the repository and PR number; the event id names the
/// fragment. A key that is not a GitHub pull request yields no URL, and an
/// unrecognised or absent event id leaves the reader at the pull request
/// itself.
pub(super) fn github_pr_url(
    subject_key: Option<&str>,
    external_event_id: Option<&str>,
) -> Option<String> {
    let github = moatless_source_control_github::definition();
    let pr = parse_pull_request_key(subject_key?).filter(|pr| pr.provider == github.kind)?;
    let base = github.pull_request_url(&pr);
    let fragment = external_event_id.and_then(|id| {
        id.strip_prefix("github:ic:")
            .map(|comment| format!("#issuecomment-{comment}"))
            .or_else(|| {
                id.strip_prefix("github:rc:")
                    .map(|comment| format!("#discussion_r{comment}"))
            })
    });
    Some(match fragment {
        Some(fragment) => format!("{base}{fragment}"),
        None => base,
    })
}
