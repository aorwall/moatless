//! Backend compatibility layer for the sandbox gRPC client.
//!
//! The client itself lives in `sandbox-proto`, with the protobuf service it
//! speaks. This module holds the API-schema conversions, and the one status
//! read ([`fetch_agent_status`]) both status resolvers share.

pub use sandbox_proto::client::*;

use moatless_core::config::SandboxConfig;
use sandbox_proto::auth::{SANDBOX_GRPC_KEY_ENV, derive_key};
use tracing::debug;

use super::live_status::AgentStatus;
use super::schemas::{
    BackgroundWatchJobInfo as SchemaBackgroundWatchJobInfo, ManagedCommand as SchemaManagedCommand,
    ManagedCommandState as SchemaManagedCommandState, ScheduledJobInfo as SchemaScheduledJobInfo,
    ScheduledJobKind, WakeupJobInfo as SchemaWakeupJobInfo,
};

/// The keys the backend signs `sandbox_id`'s gRPC calls with, one per token key.
///
/// The signing key's comes last: a pod holds the one derived when it started,
/// and a pod from an older sandbox reads only the first. Empty without
/// `TASK_TOKEN_SECRET`.
pub fn grpc_keys(config: &SandboxConfig, sandbox_id: &str) -> Vec<String> {
    let Some(keys) = &config.task_token_keys else {
        return Vec::new();
    };
    let mut derived: Vec<String> = keys.all().map(|key| derive_key(key, sandbox_id)).collect();
    derived.rotate_left(1);
    derived
}

/// The env a sandbox needs to check [`grpc_keys`]' MACs: its key, derived
/// from the signing key; empty without one.
pub fn grpc_auth_env(config: &SandboxConfig, sandbox_id: &str) -> Vec<(&'static str, String)> {
    config
        .task_token_keys
        .iter()
        .map(|keys| (SANDBOX_GRPC_KEY_ENV, derive_key(keys.signing(), sandbox_id)))
        .collect()
}

/// Snapshot of the agent's gRPC status response — state, scheduled jobs, and
/// live background processes.
///
/// Identical between the Docker and Kubernetes status resolvers: both derive
/// it from the same [`SandboxConnector`] call, with no provider-specific
/// signal in it.
#[derive(Debug)]
pub struct AgentStatusSnapshot {
    pub status: Option<AgentStatus>,
    pub scheduled_jobs: Vec<SchemaScheduledJobInfo>,
    pub commands: Vec<SchemaManagedCommand>,
}

impl AgentStatusSnapshot {
    /// The Sandbox's Agent is unreachable, so no raw Agent signal exists.
    fn unreachable() -> Self {
        Self {
            status: None,
            scheduled_jobs: Vec::new(),
            commands: Vec::new(),
        }
    }
}

/// Query the sandbox for current agent status via gRPC.
///
/// Only meaningful when the sandbox is running: any gRPC error (timeout,
/// unavailable, etc.) means the Agent is unreachable rather than idle.
pub async fn fetch_agent_status(
    task_id: &str,
    connector: &dyn SandboxConnector,
) -> AgentStatusSnapshot {
    let client = match connector.sandbox_client(task_id).await {
        Ok(c) => c,
        Err(e) => {
            debug!(task_id = %task_id, error = %e, "Failed to create gRPC client for agent status");
            return AgentStatusSnapshot::unreachable();
        }
    };

    match client.get_agent_status_for_task(Some(task_id)).await {
        Ok(resp) => AgentStatusSnapshot {
            status: Some(AgentStatus::try_from(resp.status.as_str()).unwrap_or_else(|_| {
                debug!(task_id = %task_id, status = %resp.status, "Unrecognized agent status from gRPC");
                AgentStatus::Unknown
            })),
            scheduled_jobs: resp
                .scheduled_jobs
                .into_iter()
                .filter_map(scheduled_job_info_from_proto)
                .collect(),
            commands: resp
                .commands
                .into_iter()
                .map(managed_command_from_proto)
                .collect(),
        },
        Err(e) => {
            debug!(task_id = %task_id, error = %e, "Failed to fetch agent status via gRPC");
            AgentStatusSnapshot::unreachable()
        }
    }
}

// The schema types are defined in `moatless-api-schemas`; `sandbox_proto` is a
// separate crate, so these proto conversions cannot be inherent or `From` impls
// (orphan rule) and live here as free functions in the crate that names both.

/// Converts a proto `ManagedCommand` into the API schema.
///
/// An unrecognised state reads as `Running`: treating an unknown-but-in-flight
/// state as finished would let the reaper stop the pod underneath it. `Queued`
/// reads as `Running` too, rather than adding a value T3 Code's decoder may
/// reject.
pub fn managed_command_from_proto(proto: sandbox_proto::ManagedCommand) -> SchemaManagedCommand {
    let state = match proto.state() {
        sandbox_proto::ManagedCommandState::Exited => SchemaManagedCommandState::Exited,
        sandbox_proto::ManagedCommandState::TimedOut => SchemaManagedCommandState::TimedOut,
        sandbox_proto::ManagedCommandState::Killed => SchemaManagedCommandState::Killed,
        sandbox_proto::ManagedCommandState::Queued
        | sandbox_proto::ManagedCommandState::Running
        | sandbox_proto::ManagedCommandState::Unspecified => SchemaManagedCommandState::Running,
    };
    SchemaManagedCommand {
        id: proto.id,
        command: proto.command,
        label: proto.label,
        pid: proto.pid,
        started_at_unix_ms: proto.started_at_unix_ms,
        timeout_secs: proto.timeout_secs,
        deadline_unix_ms: proto.deadline_unix_ms,
        state,
        exit_code: proto.exit_code,
        log_path: proto.log_path,
        finished_at_unix_ms: proto.finished_at_unix_ms,
    }
}

/// Convert a proto `ScheduledJobInfo` into the API schema.
///
/// Returns `None` for forward-compat unknown variants (proto `kind` is `None`)
/// so callers can silently drop them.
pub fn scheduled_job_info_from_proto(
    proto: sandbox_proto::ScheduledJobInfo,
) -> Option<SchemaScheduledJobInfo> {
    let sandbox_proto::ScheduledJobInfo {
        id,
        registered_at_unix_ms,
        kind,
    } = proto;
    let kind = match kind? {
        sandbox_proto::scheduled_job_info::Kind::Wakeup(w) => {
            ScheduledJobKind::Wakeup(SchemaWakeupJobInfo {
                reason: w.reason,
                prompt_preview: w.prompt_preview,
                wakeup_at_unix_ms: w.wakeup_at_unix_ms,
            })
        }
        sandbox_proto::scheduled_job_info::Kind::BackgroundWatch(b) => {
            ScheduledJobKind::BackgroundWatch(SchemaBackgroundWatchJobInfo {
                command_count: b.command_count,
                commands: b.commands,
            })
        }
    };
    Some(SchemaScheduledJobInfo {
        id,
        registered_at_unix_ms,
        kind,
    })
}
