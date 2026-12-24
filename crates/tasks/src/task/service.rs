//! Creating a task, as a call rather than as a route.
//!
//! Everything a task creation *means* lives here: which repository it runs
//! against, whether the caller may use it, what scope it's owned under, and the
//! credential check that would otherwise surface later as a sandbox dying on
//! sign-in.
//!
//! [`TaskCreationService::create`](super::creation::TaskCreationService::create)
//! is the mechanics below this — short id, preflight, insert, provision, event.

use std::future::Future;
use std::sync::Arc;

use moatless_types::task::TaskSubType;

use super::creation::{FirstMessage, NewTaskRequest, TaskCreationOutcome, TaskCreationService};
use super::error::TaskError;
use super::models::{Task, TaskStatus};
use super::operations::TaskCommands;
use super::relations::CreatedByParent;
use super::schemas::{CreateTaskRequest, MessageContextInput};
use crate::agent::catalog;
use crate::credential_sync::CredentialSync;
use crate::message::send::MessageSendService;
use crate::task_turn::operations::TaskTurns;
use crate::turn_output::schema::check_ask;
use moatless_core::config::Config;
use moatless_core::events::EventPublisher;
use moatless_ports::identity::{SecretCatalog, UserResolver};
use moatless_ports::sandbox::{AgentStopOutcome, SandboxLifecycle};
use moatless_types::access_control::ensure_can_use_repository;
use moatless_types::access_control::{ScopeContext, ScopedResource};
use moatless_types::agent::{AgentMode, AgentProfile, AgentProperties};
use moatless_types::task::{CheckoutMode, Visibility};
use moatless_types::workspace::WorkspaceId;
use moatless_workspace_ports::{RepositoryReader, WorkspaceResolver};
use moatless_workspace_types::repository::RepositoryKind;

/// A Task to create, already parsed. Server-side callers build this directly;
/// only the HTTP handler goes through [`CreateTask::from_wire`].
pub struct CreateTask {
    pub workspace: WorkspaceTarget,
    /// An existing Sandbox to join, and the checkout it joins on.
    pub sandbox: Option<(String, CheckoutMode)>,
    pub agent_profile: AgentProfile,
    pub model: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub branch: Option<String>,
    pub message: Option<String>,
    pub agent_mode: Option<AgentMode>,
    pub effort: Option<String>,
    pub contexts: Vec<MessageContextInput>,
    pub file_ids: Vec<String>,
    pub parent_task_id: Option<String>,
    /// A user id or login; [`normalize`] resolves and authorizes it.
    pub run_as_user_id: Option<String>,
    pub headless: bool,
    pub skills: Vec<String>,
    /// The JSON Schema the first turn's result must fit; see
    /// [`crate::turn_output`].
    pub output_schema: Option<serde_json::Value>,
    pub agent_properties: AgentProperties,
}

/// The Workspace a new Task runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTarget {
    Id(WorkspaceId),
    /// The Workspace of this Task, read under the caller's scope.
    ParentOf(String),
}

impl CreateTask {
    /// Parse the HTTP create request. A missing or unknown profile, no
    /// Workspace and no parent, or a `checkoutMode` with no `sandboxId` is a
    /// bad request.
    pub fn from_wire(req: CreateTaskRequest) -> Result<Self, TaskError> {
        let agent_profile = parse_agent_profile(req.agent_profile.as_deref())?;
        let workspace = match req
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|w| !w.is_empty())
        {
            Some(workspace_id) => WorkspaceTarget::Id(WorkspaceId::new(workspace_id)),
            None => match &req.parent_task_id {
                Some(parent) => WorkspaceTarget::ParentOf(parent.clone()),
                None => return Err(TaskError::BadRequest("workspaceId is required".to_string())),
            },
        };
        let sandbox = match (req.sandbox_id, req.checkout_mode) {
            (Some(sandbox_id), mode) => Some((sandbox_id, mode.unwrap_or(CheckoutMode::Shared))),
            (None, Some(_)) => {
                return Err(TaskError::BadRequest(
                    "checkout_mode requires sandbox_id".to_string(),
                ));
            }
            (None, None) => None,
        };
        Ok(Self {
            workspace,
            sandbox,
            agent_profile,
            model: req.model,
            name: req.name,
            description: req.description,
            branch: req.branch,
            message: req.message,
            agent_mode: req.agent_mode,
            effort: req.effort,
            contexts: req.contexts,
            file_ids: req.file_ids,
            parent_task_id: req.parent_task_id,
            run_as_user_id: req.run_as_user_id,
            headless: req.headless.unwrap_or(false),
            skills: req.skills,
            output_schema: req.output_schema,
            agent_properties: req.agent_properties,
        })
    }
}

/// A Task to create plus the things only an internal caller supplies.
pub struct CreateTaskIntent {
    pub request: CreateTask,
    /// The task's id when the caller owns it — see [`NewTaskRequest::task_id`].
    pub task_id: Option<String>,
    /// Whether to start a sandbox as part of creation.
    pub provision: bool,
    /// The first message's uuid when the caller owns it — see
    /// [`crate::message::send::MessageSendService::send_message_flow`].
    pub first_message_uuid: Option<String>,
    /// The Sandbox the caller's verified token names, `None` for a person;
    /// see [`access_parent`].
    pub caller_sandbox: Option<String>,
    /// The Task whose access this one meets when the request names no parent:
    /// a fork's source.
    pub access_parent: Option<String>,
}

impl CreateTaskIntent {
    /// The ordinary case: the server picks every id and starts a sandbox.
    pub fn new(request: CreateTask) -> Self {
        Self {
            request,
            task_id: None,
            provision: true,
            first_message_uuid: None,
            caller_sandbox: None,
            access_parent: None,
        }
    }
}

/// Create a task from an already-[`normalize`]d request. [`normalize`] resolves
/// repository, access and scope; this runs creation and delivers the first
/// message via `build_event_payload`.
pub async fn create_task<EvFut>(
    task_creation: &TaskCreationService,
    message_send: Arc<MessageSendService>,
    new_task: NewTaskRequest,
    build_event_payload: impl FnOnce(Task) -> EvFut + Send,
) -> Result<TaskCreationOutcome, TaskError>
where
    EvFut: Future<Output = serde_json::Value> + Send,
{
    let outcome = task_creation
        .create(
            new_task,
            build_event_payload,
            move |task_id, fm| async move {
                message_send
                    .send_message_flow(
                        &task_id,
                        &fm.text,
                        fm.model.as_deref(),
                        fm.agent_mode.as_ref(),
                        fm.effort.as_deref(),
                        &fm.file_ids,
                        &fm.contexts,
                        true,
                        moatless_types::task::ExternalOrigin {
                            source_task_id: fm.source_task_id.as_deref(),
                            ..moatless_types::task::ExternalOrigin::none()
                        },
                        false,
                        fm.sent_by.as_deref(),
                        &fm.skills,
                        fm.message_uuid,
                        false,
                        None,
                        None,
                        fm.output_schema,
                    )
                    .await
                    .map(|_| ())
            },
        )
        .await?;

    Ok(outcome)
}

