#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::print_stderr,
        reason = "tests panic on failure and print diagnostics"
    )
)]

//! Moatless Sandbox — library target.
//!
//! Re-exports all modules so that both the binary (`main.rs`) and integration
//! tests (`tests/`) can access them.

pub mod agent;
pub mod backend_client;
mod browser;
mod code_intel;
mod command_redact;
pub mod commands;
pub mod config;
pub mod credentials;
pub mod error;
pub mod events;
pub mod files;
mod git_command;
pub mod grpc_server;
pub mod http_config;
mod image_sizes;
pub mod init;
pub mod limits;
mod memory_watch;
pub mod outbox;
pub mod pod_processes;
pub mod preview_proxy;
#[cfg(unix)]
pub mod reaper;
mod resource_pressure;
mod resource_watch;
pub mod shutdown;
pub mod state;
pub mod supervisor;
pub mod task_scripts;
pub mod terminal;
pub mod trajectory_tail;

pub(crate) mod transcript_sync;
pub mod workspace_sync;
pub mod writer_admission;

pub mod app;
mod compose;
mod health;
mod task_context;

mod terminal_grpc;
