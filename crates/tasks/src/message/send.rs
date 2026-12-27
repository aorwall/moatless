//! Message sending orchestration — `send_message_flow` and
//! `send_tool_response_flow`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::conversation::projector::Projector;
use crate::inbox::{
    AdapterChannel, ChildOutcome, DeliveryOptions, ExternalSender, InboxContext, InboxItem,
    InboxOrigin, InboxService, NewInboxItem, QueueSlot, RecordNotice,
};
use crate::message::dao::MessageDao;
use crate::message::models::MessageType;
use crate::message::operations::Messages;
use crate::task::dao::TaskDao;
use crate::task::models::TaskPatch;
use crate::task::operations::TaskCommands;
use crate::task::schemas::{FileContextData, MessageContextInput};
use crate::task_turn::dao::TaskTurnDao;
use crate::turn_output::schema::{check_ask, check_schema};
use moatless_core::file_storage::{FileInfo, Files};
use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::SCHEDULED_ORIGIN;
use moatless_types::agent::AgentMode;

use super::contexts::message_context_input_to_row;
use super::error::MessageError;
use super::replay::{TurnReplay, fallback_replay};
use super::service::UserMessage;
use moatless_types::task::ExternalOrigin;

/// The message domain's one question of the adapter registry.
///
/// Given an inbound event: has it already been sent from here, and what ids
/// could it be stored under. Send flows read this port, never `Adapters`.
pub trait SelfEchoGuard: Send + Sync {
    /// In-memory race-window check — catches webhooks that land before
    /// `set_external_event_id` has committed.
    fn sent_recently(&self, task_id: &str, ext_id: &str) -> bool;

    /// Given an adapter name and an external id, the ids this event could be
    /// stored under — the adapter's inbound presentation aliases, or the bare
    /// id when no adapter is known.
    ///
    /// Tolerates both the prefixed format and legacy bare-int rows.
    fn candidate_ids(&self, adapter: Option<&str>, ext_id: &str) -> Vec<String>;
}

/// The ports the message-send flows read, held together so each flow is a
/// method on one value instead of a function threading `&AppState`.
pub struct MessageSendService {
    messages: Arc<dyn MessageDao>,
    tasks: Arc<dyn TaskDao>,
    task_turns: Arc<dyn TaskTurnDao>,
    files: Arc<Files>,
    self_echo: Arc<dyn SelfEchoGuard>,
    inbox: InboxService,
    /// `TASK_SPEND_LIMIT_USD`; `None` lets every send start a turn.
    spend_limit_usd: Option<f64>,
}

impl MessageSendService {
    pub(crate) fn new(
        messages: Arc<dyn MessageDao>,
        tasks: Arc<dyn TaskDao>,
        task_turns: Arc<dyn TaskTurnDao>,
        files: Arc<Files>,
        self_echo: Arc<dyn SelfEchoGuard>,
        inbox: InboxService,
        spend_limit_usd: Option<f64>,
    ) -> Self {
        Self {
            messages,
            tasks,
            task_turns,
            files,
            self_echo,
            inbox,
            spend_limit_usd,
        }
    }

    /// Refuses a person's direct send once the Task has spent its limit, so no
    /// turn starts (see [`checks_spend`]).
    async fn check_spend(
        &self,
        task_id: &str,
        origin: &ExternalOrigin<'_>,
    ) -> Result<(), MessageError> {
        let Some(limit) = self.spend_limit_usd else {
            return Ok(());
        };
        if !checks_spend(origin) {
            return Ok(());
        }
        let turns = crate::task_turn::operations::TaskTurns::new(Arc::clone(&self.task_turns));
        spend_check(limit, turns.spent_usd(task_id).await?)
    }

    /// Whether the task exists and is in `Closed` status. Fail-open on DB
    /// errors: a DB blip must not silently drop a legitimate message.
    async fn task_is_closed(&self, task_id: &str) -> bool {
        #[expect(
            clippy::disallowed_methods,
            reason = "the closed-task guard runs without a user request"
        )]
        let sys_ctx = ScopeContext::system();
        match self.tasks.find_by_id(task_id, &sys_ctx).await {
            Ok(Some(task)) => task.status == crate::task::models::TaskStatus::Closed,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(
                    task_id = %task_id,
                    error = %e,
                    "Failed to fetch task status for closed-task guard; proceeding"
                );
                false
            }
        }
    }
}

/// Fixed namespace for [`idempotent_message_id`]. Arbitrary but stable —
/// changing it would stop queued rows from deduping against their retries.
const AGENT_SEND_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0x9b1e_5c0e_4a7d_4f21_8f3a_2c6b_0d5e_7a91);

/// The message id every attempt at one send shares, so a retry lands on the
/// `message_uuid` guard of [`MessageSendService::send_message_flow`].
///
/// `key` names the send, never its text: a sender may say the same thing twice.
/// Hashed with sender and destination, so no key can claim another's message.
pub(super) fn idempotent_message_id(sender: &str, task_id: &str, key: &str) -> String {
    let name = format!("{sender}\u{1f}{task_id}\u{1f}{key}");
    uuid::Uuid::new_v5(&AGENT_SEND_NAMESPACE, name.as_bytes()).to_string()
}

/// Submits `item` and projects its Message in one transaction, so no send
/// path writes a Message itself. `None` when an item with its id exists.
pub(crate) async fn queue(
    inbox: &InboxService,
    item: NewInboxItem,
) -> Result<Option<InboxItem>, sqlx::Error> {
    let mut tx = inbox.begin().await?;
    let submitted = inbox.submit(&mut tx, item).await?;
    if let Some(item) = &submitted {
        Projector.on_inbox(&mut tx, item).await?;
    }
    tx.commit().await?;
    Ok(submitted)
}

