//! Tells each Member's agent, on its next turn, that this sandbox ran short of
//! memory or workspace disk while it kept running.
//!
//! A kill of one process, or a volume near its cap, ends no turn and leaves no
//! restart note, so without this the agent reads only the symptom. Each notice
//! also goes to the task feed as a `resource_pressure` event, and
//! [`crate::resource_pressure`] keeps the backend's copy of the current level.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::resource_pressure::PressureReporter;
use crate::state::SandboxState;

const MEMORY_EVENTS_PATH: &str = "/sys/fs/cgroup/memory.events";
const POLL: Duration = Duration::from_secs(5);
/// How often the workspace volume is measured: a walk of every file under it.
const DISK_EVERY: Duration = Duration::from_secs(30);
/// The share of the volume limit that sends a notice.
const DISK_WARN_PERCENT: u64 = 90;
/// The share the volume must fall under before another notice can go.
const DISK_REARM_PERCENT: u64 = 80;

pub fn spawn(state: SandboxState, cancel: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(watch(state, cancel))
}

async fn watch(state: SandboxState, cancel: CancellationToken) {
    let volume_limit = state
        .config
        .workspace_limit
        .as_deref()
        .and_then(|raw| {
            raw.parse::<moatless_workspace_types::workspace::Memory>()
                .ok()
        })
        .map(|limit| limit.bytes());
    let mounts = volume_mounts(Path::new(&state.config.home_dir));
    let mut oom = OomCounter::default();
    let mut disk = DiskAlarm::default();
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_measured: Option<tokio::time::Instant> = None;
    let mut pressure = PressureReporter::default();
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        let kills = std::fs::read_to_string(MEMORY_EVENTS_PATH)
            .ok()
            .and_then(|events| oom_kills(&events));
        if oom.rose(kills) {
            pressure.oom_killed();
            notify(&state, "memory", oom_notice).await;
        }
        // Read each tick, so an in-place resize is followed.
        if let (Some(used), Some(limit)) = (
            crate::memory_watch::used_bytes(),
            crate::limits::memory_limit_bytes(),
        ) {
            pressure.memory(used, limit);
        }

        if let Some(limit) = volume_limit
            && last_measured.is_none_or(|at| at.elapsed() >= DISK_EVERY)
        {
            last_measured = Some(tokio::time::Instant::now());
            let (paths, stop) = (mounts.clone(), cancel.clone());
            match tokio::task::spawn_blocking(move || measure(&paths, &stop)).await {
                Ok(used) => {
                    pressure.disk(used, limit);
                    let percent = used.saturating_mul(100) / limit.max(1);
                    if disk.fires(percent) {
                        notify(&state, "workspace_volume", |task_id| {
                            disk_notice(task_id, percent, &crate::limits::format_gib(limit))
                        })
                        .await;
                    }
                }
                Err(error) => warn!(%error, "measuring the workspace volume failed"),
            }
        }
        // A cancelled walk returns a partial total, which would read as calm.
        if cancel.is_cancelled() {
            return;
        }
        pressure
            .send_if_due(state.backend_client.as_ref(), &state.config.task_id)
            .await;
    }
}

/// The `oom_kill` count from cgroup v2's `memory.events`.
fn oom_kills(events: &str) -> Option<u64> {
    events
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill "))?
        .trim()
        .parse()
        .ok()
}

/// Whether the kill count rose since the last reading. The first reading only
/// sets the baseline: kills before this container started are not news.
#[derive(Debug, Default)]
struct OomCounter {
    last: Option<u64>,
}

impl OomCounter {
    fn rose(&mut self, now: Option<u64>) -> bool {
        let Some(now) = now else { return false };
        let rose = self.last.is_some_and(|last| now > last);
        self.last = Some(now);
        rose
    }
}

/// One notice per climb over [`DISK_WARN_PERCENT`]; the next can go once the
/// volume falls under [`DISK_REARM_PERCENT`].
#[derive(Debug)]
struct DiskAlarm {
    armed: bool,
}

impl Default for DiskAlarm {
    fn default() -> Self {
        Self { armed: true }
    }
}

impl DiskAlarm {
    fn fires(&mut self, percent: u64) -> bool {
        if percent < DISK_REARM_PERCENT {
            self.armed = true;
        }
        let fires = self.armed && percent >= DISK_WARN_PERCENT;
        if fires {
            self.armed = false;
        }
        fires
    }
}

/// The mount points the workspace volume backs, as the resource-limits note
/// lists them. A path that is not a mount point lives on the container's own
/// filesystem and is not charged to the volume.
fn volume_mounts(home: &Path) -> Vec<PathBuf> {
    [
        PathBuf::from("/opt/moatless"),
        PathBuf::from("/tmp"),
        PathBuf::from("/opt/cargo/registry"),
        PathBuf::from("/opt/cargo/git"),
        home.join(".m2"),
    ]
    .into_iter()
    .filter(|path| is_mount_point(path))
    .collect()
}

fn is_mount_point(path: &Path) -> bool {
    let (Ok(own), Some(Ok(parent))) = (
        std::fs::metadata(path),
        path.parent().map(std::fs::metadata),
    ) else {
        return false;
    };
    own.dev() != parent.dev()
}

