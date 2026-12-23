//! Resolve parsed Loop declarations into persistence inputs.

use super::error::LoopError;
use super::models::{LoopFrontmatter, ParsedLoop, SourceMatcher};
use super::reconcile::LoopSyncService;
use crate::loops::models::{
    ManagedLoopSource, ManagedLoopUpsert, NewAdapterEventSource, NewScheduleSource,
};
use crate::loops::schedule::next_fire_at;
use chrono::{DateTime, Utc};
use moatless_core::access_policies::AccessPolicies;
use moatless_tasks::agent::catalog;
use moatless_tasks::turn_output::schema::{check_ask, check_schema};
use moatless_types::access_control::{Actor, ScopeContext};
use moatless_types::adapter::AdapterKind;
use moatless_types::agent::{AgentProfile, AgentProperties};
use moatless_types::loops::RoutingMode;
use moatless_workspace_types::repository::{Repository, RepositoryRemote};
use tracing::warn;

/// Resolved values for one loop, ready to write to the loop tables.
pub(super) struct ResolvedLoop {
    /// Display name for `loops.name`, from the required `name` frontmatter.
    name: String,
    routing_mode: RoutingMode,
    /// See [`moatless_types::loops::LoopContext::workspace_id`].
    workspace_id: String,
    agent_profile: AgentProfile,
    model: Option<String>,
    prompt: Option<String>,
    tag_ids: Vec<String>,
    skills: Vec<String>,
    memory_preload: Vec<String>,
    policy: Option<String>,
    agent_properties: AgentProperties,
    close_after_settled_days: Option<i32>,
    settle_after_hours: Option<i32>,
    stop_when_done: Option<bool>,
    message_buffer_seconds: Option<i32>,
    output_schema: Option<serde_json::Value>,
    room: Option<moatless_types::loops::RoomSpec>,
    fallback_to_other_agent: bool,
    source: ResolvedSource,
}

/// What fires the Loop, and so its `LoopKind`.
enum ResolvedSource {
    Adapter(ResolvedAdapterSource),
    Schedule(ResolvedScheduleSource),
}

struct ResolvedAdapterSource {
    adapter_kind: AdapterKind,
    connection_id: String,
    source_matcher: String,
    /// See [`NewAdapterEventSource::extra_source_matchers`].
    extra_source_matchers: Vec<String>,
    event_filter: serde_json::Value,
    adapter_config: Option<serde_json::Value>,
}

struct ResolvedScheduleSource {
    cron_expression: String,
    timezone: String,
    message_template: String,
    next_fire_at: DateTime<Utc>,
}

pub(super) enum ResolveOutcome {
    Resolved(Box<ResolvedLoop>),
    Skipped(String),
}

/// The agent a Loop declaration runs on: its `agentProfile`, else the default.
pub(super) fn declared_agent_profile(fm: &LoopFrontmatter) -> Result<AgentProfile, String> {
    fm.agent_profile
        .as_deref()
        .map_or(Ok(AgentProfile::ClaudeCode), str::parse)
}

/// The `memory.preload` patterns a Loop declaration lists, or why one is
/// unusable.
fn declared_memory_preload(fm: &LoopFrontmatter) -> Result<Vec<String>, String> {
    moatless_types::memory::checked_preload(fm.memory.clone().unwrap_or_default().preload)
}

/// Why the policy a Loop declaration's `policy` gives is unusable: the
/// deployment defines none by that name, it is a `compatibility:` one once
/// `accessPolicies` is declared, or it mixes Sealed and Trusted profiles. The
/// Loop still syncs with that name stored, so its Tasks are refused at
/// compile rather than keep a policy it no longer names.
pub(super) fn unusable_policy(fm: &LoopFrontmatter, policies: &AccessPolicies) -> Option<String> {
    let policy = fm.policy.as_ref()?;
    policies.check_loop_policy(policy, "LOOP.md `policy`").err()
}

/// `in` is required exactly when `via` is not the Loop's `on`: the triggering
/// event is the room's origin otherwise, and an `in` beside it would let the
/// room open from an announcement before that event's thread is bound.
fn checked_room(fm: &LoopFrontmatter) -> Result<(), String> {
    let Some(room) = &fm.room else {
        return Ok(());
    };
    let on = fm.on.trim();
    match (room.anchor.is_some(), on == room.via.as_str()) {
        (false, false) => Err(format!(
            "room: `in` is required when `via` ({}) is not the Loop's `on` ({on})",
            room.via
        )),
        (true, true) => Err(format!(
            "room: `in` must be omitted when `via` is the Loop's `on` ({on}); the room opens from the triggering thread"
        )),
        _ => Ok(()),
    }
}

