//! [`ThreadCommandSink`]: every command a T3 thread sends, as the service call
//! the REST API makes for the same thing.

use super::attachments::ResolvedAttachments;
use super::pull_requests::github_owner_repo;
use crate::state::AppState;
use async_trait::async_trait;
use axum::extract::FromRef;
use moatless_ports::identity::UserDisplay;
use moatless_t3code::ports::{
    CommandRefusal, ForkThread, NewThread, QuestionAnswer, QueueChange, SettleScripts,
    ThreadCommandSink, ThreadIssueRef, ThreadMeta, ThreadPullRequestRef, ThreadTurn,
};
use moatless_tasks::action::error::ActionError;
use moatless_tasks::action::service::ActionAnswer;
use moatless_tasks::message::error::MessageError;
use moatless_tasks::message::service as message_service;
use moatless_tasks::task::error::TaskError;
use moatless_tasks::task::fork;
use moatless_tasks::task::group::{GroupChange, GroupExpectation, TaskGroup};
use moatless_tasks::task::models::Task;
use moatless_tasks::task::models::TaskPatch;
use moatless_tasks::task::operations::{MintedIdClaim, TaskCommands};
use moatless_tasks::task::removal;
use moatless_tasks::task::service as task_service;
use moatless_tasks::task::switch::SwitchCredentials;
use moatless_tasks::task_request::error::TaskRequestError;
use moatless_tasks::task_request::service::{Approving, Release};
use moatless_types::access_control::ScopeContext;
use moatless_types::agent::Harness;
use moatless_types::pull_request_key::{PULL_REQUEST_SUBJECT_KIND, pull_request_key};
use moatless_types::source_control::{PullRequestRef, SourceControlProviderKind};
use moatless_types::store::StoreError;
use moatless_types::task::Visibility;
use moatless_types::workspace::{WorkspaceId, WorkspaceRef};
use moatless_workspace_ports::WorkspaceResolver as _;
use std::sync::Arc;

pub struct AppStateCommands(pub AppState);

impl AppStateCommands {
    /// Release a settled Task's Sandbox rather than leave it for the reaper,
    /// which keeps a shared one (`task_service::stop_task`). Best-effort: the
    /// settlement is durable, and a viewer who can't write the sandbox has none
    /// to stop. New activity clears it (`clear_settled_for_all_followers`).
    async fn release_settled(&self, viewer: &ScopeContext, task_id: &str) {
        if let Err(error) = task_service::stop_task(
            self.0.tasks.as_ref(),
            self.0.task_turns.as_ref(),
            self.0.sandbox.as_ref(),
            self.0.events.as_deref(),
            viewer,
            task_id,
            None,
        )
        .await
        {
            tracing::warn!(%error, task_id, "Sandbox stop on settle failed");
        }
    }

    pub fn new(state: AppState) -> Arc<Self> {
        Arc::new(Self(state))
    }

