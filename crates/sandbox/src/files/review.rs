//! The git review surfaces: the patch a reviewer reads, the branch state
//! behind it, and the refs they can diff against.
//!
//! Every path is workspace-relative, like [`super::tree`]. A patch spans
//! all of a workspace's repos, each with its own `--src-prefix`/
//! `--dst-prefix`, which don't reach `rename from`/`to`; renames go as
//! delete-plus-add instead.
//!
//! Branch state and refs answer for the primary repo alone (merging would
//! invent a nonexistent branch); the diff and change tally span the workspace.

use std::collections::HashMap;
use std::fmt::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use futures::StreamExt;
use futures::future::join_all;
use futures::stream::FuturesOrdered;
use tracing::warn;

use super::file_patches::{DiffFile, changed_files};
use super::git::{self, GitError, GitRepo};

/// The most one scope's patch carries, matching the reference client's own
/// server — which is where the client's expectations about a patch's size, and
/// its willingness to render one, were formed.
const WORKING_TREE_PATCH_MAX_BYTES: usize = 120_000;
const UNTRACKED_PATCH_MAX_BYTES: usize = 80_000;
const BRANCH_PATCH_MAX_BYTES: usize = 120_000;

/// What a cut patch ends with, matching the reference server's marker so a
/// client that looks for it finds it.
const TRUNCATION_MARKER: &str = "\n\n[truncated]";

/// The most refs one listing carries. A repository past this has more branches
/// than any picker is usable with, and the caller is told the list was cut.
const MAX_REFS: usize = 2_000;

/// Longest a single git invocation here may take. Diffs read the whole working
/// tree, so they are given the same 30s the file-tree overlay already uses;
/// everything else is a metadata read.
pub(super) const DIFF_TIMEOUT_SECS: u64 = 30;
pub(super) const METADATA_TIMEOUT_SECS: u64 = 5;

/// How many untracked files are diffed at once. Each is its own `git` process,
/// so a serial pass over a few hundred files takes seconds of spawn latency.
const UNTRACKED_DIFF_CONCURRENCY: usize = 8;

