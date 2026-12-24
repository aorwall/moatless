//! The workspace-files half of the T3 compatibility module.
//!
//! Moatless has no directory to point at: the nominal `cwd` this module answers
//! is the thread's `worktreePath`, from which
//! [`workspace::addressed_conversation`] resolves the conversation.
//!
//! **A read is addressed from the workspace root, and a mention is not** — see
//! [`crate::checkout::nested_match`] and [`crate::checkout::rooted_match`].

use moatless_ports::sandbox::SandboxError;
use serde_json::{Value, json};
use tracing::{debug, warn};

use super::checkout::{Body, Checkout, PathKind, PathStat, Sources};
use super::workspace::{self, WorkspaceAccessError};
use crate::nominal_path;
use crate::reads::T3Reads;
use moatless_types::access_control::ScopeContext;
use sandbox_proto::client::{SandboxConnector, classify_grpc_error};

/// The most entries one listing carries, matching the reference server's own
/// index cap.
///
/// A Sandbox walk has no bound of its own — a populated `target/` or `.venv`
/// could put megabytes of paths into one frame.
const MAX_ENTRIES: usize = 25_000;

/// The most file content one read carries, matching the reference server's cap.
///
/// A file past it comes back with `truncated` set; `byteLength` still reports
/// the whole file's size.
const MAX_FILE_BYTES: usize = 1024 * 1024;

/// One conversation's file tree, in the shape the contract's
/// `projects.listEntries` returns: one directory's children when `directory`
/// names one, else the whole tree.
pub async fn list_entries(
    reads: &T3Reads,
    sources: Sources<'_>,
    viewer: &ScopeContext,
    cwd: &str,
    directory: Option<&str>,
) -> Result<Value, WorkspaceAccessError> {
    let conversations = reads.conversations();
    let task_id = workspace::addressed_conversation(conversations, viewer, cwd).await?;
    if let Some(directory) = directory {
        return list_directory(sources, &task_id, directory).await;
    }
    // Recursive, because the contract has no second call: the client is given
    // the whole tree once and expands it locally. This is the same shape
    // Moatless's own file view fetches.
    let files = Checkout::open(sources, &task_id).await?.listing().await?;

    let truncated = files.len() > MAX_ENTRIES;
    if truncated {
        warn!(
            task_id = %task_id,
            walked = files.len(),
            cap = MAX_ENTRIES,
            "Sandbox file listing exceeded the T3 UI entry cap; reporting it truncated"
        );
    }
    let entries: Vec<Value> = share_cap(&files, MAX_ENTRIES)
        .into_iter()
        .filter_map(entry)
        .collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

/// One directory's immediate children, gitignored ones marked `ignored`.
async fn list_directory(
    sources: Sources<'_>,
    task_id: &str,
    directory: &str,
) -> Result<Value, WorkspaceAccessError> {
    let directory = directory.trim_matches('/');
    let unbrowsable = directory
        .split('/')
        .any(|segment| segment == ".." || segment == ".git");
    if unbrowsable {
        return Err(WorkspaceAccessError::Sandbox(SandboxError::BadRequest(
            format!("{directory} is not a folder this workspace lists."),
        )));
    }
    let children = Checkout::open(sources, task_id)
        .await?
        .children(directory)
        .await?;
    let truncated = children.len() > MAX_ENTRIES;
    let entries: Vec<Value> = children
        .into_iter()
        .filter(|child| !child.path.is_empty())
        .take(MAX_ENTRIES)
        .map(|child| {
            let mut entry = json!({
                "path": child.path,
                "kind": if child.is_dir { "directory" } else { "file" },
            });
            if child.ignored {
                entry["ignored"] = json!(true);
            }
            entry
        })
        .collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

/// The listing cut to `cap`, with each top-level entry holding its own share.
///
/// Dot entries are served in a second round; smallest group first, and each
/// group keeps its shallowest paths so ancestors stay kept.
fn share_cap(files: &[String], cap: usize) -> Vec<&str> {
    let mut paths: Vec<&str> = files.iter().map(String::as_str).collect();
    // Sorted here rather than relied on: the live walk sorts, the snapshot
    // backing does not.
    paths.sort_unstable();
    if paths.len() <= cap {
        return paths;
    }

    let mut groups: Vec<&[&str]> = Vec::new();
    let mut start = 0;
    while start < paths.len() {
        let name = top_level(paths[start]);
        let end = paths[start..]
            .iter()
            .position(|path| top_level(path) != name)
            .map_or(paths.len(), |offset| start + offset);
        groups.push(&paths[start..end]);
        start = end;
    }

    let (dotted, plain): (Vec<usize>, Vec<usize>) =
        (0..groups.len()).partition(|&group| groups[group][0].starts_with('.'));
    let mut taken = vec![0usize; groups.len()];
    let mut budget = cap;
    for mut round in [plain, dotted] {
        round.sort_unstable_by_key(|&group| groups[group].len());
        let mut unserved = round.len();
        for group in round {
            let share = budget / unserved;
            taken[group] = groups[group].len().min(share);
            budget -= taken[group];
            unserved -= 1;
        }
    }

    let mut kept: Vec<&str> = groups
        .iter()
        .zip(&taken)
        .flat_map(|(group, &share)| shallowest(group, share))
        .collect();
    kept.sort_unstable();
    kept
}

/// The `share` shallowest paths of `group`, ties broken by name.
fn shallowest<'a>(group: &[&'a str], share: usize) -> Vec<&'a str> {
    // The dot round leaves a group at zero whenever the checkouts spent the
    // cap, so this is the common path and not a corner.
    if share == 0 {
        return Vec::new();
    }
    if share == group.len() {
        return group.to_vec();
    }
    let mut ordered = group.to_vec();
    ordered.sort_unstable_by_key(|path| (depth(path), *path));
    ordered.truncate(share);
    ordered
}

