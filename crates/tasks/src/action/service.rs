//! Requesting an Action, answering the request, running it, and expiring
//! requests nobody answered.

use std::sync::Arc;

use chrono::{Duration, Utc};
use moatless_core::db::DbPool;
use moatless_ports::sandbox::SandboxWaker;
use moatless_types::access_control::{Clearance, ScopeContext};
use moatless_types::action_notice::{ActionNotice, NoticeState, PostedNotice, SlackConversation};
use moatless_types::activity::{ActionAnswered, ActionOutcome, ActionRequested, ActionSlackPost};
use moatless_types::store::StoreError;
use moatless_types::task::{ExternalOrigin, TaskStatus};
use serde_json::{Map, Value, json};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::catalog::ActionCatalog;
use super::dao::{self, NotStarted, RequestRow};
use super::error::ActionError;
use super::events::{ActionFinished, ActionRunOutcome};
use super::ports::{
    ActionExecutor, ActionNotifier, Invocation, LoopProvenance, TaskSlackConversations,
};
use super::spec::{ActionSpec, SlackApprovals};
use crate::message::send::MessageSendService;
use crate::task::models::Task;
use crate::task::operations::TaskCommands;

const MAX_REASON_CHARS: usize = 1000;
/// A run still `running` this long after it started outlived every executor
/// timeout: the replica running it stopped.
const STALE_RUN_SECS: i64 = 20 * 60;
/// Most requests one sweep expires or fails.
const SWEEP_BATCH: i64 = 100;

/// What an agent asks for.
#[derive(Debug, Clone)]
pub struct NewActionRequest {
    pub action: String,
    pub inputs: Map<String, Value>,
    pub reason: String,
}

/// A request made, or the identical one already waiting.
#[derive(Debug, Clone)]
pub struct Requested {
    pub request_id: Uuid,
    /// An identical request was already waiting, and this is it.
    pub reused: bool,
    pub preview: Option<Value>,
}

/// A person's answer to one request.
#[derive(Debug, Clone, Copy)]
pub struct ActionAnswer<'a> {
    pub request_id: Uuid,
    /// The approval hash of the inputs and dry run the person was shown; the
    /// answer is refused unless it is the request's own.
    pub shown_hash: &'a str,
    pub approve: bool,
    /// Where the answer came from, e.g. `task`.
    pub surface: &'a str,
    /// The posted message the answer was clicked on; refused unless it is
    /// the one [`ActionNotifier::post`] recorded for this request.
    pub posted: Option<&'a PostedNotice>,
}

/// One request as its requester reads it.
#[derive(Debug, Clone)]
pub struct RequestStatus {
    pub request_id: Uuid,
    pub action: String,
    pub status: String,
    pub inputs: Value,
    pub expires_at: chrono::DateTime<Utc>,
    pub answered_by_login: Option<String>,
    pub answered_via: Option<String>,
    pub invocation_id: Option<String>,
    pub result: Option<Value>,
    pub error: Option<String>,
}

/// Action requests over the Task and message stores they write.
pub struct Actions {
    db: DbPool,
    tasks: Arc<TaskCommands>,
    messages: Arc<MessageSendService>,
    waker: Arc<dyn SandboxWaker>,
    loops: Arc<dyn LoopProvenance>,
    executor: Arc<dyn ActionExecutor>,
    catalog: Arc<ActionCatalog>,
    slack: Option<SlackPorts>,
    runs: TaskTracker,
}

/// What posting requests in Slack takes.
pub struct SlackPorts {
    pub notifier: Arc<dyn ActionNotifier>,
    pub conversations: Arc<dyn TaskSlackConversations>,
}

/// The ports [`Actions::new`] takes beside the stores.
pub struct ActionPorts {
    pub loops: Arc<dyn LoopProvenance>,
    pub executor: Arc<dyn ActionExecutor>,
    pub catalog: Arc<ActionCatalog>,
    /// Posts requests whose Action names `approvedBy.slack`; `None` posts
    /// none.
    pub slack: Option<SlackPorts>,
}

