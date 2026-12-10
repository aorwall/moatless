//! The decision log: one line per Task access decision a gate makes.

use moatless_access::{DECISION_LOG, Operation, Permit, Refusal, TaskAccess};

/// One gate's decision on one request.
pub struct Decision<'a> {
    /// The gate that asked: `rest`, `git`, `github` or `forgejo`.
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
        self.write(verdict, enforced, None);
    }

    /// [`Self::record`] for a verdict from `decide_at`, naming the place.
    pub fn record_at(&self, place: &str, verdict: &Result<Permit, Refusal>, enforced: bool) {
        self.write(verdict, enforced, Some(place));
    }

    fn write(&self, verdict: &Result<Permit, Refusal>, enforced: bool, place: Option<&str>) {
        match verdict {
            Ok(_) => tracing::debug!(
                target: DECISION_LOG,
                gate = self.gate,
                sandbox_id = self.sandbox_id,
                task_id = self.task_id,
                access = self.access.name(),
                operation = ?self.operation,
                place,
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
                place,
                verdict = "refuse",
                enforced,
                lever = ?refusal.lever,
                reason = refusal.reason,
                "Task access decision"
            ),
        }
    }
}

/// The Task access of the Sandbox a request came from, which the auth
/// middleware puts in the request's extensions for a handler that resolves a
/// place the route table cannot see.
#[derive(Debug, Clone)]
pub struct SandboxCaller {
    pub sandbox_id: String,
    pub access: std::sync::Arc<TaskAccess>,
}

impl SandboxCaller {
    /// Logs `decide`'s verdict on `operation` as `gate`, and returns it.
    pub fn decide(&self, gate: &'static str, operation: Operation) -> Result<Permit, Refusal> {
        let verdict = moatless_access::decide(&self.access, operation);
        self.decision(gate, operation).record(&verdict, false);
        verdict
    }

    /// [`Self::decide`] for a gate that refuses what `decide` refuses, so its
    /// line reads `enforced`.
    pub fn enforce(&self, gate: &'static str, operation: Operation) -> Result<Permit, Refusal> {
        let verdict = moatless_access::decide(&self.access, operation);
        self.decision(gate, operation).record(&verdict, true);
        verdict
    }

    /// Logs `decide_at`'s verdict on `operation` at `place` as `gate`, and
    /// returns it.
    pub fn decide_at(
        &self,
        gate: &'static str,
        operation: Operation,
        place: moatless_access::Place<'_>,
    ) -> Result<Permit, Refusal> {
        let verdict = moatless_access::decide_at(&self.access, operation, place);
        self.decision(gate, operation)
            .record_at(&format!("{place:?}"), &verdict, false);
        verdict
    }

    /// [`Self::decide`], naming `what` the handler saw as the place.
    pub fn decide_on(
        &self,
        gate: &'static str,
        operation: Operation,
        what: &str,
    ) -> Result<Permit, Refusal> {
        let verdict = moatless_access::decide(&self.access, operation);
        self.decision(gate, operation)
            .record_at(what, &verdict, false);
        verdict
    }

    fn decision(&self, gate: &'static str, operation: Operation) -> Decision<'_> {
        Decision {
            gate,
            sandbox_id: &self.sandbox_id,
            task_id: Some(&self.sandbox_id),
            access: &self.access,
            operation,
        }
    }
}