/// How many directories `path` hangs under. A trailing slash marks a directory
/// and does not count as one of them.
fn depth(path: &str) -> usize {
    path.strip_suffix('/').unwrap_or(path).matches('/').count()
}

/// The first segment of `path`, which is the entry the workspace root holds it
/// under. A root-level file is its own segment, and so its own group.
fn top_level(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

/// A trailing slash marks a directory, its absence a file.
fn path_kind(path: &str) -> &'static str {
    if path.ends_with('/') {
        "directory"
    } else {
        "file"
    }
}

/// One entry of a Sandbox listing, in the contract's shape.
///
/// A bare slash is dropped since the contract refuses a blank path.
fn entry(path: &str) -> Option<Value> {
    let kind = path_kind(path);
    let path = path.strip_suffix('/').unwrap_or(path);
    (!path.is_empty()).then(|| json!({ "path": path, "kind": kind }))
}

/// The empty-query browse branch of [`search_entries`]: filter by `kind`
/// before [`share_cap`] cuts to `limit`, so a directory-heavy workspace does
/// not starve a `kind: "file"` browse of files past the cut. `truncated`
/// answers for the filtered set, the one the caller asked for.
fn browse_entries(files: Vec<String>, limit: usize, kind: Option<&str>) -> (Vec<Value>, bool) {
    let filtered: Vec<String> = match kind {
        Some(kind) => files.into_iter().filter(|f| path_kind(f) == kind).collect(),
        None => files,
    };
    let truncated = filtered.len() > limit;
    let entries: Vec<Value> = share_cap(&filtered, limit)
        .into_iter()
        .filter_map(entry)
        .collect();
    (entries, truncated)
}

/// Which files here are called something like this (`projects.searchEntries`).
///
/// An empty query is a bounded browse, not a search, answered from the same
/// listing [`list_entries`] reads.
pub async fn search_entries(
    reads: &T3Reads,
    sources: Sources<'_>,
    viewer: &ScopeContext,
    cwd: &str,
    query: &str,
    limit: usize,
    kind: Option<&str>,
) -> Result<Value, WorkspaceAccessError> {
    let conversations = reads.conversations();
    let task_id = workspace::addressed_conversation(conversations, viewer, cwd).await?;
    let checkout = Checkout::open(sources, &task_id).await?;

    let (entries, truncated) = if query.is_empty() {
        browse_entries(checkout.listing().await?, limit, kind)
    } else {
        let found = checkout.search(query, limit).await?;
        let truncated = found.len() >= limit;
        // Always files: neither backing has a directory to offer here — the
        // Sandbox's walker skips anything that is not a file
        // (`crates/sandbox/src/files/search.rs:69`) and the mirror stores only files.
        // A `kind` other than `"file"` (notably `"directory"`) empties the
        // response.
        let entries: Vec<Value> = found
            .iter()
            .filter(|path| !path.is_empty() && kind.is_none_or(|k| k == "file"))
            .map(|path| json!({ "path": path, "kind": "file" }))
            .collect();
        (entries, truncated)
    };

    Ok(json!({ "entries": entries, "truncated": truncated }))
}