impl LoopSyncService {
    /// Resolve a parsed loop into persistence values. DB errors propagate; no
    /// connection, an invalid cron or an unknown `on` become `Skipped`.
    pub(super) async fn resolve_loop(
        &self,
        repo: &Repository,
        parsed: &ParsedLoop,
    ) -> Result<ResolveOutcome, LoopError> {
        let fm = &parsed.frontmatter;

        let routing_mode = match fm.routing_mode.as_deref() {
            None => RoutingMode::BySubject,
            Some(s) => match RoutingMode::try_from(s) {
                Ok(rm) => rm,
                Err(e) => return Ok(ResolveOutcome::Skipped(format!("invalid routingMode: {e}"))),
            },
        };

        if let Err(e) = checked_room(fm) {
            return Ok(ResolveOutcome::Skipped(e));
        }

        // A named Workspace must be one this repository is placed in: firing into
        // any other would run the Loop against a checkout it never declared. An
        // unnamed one resolves to the repository's own Workspace, primary
        // placement first, because every Loop stores a concrete Workspace.
        let placed = self.workspaces.for_repository(&repo.id).await?;
        let declared_workspace = fm.workspace.as_deref().map(str::trim);
        // `auto` resolves each Task's Workspace from its pull request's
        // repository; the Loop still stores this repository's own as the
        // concrete one every Loop carries.
        if declared_workspace == Some(super::super::check_run_trigger::AUTO_WORKSPACE)
            && (!is_pull_request_trigger(&fm.on)
                || !super::super::check_run_trigger::creates_on_check_run(
                    fm.adapter_config.as_ref(),
                ))
        {
            return Ok(ResolveOutcome::Skipped(
                "`workspace: auto` needs `on: pull_request` with `adapterConfig.create_on: check_run`"
                    .to_string(),
            ));
        }
        let workspace_id = match declared_workspace {
            None | Some("") | Some(super::super::check_run_trigger::AUTO_WORKSPACE) => {
                let Some(workspace) = placed.into_iter().next() else {
                    return Ok(ResolveOutcome::Skipped(
                        "no workspace holds this repository — declare `workspace:` or place it in one"
                            .to_string(),
                    ));
                };
                workspace.id
            }
            Some(name) => {
                let Some(workspace) = placed.into_iter().find(|w| w.name == name) else {
                    return Ok(ResolveOutcome::Skipped(format!(
                        "no workspace named `{name}` holds this repository"
                    )));
                };
                workspace.id
            }
        };

        let agent_profile = match declared_agent_profile(fm) {
            Ok(profile) => profile,
            Err(e) => return Ok(ResolveOutcome::Skipped(e)),
        };
        let memory_preload = match declared_memory_preload(fm) {
            Ok(patterns) => patterns,
            Err(e) => return Ok(ResolveOutcome::Skipped(e)),
        };
        let policy = fm.policy.clone();
        let model = fm.model.clone();
        if let Err(e) = catalog::validate_agent_model(agent_profile, model.as_deref()) {
            return Ok(ResolveOutcome::Skipped(e));
        }
        let prompt = if parsed.prompt_body.is_empty() {
            None
        } else {
            Some(parsed.prompt_body.clone())
        };

        // Resolve tag names → ids, creating any that don't exist yet.
        let tag_ids: Vec<String> = match fm.tags.as_deref() {
            Some(names) if !names.is_empty() => self.tags.resolve(names).await?,
            _ => Vec::new(),
        };

        // Skill names are not resolved here: a skill exists on the pod that runs
        // the task, not in this database.
        let skills = fm.skills.clone().unwrap_or_default();

        let source = match fm.on.trim() {
            on if is_pull_request_trigger(on) => {
                let Some(remote) = repo.remote.as_ref() else {
                    return Ok(ResolveOutcome::Skipped(
                        "repository has no remote URL".to_string(),
                    ));
                };
                let Some(parsed) = remote.host_repo.as_ref() else {
                    return Ok(ResolveOutcome::Skipped(format!(
                        "cannot resolve a repository from {}",
                        remote.url
                    )));
                };
                // Connections are one Adapter kind per provider, named as the
                // provider is.
                let Some(kind) = AdapterKind::parse(parsed.provider().as_str()) else {
                    return Ok(ResolveOutcome::Skipped(format!(
                        "no pull request adapter serves {}",
                        parsed.provider()
                    )));
                };
                let adapter_kind = kind.as_str();
                let (owner, repo_name) = (parsed.owner(), parsed.name());
                let Some(connection) = self
                    .adapter_connections
                    .for_repository(adapter_kind, parsed.host(), owner)
                    .await?
                else {
                    return Ok(ResolveOutcome::Skipped(format!(
                        "no {adapter_kind} connection for org `{owner}` or host `{}` — set up \
                         the {adapter_kind} App or webhook connection first",
                        parsed.host()
                    )));
                };
                let source_matcher = match single_source_matcher(fm) {
                    Ok(matcher) => matcher.unwrap_or_else(|| format!("{owner}/{repo_name}")),
                    Err(reason) => return Ok(ResolveOutcome::Skipped(reason)),
                };
                if let Some(e) = super::super::check_run_trigger::adapter_source_error(
                    adapter_kind,
                    &source_matcher,
                    fm.adapter_config.as_ref(),
                ) {
                    return Ok(ResolveOutcome::Skipped(e));
                }
                if super::super::check_run_trigger::is_org_wildcard(&source_matcher)
                    && source_matcher.strip_suffix("/*") != Some(owner)
                {
                    return Ok(ResolveOutcome::Skipped(format!(
                        "source matcher `{source_matcher}` names another org than `{owner}`, whose connection this loop uses"
                    )));
                }
                let event_filter = fm
                    .event_filter
                    .clone()
                    .unwrap_or_else(|| serde_json::json!([]));
                ResolvedSource::Adapter(ResolvedAdapterSource {
                    adapter_kind: kind,
                    connection_id: connection.id,
                    source_matcher,
                    extra_source_matchers: Vec::new(),
                    event_filter,
                    adapter_config: fm.adapter_config.clone(),
                })
            }
            "slack" => {
                // Resolve the slack connection from `teamId`, or fall back to the
                // single configured slack connection when unambiguous.
                let connection = if let Some(team) = fm.team_id.as_deref() {
                    let Some(connection) = self
                        .adapter_connections
                        .by_external_account("slack", team)
                        .await?
                    else {
                        return Ok(ResolveOutcome::Skipped(format!(
                            "no slack connection for team `{team}`"
                        )));
                    };
                    connection
                } else {
                    let conns = self.adapter_connections.by_provider("slack").await?;
                    match conns.as_slice() {
                        [one] => one.clone(),
                        [] => {
                            return Ok(ResolveOutcome::Skipped(
                                "no slack connection configured".to_string(),
                            ));
                        }
                        _ => {
                            return Ok(ResolveOutcome::Skipped(
                                "multiple slack connections — set teamId".to_string(),
                            ));
                        }
                    }
                };
                let (source_matcher, extra_source_matchers) =
                    match slack_source_matchers(fm.source_matcher.as_ref()) {
                        Ok(matchers) => matchers,
                        Err(reason) => return Ok(ResolveOutcome::Skipped(reason)),
                    };
                let event_filter = fm
                    .event_filter
                    .clone()
                    .unwrap_or_else(|| serde_json::json!([]));
                ResolvedSource::Adapter(ResolvedAdapterSource {
                    adapter_kind: AdapterKind::Slack,
                    connection_id: connection.id,
                    source_matcher,
                    extra_source_matchers,
                    event_filter,
                    adapter_config: fm.adapter_config.clone(),
                })
            }
            "linear" => {
                // Resolve the Linear connection from `teamId` (the Linear
                // workspace/organization id), or fall back to the single configured
                // Linear connection when unambiguous.
                let connection = if let Some(org) = fm.team_id.as_deref() {
                    let Some(connection) = self
                        .adapter_connections
                        .by_external_account("linear", org)
                        .await?
                    else {
                        return Ok(ResolveOutcome::Skipped(format!(
                            "no linear connection for workspace `{org}`"
                        )));
                    };
                    connection
                } else {
                    let conns = self.adapter_connections.by_provider("linear").await?;
                    match conns.as_slice() {
                        [one] => one.clone(),
                        [] => {
                            return Ok(ResolveOutcome::Skipped(
                                "no linear connection configured".to_string(),
                            ));
                        }
                        _ => {
                            return Ok(ResolveOutcome::Skipped(
                                "multiple linear connections — set teamId (workspace id)"
                                    .to_string(),
                            ));
                        }
                    }
                };
                // The listen scope is the Linear TEAM uuid — required, no
                // `owner/repo` default (issue events are routed by team).
                let source_matcher = match single_source_matcher(fm) {
                    Ok(Some(matcher)) => matcher,
                    Ok(None) => {
                        return Ok(ResolveOutcome::Skipped(
                            "linear loop missing sourceMatcher (team id)".to_string(),
                        ));
                    }
                    Err(reason) => return Ok(ResolveOutcome::Skipped(reason)),
                };
                let event_filter = fm
                    .event_filter
                    .clone()
                    .unwrap_or_else(|| serde_json::json!([]));
                ResolvedSource::Adapter(ResolvedAdapterSource {
                    adapter_kind: AdapterKind::Linear,
                    connection_id: connection.id,
                    source_matcher,
                    extra_source_matchers: Vec::new(),
                    event_filter,
                    adapter_config: Some(build_linear_adapter_config(fm)),
                })
            }
            "schedule" => {
                let sched = fm.schedule.as_ref();
                let Some(cron) = sched
                    .and_then(|s| s.cron.clone())
                    .filter(|c| !c.trim().is_empty())
                else {
                    return Ok(ResolveOutcome::Skipped(
                        "schedule loop missing schedule.cron".to_string(),
                    ));
                };
                let next_fire = match next_fire_at(&cron) {
                    Ok(t) => t,
                    Err(e) => {
                        return Ok(ResolveOutcome::Skipped(format!(
                            "invalid cron: Invalid request: {e}"
                        )));
                    }
                };
                let timezone = sched
                    .and_then(|s| s.timezone.clone())
                    .unwrap_or_else(|| "UTC".to_string());
                let message_template = sched
                    .and_then(|s| s.message.clone())
                    .unwrap_or_else(|| default_schedule_message(&fm.name));
                ResolvedSource::Schedule(ResolvedScheduleSource {
                    cron_expression: cron,
                    timezone,
                    message_template,
                    next_fire_at: next_fire,
                })
            }
            other => {
                return Ok(ResolveOutcome::Skipped(format!(
                    "unknown `on` value: {other}"
                )));
            }
        };

        if let Err(reason) = checked_output_schema(fm, &source) {
            return Ok(ResolveOutcome::Skipped(reason));
        }

        Ok(ResolveOutcome::Resolved(Box::new(ResolvedLoop {
            name: fm.name.clone(),
            routing_mode,
            workspace_id,
            agent_profile,
            model,
            prompt,
            tag_ids,
            skills,
            memory_preload,
            policy,
            agent_properties: fm.agent_properties.clone().unwrap_or_default(),
            close_after_settled_days: fm.close_after_settled_days,
            settle_after_hours: fm.settle_after_hours,
            stop_when_done: fm.stop_when_done,
            message_buffer_seconds: fm.message_buffer_seconds,
            output_schema: fm.output_schema.clone(),
            room: fm.room.clone(),
            fallback_to_other_agent: fm.fallback_to_other_agent.unwrap_or(true),
            source,
        })))
    }
}

