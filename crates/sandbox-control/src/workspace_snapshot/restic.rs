//! Reading a stopped task's workspace out of its `restic` repository.
//!
//! One repository per task, under `<prefix>/<task_id>/repo`, opened with the
//! password derived from the deployment's master secret. The sandbox writes it
//! (`crates/sandbox/src/workspace_sync/restic.rs`); this is the read half.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moatless_core::workspace_repository::derive_repository_password;
use moatless_ports::sandbox::{
    SnapshotError, SnapshotFile, SnapshotListing, WorkspaceSnapshotSource,
};
use moatless_s3::{ResticS3Backend, S3Storage};
use moatless_sandbox_runtime::storage::{SNAPSHOT_ROOT, workspace_repository_prefix};
use rustic_core::repofile::{NodeType, SnapshotFile as ResticSnapshot};
use rustic_core::{
    Credentials, FileType, Id, IndexedFullStatus, LsOptions, ReadBackend, Repository,
    RepositoryBackends, RepositoryOptions,
};
use sandbox_proto::RESTIC_CACHE_DIR;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use super::tree::{SnapshotNode, dir_prefix, listing_under, resolve, search_under};

/// How long an open repository is read without asking S3 whether it changed. A
/// running task can snapshot again while one is held, so this bounds how long a
/// listing can describe the previous generation.
const REPOSITORY_TTL: Duration = Duration::from_secs(30);

/// How long an open repository nobody reads stays held, to be kept if its
/// [`generation`] has not moved. Longer than the ~60 s a T3 client waits
/// between polls, or each poll pays the whole open.
const REPOSITORY_IDLE: Duration = Duration::from_mins(5);

/// Cache slots held at once, bounding memory: an indexed repository holds its
/// whole pack index.
///
/// [`Entry::Absent`] slots share the budget and rebuild free, so idle tasks can
/// evict a live index — one repeated open, never a wrong answer.
const REPOSITORY_CACHE_CAP: usize = 32;

#[derive(Clone)]
struct Cached {
    repo: Arc<Repository<IndexedFullStatus>>,
    /// The snapshot `nodes` was walked from. Reads address through it rather
    /// than re-resolving `latest`, so a snapshot written inside the TTL cannot
    /// move a read onto trees the held index does not cover.
    snapshot: Arc<ResticSnapshot>,
    nodes: Arc<Vec<SnapshotNode>>,
    synced_at: DateTime<Utc>,
    generation: Generation,
    /// When `generation` was last seen to be the stored one.
    checked: Instant,
}

/// A cache slot. `Absent` is held so a task holding no repository does not
/// probe `config` again on every read, list and search.
enum Entry {
    Open(Cached),
    Absent(Instant),
}

impl Entry {
    fn checked(&self) -> Instant {
        match self {
            Self::Open(cached) => cached.checked,
            Self::Absent(at) => *at,
        }
    }

    /// Whether the slot is still worth its memory.
    fn retained(&self) -> bool {
        match self {
            Self::Open(cached) => cached.checked.elapsed() < REPOSITORY_IDLE,
            Self::Absent(at) => at.elapsed() < REPOSITORY_TTL,
        }
    }
}

