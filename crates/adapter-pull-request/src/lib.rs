//! The pull request adapter: what happens to a pull request event once a
//! provider's `events` facet has read it, on any source control provider.
//!
//! It routes events to the Tasks bound to a pull request, closes them with it,
//! recognises a Task's own writing coming back, and answers a delivered
//! message through the driver's `pull_requests` facet. Provider webhook
//! parsing lives in each driver; GitHub's own workflows (check runs, merges)
//! stay in `moatless-adapter-github-pr`.

#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "tests fail by panicking"
    )
)]

pub mod adapter;
pub mod config;
pub mod driver;
pub mod external_id;
pub mod hooks;
pub mod inbound;
pub mod own_event;
pub mod reactions;
pub mod reconcile;
pub mod reply_keys;
pub mod router;
pub mod routing;
pub mod sender;
pub mod subject;
pub mod text;
pub mod webhook;