/// Convert one resolved Git declaration into the store's reconciliation input.
pub(super) fn managed_loop_input(
    repo: &Repository,
    ctx: &ScopeContext,
    parsed: &ParsedLoop,
    resolved: &ResolvedLoop,
) -> ManagedLoopUpsert {
    let created_by = repo
        .created_by
        .clone()
        .unwrap_or_else(|| ctx.user_id.clone());

    let source = match &resolved.source {
        ResolvedSource::Adapter(a) => ManagedLoopSource::AdapterEvent(NewAdapterEventSource {
            adapter_kind: a.adapter_kind,
            connection_id: a.connection_id.clone(),
            source_matcher: a.source_matcher.clone(),
            extra_source_matchers: a.extra_source_matchers.clone(),
            source_name: None,
            event_filter: a.event_filter.clone(),
            adapter_config: a.adapter_config.clone(),
            allow_direct_send: parsed.frontmatter.allow_direct_send,
            close_task_on_close: parsed.frontmatter.close_task_on_close.unwrap_or(true),
            notify_on_success: false,
        }),
        ResolvedSource::Schedule(s) => ManagedLoopSource::Schedule(NewScheduleSource {
            cron_expression: s.cron_expression.clone(),
            timezone: s.timezone.clone(),
            message_template: s.message_template.clone(),
            next_fire_at: s.next_fire_at,
        }),
    };

    ManagedLoopUpsert {
        source_repository_id: repo.id.clone(),
        workspace_id: resolved.workspace_id.clone(),
        source_key: parsed.dir_name.clone(),
        source_config_path: format!(".moatless/loops/{}/LOOP.md", parsed.dir_name),
        trigger_name: resolved.name.clone(),
        scope: repo.scope,
        owner_user_id: repo.owner_user_id.clone(),
        created_by,
        routing_mode: resolved.routing_mode,
        prompt: resolved.prompt.clone(),
        tag_ids: resolved.tag_ids.clone(),
        skills: resolved.skills.clone(),
        memory_preload: resolved.memory_preload.clone(),
        policy: resolved.policy.clone(),
        agent_properties: resolved.agent_properties.clone(),
        agent_profile: resolved.agent_profile,
        model: resolved.model.clone(),
        close_after_settled_days: resolved.close_after_settled_days,
        settle_after_hours: resolved.settle_after_hours,
        stop_when_done: resolved.stop_when_done,
        message_buffer_seconds: resolved.message_buffer_seconds,
        output_schema: resolved.output_schema.clone(),
        room: resolved.room.clone(),
        fallback_to_other_agent: resolved.fallback_to_other_agent,
        source,
    }
}

