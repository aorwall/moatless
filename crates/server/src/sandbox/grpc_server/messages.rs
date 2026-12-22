//! The messages a sandbox takes off its queue, and the prompt it runs them
//! with.

use tonic::{Request, Response, Status};
use tracing::{debug, info, warn};

use sandbox_proto::{
    AcknowledgeMessagesRequest, AcknowledgeMessagesResponse, EnqueueSandboxMessageRequest,
    EnqueueSandboxMessageResponse, GetPendingMessagesRequest, GetPendingMessagesResponse,
    GetSystemPromptRequest, GetSystemPromptResponse,
};

use moatless_types::access_control::ScopeContext;

use crate::sandbox_driver::{DriveError, SandboxDrivers};
use moatless_tasks::agent::prompt;
use moatless_tasks::inbox::view::turn_driver;
use moatless_tasks::task::title;
use moatless_tasks::task_turn::models::TurnStatus;
use moatless_types::agent::{AgentProfile, Harness};

use super::state::BackendSandboxServiceImpl;

#[cfg(all(test, feature = "db-tests"))]
#[path = "messages_db_tests.rs"]
mod db_tests;

/// Hand the Sandbox to `driver` before their turn reads its credentials,
/// returning their token when this switched it, pushed or not. A failed
/// switch fails the fetch; a writer who lost write keeps the driver as it is,
/// rather than wedging their message for good.
async fn drive_turn(
    drivers: &SandboxDrivers,
    task_id: &str,
    driver: &str,
) -> Result<Option<String>, Status> {
    match drivers.drive(task_id, driver).await {
        Ok(token) => Ok(token),
        Err(DriveError::Forbidden(reason)) => {
            warn!(task_id, driver, %reason, "The turn's writer cannot drive the sandbox; driver kept");
            Ok(None)
        }
        Err(DriveError::Unavailable(reason)) => {
            warn!(task_id, driver, %reason, "Failed to hand the sandbox to the turn's writer");
            Err(Status::unavailable(
                "Failed to hand the sandbox to the turn's writer",
            ))
        }
    }
}

/// Hand a Loop task's Sandbox back to its owner for a turn no person started,
/// so a person who wrote to it earlier drives only their own turns rather than
/// lending their credentials to the Loop's autonomous ones.
async fn release_turn(drivers: &SandboxDrivers, task_id: &str) -> Result<Option<String>, Status> {
    drivers.release(task_id).await.map_err(|error| {
        warn!(task_id, %error, "Failed to hand the sandbox back to its owner");
        Status::unavailable("Failed to hand the sandbox back to its owner")
    })
}

/// Whether the turn's driver wants the agent's prediction of their next
/// message. A turn no person drives (a Loop, an adapter, a child task) never
/// does: nobody sits at its composer.
async fn suggests_prompts(service: &BackendSandboxServiceImpl, driver: Option<&str>) -> bool {
    let (Some(driver), Some(handlers)) = (driver, service.handlers.as_ref()) else {
        return false;
    };
    let Ok(user_id) = uuid::Uuid::parse_str(driver) else {
        return false;
    };
    moatless_t3code::prompt_suggestions_enabled(handlers.viewer_settings.as_ref(), &user_id).await
}

/// Whether the turn's agent compacts its context beside the turn.
///
/// The switch is the driver's own, so in a shared Task it follows whoever
/// wrote the message that starts the turn. A turn no person drives follows
/// the Task's owner instead: nobody is waiting, but it compacts all the same.
async fn compacts_in_background(
    service: &BackendSandboxServiceImpl,
    driver: Option<&str>,
    task: Option<&moatless_types::task::Task>,
) -> bool {
    let (Some(task), Some(handlers)) = (task, service.handlers.as_ref()) else {
        return false;
    };
    if task.agent_profile.harness() != Harness::Codex {
        return false;
    }
    let person = driver.or(task.owner_user_id.as_deref());
    let Some(user_id) = person.and_then(|id| uuid::Uuid::parse_str(id).ok()) else {
        return false;
    };
    moatless_t3code::background_compaction_enabled(handlers.viewer_settings.as_ref(), &user_id)
        .await
}