/// Stop whatever a task's agent is doing.
///
/// The event published after it dedupes against the sandbox's own
/// `agent.stopped`. A sandbox other active members share stays up, since
/// stopping it would kill their turns.
/// `stopped_by` is the Task whose agent asked, `None` for a person.
pub async fn stop_task(
    tasks: &TaskCommands,
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
    stopped_by: Option<&str>,
) -> Result<(), TaskError> {
    let task = require_write(tasks, scope_ctx, task_id).await?;
    turns.mark_stopped_by(task_id, stopped_by).await;

    let others = other_sandbox_members(tasks, &task, task_id).await?;
    if !others.is_empty() {
        tracing::info!(task_id = %task_id, shared_with = ?others, "Shared sandbox left running");
        stop_agent_of(turns, sandbox, events, task_id).await?;
        return Ok(());
    }

    sandbox
        .stop(task_id, crate::task::models::SandboxStopReason::User)
        .await?;

    publish_user_stop(events, task_id).await;

    tracing::info!(task_id = %task_id, "Sandbox stop requested");
    Ok(())
}

/// Stop the agent mid-turn, leaving the sandbox and its Scripts running.
///
/// An agent that does not confirm keeps its Turn open, stamped by
/// [`TaskTurns::mark_stop_unresponsive`]: it is still working, and the stamp
/// is what offers [`force_stop_agent`].
pub async fn stop_agent(
    tasks: &TaskCommands,
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
) -> Result<AgentStopOutcome, TaskError> {
    require_write(tasks, scope_ctx, task_id).await?;
    stop_agent_of(turns, sandbox, events, task_id).await
}

/// [`stop_agent`] once the caller holds write access.
async fn stop_agent_of(
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    task_id: &str,
) -> Result<AgentStopOutcome, TaskError> {
    let outcome = sandbox
        .stop_agent(task_id, crate::task::models::SandboxStopReason::User)
        .await;
    match outcome {
        AgentStopOutcome::Stopped => {
            publish_user_stop(events, task_id).await;
            tracing::info!(task_id = %task_id, "Agent stop requested");
        }
        AgentStopOutcome::Unresponsive => {
            turns
                .mark_stop_unresponsive(task_id, chrono::Utc::now())
                .await?;
            tracing::warn!(task_id = %task_id, "Agent did not confirm its stop");
        }
    }
    Ok(outcome)
}

/// What [`force_stop_agent`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum ForceStop {
    /// The Sandbox was stopped, which ends every process the agent started.
    Released,
    /// The Sandbox also holds these other open Tasks, so only this Task's Turn
    /// was closed and the Sandbox was left running.
    Shared(Vec<String>),
    /// A Turn newer than the one asked about has started; nothing was stopped.
    Superseded,
}

/// End an agent that ignored [`stop_agent`] by stopping its Sandbox.
///
/// Its Turn then closes as a stop. The Task stays open with its Sandbox
/// `Stopped`, so the next Message starts it again; queued Messages stay pending
/// for that turn.
///
/// `turn_number` is the Turn the person saw ignore Stop, if they named one.
pub async fn force_stop_agent(
    tasks: &TaskCommands,
    turns: &TaskTurns,
    sandbox: &dyn SandboxLifecycle,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
    turn_number: Option<i32>,
) -> Result<ForceStop, TaskError> {
    let task = require_write(tasks, scope_ctx, task_id).await?;
    if let Some(asked) = turn_number
        && turns
            .latest_turn_number(task_id)
            .await?
            .is_some_and(|latest| latest > asked)
    {
        return Ok(ForceStop::Superseded);
    }

    let others = other_sandbox_members(tasks, &task, task_id).await?;
    if !others.is_empty() {
        publish_user_stop(events, task_id).await;
        tracing::warn!(task_id = %task_id, shared_with = ?others, "Force stop closed the turn of a shared sandbox");
        return Ok(ForceStop::Shared(others));
    }

    sandbox
        .stop(task_id, crate::task::models::SandboxStopReason::User)
        .await?;
    publish_user_stop(events, task_id).await;
    tracing::warn!(task_id = %task_id, "Agent force stopped by stopping its sandbox");
    Ok(ForceStop::Released)
}

/// Whether other Tasks share this one's Sandbox, so stopping it would stop
/// their work too. A Task the viewer cannot read is [`TaskError::NotFound`].
pub async fn shares_sandbox(
    tasks: &TaskCommands,
    scope_ctx: &ScopeContext,
    task_id: &str,
) -> Result<bool, TaskError> {
    let task = tasks
        .find_by_id(task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(task_id.to_string()))?;
    Ok(!other_sandbox_members(tasks, &task, task_id)
        .await?
        .is_empty())
}

/// The active members of `task`'s sandbox other than `task_id` itself.
async fn other_sandbox_members(
    tasks: &TaskCommands,
    task: &Task,
    task_id: &str,
) -> Result<Vec<String>, TaskError> {
    let sandbox_id = task.sandbox_id().to_string();
    Ok(tasks
        .list_sandbox_members(&[sandbox_id])
        .await?
        .into_iter()
        .map(|(member, _)| member)
        .filter(|member| member != task_id)
        .collect())
}

/// Existence hiding: a task the caller may not write is reported the same way
/// as one that is not there.
async fn require_write(
    tasks: &TaskCommands,
    scope_ctx: &ScopeContext,
    task_id: &str,
) -> Result<Task, TaskError> {
    let task = tasks
        .find_by_id(task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(task_id.to_string()))?;
    if !scope_ctx.can_write(
        &ScopedResource::task(task.owner_user_id.as_deref().or(task.created_by.as_deref())),
        Some(task.visibility),
    ) {
        return Err(TaskError::NotFound(task_id.to_string()));
    }
    Ok(task)
}

pub(crate) async fn publish_user_stop(events: Option<&dyn EventPublisher>, task_id: &str) {
    if let Some(events) = events {
        events
            .publish_agent_event(
                task_id,
                moatless_types::agent::AgentSubType::Stopped,
                None,
                serde_json::json!({
                    "source": crate::task::models::SandboxStopReason::User.as_str()
                }),
            )
            .await;
    }
}

/// What [`normalize`] resolves a create request against. Grouped because every
/// caller supplies all six together and none varies independently of the rest.
pub struct CreateTaskPorts<'a> {
    pub workspaces: &'a dyn WorkspaceResolver,
    pub repositories: &'a dyn RepositoryReader,
    pub tasks: &'a TaskCommands,
    pub users: &'a dyn UserResolver,
    pub credential_sync: &'a CredentialSync,
    pub secrets: &'a dyn SecretCatalog,
    pub config: &'a Config,
}

