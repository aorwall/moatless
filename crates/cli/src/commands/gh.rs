//! `moat gh` — GitHub proxy for sandbox agents, one child per responsibility —
//! and `moat pr`, whose [`forge`] path serves every other provider.
//!
//! [`typed`] and [`stack`] route through `/api/v1/github/*` for task↔PR
//! binding, the `Moatless task:` footer and dedup; [`task_footer`] keeps that
//! footer on an edited body, and [`api_footer`] adds it to a raw `gh api`
//! comment. [`dispatch`] says where each call goes.

mod api;
mod api_footer;
mod dispatch;
mod forge;
mod notified;
mod pr_edit;
mod pr_followups;
mod pr_view;
mod process;
mod reply_target;
mod repo;
mod resolve;
mod run_logs;
mod stack;
mod task_footer;
mod token;
mod typed;

pub use dispatch::{run, run_pr};