/// Queues `item` as the one answer to `tool_use_id`. An answer equal to the one
/// it has is that answer's retry and queues nothing; any other is refused.
///
/// The Task's row is locked before the read, so two answers cannot both find
/// the question open.
async fn queue_answer(
    inbox: &InboxService,
    item: NewInboxItem,
    tool_use_id: &str,
) -> Result<(), MessageError> {
    let persist = MessageError::PersistToolResponse;
    let mut tx = inbox.begin().await.map_err(persist)?;
    inbox
        .lock_task(&mut tx, &item.task_id)
        .await
        .map_err(persist)?;
    let earlier = inbox
        .answer_to(&mut tx, &item.task_id, tool_use_id)
        .await
        .map_err(persist)?;
    if let Some(earlier) = earlier {
        return if item.options.tool_response == Some(earlier) {
            Ok(())
        } else {
            Err(MessageError::AlreadyAnswered)
        };
    }
    // No answer in the inbox, yet a plain message answered it or the agent gave
    // up on it.
    if crate::activities::dao::has_standing_outcome(&mut tx, &item.task_id, tool_use_id)
        .await
        .map_err(persist)?
    {
        return Err(MessageError::AlreadyAnswered);
    }
    if let Some(item) = inbox.submit(&mut tx, item).await.map_err(persist)? {
        Projector.on_inbox(&mut tx, &item).await.map_err(persist)?;
    }
    tx.commit().await.map_err(persist)
}

/// Who sent a message, from what its send path knows.
fn inbox_origin(origin: &ExternalOrigin<'_>, sent_by: Option<&str>) -> InboxOrigin {
    let sent_by_owned = sent_by.map(str::to_string);
    if let Some(source_task_id) = origin.source_task_id {
        return InboxOrigin::Task {
            source_task_id: source_task_id.to_string(),
            sent_by: sent_by_owned,
        };
    }
    if let (Some(adapter), Some(event_id)) = (origin.adapter, origin.event_id) {
        return InboxOrigin::Adapter {
            channel: AdapterChannel {
                adapter: adapter.to_string(),
                external_message_id: event_id.to_string(),
                subject_key: origin.subject_key.map(str::to_string),
                source_name: origin.source_name.map(str::to_string),
            },
            sender: ExternalSender {
                id: origin.sender_id.map(str::to_string),
                author: origin.author.map(str::to_string),
            },
            sent_by: sent_by_owned,
        };
    }
    match sent_by_owned {
        Some(sent_by) => InboxOrigin::User { sent_by },
        None => InboxOrigin::System,
    }
}

/// A client-owned message id, which is the inbox item's id.
fn parse_message_id(uuid: &str) -> Result<uuid::Uuid, MessageError> {
    uuid.parse()
        .map_err(|_| MessageError::BadRequest("A message id must be a UUID.".to_string()))
}

/// Queue a user message a sandbox wrote for its own Task, so an interrupted
/// turn recovers — `agent_handle.send` leaves no row for
/// `find_interrupted_turn` to see.
///
/// `None` keys `idempotency_key` on `text`, swallowing repeat `/loop` calls.
/// `Ok(None)`: already queued, or the Task is closed.
pub async fn enqueue_sandbox_message(
    messages: &Messages,
    tasks: &TaskCommands,
    task_id: &str,
    text: &str,
    idempotency_key: Option<&str>,
) -> Result<Option<String>, MessageError> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the pod authenticated as itself over gRPC"
    )]
    let sys_ctx = ScopeContext::system();

    // A closed Task is terminal, and the wake would open a turn on a
    // conversation nobody will read.
    match tasks.find_by_id(task_id, &sys_ctx).await {
        Ok(Some(task)) if task.status == crate::task::models::TaskStatus::Closed => {
            tracing::debug!(task_id, "Dropping a sandbox message for a closed task");
            return Ok(None);
        }
        Ok(_) => {}
        Err(e) => return Err(MessageError::Db(e)),
    }

    let uuid = idempotent_message_id(task_id, task_id, idempotency_key.unwrap_or(text));
    let item = NewInboxItem {
        id: parse_message_id(&uuid)?,
        task_id: task_id.to_string(),
        text: text.to_string(),
        file_ids: Vec::new(),
        // `resume: false`, deliberately: this is the last item of its batch,
        // and `enricher::build_pending_deliveries` reads the last one's `resume`
        // to decide whether the recovered turn rejoins the previous session.
        options: DeliveryOptions {
            resume: false,
            ..DeliveryOptions::default()
        },
        answers_tool_use_id: None,
        origin: InboxOrigin::Sandbox,
    };
    let Some(queued) = queue(messages.inbox(), item)
        .await
        .map_err(MessageError::PersistMessage)?
    else {
        tracing::debug!(task_id, uuid, "Sandbox message already queued");
        return Ok(None);
    };

    let now = chrono::Utc::now();
    tasks
        .update_task(
            task_id,
            &TaskPatch {
                last_message_at: Some(now),
                ..Default::default()
            },
            &sys_ctx,
        )
        .await
        .map_err(MessageError::AdvanceTaskClock)?;

    Ok(Some(queued.id.to_string()))
}

fn attached_file_ids(file_ids: &[String], contexts: &[MessageContextInput]) -> Vec<String> {
    let mut attached = Vec::new();

    for file_id in file_ids {
        if !file_id.is_empty() && !attached.contains(file_id) {
            attached.push(file_id.clone());
        }
    }

    for context in contexts {
        match context {
            MessageContextInput::File { reference_id, .. }
                if !reference_id.is_empty() && !attached.contains(reference_id) =>
            {
                attached.push(reference_id.clone());
            }
            _ => {}
        }
    }

    attached
}

/// Pair each attached id with what the store holds for it, refusing the whole
/// send when it holds nothing for one: a message that reached the sandbox with
/// an id short of its bytes would name an attachment nothing can open.
fn attachments_or_refusal(
    attached: Vec<String>,
    known: &HashMap<String, FileInfo>,
) -> Result<Vec<(String, FileContextData)>, MessageError> {
    let missing: Vec<&str> = attached
        .iter()
        .filter(|id| !known.contains_key(*id))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(MessageError::BadRequest(format!(
            "No uploaded file for {}. An attachment is an upload id, not a path: upload \
             the file first, then attach the id the upload returns.",
            missing.join(", ")
        )));
    }

    Ok(attached
        .into_iter()
        .filter_map(|id| {
            let meta = known.get(&id)?;
            let data = FileContextData {
                filename: meta.filename.clone(),
                mime_type: meta.mime_type.clone(),
                size: meta.size,
            };
            Some((id, data))
        })
        .collect())
}

