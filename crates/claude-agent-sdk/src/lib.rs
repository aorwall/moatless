#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::type_complexity,
        clippy::match_wild_err_arm,
        reason = "test helpers panic on failure, print, and match results loosely"
    )
)]

//! Drives the Claude Code CLI: spawns `claude` as a subprocess, streams its
//! NDJSON messages over a channel, and answers its permission requests over the
//! control protocol. `examples/simple_query.rs` shows a one-shot [`query`].

pub mod api;
mod arg_limits;
mod config_dir;
pub mod error;
pub mod query;

mod protocol;
mod session_cost;
mod transcripts;
mod transport;

pub use api::content::{ApiMessage, ContentBlock};
pub use api::hooks::HookEvent;
pub use api::mcp::{McpConnectionStatus, McpServerConfig, McpServerStatus, McpSetServersResult};
pub use api::messages::{MessagePriority, PromptState, SdkMessage};
pub use api::options::ClaudeOptions;
pub use api::permissions::{PermissionHandler, PermissionMode, PermissionResult};
pub use error::{Result, SdkError};
pub use query::{QueryHandle, query, query_streaming};
pub use transcripts::{has_resumable_transcript, project_dir_name, transcript_dir};
