//! gRPC server implementing `BackendSandboxService`.
//!
//! Receives events from sandbox pods via gRPC and serves pending messages.

mod authorize;
pub(crate) mod calls;
mod commands;
pub(crate) mod credentials;
mod dispatch;
mod events;
mod messages;
mod plugins;
mod pressure;
mod state;
mod stop_cause;
mod trajectory;
mod transcripts;
mod uploads;
mod workspace_sync;

#[cfg(test)]
mod test_support;

pub use authorize::SandboxAuthorizer;
pub use state::BackendSandboxServiceImpl;
pub use state::HandlerDbPorts;
pub use state::IngressPorts;