impl MessageSendService {
    /// What each attached file is, in the order the send attaches them, or the
    /// refusal that names the ids the file store does not hold.
    ///
    /// The sandbox fetches every id over gRPC before the agent runs, so an id
    /// with no upload behind it arrives there as `File metadata not found` with
    /// nothing written — after the call that took it reported a send.
    pub async fn attachment_metadata(
        &self,
        file_ids: &[String],
        contexts: &[MessageContextInput],
    ) -> Result<Vec<(String, FileContextData)>, MessageError> {
        let attached = attached_file_ids(file_ids, contexts);
        if attached.is_empty() {
            return Ok(Vec::new());
        }
        let known = self
            .files
            .metadata_for(&attached)
            .await
            .map_err(MessageError::AttachmentMetadata)?;
        attachments_or_refusal(attached, &known)
    }

    /// Steer a Message sent to queue into the active turn instead. `false`
    /// when it is no longer pending: the turn it waited for has taken it. One
    /// asking for a result is refused, because the result belongs to the turn it
    /// opens.
    pub async fn steer_queued(
        &self,
        task_id: &str,
        message_uuid: &str,
    ) -> Result<bool, MessageError> {
        let id = parse_message_id(message_uuid)?;
        if self
            .inbox
            .steer(task_id, id)
            .await
            .map_err(MessageError::PersistMessage)?
        {
            return Ok(true);
        }
        let waiting = self.inbox.find(id).await?.filter(|item| {
            item.task_id == task_id
                && item.status == crate::inbox::InboxStatus::Pending
                && item.options.output_schema.is_some()
        });
        match waiting {
            Some(_) => Err(MessageError::BadRequest(
                "A message that asks for a result can't steer the current turn.".to_string(),
            )),
            None => Ok(false),
        }
    }

    /// Withdraw a Message sent with `queue` before a turn takes it. `false`
    /// when it is not one still waiting.
    pub async fn cancel_queued(
        &self,
        task_id: &str,
        message_uuid: &str,
    ) -> Result<bool, MessageError> {
        let id = parse_message_id(message_uuid)?;
        self.inbox
            .cancel_queued(task_id, id)
            .await
            .map_err(MessageError::PersistMessage)
    }

    /// Replace a waiting `queue` Message's text, and its files when `file_ids`
    /// is `Some`. `false` when it is not one still waiting. One asking for a
    /// result cannot become a slash command.
    pub async fn edit_queued(
        &self,
        task_id: &str,
        message_uuid: &str,
        text: &str,
        file_ids: Option<&[String]>,
    ) -> Result<bool, MessageError> {
        let id = parse_message_id(message_uuid)?;
        let asked = self
            .inbox
            .find(id)
            .await?
            .filter(|item| item.task_id == task_id)
            .and_then(|item| item.options.output_schema);
        if let Some(schema) = asked {
            check_ask(&schema, text).map_err(|e| MessageError::BadRequest(e.to_string()))?;
        }
        self.inbox
            .edit_queued(task_id, id, text, file_ids)
            .await
            .map_err(MessageError::PersistMessage)
    }

    /// See [`InboxService::rewrite_pending_from_subject`].
    pub(crate) async fn rewrite_pending_from_subject(
        &self,
        task_id: &str,
        adapter: &str,
        subject_key: &str,
        sender_id: &str,
        rewrite: impl FnOnce(&InboxItem) -> Option<(String, DeliveryOptions)>,
    ) -> Result<bool, MessageError> {
        self.inbox
            .rewrite_pending_from_subject(task_id, adapter, subject_key, sender_id, rewrite)
            .await
            .map_err(MessageError::PersistMessage)
    }

    /// Move a waiting `queue` Message to just before `before`, or to the end.
    /// `false` when it is not one still waiting.
    pub async fn reorder_queued(
        &self,
        task_id: &str,
        message_uuid: &str,
        before: Option<&str>,
    ) -> Result<bool, MessageError> {
        let id = parse_message_id(message_uuid)?;
        let slot = match before.map(parse_message_id).transpose()? {
            Some(before) => QueueSlot::Before(before),
            None => QueueSlot::Last,
        };
        self.inbox
            .reorder_queued(task_id, id, slot)
            .await
            .map_err(MessageError::PersistMessage)
    }

    /// Move a waiting `queue` Message ahead of every other, so the next fetch
    /// between turns opens with it. `false` when it is not one still waiting.
    pub async fn move_queued_first(
        &self,
        task_id: &str,
        message_uuid: &str,
    ) -> Result<bool, MessageError> {
        let id = parse_message_id(message_uuid)?;
        self.inbox
            .reorder_queued(task_id, id, QueueSlot::First)
            .await
            .map_err(MessageError::PersistMessage)
    }

    /// Cancel the pending Messages addressed to `task_ids`, so none of them
    /// opens a turn. Returns how many it cancelled.
    pub async fn dispose_pending(&self, task_ids: &[String]) -> Result<u64, sqlx::Error> {
        self.inbox.dispose_pending(task_ids).await
    }

    /// Whether the caller-owned id `uuid` is one this Task already took, which
    /// is a replayed frame. An id any other Message holds is refused: ids are
    /// table-wide, and the insert would write through onto a stranger's
    /// conversation.
    async fn already_sent(&self, task_id: &str, uuid: &str) -> Result<bool, MessageError> {
        let id = parse_message_id(uuid)?;
        let queued = self
            .inbox
            .find(id)
            .await
            .map_err(MessageError::DedupCheck)?
            .map(|item| item.task_id);
        let addressed = match queued {
            Some(task) => Some(task),
            // A Message sent before the inbox, or any other Message: an
            // agent's reply shares this id space.
            None => self
                .messages
                .find_by_uuid(uuid)
                .await
                .map_err(MessageError::DedupCheck)?
                .map(|existing| {
                    if existing.message_type == MessageType::User {
                        existing.task_id
                    } else {
                        String::new()
                    }
                }),
        };
        match addressed {
            None => Ok(false),
            Some(addressed) if addressed == task_id => Ok(true),
            Some(addressed) => {
                tracing::warn!(
                    task_id = %task_id,
                    uuid = %uuid,
                    addressed = %addressed,
                    "Refusing a send whose message id is already in use"
                );
                Err(MessageError::BadRequest(
                    "That message id is already in use.".to_string(),
                ))
            }
        }
    }

