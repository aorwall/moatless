#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::print_stderr,
        reason = "tests panic on failure and print diagnostics"
    )
)]

//! Sandbox Controller library — re-exports all modules for integration tests.

pub mod access_policies;
pub mod access_settings;
mod action_executor;
pub mod action_slack;
pub mod adapter_installations;
pub mod adapters;
pub mod agent_circuit;
pub mod agent_harness_access;
pub mod app;
pub mod compose;
mod egress_authz;
pub mod event_handler;
pub mod feature_flags;
pub mod file_storage;
pub mod forgejo_proxy;
pub mod git_proxy;
pub mod github_proxy;
mod http_trace;
pub mod loop_failures;
pub mod model_gateway;
mod proxy;
pub mod pull_requests;
pub mod reaper;
mod reaper_decisions;
mod reaper_silent;
pub mod reaper_stranded;
pub mod repository_sync;
pub mod sandbox;
mod sandbox_access;
pub mod sandbox_driver;
mod sandbox_listener;
pub mod secret_cli;
mod secret_refs;
pub(crate) mod source_control_policy;
pub mod sse;
pub mod startup;
pub mod state;
pub mod stored_secret_use;
pub mod supervisor;
pub mod t3code;
mod task_access;
pub mod task_secret_use;
