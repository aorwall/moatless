//! Authorized creation of external Task bindings.

use super::access::ensure_task_access_with;
use super::operations::Bindings;
use crate::loops::operations::Loops;
use chrono::Utc;
use moatless_adapter_model::binding::BindScope;
use moatless_adapter_model::connections::AdapterConnections;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_api_schemas::bindings::CreateTaskBindingRequest;
use moatless_ports::task::TaskReader;
use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::{AdapterKind, TaskBinding};
use moatless_types::pull_request_key::{PULL_REQUEST_SUBJECT_KIND, parse_pull_request_key};
use moatless_types::source_control::PullRequestRef;

/// The read a pull request bind makes first: a bound Task receives the pull
/// request's comments, so the caller must be able to read them.
#[async_trait::async_trait]
pub trait PullRequestReadCheck: Send + Sync {
    /// Read `pull_request` as the identity a write for `task_id` acts as, and
    /// return the `destination_config` that addresses it. An error refuses the
    /// bind and reaches the caller unchanged.
    async fn check(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        pull_request: &PullRequestRef,
    ) -> Result<serde_json::Value, AdapterError>;
}

/// Create a binding after authorizing its Task, connection, optional Loop and,
/// for a pull request on any provider, the subject itself. The pull request's
/// destination comes from its checked `subject_key`, never from the caller.
///
/// A Slack or Linear subject gets no subject check: neither has a per-user
/// read to make (see `docs/deferred-changes.md`).
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate authority the route checks"
)]
pub(crate) async fn create_task_binding(
    tasks: &dyn TaskReader,
    task_bindings: &Bindings,
    adapter_connections: &AdapterConnections,
    loops: &Loops,
    pull_requests: &dyn PullRequestReadCheck,
    ctx: &ScopeContext,
    task_id: &str,
    req: CreateTaskBindingRequest,
) -> Result<TaskBinding, AdapterError> {
    let task = ensure_task_access_with(tasks, ctx, task_id).await?;
    let adapter_kind = req.adapter_kind;
    let connection = adapter_connections
        .for_auth(ctx, &req.connection_id)
        .await?;
    if connection.adapter_kind != adapter_kind {
        return Err(SharedAdapterError::BadRequest(format!(
            "Connection {} is for adapter {}, not {}",
            connection.id, connection.adapter_kind, adapter_kind
        ))
        .into());
    }
    if req.close_task_on_close && adapter_kind != AdapterKind::Github {
        return Err(SharedAdapterError::BadRequest(format!(
            "close_task_on_close is supported for adapter github, not {adapter_kind}"
        ))
        .into());
    }
    if let Some(loop_id) = req.loop_id.as_deref() {
        let trigger = loops.load_for_auth(ctx, loop_id).await?;
        let crate::loops::models::LoopSourceRow::AdapterEvent(source) = trigger.source else {
            return Err(SharedAdapterError::BadRequest(format!(
                "Loop {loop_id} is not an adapter-event Loop"
            ))
            .into());
        };
        if source.adapter_kind != adapter_kind {
            return Err(SharedAdapterError::BadRequest(format!(
                "Loop {} is for adapter {}, not {}",
                trigger.loop_.id, source.adapter_kind, adapter_kind
            ))
            .into());
        }
        if source.connection_id != req.connection_id {
            return Err(SharedAdapterError::BadRequest(format!(
                "Loop {} belongs to connection {}, not {}",
                trigger.loop_.id, source.connection_id, req.connection_id
            ))
            .into());
        }
    }
    refuse_acting_user(req.destination_config.as_ref())?;
    refuse_acting_user(req.metadata.as_ref())?;
    let names_pull_request = req.subject_kind == PULL_REQUEST_SUBJECT_KIND;
    if matches!(
        adapter_kind,
        AdapterKind::Github | AdapterKind::Forgejo | AdapterKind::PullRequest
    ) && !names_pull_request
    {
        return Err(SharedAdapterError::BadRequest(format!(
            "a {adapter_kind} binding needs subject_kind {PULL_REQUEST_SUBJECT_KIND}, not {}",
            req.subject_kind
        ))
        .into());
    }
    let destination_config = if names_pull_request {
        let pull_request = parse_pull_request_key(&req.subject_key).ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("{} is not a pull request key", req.subject_key))
        })?;
        let destination = pull_requests
            .check(ctx, &task.task_id, &pull_request)
            .await?;
        refuse_other_destination(req.destination_config.as_ref(), &destination)?;
        destination
    } else {
        req.destination_config
            .unwrap_or_else(|| serde_json::json!({}))
    };
    let now = Utc::now();
    let row = TaskBinding {
        id: format!("tb_{}", uuid::Uuid::new_v4()),
        task_id: task.task_id,
        adapter_kind,
        subject_kind: req.subject_kind,
        subject_key: req.subject_key,
        connection_id: req.connection_id,
        loop_id: req.loop_id,
        destination_config,
        metadata: binding_metadata(req.metadata, req.close_task_on_close)?,
        last_external_event_id: None,
        origin: req.origin.unwrap_or_else(|| "api".to_string()),
        created_at: now,
        last_event_at: now,
        external_status: None,
        external_state_kind: None,
        external_status_raw: None,
        external_review_decision: None,
        external_mergeable_state: None,
        external_status_updated_at: None,
        state: moatless_types::adapter::BindingState::Active,
        watching: true,
    };
    let saved = task_bindings.upsert(&row).await?;
    Ok(saved)
}

