//! The Task listing read model, and the pruner that keeps the listing change
//! feed bounded.
//!
//! The feed itself is [`moatless_core::change_feed::listing`] — it is written
//! from more than one band, so it lives below all of them.

mod family_dao;
pub mod listed;
mod listed_dao;
mod names_dao;
pub mod older_settled;
mod older_settled_dao;
pub mod operations;
mod pressure_dao;
pub mod pruner;

#[cfg(all(test, feature = "db-tests"))]
mod listed_db_tests;
#[cfg(all(test, feature = "db-tests"))]
mod names_db_tests;
#[cfg(all(test, feature = "db-tests"))]
mod older_settled_db_tests;
#[cfg(all(test, feature = "db-tests"))]
mod pressure_db_tests;

pub use listed::{
    ListedAgent, ListedIssue, ListedPullRequest, ListedTask, ListingCursor, MirroredCommand,
    PressuredSandbox,
};
pub use older_settled::{OlderSettled, OlderSettledCount, OlderSettledQuery};
pub use operations::{
    ARCHIVED_LIMIT, BROWSE_LIMIT, FOLLOWED_LIMIT, LISTED_STATUSES, ListingError, ListingFilter,
    READABLE_STATUSES, TaskListing, status_list,
};
pub use pruner::spawn_change_pruner;
