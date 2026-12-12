//! One Lambda client per invoker role and region, built on first use, and one
//! synchronous invocation.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use aws_config::sts::AssumeRoleProvider;
use aws_config::timeout::TimeoutConfig;
use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_lambda::primitives::Blob;
use tokio::sync::OnceCell;

/// The longest a Lambda runs, plus a margin for the round trip.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(15 * 60 + 30);
/// The session name an assumed invoker role's calls carry in CloudTrail.
const SESSION_NAME: &str = "moatless-actions";

/// What a function answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LambdaAnswer {
    /// The invocation's request id.
    pub request_id: Option<String>,
    pub payload: Vec<u8>,
    /// Set when the function itself failed, e.g. `Unhandled`.
    pub function_error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum LambdaError {
    #[error("`{0}` is not a Lambda function ARN")]
    NotAnArn(String),
    #[error("invoking {function} failed")]
    Invoke {
        function: String,
        #[source]
        // Boxed as `dyn Error`, so no SDK type is part of this crate's API.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// A Lambda invoker that always invokes as an assumed role, never as the
/// process's own credentials.
#[derive(Debug, Default)]
pub struct LambdaInvoker {
    /// The process's chain, used only to call STS for each role.
    base: OnceCell<SdkConfig>,
    /// Keyed by `(role ARN, region)`. Kept, so each role's credentials are
    /// cached across calls; bounded by the Actions a deployment declares.
    clients: Mutex<HashMap<(String, String), aws_sdk_lambda::Client>>,
}

impl LambdaInvoker {
    /// Invoke `function`, a function ARN, as `role_arn` with `payload`, and
    /// wait for its answer. The region is the ARN's.
    pub async fn invoke(
        &self,
        function: &str,
        role_arn: &str,
        payload: Vec<u8>,
    ) -> Result<LambdaAnswer, LambdaError> {
        let region =
            region_of(function).ok_or_else(|| LambdaError::NotAnArn(function.to_string()))?;
        let client = self.client(role_arn, region).await;
        let output = client
            .invoke()
            .function_name(function)
            .payload(Blob::new(payload))
            .send()
            .await
            .map_err(|e| LambdaError::Invoke {
                function: function.to_string(),
                source: Box::new(aws_sdk_lambda::Error::from(e)),
            })?;
        Ok(LambdaAnswer {
            request_id: aws_sdk_lambda::operation::RequestId::request_id(&output)
                .map(str::to_string),
            payload: output.payload.map_or_default(Blob::into_inner),
            function_error: output.function_error,
        })
    }

    async fn client(&self, role_arn: &str, region: &str) -> aws_sdk_lambda::Client {
        let key = (role_arn.to_string(), region.to_string());
        if let Some(client) = self.cached().get(&key) {
            return client.clone();
        }
        let base = self.base.get_or_init(load_base).await;
        let provider = AssumeRoleProvider::builder(role_arn)
            .session_name(SESSION_NAME)
            .configure(base)
            .build()
            .await;
        let config = aws_sdk_lambda::config::Builder::from(base)
            .credentials_provider(provider)
            .region(Region::new(region.to_string()))
            .build();
        // Two first calls racing build two clients; the later one is kept.
        let client = aws_sdk_lambda::Client::from_conf(config);
        self.cached().insert(key, client.clone());
        client
    }

    fn cached(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(String, String), aws_sdk_lambda::Client>> {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

async fn load_base() -> SdkConfig {
    aws_config::defaults(BehaviorVersion::latest())
        .timeout_config(
            TimeoutConfig::builder()
                .operation_timeout(OPERATION_TIMEOUT)
                .build(),
        )
        .load()
        .await
}

/// The region of a function ARN, `arn:aws:lambda:<region>:<account>:function:<name>`.
fn region_of(arn: &str) -> Option<&str> {
    let mut parts = arn.split(':');
    let ok =
        parts.next() == Some("arn") && parts.next().is_some() && parts.next() == Some("lambda");
    let region = parts.next().filter(|region| ok && !region.is_empty())?;
    (parts.next().is_some() && parts.next() == Some("function")).then_some(region)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_region_comes_from_the_function_arn() {
        assert_eq!(
            region_of("arn:aws:lambda:eu-north-1:902916048039:function:containment"),
            Some("eu-north-1")
        );
        for bad in [
            "containment",
            "arn:aws:s3:eu-north-1:1:function:f",
            "arn:aws:lambda::1:function:f",
        ] {
            assert_eq!(region_of(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_name_that_is_not_an_arn_is_refused_before_aws_loads() {
        let invoker = LambdaInvoker::default();
        let refused = invoker
            .invoke("containment", "arn:aws:iam::1:role/invoker", Vec::new())
            .await;
        assert!(matches!(refused, Err(LambdaError::NotAnArn(_))));
        assert!(invoker.base.get().is_none());
    }
}