/// The repository a Task in this Workspace runs against, whatever repository
/// the caller also named: the Workspace's primary placement. `None` when the
/// Workspace places none, and the Task then runs with no repository.
pub(crate) async fn primary_repository_id(
    workspaces: &dyn WorkspaceResolver,
    workspace_id: &WorkspaceId,
) -> Result<Option<String>, moatless_types::store::StoreError> {
    Ok(workspaces
        .placements(workspace_id)
        .await?
        .into_iter()
        .next()
        .map(|placement| placement.repository_id))
}

/// Refuses a Codex task `user_id` holds neither a Codex key secret, such as
/// the hub's `OPENAI_API_KEY`, nor a usable Codex connection for.
///
/// Without this, a missing connection or permanent refresh failure surfaces
/// minutes later as a sandbox that dies on sign-in. A transient refresh error
/// (upstream outage) does not refuse: the sandbox retries with the stored blob.
async fn refuse_codex_without_credential(
    secrets: &dyn SecretCatalog,
    credential_sync: &CredentialSync,
    scope_ctx: &ScopeContext,
    user_id: &str,
) -> Result<(), TaskError> {
    let entry = catalog::entry(AgentProfile::Codex);
    if crate::agent::service::holds_a_key(secrets, scope_ctx, entry).await {
        return Ok(());
    }
    if let Err(moatless_identity::credentials::CredentialError::NotFound(reason)) =
        credential_sync.ensure_fresh_codex_for(user_id).await
    {
        tracing::info!(
            user_id = %user_id,
            reason = %reason,
            "Rejecting codex task creation: no usable Codex credential"
        );
        return Err(TaskError::BadRequest(
            "Your Codex connection is missing or has expired. Reconnect Codex in Settings before creating a Codex task.".to_string(),
        ));
    }
    Ok(())
}

/// The Task whose stored access a new Task meets. A person's parent is the
/// one `requested` names. A sandbox caller's is its own Task, whatever it
/// names: the Task its Sandbox was created for, or one `requested` names on
/// that Sandbox. Any other is refused, rather than let a sandbox create a
/// Task as wide as one it does not run as.
async fn access_parent(
    tasks: &TaskCommands,
    caller_sandbox: Option<&str>,
    requested: Option<&str>,
) -> Result<Option<String>, TaskError> {
    match caller_sandbox {
        Some(sandbox) => sandbox_task(tasks, sandbox, requested).await.map(Some),
        None => Ok(requested.map(str::to_string)),
    }
}

/// The Task a sandbox caller runs as: the one its Sandbox was created for, or
/// `requested` when that is on the same Sandbox. Any other is refused.
pub(super) async fn sandbox_task(
    tasks: &TaskCommands,
    sandbox: &str,
    requested: Option<&str>,
) -> Result<String, TaskError> {
    let Some(requested) = requested.filter(|r| *r != sandbox) else {
        return Ok(sandbox.to_string());
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "compares the named Task's Sandbox to the caller's; nothing is returned"
    )]
    let system = ScopeContext::system();
    let on_sandbox = tasks
        .find_by_id(requested, &system)
        .await?
        .and_then(|task| task.sandbox_id);
    if on_sandbox.as_deref() == Some(sandbox) {
        Ok(requested.to_string())
    } else {
        Err(TaskError::Forbidden(format!(
            "a sandbox may act only as a Task on its own Sandbox, not {requested}"
        )))
    }
}

/// Whether the caller may join the Sandbox `sandbox_id` with a Task on
/// `workspace_id`: the Workspace of the Task that founded the Sandbox, whose
/// id the Sandbox carries. A sandbox caller joins its own Sandbox alone, which
/// its verified token names. A person must write the founding Task; one they
/// may not write is reported as one that is not there.
async fn joined_sandbox(
    tasks: &TaskCommands,
    workspaces: &dyn WorkspaceResolver,
    scope_ctx: &ScopeContext,
    caller_sandbox: Option<&str>,
    sandbox_id: &str,
    workspace_id: &WorkspaceId,
) -> Result<(), TaskError> {
    let not_found = || TaskError::NotFound(format!("sandbox {sandbox_id}"));
    let founder = match caller_sandbox {
        Some(own) if own != sandbox_id => {
            return Err(TaskError::Forbidden(format!(
                "a sandbox may join only its own Sandbox, not {sandbox_id}"
            )));
        }
        Some(_) => {
            #[expect(
                clippy::disallowed_methods,
                reason = "compares the Workspace of the caller's own Sandbox; nothing is returned"
            )]
            let system = ScopeContext::system();
            tasks.find_by_id(sandbox_id, &system).await?
        }
        None => tasks
            .find_by_id(sandbox_id, scope_ctx)
            .await?
            .filter(|task| scope_ctx.can_write(&task.scoped_resource(), Some(task.visibility))),
    }
    .ok_or_else(not_found)?;
    let same = match founder.workspace_id.map(WorkspaceId::new) {
        Some(founded_on) => {
            founded_on == *workspace_id
                || current_id(workspaces, founded_on).await?
                    == current_id(workspaces, workspace_id.clone()).await?
        }
        None => false,
    };
    if !same {
        return Err(TaskError::BadRequest(format!(
            "sandbox {sandbox_id} runs another Workspace than {workspace_id}"
        )));
    }
    Ok(())
}

/// The id of the Workspace `id` resolves to: another one when a declared entry
/// replaced the default Workspace `id` names, `id` itself when none resolves.
async fn current_id(
    workspaces: &dyn WorkspaceResolver,
    id: WorkspaceId,
) -> Result<WorkspaceId, TaskError> {
    Ok(workspaces
        .resolve(&id)
        .await?
        .map_or(id, |workspace| workspace.id))
}

/// The `created_by` edge a create request records: the parent it names, else
/// for a sandbox caller its access parent: its Sandbox's founding Task (a
/// joined Member's raw create lands there too: the token names no other), or
/// the Task it forks. A sandbox's task with no edge would start a fresh tree,
/// past `delegate.depth` and `delegate.children`.
fn created_by(
    named: Option<&str>,
    sandbox_creates: bool,
    access_parent: Option<&str>,
) -> Option<CreatedByParent> {
    let (parent, via) = match (named, access_parent) {
        (Some(named), _) => (named, "create_task_request"),
        (None, Some(own)) if sandbox_creates => (own, "sandbox_caller"),
        _ => return None,
    };
    Some(CreatedByParent {
        parent_task_id: parent.to_string(),
        context: serde_json::json!({ "via": via }),
    })
}

/// A new Task's visibility: its parent's, else private. Publishing a Task
/// publishes its existing subtasks too (`publish_children`), since a visitor
/// driving the parent's Sandbox must read every Member it serves.
fn subtask_visibility(parent: Option<&Task>) -> Visibility {
    parent.map_or(Visibility::Private, |parent| parent.visibility)
}

