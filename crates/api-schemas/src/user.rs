//! User provider ids and DM send request/response types.

use serde::{Deserialize, Serialize};

#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// One id a user is known by at a provider, as `auth.users` declares it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct UserProviderIdItem {
    pub provider: String,
    pub provider_user_id: String,
}

/// Send a DM to a user via an external provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct SendDmRequest {
    /// Provider to send through (e.g. "slack").
    pub provider: String,
    /// Message text.
    pub text: String,
    /// Optional task to associate the DM binding with.
    pub task_id: Option<String>,
}

/// Result of sending a DM.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct SendDmResponse {
    /// The created or updated `task_binding` id.
    pub binding_id: String,
    /// External DM conversation ID opened by the adapter.
    #[serde(rename = "conversationId")]
    pub conversation_id: String,
    /// Message timestamp (Slack ts).
    pub message_ts: String,
}
