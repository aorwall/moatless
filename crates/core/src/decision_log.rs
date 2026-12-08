//! The decision log: one line per Task access decision a gate makes.

use moatless_access::{DECISION_LOG, Operation, Permit, Refusal, TaskAccess};

/// One gate's decision on one request.
pub struct Decision<'a> {
    /// The gate that asked: `rest`, `git`, `github`, `forgejo` or `service_proxy`.
    pub gate: &'static str,
    pub sandbox_id: &'a str,
    pub task_id: Option<&'a str>,
    pub access: &'a TaskAccess,
    pub operation: Operation,
}

impl Decision<'_> {
    /// Writes the line for `verdict`. `enforced` is false while the gate only
    /// logs, so a refusal reads as one it would make.
    pub fn record(&self, verdict: &Result<Permit, Refusal>, enforced: bool) {
        match verdict {
            Ok(_) => tracing::debug!(
                target: DECISION_LOG,
                gate = self.gate,
                sandbox_id = self.sandbox_id,
                task_id = self.task_id,
                access = self.access.name(),
                operation = ?self.operation,
                verdict = "allow",
                "Task access decision"
            ),
            Err(refusal) => tracing::warn!(
                target: DECISION_LOG,
                gate = self.gate,
                sandbox_id = self.sandbox_id,
                task_id = self.task_id,
                access = self.access.name(),
                operation = ?self.operation,
                verdict = "refuse",
                enforced,
                lever = ?refusal.lever,
                reason = refusal.reason,
                "Task access decision"
            ),
        }
    }
}
