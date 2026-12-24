//! Reads of a real repository, served by an in-process S3 endpoint that counts
//! the opens it sees.

use std::collections::BTreeMap;
use std::path::Path;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use moatless_s3::S3Credentials;
use rustic_core::{BackupOptions, PathList, SnapshotOptions};

use super::*;

const BUCKET: &str = "bucket";
const PREFIX: &str = "workspaces";
const SECRET: &str = "master";
const TASK: &str = "task-1";

/// A path-style S3 bucket in memory.
#[derive(Clone, Default)]
struct FakeS3 {
    objects: Arc<std::sync::Mutex<BTreeMap<String, Bytes>>>,
    /// `GET`s of a `keys/` object. An open reads its key once and never from
    /// the local cache, so this counts scrypt derivations.
    key_reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeS3 {
    async fn serve(&self) -> S3Storage {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let address = listener.local_addr().expect("a bound address");
        let app = Router::new().fallback(answer).with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        S3Storage::at_endpoint(
            &format!("http://{address}"),
            "us-east-1",
            S3Credentials {
                access_key_id: "test".into(),
                secret_access_key: "test".into(),
                session_token: None,
            },
        )
    }

    fn opens(&self) -> usize {
        self.key_reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn put(&self, key: String, body: Bytes) {
        self.objects.lock().expect("objects").insert(key, body);
    }
}

async fn answer(
    State(s3): State<FakeS3>,
    method: Method,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let key = uri
        .path()
        .trim_start_matches('/')
        .trim_start_matches(BUCKET)
        .trim_start_matches('/')
        .to_string();
    if method == Method::PUT {
        s3.put(key, body);
        return StatusCode::OK.into_response();
    }
    let objects = s3.objects.lock().expect("objects");
    if let Some(prefix) = query.get("prefix") {
        let contents: Vec<String> = objects
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, body)| {
                let size = body.len();
                format!("<Contents><Key>{key}</Key><Size>{size}</Size></Contents>")
            })
            .collect();
        let contents = contents.concat();
        return format!(
            "<ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
        )
        .into_response();
    }
    let Some(object) = objects.get(&key).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if method == Method::GET && key.contains("/keys/") {
        s3.key_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let range = headers
        .get(header::RANGE)
        .and_then(|range| range.to_str().ok()?.strip_prefix("bytes=")?.split_once('-'))
        .and_then(|(from, to)| Some((from.parse::<usize>().ok()?, to.parse::<usize>().ok()?)));
    match range {
        Some((from, to)) => (StatusCode::PARTIAL_CONTENT, object.slice(from..=to)).into_response(),
        None => object.into_response(),
    }
}

/// Snapshot `tree` into the task's repository as its sandbox would.
async fn snapshot(storage: &S3Storage, tree: &Path) {
    let backend = ResticS3Backend::new(
        storage.clone(),
        BUCKET,
        &workspace_repository_prefix(PREFIX, TASK),
    );
    let tree = tree.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let backends = RepositoryBackends::new(Arc::new(backend), None);
        let options = RepositoryOptions::default().no_cache(true);
        let password = Credentials::password(derive_repository_password(SECRET, TASK));
        let repo = || Repository::new(&options, &backends).expect("a repository");
        if repo().config_id().expect("a readable config").is_none() {
            _ = repo()
                .init(&password, &Default::default(), &Default::default())
                .expect("the repository initialises");
        }
        let mut backup = BackupOptions::default();
        backup.as_path = Some(SNAPSHOT_ROOT.into());
        _ = repo()
            .open(&password)
            .expect("the repository opens")
            .to_indexed_ids()
            .expect("the index loads")
            .backup(
                &backup,
                &PathList::from_string(&tree.to_string_lossy()).expect("a path"),
                SnapshotOptions::default()
                    .to_snapshot()
                    .expect("snapshot options"),
            )
            .expect("the backup runs");
    })
    .await
    .expect("the snapshot task ran");
}

/// Age every held entry past [`REPOSITORY_TTL`].
async fn expire(source: &ResticWorkspaceSnapshots) {
    let past = Instant::now()
        .checked_sub(REPOSITORY_TTL)
        .expect("a clock older than the TTL");
    for entry in source.cache.lock().await.values_mut() {
        match entry {
            Entry::Open(cached) => cached.checked = past,
            Entry::Absent(at) => *at = past,
        }
    }
}

async fn names(source: &ResticWorkspaceSnapshots) -> Vec<String> {
    source
        .list(TASK, ".", true)
        .await
        .expect("the snapshot lists")
        .entries
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

struct Fixture {
    s3: FakeS3,
    storage: S3Storage,
    tree: tempfile::TempDir,
    source: ResticWorkspaceSnapshots,
}

/// A repository holding one snapshot of `a.txt`.
async fn fixture() -> Fixture {
    let s3 = FakeS3::default();
    let storage = s3.serve().await;
    let tree = tempfile::tempdir().expect("a directory");
    std::fs::write(tree.path().join("a.txt"), "a").expect("a file");
    snapshot(&storage, tree.path()).await;
    let source =
        ResticWorkspaceSnapshots::new(storage.clone(), BUCKET.into(), PREFIX.into(), SECRET.into());
    Fixture {
        s3,
        storage,
        tree,
        source,
    }
}

/// A client polling slower than the TTL must not pay the key derivation on
/// every poll.
#[tokio::test]
async fn an_unchanged_repository_is_not_reopened_after_the_ttl() {
    let Fixture { s3, source, .. } = fixture().await;
    assert_eq!(names(&source).await, ["a.txt"]);
    let opened = s3.opens();

    expire(&source).await;
    assert_eq!(names(&source).await, ["a.txt"]);
    assert_eq!(s3.opens(), opened);
}

#[tokio::test]
async fn a_new_snapshot_is_read_after_the_ttl() {
    let Fixture {
        storage,
        tree,
        source,
        ..
    } = fixture().await;
    assert_eq!(names(&source).await, ["a.txt"]);

    std::fs::write(tree.path().join("b.txt"), "b").expect("a file");
    snapshot(&storage, tree.path()).await;
    expire(&source).await;
    assert_eq!(names(&source).await, ["a.txt", "b.txt"]);
}

/// A prune deletes packs and rewrites the index while the latest snapshot
/// stays, so snapshot ids alone would keep an index naming deleted packs.
#[tokio::test]
async fn a_rewritten_index_changes_the_generation() {
    let Fixture { s3, storage, .. } = fixture().await;
    let prefix = workspace_repository_prefix(PREFIX, TASK);
    let backend = ResticS3Backend::new(storage, BUCKET, &prefix);
    let read = |backend: ResticS3Backend| async move {
        tokio::task::spawn_blocking(move || generation(&backend))
            .await
            .expect("the listing ran")
            .expect("the repository lists")
    };

    let before = read(backend.clone()).await;
    assert_eq!(before, read(backend.clone()).await);
    s3.put(format!("{prefix}/index/{}", "ab".repeat(32)), Bytes::new());
    assert_ne!(before, read(backend).await);
}