/// What the Task may still spend under `TASK_SPEND_LIMIT_USD`, sent with each
/// delivery so a Claude turn stops at it. `None` without a limit or when the
/// read fails; that turn then runs without a budget.
async fn remaining_budget_usd(service: &BackendSandboxServiceImpl, task_id: &str) -> Option<f64> {
    let limit = service.backend_config.sandbox.task_spend_limit_usd?;
    let turns = &service.ingress.as_ref()?.task_turns;
    match turns.spent_usd(task_id).await {
        Ok(spent) => Some((limit - spent).max(0.0)),
        Err(error) => {
            warn!(%error, task_id, "Failed to read the task's spend for its turn budget");
            None
        }
    }
}

/// Return pending messages for a task, which the sandbox polls for.
#[tracing::instrument(
    skip_all,
    fields(
        request_id = %uuid::Uuid::new_v4(),
        task_id = tracing::field::Empty,
        user_id = tracing::field::Empty
    )
)]
pub(super) async fn get_pending_messages(
    service: &BackendSandboxServiceImpl,
    request: Request<GetPendingMessagesRequest>,
) -> Result<Response<GetPendingMessagesResponse>, Status> {
    let task_id = request.get_ref().task_id.clone();
    let grant = service.authorizer.authorize(&request, &task_id).await?;
    tracing::Span::current().record("user_id", grant.ctx.user_id.as_str());

    let req = request.into_inner();
    tracing::Span::current().record("task_id", req.task_id.as_str());

    let Some(messages) = service.handlers.as_ref().map(|h| &h.messages) else {
        return Ok(Response::new(GetPendingMessagesResponse {
            deliveries: vec![],
            user_auth_token: String::new(),
        }));
    };

    let task = if let Some(tasks) = service.handlers.as_ref().map(|h| &h.tasks) {
        #[expect(
            clippy::disallowed_methods,
            reason = "the pending-message gate has no user context"
        )]
        let sys = ScopeContext::system();
        // Fails the fetch rather than delivering without the Task: its runtime
        // mode would be lost, and a supervised turn would run with full access.
        tasks
            .find_by_id(&req.task_id, &sys)
            .await
            .map_err(|error| Status::internal(error.to_string()))?
    } else {
        None
    };

    // Gate: a Closed task never starts a turn — returning an empty list is a
    // no-op in the sandbox dispatcher, covering a pod still finishing its
    // termination grace period. Unknown status (None / DB error, collapsed
    // by `.ok().flatten()`) fails open: only a confirmed-Closed task is
    // gated, mirroring `send.rs`.
    if matches!(
        task.as_ref().map(|t| t.status),
        Some(moatless_types::task::TaskStatus::Closed)
    ) {
        debug!(task_id = %req.task_id, "get_pending_messages: task is Closed, returning no messages");
        return Ok(Response::new(GetPendingMessagesResponse {
            deliveries: vec![],
            user_auth_token: String::new(),
        }));
    }

    let task_agent_profile = task
        .as_ref()
        .map_or(AgentProfile::ClaudeCode, |t| t.agent_profile);
    let task_model = task.as_ref().and_then(|t| t.model.clone());
    let task_skills = task.as_ref().map_or_default(|t| t.skills.clone());

    let moatless_tasks::inbox::view::PendingView {
        messages: pending,
        contexts: contexts_by_message,
    } = messages
        .pending_deliverable(&req.task_id, req.hold_queued)
        .await
        .map_err(|e| {
            warn!(error = %e, task_id = %req.task_id, "Failed to fetch pending messages");
            Status::internal("Failed to fetch pending messages")
        })?;

    // The session `--resume <id>` names when the Trajectory has no head in
    // this harness.
    let latest_agent_session_id = messages
        .latest_agent_session_id(&req.task_id)
        .await
        .unwrap_or(None);

    let empty_side_chat = match (&latest_agent_session_id, service.handlers.as_ref()) {
        (None, Some(handlers)) => handlers
            .task_relations
            .find_parent(&req.task_id)
            .await
            .map_err(|error| Status::internal(format!("Could not resolve side chat: {error}")))?
            .is_some_and(|parent| parent.is_side_chat()),
        _ => false,
    };

    // Fork intent, while the Task is a fork (or rewound) and has recorded
    // nothing since its cut. Nothing is stamped when intent is *sent*: a first
    // turn that died before recording would consume the stamp and leave the
    // fork permanently unforked.
    let fork_cut = match service.handlers.as_ref() {
        Some(handlers) => match handlers.task_forks.pending(&req.task_id).await {
            Ok(row) => row.map(|row| row.source_event_id),
            Err(e) => {
                // A fork that loses its intent starts on a fresh session and
                // says so in its first answer; one that resumes the parent's
                // session id would write into the parent's transcript.
                warn!(error = %e, task_id = %req.task_id, "Failed to read the fork cut; first turn starts fresh");
                None
            }
        },
        None => None,
    };
    let fork = match (fork_cut, service.handlers.as_ref()) {
        (Some(cut), Some(handlers)) => handlers
            .trajectory
            .cut_anchors(cut)
            .await
            .map_err(|e| trajectory_unavailable(&e, &cut.to_string()))?
            .map(|anchors| sandbox_proto::ForkSession {
                source_message_uuid: anchors.claude_message_id(),
                source_session_id: anchors.harness_session_id,
                source_agent_turn_id: anchors.harness_turn_id,
            }),
        _ => None,
    };

    // Gated on a messages-named session: a Task rewound to turn 0 keeps its
    // Trajectory but continues nothing.
    let switch = match (&fork, &latest_agent_session_id, service.handlers.as_ref()) {
        (Some(_), _, Some(handlers)) => {
            fork_switch(&handlers.trajectory, fork_cut, task_agent_profile).await?
        }
        (None, Some(_), Some(handlers)) => {
            harness_switch(&handlers.trajectory, &req.task_id, task_agent_profile).await?
        }
        _ => HarnessSwitch::None,
    };
    let task_resume_session_id = match &switch {
        HarnessSwitch::Resume(head) => Some(head.clone()),
        _ => latest_agent_session_id,
    };

    // Keep the explicit id of a harness that `resumes_a_stopped_session`
    // deliberately: a replacement sandbox cannot recover the conversation
    // through Claude's implicit `--continue` fallback.
    let (cut_off, preserved_session) = match service.ingress.as_ref().map(|i| &i.task_turns) {
        Some(turns) => match turns.latest_closed_turn(&req.task_id).await {
            Ok(Some(turn)) => {
                let preserved = turn.resume_session_id.is_some()
                    && turn.resume_session_id == task_resume_session_id;
                let cut_off = turn.status.cut_off_session()
                    && !(turn.status == TurnStatus::Stopped
                        && task_agent_profile.harness().resumes_a_stopped_session())
                    && !preserved;
                (cut_off, preserved)
            }
            Ok(None) => (false, false),
            Err(e) => {
                warn!(error = %e, task_id = %req.task_id, "Failed to read last closed turn; assuming resumable");
                (false, false)
            }
        },
        None => (false, false),
    };

    // `will_not_resume` is the explicit refusal. An error row is the implicit
    // one unless the terminal rejection explicitly retained this session.
    let task_resume_session_id = if task_resume_session_id.is_none() {
        None
    } else if cut_off {
        debug!(
            task_id = %req.task_id,
            "Last closed turn was stopped or errored, clearing resume_session_id"
        );
        None
    } else {
        match messages.get_last_result(&req.task_id).await {
            Ok(Some(last_result)) if last_result.will_not_resume == Some(true) => {
                debug!(
                    task_id = %req.task_id,
                    "Last result has will_not_resume=true, clearing resume_session_id"
                );
                None
            }
            Ok(Some(last_result))
                if !preserved_session
                    && last_result.message_type
                        == moatless_tasks::message::models::MessageType::Error =>
            {
                debug!(
                    task_id = %req.task_id,
                    "Last result is an error, clearing resume_session_id to start fresh"
                );
                None
            }
            _ => task_resume_session_id,
        }
    };

    let login_cache = match service.handlers.as_ref() {
        Some(handlers) => writer_logins(&pending, handlers.provider_link.as_ref()).await,
        None => std::collections::HashMap::new(),
    };

    // Only a resumed delivery carries the note, and the builder decides that.
    let preload_memories = match (service.handlers.as_ref(), task.as_ref()) {
        (Some(handlers), Some(task)) if !task.memory_preload.is_empty() => {
            Some((handlers.memories.as_ref(), task))
        }
        _ => None,
    };
    let memory_read = match preload_memories {
        Some((memories, task)) => moatless_tasks::memory::preload::preload_changes(
            memories,
            task,
            task_resume_session_id.is_some(),
            &grant.ctx,
        )
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, task_id = %req.task_id, "Failed to read memory changes; no note, seen time kept");
            moatless_tasks::memory::preload::MemoryRead::default()
        }),
        None => moatless_tasks::memory::preload::MemoryRead::default(),
    };

    // The agent's view of a queued item is rebuilt here, not read back: the
    // item stores what the person wrote, and everything around it — preview
    // URL, selected element, sending Task, attached files — is its own field.
    let builder = moatless_tasks::message::enricher::AgentPromptBuilder::new(
        service.handlers.as_ref().map(|h| h.files.as_ref()),
        Some(service.backend_config.as_ref()),
        task_agent_profile,
        task_model,
        task_resume_session_id,
        task_skills,
        &login_cache,
    )
    .with_memory_note(memory_read.note)
    .with_sender_trust(sender_trust(
        service.backend_config.trust_linked_senders,
        &grant.ctx.clearance,
    ));
    let deliveries = builder
        .build_pending_deliveries(&pending, &contexts_by_message)
        .await;
    // An idle agent's fetch is the turn start: stamped here, a running turn
    // never changes identity under the agent.
    let mut user_auth_token = String::new();
    let driver = deliveries
        .first()
        .and_then(|delivery| turn_driver(&pending, &delivery.message_uuids));
    if !req.hold_queued
        && !deliveries.is_empty()
        && let Some(handlers) = service.handlers.as_ref()
    {
        let drivers = handlers.drivers.as_ref();
        let handed = match driver {
            Some(driver) => drive_turn(drivers, &req.task_id, driver).await?,
            None if task.as_ref().is_some_and(|task| task.loop_id.is_some()) => {
                release_turn(drivers, &req.task_id).await?
            }
            None => None,
        };
        if let Some(token) = handed {
            user_auth_token = token;
        }
    }
    if let (Some((memories, _)), Some(delivery)) = (preload_memories, deliveries.first()) {
        let staged = memory_read.read_at.filter(|_| delivery.memory_current);
        moatless_tasks::memory::preload::stage_seen(memories, &req.task_id, staged).await;
    }
    let max_budget_usd = remaining_budget_usd(service, &req.task_id).await;
    let runtime_mode = task.as_ref().and_then(chosen_runtime_mode);
    let prompt_suggestions = suggests_prompts(service, driver).await;
    let background_compaction = compacts_in_background(service, driver, task.as_ref()).await;
    let deliveries = deliveries
        .into_iter()
        .map(|delivery| sandbox_proto::PendingAgentDelivery {
            message_uuids: delivery.message_uuids,
            prompt_text: delivery.prompt_text,
            file_ids: delivery.file_ids,
            model: delivery.model,
            agent_profile: delivery.agent_profile,
            agent_mode: delivery.agent_mode,
            effort: delivery.effort,
            skills: delivery.skills,
            // A fork resumes nothing by id — leaving `resume_session_id` set
            // would make a pod that doesn't know `fork` resume the parent's
            // session, writing two Tasks into one transcript. A switch also
            // starts no CLI session by id: its session is written out from
            // the Trajectory, rendered into this harness.
            resume_session_id: if fork.is_some() || matches!(switch, HarnessSwitch::Switch) {
                None
            } else {
                delivery.resume_session_id.clone()
            },
            resume: delivery.resume,
            start_fresh: delivery.start_fresh
                || empty_side_chat
                || fork.is_some()
                || matches!(switch, HarnessSwitch::Switch),
            fork: fork.clone(),
            switch_harness: matches!(switch, HarnessSwitch::Switch),
            prompt_response: delivery.prompt_response.map(|response| {
                sandbox_proto::PromptResponse {
                    tool_use_id: response.tool_use_id,
                    tool_name: response.tool_name,
                    answers: response.answers.into_iter().collect(),
                    approved: response.approved,
                    feedback: response.feedback,
                }
            }),
            max_budget_usd,
            runtime_mode: runtime_mode.clone(),
            prompt_suggestions,
            background_compaction,
            deferred_count: u32::try_from(delivery.deferred_count).unwrap_or(u32::MAX),
        })
        .collect();

    Ok(Response::new(GetPendingMessagesResponse {
        deliveries,
        user_auth_token,
    }))
}

