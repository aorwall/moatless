#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "tests fail by panicking"
    )
)]

//! Lowest-band backend crate: configuration, the database pool and migrations,
//! the error and event vocabularies, and the core-clean scope and shared-model
//! vocabularies every higher band depends on.

pub mod access_policies;
pub mod agent_catalog;
mod agent_fallback_order;
pub mod clearance;
pub mod completion;
mod completion_config;
pub mod config;
pub mod db;
mod decision_config;
pub mod decision_log;
pub mod declared_connections;
pub mod declared_github_apps;
pub mod declared_users;
pub mod declared_workspaces;
pub mod egress_zones;
pub(crate) mod env_reader;
pub mod error;
pub mod events;
pub mod feature_flags;
pub mod file_storage;
pub mod git_provider;
pub mod github_client;
mod github_pr_config;
pub mod http_auth;
pub mod http_config;
pub mod leader;
pub mod metrics;
mod model_gateway_config;
pub mod proxy_rules;
mod s3_config;
mod sandbox_config;
pub mod secret_keys;
pub mod secret_ref;
mod slack_config;

pub mod change_feed;
pub mod db_enum;

pub(crate) mod message_buffer_config;
pub mod sandbox_jwt;
pub mod sandbox_profiles;
pub mod token_keys;
mod user_agent;
pub mod workspace_repository;
pub mod workspace_sync;

pub use user_agent::USER_AGENT;