/// Turn a create request into the normalised form the creation service takes.
/// Repository, access and scope resolution lives here, apart from
/// [`create_task`]; a caller needing only that stops here.
pub async fn normalize(
    ports: CreateTaskPorts<'_>,
    scope_ctx: &ScopeContext,
    user_id: &str,
    intent: CreateTaskIntent,
) -> Result<NewTaskRequest, TaskError> {
    let CreateTaskPorts {
        workspaces,
        repositories,
        tasks,
        users,
        credential_sync,
        secrets,
        config,
    } = ports;
    let CreateTaskIntent {
        request: req,
        task_id,
        provision,
        first_message_uuid,
        caller_sandbox,
        access_parent: named_access_parent,
    } = intent;
    let agent_profile = req.agent_profile;
    catalog::validate_agent_model(agent_profile, req.model.as_deref())
        .map_err(TaskError::BadRequest)?;
    if let Some(schema) = &req.output_schema {
        if req.message.is_none() && req.skills.is_empty() {
            return Err(TaskError::BadRequest(
                "outputSchema needs a message: the first turn is the one asked".to_string(),
            ));
        }
        check_ask(schema, req.message.as_deref().unwrap_or_default())
            .map_err(|e| TaskError::BadRequest(e.to_string()))?;
    }

    let access_parent = access_parent(
        tasks,
        caller_sandbox.as_deref(),
        req.parent_task_id
            .as_deref()
            .or(named_access_parent.as_deref()),
    )
    .await?
    // A Member meets the Task that founded the Sandbox it joins, whose id
    // the Sandbox carries, rather than run wider than the Sandbox does.
    .or_else(|| {
        req.sandbox
            .as_ref()
            .map(|(sandbox_id, _)| sandbox_id.clone())
    });
    let workspace_id = resolve_workspace_id(tasks, scope_ctx, &req.workspace).await?;
    if let Some((sandbox_id, _)) = &req.sandbox {
        joined_sandbox(
            tasks,
            workspaces,
            scope_ctx,
            caller_sandbox.as_deref(),
            sandbox_id,
            &workspace_id,
        )
        .await?;
    }
    workspaces
        .describe(scope_ctx, &workspace_id)
        .await?
        .ok_or_else(|| TaskError::NotFound(format!("workspace {workspace_id}")))?;

    // A Workspace that places no repository runs its Task in an empty
    // workspace directory, so there is nothing to check access to.
    let repository_id = primary_repository_id(workspaces, &workspace_id).await?;
    let repo = match &repository_id {
        Some(repository_id) => Some(
            repositories
                .describe(scope_ctx, repository_id)
                .await?
                .ok_or_else(|| TaskError::RepoNotFound(repository_id.clone()))?,
        ),
        None => None,
    };
    if let Some(repo) = &repo {
        ensure_can_use_repository(
            scope_ctx,
            &ScopedResource::borrowed(
                repo.scope,
                repo.owner_user_id.as_deref().or(repo.created_by.as_deref()),
            ),
        )?;
    }

    if let Some(ref name) = req.name {
        validate_task_name(name)?;
    }

    let run_as_user_id =
        match resolve_run_as(users, scope_ctx, req.run_as_user_id.as_deref()).await? {
            Some(run_as) => Some(run_as),
            None => {
                inherited_run_as(
                    tasks,
                    users,
                    workspaces,
                    scope_ctx,
                    req.parent_task_id.as_deref(),
                    &workspace_id,
                )
                .await?
            }
        };

    let is_template = repo
        .as_ref()
        .is_some_and(|repo| repo.kind == RepositoryKind::Template);

    if agent_profile == AgentProfile::Codex {
        refuse_codex_without_credential(secrets, credential_sync, scope_ctx, user_id).await?;
    }

    let parent = match req.parent_task_id.as_deref() {
        Some(parent_id) => tasks.find_by_id(parent_id, scope_ctx).await?,
        None => None,
    };
    let reporter_user_id = parent
        .as_ref()
        .and_then(|parent| parent.reporter_user_id.clone());
    let visibility = subtask_visibility(parent.as_ref());

    Ok(NewTaskRequest {
        // The HTTP path has no Loop behind it, so the Sandbox takes whatever
        // its Workspace declares.
        sandbox_placement: crate::task::models::SandboxPlacement::default(),
        repository_id: repository_id.clone(),
        agent_profile,
        name: req.name.clone(),
        description: req.description.clone(),
        branch: req
            .branch
            .clone()
            .or_else(|| repo.as_ref().and_then(|repo| repo.default_branch.clone())),
        model: req.model.clone(),
        created_by: Some(user_id.to_string()),
        reporter_user_id,
        owner_user_id: None,
        run_as_user_id,
        headless: req.headless,
        visibility,
        loop_id: None,
        workspace_id,
        sandbox_id: req
            .sandbox
            .as_ref()
            .map(|(sandbox_id, _)| sandbox_id.clone()),
        checkout_mode: req.sandbox.as_ref().map(|(_, mode)| *mode),
        template_id: if is_template {
            repository_id.clone()
        } else {
            None
        },
        append_system_prompt: None,
        ttl_minutes: i32::try_from(config.sandbox.idle_timeout_minutes).unwrap_or(i32::MAX),
        close_after_settled_days: i32::try_from(config.sandbox.close_after_settled_days)
            .unwrap_or(i32::MAX),
        // `None` follows `TASK_SETTLE_AFTER_HOURS` as the reaper reads it.
        settle_after_hours: None,
        tag_ids: vec![],
        memory_preload: Vec::new(),
        agent_properties: req.agent_properties.clone(),
        skills: req.skills.clone(),
        parent: created_by(
            req.parent_task_id.as_deref(),
            caller_sandbox.is_some(),
            access_parent.as_deref(),
        ),
        access_parent,
        related_to: None,
        // A create request never forks: the fork handler builds its own
        // `NewTaskRequest` on top of what this returns.
        forked_from: None,
        title_seed: None,
        // Skills alone can start the agent: they frontload into the first
        // turn, so a first message fires whenever there's text or a skill
        // to activate — empty prompt with skills still opens a turn, but
        // neither leaves the task idle.
        first_message: if req.message.is_some() || !req.skills.is_empty() {
            Some(FirstMessage {
                text: req.message.clone().unwrap_or_default(),
                model: req.model.clone(),
                agent_mode: req.agent_mode.clone(),
                effort: req.effort.clone(),
                file_ids: req.file_ids.clone(),
                contexts: req.contexts.clone(),
                sent_by: Some(user_id.to_string()),
                message_uuid: first_message_uuid,
                skills: req.skills.clone(),
                source_task_id: req.parent_task_id.clone(),
                output_schema: req.output_schema.clone(),
            })
        } else {
            None
        },
        task_id,
        provision,
        event_subtype: TaskSubType::Created,
        // Reuse the repo already fetched for access control so the service
        // skips a redundant lookup.
        repository: repo,
    })
}

