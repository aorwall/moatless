use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Liveness/readiness view of supervised work, read by a process's own probe.
///
/// Records every task whose [`Policy`](crate::Policy) chose to record it as
/// failed. A name leaves the set only through [`recover`](Self::recover), so a
/// process that does not restart its tasks stays degraded until it is replaced.
#[derive(Debug, Default)]
pub struct SupervisorHealth {
    failed: Mutex<BTreeSet<&'static str>>,
}

impl SupervisorHealth {
    /// Names of tasks recorded as failed, in name order. Empty means nothing
    /// tracked here has terminated early.
    pub fn failed_tasks(&self) -> Vec<&'static str> {
        self.guard().iter().copied().collect()
    }

    /// Record a task as failed. Call it only for an
    /// [`Outcome`](crate::Outcome) that is `degraded`.
    pub fn record(&self, name: &'static str) {
        self.guard().insert(name);
    }

    /// Clear a task that was started again and has kept running.
    pub fn recover(&self, name: &'static str) {
        self.guard().remove(name);
    }

    /// A poisoned lock only means a writer panicked mid-insert; the set is
    /// still a valid liveness view, and reporting *less* failure than reality
    /// is the wrong way to fail.
    fn guard(&self) -> MutexGuard<'_, BTreeSet<&'static str>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