/// The runtime mode a turn of `task` runs in, when someone chose one: with
/// none the pod keeps its configured permission mode.
pub(super) fn chosen_runtime_mode(task: &moatless_types::task::Task) -> Option<String> {
    let stored = task.agent_properties.runtime_mode?;
    Some(task.agent_profile.runtime_mode(Some(stored)).to_string())
}

/// How a Task's next turn continues against its Trajectory's head.
enum HarnessSwitch {
    /// No head, or the head's own session resumes as the messages name it.
    None,
    /// The head is in the profile's harness: its session resumes by this id,
    /// which the messages name wrongly when a switch session was never used.
    Resume(String),
    /// The head, or a fork's cut, is in the other harness: the sandbox opens
    /// a switch (or fork) session rendered into this one, or fails the turn.
    Switch,
}

/// How the Task's next turn continues. A failed read fails the whole
/// `GetPendingMessages`, which the pod retries: resuming by the Messages instead
/// could hand the new harness the old harness's session id.
async fn harness_switch(
    trajectories: &moatless_tasks::trajectory::operations::Trajectories,
    task_id: &str,
    agent_profile: AgentProfile,
) -> Result<HarnessSwitch, Status> {
    let harness = agent_profile.harness();
    let Some(head) = trajectories
        .head(task_id)
        .await
        .map_err(|e| trajectory_unavailable(&e, task_id))?
    else {
        return Ok(HarnessSwitch::None);
    };
    Ok(if head.harness == harness.as_str() {
        HarnessSwitch::Resume(head.harness_session_id)
    } else {
        HarnessSwitch::Switch
    })
}