/// The Workspace `target` names, reading a parent's under `scope_ctx`.
async fn resolve_workspace_id(
    tasks: &TaskCommands,
    scope_ctx: &ScopeContext,
    target: &WorkspaceTarget,
) -> Result<WorkspaceId, TaskError> {
    let parent_task_id = match target {
        WorkspaceTarget::Id(workspace_id) => return Ok(workspace_id.clone()),
        WorkspaceTarget::ParentOf(parent_task_id) => parent_task_id,
    };
    let parent = tasks
        .find_by_id(parent_task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(parent_task_id.clone()))?;
    parent.workspace_id.map(WorkspaceId::new).ok_or_else(|| {
        TaskError::BadRequest(format!(
            "workspaceId is required: parent task {parent_task_id} runs in no workspace"
        ))
    })
}

/// The run-as a subtask naming none inherits: its parent's bot, when the caller
/// may write the parent and the subtask's Workspace names no run-as. A writer
/// already drives the parent as that bot; a person's run-as is deliberately
/// not inherited, rather than lending their uncapped account.
async fn inherited_run_as(
    tasks: &TaskCommands,
    users: &dyn UserResolver,
    workspaces: &dyn WorkspaceResolver,
    scope_ctx: &ScopeContext,
    parent_task_id: Option<&str>,
    workspace_id: &WorkspaceId,
) -> Result<Option<String>, TaskError> {
    let Some(parent_task_id) = parent_task_id else {
        return Ok(None);
    };
    let Some(parent) = tasks.find_by_id(parent_task_id, scope_ctx).await? else {
        return Ok(None);
    };
    if !scope_ctx.can_write(&parent.scoped_resource(), Some(parent.visibility)) {
        return Ok(None);
    }
    let Some(run_as) = parent.run_as_user_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let is_bot = users
        .run_as_target(&run_as)
        .await
        .map_err(|e| TaskError::Internal(e.to_string()))?
        .is_some_and(|user| user.is_bot);
    if !is_bot {
        return Ok(None);
    }
    let workspace_run_as = workspaces
        .resolve(workspace_id)
        .await?
        .and_then(|workspace| workspace.run_as_user_id)
        .filter(|id| !id.is_empty());
    Ok(workspace_run_as.is_none().then_some(run_as))
}

/// Resolve and authorize an explicit run-as target. `None` in, `None` out — the
/// task runs as its Workspace's account or owner. A reference naming nobody is
/// a bad request, not a silent fallback.
async fn resolve_run_as(
    users: &dyn UserResolver,
    scope_ctx: &ScopeContext,
    requested: Option<&str>,
) -> Result<Option<String>, TaskError> {
    let Some(requested) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let target = users
        .run_as_target(requested)
        .await
        .map_err(|e| TaskError::Internal(e.to_string()))?
        .ok_or_else(|| TaskError::BadRequest(format!("Run-as user {requested} does not exist")))?;
    if !scope_ctx.can_run_as(&target.id.to_string(), target.is_bot) {
        return Err(TaskError::Forbidden(format!(
            "Not allowed to run as {}. An admin may run a task as a bot user; anyone else only as themselves",
            target.login
        )));
    }
    Ok(Some(target.id.to_string()))
}

/// The longest `Task.name` [`validate_task_name`] accepts, in bytes.
pub(super) const MAX_TASK_NAME_BYTES: usize = 200;

pub(super) fn validate_task_name(name: &str) -> Result<(), TaskError> {
    if name.is_empty() {
        return Err(TaskError::BadRequest(
            "Task name cannot be empty".to_string(),
        ));
    }
    if name.len() > MAX_TASK_NAME_BYTES {
        return Err(TaskError::BadRequest(format!(
            "Task name too long (max {MAX_TASK_NAME_BYTES})"
        )));
    }
    Ok(())
}

/// Parse a wire `agentProfile`. Missing or unknown is a bad request listing
/// the catalog.
pub(crate) fn parse_agent_profile(agent_profile: Option<&str>) -> Result<AgentProfile, TaskError> {
    let Some(agent_profile) = agent_profile else {
        return Err(agent_profile_error("agentProfile is required"));
    };
    agent_profile.parse().map_err(TaskError::BadRequest)
}

fn agent_profile_error(reason: &str) -> TaskError {
    let options = catalog::catalog()
        .map(catalog::AgentProfileEntry::id)
        .collect::<Vec<_>>()
        .join(", ");
    TaskError::BadRequest(format!("{reason}. Available options: {options}"))
}

/// Reopen a visible closed task after checking write access, and turn off its
/// auto-close (`close_after_settled_days = 0`).
pub async fn reopen_task_for(
    tasks: &TaskCommands,
    events: Option<&dyn EventPublisher>,
    scope_ctx: &ScopeContext,
    task_id: &str,
) -> Result<(), TaskError> {
    let row = tasks
        .find_by_id(task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(task_id.to_string()))?;
    if !scope_ctx.can_write(&row.scoped_resource(), Some(row.visibility)) {
        return Err(TaskError::NotFound(task_id.to_string())); // existence hiding
    }

    if row.status != TaskStatus::Closed {
        return Err(TaskError::BadRequest(format!(
            "Cannot reopen task in '{}' status (only closed tasks can be reopened)",
            row.status
        )));
    }

    let updated = tasks
        .update_task(
            task_id,
            &super::models::TaskPatch {
                status: Some(TaskStatus::Open),
                // A reopened task has usually been settled for longer than its
                // `close_after_settled_days` already, so keeping the value lets
                // the reaper close it again on its next pass.
                close_after_settled_days: Some(0),
                ..Default::default()
            },
            scope_ctx,
        )
        .await?;
    if !updated {
        return Err(TaskError::NotFound(task_id.to_string()));
    }

    tracing::info!(task_id, user_id = %scope_ctx.user_id, "Task reopened");

    if let Some(events) = events {
        events
            .publish_task_event(
                task_id,
                TaskSubType::Open,
                Some(row.agent_profile.as_str()),
                serde_json::json!({"reason": "reopened"}),
            )
            .await;
    }

    Ok(())
}
/// Update supplied task expiration limits after validating their values.
pub async fn update_ttl(
    tasks: &TaskCommands,
    scope_ctx: &ScopeContext,
    task_id: String,
    req: super::schemas::UpdateTaskTtlRequest,
) -> Result<Task, TaskError> {
    if req.ttl_minutes.is_none() && req.close_after_settled_days.is_none() {
        return Err(TaskError::BadRequest(
            "provide ttl_minutes and/or close_after_settled_days".to_string(),
        ));
    }
    if req.ttl_minutes.is_some_and(|v| v < 0) {
        return Err(TaskError::BadRequest(
            "ttl_minutes must be >= 0".to_string(),
        ));
    }
    if req.close_after_settled_days.is_some_and(|v| v < 0) {
        return Err(TaskError::BadRequest(
            "close_after_settled_days must be >= 0".to_string(),
        ));
    }

    let updated = tasks
        .update_task(
            &task_id,
            &super::models::TaskPatch {
                ttl_minutes: req.ttl_minutes,
                close_after_settled_days: req.close_after_settled_days,
                ..Default::default()
            },
            scope_ctx,
        )
        .await?;
    if !updated {
        return Err(TaskError::NotFound(task_id.clone()));
    }
    tracing::info!(
        task_id = %task_id,
        user_id = %scope_ctx.user_id,
        ttl_minutes = ?req.ttl_minutes,
        close_after_settled_days = ?req.close_after_settled_days,
        "Task TTL updated"
    );

    let row = tasks
        .find_by_id(&task_id, scope_ctx)
        .await?
        .ok_or_else(|| TaskError::NotFound(task_id.clone()))?;

    Ok(row)
}