    /// Refuse what [`Self::send_message_flow`] would refuse of a person's
    /// `message`, writing nothing. `false` when it is a replay, already sent.
    pub(crate) async fn check_user_message(
        &self,
        task_id: &str,
        message: &UserMessage,
    ) -> Result<bool, MessageError> {
        if let Some(uuid) = message.message_uuid.as_deref()
            && self.already_sent(task_id, uuid).await?
        {
            return Ok(false);
        }
        if let Some(schema) = &message.output_schema {
            check_ask(schema, &message.text)
                .map_err(|e| MessageError::BadRequest(e.to_string()))?;
        }
        self.check_spend(task_id, &ExternalOrigin::none()).await?;
        self.attachment_metadata(&message.file_ids, &message.contexts)
            .await?;
        Ok(true)
    }

    /// The main message flow — called by message handlers, task creation, and
    /// external inbound.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per message-flow input"
    )]
    pub async fn send_message_flow(
        &self,
        task_id: &str,
        message: &str,
        model: Option<&str>,
        agent_mode: Option<&AgentMode>,
        effort: Option<&str>,
        file_ids: &[String],
        contexts: &[MessageContextInput],
        resume: bool,
        origin: ExternalOrigin<'_>,
        start_fresh: bool,
        sent_by: Option<&str>,
        // Skills the sandbox activates for this turn. Names only; the SKILL.md
        // body is resolved from disk in the pod.
        skills: &[String],
        // The Message's uuid, when the caller owns it (T3 mints one before
        // sending and keys its optimistic copy on it — a server-minted uuid
        // would leave that copy stranded), or an `idempotent_message_id` when
        // it retries. Other callers pass `None` for a fresh uuid. A client-supplied id is checked against the whole
        // table before any write — see the guard below.
        message_uuid: Option<String>,
        // Hold the Message until the active turn ends rather than steering it
        // in. See [`DeliveryOptions::queue`].
        queue: bool,
        child_outcome: Option<ChildOutcome>,
        record_notice: Option<RecordNotice>,
        // See [`DeliveryOptions::output_schema`].
        output_schema: Option<serde_json::Value>,
    ) -> Result<Option<String>, MessageError> {
        if let Some(schema) = &output_schema {
            // An adapter's text reaches the prompt behind a header, so it runs
            // no command whatever it starts with.
            let framed = origin
                .adapter
                .is_some_and(|adapter| adapter != SCHEDULED_ORIGIN);
            if framed {
                check_schema(schema)
            } else {
                check_ask(schema, message)
            }
            .map_err(|e| MessageError::BadRequest(e.to_string()))?;
        }
        // No send may persist a message or wake the agent on a closed task; a
        // person's send reopened it first (`service::send_user_message`). Inbound external sends are dropped
        // silently (backstop for the close-vs-comment race); internal/API
        // sends surface a 409 instead. `Error` tasks stay sendable to match
        // `start_task` recovery semantics.
        if self.task_is_closed(task_id).await {
            if let Some(adapter) = origin.adapter {
                tracing::debug!(
                    task_id = %task_id,
                    external_adapter = %adapter,
                    "Dropping inbound external message for closed task"
                );
                return Ok(None);
            }
            return Err(MessageError::TaskClosed(task_id.to_string()));
        }
        self.check_spend(task_id, &origin).await?;

        // Dedup: skip the insert if this external message was already
        // persisted, or is racing an outbound send's webhook — covers Slack
        // retries, redelivered webhooks, and `moat reply` self-echoes.
        if let Some(ext_id) = origin.event_id {
            // 1. In-memory race-window check — catches webhooks that land before
            //    `set_external_event_id` has committed.
            if self.self_echo.sent_recently(task_id, ext_id) {
                tracing::debug!(
                    task_id = %task_id,
                    external_event_id = %ext_id,
                    "Filtered self-echo via the in-memory own-events window"
                );
                return Ok(None);
            }

            // 2. DB check — tolerates both new prefixed format and any legacy
            //    bare-int rows written before the prefix scheme.
            let candidates = self.self_echo.candidate_ids(origin.adapter, ext_id);
            let exists = self
                .messages
                .has_any_external_event_id(task_id, &candidates)
                .await
                .map_err(MessageError::DedupCheck)?;
            if exists {
                tracing::debug!(task_id = %task_id, external_event_id = %ext_id, "Duplicate external message, skipping");
                return Ok(None);
            }
        }

        if let Some(uuid) = message_uuid.as_deref()
            && self.already_sent(task_id, uuid).await?
        {
            tracing::debug!(task_id = %task_id, uuid = %uuid, "Message already persisted; treating as sent");
            return Ok(None);
        }

        let now = chrono::Utc::now();
        let id = match message_uuid.as_deref() {
            Some(uuid) => parse_message_id(uuid)?,
            None => uuid::Uuid::new_v4(),
        };
        let attachments_meta = self.attachment_metadata(file_ids, contexts).await?;
        let normalized_file_ids: Vec<String> =
            attachments_meta.iter().map(|(id, _)| id.clone()).collect();

        // Sender-supplied contexts (preview, element) plus one per attached
        // file, so the read path surfaces uploads beside the other items.
        let mut all_contexts: Vec<MessageContextInput> = contexts
            .iter()
            .filter(|context| !matches!(context, MessageContextInput::File { .. }))
            .cloned()
            .collect();
        for (file_id, data) in attachments_meta {
            all_contexts.push(MessageContextInput::File {
                reference_id: file_id,
                data,
            });
        }

        // `text` is what the person wrote, and only that. The preview URL, the
        // selected element, the attribution and the attachments are rebuilt
        // from their own fields on the way to the agent
        // (`enricher::build_pending_content_blocks`).
        let item = NewInboxItem {
            id,
            task_id: task_id.to_string(),
            text: message.to_string(),
            file_ids: normalized_file_ids,
            options: DeliveryOptions {
                model: model.map(str::to_string),
                agent_mode: agent_mode.map(|m| m.as_str().to_string()),
                effort: effort.map(str::to_string),
                skills: skills.to_vec(),
                resume,
                start_fresh,
                contexts: all_contexts
                    .iter()
                    .map(|context| InboxContext::from(&message_context_input_to_row(context)))
                    .collect(),
                tool_response: None,
                agent_fallback: false,
                queue: queue || output_schema.is_some(),
                output_schema,
                child_outcome,
                record_notice,
            },
            answers_tool_use_id: None,
            origin: inbox_origin(&origin, sent_by),
        };
        let Some(queued) = self::queue(&self.inbox, item)
            .await
            .map_err(MessageError::PersistMessage)?
        else {
            tracing::debug!(task_id = %task_id, %id, "Message already queued");
            return Ok(None);
        };

        tracing::info!(task_id = %task_id, "Message persisted");

        // Advance the conversation clock: the persisted pending row is the
        // reconciler's durable wake input after idle/user stops. Sandbox
        // intent is written only by lifecycle, never here.
        #[expect(
            clippy::disallowed_methods,
            reason = "conversation-clock bookkeeping, not an access check"
        )]
        let sys_ctx = ScopeContext::system();
        self.tasks
            .update_task(
                task_id,
                &TaskPatch {
                    last_message_at: Some(now),
                    model: model.map(std::string::ToString::to_string),
                    ..Default::default()
                },
                &sys_ctx,
            )
            .await
            .map_err(MessageError::AdvanceTaskClock)?;

        Ok(Some(queued.id.to_string()))
    }

    /// The item that re-runs `turn_number` on the other agent, from the items
    /// it delivered. See [`fallback_replay`].
    pub async fn turn_replay(
        &self,
        task_id: &str,
        turn_number: i32,
    ) -> Result<Option<TurnReplay>, MessageError> {
        let items = self.inbox.delivered_in_turn(task_id, turn_number).await?;
        Ok(fallback_replay(task_id, turn_number, &items))
    }

    /// Queue `replay`; `false` when a redelivered event already queued it.
    pub async fn queue_replay(&self, replay: TurnReplay) -> Result<bool, MessageError> {
        if self.task_is_closed(&replay.item.task_id).await {
            return Err(MessageError::TaskClosed(replay.item.task_id));
        }
        let queued = queue(&self.inbox, replay.item)
            .await
            .map_err(MessageError::PersistMessage)?;
        Ok(queued.is_some())
    }

    /// Persist an error result message visible in the chat.
    ///
    /// Used when the message was saved but a subsequent operation (e.g. sandbox
    /// start) failed. Fire-and-forget: logs failure but never propagates it.
    pub async fn persist_error_result(&self, task_id: &str, error_text: &str) {
        let turn_number = match self.task_turns.latest_turn_number(task_id).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(task_id, error = %e, "Failed to read current turn number for error result");
                None
            }
        };
        if let Err(e) = self
            .messages
            .append_error_result(task_id, turn_number, error_text)
            .await
        {
            tracing::error!(task_id = %task_id, error = %e, "Failed to persist error result message");
        }
    }
}

