//! The recording sink every case here asserts against, and the thread, viewer
//! and command values it runs one against.

use super::*;
use crate::agent::catalog;

/// What the sink was asked to do. Every assertion about the command table is an
/// assertion about this list, because the table's whole job is deciding which
/// of these happens.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Call {
    AnswerTaskRequest {
        task_id: String,
        request_id: Uuid,
        approve: bool,
    },
    AnswerActionRequest {
        task_id: String,
        request_id: Uuid,
        shown_hash: String,
        approve: bool,
    },
    ReleaseHeldAnswer {
        task_id: String,
        answer_id: Uuid,
        release: moatless_tasks::task_request::service::Release,
    },
    RegenerateTitle {
        task_id: String,
    },
    SendTurn {
        task_id: String,
        message_uuid: String,
        model: Option<String>,
        agent_mode: Option<String>,
        effort: Option<String>,
        /// Each attachment as it reached the sink, in the order it was sent.
        attachments: Vec<Attached>,
        skills: Vec<String>,
        queue: bool,
        start_fresh: bool,
        restart: Option<RestartTurn>,
        output_schema: Option<Value>,
    },
    CreateThread {
        task_id: String,
        workspace_id: String,
        instance: String,
        branch: Option<String>,
        has_first_message: bool,
        provision: bool,
        skills: Vec<String>,
        runtime_mode: Option<moatless_types::agent::RuntimeMode>,
    },
    SetRuntimeMode {
        task_id: String,
        mode: moatless_types::agent::RuntimeMode,
    },
    Fork {
        side_chat: bool,
        title: Option<String>,
        new_task_id: String,
        source_task_id: String,
        at_turn: Option<i32>,
        message: Option<String>,
        same_sandbox: bool,
        model: Option<String>,
        agent_mode: Option<String>,
        effort: Option<String>,
    },
    MergeBack {
        source: String,
        target: String,
        through: i32,
    },
    Revert {
        task_id: String,
        keep_through: i32,
    },
    /// A command's `harness`, recorded before the call carrying it.
    Switch {
        task_id: String,
        harness: Harness,
    },
    UpdateMeta {
        task_id: String,
        title: Option<String>,
        model: Option<String>,
    },
    Interrupt {
        task_id: String,
        turn_number: Option<i32>,
    },
    Stop {
        task_id: String,
    },
    ForceStop {
        task_id: String,
        turn_number: Option<i32>,
    },
    Archive {
        task_id: String,
    },
    Unarchive {
        task_id: String,
    },
    Follow {
        task_id: String,
    },
    Unfollow {
        task_id: String,
    },
    Settle {
        task_id: String,
    },
    Unsettle {
        task_id: String,
    },
    SteerQueued {
        task_id: String,
        message_uuid: String,
    },
    /// A [`QueueChange`] as `{kind} {message_uuid}`, with an edit's text and
    /// a reorder's target after it.
    ChangeQueue {
        task_id: String,
        change: String,
    },
    Visit {
        task_id: String,
        visited_at: String,
    },
    MarkUnread {
        task_id: String,
    },
    Delete {
        only_if_unused: bool,
        task_id: String,
    },
    Snooze {
        task_id: String,
        snoozed_until: String,
    },
    Unsnooze {
        task_id: String,
    },
    Pin {
        task_id: String,
        order_key: Option<String>,
    },
    Unpin {
        task_id: String,
    },
    SetAutoSettle {
        task_id: String,
        enabled: bool,
    },
    SetPinOrderKey {
        task_id: String,
        order_key: String,
    },
    SetActiveOrderKey {
        task_id: String,
        order_key: String,
    },
    SetGroup {
        task_id: String,
        group: Option<TaskGroup>,
        expected: GroupExpectation,
    },
    WatchPullRequest {
        task_id: String,
        repository: String,
        number: i64,
        watching: bool,
    },
    SetVisibility {
        task_id: String,
        visibility: Visibility,
    },
    AnswerQuestion {
        task_id: String,
        tool_use_id: String,
        tool_name: String,
        payload: Option<Value>,
    },
    SetPullRequestLink {
        task_id: String,
        host: String,
        repository: String,
        number: i64,
        linked: bool,
    },
    SetIssueLink {
        task_id: String,
        scope: String,
        key: String,
        linked: bool,
    },
}

/// One attachment as the sink received it. An inline one is recorded by what
/// its bytes turned out to be — not by what the client declared — and an
/// uploaded one by the only thing it carries.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Attached {
    Inline(String, String, usize),
    Uploaded(String, AttachmentKind),
}