/// `Switch` when a fork's (or rewind's) cut is in the other harness's session,
/// so the pod fails the turn rather than start without the fork's history.
async fn fork_switch(
    trajectories: &moatless_tasks::trajectory::operations::Trajectories,
    cut: Option<uuid::Uuid>,
    agent_profile: AgentProfile,
) -> Result<HarnessSwitch, Status> {
    let Some(cut) = cut else {
        return Ok(HarnessSwitch::None);
    };
    let harness = agent_profile.harness();
    let cut_harness = trajectories
        .event_harness(cut)
        .await
        .map_err(|e| trajectory_unavailable(&e, &cut.to_string()))?;
    Ok(match cut_harness {
        Some(other) if other != harness.as_str() => HarnessSwitch::Switch,
        _ => HarnessSwitch::None,
    })
}

fn trajectory_unavailable(e: &sqlx::Error, subject: &str) -> Status {
    warn!(error = %e, subject, "Failed to read the trajectory; the pod retries");
    Status::unavailable("Failed to read the trajectory")
}

/// Acknowledge that pending messages have been delivered to an agent session.
pub(super) async fn acknowledge_messages(
    service: &BackendSandboxServiceImpl,
    request: Request<AcknowledgeMessagesRequest>,
) -> Result<Response<AcknowledgeMessagesResponse>, Status> {
    let task_id = request.get_ref().task_id.clone();
    service.authorizer.authorize(&request, &task_id).await?;

    let req = request.into_inner();

    let Some(messages) = service.handlers.as_ref().map(|h| &h.messages) else {
        return Ok(Response::new(AcknowledgeMessagesResponse {}));
    };

    // The acknowledging run decides the turn: whichever of the ack and the
    // run's `taskTurn.active` reaches the backend first allocates it, the
    // other joins. Messages injected into a run in flight ack with that
    // run's id and so share its turn.
    let Some(turn_number) = service
        .resolve_turn_for_event(&req.task_id, &req.run_id)
        .await
    else {
        warn!(
            task_id = %req.task_id,
            run_id = %req.run_id,
            "Cannot acknowledge messages without a resolvable turn"
        );
        return Err(Status::internal("Failed to resolve turn for run"));
    };

    match messages
        .acknowledge_messages(
            &req.task_id,
            &req.message_uuids,
            &moatless_tasks::inbox::RunStamp {
                run_id: (!req.run_id.is_empty()).then(|| req.run_id.clone()),
                session_id: req.session_id.clone(),
                turn_number,
            },
        )
        .await
    {
        Ok(count) => {
            if count > 0
                && let Some(handlers) = service.handlers.as_ref()
            {
                moatless_tasks::memory::preload::commit_seen(&handlers.memories, &req.task_id)
                    .await;
            }
            info!(
                task_id = %req.task_id,
                session_id = %req.session_id,
                run_id = %req.run_id,
                turn_number,
                requested = req.message_uuids.len(),
                acknowledged = count,
                "Messages acknowledged"
            );
            for uuid in &req.message_uuids {
                moatless_tasks::message::hooks::emit_message_upsert_from_daos(
                    service.events.as_ref(),
                    messages,
                    service.handlers.as_ref().map(|h| &h.files),
                    &req.task_id,
                    uuid,
                )
                .await;
            }
        }
        Err(e) => {
            warn!(
                task_id = %req.task_id,
                error = %e,
                "Failed to acknowledge messages"
            );
            return Err(Status::internal("Failed to acknowledge messages"));
        }
    }

    let answered_prompt = (!req.answered_prompt_tool_use_id.is_empty())
        .then(|| req.message_uuids.first())
        .flatten();
    if let Some(carrier) = answered_prompt {
        moatless_tasks::message::send::settle_answered_prompt(
            messages.as_ref(),
            &req.task_id,
            &req.answered_prompt_tool_use_id,
            carrier,
        )
        .await;
    }

    Ok(Response::new(AcknowledgeMessagesResponse {}))
}