/// `filter_user_id` names the user a Binding's posts act as, which only the
/// server records.
fn refuse_acting_user(value: Option<&serde_json::Value>) -> Result<(), AdapterError> {
    if value.is_some_and(|value| value.get("filter_user_id").is_some()) {
        return Err(SharedAdapterError::BadRequest(
            "filter_user_id is recorded by the server and cannot be set".into(),
        )
        .into());
    }
    Ok(())
}

/// Refuse a caller's destination that says anything `derived` does not, rather
/// than bind somewhere the caller did not ask for.
fn refuse_other_destination(
    requested: Option<&serde_json::Value>,
    derived: &serde_json::Value,
) -> Result<(), AdapterError> {
    let agrees = match requested {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Object(fields)) => fields
            .iter()
            .all(|(name, value)| derived.get(name) == Some(value)),
        Some(_) => false,
    };
    if agrees {
        return Ok(());
    }
    Err(SharedAdapterError::BadRequest(
        "a pull request's destination comes from subject_key; omit destination_config".into(),
    )
    .into())
}

/// The caller's `metadata`, with the close opt-in written under the key
/// routing reads.
fn binding_metadata(
    metadata: Option<serde_json::Value>,
    close_task_on_close: bool,
) -> Result<serde_json::Value, AdapterError> {
    let metadata = metadata.unwrap_or_else(|| serde_json::json!({}));
    if !close_task_on_close {
        return Ok(metadata);
    }
    let serde_json::Value::Object(mut metadata) = metadata else {
        return Err(SharedAdapterError::BadRequest(
            "metadata must be a JSON object to carry close_task_on_close".into(),
        )
        .into());
    };
    BindScope {
        close_on_subject_close: true,
        ..BindScope::default()
    }
    .write_into(&mut metadata);
    Ok(metadata.into())
}

#[cfg(test)]
mod tests {
    use super::binding_metadata;

    #[test]
    fn the_close_opt_in_joins_the_callers_metadata() {
        let metadata = binding_metadata(Some(serde_json::json!({ "k": 1 })), true).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({ "k": 1, "close_on_subject_close": true })
        );
        assert_eq!(
            binding_metadata(None, false).unwrap(),
            serde_json::json!({})
        );
        assert!(binding_metadata(Some(serde_json::json!([])), true).is_err());
    }
}