impl LoopSyncService {
    /// The caller's own token for the repository's host, for loop fetching;
    /// `None`, an anonymous fetch, when they have not connected the host or it
    /// cannot be minted.
    pub(super) async fn resolve_token(
        &self,
        ctx: &ScopeContext,
        remote: &RepositoryRemote,
    ) -> Option<String> {
        let repo = remote.host_repo.as_ref()?;
        match self
            .git_host_tokens
            .token(&Actor::caller(ctx), &repo.credential_account())
            .await
        {
            Ok(token) => Some(token),
            Err(e) => {
                warn!(error = %e, "Loop sync: fetching unauthenticated");
                None
            }
        }
    }
}

// =========================================================================
// Pure helpers (unit-tested below)
// =========================================================================

/// Refuse an `outputSchema` no value can be checked against, and one whose
/// schedule message is a slash command, which takes no output schema.
fn checked_output_schema(fm: &LoopFrontmatter, source: &ResolvedSource) -> Result<(), String> {
    let Some(schema) = &fm.output_schema else {
        return Ok(());
    };
    match source {
        ResolvedSource::Schedule(schedule) => check_ask(schema, &schedule.message_template),
        ResolvedSource::Adapter(_) => check_schema(schema),
    }
    .map_err(|e| format!("outputSchema: {e}"))
}

