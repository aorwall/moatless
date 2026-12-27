//! The changed files of one [`DiffScope`], listed, or read as one patch each.
//!
//! What a reader is given when a scope's whole patch would be cut: the list
//! first, then the patches of the files it shows. A repository answers any
//! number of files with the `git` runs of one: a single `diff` prints the
//! statistics and the patches together.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use futures::future::join_all;
use tracing::warn;

use super::git::{GitError, GitRepo, run_git_capture_in};
use super::review::{
    DIFF_FILE_MAX_BYTES, DIFF_TIMEOUT_SECS, DiffScope, METADATA_TIMEOUT_SECS, Patch, PatchBuilder,
    current_branch, detect_base_ref, in_repo, large_file, large_untracked, patch_args, prefix_args,
    repo_holding, verified_ref,
};

/// The most files a scope is listed with. Past it the caller keeps the cut
/// patch, so an unignored `node_modules` does not become the answer.
const MAX_LISTED_FILES: usize = 3_000;

/// The most one read carries, whether of one file or several, matching the
/// reference server's limit.
const FILE_PATCH_MAX_BYTES: usize = 1024 * 1024;

/// What happened to a file. A changed type or mode is a [`Self::Change`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChange {
    Change,
    New,
    Deleted,
}

/// One changed file, at its workspace-relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub change: FileChange,
    pub additions: u32,
    pub deletions: u32,
    /// Differs whenever the file's patch may. `None` when the file could not be
    /// examined, so a reader must not take its patch as unchanged.
    pub fingerprint: Option<String>,
}

/// One file's own patch, cut like a scope's when it is too large.
#[derive(Debug)]
pub struct FilePatch {
    pub file: DiffFile,
    pub patch: Patch,
}

/// The files [`file_patches`] reads, by their workspace-relative paths.
#[derive(Debug)]
pub struct FilePatchesRequest<'a> {
    pub scope: DiffScope,
    /// As [`super::review::diff_preview_of`]'s; read only for the branch scope.
    pub base_ref: Option<&'a str>,
    pub ignore_whitespace: bool,
    pub paths: &'a [String],
}

/// What one repository is compared with.
#[derive(Clone, Copy)]
enum Comparison<'a> {
    WorkingTree,
    /// The merge base with this ref, against HEAD.
    Since(&'a str),
}

/// Every changed file of `scope`, given the base each of `repos` resolved.
///
/// `None` when the list would be partial: git failed on one repository, or
/// there are more than [`MAX_LISTED_FILES`].
pub(super) async fn changed_files(
    repos: &[GitRepo],
    scope: DiffScope,
    bases: &[Option<&str>],
    ignore_whitespace: bool,
) -> Option<Vec<DiffFile>> {
    let listed = repos.iter().zip(bases).filter_map(|(repo, base)| {
        let comparison = match scope {
            DiffScope::WorkingTree => Comparison::WorkingTree,
            DiffScope::Branch => Comparison::Since((*base)?),
        };
        Some(repo_changed_files(repo, comparison, ignore_whitespace))
    });
    let mut files = Vec::new();
    for listed in join_all(listed).await {
        match listed {
            Ok(listed) => files.extend(listed),
            Err(error) => {
                warn!(%error, "Could not list a repository's changed files");
                return None;
            }
        }
    }
    (files.len() <= MAX_LISTED_FILES).then_some(files)
}

async fn repo_changed_files(
    repo: &GitRepo,
    comparison: Comparison<'_>,
    ignore_whitespace: bool,
) -> Result<Vec<DiffFile>, GitError> {
    let read = Read {
        repo,
        ignore_whitespace,
        with_patch: false,
    };
    let mut output = read.tracked(comparison, &[]).await?;
    if matches!(comparison, Comparison::WorkingTree) {
        output.push_str(&read.untracked(&[]).await?);
    }
    let (entries, _) = parse(&output);
    let on_disk = disk_stamps(
        repo,
        entries.iter().map(|entry| entry.path.to_string()).collect(),
    )
    .await;
    Ok(entries
        .iter()
        .map(|entry| entry.changed_file(repo, &on_disk))
        .collect())
}

