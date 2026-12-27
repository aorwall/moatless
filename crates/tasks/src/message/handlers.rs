//! Message HTTP handlers.

use super::error::MessageError;
use super::schemas::*;
use super::service;
use super::summary::strip_heavy_fields;
use super::transform;
use crate::message::operations::Messages;
use crate::message::send::{MessageSendService, idempotent_message_id};
use crate::task::operations::TaskCommands;
use axum::Json;
use axum::extract::{Path, Query, State};
use moatless_api_schemas::message::MESSAGE_ALREADY_SENT;
use moatless_core::file_storage::Files;
use moatless_core::http_auth::AuthUser;
use moatless_ports::sandbox::SandboxWaker;
use serde::Deserialize;
use std::sync::Arc;

/// Send a message to the agent for a task.
#[utoipa::path(
    post,
    path = "/api/v1/tasks/{task_id}/messages",
    tag = "messages",
    params(
        ("task_id" = String, Path, description = "Task identifier")
    ),
    request_body = SendMessageRequest,
    responses(
        (status = 200, description = "Message sent", body = SendMessageResponse),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody),
        (status = 409, description = "Task is closed, or the question already has another answer", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn send_message(
    State(tasks): State<Arc<TaskCommands>>,
    State(message_send): State<Arc<MessageSendService>>,
    State(sandbox_waker): State<Arc<dyn SandboxWaker>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
    Json(req): Json<SendMessageRequest>,
) -> Result<Json<SendMessageResponse>, MessageError> {
    // A tool response needs both halves; one alone is a plain message.
    let tool_response = match (req.tool_use_id, req.tool_name) {
        (Some(tool_use_id), Some(tool_name)) => Some(service::ToolResponse {
            tool_use_id,
            tool_name,
            payload: req.tool_response,
        }),
        _ => None,
    };

    // The Task an answer is attributed to is the token's, not one the body claims.
    let source_task_id = match &tool_response {
        Some(_) => auth.task_id.clone(),
        None => req.source_task_id,
    };

    let user_id = auth.user_id.to_string();
    let is_answer = tool_response.is_some();
    let idempotent_id = req.idempotency_key.as_deref().map(|key| {
        let sender = source_task_id.as_deref().unwrap_or(&user_id);
        idempotent_message_id(sender, &task_id, key)
    });
    let message_uuid = service::send_user_message(
        tasks.as_ref(),
        message_send.as_ref(),
        sandbox_waker.as_ref(),
        &service::Sender {
            user_id: &user_id,
            scope: &auth.scope_context(),
            is_agent_context: auth.is_agent_context,
        },
        &task_id,
        service::UserMessage {
            text: req.message,
            model: req.model,
            agent_mode: req.agent_mode,
            effort: req.effort,
            file_ids: req.file_ids,
            contexts: req.contexts,
            resume: req.resume.unwrap_or(true),
            source_task_id,
            start_fresh: req.start_fresh.unwrap_or(false),
            skills: req.skills,
            message_uuid: idempotent_id,
            tool_response,
            delivery: crate::inbox::Delivery::from_queue(req.queue),
            output_schema: None,
        },
    )
    .await?;

    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    // Without an adapter event, only a replayed id queues nothing.
    let status = if message_uuid.is_some() || is_answer {
        "sent"
    } else {
        MESSAGE_ALREADY_SENT
    };
    Ok(Json(SendMessageResponse {
        status: status.to_string(),
        timestamp: now,
        uuid: message_uuid,
    }))
}

/// Default page size when `limit` is not specified.
const DEFAULT_MESSAGE_LIMIT: i32 = 50;
/// Maximum allowed page size.
const MAX_MESSAGE_LIMIT: i32 = 200;

/// Query parameters for GET /messages.
#[derive(Debug, Deserialize)]
pub struct GetMessagesQuery {
    /// When true, strip heavy fields (`tool_input`, `typed_result`,
    /// `sdk_metadata`) and truncate tool result content. Useful for CLI/summary
    /// views.
    #[serde(default)]
    pub summary: bool,
    /// Cursor: return only rows strictly older than this message id. Omit for
    /// the most recent page.
    #[serde(default)]
    pub before_id: Option<i32>,
    /// Page size. Defaults to 50, clamped to 1..=200.
    #[serde(default)]
    pub limit: Option<i32>,
}

/// Get a chronological page of messages for a task.
///
/// Without query params returns the most recent `DEFAULT_MESSAGE_LIMIT` rows;
/// pass `before_id=<oldest_in_previous_page>` for older pages.
#[utoipa::path(
    get,
    path = "/api/v1/tasks/{task_id}/messages",
    tag = "messages",
    params(
        ("task_id" = String, Path, description = "Task identifier"),
        ("summary" = Option<bool>, Query, description = "Strip heavy fields for summary view"),
        ("before_id" = Option<i32>, Query, description = "Return only rows strictly older than this id"),
        ("limit" = Option<i32>, Query, description = "Page size (default 50, max 200)")
    ),
    responses(
        (status = 200, description = "Page of messages", body = GetMessagesResponse),
        (status = 404, description = "Task not found", body = moatless_api_schemas::error::ErrorBody)
    )
)]
pub async fn get_messages(
    State(tasks): State<Arc<TaskCommands>>,
    State(message_dao): State<Arc<Messages>>,
    State(files): State<Arc<Files>>,
    auth: AuthUser,
    Path(task_id): Path<String>,
    Query(query): Query<GetMessagesQuery>,
) -> Result<Json<GetMessagesResponse>, MessageError> {
    ensure_task_read_access(tasks.as_ref(), &auth, &task_id).await?;

    let limit = query
        .limit
        .unwrap_or(DEFAULT_MESSAGE_LIMIT)
        .clamp(1, MAX_MESSAGE_LIMIT);

    let (messages, contexts, blocks) = message_dao
        .get_paginated(&task_id, query.before_id, limit)
        .await?;

    // `has_more` reflects whether the paginated query *filled* the page from
    // the raw row count, not from the post-transform UI message count. The
    // cursor must point at the oldest raw row; otherwise empty-content rows
    // can desync the cursor and produce infinite empty pages.
    let has_more = i32::try_from(messages.len()).is_ok_and(|n| n == limit);
    let next_before_id = if has_more {
        messages.first().map(|m| m.id)
    } else {
        None
    };

    // Pre-fetch file_metadata for the legacy fallback path so messages
    // persisted before contexts were recorded still surface
    // their uploaded files. One batch SELECT covers the whole page.
    let legacy_file_ids: Vec<String> = messages
        .iter()
        .flat_map(super::models::TaskMessage::file_ids)
        .collect();
    let file_metadata = if legacy_file_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        files
            .metadata_for(&legacy_file_ids)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "Failed to batch-load file metadata");
                std::collections::HashMap::new()
            })
    };

    let mut ui_messages: Vec<UiMessage> =
        transform::transform_to_ui_with_files(&messages, &contexts, &blocks, &file_metadata)
            .into_iter()
            .map(|m| {
                if query.summary {
                    strip_heavy_fields(m)
                } else {
                    m
                }
            })
            .collect();

    // Inject `subagentSummary` onto `Agent` blocks via the shared helper — one
    // batched aggregate over the page's `Agent` tool ids. Same source of truth
    // as the live top-level emit.
    super::hooks::hydrate_subagent_summaries_from_dao(&message_dao, &task_id, &mut ui_messages)
        .await;
    if auth.clearance.reads_external_as_data() {
        super::enricher::frame_history(&messages, &mut ui_messages);
    }

    let total_count = ui_messages.len();
    Ok(Json(GetMessagesResponse {
        messages: ui_messages,
        next_before_id,
        has_more,
        total_count,
    }))
}

async fn ensure_task_read_access(
    tasks: &TaskCommands,
    auth: &AuthUser,
    task_id: &str,
) -> Result<(), MessageError> {
    tasks
        .find_by_id(task_id, &auth.scope_context())
        .await?
        .ok_or_else(|| MessageError::NotFound(task_id.to_string()))?;
    Ok(())
}