/// What `projects.searchContents` asks for, past its `cwd`.
pub struct ContentQuery<'a> {
    pub query: &'a str,
    pub limit: usize,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub use_regex: bool,
}

/// Lines in the conversation's files that match `query`
/// (`projects.searchContents`).
///
/// Needs a running Sandbox, deliberately: the stored mirror can only be
/// searched by downloading every file in it, so a stopped one is refused as
/// not running rather than answered slowly.
pub async fn search_contents(
    reads: &T3Reads,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    cwd: &str,
    query: &ContentQuery<'_>,
) -> Result<Value, WorkspaceAccessError> {
    let conversations = reads.conversations();
    let task_id = workspace::addressed_conversation(conversations, viewer, cwd).await?;
    let found = sandboxes
        .sandbox_client(&task_id)
        .await
        .map_err(WorkspaceAccessError::NotRunning)?
        .search_file_contents(sandbox_proto::SearchFileContentsRequest {
            query: query.query.to_string(),
            case_sensitive: query.case_sensitive,
            whole_word: query.whole_word,
            use_regex: query.use_regex,
            max_results: i32::try_from(query.limit).unwrap_or(i32::MAX),
            task_id: Some(task_id.clone()),
        })
        .await
        .map_err(|status| {
            WorkspaceAccessError::Sandbox(classify_grpc_error(status, "search_file_contents"))
        })?;
    Ok(content_matches(found))
}