/// The patches of `request`'s files, each as a read of that file alone gives it.
///
/// Leaves out a file with no change in the scope, and, when several are asked
/// for, one that does not fit or whose patch cannot be told apart: the caller
/// reads those again. Fails only when git answered for none of them.
pub async fn file_patches(
    repos: &[GitRepo],
    request: &FilePatchesRequest<'_>,
) -> Result<Vec<FilePatch>, GitError> {
    let reads = repos.iter().filter_map(|repo| {
        let paths: Vec<&str> = request
            .paths
            .iter()
            .filter(|path| {
                repo_holding(repos, path).is_some_and(|holder| holder.prefix == repo.prefix)
            })
            .filter_map(|path| in_repo(repo, path))
            // A path that leaves the repository fails git for the files beside it.
            .filter(|path| !path.is_empty() && !path.split('/').any(|segment| segment == ".."))
            .collect();
        (!paths.is_empty()).then(|| repo_file_patches(repo, request, paths))
    });

    let mut answered = Vec::new();
    let mut failed = None;
    for read in join_all(reads).await {
        match read {
            Ok(patches) => answered.extend(patches),
            Err(error) => {
                warn!(%error, "Could not read a repository's file patches");
                failed = Some(error);
            }
        }
    }
    if let (true, Some(error)) = (answered.is_empty(), failed) {
        return Err(error);
    }

    let alone = request.paths.len() == 1;
    let mut remaining = FILE_PATCH_MAX_BYTES;
    let mut patches = Vec::with_capacity(answered.len());
    for (file, whole) in answered {
        if !alone {
            let Some(left) = remaining.checked_sub(whole.diff.len()) else {
                continue;
            };
            remaining = left;
        }
        let mut patch = PatchBuilder::new(FILE_PATCH_MAX_BYTES);
        patch.push(&whole);
        patches.push(FilePatch {
            file,
            patch: patch.finish(),
        });
    }
    Ok(patches)
}

async fn repo_file_patches(
    repo: &GitRepo,
    request: &FilePatchesRequest<'_>,
    paths: Vec<&str>,
) -> Result<Vec<(DiffFile, Patch)>, GitError> {
    let base = match (request.scope, request.base_ref) {
        (DiffScope::WorkingTree, _) => None,
        (DiffScope::Branch, Some(requested)) => verified_ref(&repo.abs_path, requested).await,
        (DiffScope::Branch, None) => {
            let head_ref = current_branch(&repo.abs_path).await;
            detect_base_ref(&repo.abs_path, head_ref.as_deref()).await
        }
    };
    let comparison = match (request.scope, base.as_deref()) {
        (DiffScope::WorkingTree, _) => Comparison::WorkingTree,
        (DiffScope::Branch, Some(base)) => Comparison::Since(base),
        (DiffScope::Branch, None) => return Ok(Vec::new()),
    };
    let read = Read {
        repo,
        ignore_whitespace: request.ignore_whitespace,
        with_patch: true,
    };
    // Before git reads the files: a stamp newer than its patch would vouch for
    // a stale one.
    let on_disk = disk_stamps(repo, paths.iter().map(ToString::to_string).collect()).await;

    let output = read.tracked(comparison, &paths).await?;
    let mut answered = split(repo, &output, &paths, &on_disk);
    if matches!(comparison, Comparison::WorkingTree) {
        let (tracked, _) = parse(&output);
        let mut left = Vec::new();
        let mut large = Vec::new();
        for path in paths {
            if tracked.iter().any(|entry| entry.path == path) {
                continue;
            }
            match large_file(&Path::new(&repo.abs_path).join(path)).await {
                Some(metadata) => large.push((path, metadata)),
                None => left.push(path),
            }
        }
        if !left.is_empty() {
            let output = read.untracked(&left).await?;
            answered.extend(split(repo, &output, &left, &on_disk));
        }
        if !large.is_empty() {
            let listing = Read {
                with_patch: false,
                ..read
            };
            let named: Vec<&str> = large.iter().map(|(path, _)| *path).collect();
            let output = listing.untracked(&named).await?;
            let (entries, _) = parse(&output);
            for (path, metadata) in &large {
                if let Some(entry) = entries.iter().find(|entry| entry.path == *path) {
                    let file = entry.changed_file(repo, &on_disk);
                    answered.push((file, large_untracked(repo, path, metadata).await));
                }
            }
        }
    }
    Ok(answered)
}

/// How one repository's changes are printed: `--raw` and `--numstat` records,
/// and the patch after them when `with_patch`.
struct Read<'a> {
    repo: &'a GitRepo,
    ignore_whitespace: bool,
    with_patch: bool,
}