    /// A viewer as the message and task services expect one.
    ///
    /// `is_agent_context` is false: every command on this socket comes from a
    /// person looking at a screen, which is what makes the auto-follow on send
    /// correct here.
    pub(super) fn sender(viewer: &ScopeContext) -> message_service::Sender<'_> {
        message_service::Sender {
            user_id: &viewer.user_id,
            scope: viewer,
            is_agent_context: false,
        }
    }

    /// The Task under the viewer's own access filter, refusing one they may not
    /// read as `NotWritable` rather than reporting it missing.
    async fn readable_task(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<Task, CommandRefusal> {
        self.0
            .tasks
            .find_by_id(task_id, viewer)
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id, "T3 thread command could not resolve its thread");
                CommandRefusal::Failed {
                    message: "Could not reach that thread.".to_string(),
                }
            })?
            .ok_or_else(|| CommandRefusal::NotWritable {
                task_id: task_id.to_string(),
            })
    }

    async fn ensure_followed_open(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<(), CommandRefusal> {
        let allowed = self
            .0
            .tasks
            .followed_and_open(viewer, task_id)
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id, "T3 settlement command could not resolve its thread");
                CommandRefusal::Failed {
                    message: "Could not reach that thread.".to_string(),
                }
            })?;
        if !allowed {
            return Err(CommandRefusal::NotWritable {
                task_id: task_id.to_string(),
            });
        }
        Ok(())
    }

    /// Put a pull request Binding back to routing, reporting success whether or
    /// not the row moved — a link is idempotent, and the client sends it
    /// against the state it already believes.
    async fn activate_pull_request_binding(
        &self,
        reference: &ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal> {
        let (owner, repo) = github_owner_repo(reference)?;
        let subject_key = pull_request_subject(reference, owner, repo);
        self.0
            .task_bindings
            .activate(
                &reference.task_id,
                "github",
                PULL_REQUEST_SUBJECT_KIND,
                &subject_key,
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    task_id = %reference.task_id,
                    subject_key,
                    "T3 pull request link could not start routing"
                );
                CommandRefusal::Failed {
                    message: "That pull request could not be updated.".to_string(),
                }
            })
    }

    fn state_refusal(task_id: &str, error: sqlx::Error) -> CommandRefusal {
        tracing::warn!(%error, task_id, "T3 per-viewer thread state update failed");
        CommandRefusal::Failed {
            message: "Could not update that thread.".to_string(),
        }
    }

    /// Switch `task_id` to `harness`, writing `model` with it.
    async fn switch_harness(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        harness: Harness,
        model: Option<&str>,
    ) -> Result<(), CommandRefusal> {
        let task = self.readable_task(viewer, task_id).await?;
        let sandbox_id = task.sandbox_id();
        let profile = self
            .0
            .task_switch
            .profile_for(Some(sandbox_id), harness)
            .await
            .map_err(|e| create_refusal(task_id, e))?;
        self.0
            .task_switch
            .switch_profile(
                viewer,
                task_id,
                profile,
                model,
                SwitchCredentials {
                    hub_available: self.0.config.model_gateway.hub_url.is_some(),
                    secrets: self.0.secrets.as_ref(),
                    provider_tokens: self.0.harness_credentials.as_ref(),
                    credential_sync: &self.0.credential_sync,
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| create_refusal(task_id, e))
    }

    pub(super) fn create_ports(&self) -> task_service::CreateTaskPorts<'_> {
        task_service::CreateTaskPorts {
            workspaces: self.0.workspace_resolver.as_ref(),
            repositories: self.0.repository_reader.as_ref(),
            tasks: self.0.tasks.as_ref(),
            users: self.0.user_directory.as_ref(),
            credential_sync: &self.0.credential_sync,
            secrets: self.0.secrets.as_ref(),
            config: &self.0.config,
        }
    }

    /// The name a person's decision is shown under; their id when they have
    /// none.
    async fn login(&self, viewer: &ScopeContext) -> String {
        let name = match uuid::Uuid::parse_str(&viewer.user_id) {
            Ok(id) => self.0.user_directory.name(&id).await.ok().flatten(),
            Err(_) => None,
        };
        name.unwrap_or_else(|| viewer.user_id.clone())
    }

    /// Create the Task an approved request asks for, as `viewer` and in the
    /// request's Workspace, so it meets the approver's own access there.
    /// Deliberately no parent: the requester's access would refuse it.
    async fn create_requested_task(
        &self,
        viewer: &ScopeContext,
        approving: &Approving,
    ) -> Result<String, CommandRefusal> {
        let workspace_id = self.requested_workspace_id(viewer, approving).await?;
        let request = task_service::CreateTask {
            workspace: task_service::WorkspaceTarget::Id(workspace_id),
            sandbox: None,
            agent_profile: approving.agent_profile,
            model: approving.model.clone(),
            name: None,
            description: None,
            branch: None,
            message: Some(approving.first_message.clone()),
            output_schema: None,
            agent_mode: None,
            effort: None,
            contexts: vec![],
            file_ids: vec![],
            parent_task_id: None,
            run_as_user_id: None,
            headless: false,
            skills: vec![],
            agent_properties: Default::default(),
        };
        let intent = task_service::CreateTaskIntent::new(request);
        let refused = |e| create_refusal(&approving.requester_task_id, e);
        let new_task =
            task_service::normalize(self.create_ports(), viewer, &viewer.user_id, intent)
                .await
                .map_err(refused)?;
        let outcome = task_service::create_task(
            &self.0.task_creation,
            self.0.message_send.clone(),
            new_task,
            |_| async { serde_json::Value::Null },
        )
        .await
        .map_err(refused)?;
        Ok(outcome.task.task_id)
    }

    /// The id of the Workspace a request names, as `viewer` sees it. A
    /// requester cannot see the Workspace it asks for, so the CLI sends what it
    /// was given: an id, a declared key or a display name, tried in that order.
    async fn requested_workspace_id(
        &self,
        viewer: &ScopeContext,
        approving: &Approving,
    ) -> Result<WorkspaceId, CommandRefusal> {
        let named = approving.workspace.as_str();
        let resolver = &self.0.workspace_resolver;
        let looked_up = async {
            let by_id = resolver
                .resolve_ref(viewer, &WorkspaceRef::Id(WorkspaceId::new(named)))
                .await?;
            if !by_id.is_empty() {
                return Ok(by_id);
            }
            resolver
                .resolve_ref(viewer, &WorkspaceRef::Name(named.to_string()))
                .await
        };
        let found = looked_up.await.map_err(|error: StoreError| {
            tracing::warn!(%error, workspace = named, "Failed to look up a requested workspace");
            CommandRefusal::Failed {
                message: "The request could not be answered.".to_string(),
            }
        })?;
        the_one_named(named, found)
    }

    /// Whether this turn's Message is already persisted (the frame is a
    /// replay).
    ///
    /// The send path makes the same read and actually resolves the replay, so a
    /// failed lookup answers `false` rather than refusing the turn over it.
    async fn already_sent(&self, turn: &ThreadTurn) -> bool {
        match self.0.messages.find_by_uuid(&turn.message_uuid).await {
            Ok(existing) => existing.is_some_and(|message| message.task_id == turn.task_id),
            Err(error) => {
                tracing::warn!(%error, task_id = %turn.task_id, "T3 turn could not be checked for replay");
                false
            }
        }
    }
}

