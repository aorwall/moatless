//! The [`Operation`] each backend gRPC call attempts. Every call acts on the
//! task its grant names, which [`super::SandboxAuthorizer`] has already bound
//! to the caller's Sandbox, so each is that task's read or drive.
//!
//! `route-coverage` in `tooling/arch-rules` holds [`CALLS`] to the
//! `BackendSandboxService` calls in `sandbox.proto`.

use moatless_access::{Operation, Target};

const READ: Operation = Operation::ReadTask(Target::Own);
const DRIVE: Operation = Operation::DriveTask(Target::Own);

/// The gRPC service every entry belongs to.
const SERVICE: &str = "/sandbox.v1.BackendSandboxService/";

/// Each call by its method name in `sandbox.proto`.
pub(crate) const CALLS: &[(&str, Operation)] = &[
    ("PublishEvent", DRIVE),
    ("GetPendingMessages", READ),
    ("AcknowledgeMessages", DRIVE),
    ("GetCredentials", READ),
    ("GetSystemPrompt", READ),
    ("DownloadUploadChunked", READ),
    ("RecoverInterruptedRun", DRIVE),
    ("UploadTranscript", DRIVE),
    ("DownloadTranscript", READ),
    ("FetchPlugin", READ),
    ("AppendTrajectory", DRIVE),
    ("ReadTrajectory", READ),
    ("GetWorkspaceSyncUrls", DRIVE),
    ("GetWorkspaceRepositoryAccess", READ),
    ("ReportWorkspaceSync", DRIVE),
    ("RecordUnreportedCommands", DRIVE),
    ("TakeUnreportedCommands", DRIVE),
    ("ReportResourcePressure", DRIVE),
    ("GetLastStopCause", READ),
    ("EnqueueSandboxMessage", DRIVE),
];

/// The operation the call at HTTP/2 `path` attempts; `None` for a call
/// [`CALLS`] has no entry for.
pub(crate) fn operation(path: &str) -> Option<Operation> {
    let method = path.strip_prefix(SERVICE)?;
    CALLS
        .iter()
        .find(|(name, _)| *name == method)
        .map(|(_, operation)| *operation)
}

/// Marks each call with its [`Operation`] for the authorizer's decision-log
/// line, and logs a call with no entry. Refuses nothing: the route table is
/// log-only for one release.
pub(crate) fn mark<B>(mut request: axum::http::Request<B>) -> axum::http::Request<B> {
    if let Some(operation) = operation(request.uri().path()) {
        request.extensions_mut().insert(operation);
    } else {
        tracing::warn!(
            target: moatless_access::DECISION_LOG,
            gate = "grpc",
            path = request.uri().path(),
            verdict = "refuse",
            enforced = false,
            "Task access decision: no operation names this call"
        );
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_call_is_read_or_drive_of_its_own_task() {
        assert_eq!(
            operation("/sandbox.v1.BackendSandboxService/PublishEvent"),
            Some(DRIVE)
        );
        assert_eq!(
            operation("/sandbox.v1.BackendSandboxService/GetCredentials"),
            Some(READ)
        );
        assert_eq!(operation("/sandbox.v1.BackendSandboxService/Nope"), None);
        assert_eq!(operation("/sandbox.v1.SandboxService/ExecuteAgent"), None);
    }
}