/// Refuses a turn once `spent` reaches `limit`.
/// Whether a send is a person's direct one, which the spend limit refuses. A
/// send with an adapter, a source task or an event id is deliberately not
/// refused: its caller logs or retries the error rather than telling a person,
/// so the message would be lost.
fn checks_spend(origin: &ExternalOrigin<'_>) -> bool {
    origin.adapter.is_none() && origin.source_task_id.is_none() && origin.event_id.is_none()
}

fn spend_check(limit: f64, spent: f64) -> Result<(), MessageError> {
    if spent >= limit {
        return Err(MessageError::SpendLimit { spent, limit });
    }
    Ok(())
}

/// The question and the answer, as one thing to say to an agent that has
/// forgotten asking.
///
/// `asked` is `None` when the call's stored input row is gone; only the answer
/// survives then — partial, but better than nothing.
fn restate(
    tool_name: &str,
    asked: Option<&serde_json::Value>,
    answer: &serde_json::Value,
) -> String {
    use std::fmt::Write as _;

    let mut text = String::new();
    if tool_name == crate::activities::mapping::PLAN_TOOL {
        let approved = answer.get("approved").and_then(serde_json::Value::as_bool) == Some(true);
        if let Some(plan) = asked
            .and_then(|input| input.get("plan"))
            .and_then(serde_json::Value::as_str)
        {
            let _ = writeln!(text, "You proposed this plan:\n\n{plan}\n");
        }
        if approved {
            text.push_str("The plan is approved. Carry it out.");
            return text;
        }
        text.push_str("The plan is rejected.");
        if let Some(feedback) = answer
            .get("feedback")
            .and_then(serde_json::Value::as_str)
            .filter(|feedback| !feedback.trim().is_empty())
        {
            let _ = write!(text, " Feedback: {feedback}");
        }
        return text;
    }

    let answers = answer.get("answers").and_then(serde_json::Value::as_object);
    let asked_questions = asked
        .and_then(|input| input.get("questions"))
        .and_then(serde_json::Value::as_array);
    text.push_str("You asked, and the answer is:\n");
    match answers {
        Some(answers) if !answers.is_empty() => {
            for (question, given) in answers {
                let _ = writeln!(
                    text,
                    "\n- {question}\n  {}",
                    given.as_str().unwrap_or_default()
                );
            }
        }
        // Nothing keyed by question. Say what was asked so the agent can ask
        // again rather than proceed on an answer it cannot read.
        _ => {
            for question in asked_questions.into_iter().flatten() {
                if let Some(text_of) = question.get("question").and_then(serde_json::Value::as_str)
                {
                    let _ = writeln!(text, "\n- {text_of}\n  (no answer given)");
                }
            }
        }
    }
    text
}