#[async_trait]
impl ThreadCommandSink for AppStateCommands {
    async fn send_turn(
        &self,
        viewer: &ScopeContext,
        turn: ThreadTurn,
    ) -> Result<(), CommandRefusal> {
        // Stored before the Message, so a turn reaching the agent always
        // names files that exist.
        //
        // A replay must be caught here, not in the send path: by the time
        // send resolves it (reads the existing Message, writes nothing),
        // these bytes are already in S3 under a file id no Message names.
        if let Some(harness) = turn.harness {
            self.switch_harness(viewer, &turn.task_id, harness, turn.model.as_deref())
                .await?;
        }
        let file_ids = if turn.attachments.is_empty() || self.already_sent(&turn).await {
            Vec::new()
        } else {
            self.resolve_attachments(viewer, &turn.attachments)
                .await?
                .file_ids
        };

        message_service::send_user_message(
            self.0.tasks.as_ref(),
            self.0.message_send.as_ref(),
            self.0.sandbox_waker.as_ref(),
            &Self::sender(viewer),
            &turn.task_id,
            message_service::UserMessage {
                text: turn.text,
                model: turn.model,
                agent_mode: turn.agent_mode,
                effort: turn.effort,
                resume: !turn.start_fresh,
                start_fresh: turn.start_fresh,
                message_uuid: Some(turn.message_uuid),
                file_ids,
                skills: turn.skills,
                queue: turn.queue,
                output_schema: turn.output_schema,
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| send_refusal(&turn.task_id, e))
    }

    async fn create_thread(
        &self,
        viewer: &ScopeContext,
        thread: NewThread,
    ) -> Result<(), CommandRefusal> {
        // Before anything is stored: the id arrives from the client and may
        // still be held by a creation that failed, and the attachments below go
        // to S3 under a file id no Message would ever name if the create is
        // refused here.
        free_thread_id(self.0.tasks.as_ref(), viewer, &thread.task_id).await?;

        // The transport is not selectable from T3, so a thread created there
        // runs the first catalog agent of the kind the person picked.
        let agent_profile = moatless_t3code::default_agent_for(&thread.instance);

        let attachments = match thread.first_message.as_ref() {
            Some(first) => self.resolve_attachments(viewer, &first.attachments).await?,
            None => ResolvedAttachments {
                file_ids: Vec::new(),
                stored_here: Vec::new(),
            },
        };

        let request = task_service::CreateTask {
            workspace: task_service::WorkspaceTarget::Id(WorkspaceId::new(thread.workspace_id)),
            sandbox: None,
            agent_profile,
            // Created unnamed: the agent names it on its first turn, and the
            // client's create title is a placeholder.
            name: None,
            description: None,
            branch: thread.branch,
            message: thread.first_message.as_ref().map(|m| m.text.clone()),
            output_schema: thread
                .first_message
                .as_ref()
                .and_then(|m| m.output_schema.clone()),
            model: thread.model,
            agent_mode: thread
                .first_message
                .as_ref()
                .and_then(|m| m.agent_mode.clone()),
            effort: thread.first_message.as_ref().and_then(|m| m.effort.clone()),
            contexts: vec![],
            file_ids: attachments.file_ids.clone(),
            parent_task_id: None,
            // The T3 surface has no run-as control; a task it opens runs as its caller.
            run_as_user_id: None,
            headless: false,
            skills: thread
                .first_message
                .as_ref()
                .map_or_default(|message| message.skills.clone()),
            agent_properties: moatless_types::agent::AgentProperties {
                runtime_mode: thread
                    .runtime_mode
                    .filter(|mode| agent_profile.supported_runtime_modes().contains(mode)),
                ..Default::default()
            },
        };

        let mut intent = task_service::CreateTaskIntent::new(request);
        intent.task_id = Some(thread.task_id.clone());
        // A thread created with nothing in it gets no sandbox until something
        // is sent to it, unless the create asked for one — see
        // [`NewThread::provision`].
        intent.provision = thread.first_message.is_some() || thread.provision;
        // T3's optimistic copy of the first message is keyed on the id it
        // minted, so that id has to be the one persisted.
        intent.first_message_uuid = thread.first_message.map(|m| m.message_uuid);

        // A create that fails writes no Message, so nothing will ever name the
        // inline bytes stored above — including the preflight failure this
        // thread id is being retried after, which would otherwise leave one
        // unreachable object per retry. Only what this call stored is taken
        // back; an uploaded attachment is the client's and outlives the retry.
        let new_task =
            match task_service::normalize(self.create_ports(), viewer, &viewer.user_id, intent)
                .await
            {
                Ok(new_task) => new_task,
                Err(e) => {
                    self.discard_attachments(viewer, &attachments.stored_here)
                        .await;
                    return Err(create_refusal(&thread.task_id, e));
                }
            };
        if let Err(e) = task_service::create_task(
            &self.0.task_creation,
            self.0.message_send.clone(),
            new_task,
            |_| async { serde_json::Value::Null },
        )
        .await
        {
            self.discard_attachments(viewer, &attachments.stored_here)
                .await;
            return Err(create_refusal(&thread.task_id, e));
        }
        // No binding is derived from the branch here: a person picks a branch to
        // read it or to continue work beside another thread, not only to join
        // its pull request. A thread reaches a pull request through
        // `thread.linkPullRequest`.
        Ok(())
    }

    async fn fork(&self, viewer: &ScopeContext, fork: ForkThread) -> Result<(), CommandRefusal> {
        // Same reason `create_thread` checks this first: the id arrives from
        // the client, and the fork writes rows keyed on it before any Task row
        // exists to claim it.
        free_thread_id(self.0.tasks.as_ref(), viewer, &fork.new_task_id).await?;

        let source_task_id = fork.source_task_id.clone();
        let new_task_id = fork.new_task_id.clone();
        self.0
            .task_fork
            .fork(
                fork::ForkCreationPorts {
                    normalize: self.create_ports(),
                    task_creation: &self.0.task_creation,
                    message_send: self.0.message_send.clone(),
                    switch: &self.0.task_switch,
                },
                viewer,
                fork::ForkRequest {
                    source_task_id: fork.source_task_id,
                    new_task_id: Some(fork.new_task_id),
                    at_turn: fork.at_turn,
                    message: fork.message,
                    // Deliberately only a side chat's: the client titles every
                    // other fork `<title> fork`, which would skip the title
                    // `fork::fork_naming` generates from the fork's message.
                    name: fork.title.filter(|_| fork.side_chat),
                    side_chat: fork.side_chat,
                    same_sandbox: fork.same_sandbox,
                    profile: fork
                        .harness
                        .map_or(fork::ForkProfile::Source, fork::ForkProfile::Harness),
                    model: fork.model,
                    agent_mode: fork.agent_mode,
                    effort: fork.effort,
                    // T3 has no skill picker of its own.
                    skills: Vec::new(),
                    caller_sandbox: None,
                },
                |_| async { serde_json::Value::Null },
            )
            .await
            .map_err(|error| match error {
                fork::ForkError::Source(e) => create_refusal(&source_task_id, e),
                fork::ForkError::Fork(e) => create_refusal(&new_task_id, e),
            })?;
        Ok(())
    }

    async fn merge_back(
        &self,
        viewer: &ScopeContext,
        source: &str,
        target: &str,
        through_turn: i32,
    ) -> Result<(), CommandRefusal> {
        self.0
            .task_fork
            .merge_back(viewer, source, target, through_turn)
            .await
            .map_err(|error| create_refusal(target, error))
    }

    async fn revert(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        keep_through: i32,
    ) -> Result<(), CommandRefusal> {
        self.0
            .task_rewind
            .rewind(viewer, task_id, keep_through)
            .await
            .map_err(|e| create_refusal(task_id, e))
    }

    async fn update_meta(
        &self,
        viewer: &ScopeContext,
        meta: ThreadMeta,
    ) -> Result<(), CommandRefusal> {
        let model = match meta.harness {
            Some(harness) => {
                self.switch_harness(viewer, &meta.task_id, harness, meta.model.as_deref())
                    .await?;
                None
            }
            None => meta.model,
        };
        if meta.title.is_none() && model.is_none() {
            return Ok(());
        }
        let patch = TaskPatch {
            name: meta.title,
            model,
            ..Default::default()
        };
        let updated = self
            .0
            .tasks
            .update_task(&meta.task_id, &patch, viewer)
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id = %meta.task_id, "T3 meta update failed");
                CommandRefusal::Failed {
                    message: "Could not update that thread.".to_string(),
                }
            })?;
        // `update_task` carries the access rule in its `WHERE`, so a viewer who
        // may not write the Task gets a clean `false` rather than an error.
        // Reporting that as success would leave T3 showing a title nothing
        // stored.
        if !updated {
            return Err(CommandRefusal::NotWritable {
                task_id: meta.task_id,
            });
        }
        Ok(())
    }

    async fn regenerate_title(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<bool, CommandRefusal> {
        let titles = &self.0.task_titles;
        if !titles.enabled() {
            return Ok(false);
        }
        let Some(title) = titles.regenerate(task_id).await else {
            return Err(CommandRefusal::Failed {
                message: "Could not generate a title for that thread.".to_string(),
            });
        };
        self.update_meta(
            viewer,
            ThreadMeta {
                task_id: task_id.to_string(),
                title: Some(title),
                model: None,
                harness: None,
            },
        )
        .await?;
        Ok(true)
    }

    async fn set_idle_timeout(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        minutes: i32,
    ) -> Result<(), CommandRefusal> {
        let patch = TaskPatch {
            ttl_minutes: Some(minutes),
            ..Default::default()
        };
        let updated = self
            .0
            .tasks
            .update_task(task_id, &patch, viewer)
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id, "T3 idle timeout update failed");
                CommandRefusal::Failed {
                    message: "Could not change that sandbox's idle timeout.".to_string(),
                }
            })?;
        // Same clean `false` as `update_meta`, and the same reason for turning
        // it into a refusal.
        if !updated {
            return Err(CommandRefusal::NotWritable {
                task_id: task_id.to_string(),
            });
        }
        Ok(())
    }

    async fn set_runtime_mode(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        mode: moatless_types::agent::RuntimeMode,
    ) -> Result<(), CommandRefusal> {
        let patch = TaskPatch {
            runtime_mode: Some(mode),
            ..Default::default()
        };
        let updated = self
            .0
            .tasks
            .update_task(task_id, &patch, viewer)
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id, "T3 runtime mode update failed");
                CommandRefusal::Failed {
                    message: "Could not change that thread's access mode.".to_string(),
                }
            })?;
        // Same clean `false` as `update_meta`, and the same reason for turning
        // it into a refusal.
        if !updated {
            return Err(CommandRefusal::NotWritable {
                task_id: task_id.to_string(),
            });
        }
        Ok(())
    }

    async fn set_visibility(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        visibility: Visibility,
    ) -> Result<(), CommandRefusal> {
        let patch = TaskPatch {
            visibility: Some(visibility),
            ..Default::default()
        };
        let updated = self
            .0
            .tasks
            .update_task(task_id, &patch, viewer)
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id, "T3 visibility update failed");
                CommandRefusal::Failed {
                    message: "Could not change that thread's visibility.".to_string(),
                }
            })?;
        // Same clean `false` as `update_meta`, and the same reason for turning
        // it into a refusal.
        if !updated {
            return Err(CommandRefusal::NotWritable {
                task_id: task_id.to_string(),
            });
        }
        // `info!`, matching the HTTP twin in `tasks::task::handlers`: the
        // transition opens the Task's Sandbox to every signed-in viewer, and
        // which surface it was made from must not decide whether it is
        // recorded. `orchestration_dispatch_command` logs refusals only.
        tracing::info!(
            task_id,
            user_id = %viewer.user_id,
            %visibility,
            "Task visibility updated from T3"
        );
        Ok(())
    }

    async fn interrupt(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        task_service::stop_agent(
            self.0.tasks.as_ref(),
            self.0.task_turns.as_ref(),
            self.0.sandbox.as_ref(),
            self.0.events.as_deref(),
            viewer,
            task_id,
        )
        .await
        .map(drop)
        .map_err(|e| create_refusal(task_id, e))
    }

    async fn force_stop(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        turn_number: Option<i32>,
    ) -> Result<task_service::ForceStop, CommandRefusal> {
        task_service::force_stop_agent(
            self.0.tasks.as_ref(),
            self.0.task_turns.as_ref(),
            self.0.sandbox.as_ref(),
            self.0.events.as_deref(),
            viewer,
            task_id,
            turn_number,
        )
        .await
        .map_err(|e| create_refusal(task_id, e))
    }

    async fn stop(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        task_service::stop_task(
            self.0.tasks.as_ref(),
            self.0.task_turns.as_ref(),
            self.0.sandbox.as_ref(),
            self.0.events.as_deref(),
            viewer,
            task_id,
            None,
        )
        .await
        .map_err(|e| create_refusal(task_id, e))
    }

    async fn archive(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.0
            .task_closer
            .close_for(viewer, task_id)
            .await
            .map_err(|e| create_refusal(task_id, e))
    }

    async fn unarchive(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        task_service::reopen_task_for(
            self.0.tasks.as_ref(),
            self.0.events.as_deref(),
            viewer,
            task_id,
        )
        .await
        .map_err(|e| create_refusal(task_id, e))
    }

    async fn follow(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        // The same gate the HTTP twin in `tasks::task::handlers` uses: a Task
        // the viewer cannot read must not be reachable by following it, and a
        // follow row for a Task that does not exist would list nothing.
        self.readable_task(viewer, task_id).await?;
        self.0
            .tasks
            .follow_task(&viewer.user_id, task_id)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))?;
        // `info!` for the reason `set_visibility` gives, and matching the same
        // pair of lines in the HTTP twin.
        tracing::info!(task_id, user_id = %viewer.user_id, "Task followed from T3");
        Ok(())
    }

    async fn unfollow(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        // No readability check, deliberately unlike `follow` and unlike the
        // HTTP twin: this deletes the viewer's own follow row, and a Task that
        // went private or was deleted underneath them is exactly the one they
        // still need to be able to drop. `docs/deferred-changes.md` holds the
        // HTTP side.
        self.0
            .tasks
            .unfollow_task(&viewer.user_id, task_id)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))?;
        // See `follow`.
        tracing::info!(task_id, user_id = %viewer.user_id, "Task unfollowed from T3");
        Ok(())
    }

    async fn settle(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        scripts: Arc<dyn SettleScripts>,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .settle_task(&viewer.user_id, task_id, chrono::Utc::now())
            .await
            .map_err(|e| Self::state_refusal(task_id, e))?;
        // Unknown counts as shared: a cleanup Script must not run where it
        // could tear down another member's work.
        let shared = task_service::shares_sandbox(self.0.tasks.as_ref(), viewer, task_id)
            .await
            .unwrap_or(true);
        let started = scripts.on_settle(viewer, task_id, shared).await;
        if started.is_empty() {
            self.release_settled(viewer, task_id).await;
            return Ok(());
        }
        // The settle answers now and the release follows the Scripts, so a
        // slow cleanup does not hold the person's settle open. Detached
        // deliberately: a release lost to a restart leaves the idle reaper to
        // stop the Sandbox.
        let commands = Self(self.0.clone());
        let (viewer, task_id) = (viewer.clone(), task_id.to_string());
        tokio::spawn(async move {
            scripts.wait_settled(&task_id, &started).await;
            // A message or an unsettle meanwhile means the Sandbox is in use
            // again; a message clears every follower's settle.
            match commands
                .0
                .tasks
                .is_settled_for(&viewer.user_id, &task_id)
                .await
            {
                Ok(true) => commands.release_settled(&viewer, &task_id).await,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, task_id, "A settled task was not re-read");
                }
            }
        });
        Ok(())
    }

    async fn steer_queued(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        message_uuid: &str,
    ) -> Result<(), CommandRefusal> {
        message_service::steer_queued_message(
            self.0.tasks.as_ref(),
            self.0.message_send.as_ref(),
            self.0.sandbox_waker.as_ref(),
            &Self::sender(viewer),
            task_id,
            message_uuid,
        )
        .await
        .map_err(|e| send_refusal(task_id, e))
    }

    async fn unsettle(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .unsettle_task(&viewer.user_id, task_id)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn snooze(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        snoozed_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .snooze_task(&viewer.user_id, task_id, snoozed_until, chrono::Utc::now())
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn unsnooze(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .unsnooze_task(&viewer.user_id, task_id, chrono::Utc::now())
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn change_queue(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        change: QueueChange,
    ) -> Result<(), CommandRefusal> {
        let send = self.0.message_send.as_ref();
        let changed = match change {
            QueueChange::Start { message_uuid } => {
                message_service::start_queued_message(
                    self.0.tasks.as_ref(),
                    send,
                    self.0.sandbox_waker.as_ref(),
                    &Self::sender(viewer),
                    task_id,
                    &message_uuid,
                )
                .await
            }
            QueueChange::Resume => {
                return message_service::resume_queue(
                    self.0.tasks.as_ref(),
                    send,
                    self.0.sandbox_waker.as_ref(),
                    &Self::sender(viewer),
                    task_id,
                )
                .await
                .map_err(|e| send_refusal(task_id, e));
            }
            QueueChange::Cancel { message_uuid } => {
                send.cancel_queued(task_id, &message_uuid).await
            }
            QueueChange::Edit {
                message_uuid,
                text,
                attachments,
            } => {
                let file_ids = match attachments {
                    Some(attachments) => Some(
                        self.resolve_attachments(viewer, &attachments)
                            .await?
                            .file_ids,
                    ),
                    None => None,
                };
                send.edit_queued(task_id, &message_uuid, &text, file_ids.as_deref())
                    .await
            }
            QueueChange::Reorder {
                message_uuid,
                before,
            } => {
                send.reorder_queued(task_id, &message_uuid, before.as_deref())
                    .await
            }
        }
        .map_err(|e| send_refusal(task_id, e))?;
        if !changed {
            return Err(CommandRefusal::Rejected {
                message: "That message is no longer waiting in the queue.".to_string(),
            });
        }
        Ok(())
    }

    async fn visit(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        visited_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), CommandRefusal> {
        self.readable_task(viewer, task_id).await?;
        self.0
            .tasks
            .mark_task_read(&viewer.user_id, task_id, visited_at)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn mark_unread(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
    ) -> Result<(), CommandRefusal> {
        self.readable_task(viewer, task_id).await?;
        self.0
            .tasks
            .mark_task_unread(&viewer.user_id, task_id)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn delete(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        only_if_unused: bool,
    ) -> Result<(), CommandRefusal> {
        if only_if_unused
            && !self
                .0
                .tasks
                .close_if_unused(task_id, viewer)
                .await
                .map_err(|e| Self::state_refusal(task_id, e))?
        {
            return Ok(());
        }
        removal::delete_task(
            self.0.sandbox.as_ref(),
            self.0.binding_directory.as_ref(),
            self.0.tasks.as_ref(),
            self.0.artifacts.as_ref(),
            viewer,
            task_id.to_string(),
        )
        .await
        .map_err(|e| create_refusal(task_id, e))
    }

    async fn pin(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        order_key: Option<String>,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .pin_task(
                &viewer.user_id,
                task_id,
                order_key.as_deref(),
                chrono::Utc::now(),
            )
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn unpin(&self, viewer: &ScopeContext, task_id: &str) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .unpin_task(&viewer.user_id, task_id)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn set_auto_settle(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        enabled: bool,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .set_auto_settle(&viewer.user_id, task_id, enabled, chrono::Utc::now())
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn set_pin_order_key(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        order_key: String,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .set_pin_order_key(&viewer.user_id, task_id, &order_key)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn set_active_order_key(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        order_key: String,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        self.0
            .tasks
            .set_active_order_key(&viewer.user_id, task_id, &order_key)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))
    }

    async fn set_group(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        group: Option<TaskGroup>,
        expected: GroupExpectation,
    ) -> Result<(), CommandRefusal> {
        self.ensure_followed_open(viewer, task_id).await?;
        let change = self
            .0
            .tasks
            .set_task_group(&viewer.user_id, task_id, group, expected)
            .await
            .map_err(|e| Self::state_refusal(task_id, e))?;
        group_refusal(task_id, change)
    }

    async fn answer_question(
        &self,
        viewer: &ScopeContext,
        answer: QuestionAnswer,
    ) -> Result<(), CommandRefusal> {
        message_service::send_user_message(
            self.0.tasks.as_ref(),
            self.0.message_send.as_ref(),
            self.0.sandbox_waker.as_ref(),
            &Self::sender(viewer),
            &answer.task_id,
            message_service::UserMessage {
                resume: true,
                tool_response: Some(message_service::ToolResponse {
                    tool_use_id: answer.tool_use_id,
                    tool_name: answer.tool_name,
                    payload: answer.payload,
                }),
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| send_refusal(&answer.task_id, e))
    }

    async fn link_pull_request(
        &self,
        viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal> {
        let (owner, repo) = github_owner_repo(&reference)?;
        let Some(installations) = self.0.adapter_installations.as_ref() else {
            return Err(CommandRefusal::Failed {
                message: "GitHub is not configured on this server.".to_string(),
            });
        };
        moatless_adapter_github_pr::pull_request_lookup::read_pull_request_as_task_actor(
            &installations.github_pr(),
            self.0.task_reader.as_ref(),
            viewer,
            &reference.task_id,
            (
                owner,
                repo,
                u64::try_from(reference.number).map_err(|_| CommandRefusal::Failed {
                    message: "That pull request number is not valid.".to_string(),
                })?,
            ),
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, task_id = %reference.task_id, "T3 pull request link refused: read failed");
            CommandRefusal::Failed {
                message: "That pull request could not be read.".to_string(),
            }
        })?;
        installations
            .github_connector()
            .connect_github_binding(
                &reference.repository,
                &reference.task_id,
                serde_json::json!({
                    "owner": owner,
                    "repo": repo,
                    "pr_number": reference.number,
                }),
                Some(&viewer.user_id),
                &moatless_adapter_model::binding::BindScope::because(
                    moatless_adapter_model::binding::BindReason::Follower,
                ),
            )
            .await
            .map_err(|error| {
                tracing::warn!(%error, task_id = %reference.task_id, "T3 pull request link failed");
                CommandRefusal::Failed {
                    message: "That pull request could not be linked.".to_string(),
                }
            })?;
        // A Binding the close path parked (`deactivate_for_task`) is re-bound
        // rather than re-created — `connect_github_binding` upserts on the same
        // key and leaves `active` alone — so linking it has to switch routing
        // back on for the row to reach `pullRequests`.
        self.activate_pull_request_binding(&reference).await
    }

    async fn unlink_pull_request(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
    ) -> Result<(), CommandRefusal> {
        let (owner, repo) = github_owner_repo(&reference)?;
        let subject_key = pull_request_subject(&reference, owner, repo);
        // Deleted rather than parked with `active` false: a parked row is still
        // this Task's row for the subject, so the next `bind_task_to_pr` — the
        // agent acting on the pull request the person just released — upserts
        // onto it and leaves it silently not routing.
        self.0
            .task_bindings
            .unbind(
                &reference.task_id,
                "github",
                PULL_REQUEST_SUBJECT_KIND,
                &subject_key,
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    task_id = %reference.task_id,
                    subject_key,
                    "T3 pull request unlink failed"
                );
                CommandRefusal::Failed {
                    message: "That pull request could not be unlinked.".to_string(),
                }
            })
    }

    async fn link_issue(
        &self,
        viewer: &ScopeContext,
        reference: ThreadIssueRef,
    ) -> Result<(), CommandRefusal> {
        super::issues::link_issue(FromRef::from_ref(&self.0), viewer, &reference).await
    }

    async fn unlink_issue(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadIssueRef,
    ) -> Result<(), CommandRefusal> {
        super::issues::unlink_issue(FromRef::from_ref(&self.0), &reference).await
    }

    async fn answer_task_request(
        &self,
        viewer: &ScopeContext,
        requester_task_id: &str,
        request_id: uuid::Uuid,
        approve: bool,
    ) -> Result<(), CommandRefusal> {
        let requests = &self.0.task_requests;
        let login = self.login(viewer).await;
        let refused = |e| task_request_refusal(requester_task_id, e);
        if !approve {
            return requests
                .decline(viewer, &login, requester_task_id, request_id)
                .await
                .map_err(refused);
        }
        let approving = requests
            .begin_approval(viewer, requester_task_id, request_id)
            .await
            .map_err(refused)?;
        let created = self.create_requested_task(viewer, &approving).await;
        let task_id = match created {
            Ok(task_id) => task_id,
            Err(refusal) => {
                requests.abandon_approval(&approving).await;
                return Err(refusal);
            }
        };
        // The Task already runs as the approver; only its link was lost.
        requests
            .complete_approval(viewer, &login, &approving, &task_id)
            .await
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    requester_task_id,
                    %request_id,
                    orphaned_task_id = %task_id,
                    "Task request approved but not recorded; its Task has no link"
                );
                refused(error)
            })
    }

    async fn release_held_answer(
        &self,
        viewer: &ScopeContext,
        task_id: &str,
        answer_id: uuid::Uuid,
        release: Release,
    ) -> Result<(), CommandRefusal> {
        let login = self.login(viewer).await;
        self.0
            .task_requests
            .release(viewer, &login, task_id, answer_id, release)
            .await
            .map_err(|e| task_request_refusal(task_id, e))
    }

    async fn answer_action_request(
        &self,
        viewer: &ScopeContext,
        requester_task_id: &str,
        request_id: uuid::Uuid,
        shown_hash: &str,
        approve: bool,
    ) -> Result<(), CommandRefusal> {
        // The approver group lists logins, so this reads the stored login: the
        // display name [`Self::login`] falls back to is not one.
        let login = moatless_ports::identity::UserResolver::run_as_target(
            self.0.user_directory.as_ref(),
            &viewer.user_id,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, user_id = %viewer.user_id, "Could not read an Action approver's login");
            CommandRefusal::Failed {
                message: "Could not read your login; try again.".to_string(),
            }
        })?
        .map(|user| user.login)
        .ok_or_else(|| CommandRefusal::Rejected {
            message: "Your account has no login, so it is in no approver group.".to_string(),
        })?;
        self.0
            .actions
            .answer(
                viewer,
                &login,
                requester_task_id,
                ActionAnswer {
                    request_id,
                    shown_hash,
                    approve,
                    surface: "task",
                    posted: None,
                },
            )
            .await
            .map_err(|e| action_refusal(requester_task_id, e))
    }

    async fn watch_pull_request(
        &self,
        _viewer: &ScopeContext,
        reference: ThreadPullRequestRef,
        watching: bool,
    ) -> Result<(), CommandRefusal> {
        let (owner, repo) = github_owner_repo(&reference)?;
        let subject_key = pull_request_subject(&reference, owner, repo);
        let found = self
            .0
            .task_bindings
            .set_watching(
                &reference.task_id,
                "github",
                PULL_REQUEST_SUBJECT_KIND,
                &subject_key,
                watching,
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    task_id = %reference.task_id,
                    subject_key,
                    "T3 pull request watch could not be updated"
                );
                CommandRefusal::Failed {
                    message: "That pull request could not be updated.".to_string(),
                }
            })?;
        if found.is_none() {
            return Err(CommandRefusal::Rejected {
                message: format!("{subject_key} is not linked to this thread."),
            });
        }
        Ok(())
    }
}

