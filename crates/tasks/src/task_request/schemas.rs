//! Task request API types.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskRequestRequest {
    /// The Workspace to start the Task in, by id.
    pub workspace: String,
    /// The requested Task's first message.
    pub message: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskRequestResponse {
    pub request_id: String,
    pub workspace: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskRequestFollowUpRequest {
    pub message: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskRequestFollowUpResponse {
    /// The Task the request created, which the follow-up was sent to.
    pub task_id: String,
}