impl MessageSendService {
    /// Send a tool response (`AskUserQuestion` / `ExitPlanMode`).
    ///
    /// Writes the answer twice: structured for a run still parked on the call,
    /// and restated for a resumed session, whose CLI dropped the question.
    /// `source_task_id` is the Task whose agent answered, `None` for a person.
    /// One question takes one answer: see [`queue_answer`].
    pub async fn send_tool_response_flow(
        &self,
        task_id: &str,
        tool_use_id: &str,
        tool_name: &str,
        tool_response: Option<&serde_json::Value>,
        source_task_id: Option<&str>,
        sent_by: Option<&str>,
    ) -> Result<(), MessageError> {
        // Same closed-task guard as `send_message_flow`. Tool responses only
        // arrive via the HTTP handler, so a closed task always surfaces the 409.
        if self.task_is_closed(task_id).await {
            return Err(MessageError::TaskClosed(task_id.to_string()));
        }

        let answer = tool_response.cloned().unwrap_or(serde_json::Value::Null);
        // The question as it was asked, off the call's own stored input.
        let asked = self
            .messages
            .find_tool_call(task_id, tool_use_id)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(task_id, tool_use_id, %error, "Could not read the call being answered");
                None
            })
            .map(|call| call.tool_input);
        let response_text = restate(tool_name, asked.as_ref(), &answer);
        let mut structured = serde_json::Map::new();
        structured.insert("toolUseId".into(), tool_use_id.into());
        structured.insert("toolName".into(), tool_name.into());
        for (key, value) in answer.as_object().into_iter().flatten() {
            structured.insert(key.clone(), value.clone());
        }

        // The Projector settles the call this answers, from `tool_response`.
        let item = NewInboxItem {
            id: uuid::Uuid::new_v4(),
            task_id: task_id.to_string(),
            text: response_text,
            file_ids: Vec::new(),
            options: DeliveryOptions {
                tool_response: Some(serde_json::Value::Object(structured)),
                ..DeliveryOptions::default()
            },
            answers_tool_use_id: Some(tool_use_id.to_string()),
            origin: match (source_task_id, sent_by) {
                (Some(source_task_id), sent_by) => InboxOrigin::Task {
                    source_task_id: source_task_id.to_string(),
                    sent_by: sent_by.map(str::to_string),
                },
                (None, Some(sent_by)) => InboxOrigin::User {
                    sent_by: sent_by.to_string(),
                },
                (None, None) => InboxOrigin::System,
            },
        };
        queue_answer(&self.inbox, item, tool_use_id).await?;

        tracing::info!(task_id = %task_id, tool_use_id = %tool_use_id, "Tool response sent");

        Ok(())
    }
}