impl Read<'_> {
    fn args(&self, subcommand: &'static str) -> Vec<String> {
        let mut args = vec!["--literal-pathspecs".to_string()];
        args.extend(
            patch_args(subcommand)
                .into_iter()
                .filter(|arg| self.with_patch || *arg != "--patch")
                .map(str::to_string),
        );
        args.extend(["--raw", "--no-abbrev", "--numstat", "-z"].map(str::to_string));
        args.extend(prefix_args(&self.repo.prefix));
        if self.ignore_whitespace {
            args.push("--ignore-all-space".to_string());
        }
        args
    }

    /// `git`'s output. Fails when git does: an empty answer means no changes.
    async fn run(
        &self,
        args: &[String],
        env: &[(&str, &OsStr)],
        timeout_secs: u64,
    ) -> Result<String, GitError> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run_git_capture_in(&self.repo.abs_path, &args, env, timeout_secs).await?;
        if output.succeeded() {
            return Ok(output.stdout);
        }
        Err(GitError::CommandFailed(format!(
            "git could not read changed files in {}: {}",
            self.repo.abs_path,
            output.stderr.trim()
        )))
    }

    /// Whether the repository has no commit yet, so every file is untracked.
    async fn is_unborn(&self) -> bool {
        let args = ["rev-parse", "--verify", "--quiet", "HEAD"];
        run_git_capture_in(&self.repo.abs_path, &args, &[], METADATA_TIMEOUT_SECS)
            .await
            .is_ok_and(|output| !output.succeeded())
    }

    /// The changes git tracks, of `paths` or of the whole repository.
    async fn tracked(
        &self,
        comparison: Comparison<'_>,
        paths: &[&str],
    ) -> Result<String, GitError> {
        let mut args = match comparison {
            Comparison::WorkingTree => {
                let mut args = self.args("diff-index");
                args.push("HEAD".to_string());
                args
            }
            Comparison::Since(base) => {
                let mut args = self.args("diff");
                args.push(format!("{base}...HEAD"));
                args
            }
        };
        args.push("--".to_string());
        args.extend(paths.iter().map(ToString::to_string));
        match self.run(&args, &[], DIFF_TIMEOUT_SECS).await {
            Err(_) if matches!(comparison, Comparison::WorkingTree) && self.is_unborn().await => {
                Ok(String::new())
            }
            read => read,
        }
    }

    /// The untracked files as additions, of `paths` or of the whole repository.
    ///
    /// Read in one `git diff-files`, against an index of its own that holds
    /// only them. The checkout's index is never written.
    async fn untracked(&self, paths: &[&str]) -> Result<String, GitError> {
        let mut args: Vec<String> = [
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ]
        .map(str::to_string)
        .to_vec();
        args.extend(paths.iter().map(ToString::to_string));
        let listed = self.run(&args, &[], METADATA_TIMEOUT_SECS).await?;
        let listed: Vec<&str> = listed
            .split('\0')
            // A nested repository is listed with a trailing slash.
            .filter(|path| !path.is_empty() && !path.ends_with('/'))
            .collect();
        if listed.is_empty() {
            return Ok(String::new());
        }
        if listed.len() > MAX_LISTED_FILES {
            return Err(GitError::CommandFailed(format!(
                "{} untracked files are too many to list",
                listed.len()
            )));
        }

        let scratch = tempfile::tempdir().map_err(|error| scratch_failed(&error))?;
        let index = scratch.path().join("index");
        let named = scratch.path().join("paths");
        tokio::fs::write(&named, listed.join("\0"))
            .await
            .map_err(|error| scratch_failed(&error))?;
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        let add = [
            "--literal-pathspecs".to_string(),
            "add".to_string(),
            "--intent-to-add".to_string(),
            "--pathspec-file-nul".to_string(),
            format!("--pathspec-from-file={}", named.display()),
        ];
        let add: Vec<&str> = add.iter().map(String::as_str).collect();
        let added =
            run_git_capture_in(&self.repo.abs_path, &add, &env, METADATA_TIMEOUT_SECS).await?;
        if !added.succeeded() {
            return Err(GitError::CommandFailed(format!(
                "git add --intent-to-add failed: {}",
                added.stderr.trim()
            )));
        }
        // Counted as binary, so listing a large file does not read it.
        let mut args = vec![
            "-c".to_string(),
            format!("core.bigFileThreshold={DIFF_FILE_MAX_BYTES}"),
        ];
        args.extend(self.args("diff-files"));
        self.run(&args, &env, DIFF_TIMEOUT_SECS).await
    }
}

fn scratch_failed(error: &std::io::Error) -> GitError {
    GitError::CommandFailed(format!("Failed to prepare a scratch index: {error}"))
}

/// One changed file as [`Read`] prints it, at its repository-relative path.
#[derive(Debug, PartialEq, Eq)]
struct Entry<'a> {
    path: &'a str,
    additions: u32,
    deletions: u32,
    /// Both modes, both object ids and the status letter.
    raw: Option<[&'a str; 5]>,
}

impl Entry<'_> {
    fn changed_file(&self, repo: &GitRepo, on_disk: &HashMap<String, String>) -> DiffFile {
        let change = match self.raw.map(|[.., status]| status) {
            Some("A") => FileChange::New,
            Some("D") => FileChange::Deleted,
            _ => FileChange::Change,
        };
        let fingerprint = self.raw.and_then(|[old_mode, new_mode, old, new, _]| {
            let unhashed = new.bytes().all(|byte| byte == b'0');
            // git leaves a side it read from the disk unhashed.
            let new = if unhashed && change != FileChange::Deleted {
                on_disk.get(self.path)?
            } else {
                new
            };
            Some(format!("{old_mode}.{new_mode}.{old}.{new}"))
        });
        DiffFile {
            path: placed(repo, self.path),
            change,
            additions: self.additions,
            deletions: self.deletions,
            fingerprint,
        }
    }
}