impl Actions {
    pub fn new(
        db: DbPool,
        tasks: Arc<TaskCommands>,
        messages: Arc<MessageSendService>,
        waker: Arc<dyn SandboxWaker>,
        ports: ActionPorts,
    ) -> Self {
        Self {
            db,
            tasks,
            messages,
            waker,
            loops: ports.loops,
            executor: ports.executor,
            catalog: ports.catalog,
            slack: ports.slack,
            runs: TaskTracker::new(),
        }
    }

    /// The Actions `task_id` may request, as `ctx`.
    pub async fn available(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
    ) -> Result<Vec<ActionSpec>, ActionError> {
        let task = self.writable_task(ctx, task_id).await?;
        let mut available = Vec::new();
        for spec in self.catalog.iter() {
            if self.may_request(&task, spec).await? {
                available.push(spec.clone());
            }
        }
        Ok(available)
    }

    /// Request `req.action` from `task_id` as `ctx`. The inputs are checked
    /// against the Action's schema, and the dry run made, before any person
    /// is asked.
    pub async fn request(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        req: NewActionRequest,
    ) -> Result<Requested, ActionError> {
        let task = self.writable_task(ctx, task_id).await?;
        let spec = self
            .catalog
            .get(req.action.trim())
            .ok_or_else(|| ActionError::NotFound(format!("no Action named `{}`", req.action)))?;
        if !self.may_request(&task, spec).await? {
            let loops: Vec<String> = spec
                .requested_by
                .loops
                .iter()
                .map(ToString::to_string)
                .collect();
            return Err(ActionError::Forbidden(format!(
                "Only a task opened by the Loop {} may request `{}`.",
                loops.join(" or "),
                spec.name
            )));
        }
        let inputs = Value::Object(
            spec.validate_inputs(&req.inputs)
                .map_err(ActionError::BadRequest)?,
        );
        let reason = req.reason.trim().to_string();
        if reason.chars().count() > MAX_REASON_CHARS {
            return Err(ActionError::BadRequest(format!(
                "reason is longer than {MAX_REASON_CHARS} characters"
            )));
        }
        if let Some(row) = dao::pending_identical(&self.db, task_id, &spec.name, &inputs).await? {
            return Ok(Requested {
                request_id: row.request_id,
                reused: true,
                preview: None,
            });
        }
        let request_id = Uuid::new_v4();
        let preview = if spec.executor.dry_run() {
            let payload = payload(request_id, spec, &inputs, task_id, Approval::DryRun);
            let ran = self.executor.invoke(&spec.executor, payload).await?;
            if let Some(failure) = ran.function_error {
                return Err(ActionError::DryRunFailed(format!(
                    "{failure}: {}",
                    ran.result
                )));
            }
            Some(ran.result)
        } else {
            None
        };
        let expiry = spec.expiry_secs().map_err(ActionError::Conflict)?;
        let approval_hash = super::spec::approval_hash(&inputs, preview.as_ref());
        // No line on the card unless a post was possible: without Slack ports
        // nothing is looked up, so neither `NotPosted` nor `Unresolved` holds.
        let conversation = match (&spec.approved_by.slack, &self.slack) {
            (Some(approvals), Some(slack)) => {
                let found = conversation_for(slack, task_id, approvals).await;
                if let Err(error) = &found {
                    tracing::warn!(%error, task_id, "Could not read a Task's Slack Bindings; its Action request is not posted");
                }
                Some(found)
            }
            _ => None,
        };
        let asked = ActionRequested {
            request_id: request_id.to_string(),
            action: spec.name.clone(),
            title: spec.title.clone(),
            description: spec.description.clone(),
            inputs,
            reason,
            requested_by: ctx.user_id.clone(),
            approver_group: spec.approved_by.group.clone(),
            approval_hash,
            preview: preview.clone(),
            expires_at: Utc::now() + Duration::seconds(expiry),
            slack: conversation.as_ref().map(|to| match to {
                Ok(Some(SlackConversation {
                    thread_ts: Some(_), ..
                })) => ActionSlackPost::InThread,
                Ok(Some(_)) => ActionSlackPost::InChannel,
                Ok(None) => ActionSlackPost::NotPosted,
                Err(_) => ActionSlackPost::Unresolved,
            }),
        };
        dao::create_request(
            &self.db,
            task_id,
            &dao::NewRequest {
                requested_by_loop: task.loop_id.as_deref(),
            },
            &asked,
        )
        .await?;
        if let Some(Ok(Some(to))) = &conversation {
            self.post_notice(request_id, to).await;
        }
        Ok(Requested {
            request_id,
            reused: false,
            preview,
        })
    }