#[cfg(test)]
#[path = "service_stop_tests.rs"]
mod stop_tests;

#[cfg(test)]
mod tests {
    use moatless_ports::identity::{MockUserResolver, RunAsUser};
    use uuid::Uuid;

    use super::*;
    use crate::task::test_support::resolved_workspace;
    use moatless_workspace_ports::MockWorkspaceResolver;

    /// Commands whose every Task sits on the Sandbox `sandbox`.
    fn on_sandbox(sandbox: &'static str) -> TaskCommands {
        let mut store = crate::task::dao::MockTaskDao::new();
        store.expect_find_by_id().returning(move |id, _| {
            let mut task = crate::task::test_support::make_task_row(id, "user-1");
            task.sandbox_id = Some(sandbox.to_string());
            Ok(Some(task))
        });
        TaskCommands::new(Arc::new(store))
    }

    #[tokio::test]
    async fn a_sandbox_callers_parent_is_its_own_task_and_another_is_forbidden() {
        let tasks = on_sandbox("sbx-1");
        let parent = |requested| access_parent(&tasks, Some("sbx-1"), requested);
        assert_eq!(parent(None).await.expect("own"), Some("sbx-1".into()));
        assert_eq!(
            parent(Some("sbx-1")).await.expect("its own named"),
            Some("sbx-1".into())
        );
        assert_eq!(
            parent(Some("joiner")).await.expect("a task on its sandbox"),
            Some("joiner".into())
        );
        let other = on_sandbox("sbx-2");
        let refused = access_parent(&other, Some("sbx-1"), Some("elsewhere")).await;
        assert!(
            matches!(refused, Err(TaskError::Forbidden(_))),
            "{refused:?}"
        );

        let person = access_parent(&other, None, Some("anything")).await;
        assert_eq!(person.expect("a person names any"), Some("anything".into()));
        assert_eq!(access_parent(&other, None, None).await.expect("none"), None);
    }

    /// Commands whose one Task is `founder`.
    fn founded_by(founder: Task) -> TaskCommands {
        let mut store = crate::task::dao::MockTaskDao::new();
        store
            .expect_find_by_id()
            .returning(move |id, _| Ok((id == founder.task_id).then(|| founder.clone())));
        TaskCommands::new(Arc::new(store))
    }

    /// A resolver under which no Workspace replaced another.
    fn unreplaced() -> MockWorkspaceResolver {
        workspace_running_as(None)
    }

    #[tokio::test]
    async fn a_join_matches_a_replaced_id_with_the_entry_that_replaced_it() {
        let replaced = WorkspaceId::default_for("r1");
        let entry = WorkspaceId::declared("app");
        let mut workspaces = MockWorkspaceResolver::new();
        workspaces.expect_resolve().returning(|id| {
            let mut workspace = resolved_workspace(id);
            if *id == WorkspaceId::default_for("r1") {
                workspace.id = WorkspaceId::declared("app");
            }
            Ok(Some(workspace))
        });
        for (founded_on, named) in [(&entry, &replaced), (&replaced, &entry)] {
            let mut founder = crate::task::test_support::make_task_row("sbx-1", "alice");
            founder.workspace_id = Some(founded_on.to_string());
            let tasks = founded_by(founder);
            let alice = ctx("alice", false);
            joined_sandbox(&tasks, &workspaces, &alice, None, "sbx-1", named)
                .await
                .expect("both ids name one Workspace");
        }
    }

    #[tokio::test]
    async fn a_person_joins_only_a_sandbox_whose_founding_task_they_write() {
        let workspace = WorkspaceId::new(crate::task::test_support::FIXTURE_WORKSPACE);
        let founder = crate::task::test_support::make_task_row("sbx-alice", "alice");
        let tasks = founded_by(founder.clone());
        let join = |user: &'static str, sandbox: &'static str| {
            let (tasks, workspace) = (&tasks, &workspace);
            async move {
                joined_sandbox(
                    tasks,
                    &unreplaced(),
                    &ctx(user, false),
                    None,
                    sandbox,
                    workspace,
                )
                .await
            }
        };

        join("alice", "sbx-alice").await.expect("its owner joins");
        let refused = join("bob", "sbx-alice").await;
        assert!(
            matches!(refused, Err(TaskError::NotFound(_))),
            "{refused:?}"
        );
        let missing = join("alice", "sbx-none").await;
        assert!(
            matches!(missing, Err(TaskError::NotFound(_))),
            "{missing:?}"
        );

        let elsewhere = WorkspaceId::new("ws-other");
        let refused = joined_sandbox(
            &tasks,
            &unreplaced(),
            &ctx("alice", false),
            None,
            "sbx-alice",
            &elsewhere,
        )
        .await;
        assert!(
            matches!(refused, Err(TaskError::BadRequest(_))),
            "{refused:?}"
        );

        let public = founded_by(Task {
            visibility: Visibility::Public,
            ..founder
        });
        joined_sandbox(
            &public,
            &unreplaced(),
            &ctx("bob", false),
            None,
            "sbx-alice",
            &workspace,
        )
        .await
        .expect("a public Task's writer joins");
    }

    #[tokio::test]
    async fn a_sandbox_caller_joins_its_own_sandbox_on_its_workspace_and_no_other() {
        let workspace = WorkspaceId::new(crate::task::test_support::FIXTURE_WORKSPACE);
        // Owned by another user than the token's: the token is the authority.
        let tasks = founded_by(crate::task::test_support::make_task_row("sbx-1", "alice"));
        let bob = ctx("bob", false);

        joined_sandbox(
            &tasks,
            &unreplaced(),
            &bob,
            Some("sbx-1"),
            "sbx-1",
            &workspace,
        )
        .await
        .expect("its own Sandbox");
        let elsewhere = WorkspaceId::new("ws-other");
        let refused = joined_sandbox(
            &tasks,
            &unreplaced(),
            &bob,
            Some("sbx-1"),
            "sbx-1",
            &elsewhere,
        )
        .await;
        assert!(
            matches!(refused, Err(TaskError::BadRequest(_))),
            "{refused:?}"
        );

        let mut unread = crate::task::dao::MockTaskDao::new();
        unread.expect_find_by_id().never();
        let unread = TaskCommands::new(Arc::new(unread));
        let refused = joined_sandbox(
            &unread,
            &unreplaced(),
            &bob,
            Some("sbx-1"),
            "sbx-alice",
            &workspace,
        )
        .await;
        assert!(
            matches!(refused, Err(TaskError::Forbidden(_))),
            "{refused:?}"
        );
    }