/// The `subject_key` of `reference`'s Binding, from the `(owner, repo)`
/// [`github_owner_repo`] accepted.
fn pull_request_subject(reference: &ThreadPullRequestRef, owner: &str, repo: &str) -> String {
    pull_request_key(&PullRequestRef {
        provider: SourceControlProviderKind::Github,
        host: reference.host.clone(),
        owner: owner.to_string(),
        repo: repo.to_string(),
        number: u64::try_from(reference.number).unwrap_or_default(),
    })
}

fn send_refusal(task_id: &str, error: MessageError) -> CommandRefusal {
    match error {
        MessageError::NotFound(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        MessageError::TaskClosed(_) => CommandRefusal::Rejected {
            message: "This task is closed and cannot take new messages.".to_string(),
        },
        MessageError::BadRequest(message) => CommandRefusal::Rejected { message },
        limit @ MessageError::SpendLimit { .. } => CommandRefusal::Rejected {
            message: limit.to_string(),
        },
        other => {
            tracing::warn!(error = %other, task_id, "T3 send failed");
            CommandRefusal::Failed {
                message: "The message could not be sent.".to_string(),
            }
        }
    }
}

/// Make the id a `thread.create` names available, or say why not. See
/// [`TaskCommands::claim_minted_id`].
pub(super) async fn free_thread_id(
    tasks: &TaskCommands,
    viewer: &ScopeContext,
    task_id: &str,
) -> Result<(), CommandRefusal> {
    let claim = tasks
        .claim_minted_id(viewer, task_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, task_id, "T3 thread create could not claim the id it was given");
            CommandRefusal::Failed {
                message: "The thread could not be created.".to_string(),
            }
        })?;
    match claim {
        MintedIdClaim::Free => Ok(()),
        MintedIdClaim::Reclaimed => {
            tracing::info!(
                task_id,
                "T3 thread create reclaimed a failed bootstrap's id"
            );
            Ok(())
        }
        MintedIdClaim::NotWritable => Err(CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        }),
        MintedIdClaim::Taken => Err(CommandRefusal::Rejected {
            message: "That thread already exists.".to_string(),
        }),
    }
}