/// Settle the interactive call that an ordinary chat message answered.
///
/// A plain message carries no tool response, so nothing settles the call
/// like `send_tool_response_flow` does, leaving it `in_progress` forever;
/// this writes the same outcome (freeform text, or a plan rejection) keyed
/// on the answering message, so a redelivered ack is idempotent.
pub async fn settle_answered_prompt(
    messages: &crate::message::operations::Messages,
    task_id: &str,
    tool_use_id: &str,
    carrier_uuid: &str,
) {
    use crate::activities::mapping::{PLAN_TOOL, QUESTION_TOOL};

    let call = match messages.find_tool_call(task_id, tool_use_id).await {
        Ok(Some(call)) => call,
        Ok(None) => {
            // The block carrying the call has not reached the backend. An
            // outcome would settle nothing, and the panel it would close does
            // not exist either.
            tracing::warn!(task_id, tool_use_id, "Answered call has no stored row");
            return;
        }
        Err(error) => {
            tracing::warn!(task_id, tool_use_id, %error, "Could not read the answered call");
            return;
        }
    };
    if call.is_error.is_some() {
        return;
    }

    let text = match messages.find_by_uuid(carrier_uuid).await {
        Ok(Some(msg)) => msg.message_text.unwrap_or_default(),
        Ok(None) => String::new(),
        Err(error) => {
            tracing::warn!(task_id, carrier_uuid, %error, "Could not read the answer");
            String::new()
        }
    };

    let answer = match call.tool_name.as_str() {
        QUESTION_TOOL => serde_json::json!({ "response": text }),
        PLAN_TOOL => serde_json::json!({ "approved": false, "feedback": text }),
        other => {
            tracing::warn!(
                task_id,
                tool_use_id,
                other,
                "Not a call a message can answer"
            );
            return;
        }
    };

    let Ok(item) = carrier_uuid.parse::<uuid::Uuid>() else {
        tracing::warn!(task_id, carrier_uuid, "Answer carrier is not an inbox item");
        return;
    };
    let settled = async {
        let mut tx = messages.inbox().begin().await?;
        Projector
            .on_answer(&mut tx, task_id, item, tool_use_id, &answer)
            .await?;
        tx.commit().await
    };
    if let Err(error) = settled.await {
        tracing::warn!(task_id, tool_use_id, %error, "Could not settle the answered call");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_task_at_its_spend_limit_starts_no_turn() {
        assert!(spend_check(5.0, 4.99).is_ok());
        let refusal = spend_check(5.0, 7.25).unwrap_err();
        assert!(matches!(refusal, MessageError::SpendLimit { .. }));
        assert_eq!(
            refusal.to_string(),
            "This task has spent $7.25 of its $5.00 limit (TASK_SPEND_LIMIT_USD)"
        );
        assert!(spend_check(5.0, 5.0).is_err());
    }

    #[test]
    fn only_a_persons_direct_send_is_refused_at_the_spend_limit() {
        assert!(checks_spend(&ExternalOrigin::none()));
        for origin in [
            ExternalOrigin {
                source_task_id: Some("child"),
                ..ExternalOrigin::none()
            },
            ExternalOrigin {
                adapter: Some("slack"),
                ..ExternalOrigin::none()
            },
            ExternalOrigin {
                event_id: Some("secret_request:1"),
                ..ExternalOrigin::none()
            },
        ] {
            assert!(!checks_spend(&origin), "{origin:?}");
        }
    }

    #[test]
    fn a_retry_keeps_its_message_id() {
        let first = idempotent_message_id("child", "parent", "run-1");
        assert_eq!(first, idempotent_message_id("child", "parent", "run-1"));
        assert!(uuid::Uuid::parse_str(&first).is_ok());
    }

    #[test]
    fn a_message_id_differs_by_key_sender_and_destination() {
        let base = idempotent_message_id("child", "parent", "run-1");
        assert_ne!(base, idempotent_message_id("child", "parent", "run-2"));
        assert_ne!(base, idempotent_message_id("other", "parent", "run-1"));
        assert_ne!(base, idempotent_message_id("child", "elsewhere", "run-1"));
        // The unit separator keeps field boundaries unambiguous.
        assert_ne!(
            idempotent_message_id("a", "bc", "d"),
            idempotent_message_id("ab", "c", "d")
        );
    }

    fn upload(file_id: &str, filename: &str) -> (String, FileInfo) {
        (
            file_id.to_string(),
            FileInfo {
                file_id: file_id.to_string(),
                filename: filename.to_string(),
                mime_type: "text/markdown".to_string(),
                size: 42,
            },
        )
    }

    #[test]
    fn an_attachment_is_described_by_what_the_store_holds_for_it() {
        let known = HashMap::from([upload("file-1", "brief.md")]);

        let described = attachments_or_refusal(vec!["file-1".to_string()], &known)
            .expect("the store holds this one");

        assert_eq!(described.len(), 1);
        assert_eq!(described[0].0, "file-1");
        assert_eq!(described[0].1.filename, "brief.md");
        assert_eq!(described[0].1.size, 42);
    }

    /// `--context-file` passed a repo path as an attachment id, and the send
    /// took it: the child task reported `File metadata not found` and got
    /// nothing, long after the create that accepted the flag reported success.
    #[test]
    fn an_attachment_with_no_upload_behind_it_is_refused_by_name() {
        let known = HashMap::from([upload("file-1", "brief.md")]);

        let error = attachments_or_refusal(
            vec![
                "file-1".to_string(),
                "docs/implementation-context.md".to_string(),
            ],
            &known,
        )
        .expect_err("a path is not an upload id");

        match error {
            MessageError::BadRequest(reason) => {
                assert!(
                    reason.contains("docs/implementation-context.md"),
                    "{reason}"
                );
                assert!(!reason.contains("file-1"), "{reason}");
            }
            other => panic!("expected a refusal the caller can act on, got {other:?}"),
        }
    }

    #[test]
    fn attached_file_ids_include_file_context_references() {
        let contexts = vec![MessageContextInput::File {
            reference_id: "ctx-file".to_string(),
            data: FileContextData {
                filename: "screenshot.png".to_string(),
                mime_type: "image/png".to_string(),
                size: 128,
            },
        }];

        assert_eq!(attached_file_ids(&[], &contexts), vec!["ctx-file"]);
    }

    #[test]
    fn attached_file_ids_dedupe_explicit_and_context_references() {
        let explicit = vec!["explicit-file".to_string(), "ctx-file".to_string()];
        let contexts = vec![
            MessageContextInput::File {
                reference_id: "ctx-file".to_string(),
                data: FileContextData::default(),
            },
            MessageContextInput::PreviewUrl {
                reference_id: "preview".to_string(),
                data: crate::task::schemas::PreviewUrlContextData {
                    path: "/".to_string(),
                    url: None,
                },
            },
        ];

        assert_eq!(
            attached_file_ids(&explicit, &contexts),
            vec!["explicit-file", "ctx-file"]
        );
    }

    /// A resumed session has no memory of having asked: the CLI drops an
    /// unanswered call on resume and the text around it with it. So the answer
    /// travels with the question restated around it.
    #[test]
    fn an_answer_carries_the_question_it_answers() {
        let asked = json!({ "questions": [{ "question": "Which store?" }] });
        let text = restate(
            crate::activities::mapping::QUESTION_TOOL,
            Some(&asked),
            &json!({ "answers": { "Which store?": "Postgres" } }),
        );
        assert!(text.contains("Which store?"), "{text}");
        assert!(text.contains("Postgres"), "{text}");
    }

    /// The call's row is gone. Only the answer survives, which is still better
    /// than nothing said at all.
    #[test]
    fn an_answer_to_a_call_no_longer_stored_still_says_what_was_answered() {
        let text = restate(
            crate::activities::mapping::QUESTION_TOOL,
            None,
            &json!({ "answers": { "Which store?": "Postgres" } }),
        );
        assert!(text.contains("Which store?"), "{text}");
        assert!(text.contains("Postgres"), "{text}");
    }

    /// An answer nothing can be read out of asks again rather than letting the
    /// agent proceed on one it cannot read.
    #[test]
    fn an_unreadable_answer_restates_the_question_unanswered() {
        let asked = json!({ "questions": [{ "question": "Which store?" }] });
        let text = restate(
            crate::activities::mapping::QUESTION_TOOL,
            Some(&asked),
            &json!({}),
        );
        assert!(text.contains("Which store?"), "{text}");
        assert!(text.contains("no answer given"), "{text}");
    }

    #[test]
    fn an_approved_plan_is_restated_and_approved() {
        let asked = json!({ "plan": "1. Do the thing" });
        let text = restate(
            crate::activities::mapping::PLAN_TOOL,
            Some(&asked),
            &json!({ "approved": true }),
        );
        assert!(text.contains("1. Do the thing"), "{text}");
        assert!(text.contains("approved"), "{text}");
    }

    /// "No, use the second approach" is a rejection *and* the reason for it —
    /// the agent needs both to plan again.
    #[test]
    fn a_rejected_plan_carries_the_feedback_that_rejected_it() {
        let text = restate(
            crate::activities::mapping::PLAN_TOOL,
            Some(&json!({ "plan": "1. Do the thing" })),
            &json!({ "approved": false, "feedback": "use the second approach" }),
        );
        assert!(text.contains("rejected"), "{text}");
        assert!(text.contains("use the second approach"), "{text}");
    }

    /// Absent `approved` is not approval.
    #[test]
    fn a_verdict_that_says_nothing_is_not_an_approval() {
        let text = restate(
            crate::activities::mapping::PLAN_TOOL,
            None,
            &serde_json::Value::Null,
        );
        assert!(text.contains("rejected"), "{text}");
    }
}

#[cfg(all(test, feature = "db-tests"))]
mod db_tests {
    use super::*;
    use crate::task::test_support::seed_bare_task;
    use serde_json::json;
    use sqlx::PgPool;

    struct NoEcho;

    impl SelfEchoGuard for NoEcho {
        fn sent_recently(&self, _task_id: &str, _ext_id: &str) -> bool {
            false
        }
        fn candidate_ids(&self, _adapter: Option<&str>, ext_id: &str) -> Vec<String> {
            vec![ext_id.to_string()]
        }
    }

    pub(super) fn sender(pool: &PgPool) -> MessageSendService {
        MessageSendService::new(
            Arc::new(crate::message::dao::PgMessageDao(pool.clone())),
            Arc::new(crate::task::dao::store_over(pool)),
            Arc::new(crate::task_turn::dao::PgTaskTurnDao(pool.clone())),
            moatless_core::file_storage::test_support::files_from(vec![]),
            Arc::new(NoEcho),
            InboxService::new(pool.clone()),
            None,
        )
    }

    /// `parent` telling `child` to "continue", under the id a retry would reuse.
    async fn send_continue(
        send: &MessageSendService,
        message_uuid: Option<String>,
    ) -> Option<String> {
        send.send_message_flow(
            "child",
            "continue",
            None,
            None,
            None,
            &[],
            &[],
            true,
            ExternalOrigin {
                source_task_id: Some("parent"),
                ..ExternalOrigin::none()
            },
            false,
            Some("user-1"),
            &[],
            message_uuid,
            false,
            None,
            None,
            None,
        )
        .await
        .expect("send")
    }

    /// An agent says "continue" again after the first one was answered.
    #[sqlx::test]
    async fn an_agent_can_send_the_same_text_twice(pool: PgPool) {
        for task in ["parent", "child"] {
            seed_bare_task(&pool, task, "open").await;
        }
        let send = sender(&pool);

        let first = send_continue(&send, None).await;
        sqlx::query(
            "UPDATE task_inbox SET status = 'delivered', delivered_at = now(), turn_number = 1",
        )
        .execute(&pool)
        .await
        .expect("deliver the first");
        let second = send_continue(&send, None).await;

        assert!(first.is_some() && second.is_some() && first != second);
    }

    #[sqlx::test]
    async fn a_retried_agent_send_queues_once(pool: PgPool) {
        for task in ["parent", "child"] {
            seed_bare_task(&pool, task, "open").await;
        }
        let send = sender(&pool);
        let id = || Some(idempotent_message_id("parent", "child", "run-1"));

        assert!(send_continue(&send, id()).await.is_some());
        assert!(send_continue(&send, id()).await.is_none());
    }

    /// The loss this closes: a pod that wakes its agent through the agent
    /// handle alone leaves no row, so a replacement never sees the turn it
    /// opened.
    ///
    /// Acknowledging the queued row stamps the session and turn
    /// `find_interrupted_turn` selects on.
    #[sqlx::test]
    async fn a_queued_wake_becomes_a_recoverable_interrupted_turn(pool: PgPool) {
        seed_bare_task(&pool, "t1", "open").await;
        let graph = crate::compose::task_graph(pool.clone());
        let messages = graph.messages();
        let tasks = graph.tasks();

        let uuid =
            enqueue_sandbox_message(&messages, &tasks, "t1", "<sandbox-restart-note>hi", None)
                .await
                .expect("enqueue")
                .expect("a fresh wake is queued");
        let item = messages
            .inbox()
            .find(uuid.parse().expect("an item id"))
            .await
            .expect("query")
            .expect("the wake's item");
        assert_eq!(item.origin, crate::inbox::InboxOrigin::Sandbox);
        assert!(
            messages.find_by_uuid(&uuid).await.expect("query").is_none(),
            "nobody said the wake, so no Message shows it"
        );

        // Resending the same text is the retry of a call the pod could not
        // confirm; it must collapse onto the first row, not open a second turn.
        assert!(
            enqueue_sandbox_message(&messages, &tasks, "t1", "<sandbox-restart-note>hi", None)
                .await
                .expect("enqueue")
                .is_none()
        );

        messages
            .acknowledge_messages(
                "t1",
                &[uuid],
                &crate::inbox::RunStamp {
                    run_id: Some("run-7".to_string()),
                    session_id: "sess-1".to_string(),
                    turn_number: 7,
                },
            )
            .await
            .expect("acknowledge");
        // The acknowledging run allocated the turn before the ack stamped it.
        sqlx::query(
            "INSERT INTO task_turns (task_id, turn_number, status) VALUES ('t1', 7, 'active')",
        )
        .execute(&pool)
        .await
        .expect("allocate the turn");

        let turn = messages
            .find_interrupted_turn("t1")
            .await
            .expect("query")
            .expect("the wake's turn is recoverable");
        assert_eq!(turn.turn_number, 7);
    }

    /// Without the Task, a reader takes a structured answer for a person's.
    #[sqlx::test]
    async fn a_structured_answer_records_the_task_that_gave_it(pool: PgPool) {
        for task in ["asker", "answerer"] {
            seed_bare_task(&pool, task, "open").await;
        }
        let send = sender(&pool);
        for (call, source) in [("by-task", Some("answerer")), ("by-person", None)] {
            send.send_tool_response_flow(
                "asker",
                call,
                crate::activities::mapping::QUESTION_TOOL,
                Some(&json!({ "answers": { "Which store?": "Postgres" } })),
                source,
                Some("user-1"),
            )
            .await
            .expect("send the answer");
        }

        let sources: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT answers_tool_use_id, source_task_id FROM task_inbox \
             WHERE task_id = 'asker' ORDER BY answers_tool_use_id",
        )
        .fetch_all(&pool)
        .await
        .expect("read the inbox");
        assert_eq!(
            sources,
            [
                ("by-person".to_string(), None),
                ("by-task".to_string(), Some("answerer".to_string())),
            ]
        );
    }

    /// A closed Task is terminal, so the wake would open a turn on a
    /// conversation nobody will read.
    #[sqlx::test]
    async fn a_closed_task_refuses_the_wake(pool: PgPool) {
        seed_bare_task(&pool, "t1", "closed").await;
        let graph = crate::compose::task_graph(pool.clone());
        let queued = enqueue_sandbox_message(&graph.messages(), &graph.tasks(), "t1", "hi", None)
            .await
            .expect("enqueue");
        assert!(queued.is_none());
    }

    /// A `/loop` tick repeats its prompt verbatim, so keying the dedup on the
    /// text would queue the first tick and silently swallow every one after it.
    #[sqlx::test]
    async fn identical_texts_under_distinct_keys_each_open_a_turn(pool: PgPool) {
        seed_bare_task(&pool, "t1", "open").await;
        let graph = crate::compose::task_graph(pool.clone());
        let (messages, tasks) = (graph.messages(), graph.tasks());

        let first = enqueue_sandbox_message(&messages, &tasks, "t1", "tick", Some("job-1"))
            .await
            .expect("enqueue");
        let second = enqueue_sandbox_message(&messages, &tasks, "t1", "tick", Some("job-2"))
            .await
            .expect("enqueue");
        assert!(first.is_some() && second.is_some() && first != second);

        // The same key twice is one job's retry, and still collapses.
        assert!(
            enqueue_sandbox_message(&messages, &tasks, "t1", "tick", Some("job-1"))
                .await
                .expect("enqueue")
                .is_none()
        );
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "answer_db_tests.rs"]
mod answer_db_tests;
