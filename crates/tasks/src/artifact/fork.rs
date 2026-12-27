//! Forking an Artifact version: a copy that starts a private Artifact of its
//! own on another Task, and the Task it lands in.
//!
//! The Task is created idle and is sent its first message only once the copy
//! is committed, so its agent cannot look for the copy before it exists.

use crate::record_access::{StoredLabel, persons_label};
use moatless_types::access_control::Clearance;
use moatless_types::workspace::WorkspaceId;
use std::future::Future;
use std::sync::Arc;

use moatless_api_schemas::artifact::{ArtifactForkMode, ForkArtifactRequest};
use moatless_types::access_control::ScopeContext;
use moatless_types::task::ExternalOrigin;

use super::error::ArtifactError;
use super::models::{Artifact, DataAccess, NewFork};
use super::operations::Artifacts;
use super::schemas::ArtifactResponse;
use crate::message::send::MessageSendService;
use crate::task::creation::TaskCreationService;
use crate::task::error::TaskError;
use crate::task::fork::{
    FORK_NAME_SUFFIX, ForkCreationPorts, ForkProfile, ForkRequest, TaskForkService,
    fork_first_message,
};
use crate::task::models::Task;
use crate::task::operations::TaskCommands;
use crate::task::service::{self, CreateTask, CreateTaskIntent, CreateTaskPorts, WorkspaceTarget};

/// Longest reader message a fork's first message carries.
const MAX_MESSAGE_LEN: usize = 20_000;

/// Everything a fork creates its Task through.
pub struct ArtifactForkPorts<'a> {
    pub create: ForkCreationPorts<'a>,
    pub task_fork: &'a TaskForkService,
}

/// Who forks: the reader's scope, and the Sandbox its token names when the
/// reader is an agent (see `CreateTaskIntent::caller_sandbox`).
pub struct ForkCaller<'a> {
    pub scope: &'a ScopeContext,
    pub sandbox: Option<String>,
}

/// A fork's new Task and the copy on it.
#[derive(Debug)]
pub struct ArtifactForkOutcome {
    pub task: Task,
    pub artifact: ArtifactResponse,
}

