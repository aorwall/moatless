use super::*;

#[test]
fn a_repository_subdirectory_becomes_the_patch_path_prefix() {
    assert_eq!(
        prefix_args("moatless"),
        vec![
            "--src-prefix=a/moatless/".to_string(),
            "--dst-prefix=b/moatless/".to_string()
        ]
    );
    assert_eq!(
        prefix_args(""),
        vec!["--src-prefix=a/".to_string(), "--dst-prefix=b/".to_string()]
    );
}

#[test]
fn a_repository_at_the_workspace_root_needs_no_status_prefix() {
    assert_eq!(workspace_relative_prefix("/workspace", "/workspace"), "");
    assert_eq!(workspace_relative_prefix("/workspace/", "/workspace"), "");
    assert_eq!(
        workspace_relative_prefix("/workspace", "/workspace/moatless"),
        "moatless/"
    );
    // A repo_dir that is not under the workspace at all leaves paths as the
    // repository reported them rather than inventing a prefix.
    assert_eq!(workspace_relative_prefix("/workspace", "/elsewhere"), "");
}

#[test]
fn ahead_and_behind_come_off_the_porcelain_header() {
    assert_eq!(parse_ahead_behind("+2 -3"), (2, 3));
    assert_eq!(parse_ahead_behind("+0 -0"), (0, 0));
    assert_eq!(parse_ahead_behind(""), (0, 0));
}

#[test]
fn a_binary_file_is_a_changed_file_with_no_lines() {
    let mut totals = HashMap::new();
    accumulate_numstat("3\t1\tsrc/main.rs\n-\t-\tlogo.png\n", &mut totals);
    assert_eq!(totals.get("src/main.rs"), Some(&(3, 1)));
    assert_eq!(totals.get("logo.png"), Some(&(0, 0)));
}

#[test]
fn staged_and_unstaged_counts_for_one_file_add_up() {
    let mut totals = HashMap::new();
    accumulate_numstat("1\t0\tf.txt\n", &mut totals);
    accumulate_numstat("2\t5\tf.txt\n", &mut totals);
    assert_eq!(totals.get("f.txt"), Some(&(3, 5)));
}

#[test]
fn one_budget_spans_every_repository_in_a_scope() {
    let mut patch = PatchBuilder::new(10);
    patch.push(&Patch {
        diff: "0123456789abcdef".into(),
        ..Patch::default()
    });
    assert!(
        patch.is_full(),
        "the first repository used the whole budget"
    );
    patch.push(&Patch {
        diff: "second".into(),
        ..Patch::default()
    });
    let finished = patch.finish();
    assert!(finished.truncated);
    assert_eq!(finished.diff, format!("0123456789{TRUNCATION_MARKER}"));
}

#[test]
fn patches_within_the_budget_are_joined_whole() {
    let mut patch = PatchBuilder::new(1_000);
    patch.push(&Patch {
        diff: "first\n".into(),
        ..Patch::default()
    });
    patch.push(&Patch {
        diff: String::new(),
        ..Patch::default()
    });
    patch.push(&Patch {
        diff: "second\n".into(),
        ..Patch::default()
    });
    let finished = patch.finish();
    assert!(!finished.truncated);
    assert_eq!(finished.diff, "first\nsecond");
}

#[test]
fn a_cut_never_lands_inside_a_character() {
    let text = "€€€";
    for max in 0..=text.len() {
        let end = char_boundary(text, max);
        assert!(end <= max);
        assert_eq!(end % 3, 0, "{max} cut inside a character");
    }
}