/// Arguments every patch here is produced with, by `subcommand`: `diff-index`
/// for the working tree (see `git::run_git_capture`), else `diff`.
///
/// `core.quotepath=false` keeps non-ASCII paths readable; the `--no-*` and
/// submodule flags keep repo config out of the patch (`crate::git_command`).
pub(super) fn patch_args(subcommand: &'static str) -> Vec<&'static str> {
    vec![
        "-c",
        "core.quotepath=false",
        subcommand,
        "--patch",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=dirty",
        "--submodule=short",
        "--no-renames",
        "--minimal",
    ]
}

/// Both diff scopes of one workspace, and what each repository was compared
/// against. `working_tree` is what is not committed; `branch` is what this
/// branch has committed since it left its base.
#[derive(Debug, Default)]
pub struct DiffPreview {
    pub working_tree: Patch,
    pub branch: Patch,
    pub ranges: Vec<RepoRange>,
    /// The files of a scope whose patch was cut, in place of that patch. Empty
    /// for a scope that fits, and for one that could not be listed.
    pub working_tree_files: Vec<DiffFile>,
    pub branch_files: Vec<DiffFile>,
}

/// How [`diff_preview_of`] reads a patch.
#[derive(Debug, Clone, Copy, Default)]
pub struct PreviewOptions {
    pub ignore_whitespace: bool,
    /// Answer a scope whose patch would be cut with its files instead.
    pub list_cut_files: bool,
}

/// One scope's patch, and whether it is the whole of one.
#[derive(Debug, Default)]
pub struct Patch {
    pub diff: String,
    pub truncated: bool,
    /// A file too large to diff is listed in `diff` without its contents.
    pub omitted: bool,
}

/// What one repository in the workspace was compared against.
#[derive(Debug)]
pub struct RepoRange {
    /// Workspace-relative repository directory; empty at the workspace root.
    pub prefix: String,
    /// The resolved base, or `None` when the repository has none to compare to.
    pub base_ref: Option<String>,
    /// The current branch, or `None` when detached or unborn.
    pub head_ref: Option<String>,
}

/// One repository's branch state.
#[derive(Debug, Default)]
pub struct RepoStatus {
    pub is_repo: bool,
    pub ref_name: Option<String>,
    pub is_default_ref: bool,
    pub has_primary_remote: bool,
    pub has_upstream: bool,
    pub ahead_count: u32,
    pub behind_count: u32,
    /// Commits on HEAD that are not on the default branch. Unlike
    /// `ahead_count`, which is measured against upstream and drops to zero once
    /// pushed, this stays positive until the branch merges — deciding whether a
    /// PR can open.
    pub ahead_of_default_count: u32,
    pub has_working_tree_changes: bool,
    pub working_tree_files: Vec<WorkingTreeFile>,
}

/// One file's uncommitted line counts, at a workspace-relative path.
#[derive(Debug)]
pub struct WorkingTreeFile {
    pub path: String,
    pub insertions: u32,
    pub deletions: u32,
}

/// One repository's refs, as a picker offers them.
#[derive(Debug, Default)]
pub struct RefListing {
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub refs: Vec<RefInfo>,
    pub truncated: bool,
}

/// One ref a diff can be taken against.
#[derive(Debug)]
pub struct RefInfo {
    /// `main` for a local ref, `origin/main` for a remote-tracking one.
    pub name: String,
    pub is_remote: bool,
    pub remote_name: Option<String>,
    pub current: bool,
    pub is_default: bool,
}

// ─── Diff preview ────────────────────────────────────────────────

/// The repository cloned to `name` under `workspace_dir`, as a scope of its
/// own: an empty prefix, so what is read from it names paths relative to it.
///
/// `None` for a name that is not one of the workspace's repositories, which
/// also refuses one that would leave `workspace_dir`.
pub async fn repository_scope(workspace_dir: &str, name: &str) -> Option<GitRepo> {
    git::discover_git_repos(workspace_dir)
        .await
        .into_iter()
        .find(|repo| repo.prefix == name)
        .map(|repo| GitRepo {
            abs_path: repo.abs_path,
            prefix: String::new(),
        })
}

/// Both diff scopes of `repos`; [`DiffPreview`]'s fields say what each means.
///
/// `base_ref` overrides each repo's detected base; a repo that can't resolve it
/// contributes nothing to the branch scope rather than silently falling back to
/// a different base.
pub async fn diff_preview_of(
    repos: &[GitRepo],
    base_ref: Option<&str>,
    options: PreviewOptions,
) -> DiffPreview {
    let ignore_whitespace = options.ignore_whitespace;
    // Repositories are read concurrently, then joined in `repos` order.
    let branches: Vec<_> = repos
        .iter()
        .map(|repo| repo_branch(repo, base_ref, ignore_whitespace))
        .collect();
    let branches = join_all(branches);
    let working_tree = async {
        let mut working_tree = PatchBuilder::new(WORKING_TREE_PATCH_MAX_BYTES);
        // Serial so a repository past a full budget is never read: everything
        // it pushed would be dropped.
        for repo in repos {
            if working_tree.is_full() {
                break;
            }
            let budget = working_tree.remaining();
            let prefixes = prefix_args(&repo.prefix);
            working_tree
                .push(&working_tree_patch(repo, &prefixes, ignore_whitespace, budget).await);
        }
        working_tree.finish()
    };
    let (branches, working_tree) = tokio::join!(branches, working_tree);

    let mut branch = PatchBuilder::new(BRANCH_PATCH_MAX_BYTES);
    let mut ranges = Vec::with_capacity(branches.len());
    for (range, patch) in branches {
        if let Some(patch) = patch {
            branch.push(&patch);
        }
        ranges.push(range);
    }

    let mut preview = DiffPreview {
        working_tree,
        branch: branch.finish(),
        ranges,
        ..DiffPreview::default()
    };
    if options.list_cut_files {
        let bases: Vec<Option<&str>> = preview
            .ranges
            .iter()
            .map(|range| range.base_ref.as_deref())
            .collect();
        let list = |scope, cut: bool| {
            let bases = &bases;
            async move {
                if !cut {
                    return None;
                }
                changed_files(repos, scope, bases, ignore_whitespace).await
            }
        };
        let (working_tree_files, branch_files) = tokio::join!(
            list(DiffScope::WorkingTree, preview.working_tree.truncated),
            list(DiffScope::Branch, preview.branch.truncated),
        );
        if let Some(files) = working_tree_files.filter(|files| !files.is_empty()) {
            preview.working_tree = Patch::default();
            preview.working_tree_files = files;
        }
        if let Some(files) = branch_files.filter(|files| !files.is_empty()) {
            preview.branch = Patch::default();
            preview.branch_files = files;
        }
    }
    preview
}

/// What one repository's branch scope compares, and its patch when a base
/// resolved.
async fn repo_branch(
    repo: &GitRepo,
    base_ref: Option<&str>,
    ignore_whitespace: bool,
) -> (RepoRange, Option<Patch>) {
    let head_ref = current_branch(&repo.abs_path).await;
    let resolved_base = match base_ref {
        Some(requested) => verified_ref(&repo.abs_path, requested).await,
        None => detect_base_ref(&repo.abs_path, head_ref.as_deref()).await,
    };
    let patch = match &resolved_base {
        Some(base) => {
            Some(branch_patch(repo, &prefix_args(&repo.prefix), base, ignore_whitespace).await)
        }
        None => None,
    };
    let range = RepoRange {
        prefix: repo.prefix.clone(),
        base_ref: resolved_base,
        head_ref,
    };
    (range, patch)
}

/// One repository's uncommitted changes, at most `budget` bytes: tracked
/// against HEAD, plus every untracked file as a whole-file addition.
async fn working_tree_patch(
    repo: &GitRepo,
    prefixes: &[String],
    ignore_whitespace: bool,
    budget: usize,
) -> Patch {
    let mut args: Vec<&str> = patch_args("diff-index");
    args.extend(prefixes.iter().map(String::as_str));
    if ignore_whitespace {
        args.push("--ignore-all-space");
    }
    args.push("HEAD");
    args.push("--");

    let mut patch = PatchBuilder::new(budget);
    // A repository whose HEAD is unborn has nothing to diff against and every
    // file in it is untracked, which the pass below covers on its own.
    patch.push(&Patch {
        diff: quiet(&repo.abs_path, &args, DIFF_TIMEOUT_SECS).await,
        ..Patch::default()
    });
    if !patch.is_full() {
        let budget = patch.remaining().min(UNTRACKED_PATCH_MAX_BYTES);
        patch.push(&untracked_patch(repo, prefixes, budget).await);
    }
    patch.finish()
}

/// Every untracked file in one repository, as an addition diff.
///
/// `diff --no-index` against `/dev/null` gives real patches, not hand-assembled
/// ones: git decides the mode, blob hashes, binary-ness, and trailing newline.
async fn untracked_patch(repo: &GitRepo, prefixes: &[String], budget: usize) -> Patch {
    let listed = quiet(
        &repo.abs_path,
        &[
            "-c",
            "core.quotepath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        METADATA_TIMEOUT_SECS,
    )
    .await;

    let paths: Vec<&str> = listed.split('\0').filter(|path| !path.is_empty()).collect();
    let mut pending = paths.into_iter();
    let mut patch = PatchBuilder::new(budget);
    // A window kept in the listing's order. Breaking drops the diffs still in
    // flight, and `run_git_capture`'s `kill_on_drop` ends their processes.
    let mut in_flight = FuturesOrdered::new();
    for path in pending.by_ref().take(UNTRACKED_DIFF_CONCURRENCY) {
        in_flight.push_back(untracked_diff(repo, prefixes, path));
    }
    while let Some(diff) = in_flight.next().await {
        patch.push(&diff);
        if patch.is_full() {
            break;
        }
        if let Some(path) = pending.next() {
            in_flight.push_back(untracked_diff(repo, prefixes, path));
        }
    }
    drop(in_flight);
    patch.finish()
}

/// One untracked file as an addition diff, empty when git could not read it.
/// One past [`DIFF_FILE_MAX_BYTES`] is described by [`large_untracked`].
async fn untracked_diff(repo: &GitRepo, prefixes: &[String], path: &str) -> Patch {
    if let Some(metadata) = large_file(&Path::new(&repo.abs_path).join(path)).await {
        return large_untracked(repo, path, &metadata).await;
    }
    let mut args: Vec<&str> = patch_args("diff");
    args.extend(prefixes.iter().map(String::as_str));
    args.extend(["--no-index", "--", "/dev/null", path]);
    // `--no-index` exits 1 exactly when the two sides differ, which for a file
    // against `/dev/null` is every time it produced a patch at all.
    let diff = capture(&repo.abs_path, &args, DIFF_TIMEOUT_SECS)
        .await
        .map_or_default(|output| output.stdout);
    Patch {
        diff,
        ..Patch::default()
    }
}

/// What `path` is on disk, when it is a file past [`DIFF_FILE_MAX_BYTES`].
pub(super) async fn large_file(path: &Path) -> Option<std::fs::Metadata> {
    // Not followed: git diffs a link as the path it holds.
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    (metadata.is_file() && metadata.len() > DIFF_FILE_MAX_BYTES as u64).then_some(metadata)
}

/// A large untracked file's patch header, written here because git reads a file
/// whole to write one. A binary file is not `omitted`: git shows no more of it.
pub(super) async fn large_untracked(
    repo: &GitRepo,
    path: &str,
    metadata: &std::fs::Metadata,
) -> Patch {
    let sniffed = Path::new(&repo.abs_path).join(path);
    let path = if repo.prefix.is_empty() {
        path.to_string()
    } else {
        format!("{}/{path}", repo.prefix)
    };
    let new = quoted_path(&format!("b/{path}"));
    let mode = if metadata.permissions().mode() & 0o100 == 0 {
        "100644"
    } else {
        "100755"
    };
    let mut diff = format!(
        "diff --git {} {new}\nnew file mode {mode}",
        quoted_path(&format!("a/{path}"))
    );
    let binary = tokio::task::spawn_blocking(move || super::binary::starts_binary(&sniffed))
        .await
        // reason: a failed sniff reports the file as omitted, which hides nothing.
        .unwrap_or_default();
    if binary {
        let _ = write!(diff, "\nBinary files /dev/null and {new} differ");
    }
    Patch {
        diff,
        omitted: !binary,
        ..Patch::default()
    }
}

/// `path` as a patch header names it: quoted when it holds a quote, a backslash
/// or a control character, which `core.quotepath=false` does not turn off.
fn quoted_path(path: &str) -> String {
    let special = |c: char| c.is_ascii_control() || c == '"' || c == '\\';
    if !path.contains(special) {
        return path.to_string();
    }
    let mut quoted = String::from('"');
    for c in path.chars() {
        match c {
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            '"' | '\\' => quoted.extend(['\\', c]),
            c if c.is_ascii_control() => {
                let _ = write!(quoted, "\\{:03o}", u32::from(c));
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// One repository's committed changes since it left `base_ref`.
async fn branch_patch(
    repo: &GitRepo,
    prefixes: &[String],
    base_ref: &str,
    ignore_whitespace: bool,
) -> Patch {
    let range = format!("{base_ref}...HEAD");
    let mut args: Vec<&str> = patch_args("diff");
    args.extend(prefixes.iter().map(String::as_str));
    if ignore_whitespace {
        args.push("--ignore-all-space");
    }
    args.push(&range);

    Patch {
        diff: quiet(&repo.abs_path, &args, DIFF_TIMEOUT_SECS).await,
        ..Patch::default()
    }
}

/// The `--src-prefix`/`--dst-prefix` pair that writes a repository's
/// workspace-relative directory into its patch headers.
pub(super) fn prefix_args(repo_prefix: &str) -> Vec<String> {
    let path = if repo_prefix.is_empty() {
        String::new()
    } else {
        format!("{repo_prefix}/")
    };
    vec![
        format!("--src-prefix=a/{path}"),
        format!("--dst-prefix=b/{path}"),
    ]
}

// ─── Branch state ────────────────────────────────────────────────

/// The directory [`status`] and [`list_refs`] read as the primary repository.
///
/// `checkout`, the directory the workspace's primary repository was checked
/// out to, or `None` when it places none: then the first repository cloned
/// into `workspace_dir` since stands in, so a `moat repos clone` shows up in
/// review, and with none `workspace_dir` itself.
pub async fn primary_repo_dir(workspace_dir: &str, checkout: Option<&str>) -> String {
    if let Some(checkout) = checkout {
        return checkout.to_string();
    }
    git::discover_git_repos(workspace_dir)
        .await
        .into_iter()
        .next()
        .map_or_else(|| workspace_dir.to_string(), |repo| repo.abs_path)
}

/// The primary repository's branch state, with the whole workspace's
/// uncommitted changes beside it, at workspace-relative paths.
pub async fn status(workspace_dir: &str, repo_dir: &str) -> RepoStatus {
    let porcelain = match capture(
        repo_dir,
        &[
            "status",
            "--porcelain=2",
            "--branch",
            "--ignore-submodules=dirty",
        ],
        METADATA_TIMEOUT_SECS,
    )
    .await
    {
        Ok(output) if output.succeeded() => output.stdout,
        // Not a repository, or a git that could not answer: both leave the
        // caller with "there is nothing to review here", which is true.
        _ => return RepoStatus::default(),
    };

    let mut status = RepoStatus {
        is_repo: true,
        ..RepoStatus::default()
    };
    for line in porcelain.lines() {
        let Some(header) = line.strip_prefix("# ") else {
            // Every other line is one changed path — tracked, untracked or
            // unmerged. Which it is only matters to the counts below.
            status.has_working_tree_changes = true;
            continue;
        };
        if let Some(head) = header.strip_prefix("branch.head ") {
            status.ref_name = (head != "(detached)").then(|| head.to_string());
        } else if header.starts_with("branch.upstream ") {
            status.has_upstream = true;
        } else if let Some(ab) = header.strip_prefix("branch.ab ") {
            (status.ahead_count, status.behind_count) = parse_ahead_behind(ab);
        }
    }

    // A second command, because `branch.ab` only ever describes the upstream.
    // `detect_base_ref` resolves the ref the change will be proposed against —
    // `origin/<default>` when it exists — and answers `None` when no default
    // branch resolves or HEAD is already on it, both of which count as zero.
    let ahead_of_default = async {
        match detect_base_ref(repo_dir, status.ref_name.as_deref()).await {
            Some(base) => ahead_of_default_count(repo_dir, &base).await,
            None => 0,
        }
    };
    let (has_remote, default_branch, ahead_of_default, (changed_elsewhere, files)) = tokio::join!(
        has_primary_remote(repo_dir),
        default_branch(repo_dir),
        ahead_of_default,
        workspace_working_tree(workspace_dir, repo_dir),
    );
    status.has_primary_remote = has_remote;
    status.is_default_ref = match (&status.ref_name, &default_branch) {
        (Some(head), Some(default)) => head == default,
        _ => false,
    };
    status.ahead_of_default_count = ahead_of_default;
    status.has_working_tree_changes |= changed_elsewhere;
    status.working_tree_files = files;
    status
}

/// Every repository's uncommitted changes, and whether one outside
/// `primary_dir` has any.
///
/// [`status`]'s porcelain read answers for `primary_dir` alone, so each
/// other repository is asked on its own: a task editing only a secondary
/// checkout still has changes a branch-scoped review would miss.
async fn workspace_working_tree(
    workspace_dir: &str,
    primary_dir: &str,
) -> (bool, Vec<WorkingTreeFile>) {
    let repos = git::discover_git_repos(workspace_dir).await;
    let others: Vec<_> = repos
        .iter()
        .filter(|repo| repo.abs_path.trim_end_matches('/') != primary_dir.trim_end_matches('/'))
        .map(|repo| other_repo_working_tree(workspace_dir, &repo.abs_path))
        .collect();
    let (mut files, elsewhere) = tokio::join!(
        working_tree_files(workspace_dir, primary_dir),
        join_all(others),
    );
    let mut changed_elsewhere = false;
    for (changed, repo_files) in elsewhere {
        changed_elsewhere |= changed;
        files.extend(repo_files);
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    (changed_elsewhere, files)
}

/// A non-primary repository's [`has_uncommitted_changes`] and
/// [`working_tree_files`], read together.
async fn other_repo_working_tree(
    workspace_dir: &str,
    repo_dir: &str,
) -> (bool, Vec<WorkingTreeFile>) {
    tokio::join!(
        has_uncommitted_changes(repo_dir),
        working_tree_files(workspace_dir, repo_dir),
    )
}

/// Whether one repository holds anything uncommitted.
///
/// Read from the porcelain rather than from [`working_tree_files`], whose
/// `--numstat` counts no untracked file — a repository holding only new files
/// would otherwise read as clean.
async fn has_uncommitted_changes(repo_dir: &str) -> bool {
    capture(
        repo_dir,
        &["status", "--porcelain", "--ignore-submodules=dirty"],
        METADATA_TIMEOUT_SECS,
    )
    .await
    .is_ok_and(|output| output.succeeded() && !output.stdout.trim().is_empty())
}

/// `+2 -3` as the pair a client counts with.
fn parse_ahead_behind(field: &str) -> (u32, u32) {
    let mut counts = field.split_whitespace();
    let ahead = counts
        .next()
        .and_then(|value| value.strip_prefix('+'))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let behind = counts
        .next()
        .and_then(|value| value.strip_prefix('-'))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    (ahead, behind)
}

/// Per-file line counts for what is not committed, at workspace-relative paths.
///
/// An unborn HEAD has nothing to diff against, so staged and unstaged counts
/// are read separately and added — the same total `diff HEAD` gives once a
/// first commit exists.
async fn working_tree_files(workspace_dir: &str, repo_dir: &str) -> Vec<WorkingTreeFile> {
    let numstat = capture(
        repo_dir,
        &[
            "-c",
            "core.quotepath=false",
            "diff-index",
            "-M",
            "--numstat",
            "--ignore-submodules=dirty",
            "HEAD",
        ],
        METADATA_TIMEOUT_SECS,
    )
    .await;
    let mut totals: HashMap<String, (u32, u32)> = HashMap::new();
    match numstat {
        Ok(output) if output.succeeded() => accumulate_numstat(&output.stdout, &mut totals),
        _ => {
            for args in [
                [
                    "-c",
                    "core.quotepath=false",
                    "diff-files",
                    "--numstat",
                    "--ignore-submodules=dirty",
                ]
                .as_slice(),
                [
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--cached",
                    "--numstat",
                    "--ignore-submodules=dirty",
                ]
                .as_slice(),
            ] {
                accumulate_numstat(
                    &quiet(repo_dir, args, METADATA_TIMEOUT_SECS).await,
                    &mut totals,
                );
            }
        }
    }

    let prefix = workspace_relative_prefix(workspace_dir, repo_dir);
    let mut files: Vec<WorkingTreeFile> = totals
        .into_iter()
        .map(|(path, (insertions, deletions))| WorkingTreeFile {
            path: format!("{prefix}{path}"),
            insertions,
            deletions,
        })
        .collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    files
}

/// Add one `--numstat` block's counts into `totals`.
///
/// A binary file reports `-` for both counts; it lands as a changed file with
/// zero lines rather than being dropped.
fn accumulate_numstat(output: &str, totals: &mut HashMap<String, (u32, u32)>) {
    for line in output.lines() {
        let mut fields = line.split('\t');
        let (Some(insertions), Some(deletions), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let entry = totals.entry(path.to_string()).or_default();
        entry.0 += insertions.parse().unwrap_or(0);
        entry.1 += deletions.parse().unwrap_or(0);
    }
}

// ─── Refs ────────────────────────────────────────────────────────

/// Every branch of the primary repository a diff can be taken against.
pub async fn list_refs(repo_dir: &str) -> RefListing {
    let listed = match capture(
        repo_dir,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(refname:short)%09%(HEAD)",
            "refs/heads",
            "refs/remotes",
        ],
        METADATA_TIMEOUT_SECS,
    )
    .await
    {
        Ok(output) if output.succeeded() => output.stdout,
        _ => return RefListing::default(),
    };

    let default_branch = default_branch(repo_dir).await;
    let mut refs = Vec::new();
    let mut truncated = false;
    for line in listed.lines() {
        let mut fields = line.split('\t');
        let (Some(full_name), Some(short_name)) = (fields.next(), fields.next()) else {
            continue;
        };
        // `origin/HEAD` is a symbolic ref onto another entry in this same
        // listing, so offering it would put the default branch in the picker
        // twice under two names.
        if full_name.ends_with("/HEAD") {
            continue;
        }
        if refs.len() >= MAX_REFS {
            truncated = true;
            break;
        }
        let remote_name = full_name
            .strip_prefix("refs/remotes/")
            .and_then(|rest| rest.split_once('/'))
            .map(|(remote, _)| remote.to_string());
        let branch_name = match &remote_name {
            Some(remote) => short_name
                .strip_prefix(&format!("{remote}/"))
                .unwrap_or(short_name),
            None => short_name,
        };
        refs.push(RefInfo {
            name: short_name.to_string(),
            is_remote: remote_name.is_some(),
            remote_name,
            current: fields.next() == Some("*"),
            is_default: default_branch.as_deref() == Some(branch_name),
        });
    }

    RefListing {
        is_repo: true,
        has_primary_remote: has_primary_remote(repo_dir).await,
        refs,
        truncated,
    }
}

// ─── Repository facts ────────────────────────────────────────────

/// The branch HEAD is on, or `None` when detached or unborn.
pub(super) async fn current_branch(repo_dir: &str) -> Option<String> {
    let branch = quiet(
        repo_dir,
        &["branch", "--show-current"],
        METADATA_TIMEOUT_SECS,
    )
    .await
    .trim()
    .to_string();
    (!branch.is_empty()).then_some(branch)
}

/// Whether the repository has an `origin`.
async fn has_primary_remote(repo_dir: &str) -> bool {
    quiet(repo_dir, &["remote"], METADATA_TIMEOUT_SECS)
        .await
        .lines()
        .any(|remote| remote.trim() == "origin")
}

/// The repository's default branch, by short name.
///
/// `origin/HEAD` is what the remote itself says, so it is asked first; the
/// conventional names are only a fallback for a clone that never recorded one.
async fn default_branch(repo_dir: &str) -> Option<String> {
    // `capture` rather than `quiet`: a clone that recorded no `origin/HEAD`
    // exits 128 here, and the candidates below are the answer for it, so a
    // warning per call would report a working path as a fault.
    let symbolic = capture(
        repo_dir,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        METADATA_TIMEOUT_SECS,
    )
    .await
    .ok()
    .filter(git::GitOutput::succeeded)
    .map_or_default(|output| output.stdout);
    if let Some(branch) = symbolic.trim().strip_prefix("origin/")
        && !branch.is_empty()
    {
        return Some(branch.to_string());
    }
    for candidate in ["main", "master"] {
        if verified_ref(repo_dir, candidate).await.is_some() {
            return Some(candidate.to_string());
        }
    }
    None
}

/// What this repository's branch should be read against.
///
/// The remote-tracking ref is preferred: a sandbox's local `main` is whatever
/// the clone fetched, while `origin/main` is what the change will actually be
/// proposed against.
pub(super) async fn detect_base_ref(repo_dir: &str, head_ref: Option<&str>) -> Option<String> {
    let default = default_branch(repo_dir).await?;
    // A branch is not a base for itself; the working-tree scope is what has
    // anything to say about a repository sitting on its own default branch.
    if head_ref == Some(default.as_str()) {
        return None;
    }
    let remote = format!("origin/{default}");
    match verified_ref(repo_dir, &remote).await {
        Some(reference) => Some(reference),
        None => verified_ref(repo_dir, &default).await,
    }
}

/// How many commits HEAD carries that `base_ref` does not.
async fn ahead_of_default_count(repo_dir: &str, base_ref: &str) -> u32 {
    let range = format!("{base_ref}..HEAD");
    quiet(
        repo_dir,
        &["rev-list", "--count", &range],
        METADATA_TIMEOUT_SECS,
    )
    .await
    .trim()
    .parse()
    .unwrap_or(0)
}

/// `reference` if this repository resolves it, `None` otherwise.
pub(super) async fn verified_ref(repo_dir: &str, reference: &str) -> Option<String> {
    let resolved = capture(
        repo_dir,
        &["rev-parse", "--verify", "--quiet", reference],
        METADATA_TIMEOUT_SECS,
    )
    .await
    .ok()?;
    resolved
        .succeeded()
        .then(|| reference.to_string())
        .filter(|_| !resolved.stdout.trim().is_empty())
}

/// `repo_dir` as a path prefix in the workspace's path space, with its trailing
/// separator. Empty when the repository *is* the workspace root.
fn workspace_relative_prefix(workspace_dir: &str, repo_dir: &str) -> String {
    let workspace = workspace_dir.trim_end_matches('/');
    let repo = repo_dir.trim_end_matches('/');
    match repo
        .strip_prefix(workspace)
        .map(|rest| rest.trim_matches('/'))
    {
        Some("") | None => String::new(),
        Some(rest) => format!("{rest}/"),
    }
}

// ─── git invocation ──────────────────────────────────────────────

async fn capture(dir: &str, args: &[&str], timeout_secs: u64) -> Result<git::GitOutput, GitError> {
    git::run_git_capture(dir, args, timeout_secs).await
}

/// Run a git command whose failure is not worth failing the whole surface for.
///
/// Every caller assembles one part of a review that stays readable without it,
/// so a repo git refused to answer about contributes nothing rather than
/// emptying the panel.
async fn quiet(dir: &str, args: &[&str], timeout_secs: u64) -> String {
    match capture(dir, args, timeout_secs).await {
        Ok(output) if output.succeeded() => output.stdout,
        Ok(output) => {
            warn!(
                dir = %dir,
                exit_code = output.exit_code,
                stderr = %output.stderr.trim(),
                "git command for the review surface failed"
            );
            String::new()
        }
        Err(error) => {
            warn!(dir = %dir, error = %error, "git command for the review surface did not run");
            String::new()
        }
    }
}

// ─── One file behind a patch ─────────────────────────────────────

/// The most one side of [`diff_file_contents`] carries, matching the reference
/// server's expansion limit, and the largest untracked file diffed.
pub(super) const DIFF_FILE_MAX_BYTES: usize = 1024 * 1024;

/// The [`DiffPreview`] scope a file was named by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffScope {
    WorkingTree,
    Branch,
}

/// One file of a [`DiffPreview`] scope, at the workspace-relative paths its
/// patch names. `added` and `deleted` say which side the patch has none of.
#[derive(Debug)]
pub struct DiffFileRequest<'a> {
    pub scope: DiffScope,
    pub base_ref: Option<&'a str>,
    pub old_path: &'a str,
    pub new_path: &'a str,
    pub added: bool,
    pub deleted: bool,
}

/// Why [`diff_file_contents`] has no contents to give.
#[derive(Debug, thiserror::Error)]
pub enum DiffFileError {
    #[error("{0}")]
    NotFound(String),
    /// The request is understood and has no text answer: a binary or
    /// oversized side, a path outside every repository, no base to read from.
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Git(String),
}

/// Both sides of one file in `request.scope`, whole.
///
/// The ends are the ones [`diff_preview_of`] took that scope's patch between:
/// HEAD and the file on disk, or the merge base with the resolved base and
/// HEAD. A side the patch has none of reads as empty.
pub async fn diff_file_contents(
    workspace_dir: &str,
    request: &DiffFileRequest<'_>,
) -> Result<(String, String), DiffFileError> {
    let repos = git::discover_git_repos(workspace_dir).await;
    diff_file_contents_in(workspace_dir, &repos, request).await
}

/// [`diff_file_contents`] over `repos` alone, with paths relative to `root`.
pub async fn diff_file_contents_in(
    root: &str,
    repos: &[GitRepo],
    request: &DiffFileRequest<'_>,
) -> Result<(String, String), DiffFileError> {
    let named = if request.deleted {
        request.old_path
    } else {
        request.new_path
    };
    let repo = repo_holding(repos, named).ok_or_else(|| {
        DiffFileError::Refused(format!(
            "{named} is not inside a repository in this workspace."
        ))
    })?;
    let old_revision = match request.scope {
        DiffScope::WorkingTree => "HEAD".to_string(),
        DiffScope::Branch => branch_merge_base(repo, request.base_ref).await?,
    };
    let old = if request.added {
        String::new()
    } else {
        blob_at(repo, &old_revision, request.old_path).await?
    };
    let new = match (request.deleted, request.scope) {
        (true, _) => String::new(),
        (false, DiffScope::WorkingTree) => on_disk(root, request.new_path).await?,
        (false, DiffScope::Branch) => blob_at(repo, "HEAD", request.new_path).await?,
    };
    Ok((old, new))
}

/// The repository whose directory holds the workspace-relative `path`, the
/// deepest one when they nest.
pub(super) fn repo_holding<'r>(repos: &'r [GitRepo], path: &str) -> Option<&'r GitRepo> {
    repos
        .iter()
        .filter(|repo| in_repo(repo, path).is_some())
        .max_by_key(|repo| repo.prefix.len())
}

/// `path` relative to `repo`'s root, if it lies inside it.
pub(super) fn in_repo<'p>(repo: &GitRepo, path: &'p str) -> Option<&'p str> {
    if repo.prefix.is_empty() {
        return Some(path);
    }
    path.strip_prefix(repo.prefix.as_str())?.strip_prefix('/')
}

/// Where the branch scope's patch starts for `repo`: the merge base of HEAD
/// with `base_ref`, or with the base [`detect_base_ref`] picks without one.
async fn branch_merge_base(
    repo: &GitRepo,
    base_ref: Option<&str>,
) -> Result<String, DiffFileError> {
    let base = if let Some(requested) = base_ref {
        verified_ref(&repo.abs_path, requested).await
    } else {
        let head_ref = current_branch(&repo.abs_path).await;
        detect_base_ref(&repo.abs_path, head_ref.as_deref()).await
    }
    .ok_or_else(|| {
        DiffFileError::Refused("This repository has no base branch to compare against.".into())
    })?;
    let merge_base = quiet(
        &repo.abs_path,
        &["merge-base", &base, "HEAD"],
        METADATA_TIMEOUT_SECS,
    )
    .await
    .trim()
    .to_string();
    if merge_base.is_empty() {
        return Err(DiffFileError::Refused(format!(
            "This branch shares no history with {base}."
        )));
    }
    Ok(merge_base)
}

/// The text of the workspace-relative `path` as `revision` of `repo` holds it.
async fn blob_at(repo: &GitRepo, revision: &str, path: &str) -> Result<String, DiffFileError> {
    let Some(relative) =
        in_repo(repo, path).filter(|relative| !relative.split('/').any(|segment| segment == ".."))
    else {
        return Err(DiffFileError::Refused(format!(
            "{path} is not inside the repository it was diffed in."
        )));
    };
    let object = format!("{revision}:{relative}");
    let output = capture(
        &repo.abs_path,
        &["cat-file", "blob", &object],
        DIFF_TIMEOUT_SECS,
    )
    .await
    .map_err(|error| DiffFileError::Git(error.to_string()))?;
    if !output.succeeded() {
        // `cat-file` exits 128 for a path the revision does not hold, and that
        // is the one failure a person can act on.
        return Err(DiffFileError::NotFound(format!("{path} at {revision}")));
    }
    expandable(path, output.stdout.into_bytes())
}

/// The text of the workspace-relative `path` in the working tree.
async fn on_disk(workspace_dir: &str, path: &str) -> Result<String, DiffFileError> {
    let full_path = super::validate_path(workspace_dir, path)
        .map_err(|error| DiffFileError::Refused(error.to_string()))?;
    let metadata = tokio::fs::metadata(&full_path)
        .await
        .map_err(|_| DiffFileError::NotFound(path.to_string()))?;
    if !metadata.is_file() {
        return Err(DiffFileError::Refused(format!("{path} is not a file.")));
    }
    if metadata.len() > DIFF_FILE_MAX_BYTES as u64 {
        return Err(too_large(path));
    }
    let bytes = tokio::fs::read(&full_path)
        .await
        .map_err(|error| DiffFileError::Git(format!("Could not read {path}: {error}")))?;
    expandable(path, bytes)
}

/// `bytes` as text, or the refusal a binary or oversized side gets.
fn expandable(path: &str, bytes: Vec<u8>) -> Result<String, DiffFileError> {
    if bytes.len() > DIFF_FILE_MAX_BYTES {
        return Err(too_large(path));
    }
    if bytes.contains(&0) {
        return Err(DiffFileError::Refused(format!(
            "Cannot expand binary file {path}."
        )));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn too_large(path: &str) -> DiffFileError {
    DiffFileError::Refused(format!("{path} exceeds the 1 MB expansion limit."))
}

// ─── Patch assembly ──────────────────────────────────────────────

/// A patch under construction, and the byte budget it stops at.
///
/// The budget is the whole scope's, not one repository's: a workspace whose
/// first repo rewrote everything must not push the second repo's changes past
/// what the client will render without saying so.
pub(super) struct PatchBuilder {
    budget: usize,
    out: String,
    truncated: bool,
    omitted: bool,
}

impl PatchBuilder {
    pub(super) fn new(budget: usize) -> Self {
        Self {
            budget,
            out: String::new(),
            truncated: false,
            omitted: false,
        }
    }

    pub(super) fn is_full(&self) -> bool {
        self.truncated
    }

    /// Bytes a next patch may still carry before it is cut.
    pub(super) fn remaining(&self) -> usize {
        self.budget.saturating_sub(self.out.len())
    }

    pub(super) fn push(&mut self, patch: &Patch) {
        let chunk = patch.diff.trim_end();
        if !self.truncated && !chunk.is_empty() {
            let separator = if self.out.is_empty() { "" } else { "\n" };
            let remaining = self.budget.saturating_sub(self.out.len() + separator.len());
            self.out.push_str(separator);
            if chunk.len() <= remaining {
                self.out.push_str(chunk);
            } else {
                self.out.push_str(&chunk[..char_boundary(chunk, remaining)]);
                self.truncated = true;
            }
        }
        // A patch that was already cut short leaves the scope cut short, but
        // only after what it did carry is in.
        self.truncated |= patch.truncated;
        self.omitted |= patch.omitted;
    }

    pub(super) fn finish(mut self) -> Patch {
        if self.truncated && !self.out.is_empty() && !self.out.ends_with(TRUNCATION_MARKER) {
            self.out.push_str(TRUNCATION_MARKER);
        }
        Patch {
            diff: self.out,
            truncated: self.truncated,
            omitted: self.omitted,
        }
    }
}

/// The largest offset at or below `max` that does not land inside a character.
fn char_boundary(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

#[cfg(test)]
mod tests;