/// A Sandbox's content search in the contract's `ProjectSearchContentsResult`
/// shape, dropping a match the contract would refuse to decode.
fn content_matches(found: sandbox_proto::SearchFileContentsResponse) -> Value {
    let matches: Vec<Value> = found
        .matches
        .into_iter()
        .filter(|found| !found.path.trim().is_empty() && found.line_number > 0)
        .map(|found| {
            json!({
                "path": found.path,
                "lineNumber": found.line_number,
                "lineContent": found.line_content,
                "matchRanges": found
                    .ranges
                    .iter()
                    .map(|range| json!({ "start": range.start, "end": range.end }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    let mut result = json!({ "matches": matches, "truncated": found.truncated });
    if let Some(reason) = found.regex_error {
        result["regexFallbackError"] = json!(reason);
    }
    result
}

/// What each absolute path names (`filesystem.getMetadata`), `null` for one
/// that is missing, unreadable, or not under a conversation's nominal
/// worktree this viewer may read.
///
/// Never fails as a whole: the client falls back to an extension-derived
/// icon for a `null`, which is the right answer to every refusal here.
pub async fn file_metadata(
    reads: &T3Reads,
    sources: Sources<'_>,
    viewer: &ScopeContext,
    paths: &[String],
) -> Value {
    let mut entries = vec![Value::Null; paths.len()];
    let mut by_task: Vec<(&str, Vec<(usize, String)>)> = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let Some((task_id, relative)) = nominal_path::split_worktree_path(path) else {
            continue;
        };
        let relative = relative.trim_end_matches('/').to_string();
        match by_task.iter_mut().find(|(task, _)| *task == task_id) {
            Some((_, wanted)) => wanted.push((index, relative)),
            None => by_task.push((task_id, vec![(index, relative)])),
        }
    }
    for (task_id, wanted) in by_task {
        let cwd = nominal_path::nominal_worktree(task_id);
        let Ok(task_id) =
            workspace::addressed_conversation(reads.conversations(), viewer, &cwd).await
        else {
            continue;
        };
        let relatives: Vec<String> = wanted.iter().map(|(_, path)| path.clone()).collect();
        let stats = match Checkout::open(sources, &task_id).await {
            Ok(checkout) => checkout.stat(&relatives).await,
            Err(error) => Err(error),
        };
        let stats = match stats {
            Ok(stats) => stats,
            Err(error) => {
                debug!(?error, %task_id, "No file metadata for a conversation's paths");
                continue;
            }
        };
        for ((index, _), stat) in wanted.iter().zip(stats) {
            entries[*index] = stat.map_or(Value::Null, metadata_entry);
        }
    }
    json!({ "entries": entries })
}

/// One `FilesystemEntryMetadata`; absent keys stay absent, as `optionalKey`
/// requires.
fn metadata_entry(stat: PathStat) -> Value {
    let kind = match stat.kind {
        PathKind::File => "file",
        PathKind::Directory => "directory",
        PathKind::Other => "other",
    };
    let mut entry = json!({ "kind": kind });
    if let Some(size) = stat.size {
        entry["byteLength"] = json!(size);
    }
    if let Some(media_type) = stat.media_type.filter(|media| !media.trim().is_empty()) {
        entry["mimeType"] = json!(media_type);
    }
    entry
}

/// Why [`write_file`] wrote nothing.
#[derive(Debug)]
pub enum WriteFileError {
    Access(WorkspaceAccessError),
    /// The file holds a text the save may not replace, or is gone.
    ChangedOnDisk,
}

impl From<WorkspaceAccessError> for WriteFileError {
    fn from(error: WorkspaceAccessError) -> Self {
        Self::Access(error)
    }
}

/// A file written into the conversation's worktree (`projects.writeFile`).
///
/// Gated by [`workspace::written_conversation`], not `addressed_`; never
/// resolved like [`read_file`], or mention resolution would overwrite instead
/// of creating. `if_revisions` names the texts it may replace, `None` any;
/// a sandbox too old to check them refuses rather than overwrites.
pub async fn write_file(
    reads: &T3Reads,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    cwd: &str,
    relative_path: &str,
    contents: &str,
    if_revisions: Option<Vec<String>>,
) -> Result<Value, WriteFileError> {
    let conversations = reads.conversations();
    let task_id = workspace::written_conversation(conversations, viewer, cwd).await?;
    let client = sandboxes
        .sandbox_client(&task_id)
        .await
        .map_err(WorkspaceAccessError::NotRunning)?;
    let written = match if_revisions {
        Some(if_revisions) => {
            client
                .write_file_if_unchanged(sandbox_proto::WriteFileIfUnchangedRequest {
                    path: relative_path.to_string(),
                    content: contents.to_string(),
                    task_id: Some(task_id),
                    if_revisions,
                })
                .await
        }
        None => client
            .write_file_for_task(Some(&task_id), relative_path, contents)
            .await
            .map(|()| true),
    }
    .map_err(|status| WorkspaceAccessError::Sandbox(classify_grpc_error(status, "write_file")))?;
    if !written {
        return Err(WriteFileError::ChangedOnDisk);
    }

    // The path and nothing else: `ProjectWriteFileResult` carries one field
    // (`packages/contracts/src/project.ts:271`).
    Ok(json!({ "relativePath": relative_path }))
}

/// Where the symbol at `line`/`column` (1-based, UTF-16) of `relative_path`
/// is defined (`projects.goToDefinition`). Needs a running Sandbox: the
/// language server lives in it, so a snapshot cannot answer.
pub async fn go_to_definition(
    reads: &T3Reads,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    cwd: &str,
    relative_path: &str,
    line: u32,
    column: u32,
) -> Result<Value, WorkspaceAccessError> {
    let conversations = reads.conversations();
    let task_id = workspace::addressed_conversation(conversations, viewer, cwd).await?;
    let response = sandboxes
        .sandbox_client(&task_id)
        .await
        .map_err(WorkspaceAccessError::NotRunning)?
        .go_to_definition_for_task(Some(&task_id), relative_path, line, column)
        .await
        .map_err(|status| {
            WorkspaceAccessError::Sandbox(classify_grpc_error(status, "go_to_definition"))
        })?;
    let locations: Vec<Value> = response
        .locations
        .into_iter()
        .map(|l| {
            json!({
                "relativePath": l.path,
                "line": l.line,
                "column": l.column,
                "endLine": l.end_line,
                "endColumn": l.end_column,
            })
        })
        .collect();
    Ok(json!({ "locations": locations }))
}

/// Why [`read_file`] has no text to give.
#[derive(Debug)]
pub enum ReadFileError {
    Access(WorkspaceAccessError),
    /// The file holds bytes, not text, at `path` (the one actually read). The
    /// client answers the contract's `binary_file` failure with a download.
    Binary {
        path: String,
    },
}

impl From<WorkspaceAccessError> for ReadFileError {
    fn from(error: WorkspaceAccessError) -> Self {
        Self::Access(error)
    }
}

/// One file's contents (`projects.readFile`).
///
/// The returned path is the one actually read, not necessarily the one asked
/// for ([`crate::checkout::nested_match`], [`crate::checkout::rooted_match`]).
pub async fn read_file(
    reads: &T3Reads,
    sources: Sources<'_>,
    viewer: &ScopeContext,
    cwd: &str,
    relative_path: &str,
) -> Result<Value, ReadFileError> {
    let conversations = reads.conversations();
    let task_id = workspace::addressed_conversation(conversations, viewer, cwd).await?;
    let file = Checkout::open(sources, &task_id)
        .await?
        .read(relative_path)
        .await?;

    let Body::Text(contents) = file.body else {
        // Returning the base64 as `contents` would put the encoding in the
        // editor as if it were the file.
        return Err(ReadFileError::Binary { path: file.path });
    };

    let byte_length = contents.len();
    let contents = truncate_on_char_boundary(&contents, MAX_FILE_BYTES);
    Ok(json!({
        "relativePath": file.path,
        "contents": contents,
        // The file's size, not the excerpt's — the client shows it as the file's.
        "byteLength": byte_length,
        "truncated": contents.len() < byte_length
    }))
}

/// The longest prefix of `contents` within `max_bytes` that is still text.
///
/// A byte-offset cut can land inside a UTF-8 character, so it moves back to the
/// nearest boundary.
fn truncate_on_char_boundary(contents: &str, max_bytes: usize) -> &str {
    if contents.len() <= max_bytes {
        return contents;
    }
    let mut end = max_bytes;
    while end > 0 && !contents.is_char_boundary(end) {
        end -= 1;
    }
    &contents[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract decodes `matchRanges` as UTF-16 offsets and refuses a
    /// blank path or a zero line, so those never reach it.
    #[test]
    fn a_sandbox_content_search_becomes_the_contract_result() {
        let found = sandbox_proto::SearchFileContentsResponse {
            matches: vec![
                sandbox_proto::FileContentMatch {
                    path: "repo/a.rs".into(),
                    line_number: 2,
                    line_content: "let needle = 1;".into(),
                    ranges: vec![sandbox_proto::ContentMatchRange { start: 4, end: 10 }],
                },
                sandbox_proto::FileContentMatch {
                    path: " ".into(),
                    line_number: 1,
                    line_content: String::new(),
                    ranges: Vec::new(),
                },
            ],
            truncated: true,
            regex_error: Some("unclosed group".into()),
        };
        assert_eq!(
            content_matches(found),
            json!({
                "matches": [{
                    "path": "repo/a.rs",
                    "lineNumber": 2,
                    "lineContent": "let needle = 1;",
                    "matchRanges": [{ "start": 4, "end": 10 }],
                }],
                "truncated": true,
                "regexFallbackError": "unclosed group",
            })
        );
    }

    /// `byteLength` and `mimeType` are `optionalKey`: absent, never `null`.
    #[test]
    fn metadata_omits_what_it_does_not_know() {
        assert_eq!(
            metadata_entry(PathStat {
                kind: PathKind::Directory,
                size: None,
                media_type: None,
            }),
            json!({ "kind": "directory" })
        );
        assert_eq!(
            metadata_entry(PathStat {
                kind: PathKind::File,
                size: Some(3),
                media_type: Some("image/png".into()),
            }),
            json!({ "kind": "file", "byteLength": 3, "mimeType": "image/png" })
        );
    }

    #[test]
    fn a_trailing_slash_is_the_whole_of_the_file_directory_distinction() {
        assert_eq!(
            entry("src/"),
            Some(json!({ "path": "src", "kind": "directory" })),
        );
        assert_eq!(
            entry("src/main.rs"),
            Some(json!({ "path": "src/main.rs", "kind": "file" })),
        );
        assert_eq!(entry("/"), None, "a bare slash carries no path");
        assert_eq!(entry(""), None);
    }

    /// A workspace root holding a dependency cache beside its checkouts, which
    /// is what a Sandbox looks like after an agent has run an installer in it.
    fn workspace(cache_packages: usize, repo_files: usize) -> Vec<String> {
        let mut files = vec![
            ".cache/".to_string(),
            "repo/".to_string(),
            "repo/src/".to_string(),
        ];
        for n in 0..cache_packages {
            files.push(format!(".cache/package-{n:05}/"));
            files.push(format!(".cache/package-{n:05}/index.js"));
        }
        files.extend((0..repo_files).map(|n| format!("repo/src/file-{n:05}.rs")));
        files
    }

    #[test]
    fn a_cache_bigger_than_the_cap_does_not_hide_the_checkouts() {
        let files = workspace(30_000, 400);
        let kept = share_cap(&files, 1_000);

        assert_eq!(kept.len(), 1_000);
        assert_eq!(
            kept.iter().filter(|path| path.starts_with("repo")).count(),
            402,
            "the repository is under its share, so all of it is kept"
        );
        assert!(
            kept.contains(&"repo/"),
            "the client has a row to hang it on"
        );
    }

    #[test]
    fn a_share_the_small_entries_do_not_use_goes_to_the_cut_ones() {
        // Twelve paths outside the cache, so the cache takes the other 988
        // rather than the 500 an equal split would have given it.
        let files = workspace(30_000, 10);
        let kept = share_cap(&files, 1_000);
        assert_eq!(kept.len(), 1_000);
        assert_eq!(
            kept.iter()
                .filter(|path| path.starts_with(".cache"))
                .count(),
            988,
        );
    }

    #[test]
    fn a_dot_entry_takes_only_what_the_checkouts_leave() {
        // The repository alone is over the cap, so the cache gets nothing.
        let files = workspace(30_000, 2_000);
        let kept = share_cap(&files, 1_000);
        assert_eq!(kept.len(), 1_000);
        assert_eq!(
            kept.iter()
                .filter(|path| path.starts_with(".cache"))
                .count(),
            0,
        );
    }

    #[test]
    fn a_root_of_only_dot_entries_still_spends_the_cap() {
        // A sandbox with no repo to clone, so the first round is empty.
        let mut files = vec![".cache/".to_string(), ".moatless/".to_string()];
        files.extend((0..3_000).map(|n| format!(".cache/package-{n:05}")));
        assert_eq!(share_cap(&files, 1_000).len(), 1_000);
    }

    #[test]
    fn the_two_rounds_compose_over_two_checkouts() {
        let mut files = vec![
            "alpha/".to_string(),
            "beta/".to_string(),
            ".cache/".to_string(),
        ];
        files.extend((0..100).map(|n| format!("alpha/file-{n:05}.rs")));
        files.extend((0..5_000).map(|n| format!("beta/file-{n:05}.rs")));
        files.extend((0..10_000).map(|n| format!(".cache/package-{n:05}")));

        let kept = share_cap(&files, 1_000);
        let count = |prefix: &str| kept.iter().filter(|path| path.starts_with(prefix)).count();
        assert_eq!(count("alpha"), 101, "under its share, so kept whole");
        assert_eq!(count("beta"), 899, "its share, plus what alpha left");
        assert_eq!(count(".cache"), 0, "the checkouts spent the cap");
    }

    #[test]
    fn a_cut_group_keeps_the_top_of_its_tree() {
        // The share stops inside the third level, so ordering by name alone
        // would spend it all inside `repo/a/` and drop the two siblings.
        let mut files = vec![
            "repo/".to_string(),
            "repo/a/".to_string(),
            "repo/b/".to_string(),
            "repo/c/".to_string(),
        ];
        for directory in ["a", "b", "c"] {
            files.extend((0..100).map(|n| format!("repo/{directory}/file-{n:05}.rs")));
        }

        let kept = share_cap(&files, 20);
        assert_eq!(kept.len(), 20);
        assert!(kept.contains(&"repo/b/"), "the second directory is listed");
        assert!(kept.contains(&"repo/c/"), "the third directory is listed");
    }

    #[test]
    fn every_kept_path_keeps_the_directories_it_hangs_under() {
        let files = workspace(30_000, 400);
        let kept = share_cap(&files, 1_000);
        let directories: std::collections::HashSet<&str> = kept
            .iter()
            .filter_map(|path| path.strip_suffix('/'))
            .collect();
        for path in &kept {
            let path = path.strip_suffix('/').unwrap_or(path);
            if let Some((parent, _)) = path.rsplit_once('/') {
                assert!(directories.contains(parent), "{path} hangs under {parent}");
            }
        }
    }

    #[test]
    fn a_listing_inside_the_cap_is_kept_whole() {
        let files = workspace(10, 10);
        assert_eq!(share_cap(&files, 1_000).len(), files.len());
    }

    /// The bug this guards: filtering after `share_cap` already cut the
    /// listing to `limit` answered with far fewer than `limit` files when a
    /// workspace's share was mostly directories. `browse_entries` must filter
    /// first, so the cap is spent on paths of the kind the caller asked for.
    #[test]
    fn a_kind_filter_narrows_before_the_cap_not_after() {
        // Ten thousand directories, lexically ahead of ten files — a filter
        // applied after a 50-entry cut would see at most one file; this one
        // must see all ten.
        let mut files: Vec<String> = (0..10_000).map(|n| format!("dir-{n:05}/")).collect();
        files.extend((0..10).map(|n| format!("zzz/file-{n:02}.rs")));

        let (entries, truncated) = browse_entries(files, 50, Some("file"));

        assert_eq!(
            entries.len(),
            10,
            "every file is returned: the cap was spent filtering kind, not paths"
        );
        assert!(
            entries.iter().all(|e| e["kind"] == "file"),
            "no directory leaked past the kind filter"
        );
        assert!(!truncated, "ten files fit well under the cap of 50");
    }

    #[test]
    fn a_directory_filter_caps_directories() {
        let mut files: Vec<String> = (0..10).map(|n| format!("dir-{n:02}/")).collect();
        files.extend((0..1_000).map(|n| format!("file-{n:05}.rs")));

        let (entries, truncated) = browse_entries(files, 5, Some("directory"));

        assert_eq!(entries.len(), 5);
        assert!(entries.iter().all(|e| e["kind"] == "directory"));
        assert!(truncated, "ten directories exist, five were returned");
    }

    #[test]
    fn an_unfiltered_browse_keeps_its_prior_shape() {
        let files = workspace(30_000, 400);
        let (entries, truncated) = browse_entries(files, 1_000, None);
        assert_eq!(entries.len(), 1_000);
        assert!(truncated);
    }

    #[test]
    fn a_cut_never_lands_inside_a_character() {
        // Three bytes each, so every cap that is not a multiple of three falls
        // inside one and has to move back.
        let contents = "€€€";
        for cap in 0..=contents.len() {
            let cut = truncate_on_char_boundary(contents, cap);
            assert!(cut.len() <= cap);
            assert_eq!(cut.len() % 3, 0, "{cap} cut inside a character");
        }
        assert_eq!(truncate_on_char_boundary(contents, 99), contents);
    }

    /// One Sandbox, reached at a URL instead of by service name — the
    /// k8s/Docker adapters' own addressing can't be reached from a test.
    #[cfg(feature = "live-sandbox-tests")]
    struct SandboxAt(String);

    #[cfg(feature = "live-sandbox-tests")]
    #[async_trait::async_trait]
    impl SandboxConnector for SandboxAt {
        async fn sandbox_client(
            &self,
            _task_id: &str,
        ) -> Result<sandbox_proto::client::SandboxClient, moatless_ports::sandbox::SandboxError>
        {
            sandbox_proto::client::SandboxClient::connect(&self.0).map_err(|error| {
                moatless_ports::sandbox::SandboxError::GrpcClient(error.to_string())
            })
        }
    }

    /// A conversation with a running Sandbox, and nothing else filled in: the
    /// only fields this module reads are the id and the Sandbox's intent.
    #[cfg(feature = "live-sandbox-tests")]
    fn running(task_id: &str) -> crate::dao::Conversation {
        crate::dao::Conversation {
            task_id: task_id.to_string(),
            workspace_id: Some("ws".into()),
            name: None,
            branch: None,
            agent_profile: moatless_types::agent::AgentProfile::ClaudeCode.into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            created_at_db: None,
            updated_at: None,
            closed_at: None,
            turn_number: None,
            turn_status: None,
            turn_started_at: None,
            turn_ended_at: None,
            turn_error: None,
            turn_error_reason: None,
            turn_error_resets_at: None,
            child_count: 0,
            sandbox_desired_state: Some(moatless_types::sandbox::SandboxDesiredState::Running),
            sandbox_stop_reason_raw: None,
            sandbox_started_at: None,
            sandbox_updated_at: None,
            latest_user_message_at: None,
            latest_queued_message_at: None,
            assistant_model: None,
            requested_model: None,
            pending_question: false,
            pending_plan: false,
            pending_approval_at: None,
            runtime_mode_raw: None,
            parent_task_id: None,
            parent_relation: None,
            fork_at_turn: None,
            side_chat: false,
            settled_override: None,
            settled_at: None,
            snoozed_until: None,
            snoozed_at: None,
            last_read_at: None,
            pinned_at: None,
            pin_order_key: None,
            active_order_key: None,
            active_order_at: None,
            auto_settle_disabled_at: None,
            group_id: None,
            group_name: None,
        }
    }

    /// The whole projection, against a real Sandbox; point
    /// `T3_UI_RPC_TEST_SANDBOX_GRPC` at its gRPC endpoint and run with
    /// `--features live-sandbox-tests -- --ignored --nocapture`.
    #[cfg(feature = "live-sandbox-tests")]
    #[tokio::test]
    #[ignore = "needs a Sandbox at T3_UI_RPC_TEST_SANDBOX_GRPC"]
    async fn a_real_sandbox_listing_becomes_contract_entries() {
        let url = std::env::var("T3_UI_RPC_TEST_SANDBOX_GRPC")
            .expect("point T3_UI_RPC_TEST_SANDBOX_GRPC at a Sandbox's gRPC endpoint");
        let mut conversations = crate::dao::MockConversationDao::new();
        conversations
            .expect_list_followed_by_ids()
            .returning(|_, ids| Ok(vec![running(&ids[0])]));
        let viewer = ScopeContext::user("viewer");
        let cwd = "/moatless/tasks/probe";
        let connector = SandboxAt(url.clone());
        let sources = Sources {
            sandboxes: &connector,
            snapshots: None,
        };

        let listing = list_entries(&conversations, sources, &viewer, cwd)
            .await
            .expect("the sandbox answered");
        let entries = listing["entries"].as_array().expect("an entries array");
        assert!(!entries.is_empty(), "a sandbox workspace is not empty");
        println!(
            "{} entries, truncated={}",
            entries.len(),
            listing["truncated"]
        );

        let mut directories: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut first_file: Option<&str> = None;
        for entry in entries {
            let path = entry["path"].as_str().expect("a path");
            assert_eq!(path.trim(), path, "the contract trims and refuses blanks");
            assert!(!path.is_empty() && !path.starts_with('/') && !path.ends_with('/'));
            match entry["kind"].as_str() {
                Some("directory") => {
                    directories.insert(path);
                }
                Some("file") => first_file = first_file.or(Some(path)),
                other => panic!("{other:?} is not a kind the contract has"),
            }
        }
        for entry in entries {
            let path = entry["path"].as_str().expect("a path");
            if let Some((parent, _)) = path.rsplit_once('/') {
                assert!(
                    directories.contains(parent),
                    "{path} hangs under {parent}, which the client has no row for"
                );
            }
        }

        let path = first_file.expect("a workspace with files in it");
        let file = read_file(&conversations, sources, &viewer, cwd, path)
            .await
            .expect("the sandbox answered");
        assert_eq!(file["relativePath"], path);
        assert!(file["contents"].is_string());
        assert!(file["byteLength"].as_u64().is_some());
        println!("read {path}: {} bytes", file["byteLength"]);
    }

    /// The mention case: a path relative to a checkout, with no file at that
    /// path in the workspace root, opens the file inside the checkout.
    ///
    /// Ignored for the same reason as the test above, run the same way.
    #[cfg(feature = "live-sandbox-tests")]
    #[tokio::test]
    #[ignore = "needs a Sandbox at T3_UI_RPC_TEST_SANDBOX_GRPC"]
    async fn a_real_sandbox_resolves_a_path_relative_to_one_of_its_checkouts() {
        let url = std::env::var("T3_UI_RPC_TEST_SANDBOX_GRPC")
            .expect("point T3_UI_RPC_TEST_SANDBOX_GRPC at a Sandbox's gRPC endpoint");
        let mut conversations = crate::dao::MockConversationDao::new();
        conversations
            .expect_list_followed_by_ids()
            .returning(|_, ids| Ok(vec![running(&ids[0])]));
        let viewer = ScopeContext::user("viewer");
        let cwd = "/moatless/tasks/probe";
        let connector = SandboxAt(url.clone());
        let sources = Sources {
            sandboxes: &connector,
            snapshots: None,
        };

        let listing = list_entries(&conversations, sources, &viewer, cwd)
            .await
            .expect("the sandbox answered");
        let entries = listing["entries"].as_array().expect("an entries array");
        let files: Vec<String> = entries
            .iter()
            .filter(|entry| entry["kind"] == "file")
            .filter_map(|entry| Some(entry["path"].as_str()?.to_string()))
            .collect();
        // A file inside a checkout, named the way an agent working in that
        // checkout would name it: without the checkout's own directory. It has
        // to be one the root itself has no file at, and one no other checkout
        // answers to first — otherwise the mention is genuinely ambiguous and
        // the resolution rule, not the sandbox, is what is under test.
        let (path, nested) = files
            .iter()
            .filter_map(|path| Some((path.as_str(), path.split_once('/')?.1)))
            .find(|(path, nested)| {
                !files.iter().any(|entry| entry == nested)
                    && crate::checkout::nested_match(&files, nested) == Some(*path)
            })
            .expect("a workspace with a file inside a checkout");

        println!("asking for {nested}, which is really {path}");
        let file = read_file(&conversations, sources, &viewer, cwd, nested)
            .await
            .expect("the sandbox answered");
        assert_eq!(
            file["relativePath"], path,
            "the read answers with the path it read, not the one it was asked for"
        );
        assert!(file["contents"].is_string());
    }
}