    /// The request `request_id` made from `task_id`, for `ctx` who can read
    /// that Task.
    pub async fn status(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        request_id: Uuid,
    ) -> Result<RequestStatus, ActionError> {
        self.tasks
            .find_by_id(task_id, ctx)
            .await?
            .ok_or_else(|| ActionError::TaskNotFound(task_id.to_string()))?;
        let row = self.request_of(task_id, request_id).await?;
        Ok(RequestStatus {
            request_id: row.request_id,
            action: row.action,
            status: row.status,
            inputs: row.inputs.0,
            expires_at: row.expires_at,
            answered_by_login: row.answered_by_login,
            answered_via: row.answered_via,
            invocation_id: row.invocation_id,
            result: row.result.map(|json| json.0),
            error: row.error,
        })
    }

    /// Answer a request as `viewer`, signed in as `login`. The first valid
    /// answer wins; an approval's run starts in the background.
    ///
    /// A member of `approvedBy.group` answers without reading the Task, which a
    /// Loop's often hides from every responder but an admin; anyone else needs
    /// to read it.
    pub async fn answer(
        self: &Arc<Self>,
        viewer: &ScopeContext,
        login: &str,
        requester_task_id: &str,
        answer: ActionAnswer<'_>,
    ) -> Result<(), ActionError> {
        let ActionAnswer {
            request_id,
            shown_hash,
            approve,
            surface,
            posted,
        } = answer;
        if matches!(viewer.clearance, Clearance::Sandbox(_)) {
            return Err(ActionError::Forbidden(
                "Only a person can answer an Action request.".to_string(),
            ));
        }
        let row = dao::find_request(&self.db, request_id)
            .await?
            .filter(|row| row.requester_task_id == requester_task_id);
        let spec = row.as_ref().and_then(|row| self.catalog.get(&row.action));
        let member = spec.is_some_and(|spec| self.catalog.may_approve(spec, login));
        // A non-member who cannot read the Task learns nothing of its requests.
        if !member {
            self.tasks
                .find_by_id(requester_task_id, viewer)
                .await?
                .ok_or_else(|| ActionError::TaskNotFound(requester_task_id.to_string()))?;
        }
        let row = row.ok_or_else(|| ActionError::RequestNotFound(request_id.to_string()))?;
        if row.status != "pending" {
            return Err(ActionError::AlreadyAnswered);
        }
        let spec = spec.ok_or_else(|| {
            ActionError::Conflict(format!(
                "`{}` is no longer an Action this deployment offers.",
                row.action
            ))
        })?;
        if !member {
            return Err(ActionError::Forbidden(format!(
                "Only a member of `{}` may answer a `{}` request.",
                spec.approved_by.group, spec.name
            )));
        }
        if shown_hash != row.approval_hash {
            return Err(ActionError::Conflict(
                "The card you answered does not show this request's inputs and dry run, \
                 so the answer was not taken."
                    .to_string(),
            ));
        }
        if posted.is_some_and(|clicked| row.posted().as_ref() != Some(clicked)) {
            return Err(ActionError::Conflict(
                "That message is not where this request was posted, so the answer was not taken."
                    .to_string(),
            ));
        }
        let answered = ActionAnswered {
            request_id: request_id.to_string(),
            outcome: if approve {
                ActionOutcome::Approved
            } else {
                ActionOutcome::Declined
            },
            answered_by: Some(viewer.user_id.clone()),
            answered_by_login: Some(login.to_string()),
            surface: Some(surface.to_string()),
        };
        if !approve {
            if !dao::close_pending(&self.db, &row, &answered).await? {
                return Err(ActionError::AlreadyAnswered);
            }
            self.refresh_notice(request_id).await;
            let text = format!(
                "{login} declined your request to run `{}` (request {request_id}).",
                row.action
            );
            self.tell(&row, &text, Some(login), &viewer.user_id).await;
            return Ok(());
        }
        // Helm may have narrowed the schema since the request was made.
        let inputs = row.inputs.0.as_object().cloned().unwrap_or_default();
        spec.validate_inputs(&inputs).map_err(|e| {
            ActionError::Conflict(format!(
                "The request's inputs no longer meet the Action's schema: {e}"
            ))
        })?;
        match dao::start_run(&self.db, &row, spec.concurrency, &answered).await? {
            Ok(()) => {}
            Err(NotStarted::Busy) => {
                return Err(ActionError::Busy(format!(
                    "`{}` already has {} run(s) in flight; approve again once one finishes.",
                    spec.name, spec.concurrency
                )));
            }
            Err(NotStarted::Closed) => {
                self.expire(&row).await?;
                return Err(ActionError::AlreadyAnswered);
            }
        }
        let this = Arc::clone(self);
        let spec = spec.clone();
        let login = login.to_string();
        let surface = surface.to_string();
        let approver = viewer.user_id.clone();
        self.runs.spawn(async move {
            // Before the run, so its end cannot be overwritten by this.
            this.refresh_notice(request_id).await;
            let approval = Approval::Approved {
                login: &login,
                surface: &surface,
            };
            this.run(row, &spec, approval, &approver).await;
        });
        Ok(())
    }

