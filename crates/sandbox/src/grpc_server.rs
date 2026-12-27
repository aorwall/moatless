//! gRPC server implementing `SandboxService`.
//!
//! Receives commands from the backend (execute agent, stop agent, notify
//! messages, status checks, file search).

use std::pin::Pin;
use std::sync::Arc;

use futures::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use sandbox_proto::sandbox_service_server::SandboxService;
use sandbox_proto::{
    ApplyTaskScriptRequest, ApplyTaskScriptResponse, BackgroundWatchJobInfo, CancelWakeNoteRequest,
    CancelWakeNoteResponse, ExecuteAgentRequest, ExecuteAgentResponse, GetAgentStatusRequest,
    GetAgentStatusResponse, GetFileTreeRequest, GetFileTreeResponse, GetGitDiffPreviewRequest,
    GetGitDiffPreviewResponse, GetGitStatusRequest, GetGitStatusResponse, GetTaskScriptsRequest,
    GetTaskScriptsResponse, GitRef, GitRepoRange, GitWorkingTreeFile, KillCommandRequest,
    KillCommandResponse, ListCommandsRequest, ListCommandsResponse, ListFilesRequest,
    ListFilesResponse, ListGitRefsRequest, ListGitRefsResponse,
    ManagedCommand as ManagedCommandProto, ManagedCommandState, NotifyMessagesRequest,
    NotifyMessagesResponse, ReadFileRequest, ReadFileResponse, RecordWakeNoteRequest,
    RecordWakeNoteResponse, RefreshCredentialRequest, RefreshCredentialResponse, RunCommandRequest,
    RunCommandResponse, ScheduledJobInfo, SearchFilesByNameRequest, SearchFilesByNameResponse,
    StopAgentRequest, StopAgentResponse, SyncWorkspaceRequest, SyncWorkspaceResponse,
    TaskScript as TaskScriptProto, TerminalAttachRequest, TerminalAttachStreamEvent,
    TerminalClearRequest, TerminalClearResponse, TerminalCloseRequest, TerminalCloseResponse,
    TerminalOpenRequest, TerminalResizeRequest, TerminalResizeResponse, TerminalRestartRequest,
    TerminalSessionSnapshot, TerminalWriteRequest, TerminalWriteResponse, WakeupJobInfo,
    WriteFileIfUnchangedRequest, WriteFileIfUnchangedResponse, WriteFileRequest, WriteFileResponse,
    scheduled_job_info,
};

use crate::agent::handle::StopOutcome;
use crate::agent::scheduled_job::JobSnapshot;
use crate::agent::types::AgentStatus;
use crate::agent::wake_note;
use crate::browser::SharedBrowser;
use crate::code_intel::{CodeIntel, CodeIntelError};
use crate::commands::{CommandError, CommandRecord, CommandSpec, CommandState};
use crate::files;
use crate::state::{RegisterTaskContextError, SandboxState, TaskContext, TaskContextLookupError};
use crate::task_scripts::{self, TaskScript};
use crate::writer_admission::WriterPermit;

/// gRPC server for sandbox commands.
pub struct SandboxServiceImpl {
    pub state: SandboxState,
    code_intel: CodeIntel,
    browser: SharedBrowser,
}

impl SandboxServiceImpl {
    pub fn new(state: SandboxState) -> Self {
        let code_intel = CodeIntel::new(
            &state.config.language_servers,
            Arc::clone(&state.credentials),
            state.lifecycle_cancel.clone(),
        );
        let browser = SharedBrowser::new(
            state.config.shared_browser_bin.clone(),
            moatless_types::sandbox::SANDBOX_BROWSER_DEBUG_PORT,
            state.lifecycle_cancel.clone(),
        );
        Self {
            state,
            code_intel,
            browser,
        }
    }

    /// The browser the streams below show, which the agent's CLI joins.
    pub(crate) fn browser(&self) -> &SharedBrowser {
        &self.browser
    }

    /// The language servers behind `go_to_definition`, which the agent shares.
    pub(crate) fn code_intel(&self) -> &CodeIntel {
        &self.code_intel
    }

    /// Admit an RPC that is itself the only owner of its write, refusing it
    /// once teardown has begun.
    ///
    /// Hold the permit until the write is done or its writer is registered. A
    /// turn is admitted in [`crate::agent::dispatcher`], which every non-gRPC
    /// producer of one also reaches.
    fn admit_workspace_writer(&self) -> Result<WriterPermit, Status> {
        self.state
            .writer_admission
            .admit()
            .ok_or_else(|| Status::unavailable("sandbox is shutting down"))
    }

    async fn resolve_member_context(
        &self,
        task_id: Option<&str>,
    ) -> Result<Arc<TaskContext>, Status> {
        self.state.task_context(task_id).await.map_err(|e| match e {
            TaskContextLookupError::NotFound(_) | TaskContextLookupError::Empty => {
                Status::not_found("Task is not registered in this sandbox process")
            }
            TaskContextLookupError::Ambiguous => {
                Status::invalid_argument("task_id is required for shared sandbox requests")
            }
        })
    }
}