/// Default kickoff message for a schedule loop with no explicit
/// `schedule.message`.
pub(crate) fn default_schedule_message(loop_name: &str) -> String {
    format!("Run the `{loop_name}` loop.")
}

/// Build `adapter_config` for an `on: linear` loop.
///
/// Merges the user's `adapterConfig` object with the loop's first-class
/// status/project/label knobs, defaulting `create_on_status_entry` on unless
/// set (opt out via `createOnStatusEntry: false` for mention-mode only).
pub(crate) fn build_linear_adapter_config(fm: &LoopFrontmatter) -> serde_json::Value {
    let mut obj = match fm.adapter_config.clone() {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    if let Some(create) = fm.create_on_status_entry {
        // First-class field wins (consistent with trigger_states/project_ids).
        obj.insert(
            "create_on_status_entry".to_string(),
            serde_json::Value::Bool(create),
        );
    } else {
        // Preserve the `adapterConfig` escape hatch and the default-on behavior.
        obj.entry("create_on_status_entry".to_string())
            .or_insert(serde_json::Value::Bool(true));
    }
    if let Some(states) = fm.trigger_states.as_ref() {
        obj.insert("trigger_states".to_string(), serde_json::json!(states));
    }
    if let Some(projects) = fm.project_ids.as_ref() {
        obj.insert("project_ids".to_string(), serde_json::json!(projects));
    }
    if let Some(labels) = fm.require_labels.as_ref() {
        obj.insert("require_labels".to_string(), serde_json::json!(labels));
    }
    if let Some(start) = fm.start_state.as_ref() {
        obj.insert("start_state".to_string(), serde_json::json!(start));
    }
    serde_json::Value::Object(obj)
}

/// The one `sourceMatcher` a non-Slack Loop declares, or why a list is
/// refused.
fn single_source_matcher(fm: &LoopFrontmatter) -> Result<Option<String>, String> {
    match &fm.source_matcher {
        None => Ok(None),
        Some(SourceMatcher::One(matcher)) => Ok(Some(matcher.clone())),
        Some(SourceMatcher::Many(_)) => Err(format!(
            "`on: {}` takes one sourceMatcher; only `on: slack` accepts a list",
            fm.on.trim()
        )),
    }
}

/// A Slack Loop's channels: the first becomes `source_matcher`, the rest
/// `extra_source_matchers`. A list may not hold `*`: the wildcard query reads
/// only `source_matcher`.
fn slack_source_matchers(matcher: Option<&SourceMatcher>) -> Result<(String, Vec<String>), String> {
    // Unlike github there is no `owner/repo` default — the channel id is required.
    let missing = || "slack loop missing sourceMatcher (channel id)".to_string();
    let list = match matcher {
        None => return Err(missing()),
        Some(SourceMatcher::One(channel)) => return Ok((channel.clone(), Vec::new())),
        Some(SourceMatcher::Many(list)) => list,
    };
    let Some((first, rest)) = list.split_first() else {
        return Err(missing());
    };
    if list.iter().any(|channel| channel.trim() == "*") {
        return Err("a sourceMatcher list cannot hold `*`".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(dup) = list.iter().find(|channel| !seen.insert(channel.as_str())) {
        return Err(format!("sourceMatcher lists `{dup}` more than once"));
    }
    Ok((first.clone(), rest.to_vec()))
}

/// Whether a LOOP.md `on:` names pull-request events: `pull_request`, or the
/// `github_pr` existing LOOP.md files still say.
fn is_pull_request_trigger(on: &str) -> bool {
    matches!(on.trim(), "pull_request" | "github_pr")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::sync::models::LoopMemory;

    #[test]
    fn pull_request_and_its_github_pr_alias_are_one_trigger() {
        assert!(is_pull_request_trigger("pull_request"));
        assert!(is_pull_request_trigger(" github_pr "));
        assert!(!is_pull_request_trigger("slack"));
    }

    fn many(channels: &[&str]) -> SourceMatcher {
        SourceMatcher::Many(channels.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn a_slack_list_is_a_primary_channel_and_extras() {
        assert_eq!(
            slack_source_matchers(Some(&many(&["C1", "C2", "C3"]))),
            Ok(("C1".to_string(), vec!["C2".to_string(), "C3".to_string()]))
        );
        assert_eq!(
            slack_source_matchers(Some(&SourceMatcher::One("C1".to_string()))),
            Ok(("C1".to_string(), Vec::new()))
        );
    }

    #[test]
    fn a_slack_list_that_is_empty_repeats_or_holds_a_wildcard_is_refused() {
        assert!(slack_source_matchers(None).unwrap_err().contains("missing"));
        assert!(
            slack_source_matchers(Some(&many(&[])))
                .unwrap_err()
                .contains("missing")
        );
        assert!(
            slack_source_matchers(Some(&many(&["C1", "C2", "C1"])))
                .unwrap_err()
                .contains("`C1` more than once")
        );
        assert!(
            slack_source_matchers(Some(&many(&["C1", "*"])))
                .unwrap_err()
                .contains("`*`")
        );
    }

    #[test]
    fn only_slack_accepts_a_source_matcher_list() {
        let mut fm = linear_fm(None, None, None);
        assert_eq!(
            single_source_matcher(&fm),
            Ok(Some("team-uuid".to_string()))
        );

        fm.source_matcher = Some(many(&["team-a", "team-b"]));
        assert!(
            single_source_matcher(&fm)
                .unwrap_err()
                .contains("`on: linear` takes one sourceMatcher")
        );

        fm.on = "pull_request".to_string();
        assert!(
            single_source_matcher(&fm)
                .unwrap_err()
                .contains("`on: pull_request` takes one sourceMatcher")
        );

        fm.source_matcher = None;
        assert_eq!(single_source_matcher(&fm), Ok(None));
    }

    #[test]
    fn default_schedule_message_uses_loop_name() {
        assert_eq!(
            default_schedule_message("daily-health-check"),
            "Run the `daily-health-check` loop."
        );
    }

    fn linear_fm(
        trigger_states: Option<Vec<String>>,
        project_ids: Option<Vec<String>>,
        adapter_config: Option<serde_json::Value>,
    ) -> LoopFrontmatter {
        LoopFrontmatter {
            on: "linear".to_string(),
            name: "Ready Pool".to_string(),
            workspace: None,
            agent_profile: None,
            model: None,
            routing_mode: None,
            tags: None,
            skills: None,
            memory: None,
            policy: None,
            run_as_user_id: None,
            source_matcher: Some(SourceMatcher::One("team-uuid".to_string())),
            team_id: None,
            trigger_states,
            project_ids,
            require_labels: None,
            start_state: Some("In Progress".to_string()),
            create_on_status_entry: None,
            allow_direct_send: false,
            close_task_on_close: None,
            event_filter: None,
            adapter_config,
            active: None,
            close_after_settled_days: None,
            settle_after_hours: None,
            stop_when_done: None,
            message_buffer_seconds: None,
            output_schema: None,
            room: None,
            fallback_to_other_agent: None,
            agent_properties: None,
            schedule: None,
        }
    }

    #[test]
    fn an_output_schema_no_value_can_be_checked_against_is_refused() {
        let schedule = |message: &str| {
            ResolvedSource::Schedule(ResolvedScheduleSource {
                cron_expression: "0 0 6 * * * *".to_string(),
                timezone: "UTC".to_string(),
                message_template: message.to_string(),
                next_fire_at: Utc::now(),
            })
        };
        let mut fm = linear_fm(None, None, None);
        assert_eq!(checked_output_schema(&fm, &schedule("/compact")), Ok(()));

        fm.output_schema = Some(serde_json::json!({ "type": "object" }));
        assert_eq!(checked_output_schema(&fm, &schedule("Run.")), Ok(()));
        let command = checked_output_schema(&fm, &schedule("/compact")).unwrap_err();
        assert!(command.starts_with("outputSchema: "), "{command}");

        fm.output_schema = Some(serde_json::json!({ "type": "nonsense" }));
        assert!(checked_output_schema(&fm, &schedule("Run.")).is_err());
    }

    #[test]
    fn a_room_names_its_anchor_only_when_hosted_elsewhere() {
        let room = |anchor: Option<&str>| moatless_types::loops::RoomSpec {
            via: moatless_types::adapter::AdapterKind::Slack,
            connection_id: None,
            anchor: anchor.map(ToString::to_string),
            invite: vec![],
            private: Some(true),
        };
        let mut fm = linear_fm(None, None, None);

        fm.room = Some(room(None));
        assert!(checked_room(&fm).unwrap_err().contains("`in` is required"));

        fm.room = Some(room(Some("channel:C0FACTORY")));
        assert_eq!(checked_room(&fm), Ok(()));

        fm.on = "slack".into();
        fm.room = Some(room(None));
        assert_eq!(checked_room(&fm), Ok(()));

        fm.room = Some(room(Some("channel:C0FACTORY")));
        assert!(checked_room(&fm).unwrap_err().contains("must be omitted"));
    }

    #[test]
    fn linear_config_defaults_to_create_on_status_entry() {
        let cfg = build_linear_adapter_config(&linear_fm(
            Some(vec!["Ready".to_string()]),
            Some(vec!["proj-1".to_string()]),
            None,
        ));
        assert_eq!(cfg["create_on_status_entry"], serde_json::json!(true));
        assert_eq!(cfg["trigger_states"], serde_json::json!(["Ready"]));
        assert_eq!(cfg["project_ids"], serde_json::json!(["proj-1"]));
        assert_eq!(cfg["start_state"], serde_json::json!("In Progress"));
    }

    #[test]
    fn linear_config_respects_explicit_opt_out() {
        // A user who sets create_on_status_entry:false in adapterConfig keeps it.
        let cfg = build_linear_adapter_config(&linear_fm(
            None,
            None,
            Some(serde_json::json!({ "create_on_status_entry": false })),
        ));
        assert_eq!(cfg["create_on_status_entry"], serde_json::json!(false));
    }

    #[test]
    fn linear_config_frontmatter_overrides_adapter_config_states() {
        // First-class triggerStates wins over a value nested in adapterConfig.
        let cfg = build_linear_adapter_config(&linear_fm(
            Some(vec!["Ready".to_string()]),
            None,
            Some(serde_json::json!({ "trigger_states": ["Todo"], "require_labels": ["x"] })),
        ));
        assert_eq!(cfg["trigger_states"], serde_json::json!(["Ready"]));
        // Untouched adapterConfig keys are preserved.
        assert_eq!(cfg["require_labels"], serde_json::json!(["x"]));
    }

    #[test]
    fn linear_config_create_on_status_entry_first_class_false() {
        // createOnStatusEntry: false authors a mention-mode loop (status-entry off).
        let mut fm = linear_fm(Some(vec!["Ready".to_string()]), None, None);
        fm.create_on_status_entry = Some(false);
        let cfg = build_linear_adapter_config(&fm);
        assert_eq!(cfg["create_on_status_entry"], serde_json::json!(false));
    }

    #[test]
    fn linear_config_first_class_create_overrides_adapter_config() {
        // First-class createOnStatusEntry wins over a value nested in adapterConfig.
        let mut fm = linear_fm(
            None,
            None,
            Some(serde_json::json!({ "create_on_status_entry": true })),
        );
        fm.create_on_status_entry = Some(false);
        let cfg = build_linear_adapter_config(&fm);
        assert_eq!(cfg["create_on_status_entry"], serde_json::json!(false));
    }

    #[test]
    fn a_bad_memory_preload_pattern_skips_the_loop() {
        let mut fm = linear_fm(None, None, None);
        fm.memory = Some(LoopMemory {
            preload: vec!["ci:flaky".to_string(), "triage:*".to_string()],
        });
        assert_eq!(
            declared_memory_preload(&fm),
            Ok(vec!["ci:flaky".to_string(), "triage:*".to_string()])
        );
        fm.memory = Some(LoopMemory {
            preload: vec!["*".to_string()],
        });
        assert!(declared_memory_preload(&fm).is_err());
    }

    #[test]
    fn a_policy_the_deployment_does_not_define_is_reported() {
        let policies = AccessPolicies::default();
        let mut fm = linear_fm(None, None, None);
        assert_eq!(unusable_policy(&fm, &policies), None);
        fm.policy = Some("compatibility:role:user".into());
        assert_eq!(unusable_policy(&fm, &policies), None);
        fm.policy = Some("unattended".into());
        let err = unusable_policy(&fm, &policies).expect("undefined name");
        assert!(err.contains("`unattended`"), "{err}");
    }

    #[test]
    fn a_policy_mixing_sealed_and_trusted_profiles_is_reported() {
        let zone = |sealed: bool, ip: &str| {
            serde_json::json!({"gateway": format!("g{ip}"), "gatewayHost": "gw.example.internal",
                "clusterIp": format!("10.0.0.{ip}"), "sealed": sealed})
        };
        let env = |key: &str| match key {
            "SANDBOX_PROFILES" => Some(
                serde_json::json!({
                    "nonprod": {"serviceAccount": "sa-nonprod", "zone": zone(false, "11")},
                    "prod": {"serviceAccount": "sa-prod", "zone": zone(true, "12")},
                })
                .to_string(),
            ),
            "K8S_BACKEND_SERVICE_IP" => Some("10.0.0.2".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("token".to_string()),
            _ => None,
        };
        let profiles =
            moatless_core::sandbox_profiles::SandboxProfiles::from_env(env).expect("profiles load");
        let access = r#"{"builtInAdmins": "sealed", "policies": {"mixed": {"profiles": ["nonprod", "prod"]},
            "sealed": {"profiles": ["prod"]}}}"#;
        let policies =
            AccessPolicies::load(Some(access), None, &[], &Default::default(), &profiles)
                .expect("policies load");
        let mut fm = linear_fm(None, None, None);
        fm.policy = Some("sealed".into());
        assert_eq!(unusable_policy(&fm, &policies), None);
        fm.policy = Some("mixed".into());
        let err = unusable_policy(&fm, &policies).expect("a mixed policy");
        assert!(err.contains("lists Sealed profiles (prod)"), "{err}");
    }
}
