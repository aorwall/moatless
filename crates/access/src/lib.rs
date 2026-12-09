#![cfg_attr(test, expect(clippy::expect_used, reason = "tests fail by panicking"))]

//! Task access: what a task may do, decided by one pure function.
//!
//! Every gate maps what it sees to an [`Operation`] and asks [`decide`]; none
//! holds lever logic of its own. This crate has no database, network or async
//! dependency, and the `access-purity` architecture rule keeps it that way.

mod access;
mod compile;
mod decide;
mod explain;
mod lever;
mod operation;
mod policies;
mod policy;

pub use access::{DelegateLimits, Profile, TaskAccess};
pub use compile::{CompileError, Source, Today, Unrunnable, compile};
pub use decide::{
    DECISION_LOG, Lever, Lineage, Permit, Refusal, decide, decide_at, decide_delegation,
};
pub use explain::{Explained, explain};
pub use lever::{LeverKey, Levers, Names, Value};
pub use operation::{
    Area, MemoryScope, Operation, Place, SecretScope, SourceControlCapability, SourceControlProxy,
    Target, TaskClass,
};
pub use policies::{
    COMPATIBILITY_PREFIX, Declared, Isolation, Known, LeverRow, Origin, Policies, Resolved,
};
pub use policy::{PolicyBody, PolicyError};