/// Queue a user message the sandbox wrote for its own Task.
///
/// The row makes the turn visible to `find_interrupted_turn`; waking the agent
/// handle alone leaves none. Its inbox `origin` is `sandbox`, which no
/// conversation shows.
pub(super) async fn enqueue_sandbox_message(
    service: &BackendSandboxServiceImpl,
    request: Request<EnqueueSandboxMessageRequest>,
) -> Result<Response<EnqueueSandboxMessageResponse>, Status> {
    let task_id = request.get_ref().task_id.clone();
    service.authorizer.authorize(&request, &task_id).await?;
    let req = request.into_inner();

    if req.text.trim().is_empty() {
        return Err(Status::invalid_argument("text is required"));
    }

    let (messages, tasks) = service
        .handlers
        .as_ref()
        .map(|h| (h.messages.clone(), h.tasks.clone()))
        .ok_or_else(|| Status::failed_precondition("Database not configured"))?;

    let queued = moatless_tasks::message::send::enqueue_sandbox_message(
        messages.as_ref(),
        tasks.as_ref(),
        &task_id,
        &req.text,
        (!req.idempotency_key.is_empty()).then_some(req.idempotency_key.as_str()),
    )
    .await
    .map_err(|error| {
        warn!(task_id, %error, "failed to enqueue sandbox message");
        Status::internal("Failed to enqueue sandbox message")
    })?;

    Ok(Response::new(EnqueueSandboxMessageResponse {
        message_uuid: queued.unwrap_or_default(),
    }))
}

