//! Workspace durability shared by startup, Turn completion and shutdown.

mod file_set;
mod fork_git;
mod git_index;
mod notices;
mod phases;
mod restic;
mod sync;
mod volume;
pub use git_index::refresh_git_indexes;
pub use sync::*;
mod rescue;
pub use rescue::rescue;
