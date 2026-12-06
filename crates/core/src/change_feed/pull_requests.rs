//! Change counts for bound pull requests, which T3 subscriptions re-read on.
//!
//! The host-change count wakes `pullRequests.subscribeRefreshes`; the
//! link-change count, moved when a pull request gains or loses a bound Task,
//! wakes `pullRequests.subscribeLinkedThreadRefreshes`.
//!
//! A count, not a log: a reader learns only that something moved, and
//! re-reads what it shows. Rolled-back writes leave gaps, which cost a reader
//! one spare re-read. A sequence holds no lock, so it sits outside
//! [`super`]'s lock order.

mod dao;

pub use dao::{host_changes, link_changes, record_host_change, record_link_change};