pub(super) fn create_refusal(task_id: &str, error: TaskError) -> CommandRefusal {
    match error {
        TaskError::NotFound(_) | TaskError::Forbidden(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        TaskError::BadRequest(message) | TaskError::Preflight(message) => {
            CommandRefusal::Rejected { message }
        }
        // Understood, and refused for something the person can act on — a turn
        // still in flight, a lifecycle operation already holding the Sandbox.
        // The message carries through because it names what to do next, and
        // because the HTTP surface already answers these with the same string
        // as its 409 body, so repeating it here discloses nothing further.
        TaskError::Conflict(message) => CommandRefusal::Rejected { message },
        TaskError::RepoNotFound(id) => CommandRefusal::Rejected {
            message: format!("Repository {id} could not be found."),
        },
        other => {
            tracing::warn!(error = %other, task_id, "T3 task command failed");
            CommandRefusal::Failed {
                message: "The action could not be completed.".to_string(),
            }
        }
    }
}

/// The only id in `ids`, the Workspaces named `named`; refused when there is
/// none or more than one.
pub(super) fn the_one_named(
    named: &str,
    mut ids: Vec<WorkspaceId>,
) -> Result<WorkspaceId, CommandRefusal> {
    match ids.len() {
        1 => Ok(ids.remove(0)),
        0 => Err(CommandRefusal::Rejected {
            message: format!("You have no workspace named `{named}`."),
        }),
        _ => Err(CommandRefusal::Rejected {
            message: format!("More than one of your workspaces is named `{named}`."),
        }),
    }
}

fn task_request_refusal(task_id: &str, error: TaskRequestError) -> CommandRefusal {
    match error {
        TaskRequestError::TaskNotFound(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        TaskRequestError::NotFound(_) | TaskRequestError::AlreadyAnswered => {
            CommandRefusal::Rejected {
                message: "That request is no longer waiting on an answer.".to_string(),
            }
        }
        TaskRequestError::BadRequest(message)
        | TaskRequestError::Forbidden(message)
        | TaskRequestError::LinkClosed(message) => CommandRefusal::Rejected { message },
        other @ (TaskRequestError::Access(_) | TaskRequestError::Db(_)) => {
            tracing::warn!(error = %moatless_core::error::causal_chain(&other), task_id, "T3 task request answer failed");
            CommandRefusal::Failed {
                message: "The request could not be answered.".to_string(),
            }
        }
    }
}

fn action_refusal(task_id: &str, error: ActionError) -> CommandRefusal {
    match error {
        ActionError::TaskNotFound(_) => CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        },
        ActionError::RequestNotFound(_) | ActionError::AlreadyAnswered => {
            CommandRefusal::Rejected {
                message: "That request is no longer waiting on an answer.".to_string(),
            }
        }
        ActionError::NotFound(message)
        | ActionError::BadRequest(message)
        | ActionError::Forbidden(message)
        | ActionError::Busy(message)
        | ActionError::Conflict(message)
        | ActionError::DryRunFailed(message) => CommandRefusal::Rejected { message },
        other @ (ActionError::Executor(_) | ActionError::Store(_) | ActionError::Db(_)) => {
            tracing::warn!(error = %moatless_core::error::causal_chain(&other), task_id, "T3 Action request answer failed");
            CommandRefusal::Failed {
                message: "The request could not be answered.".to_string(),
            }
        }
    }
}

/// What the client is told about a `thread.group.set` that did not land.
pub(super) fn group_refusal(task_id: &str, change: GroupChange) -> Result<(), CommandRefusal> {
    let rejected = |message: &str| CommandRefusal::Rejected {
        message: message.to_string(),
    };
    match change {
        GroupChange::Changed | GroupChange::Unchanged => Ok(()),
        GroupChange::Conflict => Err(rejected(
            "The thread group changed. Review its membership and try again.",
        )),
        GroupChange::Disabled => Err(rejected(
            "Thread groups is off for you. Turn it on in Settings → Labs.",
        )),
        GroupChange::NotFollowed => Err(CommandRefusal::NotWritable {
            task_id: task_id.to_string(),
        }),
    }
}
