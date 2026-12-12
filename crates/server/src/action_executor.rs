//! Runs an Action's executor for `moatless_tasks::action`: the
//! `aws-lambda` kind over [`LambdaInvoker`].

use async_trait::async_trait;
use moatless_aws_lambda::LambdaInvoker;
use moatless_tasks::action::ports::{ActionExecutor, ExecutorError, Invocation};
use moatless_tasks::action::spec::ExecutorSpec;
use serde_json::Value;

/// Every executor kind this backend runs.
pub(crate) struct Executors {
    pub lambda: LambdaInvoker,
}

#[async_trait]
impl ActionExecutor for Executors {
    async fn invoke(
        &self,
        executor: &ExecutorSpec,
        payload: Value,
    ) -> Result<Invocation, ExecutorError> {
        match executor {
            ExecutorSpec::AwsLambda {
                function, role_arn, ..
            } => {
                let role_arn = role_arn.as_deref().ok_or_else(|| ExecutorError {
                    message: format!("{function} has no invoker role"),
                    source: None,
                })?;
                let body = serde_json::to_vec(&payload).map_err(|e| ExecutorError {
                    message: "the payload could not be encoded".to_string(),
                    source: Some(Box::new(e)),
                })?;
                let answer = self
                    .lambda
                    .invoke(function, role_arn, body)
                    .await
                    .map_err(|e| ExecutorError {
                        message: format!("invoking {function} failed"),
                        source: Some(Box::new(e)),
                    })?;
                Ok(Invocation {
                    invocation_id: answer.request_id,
                    result: parsed(&answer.payload),
                    function_error: answer.function_error,
                })
            }
        }
    }
}

/// The function's answer as JSON, or as a JSON string when it was not JSON.
fn parsed(payload: &[u8]) -> Value {
    serde_json::from_slice(payload)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(payload).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_json_answer_is_kept_as_a_string() {
        assert_eq!(parsed(br#"{"ok":true}"#), serde_json::json!({ "ok": true }));
        assert_eq!(parsed(b"plain"), Value::String("plain".into()));
    }
}