/// Build and return the assembled append-system-prompt for a task.
///
/// The sandbox fetches it when a session starts and keeps it for the session's
/// later turns, so a resumed turn learns of memory changes from
/// [`preload_changes`](moatless_tasks::memory::preload::preload_changes)
/// instead.
pub(super) async fn get_system_prompt(
    service: &BackendSandboxServiceImpl,
    request: Request<GetSystemPromptRequest>,
) -> Result<Response<GetSystemPromptResponse>, Status> {
    // The assembled prompt embeds task and repo details, so it is owner-only.
    let task_id = request.get_ref().task_id.clone();
    let grant = service.authorizer.authorize(&request, &task_id).await?;
    let req = request.into_inner();

    let task = match service.handlers.as_ref().map(|h| &h.tasks) {
        Some(tasks) => {
            let read = || async {
                tasks
                    .find_by_id(&req.task_id, &grant.ctx)
                    .await
                    .ok()
                    .flatten()
            };
            match read().await {
                Some(task) => Some(
                    title::await_title(service.backend_config.completion.is_some(), task, read)
                        .await,
                ),
                None => None,
            }
        }
        None => None,
    };
    let network_secrets = super::credentials::task_network_secrets(service, &req.task_id).await;

    let system_prompt = prompt::build_for_task(
        &req.task_id,
        task.as_ref(),
        service.handlers.as_ref().map(|h| &h.workspace_resolver),
        service.handlers.as_ref().map(|h| prompt::ParentSources {
            relations: h.task_relations.as_ref(),
        }),
        service.handlers.as_ref().map(|h| h.user_logins.as_ref()),
        Some(&service.backend_config),
        service
            .handlers
            .as_ref()
            .map(|h| (h.memories.as_ref(), &grant.ctx)),
        &network_secrets,
    )
    .await;

    Ok(Response::new(GetSystemPromptResponse { system_prompt }))
}

