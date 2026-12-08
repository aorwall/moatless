//! The decision log: one line per Task access decision a gate makes.

use moatless_access::{DECISION_LOG, Operation, OutsideParent, Permit, Refusal, TaskAccess};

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

/// Writes the line for a child Task compiled outside its parent's
/// `profiles`, which the Pod gate would refuse.
pub fn record_outside_parent(task_id: &str, parent_task_id: &str, outside: &OutsideParent) {
    tracing::warn!(
        target: DECISION_LOG,
        task_id,
        parent_task_id,
        verdict = "would_refuse",
        lever = "profiles",
        parent_profile = outside.parent_profile.as_deref(),
        parent_isolation = outside.parent_isolation.as_str(),
        parent_profiles = outside.parent_profiles,
        child_profile = outside.child_profile.as_deref(),
        child_isolation = outside.child_isolation.as_str(),
        "Child Task runs on a profile its parent does not allow"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use moatless_access::Isolation;

    use super::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_sealed_parents_child_on_another_profile_logs_would_refuse() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let outside = OutsideParent {
            parent_profile: Some("prod-observability".into()),
            parent_isolation: Isolation::Sealed,
            parent_profiles: "prod-observability".into(),
            child_profile: Some("nonprod".into()),
            child_isolation: Isolation::Trusted,
        };
        tracing::subscriber::with_default(subscriber, || {
            record_outside_parent("child", "parent", &outside);
        });
        let line = String::from_utf8(captured.0.lock().expect("lock").clone()).expect("utf-8");
        for field in [
            "moatless::decision",
            "verdict=\"would_refuse\"",
            "lever=\"profiles\"",
            "parent_profile=\"prod-observability\"",
            "parent_isolation=\"sealed\"",
            "child_profile=\"nonprod\"",
            "child_isolation=\"trusted\"",
        ] {
            assert!(line.contains(field), "{field} in {line}");
        }
    }
}
