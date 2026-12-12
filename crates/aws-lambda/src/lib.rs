//! Invokes an AWS Lambda function synchronously as an invoker role it
//! assumes, for Actions' `aws-lambda` executor. Clients are built on first
//! use, so a deployment that runs no Action never loads AWS credentials.

mod invoker;

pub use invoker::{LambdaAnswer, LambdaError, LambdaInvoker};
