//! Turn output API types.

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubmitTurnOutputRequest {
    /// The result, checked against the output schema of the Turn asked for it.
    /// Any JSON value, `null` included.
    #[schema(value_type = Object)]
    pub value: serde_json::Value,
}