/// Fork `version` of `artifact_id` into the Task `request.mode` names, as
/// `scope`'s reader. `Task` mode answers not found to a reader who cannot read
/// the Artifact's Task, as every other route does.
pub async fn fork<EvFut>(
    ports: ArtifactForkPorts<'_>,
    artifacts: &Artifacts,
    caller: ForkCaller<'_>,
    artifact_id: &str,
    version: &str,
    request: ForkArtifactRequest,
    build_event_payload: impl FnOnce(Task) -> EvFut + Send,
) -> Result<ArtifactForkOutcome, ArtifactError>
where
    EvFut: Future<Output = serde_json::Value> + Send,
{
    let ForkCaller {
        scope,
        sandbox: caller_sandbox,
    } = caller;
    let message = request
        .message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty());
    if message.is_some_and(|message| message.chars().count() > MAX_MESSAGE_LEN) {
        return Err(ArtifactError::BadRequest(format!(
            "message must be at most {MAX_MESSAGE_LEN} characters"
        )));
    }
    if !artifacts.is_configured() {
        return Err(ArtifactError::StorageNotConfigured);
    }
    let tasks = ports.create.normalize.tasks;
    let (row, version) =
        super::service::find_version(tasks, artifacts, scope, artifact_id, Some(version)).await?;
    let html = artifacts
        .read_page(&row.task_id, &row.artifact_id, version)
        .await?
        .ok_or_else(|| ArtifactError::NotFound(format!("{artifact_id}/v{version}")))?;

    let message_send = ports.create.message_send.clone();
    // `Some` for a fork of the source Task, holding its cut.
    let (task, fork_cut) = match request.mode {
        ArtifactForkMode::Task => {
            let at_turn = artifacts
                .list_versions(&row.artifact_id)
                .await?
                .into_iter()
                .find(|recorded| recorded.version == version)
                .and_then(|recorded| recorded.turn_number);
            let fork = ForkRequest {
                side_chat: false,
                source_task_id: row.task_id.clone(),
                new_task_id: None,
                at_turn,
                message: None,
                name: None,
                same_sandbox: false,
                profile: ForkProfile::Source,
                model: None,
                agent_mode: None,
                effort: None,
                skills: Vec::new(),
                caller_sandbox,
            };
            let outcome = ports
                .task_fork
                .fork(ports.create, scope, fork, build_event_payload)
                .await
                .map_err(TaskError::from)?;
            (outcome.task, Some(at_turn))
        }
        ArtifactForkMode::New => {
            let workspace_id = request
                .workspace_id
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    ArtifactError::BadRequest("a new Task needs a workspaceId".to_string())
                })?;
            let publisher = publishing_task(tasks, &row.task_id).await?;
            let task = create_task(
                ports.create.normalize,
                ports.create.task_creation,
                ports.create.message_send,
                ForkCaller {
                    scope,
                    sandbox: caller_sandbox,
                },
                new_task(&publisher, workspace_id, &row.title),
                build_event_payload,
            )
            .await?;
            (task, None)
        }
    };

    let written = match scope.clearance {
        Clearance::Unnarrowed => persons_label(
            ports.task_fork.stored_access(&task.task_id).await,
            &task.task_id,
        ),
        Clearance::Sandbox(_) => StoredLabel::written_by(&scope.clearance, &task.task_id),
    };
    // A copy is read no wider than its source.
    let label = row.label.narrowed(&written).ok_or_else(|| {
        ArtifactError::Conflict(format!(
            "Artifact {} is sealed on another profile than Task {}",
            row.slug, task.task_id
        ))
    })?;
    let copy = copy_into(artifacts, scope, &row, version, &task.task_id, html, label).await?;
    let text = brief(&row, version, &copy, message, fork_cut.is_some());
    let text = match fork_cut {
        Some(at_turn) => fork_first_message(&row.task_id, at_turn, &text),
        None => text,
    };
    message_send
        .send_message_flow(
            &task.task_id,
            &text,
            None,
            None,
            None,
            &[],
            &[],
            true,
            ExternalOrigin::none(),
            false,
            Some(scope.user_id.as_str()),
            &[],
            None,
            crate::inbox::Delivery::Steer,
            None,
            None,
            None,
        )
        .await
        .map_err(TaskError::FirstMessage)?;
    tracing::info!(
        task_id = %task.task_id,
        source_artifact_id = %row.artifact_id,
        source_version = version,
        artifact_id = %copy.artifact_id,
        "Artifact forked"
    );
    Ok(ArtifactForkOutcome {
        task,
        artifact: copy,
    })
}

/// The Task that published an Artifact. Read unscoped: a public Artifact's
/// reader may not be able to read it, and only its agent is used.
async fn publishing_task(tasks: &TaskCommands, task_id: &str) -> Result<Task, ArtifactError> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a public Artifact's reader may not read the Task that published it"
    )]
    let system = ScopeContext::system();
    tasks
        .find_by_id(task_id, &system)
        .await
        .map_err(TaskError::Db)?
        .ok_or_else(|| ArtifactError::NotFound(format!("task {task_id}")))
}

/// The idle Task a `new` fork lands in, in `workspace_id`, on the agent
/// profile and model of `publisher`.
fn new_task(publisher: &Task, workspace_id: String, title: &str) -> CreateTask {
    CreateTask {
        workspace: WorkspaceTarget::Id(WorkspaceId::new(workspace_id)),
        sandbox: None,
        agent_profile: publisher.agent_profile,
        model: publisher.model.clone(),
        name: Some(format!("{title}{FORK_NAME_SUFFIX}")),
        description: None,
        branch: None,
        message: None,
        agent_mode: None,
        effort: None,
        contexts: Vec::new(),
        file_ids: Vec::new(),
        parent_task_id: None,
        run_as_user_id: None,
        headless: false,
        skills: Vec::new(),
        output_schema: None,
        agent_properties: Default::default(),
    }
}