/// [`WorkspaceSnapshotSource`] over the per-task `restic` repository.
pub struct ResticWorkspaceSnapshots {
    storage: S3Storage,
    bucket: String,
    prefix: String,
    master_secret: String,
    cache: Mutex<HashMap<String, Entry>>,
    /// One lock per task, so concurrent misses pay the open once. A file tree
    /// opening several files at a time is exactly that shape, and each open is
    /// the ~400 ms scrypt derivation below.
    opening: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl ResticWorkspaceSnapshots {
    pub fn new(storage: S3Storage, bucket: String, prefix: String, master_secret: String) -> Self {
        Self {
            storage,
            bucket,
            prefix,
            master_secret,
            cache: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
        }
    }

    /// The task's open repository, file set, and the time of its latest
    /// snapshot — from cache when fresh.
    ///
    /// Opening is what this cache exists for: scrypt key derivation costs
    /// ~400ms CPU, 85% of a cold read, and doesn't shrink on a faster network.
    async fn opened(&self, task_id: &str) -> Result<Cached, SnapshotError> {
        if let Some(hit) = self.cached(task_id).await {
            return hit;
        }

        // One opener per task. Whoever loses the race re-checks the cache and
        // finds the winner's entry rather than deriving the key a second time.
        let gate = {
            let mut opening = self.opening.lock().await;
            // A gate the map alone holds has no opener behind it. Without this
            // the map grows one permanent entry per task ever browsed — the
            // same axis `REPOSITORY_CACHE_CAP` bounds the cache on.
            opening.retain(|_, gate| Arc::strong_count(gate) > 1);
            Arc::clone(
                opening
                    .entry(task_id.to_string())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _opening = gate.lock().await;
        if let Some(hit) = self.cached(task_id).await {
            return hit;
        }

        let backend = ResticS3Backend::new(
            self.storage.clone(),
            self.bucket.clone(),
            &workspace_repository_prefix(&self.prefix, task_id),
        );
        if let Some(held) = self.revalidated(task_id, &backend).await? {
            return Ok(held);
        }
        let password = derive_repository_password(&self.master_secret, task_id);

        // `rustic_core` is synchronous throughout, so the whole open and tree
        // walk happens inside one `spawn_blocking` and no repository value is
        // ever held across an `.await`.
        let opened = tokio::task::spawn_blocking(move || open_and_walk(&backend, &password))
            .await
            .map_err(|err| {
                SnapshotError::Unavailable(format!("repository read panicked: {err}"))
            })?;

        let opened = match opened {
            Ok(opened) => opened,
            Err(SnapshotError::NoSnapshot) => {
                self.store(task_id, Entry::Absent(Instant::now())).await;
                return Err(SnapshotError::NoSnapshot);
            }
            Err(other) => return Err(other),
        };

        debug!(task_id = %task_id, files = opened.nodes.len(), "Opened a workspace restic repository");
        self.store(task_id, Entry::Open(opened.clone())).await;
        Ok(opened)
    }

    /// The expired entry the task still holds, fresh again, when the stored
    /// repository is the one it was opened from.
    async fn revalidated(
        &self,
        task_id: &str,
        backend: &ResticS3Backend,
    ) -> Result<Option<Cached>, SnapshotError> {
        let held = match self.cache.lock().await.get(task_id) {
            Some(Entry::Open(cached)) => cached.clone(),
            _ => return Ok(None),
        };
        let backend = backend.clone();
        let stored = tokio::task::spawn_blocking(move || generation(&backend))
            .await
            .map_err(|err| {
                SnapshotError::Unavailable(format!("repository listing panicked: {err}"))
            })??;
        if stored != held.generation {
            return Ok(None);
        }
        let held = Cached {
            checked: Instant::now(),
            ..held
        };
        self.store(task_id, Entry::Open(held.clone())).await;
        Ok(Some(held))
    }

    /// A fresh cache entry for the task, or `None` when it has to be opened.
    async fn cached(&self, task_id: &str) -> Option<Result<Cached, SnapshotError>> {
        let cache = self.cache.lock().await;
        match cache.get(task_id) {
            Some(entry) if entry.checked().elapsed() < REPOSITORY_TTL => match entry {
                Entry::Open(cached) => Some(Ok(cached.clone())),
                Entry::Absent(_) => Some(Err(SnapshotError::NoSnapshot)),
            },
            _ => None,
        }
    }

    async fn store(&self, task_id: &str, entry: Entry) {
        let mut cache = self.cache.lock().await;
        cache.retain(|_, held| held.retained());
        if !cache.contains_key(task_id)
            && cache.len() >= REPOSITORY_CACHE_CAP
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, held)| held.checked())
                .map(|(id, _)| id.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(task_id.to_string(), entry);
    }
}

/// The snapshot and index files a repository holds, by id.
///
/// Both, because a prune rewrites the index and deletes packs while the latest
/// snapshot stays: a held index would go on naming packs that are gone.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Generation {
    snapshots: BTreeSet<Id>,
    indexes: BTreeSet<Id>,
}

/// What the repository holds now, for two listings and no key derivation.
fn generation(backend: &ResticS3Backend) -> Result<Generation, SnapshotError> {
    let ids = |tpe: FileType| {
        backend
            .list(tpe)
            .map(BTreeSet::from_iter)
            .map_err(|err| SnapshotError::Unavailable(format!("repository will not list: {err}")))
    };
    Ok(Generation {
        snapshots: ids(FileType::Snapshot)?,
        indexes: ids(FileType::Index)?,
    })
}

/// Open the repository and walk its latest snapshot into a flat file set.
fn open_and_walk(backend: &ResticS3Backend, password: &str) -> Result<Cached, SnapshotError> {
    let backends = RepositoryBackends::new(Arc::new(backend.clone()), None);
    let options = RepositoryOptions::default().cache_dir(RESTIC_CACHE_DIR);
    let repo = Repository::new(&options, &backends)
        .map_err(|err| SnapshotError::Unavailable(format!("repository is unusable: {err}")))?;

    // A missing `config` object is a task that has never snapshotted, not an
    // outage. The port is explicit that the two must not read alike.
    match repo.config_id() {
        Ok(None) => return Err(SnapshotError::NoSnapshot),
        Ok(Some(_)) => {}
        Err(err) => {
            return Err(SnapshotError::Unavailable(format!(
                "repository config is unreadable: {err}"
            )));
        }
    }

    // Listed before the open, so a snapshot written during it reads as a change
    // rather than as part of what was walked.
    let generation = generation(backend)?;
    let checked = Instant::now();

    let repo = repo
        .open(&Credentials::password(password))
        .map_err(|err| SnapshotError::Unavailable(format!("repository will not open: {err}")))?
        .to_indexed()
        .map_err(|err| {
            SnapshotError::Unavailable(format!("repository index is unusable: {err}"))
        })?;

    let snapshot = match repo.get_snapshot_from_str("latest", |_| true) {
        Ok(snapshot) => snapshot,
        // A repository with a `config` but no snapshot is a sandbox that
        // initialised the repository and was stopped before its first sync.
        Err(err) => {
            debug!(error = %err, "Workspace repository holds no snapshot yet");
            return Err(SnapshotError::NoSnapshot);
        }
    };
    let synced_at = DateTime::from_timestamp(
        snapshot.time.timestamp().as_second(),
        snapshot.time.timestamp().subsec_nanosecond().unsigned_abs(),
    )
    .unwrap_or_else(|| {
        warn!(time = %snapshot.time, "Snapshot timestamp will not convert; reporting now");
        Utc::now()
    });

    let root = repo
        .node_from_snapshot_and_path(&snapshot, SNAPSHOT_ROOT)
        .map_err(|err| {
            SnapshotError::Unavailable(format!("snapshot has no `{SNAPSHOT_ROOT}` tree: {err}"))
        })?;

    let mut nodes = Vec::new();
    let streamer = repo
        .ls(&root, &LsOptions::default())
        .map_err(|err| SnapshotError::Unavailable(format!("snapshot tree is unwalkable: {err}")))?;
    for item in streamer {
        let (path, node) = item
            .map_err(|err| SnapshotError::Unavailable(format!("snapshot tree is broken: {err}")))?;
        // Directories are dropped: the listing synthesises them from file
        // paths.
        let symlink = match &node.node_type {
            NodeType::Dir => continue,
            NodeType::Symlink { linktarget, .. } => Some(linktarget.clone()),
            _ => None,
        };
        nodes.push(SnapshotNode {
            path: path.to_string_lossy().into_owned(),
            size: node.meta.size,
            symlink,
        });
    }

    Ok(Cached {
        repo: Arc::new(repo),
        snapshot: Arc::new(snapshot),
        nodes: Arc::new(nodes),
        synced_at,
        generation,
        checked,
    })
}

#[async_trait]
impl WorkspaceSnapshotSource for ResticWorkspaceSnapshots {
    /// No path-safety check: `resolve` only ever returns a path already present
    /// in the walked node set, so a caller cannot address anything the snapshot
    /// does not hold.
    async fn read(&self, task_id: &str, path: &str) -> Result<SnapshotFile, SnapshotError> {
        let held = self.opened(task_id).await?;
        let stored = resolve(&held.nodes, path.trim_start_matches('/'))
            .ok_or(SnapshotError::NotFound)?
            .to_string();

        let repo = Arc::clone(&held.repo);
        let snapshot = Arc::clone(&held.snapshot);
        let synced_at = held.synced_at;
        tokio::task::spawn_blocking(move || {
            // `resolve` already found the path in this snapshot's node set, so
            // a failure here is the repository, not a missing file. Reporting
            // it as `NotFound` would send an outage to the caller as an
            // answer, and `t3code` would log nothing.
            let node = repo
                .node_from_snapshot_and_path(&snapshot, &format!("{SNAPSHOT_ROOT}/{stored}"))
                .map_err(|err| {
                    SnapshotError::Unavailable(format!("file `{stored}` is unresolvable: {err}"))
                })?;
            let file = repo.open_file(&node).map_err(|err| {
                SnapshotError::Unavailable(format!("file `{stored}` will not open: {err}"))
            })?;
            let size = usize::try_from(node.meta.size).map_err(|_| {
                SnapshotError::Unavailable(format!("file `{stored}` is too large to read"))
            })?;
            let content = repo.read_file_at(&file, 0, size).map_err(|err| {
                SnapshotError::Unavailable(format!("file `{stored}` is unreadable: {err}"))
            })?;
            Ok(SnapshotFile {
                content: content.to_vec(),
                synced_at,
            })
        })
        .await
        .map_err(|err| SnapshotError::Unavailable(format!("file read panicked: {err}")))?
    }

    async fn list(
        &self,
        task_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<SnapshotListing, SnapshotError> {
        let held = self.opened(task_id).await?;
        Ok(SnapshotListing {
            entries: listing_under(&held.nodes, &dir_prefix(path), recursive),
            synced_at: held.synced_at,
        })
    }

    async fn search(
        &self,
        task_id: &str,
        query: &str,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<SnapshotListing, SnapshotError> {
        let held = self.opened(task_id).await?;
        Ok(SnapshotListing {
            entries: search_under(&held.nodes, query, case_sensitive, limit),
            synced_at: held.synced_at,
        })
    }
}

#[cfg(test)]
mod tests;