    /// Expire pending requests past their `expiresAfter`, and fail runs whose
    /// replica stopped, telling each requesting Task.
    pub async fn sweep(&self) -> Result<(), ActionError> {
        for row in dao::due_expiries(&self.db, SWEEP_BATCH).await? {
            self.expire(&row).await?;
        }
        for row in dao::stale_runs(&self.db, STALE_RUN_SECS, SWEEP_BATCH).await? {
            let finished = ActionFinished {
                request_id: row.request_id.to_string(),
                outcome: ActionRunOutcome::Failed,
                invocation_id: None,
                result: None,
                error: Some(
                    "The run's outcome is unknown: the backend stopped while it ran.".to_string(),
                ),
            };
            self.finish(&row, finished, "").await?;
        }
        Ok(())
    }

    /// Run `work` beside the runs, so [`Self::drain`] waits for it too.
    pub fn track(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        self.runs.spawn(work);
    }

    /// Wait for runs in flight, for shutdown.
    pub async fn drain(&self) {
        self.runs.close();
        self.runs.wait().await;
    }

    async fn run(
        &self,
        row: RequestRow,
        spec: &ActionSpec,
        approval: Approval<'_>,
        approver: &str,
    ) {
        let mut payload = payload(
            row.request_id,
            spec,
            &row.inputs.0,
            &row.requester_task_id,
            approval,
        );
        payload["approved_hash"] = Value::from(row.approval_hash.as_str());
        payload["preview"] = row
            .preview
            .as_ref()
            .map_or(Value::Null, |json| json.0.clone());
        let finished = match self.executor.invoke(&spec.executor, payload).await {
            Ok(Invocation {
                invocation_id,
                result,
                function_error,
            }) => ActionFinished {
                request_id: row.request_id.to_string(),
                outcome: if function_error.is_some() {
                    ActionRunOutcome::Failed
                } else {
                    ActionRunOutcome::Succeeded
                },
                invocation_id,
                result: Some(result),
                error: function_error,
            },
            Err(error) => {
                tracing::warn!(error = %moatless_core::error::causal_chain(&error), request_id = %row.request_id, action = %row.action, "Action executor could not be invoked");
                ActionFinished {
                    request_id: row.request_id.to_string(),
                    outcome: ActionRunOutcome::Failed,
                    invocation_id: None,
                    result: None,
                    error: Some(error.message),
                }
            }
        };
        if let Err(error) = self.finish(&row, finished, approver).await {
            tracing::error!(%error, request_id = %row.request_id, "An Action ran but its result was not recorded");
        }
    }

    async fn finish(
        &self,
        row: &RequestRow,
        finished: ActionFinished,
        sent_by: &str,
    ) -> Result<(), ActionError> {
        if !dao::finish(&self.db, row, &finished).await? {
            return Ok(());
        }
        self.refresh_notice(row.request_id).await;
        let mut text = format!(
            "`{}` {} (request {}).",
            row.action, finished.outcome, row.request_id
        );
        if let Some(error) = &finished.error {
            text.push_str("\n\nError: ");
            text.push_str(error);
        }
        if let Some(result) = &finished.result {
            let pretty =
                serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
            text.push_str("\n\nThe executor's result, as data:\n\n");
            text.push_str(&moatless_types::untrusted::wrap(
                "action-result",
                &format!("action {}", row.action),
                &pretty,
            ));
        }
        self.tell(row, &text, None, sent_by).await;
        Ok(())
    }