    #[test]
    fn a_sandbox_caller_records_its_access_parent_and_a_person_records_only_what_it_names() {
        let edge = |named, sandbox_creates, own| {
            created_by(named, sandbox_creates, own).map(|p| p.parent_task_id)
        };
        assert_eq!(edge(Some("p1"), true, Some("p1")), Some("p1".into()));
        assert_eq!(edge(None, true, Some("sbx-1")), Some("sbx-1".into()));
        assert_eq!(
            edge(None, true, Some("source")),
            Some("source".into()),
            "a sandbox's fork counts against `delegate`"
        );
        assert_eq!(
            edge(None, false, Some("source")),
            None,
            "a person's fork or Member"
        );
        assert_eq!(edge(None, false, None), None);
    }

    #[test]
    fn an_unknown_agent_profile_is_a_bad_request_listing_the_options() {
        let req: CreateTaskRequest =
            serde_json::from_str(r#"{"agentProfile":"gemini"}"#).expect("the request deserializes");
        let Err(err) = CreateTask::from_wire(req) else {
            panic!("an unknown profile parses");
        };
        let TaskError::BadRequest(message) = err else {
            panic!("expected a bad request, got {err:?}");
        };
        assert!(
            message.contains("gemini") && message.contains("codex"),
            "{message}"
        );
    }

    #[test]
    fn a_wire_request_naming_no_profile_keeps_its_bad_request() {
        let mut req = create_request(Some("ws-a"), None);
        req.agent_profile = None;
        let Err(TaskError::BadRequest(message)) = CreateTask::from_wire(req) else {
            panic!("a request with no profile parses");
        };
        assert!(message.starts_with("agentProfile is required"), "{message}");
    }

    #[test]
    fn a_checkout_mode_without_a_sandbox_is_a_bad_request() {
        let mut req = create_request(Some("ws-a"), None);
        req.checkout_mode = Some(CheckoutMode::Isolated);
        let Err(TaskError::BadRequest(message)) = CreateTask::from_wire(req) else {
            panic!("a checkout mode with no sandbox parses");
        };
        assert_eq!(message, "checkout_mode requires sandbox_id");

        let mut req = create_request(Some("ws-a"), None);
        req.sandbox_id = Some("sbx-1".to_string());
        let joined = CreateTask::from_wire(req)
            .expect("joining names no mode")
            .sandbox;
        assert_eq!(joined, Some(("sbx-1".to_string(), CheckoutMode::Shared)));
    }

    const ADMIN: &str = "11111111-1111-1111-1111-111111111111";
    const BOT: &str = "22222222-2222-2222-2222-222222222222";
    const OTHER: &str = "33333333-3333-3333-3333-333333333333";

    fn ctx(user_id: &str, is_admin: bool) -> ScopeContext {
        ScopeContext::new(user_id.to_string(), is_admin)
    }

    fn resolving_to(id: &'static str, login: &'static str, is_bot: bool) -> MockUserResolver {
        let mut users = MockUserResolver::new();
        users.expect_run_as_target().returning(move |_| {
            Ok(Some(RunAsUser {
                id: Uuid::parse_str(id).unwrap(),
                login: login.to_string(),
                is_bot,
            }))
        });
        users
    }

    #[tokio::test]
    async fn no_run_as_asked_for_resolves_to_none() {
        let mut users = MockUserResolver::new();
        users.expect_run_as_target().never();
        // Whitespace is not a reference: the CLI passes a bare `--run-as ''`
        // through, and treating it as a name would 400 on a request that asked
        // for nothing.
        for requested in [None, Some(""), Some("   ")] {
            let resolved = resolve_run_as(&users, &ctx(ADMIN, true), requested)
                .await
                .expect("no run-as is not an error");
            assert_eq!(resolved, None, "requested {requested:?}");
        }
    }

    #[tokio::test]
    async fn an_admin_may_run_as_a_bot() {
        let users = resolving_to(BOT, "soap-reviewer[bot]", true);
        let resolved = resolve_run_as(&users, &ctx(ADMIN, true), Some("soap-reviewer[bot]"))
            .await
            .expect("admin over a bot");
        assert_eq!(resolved.as_deref(), Some(BOT));
    }

    #[tokio::test]
    async fn an_admin_may_not_borrow_a_persons_account() {
        let users = resolving_to(OTHER, "someone", false);
        let error = resolve_run_as(&users, &ctx(ADMIN, true), Some("someone"))
            .await
            .expect_err("a person is not a bot");
        assert!(matches!(error, TaskError::Forbidden(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_non_admin_may_not_run_as_a_bot() {
        let users = resolving_to(BOT, "soap-reviewer[bot]", true);
        let error = resolve_run_as(&users, &ctx(OTHER, false), Some("soap-reviewer[bot]"))
            .await
            .expect_err("running as another identity is an admin power");
        assert!(matches!(error, TaskError::Forbidden(_)), "{error:?}");
    }

    #[tokio::test]
    async fn naming_yourself_is_allowed_and_needs_no_admin() {
        let users = resolving_to(OTHER, "someone", false);
        let resolved = resolve_run_as(&users, &ctx(OTHER, false), Some("someone"))
            .await
            .expect("acting as yourself changes nothing");
        assert_eq!(resolved.as_deref(), Some(OTHER));
    }

    fn catalog_listing(
        keys: &'static [&'static str],
    ) -> moatless_ports::identity::MockSecretCatalog {
        let mut secrets = moatless_ports::identity::MockSecretCatalog::new();
        secrets
            .expect_list()
            .returning(move |_| Ok(keys.iter().map(|key| (*key).to_string()).collect()));
        secrets
    }

    fn no_codex_connection() -> CredentialSync {
        CredentialSync::new(
            moatless_identity::credentials::test_support::credentials_over(
                moatless_identity::credentials::test_support::InMemoryTokens::empty(),
            ),
        )
    }

    #[tokio::test]
    async fn a_codex_key_secret_creates_a_codex_task_with_no_connection() {
        let secrets = catalog_listing(&[moatless_core::secret_keys::OPENAI_API_KEY]);
        refuse_codex_without_credential(
            &secrets,
            &no_codex_connection(),
            &ctx(OTHER, false),
            OTHER,
        )
        .await
        .expect("the hub's key runs Codex");
    }

    #[tokio::test]
    async fn neither_a_key_nor_a_connection_refuses_a_codex_task() {
        let secrets = catalog_listing(&["GRAFANA_API_KEY"]);
        let error = refuse_codex_without_credential(
            &secrets,
            &no_codex_connection(),
            &ctx(OTHER, false),
            OTHER,
        )
        .await
        .expect_err("nothing to run Codex on");
        assert!(matches!(error, TaskError::BadRequest(_)), "{error:?}");
    }

    fn create_request(
        workspace_id: Option<&str>,
        parent_task_id: Option<&str>,
    ) -> CreateTaskRequest {
        CreateTaskRequest {
            repository_id: Some("repo-1".to_string()),
            workspace_id: workspace_id.map(str::to_string),
            sandbox_id: None,
            checkout_mode: None,
            agent_profile: Some("claude-code".to_string()),
            name: None,
            description: None,
            branch: None,
            message: None,
            model: None,
            agent_mode: None,
            effort: None,
            contexts: Vec::new(),
            file_ids: Vec::new(),
            parent_task_id: parent_task_id.map(str::to_string),
            run_as_user_id: None,
            headless: None,
            skills: Vec::new(),
            output_schema: None,
            agent_properties: Default::default(),
        }
    }

    /// A private parent owned by `owner`, running as `run_as`.
    fn parent_task(workspace_id: Option<&'static str>, owner: &str, run_as: Option<&str>) -> Task {
        Task {
            repository_id: Some("repo-1".to_string()),
            workspace_id: workspace_id.map(str::to_string),
            visibility: Visibility::Private,
            run_as_user_id: run_as.map(str::to_string),
            ..crate::task::test_support::make_task_row("task-parent", owner)
        }
    }

    fn parent_running_in(workspace_id: Option<&'static str>) -> TaskCommands {
        let mut tasks = crate::task::dao::MockTaskDao::new();
        tasks
            .expect_find_by_id()
            .returning(move |_, _| Ok(Some(parent_task(workspace_id, ADMIN, None))));
        TaskCommands::new(Arc::new(tasks))
    }

    fn parent(task: Task) -> TaskCommands {
        let mut tasks = crate::task::dao::MockTaskDao::new();
        tasks
            .expect_find_by_id()
            .returning(move |_, _| Ok(Some(task.clone())));
        TaskCommands::new(Arc::new(tasks))
    }

    fn workspace_running_as(run_as: Option<&'static str>) -> MockWorkspaceResolver {
        let mut workspaces = MockWorkspaceResolver::new();
        workspaces.expect_resolve().returning(move |id| {
            let mut workspace = resolved_workspace(id);
            workspace.run_as_user_id = run_as.map(str::to_string);
            Ok(Some(workspace))
        });
        workspaces
    }

    async fn inherited_by(
        caller: &str,
        parent_task: Task,
        parent_run_as_is_bot: bool,
        workspace_run_as: Option<&'static str>,
    ) -> Option<String> {
        inherited_run_as(
            &parent(parent_task),
            &resolving_to(BOT, "soap-agentops[bot]", parent_run_as_is_bot),
            &workspace_running_as(workspace_run_as),
            &ctx(caller, false),
            Some("task-parent"),
            &WorkspaceId::new("ws-child"),
        )
        .await
        .expect("inheritance reads succeed")
    }

    #[test]
    fn a_subtask_takes_its_parents_visibility_and_a_task_without_one_is_private() {
        let private = parent_task(Some("ws-parent"), OTHER, None);
        let public = Task {
            visibility: Visibility::Public,
            ..private.clone()
        };
        assert_eq!(subtask_visibility(Some(&public)), Visibility::Public);
        assert_eq!(subtask_visibility(Some(&private)), Visibility::Private);
        assert_eq!(subtask_visibility(None), Visibility::Private);
    }

    #[tokio::test]
    async fn a_subtask_inherits_its_parents_bot_run_as() {
        let parent = parent_task(Some("ws-parent"), OTHER, Some(BOT));
        assert_eq!(
            inherited_by(OTHER, parent, true, None).await.as_deref(),
            Some(BOT)
        );
    }

    #[tokio::test]
    async fn a_persons_run_as_is_never_inherited() {
        let parent = parent_task(Some("ws-parent"), OTHER, Some(BOT));
        assert_eq!(inherited_by(OTHER, parent, false, None).await, None);
    }

    #[tokio::test]
    async fn the_subtasks_workspace_run_as_outranks_the_parents() {
        let parent = parent_task(Some("ws-parent"), OTHER, Some(BOT));
        assert_eq!(inherited_by(OTHER, parent, true, Some(ADMIN)).await, None);
    }

    #[tokio::test]
    async fn a_caller_who_cannot_write_the_parent_inherits_nothing() {
        let parent = parent_task(Some("ws-parent"), ADMIN, Some(BOT));
        assert_eq!(inherited_by(OTHER, parent, true, None).await, None);
    }

    #[tokio::test]
    async fn a_named_workspace_is_used_as_given() {
        let tasks = TaskCommands::new(Arc::new(crate::task::dao::MockTaskDao::new()));
        let target = CreateTask::from_wire(create_request(Some("ws-a"), Some("task-parent")))
            .expect("the request parses")
            .workspace;
        assert_eq!(target, WorkspaceTarget::Id(WorkspaceId::new("ws-a")));
        let resolved = resolve_workspace_id(&tasks, &ctx(ADMIN, false), &target)
            .await
            .expect("a named workspace needs no lookup");
        assert_eq!(resolved.as_str(), "ws-a");
    }

    #[tokio::test]
    async fn a_subtask_inherits_its_parents_workspace() {
        let tasks = parent_running_in(Some("ws-parent"));
        let target = CreateTask::from_wire(create_request(None, Some("task-parent")))
            .expect("the request parses")
            .workspace;
        let resolved = resolve_workspace_id(&tasks, &ctx(ADMIN, false), &target)
            .await
            .expect("the parent names the workspace");
        assert_eq!(resolved.as_str(), "ws-parent");
    }

    /// A repository places any number of Workspaces, so there is nothing to
    /// fall back to.
    #[test]
    fn a_request_with_only_a_repository_is_rejected() {
        let Err(error) = CreateTask::from_wire(create_request(None, None)) else {
            panic!("a repository does not name a workspace");
        };
        assert!(
            matches!(&error, TaskError::BadRequest(message) if message.contains("workspaceId is required")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_parent_that_runs_in_no_workspace_is_rejected() {
        let tasks = parent_running_in(None);
        let target = WorkspaceTarget::ParentOf("task-parent".to_string());
        let error = resolve_workspace_id(&tasks, &ctx(ADMIN, false), &target)
            .await
            .expect_err("a parent predating workspaces names none");
        assert!(matches!(error, TaskError::BadRequest(_)), "{error:?}");
    }

    /// A reference nobody matches is a bad request. Falling back to the caller
    /// would run the work under a name they did not ask for.
    #[tokio::test]
    async fn an_unknown_run_as_reference_is_rejected() {
        let mut users = MockUserResolver::new();
        users.expect_run_as_target().returning(|_| Ok(None));
        let error = resolve_run_as(&users, &ctx(ADMIN, true), Some("nobody"))
            .await
            .expect_err("unknown reference");
        assert!(matches!(error, TaskError::BadRequest(_)), "{error:?}");
    }
}
