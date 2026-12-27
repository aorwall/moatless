#![cfg_attr(
    test,
    expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "tests fail by panicking"
    )
)]
//! T3 wire compatibility over Moatless-owned operations and scoped read
//! projections.

mod access;
pub mod activity;
pub mod agent;
mod assets;
mod attachments;
pub mod auth;
mod authentication;
mod browser;
pub mod change_watch;
mod changed_file_kind;
mod checkout;
mod commands;
mod compose;
mod config;
#[cfg(any(test, feature = "test-support"))]
pub mod contract;
pub(crate) mod dao;
mod diagnose;
mod feed;
pub mod files;
mod git_actions;
mod handlers;
mod host_pressure;
pub mod hub_models;
mod issues;
mod lineage;
mod local_servers;
mod message_context;
mod native_child;
mod nominal_path;
mod oauth;
mod observability;
mod older_threads;
pub mod owners;
mod poll_gate;
pub mod ports;
mod preview;
pub mod preview_relay;
pub mod preview_tabs;
mod projection;
mod prompt_suggestion;
mod providers;
mod pull_request_conversation;
mod pull_request_list;
mod pull_request_review;
mod pull_request_writes;
mod reads;
mod revalidation;
mod review;
mod routes;
mod rpc;
mod sandbox;
mod sandbox_setup;
mod scratch;
pub mod scripts;
mod server_settings;
mod skills;
mod slash_commands;
mod snapshots;
mod startup_scripts;
mod state;
pub(crate) mod subscription;
mod subscriptions;
mod subtasks;
mod task_folders;
mod terminal;
pub mod terminal_relay;
mod transcript;
mod usage;
pub mod usage_limit_sources;
mod v2_commands;
pub mod workspace;
pub(crate) mod workspace_listing;

pub(crate) use authentication::viewer_scope;
pub use checkout::Sources;
pub use compose::T3Graph;
pub use compose::UiRpc;
pub use compose::UiRpcDependencies;
pub use compose::mount;
pub use compose::router_if_enabled;
pub use compose::t3_graph;
pub use config::AgentModelDefaults;
pub use config::UiRpcConfigError;
pub use feed::ShellFeed;
pub use moatless_identity::auth::pairing::DevicePairing;
pub use moatless_ports::sandbox::{
    SandboxIntentReader, SandboxObserver, SandboxPortPublisher, SandboxStarter, SandboxStopper,
    WorkspaceSnapshotSource,
};
pub use moatless_types::ui_rpc::{UiRpcAuthIdentity, UiRpcAuthMethod, UserRole};
pub use providers::{default_agent_for, harness_for};
pub use reads::T3Reads;
pub(crate) use rpc::envelope::RequestId;
pub(crate) use rpc::envelope::failure_exit;
pub(crate) use rpc::envelope::success_exit;
pub(crate) use rpc::errors::sandbox_stream_refusal;
pub(crate) use rpc::session::MAX_ACTIVE_STREAMS;
pub(crate) use rpc::session::MAX_DETACHED_REQUESTS;
pub use sandbox_proto::client::SandboxConnector;
pub use server_settings::{background_compaction_enabled, prompt_suggestions_enabled};
pub use snapshots::ShellOmissions;
pub use snapshots::ShellSnapshot;
pub use snapshots::archived_shell_snapshot;
pub use snapshots::shell_snapshot;
pub use snapshots::thread_shell;
pub use snapshots::thread_snapshot;
pub use startup_scripts::{
    ScriptExit, StartedScript, StartupRun, StartupScriptFailure, StartupScripts,
};
pub use state::Deployment;
pub use state::UiRpcDbPool;
pub(crate) use state::UiRpcState;
pub use subscriptions::ShellSubscription;
pub use subscriptions::shell_subscription;

#[cfg(test)]
mod tests;