/// Create the idle Task a `new` fork lands in.
async fn create_task<EvFut>(
    normalize: CreateTaskPorts<'_>,
    task_creation: &TaskCreationService,
    message_send: Arc<MessageSendService>,
    caller: ForkCaller<'_>,
    request: CreateTask,
    build_event_payload: impl FnOnce(Task) -> EvFut + Send,
) -> Result<Task, ArtifactError>
where
    EvFut: Future<Output = serde_json::Value> + Send,
{
    let ForkCaller {
        scope,
        sandbox: caller_sandbox,
    } = caller;
    let new_task = service::normalize(
        normalize,
        scope,
        &scope.user_id,
        CreateTaskIntent {
            caller_sandbox,
            ..CreateTaskIntent::new(request)
        },
    )
    .await?;
    let outcome =
        service::create_task(task_creation, message_send, new_task, build_event_payload).await?;
    Ok(outcome.task)
}

/// Copy `version` of `source` onto `task_id` as version 1 of a new private
/// Artifact under the same slug. The copy keeps the page's record settings
/// but none of its records, and drops `notify` and attached collections:
/// both belong to the source Task's agent and scopes.
async fn copy_into(
    artifacts: &Artifacts,
    scope: &ScopeContext,
    source: &Artifact,
    version: i32,
    task_id: &str,
    html: Vec<u8>,
    label: StoredLabel,
) -> Result<ArtifactResponse, ArtifactError> {
    let fork = NewFork {
        artifact_id: uuid::Uuid::new_v4().to_string(),
        task_id: task_id.to_string(),
        slug: source.slug.clone(),
        title: source.title.clone(),
        created_by: scope.user_id.clone(),
        data: DataAccess {
            accepts_data: source.accepts_data,
            notify_on_data: false,
            rules: source.record_rules.clone(),
            collections: Vec::new(),
        },
        source_artifact_id: source.artifact_id.clone(),
        source_version: version,
        label,
    };
    artifacts
        .put_page(task_id, &fork.artifact_id, 1, html)
        .await?;
    match artifacts.insert_fork(&fork).await {
        Ok(row) => Ok(super::service::to_response(
            &row,
            artifacts.public_url(),
            1,
            &row.title,
        )),
        Err(error) => {
            artifacts.delete_page(task_id, &fork.artifact_id, 1).await;
            Err(error.into())
        }
    }
}

/// The first message that hands a fork's agent its copy. `in_fork` is a fork
/// of the source Task, whose agent already knows the page.
fn brief(
    source: &Artifact,
    version: i32,
    copy: &ArtifactResponse,
    message: Option<&str>,
    in_fork: bool,
) -> String {
    let origin = if in_fork {
        format!(
            "Your Artifact `{}` (v{version}) was forked into this Task",
            source.slug
        )
    } else {
        format!(
            "The Artifact \"{}\" (v{version}) from another Task was forked into this Task",
            source.title
        )
    };
    let mut flags = String::new();
    if copy.accepts_data {
        flags.push_str(" --data");
    }
    if copy.record_rules.is_some() {
        // The rules `moat artifact list` shows; a publish without them drops them.
        flags.push_str(" --rules <rules.json>");
    }
    let request = message.unwrap_or("Fetch the page and ask what to change.");
    format!(
        "{origin} as version 1 of its own private Artifact: {url}\n\n\
         Fetch it with `moat artifact get {id} -o {slug}.html`. Publish each change with \
         `moat artifact publish {slug}.html --title {title} --slug {slug}{flags}`, which \
         makes the next version of the copy; the original is not changed.\n\n{request}",
        url = copy.url,
        id = copy.artifact_id,
        slug = copy.slug,
        title = shell_quote(&copy.title),
    )
}

/// `text` as one single-quoted POSIX shell word.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;
