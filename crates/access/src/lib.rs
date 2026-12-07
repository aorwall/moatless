//! Task access: what a task may do, decided by one pure function.
//!
//! Every gate maps what it sees to an [`Operation`] and asks [`decide`]; none
//! holds lever logic of its own. This crate has no database, network or async
//! dependency, and the `access-purity` architecture rule keeps it that way.

mod access;
mod decide;
mod explain;
mod operation;

pub use access::{Profile, TaskAccess};
pub use decide::{DECISION_LOG, Lever, Permit, Refusal, decide};
pub use explain::{Explained, explain};
pub use operation::{Area, MemoryScope, Operation, SourceControlProxy, Target};