    async fn expire(&self, row: &RequestRow) -> Result<(), ActionError> {
        let answered = ActionAnswered {
            request_id: row.request_id.to_string(),
            outcome: ActionOutcome::Expired,
            answered_by: None,
            answered_by_login: None,
            surface: None,
        };
        if dao::close_pending(&self.db, row, &answered).await? {
            self.refresh_notice(row.request_id).await;
            let text = format!(
                "Nobody answered your request to run `{}` (request {}) in time, so it expired. \
                 Request it again if it is still needed.",
                row.action, row.request_id
            );
            self.tell(row, &text, None, "").await;
        }
        Ok(())
    }

    /// Post the new request `request_id` in `to` and record the message.
    /// Failures are logged and change nothing: the card in the Task's thread
    /// still answers it.
    async fn post_notice(&self, request_id: Uuid, to: &SlackConversation) {
        let Some(slack) = self.slack.as_ref() else {
            return;
        };
        let row = match dao::find_request(&self.db, request_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, %request_id, "Could not read an Action request to post it");
                return;
            }
        };
        let notice = self.notice_of(&row);
        if row.posted().is_some() || notice.state != NoticeState::Pending {
            return;
        }
        let posted = match slack.notifier.post(to, &notice).await {
            Ok(posted) => posted,
            Err(error) => {
                tracing::warn!(%error, %request_id, channel = %to.channel, "Could not post an Action request");
                return;
            }
        };
        // An unrecorded message's clicks are refused by `answer`'s `posted`
        // check, so a lost write leaves no live button.
        match dao::set_posted(&self.db, request_id, &posted).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(%error, %request_id, "Could not record where an Action request was posted");
                return;
            }
        }
        // Answered while it was being posted: that answer's refresh found no
        // message to update.
        if let Ok(Some(now)) = dao::find_request(&self.db, request_id).await
            && now.status != row.status
            && let Err(error) = slack.notifier.update(&posted, &self.notice_of(&now)).await
        {
            tracing::warn!(%error, %request_id, "Could not update an Action request's message");
        }
    }

    /// Rewrite the message `request_id` was posted as, if any, to show where
    /// it stands. Failures are logged and change nothing.
    pub async fn refresh_notice(&self, request_id: Uuid) {
        let Some(slack) = self.slack.as_ref() else {
            return;
        };
        let row = match dao::find_request(&self.db, request_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, %request_id, "Could not read an Action request to show it");
                return;
            }
        };
        let Some(posted) = row.posted() else {
            return;
        };
        if let Err(error) = slack.notifier.update(&posted, &self.notice_of(&row)).await {
            tracing::warn!(%error, %request_id, channel = %posted.channel, "Could not update an Action request's message");
        }
    }

    fn notice_of(&self, row: &RequestRow) -> ActionNotice {
        let spec = self.catalog.get(&row.action);
        let by = || row.answered_by_login.clone().unwrap_or_default();
        let state = match row.status.as_str() {
            "pending" => NoticeState::Pending,
            "declined" => NoticeState::Declined { by: by() },
            "running" => NoticeState::Running { by: by() },
            "succeeded" => NoticeState::Succeeded { by: by() },
            "failed" => NoticeState::Failed {
                by: by(),
                error: row.error.clone(),
            },
            // `expired`, and a status this replica predates: no button.
            _ => NoticeState::Expired,
        };
        ActionNotice {
            request_id: row.request_id.to_string(),
            requester_task_id: row.requester_task_id.clone(),
            action: row.action.clone(),
            title: spec.map_or_else(|| row.action.clone(), |s| s.title.clone()),
            description: spec.map_or_else(String::new, |s| s.description.clone()),
            reason: row.reason.clone(),
            inputs: row.inputs.0.clone(),
            preview: row.preview.as_ref().map(|json| json.0.clone()),
            approval_hash: row.approval_hash.clone(),
            approver_group: spec.map_or_else(String::new, |s| s.approved_by.group.clone()),
            expires_at: row.expires_at,
            state,
        }
    }

    async fn request_of(&self, task_id: &str, request_id: Uuid) -> Result<RequestRow, ActionError> {
        dao::find_request(&self.db, request_id)
            .await?
            .filter(|row| row.requester_task_id == task_id)
            .ok_or_else(|| ActionError::RequestNotFound(request_id.to_string()))
    }

    /// Whether `task` was opened by a Loop `spec`'s `requestedBy.loops` names.
    async fn may_request(&self, task: &Task, spec: &ActionSpec) -> Result<bool, ActionError> {
        let Some(loop_id) = task.loop_id.as_deref() else {
            return Ok(false);
        };
        for named in &spec.requested_by.loops {
            if self
                .loops
                .is(loop_id, named)
                .await
                .map_err(ActionError::Store)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn writable_task(&self, ctx: &ScopeContext, task_id: &str) -> Result<Task, ActionError> {
        let task = self
            .tasks
            .find_by_id(task_id, ctx)
            .await?
            .ok_or_else(|| ActionError::TaskNotFound(task_id.to_string()))?;
        if !ctx.can_write(&task.scoped_resource(), Some(task.visibility)) {
            return Err(ActionError::Forbidden(
                "Only someone who can change this task can do that.".to_string(),
            ));
        }
        if task.status == TaskStatus::Closed {
            return Err(ActionError::Conflict(format!("Task {task_id} is closed.")));
        }
        Ok(task)
    }

    /// Send `text` to the requesting Task and wake it. What was recorded
    /// stands when this fails: the card already shows it.
    async fn tell(&self, row: &RequestRow, text: &str, author: Option<&str>, sent_by: &str) {
        let task_id = row.requester_task_id.as_str();
        let event_id = format!("action_request:{}:{}", row.request_id, text.len());
        let sent = self
            .messages
            .send_message_flow(
                task_id,
                text,
                None,
                None,
                None,
                &[],
                &[],
                true,
                ExternalOrigin {
                    event_id: Some(&event_id),
                    author,
                    ..ExternalOrigin::none()
                },
                false,
                Some(sent_by).filter(|id| !id.is_empty()),
                &[],
                None,
                crate::inbox::Delivery::Queue,
                None,
                None,
                None,
            )
            .await;
        match sent {
            Ok(Some(_)) => {
                if let Err(error) = self.waker.wake(task_id).await {
                    tracing::warn!(%error, task_id, "Failed to wake a Task about its Action request");
                }
            }
            // A redelivery, already queued.
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, task_id, "Failed to tell a Task about its Action request");
            }
        }
    }
}

