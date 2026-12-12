//! The Lambda client, built on first use, and one synchronous invocation.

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

/// How the invoker authenticates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InvokerConfig {
    /// A role to assume before each invocation's client is built; `None`
    /// invokes as the process's own credential chain.
    pub role_arn: Option<String>,
}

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

/// A Lambda invoker whose AWS configuration loads on the first call.
#[derive(Debug, Default)]
pub struct LambdaInvoker {
    config: InvokerConfig,
    sdk: OnceCell<SdkConfig>,
}

impl LambdaInvoker {
    pub fn new(config: InvokerConfig) -> Self {
        Self {
            config,
            sdk: OnceCell::new(),
        }
    }

    /// Invoke `function`, a function ARN, with `payload` and wait for its
    /// answer. The region is the ARN's.
    pub async fn invoke(
        &self,
        function: &str,
        payload: Vec<u8>,
    ) -> Result<LambdaAnswer, LambdaError> {
        let region =
            region_of(function).ok_or_else(|| LambdaError::NotAnArn(function.to_string()))?;
        let sdk = self.sdk.get_or_init(|| self.load()).await;
        let config = aws_sdk_lambda::config::Builder::from(sdk)
            .region(Region::new(region.to_string()))
            .build();
        let client = aws_sdk_lambda::Client::from_conf(config);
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

    async fn load(&self) -> SdkConfig {
        let timeouts = TimeoutConfig::builder()
            .operation_timeout(OPERATION_TIMEOUT)
            .build();
        let base = aws_config::defaults(BehaviorVersion::latest())
            .timeout_config(timeouts.clone())
            .load()
            .await;
        let Some(role_arn) = &self.config.role_arn else {
            return base;
        };
        let provider = AssumeRoleProvider::builder(role_arn)
            .session_name(SESSION_NAME)
            .configure(&base)
            .build()
            .await;
        aws_config::defaults(BehaviorVersion::latest())
            .timeout_config(timeouts)
            .credentials_provider(provider)
            .load()
            .await
    }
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
        let refused = invoker.invoke("containment", Vec::new()).await;
        assert!(matches!(refused, Err(LambdaError::NotAnArn(_))));
        assert!(invoker.sdk.get().is_none());
    }
}
