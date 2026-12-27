//! Task CRUD module.

pub(crate) mod access_dao;
pub mod agent_settle;
pub(crate) mod agent_settle_dao;
pub mod closer;
pub mod cooldown;
pub(crate) mod cooldown_dao;
pub mod creation;
pub(crate) mod dao;
pub mod error;
pub mod finished_sandbox;
pub mod fork;
pub mod group;
pub(crate) mod group_dao;
pub mod handlers;
pub mod loop_failures;
pub(crate) mod loop_failures_dao;
mod merge_back;
pub(crate) mod merge_back_dao;
pub mod models;
pub mod operations;
pub(crate) mod pin_dao;
pub mod presenter;
mod read_receipt_dao;
pub mod relations;
pub mod repositories;
pub mod rewind;
pub(crate) mod rewind_dao;
pub mod routes;
mod sandbox_intent_dao;
pub mod schemas;
pub mod service;
pub(crate) mod settle_dao;
pub(crate) mod side_chat_dao;
pub mod slash_commands;
mod slash_commands_dao;
pub(crate) mod snooze_dao;
pub mod statistics;
pub mod switch;
pub(crate) mod switch_dao;
pub mod title;

/// `db-tests` seeding shared with the sandbox-control band's lifecycle tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub mod access;
pub mod bindings;
mod stored_access_dao;

pub mod removal;
pub mod retention;
pub mod start;
pub mod stop;

pub(crate) mod outbound_events_dao;

pub(crate) mod fork_dao;

pub(crate) mod relations_dao;

mod removal_dao;

pub(crate) mod repositories_dao;