#[tonic::async_trait]
impl SandboxService for SandboxServiceImpl {
    type TerminalAttachStream =
        Pin<Box<dyn Stream<Item = Result<TerminalAttachStreamEvent, Status>> + Send + 'static>>;
    type WatchBrowserTabsStream = crate::browser::TabListStream;
    type AttachBrowserTabStream = crate::browser::FrameStream;

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn join_task(
        &self,
        request: Request<sandbox_proto::JoinTaskRequest>,
    ) -> Result<Response<sandbox_proto::JoinTaskResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self
            .state
            .register_task_context(
                req.task_id,
                req.checkout_mode.as_deref(),
                req.agent_profile.as_deref(),
            )
            .await
            .map_err(|e| match e {
                RegisterTaskContextError::EmptyTaskId => Status::invalid_argument(e.to_string()),
                RegisterTaskContextError::InvalidCheckoutMode(_)
                | RegisterTaskContextError::UnsupportedAgentProfile(_) => {
                    Status::invalid_argument(e.to_string())
                }
                RegisterTaskContextError::CheckoutMaterialization(_) => {
                    Status::failed_precondition(e.to_string())
                }
            })?;
        info!(
            task_id = %context.task_id,
            checkout_mode = context.checkout_mode.as_str(),
            checkout_dir = %context.checkout_dir,
            agent_profile = context.agent_profile.as_deref().unwrap_or("<unset>"),
            "Task joined sandbox process"
        );
        Ok(Response::new(sandbox_proto::JoinTaskResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn execute_agent(
        &self,
        request: Request<ExecuteAgentRequest>,
    ) -> Result<Response<ExecuteAgentResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let context = self
            .resolve_member_context(request.get_ref().task_id.as_deref())
            .await?;
        // Fetch pending messages and dispatch to the agent. Detached, but
        // through the dispatcher's supervision seam: the RPC returns before
        // dispatch finishes (`Ok` means "triggered"), and dispatch must
        // outlive the call to hold the single-flight guard across its ack
        // retries; `spawn_supervised` only stops a panic from disappearing.
        let state = self.state.clone();
        let task_id = context.task_id.clone();
        crate::agent::dispatcher::spawn_supervised("execute-agent-dispatch", async move {
            crate::agent::dispatcher::dispatch_pending_messages_for_task(state, task_id).await;
        });

        info!("Agent execution triggered via gRPC");
        Ok(Response::new(ExecuteAgentResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn stop_agent(
        &self,
        request: Request<StopAgentRequest>,
    ) -> Result<Response<StopAgentResponse>, Status> {
        let context = self
            .resolve_member_context(request.get_ref().task_id.as_deref())
            .await?;
        // Route the stop through the lifecycle owner, never publishing the
        // terminal event or branching on harness here. The ack resolves
        // once one `agent.stopped` publishes and the Turn closes, so `Ok`
        // means the stop was processed, not queued.
        let source = crate::agent::types::StopSource::from(request.get_ref().source());
        let run_id = request.get_ref().run_id.clone();
        let stop = async { context.agent_handle.stop_run(source, run_id).await.await };
        match tokio::time::timeout(std::time::Duration::from_secs(30), stop).await {
            Ok(Ok(StopOutcome::Stopped)) => {}
            Ok(Ok(StopOutcome::Superseded)) => {
                info!("Stop ignored: its run is already over");
                return Ok(Response::new(StopAgentResponse { superseded: true }));
            }
            Ok(Err(_)) => {
                // The lifecycle owner dropped the ack (e.g. the loop exited
                // without acking). The stop still took effect; log and continue.
                tracing::warn!(
                    task_id = %context.task_id,
                    "stop ack sender dropped before delivery"
                );
            }
            Err(_elapsed) => {
                tracing::warn!(
                    task_id = %context.task_id,
                    "stop ack timed out after 30s"
                );
                return Err(Status::deadline_exceeded("agent stop timed out"));
            }
        }

        info!("Agent stopped via gRPC");
        Ok(Response::new(StopAgentResponse { superseded: false }))
    }

    /// Push the workspace to S3 before the backend destroys the live copy.
    ///
    /// Never fails the call: the sandbox is the only reader of the volume, but
    /// a failed upload must not block the stop/remove transition, so the caller
    /// treats every outcome as advisory.
    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn sync_workspace(
        &self,
        _request: Request<SyncWorkspaceRequest>,
    ) -> Result<Response<SyncWorkspaceResponse>, Status> {
        let outcome = crate::workspace_sync::sync_on_request(&self.state).await;
        if outcome.synced {
            info!(bytes = outcome.bytes, "Workspace synced to S3 on request");
        }
        Ok(Response::new(SyncWorkspaceResponse {
            synced: outcome.synced,
            bytes: outcome.bytes as i64,
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_agent_status(
        &self,
        request: Request<GetAgentStatusRequest>,
    ) -> Result<Response<GetAgentStatusResponse>, Status> {
        let context = self
            .resolve_member_context(request.get_ref().task_id.as_deref())
            .await?;
        let agent_status = context.agent.status().await;
        let status = match agent_status {
            AgentStatus::Idle => "idle",
            AgentStatus::Running => "running",
            AgentStatus::Stopped => "stopped",
            AgentStatus::Waiting => "waiting",
        };

        let scheduled_jobs = context
            .scheduled_jobs
            .list()
            .await
            .into_iter()
            .map(|snap| match snap {
                JobSnapshot::Wakeup(w) => ScheduledJobInfo {
                    id: w.id,
                    registered_at_unix_ms: w.registered_at_unix_ms,
                    kind: Some(scheduled_job_info::Kind::Wakeup(WakeupJobInfo {
                        reason: w.reason,
                        prompt_preview: w.prompt_preview,
                        wakeup_at_unix_ms: w.wakeup_at_unix_ms,
                    })),
                },
                JobSnapshot::BackgroundWatch(b) => ScheduledJobInfo {
                    id: b.id,
                    registered_at_unix_ms: b.registered_at_unix_ms,
                    kind: Some(scheduled_job_info::Kind::BackgroundWatch(
                        BackgroundWatchJobInfo {
                            command_count: b.command_count,
                            commands: b.commands,
                        },
                    )),
                },
            })
            .collect();

        // Only registered commands count. The agent's own turn subprocess is
        // never in the registry, so this is meaningful whether or not a turn is
        // running.
        let commands: Vec<ManagedCommandProto> = context
            .commands
            .list()
            .await
            .into_iter()
            .map(managed_command_to_proto)
            .collect();
        let busy_processes = context.commands.busy().await;

        Ok(Response::new(GetAgentStatusResponse {
            status: status.to_string(),
            session_id: context.agent.last_session_id().await,
            last_error: context.agent.last_error().await,
            scheduled_jobs,
            busy_processes,
            commands,
            run_id: context.agent.current_run_id().await,
            last_preview_request_unix_ms: crate::preview_proxy::last_request_unix_ms(),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn run_command(
        &self,
        request: Request<RunCommandRequest>,
    ) -> Result<Response<RunCommandResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        if req.command.trim().is_empty() {
            return Err(Status::invalid_argument("command must not be empty"));
        }
        // Without this the child would inherit the *sandbox process's* cwd,
        // which is neither the workspace nor a checkout, so a command using a
        // relative path would run somewhere the caller never chose. Take the
        // Member's own workspace: an isolated Member has its own, and the pod's
        // names the Member it booted with.
        let cwd = req.cwd.unwrap_or_else(|| context.workspace_dir.clone());
        let command = context
            .commands
            .run(CommandSpec {
                command: req.command,
                cwd: Some(cwd),
                timeout: req.timeout_secs.map(std::time::Duration::from_secs),
                label: req.label,
                queue: req.queue,
            })
            .await
            .map_err(command_error_to_status)?;
        Ok(Response::new(RunCommandResponse {
            command: Some(managed_command_to_proto(command)),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn list_commands(
        &self,
        request: Request<ListCommandsRequest>,
    ) -> Result<Response<ListCommandsResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let commands = context
            .commands
            .read_for_agent(req.id.as_deref())
            .await
            .map_err(command_error_to_status)?;
        Ok(Response::new(ListCommandsResponse {
            commands: commands.into_iter().map(managed_command_to_proto).collect(),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn kill_command(
        &self,
        request: Request<KillCommandRequest>,
    ) -> Result<Response<KillCommandResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let command = context
            .commands
            .kill(&req.id)
            .await
            .map_err(command_error_to_status)?;
        Ok(Response::new(KillCommandResponse {
            command: Some(managed_command_to_proto(command)),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn record_wake_note(
        &self,
        request: Request<RecordWakeNoteRequest>,
    ) -> Result<Response<RecordWakeNoteResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        if req.text.trim().is_empty() {
            return Err(Status::invalid_argument("text must not be empty"));
        }
        wake_note::record(
            &wake_note::default_path(&self.state.config.workspace_dir),
            &context.task_id,
            req.text,
        )
        .await
        .map_err(|error| Status::internal(format!("failed to store the wake note: {error}")))?;
        info!(task_id = %context.task_id, "Recorded a wake note for the next start");
        Ok(Response::new(RecordWakeNoteResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn cancel_wake_note(
        &self,
        request: Request<CancelWakeNoteRequest>,
    ) -> Result<Response<CancelWakeNoteResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        wake_note::cancel(
            &wake_note::default_path(&self.state.config.workspace_dir),
            &context.task_id,
        )
        .await
        .map_err(|error| Status::internal(format!("failed to drop the wake note: {error}")))?;
        Ok(Response::new(CancelWakeNoteResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn notify_messages(
        &self,
        request: Request<NotifyMessagesRequest>,
    ) -> Result<Response<NotifyMessagesResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let context = self
            .resolve_member_context(request.get_ref().task_id.as_deref())
            .await?;
        // Same detached-but-supervised shape as `execute_agent` above.
        let state = self.state.clone();
        let task_id = context.task_id.clone();
        crate::agent::dispatcher::spawn_supervised("notify-messages-dispatch", async move {
            crate::agent::dispatcher::dispatch_pending_messages_for_task(state, task_id).await;
        });
        info!("Message processing triggered via gRPC");
        Ok(Response::new(NotifyMessagesResponse {}))
    }

    /// Answer a tool call parked for approval; `resolved` is false when no
    /// call waits under that id any more.
    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn resolve_approval(
        &self,
        request: Request<sandbox_proto::ResolveApprovalRequest>,
    ) -> Result<Response<sandbox_proto::ResolveApprovalResponse>, Status> {
        let req = request.into_inner();
        let decision = moatless_types::activity::ApprovalDecision::try_from(req.decision.as_str())
            .map_err(Status::invalid_argument)?;
        let context = self
            .resolve_member_context(Some(req.task_id.as_str()).filter(|id| !id.is_empty()))
            .await?;
        let answer = crate::agent::prompt::ApprovalAnswer {
            decision,
            feedback: req.feedback,
        };
        let resolved = context
            .agent
            .resolve_approval(&req.request_id, answer)
            .await;
        info!(approval = %req.request_id, %decision, resolved, "Approval answered");
        Ok(Response::new(sandbox_proto::ResolveApprovalResponse {
            resolved,
        }))
    }

    /// Apply a backend-pushed credential refresh. Routes the value through the
    /// sandbox-wide [`Dispatcher`] which writes files / updates env / etc. per
    /// the sink registered for the credential key.
    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn refresh_credential(
        &self,
        request: Request<RefreshCredentialRequest>,
    ) -> Result<Response<RefreshCredentialResponse>, Status> {
        let req = request.into_inner();
        info!(task_id = %req.task_id, key = %req.key, "RefreshCredential received");

        match self
            .state
            .credential_dispatcher
            .dispatch(&req.key, &req.value)
            .await
        {
            Ok(true) => Ok(Response::new(RefreshCredentialResponse {})),
            Ok(false) => Err(Status::invalid_argument(format!(
                "No sink registered for credential key: {}",
                req.key
            ))),
            Err(e) => Err(Status::internal(format!("Credential dispatch failed: {e}"))),
        }
    }

    /// Declare or drop one of this Member's own Scripts.
    ///
    /// Whole-state: the stored Script is replaced, never merged into.
    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn apply_task_script(
        &self,
        request: Request<ApplyTaskScriptRequest>,
    ) -> Result<Response<ApplyTaskScriptResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self.resolve_member_context(Some(&req.task_id)).await?;
        let script = req
            .script
            .ok_or_else(|| Status::invalid_argument("script is required"))?;

        if !task_scripts::is_valid_script_name(&script.name) {
            return Err(Status::invalid_argument(format!(
                "Invalid script name: {}",
                script.name
            )));
        }

        info!(
            script = %script.name,
            remove = req.remove,
            "ApplyTaskScript received"
        );
        let result = if req.remove {
            task_scripts::remove(&context.workspace_dir, &req.task_id, &script.name).await
        } else {
            task_scripts::apply(
                &context.workspace_dir,
                &req.task_id,
                task_script_from_proto(script)?,
            )
            .await
        };
        result.map_err(|e| Status::internal(format!("Failed to apply task script: {e}")))?;

        Ok(Response::new(ApplyTaskScriptResponse {}))
    }

    /// Read back every Script this Member has declared.
    ///
    /// The file on the workspace volume is the only record, so this reports
    /// what is on disk — a hand-edited one shows up here.
    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_task_scripts(
        &self,
        request: Request<GetTaskScriptsRequest>,
    ) -> Result<Response<GetTaskScriptsResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(Some(&req.task_id)).await?;
        let scripts = task_scripts::read_all(&context.workspace_dir, &req.task_id)
            .await
            .into_iter()
            .map(|(name, script)| (name, task_script_to_proto(script)))
            .collect();

        Ok(Response::new(GetTaskScriptsResponse { scripts }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_open(
        &self,
        request: Request<TerminalOpenRequest>,
    ) -> Result<Response<TerminalSessionSnapshot>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let snapshot = self
            .state
            .terminals
            .open(request.into_inner().into())
            .await?;
        Ok(Response::new(snapshot.into()))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_attach(
        &self,
        request: Request<TerminalAttachRequest>,
    ) -> Result<Response<Self::TerminalAttachStream>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let attached = self
            .state
            .terminals
            .attach(request.into_inner().into())
            .await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut events = attached.events;
        let snapshot_event = TerminalAttachStreamEvent {
            thread_id: attached.snapshot.thread_id.clone(),
            terminal_id: attached.snapshot.terminal_id.clone(),
            sequence: attached.snapshot.sequence,
            event: Some(
                sandbox_proto::terminal_attach_stream_event::Event::Snapshot(
                    attached.snapshot.into(),
                ),
            ),
        };
        let viewer = attached.viewer;
        let _handle = tokio::spawn(async move {
            // Released when the stream ends, so a viewer that left stops
            // answering terminal queries.
            let _viewer = viewer;
            if tx.send(Ok(snapshot_event)).await.is_err() {
                return;
            }
            loop {
                let next = tokio::select! {
                    next = events.recv() => next,
                    () = tx.closed() => return,
                };
                match next {
                    Ok(event) => {
                        if tx.send(Ok(event.into())).await.is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Ok(Response::new(
            Box::pin(ReceiverStream::new(rx)) as Self::TerminalAttachStream
        ))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %request.get_ref().task_id))]
    async fn watch_browser_tabs(
        &self,
        request: Request<sandbox_proto::WatchBrowserTabsRequest>,
    ) -> Result<Response<Self::WatchBrowserTabsStream>, Status> {
        let context = self
            .resolve_member_context(Some(&request.get_ref().task_id))
            .await?;
        Ok(Response::new(
            self.browser.tab_list_stream(context.task_id.clone()),
        ))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %request.get_ref().task_id))]
    async fn attach_browser_tab(
        &self,
        request: Request<sandbox_proto::AttachBrowserTabRequest>,
    ) -> Result<Response<Self::AttachBrowserTabStream>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(Some(&req.task_id)).await?;
        self.browser
            .frame_stream(&context.task_id, &req.tab_id)
            .await
            .map(Response::new)
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_write(
        &self,
        request: Request<TerminalWriteRequest>,
    ) -> Result<Response<TerminalWriteResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        self.state
            .terminals
            .write(request.into_inner().into())
            .await?;
        Ok(Response::new(TerminalWriteResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_resize(
        &self,
        request: Request<TerminalResizeRequest>,
    ) -> Result<Response<TerminalResizeResponse>, Status> {
        self.state
            .terminals
            .resize(request.into_inner().into())
            .await?;
        Ok(Response::new(TerminalResizeResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_clear(
        &self,
        request: Request<TerminalClearRequest>,
    ) -> Result<Response<TerminalClearResponse>, Status> {
        self.state
            .terminals
            .clear(request.into_inner().into())
            .await?;
        Ok(Response::new(TerminalClearResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_restart(
        &self,
        request: Request<TerminalRestartRequest>,
    ) -> Result<Response<TerminalSessionSnapshot>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let snapshot = self
            .state
            .terminals
            .restart(request.into_inner().into())
            .await?;
        Ok(Response::new(snapshot.into()))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn terminal_close(
        &self,
        request: Request<TerminalCloseRequest>,
    ) -> Result<Response<TerminalCloseResponse>, Status> {
        self.state
            .terminals
            .close(request.into_inner().into())
            .await?;
        Ok(Response::new(TerminalCloseResponse {}))
    }

    // ── File operations ──────────────────────────────────────────
    // Rooted at the workspace directory (`WORKSPACE_DIR`), not the primary
    // repo, so the frontend sees the whole workspace. Git overlays are
    // per-repo (root and sibling checkouts), paths prefixed by each repo's
    // workspace-relative location; degrades gracefully when no repos exist.

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_file_tree(
        &self,
        request: Request<GetFileTreeRequest>,
    ) -> Result<Response<GetFileTreeResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let root_dir = &context.workspace_dir;
        let root_path = if req.root_path.is_empty() {
            "."
        } else {
            &req.root_path
        };

        let (tree, summary) =
            files::tree::get_file_tree_with_changes(root_dir, root_path, req.recursive)
                .await
                .map_err(file_error_to_status)?;

        Ok(Response::new(GetFileTreeResponse {
            tree: tree.into_iter().map(tree_node_to_proto).collect(),
            git_summary: Some(sandbox_proto::GitSummary {
                total_files: summary.total_files,
                total_additions: summary.total_additions,
                total_deletions: summary.total_deletions,
                total_staged: summary.total_staged,
                total_modified: summary.total_modified,
                compare_base: summary.compare_base,
                has_changes: summary.has_changes,
            }),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<ReadFileResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let root_dir = &context.workspace_dir;

        if req.include_changes {
            let result = files::read_write::read_file_with_changes(root_dir, &req.path)
                .await
                .map_err(file_error_to_status)?;
            Ok(Response::new(ReadFileResponse {
                content: result.content,
                old_content: result.old_content,
                additions: result.additions,
                deletions: result.deletions,
                is_modified: result.is_modified,
                is_binary: if result.is_binary { Some(true) } else { None },
                media_type: result.media_type,
            }))
        } else {
            let result = files::read_write::read_file(root_dir, &req.path)
                .await
                .map_err(file_error_to_status)?;
            Ok(Response::new(ReadFileResponse {
                content: result.content,
                old_content: None,
                additions: None,
                deletions: None,
                is_modified: None,
                is_binary: if result.is_binary { Some(true) } else { None },
                media_type: result.media_type,
            }))
        }
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn go_to_definition(
        &self,
        request: Request<sandbox_proto::GoToDefinitionRequest>,
    ) -> Result<Response<sandbox_proto::GoToDefinitionResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let locations = self
            .code_intel
            .definition(&context.workspace_dir, &req.path, req.line, req.column)
            .await
            .map_err(|e| match e {
                CodeIntelError::File(e) => file_error_to_status(e),
                CodeIntelError::Unsupported(_) | CodeIntelError::Indexing(_) => {
                    Status::failed_precondition(e.to_string())
                }
                CodeIntelError::Server(_) => {
                    warn!(error = %e, path = %req.path, "Go-to-definition failed");
                    Status::unavailable(e.to_string())
                }
            })?;
        Ok(Response::new(sandbox_proto::GoToDefinitionResponse {
            locations: locations
                .into_iter()
                .map(|l| sandbox_proto::SourceLocation {
                    path: l.path,
                    line: l.line,
                    column: l.column,
                    end_line: l.end_line,
                    end_column: l.end_column,
                })
                .collect(),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn write_file(
        &self,
        request: Request<WriteFileRequest>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let root_dir = &context.workspace_dir;

        files::read_write::write_file(root_dir, &req.path, &req.content)
            .await
            .map_err(file_error_to_status)?;

        info!(path = %req.path, "File written via gRPC");
        Ok(Response::new(WriteFileResponse {}))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn write_file_if_unchanged(
        &self,
        request: Request<WriteFileIfUnchangedRequest>,
    ) -> Result<Response<WriteFileIfUnchangedResponse>, Status> {
        let _permit = self.admit_workspace_writer()?;
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;

        let written = files::read_write::write_file_if_unchanged(
            &context.workspace_dir,
            &req.path,
            req.content,
            req.if_revisions,
        )
        .await
        .map_err(file_error_to_status)?;

        info!(path = %req.path, written, "Checked file write via gRPC");
        Ok(Response::new(WriteFileIfUnchangedResponse {
            changed_on_disk: !written,
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn list_files(
        &self,
        request: Request<ListFilesRequest>,
    ) -> Result<Response<ListFilesResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let root_dir = &context.workspace_dir;
        let path = if req.path.is_empty() { "." } else { &req.path };

        let files = files::tree::list_files(root_dir, path, req.recursive, req.respect_gitignore)
            .await
            .map_err(file_error_to_status)?;

        Ok(Response::new(ListFilesResponse { files }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn search_files_by_name(
        &self,
        request: Request<SearchFilesByNameRequest>,
    ) -> Result<Response<SearchFilesByNameResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let root_dir = &context.workspace_dir;

        let results = files::search::search_files_by_name(
            root_dir,
            &req.query,
            req.case_sensitive,
            req.max_results,
        )
        .await
        .map_err(|e| Status::internal(format!("Failed to search files: {e}")))?;

        let total_matches = i32::try_from(results.len()).unwrap_or(i32::MAX);
        Ok(Response::new(SearchFilesByNameResponse {
            files: results
                .into_iter()
                .map(|m| sandbox_proto::FileNameMatch {
                    path: m.path,
                    matches: m.matches,
                })
                .collect(),
            total_matches,
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn search_file_contents(
        &self,
        request: Request<sandbox_proto::SearchFileContentsRequest>,
    ) -> Result<Response<sandbox_proto::SearchFileContentsResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let query = files::content_search::ContentQuery {
            query: &req.query,
            case_sensitive: req.case_sensitive,
            whole_word: req.whole_word,
            use_regex: req.use_regex,
            max_results: req.max_results,
        };
        let found = files::content_search::search_contents(&context.workspace_dir, &query)
            .await
            .map_err(|error| match error {
                files::content_search::ContentSearchError::NotInstalled => {
                    Status::failed_precondition(error.to_string())
                }
                files::content_search::ContentSearchError::Failed(_) => {
                    Status::internal(error.to_string())
                }
            })?;
        Ok(Response::new(sandbox_proto::SearchFileContentsResponse {
            matches: found
                .matches
                .into_iter()
                .map(|found| sandbox_proto::FileContentMatch {
                    path: found.path,
                    line_number: found.line_number,
                    line_content: found.line_content,
                    ranges: found
                        .ranges
                        .into_iter()
                        .map(|(start, end)| sandbox_proto::ContentMatchRange { start, end })
                        .collect(),
                })
                .collect(),
            truncated: found.truncated,
            regex_error: found.regex_error,
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn stat_files(
        &self,
        request: Request<sandbox_proto::StatFilesRequest>,
    ) -> Result<Response<sandbox_proto::StatFilesResponse>, Status> {
        let req = request.into_inner();
        if req.paths.len() > MAX_STAT_PATHS {
            return Err(Status::invalid_argument(format!(
                "At most {MAX_STAT_PATHS} paths per request"
            )));
        }
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let stats = files::read_write::stat(&context.workspace_dir, &req.paths).await;
        Ok(Response::new(sandbox_proto::StatFilesResponse {
            entries: stats
                .into_iter()
                .map(|stat| {
                    use files::read_write::PathStat;
                    use sandbox_proto::FileStatKind;
                    let (kind, size, media_type) = match stat {
                        PathStat::Missing => (FileStatKind::Unspecified, None, None),
                        PathStat::File { size, media_type } => {
                            (FileStatKind::File, Some(size), media_type)
                        }
                        PathStat::Directory => (FileStatKind::Directory, None, None),
                        PathStat::Other => (FileStatKind::Other, None, None),
                    };
                    sandbox_proto::FileStat {
                        kind: kind.into(),
                        size,
                        media_type,
                    }
                })
                .collect(),
        }))
    }

    // ── Git review ───────────────────────────────────────────────
    //
    // Diffs span every repository in the workspace and carry
    // workspace-relative paths, so a file a patch names is a file `ReadFile`
    // can open. Branch state and refs answer for the primary repository, whose
    // HEAD and ref namespace are the only ones those questions have.

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_git_diff_preview(
        &self,
        request: Request<GetGitDiffPreviewRequest>,
    ) -> Result<Response<GetGitDiffPreviewResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let options = files::review::PreviewOptions {
            ignore_whitespace: req.ignore_whitespace,
            list_cut_files: req.list_cut_files,
        };
        let repos = review_repositories(&context.workspace_dir, req.repository.as_deref()).await?;
        let preview =
            files::review::diff_preview_of(&repos, req.base_ref.as_deref(), options).await;

        Ok(Response::new(GetGitDiffPreviewResponse {
            repository: req.repository.unwrap_or_default(),
            working_tree_diff: preview.working_tree.diff,
            working_tree_truncated: preview.working_tree.truncated || preview.working_tree.omitted,
            branch_diff: preview.branch.diff,
            branch_truncated: preview.branch.truncated,
            ranges: preview
                .ranges
                .into_iter()
                .map(|range| GitRepoRange {
                    prefix: range.prefix,
                    base_ref: range.base_ref.unwrap_or_default(),
                    head_ref: range.head_ref.unwrap_or_default(),
                })
                .collect(),
            working_tree_files: preview
                .working_tree_files
                .into_iter()
                .map(changed_file_to_proto)
                .collect(),
            branch_files: preview
                .branch_files
                .into_iter()
                .map(changed_file_to_proto)
                .collect(),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_git_diff_file_patches(
        &self,
        request: Request<sandbox_proto::GetGitDiffFilePatchesRequest>,
    ) -> Result<Response<sandbox_proto::GetGitDiffFilePatchesResponse>, Status> {
        let req = request.into_inner();
        let scope = diff_scope(req.scope)?;
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let repos = review_repositories(&context.workspace_dir, req.repository.as_deref()).await?;
        let patches = files::file_patches::file_patches(
            &repos,
            &files::file_patches::FilePatchesRequest {
                scope,
                base_ref: req.base_ref.as_deref(),
                ignore_whitespace: req.ignore_whitespace,
                paths: &req.paths,
            },
        )
        .await
        .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(
            sandbox_proto::GetGitDiffFilePatchesResponse {
                patches: patches
                    .into_iter()
                    .map(|read| sandbox_proto::GitDiffFilePatch {
                        file: Some(changed_file_to_proto(read.file)),
                        diff: read.patch.diff,
                        truncated: read.patch.truncated || read.patch.omitted,
                    })
                    .collect(),
                repository: req.repository.unwrap_or_default(),
            },
        ))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_git_diff_file_contents(
        &self,
        request: Request<sandbox_proto::GetGitDiffFileContentsRequest>,
    ) -> Result<Response<sandbox_proto::GetGitDiffFileContentsResponse>, Status> {
        use files::review::DiffFileError;
        let req = request.into_inner();
        let scope = diff_scope(req.scope)?;
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let file = files::review::DiffFileRequest {
            scope,
            base_ref: req.base_ref.as_deref(),
            old_path: &req.old_path,
            new_path: &req.new_path,
            added: req.added,
            deleted: req.deleted,
        };
        let contents = match req.repository.as_deref() {
            Some(name) => {
                let repo = scoped_repository(&context.workspace_dir, name).await?;
                let root = repo.abs_path.clone();
                files::review::diff_file_contents_in(&root, &[repo], &file).await
            }
            None => files::review::diff_file_contents(&context.workspace_dir, &file).await,
        };
        let (old_contents, new_contents) = contents.map_err(|error| match error {
            DiffFileError::NotFound(message) => Status::not_found(message),
            DiffFileError::Refused(message) => Status::failed_precondition(message),
            DiffFileError::Git(message) => Status::internal(message),
        })?;
        Ok(Response::new(
            sandbox_proto::GetGitDiffFileContentsResponse {
                old_contents,
                new_contents,
                repository: req.repository.unwrap_or_default(),
            },
        ))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn get_git_status(
        &self,
        request: Request<GetGitStatusRequest>,
    ) -> Result<Response<GetGitStatusResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let status = if let Some(name) = req.repository.as_deref() {
            let repo = scoped_repository(&context.workspace_dir, name).await?;
            files::review::status(&repo.abs_path, &repo.abs_path).await
        } else {
            let checkout = self
                .state
                .config
                .primary_checkout()
                .map(|_| context.checkout_dir.as_str());
            let primary = files::review::primary_repo_dir(&context.workspace_dir, checkout).await;
            files::review::status(&context.workspace_dir, &primary).await
        };

        Ok(Response::new(GetGitStatusResponse {
            repository: req.repository.unwrap_or_default(),
            is_repo: status.is_repo,
            ref_name: status.ref_name.unwrap_or_default(),
            is_default_ref: status.is_default_ref,
            has_primary_remote: status.has_primary_remote,
            has_upstream: status.has_upstream,
            ahead_count: status.ahead_count,
            behind_count: status.behind_count,
            ahead_of_default_count: status.ahead_of_default_count,
            has_working_tree_changes: status.has_working_tree_changes,
            working_tree_files: status
                .working_tree_files
                .into_iter()
                .map(|file| GitWorkingTreeFile {
                    path: file.path,
                    insertions: file.insertions,
                    deletions: file.deletions,
                })
                .collect(),
        }))
    }

    #[tracing::instrument(skip_all, fields(request_id = %uuid::Uuid::new_v4(), task_id = %self.state.config.task_id))]
    async fn list_git_refs(
        &self,
        request: Request<ListGitRefsRequest>,
    ) -> Result<Response<ListGitRefsResponse>, Status> {
        let req = request.into_inner();
        let context = self.resolve_member_context(req.task_id.as_deref()).await?;
        let repo_dir = if let Some(name) = req.repository.as_deref() {
            scoped_repository(&context.workspace_dir, name)
                .await?
                .abs_path
        } else {
            let checkout = self
                .state
                .config
                .primary_checkout()
                .map(|_| context.checkout_dir.as_str());
            files::review::primary_repo_dir(&context.workspace_dir, checkout).await
        };
        let listing = files::review::list_refs(&repo_dir).await;

        Ok(Response::new(ListGitRefsResponse {
            repository: req.repository.unwrap_or_default(),
            is_repo: listing.is_repo,
            has_primary_remote: listing.has_primary_remote,
            refs: listing
                .refs
                .into_iter()
                .map(|reference| GitRef {
                    name: reference.name,
                    is_remote: reference.is_remote,
                    remote_name: reference.remote_name.unwrap_or_default(),
                    current: reference.current,
                    is_default: reference.is_default,
                })
                .collect(),
            truncated: listing.truncated,
        }))
    }
}

// ── Helpers ──────────────────────────────────────────────────────

/// The repository a git review request names, or `NotFound` when the workspace
/// has none cloned there.
async fn scoped_repository(workspace_dir: &str, name: &str) -> Result<files::git::GitRepo, Status> {
    files::review::repository_scope(workspace_dir, name)
        .await
        .ok_or_else(|| Status::not_found(format!("No repository is cloned to `{name}`.")))
}

/// The repositories a review reads: the one cloned to `name`, else every one.
async fn review_repositories(
    workspace_dir: &str,
    name: Option<&str>,
) -> Result<Vec<files::git::GitRepo>, Status> {
    match name {
        Some(name) => Ok(vec![scoped_repository(workspace_dir, name).await?]),
        None => Ok(files::git::discover_git_repos(workspace_dir).await),
    }
}

fn diff_scope(scope: i32) -> Result<files::review::DiffScope, Status> {
    match sandbox_proto::GitDiffScope::try_from(scope) {
        Ok(sandbox_proto::GitDiffScope::WorkingTree) => Ok(files::review::DiffScope::WorkingTree),
        Ok(sandbox_proto::GitDiffScope::Branch) => Ok(files::review::DiffScope::Branch),
        _ => Err(Status::invalid_argument("Unknown diff scope")),
    }
}

fn changed_file_to_proto(file: files::file_patches::DiffFile) -> sandbox_proto::GitDiffFile {
    use files::file_patches::FileChange;
    use sandbox_proto::GitFileChange;
    sandbox_proto::GitDiffFile {
        path: file.path,
        change: match file.change {
            FileChange::Change => GitFileChange::Changed,
            FileChange::New => GitFileChange::New,
            FileChange::Deleted => GitFileChange::Deleted,
        }
        .into(),
        additions: file.additions,
        deletions: file.deletions,
        fingerprint: file.fingerprint.unwrap_or_default(),
    }
}

fn managed_command_to_proto(c: CommandRecord) -> ManagedCommandProto {
    ManagedCommandProto {
        id: c.id,
        command: c.command,
        label: c.label,
        pid: c.pid,
        started_at_unix_ms: c.started_at_unix_ms,
        timeout_secs: c.timeout.as_secs(),
        deadline_unix_ms: c.deadline_unix_ms,
        state: match c.state {
            CommandState::Queued => ManagedCommandState::Queued,
            CommandState::Running => ManagedCommandState::Running,
            CommandState::Exited => ManagedCommandState::Exited,
            CommandState::TimedOut => ManagedCommandState::TimedOut,
            CommandState::Killed => ManagedCommandState::Killed,
        } as i32,
        exit_code: c.exit_code,
        log_path: c.log_path.display().to_string(),
        finished_at_unix_ms: c.finished_at_unix_ms,
    }
}

fn command_error_to_status(e: CommandError) -> Status {
    match e {
        CommandError::NotFound(_) => Status::not_found(e.to_string()),
        CommandError::Log { .. } | CommandError::Spawn(_) => Status::internal(e.to_string()),
    }
}

fn task_script_to_proto(script: TaskScript) -> TaskScriptProto {
    TaskScriptProto {
        name: script.name,
        command: script.command,
        label: script.label,
        icon: script.icon,
        port: script.port.map(u32::from),
        run_on_start: script.run_on_start,
    }
}

/// Fallible, not a `From`: the wire carries the port as a `uint32`, and
/// anything past a `u16` is not a port at all.
fn task_script_from_proto(script: TaskScriptProto) -> Result<TaskScript, Status> {
    let port = script
        .port
        .map(u16::try_from)
        .transpose()
        .map_err(|_| Status::invalid_argument("port must fit in 16 bits"))?;
    Ok(TaskScript {
        name: script.name,
        command: script.command,
        label: script.label,
        icon: script.icon,
        port,
        run_on_start: script.run_on_start,
    })
}

fn tree_node_to_proto(node: files::tree::FileTreeNode) -> sandbox_proto::FileTreeNode {
    sandbox_proto::FileTreeNode {
        name: node.name,
        path: node.path,
        node_type: match node.node_type {
            files::tree::FileNodeType::File => sandbox_proto::FileNodeType::File.into(),
            files::tree::FileNodeType::Directory => sandbox_proto::FileNodeType::Directory.into(),
        },
        is_changed: node.is_changed,
        git_status: node.git_status,
        additions: node.additions,
        deletions: node.deletions,
        is_staged: node.is_staged,
        children: node.children.into_iter().map(tree_node_to_proto).collect(),
    }
}

/// The most paths one `StatFiles` call answers; the client batches 64.
const MAX_STAT_PATHS: usize = 256;

fn file_error_to_status(e: files::FileError) -> Status {
    match e {
        files::FileError::InvalidPath(msg) => Status::invalid_argument(msg),
        files::FileError::NotFound(msg) => Status::not_found(msg),
        files::FileError::IsDirectory(msg) => {
            Status::failed_precondition(format!("Path is a directory: {msg}"))
        }
        files::FileError::Io(e) => Status::internal(format!("IO error: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shutdown flush reads the tree once; a writer started after that read
    /// outlives this process and changes what the tagged snapshot claims. Each
    /// request here is otherwise invalid, so the refusal also pins that the
    /// closure is answered before the arguments are.
    #[tokio::test]
    async fn a_closed_workspace_admits_no_further_writer() {
        let service = SandboxServiceImpl::new(crate::state::test_support::state_for_test());
        service
            .state
            .writer_admission
            .close_and_drain(std::time::Duration::from_secs(5))
            .await;

        let refusals = [
            service
                .join_task(Request::new(sandbox_proto::JoinTaskRequest::default()))
                .await
                .err(),
            service
                .notify_messages(Request::new(NotifyMessagesRequest::default()))
                .await
                .err(),
            service
                .record_wake_note(Request::new(RecordWakeNoteRequest::default()))
                .await
                .err(),
            service
                .cancel_wake_note(Request::new(CancelWakeNoteRequest::default()))
                .await
                .err(),
            service
                .run_command(Request::new(RunCommandRequest::default()))
                .await
                .err(),
            service
                .terminal_open(Request::new(TerminalOpenRequest::default()))
                .await
                .err(),
            service
                .terminal_write(Request::new(TerminalWriteRequest::default()))
                .await
                .err(),
            service
                .terminal_restart(Request::new(TerminalRestartRequest::default()))
                .await
                .err(),
            service
                .write_file(Request::new(WriteFileRequest::default()))
                .await
                .err(),
            service
                .write_file_if_unchanged(Request::new(WriteFileIfUnchangedRequest::default()))
                .await
                .err(),
            service
                .execute_agent(Request::new(ExecuteAgentRequest::default()))
                .await
                .err(),
        ];

        for refusal in refusals {
            assert_eq!(
                refusal.map(|status| status.code()),
                Some(tonic::Code::Unavailable),
                "a writer was admitted after the workspace was closed to writers"
            );
        }
    }

    /// The same calls before the closure are answered on their merits, so the
    /// guard above is what refuses them and not the empty request.
    #[tokio::test]
    async fn an_open_workspace_answers_a_writer_on_its_merits() {
        let service = SandboxServiceImpl::new(crate::state::test_support::state_for_test());

        let status = service
            .run_command(Request::new(RunCommandRequest::default()))
            .await
            .expect_err("an empty command is rejected");
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    /// Both domain node types are representable on the wire, and the mapping is
    /// what the backend decodes back into `"file"` / `"directory"`. Nested
    /// nodes must carry their own discriminant, not the parent's.
    #[test]
    fn tree_node_types_map_onto_their_wire_discriminants() {
        fn node(
            name: &str,
            node_type: files::tree::FileNodeType,
            children: Vec<files::tree::FileTreeNode>,
        ) -> files::tree::FileTreeNode {
            files::tree::FileTreeNode {
                name: name.to_string(),
                path: name.to_string(),
                node_type,
                is_changed: false,
                git_status: None,
                additions: None,
                deletions: None,
                is_staged: None,
                children,
            }
        }

        let proto = tree_node_to_proto(node(
            "src",
            files::tree::FileNodeType::Directory,
            vec![node("main.rs", files::tree::FileNodeType::File, vec![])],
        ));

        assert_eq!(
            sandbox_proto::FileNodeType::try_from(proto.node_type),
            Ok(sandbox_proto::FileNodeType::Directory)
        );
        assert_eq!(
            sandbox_proto::FileNodeType::try_from(proto.children[0].node_type),
            Ok(sandbox_proto::FileNodeType::File)
        );
    }
}