impl From<TurnAttachment> for Attached {
    fn from(attachment: TurnAttachment) -> Self {
        match attachment {
            TurnAttachment::Inline {
                filename,
                mime_type,
                bytes,
            } => Self::Inline(filename, mime_type, bytes.len()),
            TurnAttachment::Uploaded {
                attachment_id,
                kind,
            } => Self::Uploaded(attachment_id, kind),
        }
    }
}

/// The one thread [`RecordingSink`]'s completion model titles; every other
/// thread's regeneration falls back to the agent.
pub(super) const COMPLETION_TITLED_TASK: &str = "task-titled";

#[derive(Default)]
struct RecordingSink(Mutex<Vec<Call>>);

#[async_trait]
impl ThreadCommandSink for RecordingSink {
    async fn send_turn(
        &self,
        _viewer: &ScopeContext,
        turn: ThreadTurn,
    ) -> Result<(), CommandRefusal> {
        if let Some(harness) = turn.harness {
            self.0.lock().unwrap().push(Call::Switch {
                task_id: turn.task_id.clone(),
                harness,
            });
        }
        self.0.lock().unwrap().push(Call::SendTurn {
            task_id: turn.task_id,
            message_uuid: turn.message_uuid,
            model: turn.model,
            agent_mode: turn.agent_mode.map(|m| m.0),
            effort: turn.effort,
            attachments: turn.attachments.into_iter().map(Attached::from).collect(),
            skills: turn.skills,
            queue: turn.queue,
            start_fresh: turn.start_fresh,
            restart: turn.restart,
            output_schema: turn.output_schema,
        });
        Ok(())
    }
    async fn create_thread(
        &self,
        _viewer: &ScopeContext,
        thread: NewThread,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::CreateThread {
            task_id: thread.task_id,
            workspace_id: thread.workspace_id,
            instance: thread.instance,
            branch: thread.branch,
            has_first_message: thread.first_message.is_some(),
            provision: thread.provision,
            skills: thread
                .first_message
                .map_or_default(|message| message.skills),
            runtime_mode: thread.runtime_mode,
        });
        Ok(())
    }
    async fn fork(&self, _viewer: &ScopeContext, fork: ForkThread) -> Result<(), CommandRefusal> {
        if let Some(harness) = fork.harness {
            self.0.lock().unwrap().push(Call::Switch {
                task_id: fork.new_task_id.clone(),
                harness,
            });
        }
        self.0.lock().unwrap().push(Call::Fork {
            side_chat: fork.side_chat,
            title: fork.title,
            new_task_id: fork.new_task_id,
            source_task_id: fork.source_task_id,
            at_turn: fork.at_turn,
            message: fork.message,
            same_sandbox: fork.same_sandbox,
            model: fork.model,
            agent_mode: fork.agent_mode.map(|m| m.0),
            effort: fork.effort,
        });
        Ok(())
    }
    async fn merge_back(
        &self,
        _viewer: &ScopeContext,
        source: &str,
        target: &str,
        through: i32,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::MergeBack {
            source: source.into(),
            target: target.into(),
            through,
        });
        Ok(())
    }
    async fn revert(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        keep_through: i32,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Revert {
            task_id: task_id.to_string(),
            keep_through,
        });
        Ok(())
    }
    async fn update_meta(
        &self,
        _viewer: &ScopeContext,
        meta: ThreadMeta,
    ) -> Result<(), CommandRefusal> {
        if let Some(harness) = meta.harness {
            self.0.lock().unwrap().push(Call::Switch {
                task_id: meta.task_id.clone(),
                harness,
            });
        }
        self.0.lock().unwrap().push(Call::UpdateMeta {
            task_id: meta.task_id,
            title: meta.title,
            model: meta.model,
        });
        Ok(())
    }
    async fn regenerate_title(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<bool, CommandRefusal> {
        if task_id != COMPLETION_TITLED_TASK {
            return Ok(false);
        }
        self.0.lock().unwrap().push(Call::RegenerateTitle {
            task_id: task_id.to_string(),
        });
        Ok(true)
    }
    async fn interrupt(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        turn_number: Option<i32>,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Interrupt {
            task_id: task_id.to_string(),
            turn_number,
        });
        Ok(())
    }
    async fn stop(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Stop {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn force_stop(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        turn_number: Option<i32>,
    ) -> Result<moatless_tasks::task::stop::ForceStop, CommandRefusal> {
        self.0.lock().unwrap().push(Call::ForceStop {
            task_id: task_id.to_string(),
            turn_number,
        });
        Ok(moatless_tasks::task::stop::ForceStop::Released)
    }
    async fn set_idle_timeout(
        &self,
        _viewer: &ScopeContext,
        _task_id: &str,
        _minutes: i32,
    ) -> Result<(), CommandRefusal> {
        unreachable!("no `thread.*` command changes an idle timeout")
    }
    async fn set_runtime_mode(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        mode: moatless_types::agent::RuntimeMode,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SetRuntimeMode {
            task_id: task_id.to_string(),
            mode,
        });
        Ok(())
    }
    async fn archive(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Archive {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn unarchive(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Unarchive {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn follow(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Follow {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn unfollow(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Unfollow {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn settle(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        _scripts: std::sync::Arc<dyn crate::ports::SettleScripts>,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Settle {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn unsettle(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Unsettle {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn steer_queued(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        message_uuid: &str,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SteerQueued {
            task_id: task_id.to_string(),
            message_uuid: message_uuid.to_string(),
        });
        Ok(())
    }
    async fn snooze(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        snoozed_until: DateTime<Utc>,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Snooze {
            task_id: task_id.to_string(),
            snoozed_until: snoozed_until.to_rfc3339(),
        });
        Ok(())
    }
    async fn unsnooze(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Unsnooze {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn pin(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        order_key: Option<String>,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Pin {
            task_id: task_id.to_string(),
            order_key,
        });
        Ok(())
    }
    async fn unpin(&self, _viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Unpin {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn set_auto_settle(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        enabled: bool,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SetAutoSettle {
            task_id: task_id.to_string(),
            enabled,
        });
        Ok(())
    }
    async fn set_pin_order_key(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        order_key: String,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SetPinOrderKey {
            task_id: task_id.to_string(),
            order_key,
        });
        Ok(())
    }
    async fn set_active_order_key(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        order_key: String,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SetActiveOrderKey {
            task_id: task_id.to_string(),
            order_key,
        });
        Ok(())
    }
    async fn set_group(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        group: Option<TaskGroup>,
        expected: GroupExpectation,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SetGroup {
            task_id: task_id.to_string(),
            group,
            expected,
        });
        Ok(())
    }
    async fn set_visibility(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        visibility: Visibility,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::SetVisibility {
            task_id: task_id.to_string(),
            visibility,
        });
        Ok(())
    }
    async fn answer_question(
        &self,
        _viewer: &ScopeContext,
        answer: QuestionAnswer,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::AnswerQuestion {
            task_id: answer.task_id,
            tool_use_id: answer.tool_use_id,
            tool_name: answer.tool_name,
            payload: answer.payload,
        });
        Ok(())
    }
    async fn link_pull_request(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal> {
        self.0
            .lock()
            .unwrap()
            .push(pull_request_call(reference, true));
        Ok(())
    }
    async fn unlink_pull_request(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal> {
        self.0
            .lock()
            .unwrap()
            .push(pull_request_call(reference, false));
        Ok(())
    }
    async fn link_issue(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadIssueRef,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(issue_call(reference, true));
        Ok(())
    }
    async fn unlink_issue(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadIssueRef,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(issue_call(reference, false));
        Ok(())
    }
    async fn answer_task_request(
        &self,
        _viewer: &ScopeContext,
        requester_task_id: &str,
        request_id: Uuid,
        approve: bool,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::AnswerTaskRequest {
            task_id: requester_task_id.to_string(),
            request_id,
            approve,
        });
        Ok(())
    }
    async fn release_held_answer(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        answer_id: Uuid,
        release: moatless_tasks::task_request::service::Release,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::ReleaseHeldAnswer {
            task_id: task_id.to_string(),
            answer_id,
            release,
        });
        Ok(())
    }
    async fn answer_action_request(
        &self,
        _viewer: &ScopeContext,
        requester_task_id: &str,
        request_id: Uuid,
        shown_hash: &str,
        approve: bool,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::AnswerActionRequest {
            task_id: requester_task_id.to_string(),
            request_id,
            shown_hash: shown_hash.to_string(),
            approve,
        });
        Ok(())
    }
    async fn change_queue(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        change: QueueChange,
    ) -> Result<(), CommandRefusal> {
        let change = match change {
            QueueChange::Cancel { message_uuid } => format!("cancel {message_uuid}"),
            QueueChange::Edit {
                message_uuid,
                text,
                attachments,
            } => format!(
                "edit {message_uuid} {text} files={:?}",
                attachments.map(|a| a.len())
            ),
            QueueChange::Reorder {
                message_uuid,
                before,
            } => format!("reorder {message_uuid} before={before:?}"),
            QueueChange::Resume => "resume".to_string(),
            QueueChange::Start { message_uuid } => format!("start {message_uuid}"),
        };
        self.0.lock().unwrap().push(Call::ChangeQueue {
            task_id: task_id.to_string(),
            change,
        });
        Ok(())
    }
    async fn visit(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        visited_at: DateTime<Utc>,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Visit {
            task_id: task_id.to_string(),
            visited_at: visited_at.to_rfc3339(),
        });
        Ok(())
    }
    async fn mark_unread(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::MarkUnread {
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn delete(
        &self,
        _viewer: &ScopeContext,
        task_id: &str,
        only_if_unused: bool,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::Delete {
            only_if_unused,
            task_id: task_id.to_string(),
        });
        Ok(())
    }
    async fn watch_pull_request(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
        watching: bool,
    ) -> Result<(), CommandRefusal> {
        self.0.lock().unwrap().push(Call::WatchPullRequest {
            task_id: reference.task_id,
            repository: reference.repository,
            number: reference.number,
            watching,
        });
        Ok(())
    }
}

fn pull_request_call(reference: ThreadPullRequestRef, linked: bool) -> Call {
    Call::SetPullRequestLink {
        task_id: reference.task_id,
        host: reference.host,
        repository: reference.repository,
        number: reference.number,
        linked,
    }
}

fn issue_call(reference: ThreadIssueRef, linked: bool) -> Call {
    Call::SetIssueLink {
        task_id: reference.task_id,
        scope: reference.scope,
        key: reference.key,
        linked,
    }
}

/// The two skills `ws-1` offers every test here.
struct StubSkills;

#[async_trait]
impl SkillCatalog for StubSkills {
    async fn list_for_workspace(
        &self,
        _viewer: &ScopeContext,
        _caller: Uuid,
        _workspace_id: &str,
    ) -> Vec<crate::ports::WorkspaceSkill> {
        ["git-workflow", "linear"]
            .into_iter()
            .map(|name| crate::ports::WorkspaceSkill {
                name: name.to_string(),
                description: format!("The {name} skill"),
                plugin_name: None,
            })
            .collect()
    }

    async fn slash_commands(
        &self,
        _viewer: &ScopeContext,
        _workspace_id: &str,
        _task_id: Option<&str>,
    ) -> Vec<(
        moatless_types::agent::Harness,
        Vec<crate::ports::HarnessSlashCommand>,
    )> {
        Vec::new()
    }
}

struct StubAgents;

#[async_trait]
impl AgentCatalogSource for StubAgents {
    async fn list(&self, _viewer: &ScopeContext) -> Vec<crate::agent::schemas::AgentDescriptor> {
        catalog::catalog()
            .map(|entry| crate::agent::schemas::AgentDescriptor {
                id: entry.id().to_string(),
                label: entry.label.to_string(),
                installed: true,
                default_model: entry.default_model.to_string(),
                models: entry
                    .models
                    .iter()
                    .map(|m| crate::agent::schemas::AgentModel {
                        id: m.id.to_string(),
                        label: m.label.to_string(),
                    })
                    .collect(),
                missing_credential_hint: None,
            })
            .collect()
    }
}

pub(super) fn conversation(agent_profile: AgentProfile) -> Conversation {
    Conversation {
        task_id: "task-1".to_string(),
        workspace_id: Some("ws-1".to_string()),
        name: None,
        branch: None,
        agent_profile: agent_profile.into(),
        created_at: "2026-07-01T09:00:00.000Z".to_string(),
        created_at_db: None,
        updated_at: None,
        closed_at: None,
        visibility: Visibility::Private,
        owner_name: None,
        turn_number: None,
        turn_status: None,
        turn_started_at: None,
        turn_ended_at: None,
        turn_stop_unresponsive_at: None,
        turn_error: None,
        turn_error_reason: None,
        turn_error_resets_at: None,
        child_count: 0,
        sandbox_desired_state_raw: None,
        sandbox_stop_reason_raw: None,
        sandbox_started_at: None,
        sandbox_updated_at: None,
        running_commands: 0,
        mirrored_commands: Vec::new(),
        latest_user_message_at: None,
        latest_queued_message_at: None,
        assistant_model: None,
        requested_model: None,
        pending_question: false,
        pending_plan: false,
        pending_approval_at: None,
        runtime_mode_raw: None,
        parent_task_id: None,
        parent_relation: None,
        fork_at_turn: None,
        side_chat: false,
        settled_override: None,
        settled_at: None,
        snoozed_until: None,
        snoozed_at: None,
        last_read_at: None,
        pinned_at: None,
        pin_order_key: None,
        active_order_key: None,
        active_order_at: None,
        auto_settle_disabled_at: None,
        group_id: None,
        group_name: None,
        pull_requests: None,
        issues: None,
        tags: Vec::new(),
    }
}

pub(super) fn named(name: &str) -> Conversation {
    Conversation {
        name: Some(name.to_string()),
        ..conversation(AgentProfile::ClaudeCode)
    }
}

/// A DAO that answers with one conversation, or with none when `found` is
/// `None` — "the viewer cannot be shown it", from here.
///
/// Control is granted; the test that withholds it overrides
/// `writes_conversation` itself.
pub(super) fn conversations(found: Option<Conversation>) -> MockConversationDao {
    let mut dao = MockConversationDao::new();
    dao.expect_readable_by_id()
        .returning(move |_, _| Ok(found.clone()));
    dao.expect_writes_conversation().returning(|_, _| Ok(true));
    dao.expect_listing_head().returning(|| {
        Ok(ListingHead {
            identity: EnvironmentIdentity::new("test"),
            position: 42,
        })
    });
    dao
}

/// The stored call an answer names — the unanswered `AskUserQuestion` a panel
/// is derived from, unless a test says otherwise.
pub(super) fn asked(tool_name: &str) -> InteractiveCall {
    InteractiveCall {
        tool_name: tool_name.to_string(),
        questions: vec!["q".to_string()],
    }
}

pub(super) fn viewer() -> ScopeContext {
    ScopeContext::user("user-1")
}

/// Run one command against a Claude thread that exists.
pub(super) async fn run(command: Value) -> (Result<Value, CommandRefusal>, Vec<Call>) {
    run_against(command, Some(conversation(AgentProfile::ClaudeCode))).await
}

/// Run one command against a thread whose stored call is `call`.
pub(super) async fn run_answering(
    command: Value,
    call: Option<InteractiveCall>,
) -> (Result<Value, CommandRefusal>, Vec<Call>) {
    let mut dao = conversations(Some(conversation(AgentProfile::ClaudeCode)));
    dao.expect_interactive_call()
        .returning(move |_, _| Ok(call.clone()));
    dispatch_against(dao, command).await
}

pub(super) async fn run_against(
    command: Value,
    found: Option<Conversation>,
) -> (Result<Value, CommandRefusal>, Vec<Call>) {
    let mut dao = conversations(found);
    dao.expect_interactive_call()
        .returning(|_, _| Ok(Some(asked(mapping::QUESTION_TOOL))));
    dispatch_against(dao, command).await
}

pub(super) async fn dispatch_against(
    dao: MockConversationDao,
    command: Value,
) -> (Result<Value, CommandRefusal>, Vec<Call>) {
    let sink = RecordingSink::default();
    let agents = StubAgents;
    let skills = StubSkills;
    let ctx = CommandContext {
        conversations: &dao,
        agents: &agents,
        sink: &sink,
        settle_scripts: std::sync::Arc::new(crate::ports::NoSettleScripts),
        skills: &skills,
        sandboxes: &StoppedSandbox,
        caller: Uuid::nil(),
    };
    let result = dispatch(&ctx, &viewer(), &command).await;
    let calls = std::mem::take(&mut *sink.0.lock().unwrap());
    (result, calls)
}

/// No Sandbox is running, so an answer for a parked call has nowhere to go.
pub(super) struct StoppedSandbox;

#[async_trait::async_trait]
impl sandbox_proto::client::SandboxConnector for StoppedSandbox {
    async fn sandbox_client(
        &self,
        _task_id: &str,
    ) -> Result<sandbox_proto::client::SandboxClient, moatless_ports::sandbox::SandboxError> {
        Err(moatless_ports::sandbox::SandboxError::NotReady(
            "sandbox is stopped".into(),
        ))
    }
}

pub(super) fn turn(model: Option<(&str, &str)>) -> Value {
    let mut command = json!({
        "type": "thread.turn.start",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "message": {
            "messageId": "msg-1",
            "role": "user",
            "text": "have another look",
            "attachments": []
        },
        "interactionMode": "default",
        "createdAt": "2026-07-01T09:00:00.000Z"
    });
    if let Some((instance, slug)) = model {
        command["modelSelection"] = json!({ "instanceId": instance, "model": slug });
    }
    command
}

/// The client's answer to whatever the thread is waiting on.
pub(super) fn answer(answers: Value) -> Value {
    json!({
        "type": "thread.user-input.respond",
        "commandId": "cmd-1",
        "threadId": "task-1",
        "requestId": "toolu_1",
        "answers": answers,
        "createdAt": "2026-07-01T09:00:00.000Z"
    })
}
