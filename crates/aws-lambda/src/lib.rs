//! Invokes an AWS Lambda function synchronously with the backend's own
//! credentials, or an invoker role it assumes, for Actions' `aws-lambda`
//! executor. The client is built on first use, so a deployment that runs no
//! Action never loads AWS credentials.

mod invoker;

pub use invoker::{InvokerConfig, LambdaAnswer, LambdaError, LambdaInvoker};
