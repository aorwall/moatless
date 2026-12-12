//! The payload of an Action run's `ActionFinished` task event, which only
//! this crate writes and projects.

use serde_json::Value;

/// How an approved Action's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionRunOutcome {
    Succeeded,
    Failed,
}

impl ActionRunOutcome {
    /// The `action_requests.status` this outcome stores.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for ActionRunOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The payload of an `ActionFinished` activity and of its task event.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionFinished {
    pub request_id: String,
    pub outcome: ActionRunOutcome,
    /// The executor's own id for the run, e.g. a Lambda request id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// The executor's structured answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