/// Whose adapter messages a Task with `clearance` reads unwrapped: a writer
/// linked to a login its policies' `trustedSenders` all list, or, when none
/// sets it on a Trusted Task, any linked writer. A Sealed Task's unset is none.
fn sender_trust(
    trust_linked_senders: bool,
    clearance: &moatless_types::access_control::Clearance,
) -> moatless_tasks::message::enricher::SenderTrust {
    use moatless_tasks::message::enricher::SenderTrust;
    if !trust_linked_senders {
        return SenderTrust::Nobody;
    }
    match clearance.trusted_senders() {
        Some(logins) => SenderTrust::Logins(logins.to_vec()),
        None if clearance.reads_external_as_data() => SenderTrust::Nobody,
        None => SenderTrust::Linked,
    }
}

/// The logins `<from>` names, keyed by [`moatless_tasks::message::enricher::sender_key`]
/// over the writer's own Adapter id: the only field that names the writer
/// rather than the trigger owner.
async fn writer_logins(
    pending: &[moatless_tasks::message::models::TaskMessage],
    links: &dyn moatless_ports::identity::ProviderIdentityLink,
) -> std::collections::HashMap<String, String> {
    let mut login_cache = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for row in pending {
        if row.external_event_id.is_none() {
            continue;
        }
        let (Some(adapter), Some(sender_id)) = (
            row.external_adapter.as_deref(),
            row.external_sender_id.as_deref(),
        ) else {
            continue;
        };
        let key = moatless_tasks::message::enricher::sender_key(adapter, sender_id);
        if !seen.insert(key.clone()) {
            continue;
        }
        // A pull request row's writer is linked under its host's
        // provider (`github`), not the `pull_request` adapter.
        let provider = row
            .external_subject_key
            .as_deref()
            .filter(|_| {
                moatless_types::adapter::AdapterKind::parse(adapter)
                    == Some(moatless_types::adapter::AdapterKind::PullRequest)
            })
            .and_then(moatless_types::pull_request_key::parse_pull_request_key)
            .map_or(adapter, |pr| pr.provider.as_str());
        match links.user_at(provider, sender_id).await {
            Ok(Some(user)) => {
                login_cache.insert(key, user.login);
            }
            // Not an error: an unmapped writer is named by their
            // Adapter handle instead, which stays true.
            Ok(None) => debug!(
                adapter,
                sender_id, "sender is not mapped, <from> names their handle"
            ),
            Err(e) => warn!(
                adapter, sender_id, error = %e,
                "sender lookup failed, <from> names their handle"
            ),
        }
    }
    login_cache
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn sandbox(
        isolation: moatless_types::access_control::Isolation,
        trusted: Option<&[&str]>,
    ) -> moatless_types::access_control::Clearance {
        moatless_types::access_control::Clearance::Sandbox(
            moatless_types::access_control::SandboxClearance {
                sandbox_id: "sb-1".to_string(),
                isolation,
                reach: None,
                feedback_handle: false,
                handles_all_feedback: false,
                enforced: false,
                trusted_senders: trusted
                    .map(|logins| logins.iter().map(|l| (*l).to_string()).collect()),
            },
        )
    }

    #[test]
    fn a_listed_policy_narrows_trust_and_only_a_trusted_tasks_unset_is_every_linked_writer() {
        use moatless_tasks::message::enricher::SenderTrust;
        use moatless_types::access_control::{Clearance, Isolation};
        let sealed = || Isolation::Sealed {
            profile: "prod-observability".to_string(),
        };
        let aorwall = SenderTrust::Logins(vec!["aorwall".to_string()]);

        assert_eq!(
            sender_trust(true, &sandbox(sealed(), Some(&["aorwall"]))),
            aorwall
        );
        assert_eq!(
            sender_trust(true, &sandbox(Isolation::Trusted, Some(&["aorwall"]))),
            aorwall,
            "a Trusted task whose policies list senders trusts only them"
        );
        assert_eq!(
            sender_trust(true, &sandbox(Isolation::Trusted, None)),
            SenderTrust::Linked
        );
        assert_eq!(
            sender_trust(true, &sandbox(sealed(), None)),
            SenderTrust::Nobody,
            "a Sealed task never trusts every linked writer"
        );
        assert_eq!(
            sender_trust(true, &sandbox(Isolation::Unknown, None)),
            SenderTrust::Logins(Vec::new())
        );
        assert_eq!(
            sender_trust(true, &Clearance::Unnarrowed),
            SenderTrust::Linked
        );
        assert_eq!(
            sender_trust(false, &sandbox(sealed(), Some(&["aorwall"]))),
            SenderTrust::Nobody
        );
    }

    /// Trajectories over a database that never answers.
    fn unreachable() -> std::sync::Arc<moatless_tasks::trajectory::operations::Trajectories> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgres://postgres@127.0.0.1:1/none")
            .expect("a lazy pool");
        moatless_tasks::compose::task_graph(pool).trajectory()
    }

    #[tokio::test]
    async fn a_failed_head_read_fails_the_delivery() {
        let refused = harness_switch(&unreachable(), "t", AgentProfile::Codex)
            .await
            .err()
            .expect("the pod retries rather than resume by the Messages");
        assert_eq!(refused.code(), tonic::Code::Unavailable);
    }

    #[tokio::test]
    async fn a_failed_fork_cut_read_fails_the_delivery() {
        let refused = fork_switch(
            &unreachable(),
            Some(uuid::Uuid::nil()),
            AgentProfile::ClaudeCode,
        )
        .await
        .err()
        .expect("the pod retries rather than fork without the history");
        assert_eq!(refused.code(), tonic::Code::Unavailable);
    }
    /// Links GitHub account `583231` to `aorwall`, and nothing else.
    struct OneGithubLink;

    #[async_trait::async_trait]
    impl moatless_ports::identity::ProviderIdentityLink for OneGithubLink {
        async fn user_at(
            &self,
            provider: &str,
            provider_user_id: &str,
        ) -> Result<Option<moatless_ports::identity::LinkedUser>, moatless_types::store::StoreError>
        {
            Ok(
                (provider == "github" && provider_user_id == "583231").then(|| {
                    moatless_ports::identity::LinkedUser {
                        id: uuid::Uuid::nil(),
                        login: "aorwall".to_string(),
                    }
                }),
            )
        }
    }

    fn pull_request_row(sender_id: &str) -> moatless_tasks::message::models::TaskMessage {
        let mut row = moatless_tasks::message::models::TaskMessage::new_user_message(
            "task-1".to_string(),
            "msg-1".to_string(),
            "Looks good".to_string(),
            "2026-08-01T00:00:00Z".to_string(),
        );
        row.external_event_id = Some("github:ic:126".to_string());
        row.external_adapter = Some("pull_request".to_string());
        row.external_subject_key = Some("github:github.com/soaplabs/repo#42".to_string());
        row.external_sender_id = Some(sender_id.to_string());
        row
    }

    /// A pull request comment's writer is linked under `github`, the
    /// subject's provider; without it every team comment arrives untrusted.
    #[tokio::test]
    async fn a_pull_request_writer_resolves_under_its_subjects_provider() {
        let logins = writer_logins(
            &[pull_request_row("583231"), pull_request_row("1")],
            &OneGithubLink,
        )
        .await;
        let key = moatless_tasks::message::enricher::sender_key("pull_request", "583231");
        assert_eq!(logins.len(), 1);
        assert_eq!(logins.get(&key).map(String::as_str), Some("aorwall"));
    }
}