/// Against real repositories, because what is under test is what `git`
/// actually prints — the prefixes it rewrites, the headers for an untracked
/// file, the porcelain fields — and none of that is observable from a mock.
mod against_git {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("git runs in the test environment");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A workspace holding one repository in `repo/`, on a `feature` branch
    /// that has committed one change since `main`, with one uncommitted
    /// edit and one untracked file beside it.
    fn workspace() -> TempDir {
        let workspace = TempDir::new().expect("a temp dir");
        let repo = workspace.path().join("repo");
        std::fs::create_dir(&repo).expect("the repo dir");
        git(&repo, &["init", "--initial-branch=main", "-q"]);
        std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").expect("a tracked file");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);

        git(&repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("committed.txt"), "committed\n").expect("a second file");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "on the branch"]);

        std::fs::write(repo.join("tracked.txt"), "one\nTWO\n").expect("an edit");
        std::fs::write(repo.join("untracked.txt"), "fresh\n").expect("an untracked file");
        workspace
    }

    fn root(workspace: &TempDir) -> &str {
        workspace.path().to_str().expect("a utf-8 temp path")
    }

    #[tokio::test]
    async fn every_patch_path_is_workspace_relative() {
        let workspace = workspace();
        let preview = diff_preview(root(&workspace), None, false).await;

        assert!(
            preview
                .working_tree
                .diff
                .contains("diff --git a/repo/tracked.txt b/repo/tracked.txt"),
            "tracked edit is missing its repository prefix: {}",
            preview.working_tree.diff
        );
        assert!(
            preview
                .working_tree
                .diff
                .contains("diff --git a/repo/untracked.txt b/repo/untracked.txt"),
            "untracked file is missing or unprefixed: {}",
            preview.working_tree.diff
        );
        assert!(
            preview.working_tree.diff.contains("new file mode"),
            "an untracked file reads as an addition: {}",
            preview.working_tree.diff
        );
        assert!(
            preview
                .branch
                .diff
                .contains("diff --git a/repo/committed.txt b/repo/committed.txt"),
            "branch scope is missing the committed file: {}",
            preview.branch.diff
        );
        assert!(
            !preview.branch.diff.contains("untracked.txt"),
            "branch scope carries only what is committed: {}",
            preview.branch.diff
        );
    }

    /// One repository of several, read as its own scope: its patch, status
    /// and file reads name paths relative to it, and a name that is not one
    /// of the workspace's repositories is no scope at all.
    #[tokio::test]
    async fn a_repository_scope_reads_one_repository_at_its_own_paths() {
        let workspace = workspace();
        let other = workspace.path().join("other");
        std::fs::create_dir(&other).expect("a second repo dir");
        git(&other, &["init", "--initial-branch=main", "-q"]);
        std::fs::write(other.join("elsewhere.txt"), "x\n").expect("a file");
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-qm", "init"]);
        std::fs::write(other.join("elsewhere.txt"), "y\n").expect("an edit");

        let repo = repository_scope(root(&workspace), "repo")
            .await
            .expect("`repo` is one of the workspace's repositories");
        let preview = diff_preview_of(std::slice::from_ref(&repo), None, false).await;
        assert!(
            preview
                .working_tree
                .diff
                .contains("diff --git a/tracked.txt b/tracked.txt"),
            "paths are relative to the repository: {}",
            preview.working_tree.diff
        );
        assert!(!preview.working_tree.diff.contains("elsewhere.txt"));

        let status = status(&repo.abs_path, &repo.abs_path).await;
        assert_eq!(status.ref_name.as_deref(), Some("feature"));
        assert!(
            status
                .working_tree_files
                .iter()
                .any(|file| file.path == "tracked.txt")
        );

        let (old, new) = diff_file_contents_in(
            &repo.abs_path,
            std::slice::from_ref(&repo),
            &file_request(DiffScope::WorkingTree, "tracked.txt"),
        )
        .await
        .expect("both sides read");
        assert_eq!((old.as_str(), new.as_str()), ("one\ntwo\n", "one\nTWO\n"));

        assert!(
            repository_scope(root(&workspace), "missing")
                .await
                .is_none()
        );
        assert!(repository_scope(root(&workspace), "..").await.is_none());
    }

    fn file_request(scope: DiffScope, path: &str) -> DiffFileRequest<'_> {
        DiffFileRequest {
            scope,
            base_ref: None,
            old_path: path,
            new_path: path,
            added: false,
            deleted: false,
        }
    }

    /// The two sides are the ends the panel's patch was taken between, so
    /// an expanded hunk lines up with the lines around it.
    #[tokio::test]
    async fn a_working_tree_file_reads_head_against_the_disk() {
        let workspace = workspace();
        let (old, new) = diff_file_contents(
            root(&workspace),
            &file_request(DiffScope::WorkingTree, "repo/tracked.txt"),
        )
        .await
        .expect("both sides read");
        assert_eq!(old, "one\ntwo\n");
        assert_eq!(new, "one\nTWO\n");
    }

    #[tokio::test]
    async fn a_new_file_has_an_empty_old_side() {
        let workspace = workspace();
        let request = DiffFileRequest {
            added: true,
            ..file_request(DiffScope::WorkingTree, "repo/untracked.txt")
        };
        let (old, new) = diff_file_contents(root(&workspace), &request)
            .await
            .expect("the new side reads");
        assert_eq!((old.as_str(), new.as_str()), ("", "fresh\n"));
    }

    /// The branch scope is committed work only: the uncommitted edit to
    /// `tracked.txt` is not on either side.
    #[tokio::test]
    async fn a_branch_file_reads_the_merge_base_against_head() {
        let workspace = workspace();
        let (old, new) = diff_file_contents(
            root(&workspace),
            &file_request(DiffScope::Branch, "repo/tracked.txt"),
        )
        .await
        .expect("both sides read");
        assert_eq!((old.as_str(), new.as_str()), ("one\ntwo\n", "one\ntwo\n"));

        let request = DiffFileRequest {
            added: true,
            ..file_request(DiffScope::Branch, "repo/committed.txt")
        };
        let (old, new) = diff_file_contents(root(&workspace), &request)
            .await
            .expect("the committed file reads");
        assert_eq!((old.as_str(), new.as_str()), ("", "committed\n"));
    }

    #[tokio::test]
    async fn a_file_name_holding_two_dots_is_not_a_parent_segment() {
        let workspace = workspace();
        let repo = workspace.path().join("repo");
        std::fs::write(repo.join("a..b.txt"), "dots\n").expect("a dotted file");
        git(&repo, &["add", "a..b.txt"]);
        git(&repo, &["commit", "-qm", "dots"]);
        let request = DiffFileRequest {
            added: true,
            ..file_request(DiffScope::Branch, "repo/a..b.txt")
        };
        let (_, new) = diff_file_contents(root(&workspace), &request)
            .await
            .expect("the dotted file reads");
        assert_eq!(new, "dots\n");
    }

    #[tokio::test]
    async fn a_binary_side_is_refused_rather_than_mangled() {
        let workspace = workspace();
        std::fs::write(workspace.path().join("repo/blob.bin"), [0u8, 1, 2]).expect("a binary file");
        let request = DiffFileRequest {
            added: true,
            ..file_request(DiffScope::WorkingTree, "repo/blob.bin")
        };
        let refused = diff_file_contents(root(&workspace), &request).await;
        assert!(
            matches!(&refused, Err(DiffFileError::Refused(message)) if message.contains("binary")),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_path_outside_every_repository_is_refused() {
        let workspace = workspace();
        let refused = diff_file_contents(
            root(&workspace),
            &file_request(DiffScope::WorkingTree, "elsewhere/file.txt"),
        )
        .await;
        assert!(
            matches!(refused, Err(DiffFileError::Refused(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn the_branch_scope_names_the_base_it_resolved() {
        let workspace = workspace();
        let preview = diff_preview(root(&workspace), None, false).await;

        let range = preview.ranges.first().expect("one repository");
        assert_eq!(range.prefix, "repo");
        assert_eq!(range.head_ref.as_deref(), Some("feature"));
        assert_eq!(range.base_ref.as_deref(), Some("main"));
    }

    /// The panel's base picker sends one ref name for the whole workspace,
    /// and a repository that does not have it must not answer with a patch
    /// taken against something else.
    #[tokio::test]
    async fn a_base_that_does_not_resolve_leaves_the_branch_scope_empty() {
        let workspace = workspace();
        let preview = diff_preview(root(&workspace), Some("origin/nope"), false).await;

        assert_eq!(preview.branch.diff, "");
        assert_eq!(
            preview.ranges.first().expect("one repository").base_ref,
            None
        );
    }

    #[tokio::test]
    async fn whitespace_only_edits_disappear_when_they_are_ignored() {
        let workspace = workspace();
        std::fs::write(workspace.path().join("repo/tracked.txt"), "one  \ntwo\n")
            .expect("a whitespace-only edit");

        let header = "diff --git a/repo/tracked.txt b/repo/tracked.txt";
        let kept = diff_preview(root(&workspace), None, false).await;
        assert!(kept.working_tree.diff.contains(header));

        let ignored = diff_preview(root(&workspace), None, true).await;
        assert!(
            !ignored.working_tree.diff.contains(header),
            "a whitespace-only edit survived --ignore-all-space: {}",
            ignored.working_tree.diff
        );
    }

    /// A stat-dirty file makes porcelain `git diff` rewrite the index under
    /// `index.lock`, racing the agent's own `git commit`.
    #[tokio::test]
    async fn reading_a_stat_dirty_tree_never_rewrites_the_index() {
        use std::os::unix::fs::MetadataExt;

        let workspace = workspace();
        let repo = workspace.path().join("repo");
        // Back to its committed content, but with a newer mtime than the index.
        std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").expect("revert");
        std::fs::File::options()
            .write(true)
            .open(repo.join("tracked.txt"))
            .and_then(|file| {
                let mtime = file.metadata()?.modified()?;
                file.set_modified(mtime + std::time::Duration::from_secs(5))
            })
            .expect("a stat-dirty file");
        let index_inode = || {
            std::fs::metadata(repo.join(".git/index"))
                .expect("an index")
                .ino()
        };
        let before = index_inode();

        let preview = diff_preview(root(&workspace), None, false).await;
        let status = status(root(&workspace), repo.to_str().expect("a utf-8 path")).await;
        let detailed = git::get_git_diff_detailed(root(&workspace)).await;

        assert_eq!(index_inode(), before, "a read replaced .git/index");
        // Plumbing skips no stat-dirty entry itself; content-identical
        // must still read as unchanged (checked against git 2.43).
        assert!(
            !preview.working_tree.diff.contains("a/repo/tracked.txt"),
            "{}",
            preview.working_tree.diff
        );
        assert!(
            !status
                .working_tree_files
                .iter()
                .any(|file| file.path == "repo/tracked.txt"),
            "a phantom 0/0 entry: {:?}",
            status.working_tree_files
        );
        assert!(
            !detailed
                .files
                .iter()
                .any(|file| file.filename == "repo/tracked.txt"),
            "a phantom entry in the detailed diff"
        );
    }

    #[tokio::test]
    async fn status_reads_the_branch_and_its_uncommitted_lines() {
        let workspace = workspace();
        let repo = workspace.path().join("repo");
        let status = status(root(&workspace), repo.to_str().expect("a utf-8 path")).await;

        assert!(status.is_repo);
        assert_eq!(status.ref_name.as_deref(), Some("feature"));
        assert!(!status.is_default_ref);
        assert!(!status.has_primary_remote);
        assert!(!status.has_upstream);
        assert_eq!((status.ahead_count, status.behind_count), (0, 0));
        // One commit on `feature` that `main` does not have, counted against
        // the default branch even without a remote.
        assert_eq!(status.ahead_of_default_count, 1);
        assert!(status.has_working_tree_changes);
        let tracked = status
            .working_tree_files
            .iter()
            .find(|file| file.path == "repo/tracked.txt")
            .expect("the edited file, at a workspace-relative path");
        assert_eq!((tracked.insertions, tracked.deletions), (1, 1));
    }

    /// A workspace holding two repositories on `main`, each with one
    /// committed file and nothing uncommitted.
    fn clean_workspace() -> TempDir {
        let workspace = TempDir::new().expect("a temp dir");
        for name in ["primary", "secondary"] {
            let repo = workspace.path().join(name);
            std::fs::create_dir(&repo).expect("the repo dir");
            git(&repo, &["init", "--initial-branch=main", "-q"]);
            std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").expect("a tracked file");
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "-qm", "init"]);
        }
        workspace
    }

    /// A task that stayed on the default branch has its whole diff in the
    /// working-tree scope, and the client only opens that scope when the
    /// status says there is one — so a change in a repository other than
    /// the primary has to reach it.
    #[tokio::test]
    async fn a_second_repositorys_edit_is_a_working_tree_change() {
        let workspace = clean_workspace();
        std::fs::write(workspace.path().join("secondary/tracked.txt"), "one\nTWO\n")
            .expect("an edit");
        let primary = workspace.path().join("primary");

        let status = status(root(&workspace), primary.to_str().expect("a utf-8 path")).await;

        assert!(status.has_working_tree_changes);
        // Branch state still describes the primary alone.
        assert_eq!(status.ref_name.as_deref(), Some("main"));
        assert!(status.is_default_ref);
        let edited = status
            .working_tree_files
            .iter()
            .find(|file| file.path == "secondary/tracked.txt")
            .expect("the second repository's edit, at a workspace-relative path");
        assert_eq!((edited.insertions, edited.deletions), (1, 1));
    }

    #[tokio::test]
    async fn a_second_repositorys_untracked_file_is_a_working_tree_change() {
        let workspace = clean_workspace();
        std::fs::write(workspace.path().join("secondary/untracked.txt"), "fresh\n")
            .expect("an untracked file");
        let primary = workspace.path().join("primary");

        let status = status(root(&workspace), primary.to_str().expect("a utf-8 path")).await;

        assert!(status.has_working_tree_changes);
    }

    #[tokio::test]
    async fn a_clean_workspace_reports_no_working_tree_changes() {
        let workspace = clean_workspace();
        let primary = workspace.path().join("primary");

        let status = status(root(&workspace), primary.to_str().expect("a utf-8 path")).await;

        assert!(!status.has_working_tree_changes);
        assert!(status.working_tree_files.is_empty());
    }

    #[tokio::test]
    async fn ahead_of_default_is_zero_on_the_default_branch() {
        let workspace = workspace();
        let repo = workspace.path().join("repo");
        git(&repo, &["checkout", "-q", "main"]);
        let status = status(root(&workspace), repo.to_str().expect("a utf-8 path")).await;

        assert!(status.is_default_ref);
        assert_eq!(status.ahead_of_default_count, 0);
    }

    #[tokio::test]
    async fn ahead_of_default_is_zero_when_no_default_branch_resolves() {
        let workspace = TempDir::new().expect("a temp dir");
        let repo = workspace.path().join("repo");
        std::fs::create_dir(&repo).expect("the repo dir");
        git(&repo, &["init", "--initial-branch=trunk", "-q"]);
        std::fs::write(repo.join("a.txt"), "a\n").expect("a file");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["checkout", "-q", "-b", "work"]);
        std::fs::write(repo.join("b.txt"), "b\n").expect("a second file");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "more"]);

        let status = status(root(&workspace), repo.to_str().expect("a utf-8 path")).await;
        assert_eq!(status.ref_name.as_deref(), Some("work"));
        assert!(!status.is_default_ref);
        assert_eq!(status.ahead_of_default_count, 0);
    }

    /// The case `branch.ab` cannot answer and the one that decides whether
    /// Create PR is reachable: a branch pushed to its upstream reports
    /// `ahead_count` zero, yet is still one commit past the default branch.
    #[tokio::test]
    async fn ahead_of_default_survives_a_push_that_zeroes_ahead_of_upstream() {
        let origin = TempDir::new().expect("a temp dir");
        git(
            origin.path(),
            &["init", "--bare", "-q", "--initial-branch=main"],
        );
        let origin_url = origin.path().to_str().expect("a utf-8 path");

        let workspace = TempDir::new().expect("a temp dir");
        let repo = workspace.path().join("repo");
        std::fs::create_dir(&repo).expect("the repo dir");
        git(&repo, &["init", "--initial-branch=main", "-q"]);
        git(&repo, &["remote", "add", "origin", origin_url]);
        std::fs::write(repo.join("a.txt"), "a\n").expect("a file");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["push", "-q", "-u", "origin", "main"]);

        git(&repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("b.txt"), "b\n").expect("a second file");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "on the branch"]);
        git(&repo, &["push", "-q", "-u", "origin", "feature"]);

        let status = status(root(&workspace), repo.to_str().expect("a utf-8 path")).await;
        assert!(status.has_upstream);
        assert_eq!(
            (status.ahead_count, status.behind_count),
            (0, 0),
            "up to date with its upstream after the push"
        );
        assert_eq!(
            status.ahead_of_default_count, 1,
            "still one commit past the default branch"
        );
    }

    #[tokio::test]
    async fn a_workspace_without_a_repository_has_nothing_to_review() {
        let workspace = TempDir::new().expect("a temp dir");
        std::fs::write(workspace.path().join("loose.txt"), "hi").expect("a loose file");

        let preview = diff_preview(root(&workspace), None, false).await;
        assert_eq!(preview.working_tree.diff, "");
        assert_eq!(preview.branch.diff, "");
        assert!(preview.ranges.is_empty());

        let status = status(root(&workspace), root(&workspace)).await;
        assert!(!status.is_repo);
        let refs = list_refs(root(&workspace)).await;
        assert!(!refs.is_repo);
        assert!(refs.refs.is_empty());
        assert_eq!(
            primary_repo_dir(root(&workspace), None).await,
            root(&workspace)
        );
    }

    /// A task that checked nothing out reviews the repository it cloned
    /// since, rather than the empty workspace root.
    #[tokio::test]
    async fn a_repository_cloned_into_an_empty_workspace_is_the_primary() {
        let workspace = workspace();
        let ws = root(&workspace);
        let repo = workspace.path().join("repo");

        let primary = primary_repo_dir(ws, None).await;
        assert_eq!(primary, repo.to_str().expect("a utf-8 path"));
        assert!(status(ws, &primary).await.is_repo);
        // A checkout the backend supplied is never second-guessed.
        let elsewhere = workspace.path().join("other");
        let elsewhere = elsewhere.to_str().expect("a utf-8 path");
        assert_eq!(primary_repo_dir(ws, Some(elsewhere)).await, elsewhere);
    }

    #[tokio::test]
    async fn refs_carry_which_one_is_checked_out_and_which_is_default() {
        let workspace = workspace();
        let repo = workspace.path().join("repo");
        let listing = list_refs(repo.to_str().expect("a utf-8 path")).await;

        assert!(listing.is_repo);
        assert!(!listing.truncated);
        let mut named: Vec<_> = listing
            .refs
            .iter()
            .map(|reference| {
                (
                    reference.name.as_str(),
                    reference.current,
                    reference.is_default,
                    reference.is_remote,
                )
            })
            .collect();
        named.sort_unstable();
        assert_eq!(
            named,
            vec![
                ("feature", true, false, false),
                ("main", false, true, false)
            ]
        );
    }

    #[tokio::test]
    async fn a_large_untracked_file_is_listed_without_its_contents() {
        let workspace = workspace_of(&["a", "b"], 1);
        let large = "needle\n".repeat(DIFF_FILE_MAX_BYTES / 7 + 1);
        let odd = "big \"é\".txt";
        std::fs::write(workspace.path().join("a").join(odd), &large).expect("a large file");
        let preview = diff_preview(root(&workspace), None, false).await;
        let diff = &preview.working_tree.diff;

        assert!(!diff.contains("needle"), "its contents are not carried");
        assert!(
            diff.contains(
                r#"diff --git "a/a/big \"é\".txt" "b/a/big \"é\".txt"
new file mode 100644"#
            ),
            "it is listed: {diff}"
        );
        assert!(
            diff.contains("b/a/new-000.txt") && diff.contains("b/b/new-000.txt"),
            "the files after it are still diffed: {diff}"
        );
        assert!(preview.working_tree.omitted && !preview.working_tree.truncated);
    }

    #[tokio::test]
    async fn a_large_untracked_binary_file_reads_as_git_reports_one() {
        let workspace = workspace_of(&["a"], 0);
        std::fs::write(
            workspace.path().join("a/clip.bin"),
            vec![0_u8; DIFF_FILE_MAX_BYTES + 1],
        )
        .expect("a large binary file");
        let preview = diff_preview(root(&workspace), None, false).await;
        assert!(
            preview
                .working_tree
                .diff
                .contains("Binary files /dev/null and b/a/clip.bin differ"),
            "{}",
            preview.working_tree.diff
        );
        assert!(!preview.working_tree.truncated && !preview.working_tree.omitted);
    }

    /// Several repositories, each on a branch past `main` with an edit and
    /// untracked files, so the patch order across them is observable.
    fn workspace_of(names: &[&str], untracked: usize) -> TempDir {
        let workspace = TempDir::new().expect("a temp dir");
        for name in names {
            let repo = workspace.path().join(name);
            std::fs::create_dir(&repo).expect("the repo dir");
            git(&repo, &["init", "--initial-branch=main", "-q"]);
            std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").expect("a tracked file");
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "-qm", "init"]);
            git(&repo, &["checkout", "-q", "-b", "feature"]);
            std::fs::write(repo.join("committed.txt"), format!("{name}\n")).expect("a file");
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "-qm", "on the branch"]);
            std::fs::write(repo.join("tracked.txt"), "one\nTWO\n").expect("an edit");
            for index in 0..untracked {
                std::fs::write(repo.join(format!("new-{index:03}.txt")), "fresh\n")
                    .expect("an untracked file");
            }
        }
        workspace
    }

    /// Repositories are read concurrently; the scopes still join them in
    /// directory order, so a patch never reorders between two reads.
    #[tokio::test]
    async fn repositories_join_in_directory_order() {
        let workspace = workspace_of(&["c", "a", "b"], 1);
        let preview = diff_preview(root(&workspace), None, false).await;

        let prefixes: Vec<_> = preview.ranges.iter().map(|r| r.prefix.as_str()).collect();
        assert_eq!(prefixes, ["a", "b", "c"]);
        for diff in [&preview.working_tree.diff, &preview.branch.diff] {
            let order: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|name| {
                    diff.find(&format!("b/{name}/"))
                        .expect("every repository in the patch")
                })
                .collect();
            assert!(order.is_sorted(), "out of order: {diff}");
        }
    }

    #[tokio::test]
    async fn a_working_tree_scope_past_its_budget_ends_on_the_marker() {
        let workspace = workspace_of(&["a", "b"], 1_000);
        let preview = diff_preview(root(&workspace), None, false).await;

        assert!(preview.working_tree.truncated);
        assert!(preview.working_tree.diff.ends_with(TRUNCATION_MARKER));
        assert!(
            preview.working_tree.diff.len()
                <= WORKING_TREE_PATCH_MAX_BYTES + TRUNCATION_MARKER.len()
        );
    }

    /// `status` and `diff` run `git` inside a nested repository, under config
    /// the outer checkout's overrides never see.
    #[tokio::test]
    async fn a_nested_repository_s_filter_does_not_run() {
        let workspace = workspace();
        let repo = workspace.path().join("repo");
        let nested = repo.join("nested");
        std::fs::create_dir(&nested).expect("the nested dir");
        git(&nested, &["init", "--initial-branch=main", "-q"]);
        std::fs::write(nested.join("a.txt"), "a\n").expect("a nested file");
        std::fs::write(nested.join(".gitattributes"), "*.txt filter=x\n").expect("attributes");
        git(&nested, &["add", "-A"]);
        git(&nested, &["commit", "-qm", "init"]);
        git(&repo, &["add", "nested"]);
        git(&repo, &["commit", "-qm", "nest"]);
        let marker = workspace.path().join("marker");
        let clean = format!("touch {}; cat", marker.display());
        git(&nested, &["config", "filter.x.clean", &clean]);
        // Same length and a new mtime, so git has to hash it.
        std::fs::write(nested.join("a.txt"), "b\n").expect("a nested edit");

        let root = workspace.path().display().to_string();
        let dir = repo.display().to_string();
        let _ = status(&root, &dir).await;
        let _ = diff_preview(&root, None, false).await;
        let _ = git::get_git_diff_detailed(&root).await;
        assert!(!marker.exists());

        git(&repo, &["status", "--porcelain"]);
        assert!(marker.exists(), "the filter runs without the flag");
    }
}