/// A repository-relative path at its place in the workspace.
fn placed(repo: &GitRepo, path: &str) -> String {
    if repo.prefix.is_empty() {
        path.to_string()
    } else {
        format!("{}/{path}", repo.prefix)
    }
}

/// The records of every `diff` in `output`, and the patch the last one ends on.
///
/// With `-z`, git prints the raw records, the numstat records, then an empty
/// field before the patch. A file with only a raw record has nothing to show:
/// its difference is whitespace that was ignored, or a stale stat.
fn parse(output: &str) -> (Vec<Entry<'_>>, &str) {
    let mut raw = HashMap::new();
    let mut entries = Vec::new();
    let mut rest = output;
    while let Some((field, tail)) = rest.split_once('\0') {
        if field.is_empty() {
            return (entries, tail);
        }
        if let Some(meta) = field.strip_prefix(':') {
            let Some((path, tail)) = tail.split_once('\0') else {
                break;
            };
            let mut fields = meta.split(' ');
            let mut next = || fields.next().unwrap_or("");
            raw.insert(path, [next(), next(), next(), next(), next()]);
            rest = tail;
            continue;
        }
        let mut columns = field.splitn(3, '\t');
        if let (Some(additions), Some(deletions), Some(path)) =
            (columns.next(), columns.next(), columns.next())
        {
            entries.push(Entry {
                path,
                // A binary file counts as `-`.
                additions: additions.parse().unwrap_or(0),
                deletions: deletions.parse().unwrap_or(0),
                raw: raw.get(path).copied(),
            });
        }
        rest = tail;
    }
    (entries, "")
}

/// Each of `paths` that `output` has, with its own part of the patch.
///
/// A patch of one file is taken whole, since git may have quoted the name in
/// its header, by which the parts of several are told apart.
fn split(
    repo: &GitRepo,
    output: &str,
    paths: &[&str],
    on_disk: &HashMap<String, String>,
) -> Vec<(DiffFile, Patch)> {
    let (entries, patch) = parse(output);
    let mut sections: HashMap<&str, String> = HashMap::new();
    let alone = paths.len() == 1 && entries.len() == 1;
    if !alone {
        for section in sections_of(patch) {
            let header = section.lines().next().unwrap_or("");
            // A changed type is a deletion and an addition under one header.
            sections.entry(header).or_default().push_str(section);
        }
    }
    entries
        .iter()
        // git also matches what is under a path that became a directory.
        .filter(|entry| paths.contains(&entry.path))
        .filter_map(|entry| {
            let file = entry.changed_file(repo, on_disk);
            let diff = if alone {
                patch.to_string()
            } else {
                sections.remove(format!("diff --git a/{0} b/{0}", file.path).as_str())?
            };
            Some((
                file,
                Patch {
                    diff,
                    ..Patch::default()
                },
            ))
        })
        .collect()
}

/// `patch` cut before each file header. No line of a file's contents starts
/// with one: a patch puts a marker before every line.
fn sections_of(patch: &str) -> Vec<&str> {
    const HEADER: &str = "diff --git ";
    let mut starts: Vec<usize> = patch
        .match_indices("\ndiff --git ")
        .map(|(at, _)| at + 1)
        .collect();
    if patch.starts_with(HEADER) {
        starts.insert(0, 0);
    }
    let ends = starts.iter().skip(1).copied().chain([patch.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(start, end)| &patch[*start..end])
        .collect()
}

/// What tells one version of each file on disk from the next, without reading
/// it. A file that cannot be examined has no entry.
async fn disk_stamps(repo: &GitRepo, paths: Vec<String>) -> HashMap<String, String> {
    let root = repo.abs_path.clone();
    let stamped = tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .filter_map(|path| {
                let at = std::fs::symlink_metadata(Path::new(&root).join(&path)).ok()?;
                let stamp = format!(
                    "{}-{}.{}-{}.{}-{}",
                    at.len(),
                    at.mtime(),
                    at.mtime_nsec(),
                    at.ctime(),
                    at.ctime_nsec(),
                    at.ino()
                );
                Some((path, stamp))
            })
            .collect()
    })
    .await;
    // Without stamps no fingerprint is sent, and the client re-reads.
    stamped.unwrap_or_else(|error| {
        warn!(%error, "Could not stamp changed files");
        HashMap::new()
    })
}
