//! Action API types.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::service::RequestStatus;
use super::spec::ActionSpec;

/// An Action the Task may request.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableAction {
    pub name: String,
    pub title: String,
    pub description: String,
    /// Each input's schema, as Helm defines it.
    #[schema(value_type = Object)]
    pub inputs: Value,
    pub approver_group: String,
    pub expires_after: String,
    pub dry_run: bool,
}

impl From<ActionSpec> for AvailableAction {
    fn from(spec: ActionSpec) -> Self {
        Self {
            dry_run: spec.executor.dry_run(),
            inputs: serde_json::to_value(&spec.inputs).unwrap_or(Value::Null),
            name: spec.name,
            title: spec.title,
            description: spec.description,
            approver_group: spec.approved_by.group,
            expires_after: spec.expires_after,
        }
    }
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AvailableActionsResponse {
    pub actions: Vec<AvailableAction>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateActionRequest {
    pub action: String,
    /// Input name to value: a string, an integer, or a list of them.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub inputs: Map<String, Value>,
    /// Shown to the approver as the agent's own words; passed to nothing.
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ActionRequestResponse {
    pub request_id: String,
    /// An identical request was already waiting, and this is it.
    pub reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub preview: Option<Value>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ActionRequestStatusResponse {
    pub request_id: String,
    pub action: String,
    /// `pending`, `declined`, `expired`, `running`, `succeeded` or `failed`.
    pub status: String,
    #[schema(value_type = Object)]
    pub inputs: Value,
    #[schema(value_type = String, format = DateTime)]
    pub expires_at: DateTime<Utc>,
    pub answered_by: Option<String>,
    /// Where it was answered, e.g. `task`.
    pub answered_via: Option<String>,
    pub invocation_id: Option<String>,
    #[schema(value_type = Option<Object>)]
    pub result: Option<Value>,
    pub error: Option<String>,
}

impl From<RequestStatus> for ActionRequestStatusResponse {
    fn from(status: RequestStatus) -> Self {
        Self {
            request_id: status.request_id.to_string(),
            action: status.action,
            status: status.status,
            inputs: status.inputs,
            expires_at: status.expires_at,
            answered_by: status.answered_by_login,
            answered_via: status.answered_via,
            invocation_id: status.invocation_id,
            result: status.result,
            error: status.error,
        }
    }
}