/// Bytes allocated under each of `roots`, staying on each root's filesystem as
/// `du -sx` does. Stops early when `stop` is cancelled.
///
/// Each inode counts once, as in `du`: `/tmp` and the toolchain caches are
/// subPath mounts of the volume at `/opt/moatless`, so its walk reaches them too.
fn measure(roots: &[PathBuf], stop: &CancellationToken) -> u64 {
    let mut total = 0;
    let mut seen = HashSet::new();
    for root in roots {
        let Ok(meta) = std::fs::symlink_metadata(root) else {
            continue;
        };
        let device = meta.dev();
        if !seen.insert((device, meta.ino())) {
            continue;
        }
        total += meta.blocks() * 512;
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            if stop.is_cancelled() {
                return total;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if meta.dev() != device {
                    continue;
                }
                if (meta.is_dir() || meta.nlink() > 1) && !seen.insert((device, meta.ino())) {
                    continue;
                }
                total += meta.blocks() * 512;
                if meta.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
    }
    total
}

fn oom_notice(task_id: &str) -> String {
    format!(
        "A process in this sandbox was killed for using more memory than the \
         container's limit (`/sys/fs/cgroup/memory.max`). Run `moat tasks resources \
         {task_id}` to see the limit and whether this deployment lets you raise it."
    )
}

fn disk_notice(task_id: &str, percent: u64, limit: &str) -> String {
    format!(
        "The workspace volume is {percent}% full of its {limit} limit. When it fills, \
         the pod is evicted or writes fail. Delete build output and caches you no \
         longer need, or run `moat tasks resources {task_id}` to see how far the \
         limit can be raised."
    )
}

/// Hold the notice for every Member's next turn, and report it to the feed.
async fn notify(state: &SandboxState, cause: &'static str, text: impl Fn(&str) -> String) {
    for context in state.task_contexts_snapshot().await {
        context.push_system_note(
            cause,
            format!(
                "<sandbox-resource-note>\n{}\n</sandbox-resource-note>\n\n",
                text(&context.task_id)
            ),
        );
    }
    let message = text(&state.config.task_id);
    let payload = serde_json::json!({
        "lifecycleEvent": "resource_pressure",
        "resourceCause": cause,
        "message": message,
    });
    match serde_json::to_string(&payload) {
        Ok(payload_json) => {
            // reason: the outbox logs a refusal itself, and the notes above
            // already hold the notice for the agent.
            let _ = state.events.enqueue(sandbox_proto::PublishEventRequest {
                task_id: state.config.task_id.clone(),
                event_type: sandbox_proto::EventType::Sandbox as i32,
                sub_type: "resource_pressure".to_string(),
                payload_json,
                event_id: String::new(),
                sequence: 0,
                run_id: String::new(),
            });
        }
        Err(error) => warn!(%error, "failed to serialize a resource pressure event"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oom_kill_is_read_from_memory_events() {
        let events = "low 0\nhigh 0\nmax 12\noom 3\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(oom_kills(events), Some(2));
        assert_eq!(oom_kills("oom_group_kill 4\n"), None);
    }

    #[test]
    fn a_rise_in_oom_kills_sends_one_notice() {
        let mut counter = OomCounter::default();
        let notices: Vec<bool> = [Some(1), Some(1), Some(2), None, Some(2), Some(4)]
            .into_iter()
            .map(|now| counter.rose(now))
            .collect();
        assert_eq!(notices, [false, false, true, false, false, true]);
    }

    #[test]
    fn the_disk_notice_fires_at_90_and_rearms_under_80() {
        let mut alarm = DiskAlarm::default();
        let fired: Vec<bool> = [50, 91, 95, 85, 92, 79, 90]
            .into_iter()
            .map(|percent| alarm.fires(percent))
            .collect();
        assert_eq!(fired, [false, true, false, false, false, false, true]);
    }

    #[test]
    fn measuring_counts_files_under_a_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("target")).expect("mkdir");
        std::fs::write(dir.path().join("target/big"), vec![1u8; 64 * 1024]).expect("write");
        let used = measure(&[dir.path().to_path_buf()], &CancellationToken::new());
        assert!(used >= 64 * 1024, "{used}");
    }

    #[test]
    fn a_directory_or_file_reached_twice_counts_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let nested = root.join("tmp");
        std::fs::create_dir(&nested).expect("mkdir");
        std::fs::write(nested.join("big"), vec![1u8; 64 * 1024]).expect("write");
        // XFS charges a directory no blocks until its entries outgrow the inode.
        for i in 0..200 {
            std::fs::write(nested.join(format!("empty-{i}")), "").expect("write");
        }
        std::fs::hard_link(nested.join("big"), root.join("link")).expect("hard link");
        let once = measure(std::slice::from_ref(&root), &CancellationToken::new());
        assert!((64 * 1024..128 * 1024).contains(&once), "{once}");
        assert_eq!(
            measure(&[root.clone(), nested.clone()], &CancellationToken::new()),
            once
        );
        assert_eq!(measure(&[nested, root], &CancellationToken::new()), once);
    }

    #[test]
    fn notices_name_the_task() {
        assert!(oom_notice("t1").contains("moat tasks resources t1"));
        assert!(disk_notice("t1", 92, "30 GiB").contains("92% full of its 30 GiB limit"));
    }
}
