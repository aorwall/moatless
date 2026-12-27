//! Projection of Moatless rows onto the shapes T3's shell contract expects.
//!
//! Everything T3 calls a field name lives here or in the transport above it.
//! Nothing below this module knows the vocabulary: the input is a `Workspace`
//! row, the output is `serde_json::Value` on the wire.

mod bounded;
#[cfg(test)]
mod checked;
mod compact;
mod find;
mod issue;
mod model;
mod origin;
mod project;
mod pull_request;
mod scalar;
mod search;
mod session;
mod shell;
mod shell_delta;
mod shell_wire;
mod subtask;
mod thread_events;
mod transcript;
mod turn;
mod v2;
mod v2_items;
mod v2_lifecycle;
mod v2_provider;
mod v2_run_id;
mod v2_subagents;
mod v2_task_requests;

#[cfg(test)]
mod tests;

pub(crate) use bounded::HistoryCursor;
pub(crate) use bounded::bound_projection;
pub(crate) use bounded::history_page;
pub(crate) use compact::Compactions;
pub(crate) use compact::compact_snapshot;
pub(crate) use compact::with_id_table;
pub(crate) use find::FindStart;
pub(crate) use find::ThreadFind;
pub(crate) use origin::OriginContext;
pub(crate) use project::is_script_icon;
pub(crate) use project::project;
pub(crate) use project::ui_script;
pub(crate) use scalar::instant;
pub(crate) use search::thread_matches;
pub(crate) use session::worktree_path;
pub(crate) use shell_delta::{ShellDeltas, ShellItems};
pub(crate) use shell_wire::ShellWire;
pub(crate) use subtask::subtask;
pub(crate) use thread_events::{NoEvents, ThreadBaseline, ThreadChange};
pub(crate) use turn::turn_id;
pub(crate) use v2::Lineage;
pub(crate) use v2::archived_shell_snapshot_v2;
pub(crate) use v2::listed_threads_v2;
pub(crate) use v2::project_updated_v2;
pub(crate) use v2::shell_snapshot_v2;
pub(crate) use v2::thread_projection;
pub(crate) use v2::thread_removed_v2;
pub(crate) use v2::thread_shell_v2;
pub(crate) use v2::thread_updated_v2;
pub(crate) use v2::turn_count_of_checkpoint;
pub(crate) use v2_run_id::{queued_message_uuid, turn_number_of_run, turn_number_of_thread_run};
pub(crate) use v2_task_requests::{ACTION_REQUEST_PREFIX, HELD_ANSWER_PREFIX, TASK_REQUEST_PREFIX};
