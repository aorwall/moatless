use moatless_api_schemas::adapters::{
    AdapterSendRequest, AdapterSendResponse, OpenTaskRoomRequest, OpenTaskRoomResponse,
};
use moatless_api_schemas::user::{SendDmRequest, SendDmResponse};

use super::access::{ensure_task_access_only, ensure_task_access_with};
use moatless_access::{Names, Operation, Place};
use moatless_adapter_model::binding::BindScope;
use moatless_adapter_model::capabilities::{AdapterDirectDestination, DestinationPlace};
use moatless_adapter_model::delivery::{Admission, AdmitError};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_model::outbound::OutboundReply;
use moatless_core::decision_log::SandboxCaller;
use moatless_identity::ports::ProviderAccount;
use moatless_loops::bindings::outbound::checked_presentation;
use moatless_loops::bindings::outbound::outbound_files;
use moatless_loops::bindings::outbound::truncate_text;
use moatless_loops::bindings::runtime::ORIGIN_CONNECTED_THREAD;
use moatless_loops::rooms::RoomRequestError;
use moatless_types::adapter::AdapterKind;

use moatless_types::access_control::ScopeContext;

/// Adapter connection and outbound delivery operations.
pub struct AdapterCommands {
    pub(crate) adapter_connections:
        std::sync::Arc<moatless_adapter_model::connections::AdapterConnections>,
    pub(crate) adapters: Option<std::sync::Arc<moatless_adapter_model::registry::Adapters>>,
    pub(crate) task_reader: std::sync::Arc<moatless_tasks::ports::TaskProjection>,
    pub(crate) files: std::sync::Arc<moatless_core::file_storage::Files>,
    pub(crate) external_reply:
        std::sync::Arc<moatless_loops::bindings::reply::ExternalReplyService>,
    pub(crate) task_bindings: std::sync::Arc<moatless_loops::bindings::operations::Bindings>,
    pub(crate) users: std::sync::Arc<moatless_identity::ports::UserDirectory>,
    pub(crate) room_admission:
        std::sync::Arc<dyn moatless_adapter_model::delivery::DeliveryAdmission>,
}

impl AdapterCommands {
    pub async fn adapter_send(
        &self,
        ctx: &ScopeContext,
        caller: Option<&SandboxCaller>,
        req: AdapterSendRequest,
    ) -> Result<AdapterSendResponse, AdapterError> {
        let adapter_kind = req.adapter;

        if let Some(task_id) = req.task_id.as_deref() {
            ensure_task_access_only(self.task_reader.as_ref(), ctx, task_id).await?;
        }

        let connection = self
            .adapter_connections
            .resolve(ctx, adapter_kind, req.connection_id.as_deref())
            .await?;

        let providers = self.adapters.as_ref().ok_or_else(|| {
            SharedAdapterError::AdapterNotConfigured("adapters not configured".into())
        })?;
        let provider = providers.outbound_for_direct_destination(adapter_kind)?;

        let files = outbound_files(&self.files, &req.file_ids).await;
        if !files.is_empty() && !provider.supports_files() {
            return Err(SharedAdapterError::BadRequest(format!(
                "{} adapter does not support file attachments",
                req.adapter.as_str()
            ))
            .into());
        }

        let presentation = checked_presentation(req.presentation, adapter_kind)?;
        // A destination post is often the only message a reader sees — nobody in
        // the channel is in a thread that leads anywhere else — so it carries the
        // same footer a reply does whenever the caller named a task.
        let provenance = match req.task_id.as_deref() {
            Some(task_id) => {
                self.external_reply
                    .task_provenance(adapter_kind, task_id)
                    .await
            }
            None => None,
        };
        let reply = OutboundReply {
            text: truncate_text(&req.text, provider.max_message_length()),
            provenance,
            footer: None,
            author_user_id: None,
            is_error: false,
            files,
            presentation,
        };

        if let Some(task_id) = req.task_id.as_deref() {
            self.refuse_a_held_subject(provider, &req.destination, task_id)
                .await?;
        }
        // Only a caller that could be refused pays for the Bindings read and
        // `conversations.info`, rather than every Trusted post.
        if let Some(caller) = caller.filter(|c| {
            c.access.sealed_profile().is_some() || c.access.slack_channels() != Names::Any
        }) {
            let task_id = req.task_id.as_deref().unwrap_or(&caller.sandbox_id);
            self.log_post(caller, task_id, provider, &req.destination)
                .await;
        }
        let result = provider
            .post_to_destination(&req.destination, &reply)
            .await?;

        let binding_id = if let Some(task_id) = req.task_id.as_deref() {
            let binding = self
                .task_bindings
                .bind(
                    &connection,
                    None,
                    task_id,
                    provider.connection_provider_key(),
                    result.subject_kind,
                    &result.subject_key,
                    result.destination_config.clone(),
                    ORIGIN_CONNECTED_THREAD,
                    Some(result.message_external_id.clone()),
                    &BindScope::default(),
                )
                .await?;
            if let Some(followup) = providers.post_binding_followup(adapter_kind) {
                followup
                    .on_binding_created(&connection, &binding, task_id)
                    .await;
            }
            Some(binding.id)
        } else {
            None
        };

        Ok(AdapterSendResponse {
            external_id: result.message_external_id,
            subject_kind: result.subject_kind.to_string(),
            binding_id,
        })
    }