/// Why the executor is invoked.
#[derive(Debug, Clone, Copy)]
enum Approval<'a> {
    /// The preview before anyone is asked.
    DryRun,
    /// A run `login` approved on `surface`.
    Approved { login: &'a str, surface: &'a str },
}

/// The Slack conversation `task_id` is bound to in one of `approvals`'
/// channels, or `None` to answer it in its Task alone. Only the Task's
/// Bindings decide it, never the request.
async fn conversation_for(
    slack: &SlackPorts,
    task_id: &str,
    approvals: &SlackApprovals,
) -> Result<Option<SlackConversation>, StoreError> {
    let held = slack.conversations.of_task(task_id).await?;
    Ok(held.into_iter().find(|conversation| {
        conversation.connection == approvals.connection
            && approvals.channels.contains(&conversation.channel)
    }))
}

/// What the executor receives. It validates `inputs` again, and on a run
/// recomputes `approved_hash` from `inputs` and the `preview` sent beside it.
fn payload(
    request_id: Uuid,
    spec: &ActionSpec,
    inputs: &Value,
    requested_by_task: &str,
    approval: Approval<'_>,
) -> Value {
    let (approved_by, surface) = match approval {
        Approval::DryRun => (None, None),
        Approval::Approved { login, surface } => (Some(login), Some(surface)),
    };
    json!({
        "request_id": request_id.to_string(),
        "action": spec.name,
        "requested_by_task": requested_by_task,
        "approved_by": approved_by,
        "surface": surface,
        "dry_run": matches!(approval, Approval::DryRun),
        "inputs": inputs,
    })
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod service_tests;

#[cfg(all(test, feature = "db-tests"))]
#[path = "service_db_tests.rs"]
mod service_db_tests;