    /// Logs the decision on a Sandbox's post to `destination`: a reply in a
    /// thread its task is bound to is [`Operation::AnswerMessage`], a person's
    /// DM [`Operation::DirectMessage`], and a channel the `slack` lever's.
    async fn log_post(
        &self,
        caller: &SandboxCaller,
        task_id: &str,
        provider: &dyn AdapterDirectDestination,
        destination: &str,
    ) {
        if let Ok(Some((subject_kind, subject_key))) =
            provider.destination_subject(destination).await
            && let Ok(bindings) = self
                .task_bindings
                .for_subject(
                    provider.connection_provider_key(),
                    subject_kind,
                    &subject_key,
                )
                .await
            && bindings
                .iter()
                .any(|b| b.is_active() && b.task_id == task_id)
        {
            let _ = caller.decide("rest", Operation::AnswerMessage);
            return;
        }
        match provider.destination_place(destination).await {
            Ok(Some(DestinationPlace::Direct)) => {
                let _ = caller.decide("rest", Operation::DirectMessage);
            }
            Ok(Some(DestinationPlace::Channel { name, shared })) => {
                let place = Place::SlackChannel {
                    name: &name,
                    shared,
                };
                let _ = caller.decide_at("rest", Operation::Slack, place);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, destination, "Slack lever: could not read the destination channel");
            }
        }
    }

    /// Refuse a send that would bind `task_id` to a subject another Task
    /// actively holds: a thread has one Task, so its messages reach one agent.
    async fn refuse_a_held_subject(
        &self,
        provider: &dyn AdapterDirectDestination,
        destination: &str,
        task_id: &str,
    ) -> Result<(), AdapterError> {
        let Some((subject_kind, subject_key)) = provider.destination_subject(destination).await?
        else {
            return Ok(());
        };
        let holder = self
            .task_bindings
            .held_by_another(
                provider.connection_provider_key(),
                subject_kind,
                &subject_key,
                task_id,
            )
            .await
            .map_err(|e| SharedAdapterError::Internal(e.to_string()))?;
        match holder {
            Some(b) => Err(SharedAdapterError::Conflict(format!(
                "{destination} belongs to task {}; post top-level to start a thread of your own",
                b.task_id
            ))
            .into()),
            None => Ok(()),
        }
    }

    pub async fn send_user_dm(
        &self,
        ctx: &ScopeContext,
        login: String,
        req: SendDmRequest,
    ) -> Result<SendDmResponse, AdapterError> {
        if let Some(task_id) = req.task_id.as_deref() {
            ensure_task_access_only(self.task_reader.as_ref(), ctx, task_id).await?;
        }

        let provider_user_id = match self
            .users
            .provider_account_for_login(&req.provider, &login)
            .await?
        {
            ProviderAccount::Linked(id) => id,
            ProviderAccount::NoUser => {
                return Err(SharedAdapterError::NotFound(format!("User {login} not found")).into());
            }
            ProviderAccount::Unlinked => {
                return Err(SharedAdapterError::NotFound(format!(
                    "User {login} has no {} provider id configured",
                    req.provider
                ))
                .into());
            }
        };

        let kind = AdapterKind::parse(&req.provider).ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("Unknown adapter provider: {}", req.provider))
        })?;

        let connection = self.adapter_connections.resolve(ctx, kind, None).await?;

        let providers = self.adapters.as_ref().ok_or_else(|| {
            SharedAdapterError::AdapterNotConfigured("adapters not configured".into())
        })?;
        let dm_provider = providers.outbound_for_direct_message(kind)?;
        let send_provider = providers.outbound_for_direct_destination(kind)?;

        let destination = dm_provider
            .dm_destination(&provider_user_id)
            .await?
            .ok_or_else(|| {
                SharedAdapterError::BadRequest(format!(
                    "User DM is not supported for adapter {}",
                    kind.as_str()
                ))
            })?;

        let reply = OutboundReply {
            text: truncate_text(&req.text, send_provider.max_message_length()),
            // A DM has no task to point at: this path addresses a person, not a
            // run. The destination path does carry provenance.
            provenance: None,
            footer: None,
            author_user_id: None,
            is_error: false,
            files: vec![],
            presentation: None,
        };

        let result = send_provider
            .post_to_destination(&destination, &reply)
            .await?;

        let conversation_id = result
            .destination_config
            .get("channel")
            .and_then(|v| v.as_str())
            .or_else(|| {
                result
                    .destination_config
                    .get("chat_id")
                    .and_then(|v| v.as_str())
            })
            .unwrap_or(provider_user_id.as_str())
            .to_string();

        let binding_id = if let Some(task_id) = req.task_id.as_deref() {
            let binding = self
                .task_bindings
                .bind(
                    &connection,
                    None,
                    task_id,
                    send_provider.connection_provider_key(),
                    result.subject_kind,
                    &result.subject_key,
                    result.destination_config.clone(),
                    ORIGIN_CONNECTED_THREAD,
                    Some(result.message_external_id.clone()),
                    &BindScope::default(),
                )
                .await?;
            binding.id
        } else {
            String::new()
        };

        Ok(SendDmResponse {
            binding_id,
            conversation_id,
            message_ts: result.message_external_id,
        })
    }

    /// Request `task_id`'s Task Room, opened by the same durable delivery a
    /// Loop's `room` admits.
    ///
    /// The connection is resolved against the caller's scope here, so the
    /// delivery's trusted read only ever sees one the caller may use.
    pub async fn open_task_room(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        req: OpenTaskRoomRequest,
    ) -> Result<OpenTaskRoomResponse, AdapterError> {
        let task = ensure_task_access_with(self.task_reader.as_ref(), ctx, task_id).await?;
        let providers = self.adapters.as_ref().ok_or_else(|| {
            SharedAdapterError::AdapterNotConfigured("adapters not configured".into())
        })?;
        providers.task_room(req.via)?;
        // Matches the origin `TaskRooms` opens from, so an anchor-less room
        // stays on that thread's connection rather than the caller's default.
        let bindings = self
            .task_bindings
            .for_task(task_id)
            .await
            .map_err(|e| SharedAdapterError::Internal(e.to_string()))?;
        let origin = bindings
            .iter()
            .find(|b| b.is_active() && b.adapter_kind == req.via);
        let named = match (&req.anchor, origin) {
            (Some(_), _) => req.connection_id.as_deref(),
            (None, Some(origin)) => Some(
                req.connection_id
                    .as_deref()
                    .unwrap_or(origin.connection_id.as_str()),
            ),
            // With neither, its delivery would retry until it gave up.
            (None, None) => {
                return Err(SharedAdapterError::BadRequest(format!(
                    "task {task_id} has no {} thread to open a room from; pass `in`",
                    req.via.as_str()
                ))
                .into());
            }
        };
        let connection = self
            .adapter_connections
            .resolve(ctx, req.via, named)
            .await?;

        let room = moatless_types::loops::RoomSpec {
            via: req.via,
            connection_id: Some(connection.id),
            anchor: req.anchor,
            invite: req.invite,
            private: req.private,
        };
        let title = req
            .title
            .or(task.name)
            .unwrap_or_else(|| task_id.to_string());
        let admission = moatless_loops::rooms::request_room(
            self.room_admission.as_ref(),
            task_id,
            title,
            room,
            Some(ctx.user_id.clone()),
            task.owner_user_id,
        )
        .await
        .map_err(|e| match e {
            RoomRequestError::Admit(AdmitError::AtCapacity { .. }) => {
                SharedAdapterError::Overloaded
            }
            e => SharedAdapterError::Internal(e.to_string()),
        })?;
        Ok(OpenTaskRoomResponse {
            requested: admission == Admission::Admitted,
        })
    }
}
