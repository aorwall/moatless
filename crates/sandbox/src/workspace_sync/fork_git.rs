//! Making the git directories a fork restored from its source Task inert.
//!
//! The source's agent wrote them, and the fork's own agent runs plain `git`
//! there, which [`crate::git_command`] does not cover. So nothing that can
//! name a program is carried over: config is cut to [`is_inert`] keys rather
//! than cleared of known-bad ones, and hooks and stopped rebases are removed.

use std::io::{self, Write as _};
use std::path::Path;

use sandbox_proto::GetWorkspaceSyncUrlsResponse;
use tracing::{error, info};

use super::notices::publish_workspace_event;
use super::sync::clear_dir_contents;
use crate::git_command;
use crate::state::SandboxState;

/// Whether `urls` read another Task's archive: the backend points a fork with
/// no archive of its own at its source's, while the upload always names its
/// own.
pub(super) fn names_fork_source(urls: &GetWorkspaceSyncUrlsResponse) -> bool {
    // The query holds each URL's own signature.
    let object = |url: &str| url.split('?').next().map(str::to_string);
    object(&urls.get_url) != object(&urls.put_url)
}

/// Run [`neutralise_source_git`] over `dir`, where the fork source's archive was
/// just extracted. Empties `dir` and returns `false` when it fails, so nothing
/// runs on what the source left.
pub(super) async fn neutralise_restored_source(state: &SandboxState, dir: &Path) -> bool {
    let root = dir.to_path_buf();
    let neutralised = tokio::task::spawn_blocking(move || neutralise_source_git(&root))
        .await
        .map_err(io::Error::other)
        .flatten();
    let Err(error) = neutralised else {
        return true;
    };
    error!(task_id = %state.config.task_id, %error, "Could not neutralise the fork source's git config; dropping the restored tree");
    clear_dir_contents(dir).await;
    publish_workspace_event(
        state,
        "workspace_source_dropped",
        "The fork source's workspace could not be made safe to run git in, so none of it was kept.",
    );
    false
}

/// Neutralise every git directory under `dir`. Blocks on `std::fs`
/// and `git`.
///
/// An error leaves some of them as the source wrote them, so the caller must
/// drop the restored tree.
pub(super) fn neutralise_source_git(dir: &Path) -> io::Result<()> {
    let root = dir.canonicalize()?;
    let mut neutralised = 0_usize;
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        if is_git_dir(&dir) {
            for name in ["config", "config.worktree"] {
                rewrite_config(&root, &dir, name)?;
            }
            // `--continue` runs a stopped rebase's `exec` lines, and either
            // one's merge strategy as a program.
            for name in ["hooks", "rebase-merge", "sequencer"] {
                remove(&dir.join(name))?;
            }
            neutralised += 1;
        }
        // Into a git directory too: a submodule's is in `.git/modules`, and a
        // `.git` file can name any directory as one.
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    info!(
        neutralised,
        "Dropped the fork source's git hooks and executable config"
    );
    Ok(())
}

/// Whether git would accept `dir` as a git directory, a linked worktree's, or
/// the common directory of one. Found by content, since only a primary
/// checkout's is named `.git`.
fn is_git_dir(dir: &Path) -> bool {
    let has = |name: &str| dir.join(name).symlink_metadata().is_ok();
    (has("objects") && has("refs")) || (has("HEAD") && has("commondir"))
}

fn remove(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Replace `git_dir/name` with its [`is_inert`] entries.
fn rewrite_config(root: &Path, git_dir: &Path, name: &str) -> io::Result<()> {
    let path = git_dir.join(name);
    let Ok(meta) = path.symlink_metadata() else {
        return Ok(());
    };
    // Git writes a plain file. A link would have the rewrite land on its
    // target, and reading a FIFO never returns.
    if !meta.is_file() {
        return remove(&path);
    }
    let listed = git_command::plain()
        .current_dir("/")
        .args(["config", "--no-includes", "-z", "--list", "--file"])
        .arg(&path)
        .output()?;
    if !listed.status.success() {
        return Err(io::Error::other(format!(
            "{} is not readable git config",
            path.display()
        )));
    }

    let mut kept = String::new();
    for entry in listed.stdout.split(|byte| *byte == 0) {
        let Ok(entry) = std::str::from_utf8(entry) else {
            continue;
        };
        let (key, value) = match entry.split_once('\n') {
            Some((key, value)) => (key, Some(value)),
            None => (entry, None),
        };
        let Some(key) = ConfigKey::parse(key) else {
            continue;
        };
        let inert = if key.is("core", "worktree") {
            value.is_some_and(|value| is_within(root, &git_dir.join(value)))
        } else {
            is_inert(&key)
        };
        if inert {
            key.write(value, &mut kept);
        }
    }

    std::fs::remove_file(&path)?;
    std::fs::File::create_new(&path)?.write_all(kept.as_bytes())
}

/// Whether `path` is an existing directory under `root` once links resolve. A
/// submodule's `core.worktree` points at its checkout; one pointing out of the
/// workspace would have `git reset` write there.
fn is_within(root: &Path, path: &Path) -> bool {
    path.canonicalize()
        .is_ok_and(|resolved| resolved.starts_with(root))
}

/// `section[.subsection].variable`, as `git config --list` prints it.
struct ConfigKey<'a> {
    section: &'a str,
    subsection: Option<&'a str>,
    variable: &'a str,
}

impl<'a> ConfigKey<'a> {
    fn parse(key: &'a str) -> Option<Self> {
        let (section, rest) = key.split_once('.')?;
        let (subsection, variable) = match rest.rsplit_once('.') {
            Some((subsection, variable)) => (Some(subsection), variable),
            None => (None, rest),
        };
        Some(Self {
            section,
            subsection,
            variable,
        })
    }

    fn is(&self, section: &str, variable: &str) -> bool {
        self.section == section && self.variable == variable
    }

    /// Append this entry in git's config syntax. A `None` value is a bare key,
    /// which git reads as true.
    fn write(&self, value: Option<&str>, out: &mut String) {
        out.push('[');
        out.push_str(self.section);
        if let Some(subsection) = self.subsection {
            out.push_str(" \"");
            out.push_str(&subsection.replace('\\', "\\\\").replace('"', "\\\""));
            out.push('"');
        }
        out.push_str("]\n\t");
        out.push_str(self.variable);
        if let Some(value) = value {
            out.push_str(" = \"");
            out.push_str(
                &value
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n"),
            );
            out.push('"');
        }
        out.push('\n');
    }
}

/// Whether `key` only describes the repository. A key left out is lost to the
/// fork, so this holds what `git clone`, `git branch` and `git submodule` write.
fn is_inert(key: &ConfigKey<'_>) -> bool {
    match key.section {
        "extensions" => true,
        "core" => matches!(
            key.variable,
            "repositoryformatversion"
                | "filemode"
                | "bare"
                | "logallrefupdates"
                | "ignorecase"
                | "precomposeunicode"
                | "symlinks"
                | "autocrlf"
                | "eol"
                | "sparsecheckout"
                | "sparsecheckoutcone"
        ),
        "remote" => matches!(
            key.variable,
            "url"
                | "pushurl"
                | "fetch"
                | "promisor"
                | "partialclonefilter"
                | "tagopt"
                | "skipfetchall"
                | "gh-resolved"
        ),
        "branch" => matches!(
            key.variable,
            "remote" | "merge" | "pushremote" | "rebase" | "description"
        ),
        // Not `update`, whose `!command` form is run.
        "submodule" => matches!(key.variable, "url" | "active" | "branch"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn init(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
    }

    #[test]
    fn a_fork_keeps_the_source_s_remotes_and_branches_but_nothing_that_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init(&repo);
        for (key, value) in [
            ("remote.origin.url", "https://example.com/\"a\\b\".git"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.uploadpack", "planted"),
            ("branch.feat/a.b.merge", "refs/heads/feat/a.b"),
            ("core.fsmonitor", "planted"),
            ("core.hooksPath", "planted"),
            ("core.worktree", "/"),
            ("filter.x.clean", "planted"),
            ("alias.st", "!planted"),
            ("include.path", "/tmp/planted"),
            ("submodule.s.update", "!planted"),
            ("user.email", "source@example.com"),
        ] {
            git(&repo, &["config", key, value]);
        }
        std::fs::write(repo.join(".git/hooks/pre-commit"), "planted").unwrap();

        neutralise_source_git(tmp.path()).unwrap();

        assert!(!repo.join(".git/hooks").exists());
        let config = std::fs::read_to_string(repo.join(".git/config")).unwrap();
        assert!(!config.contains("planted"), "{config}");
        let listed = git(&repo, &["config", "--local", "--list"]);
        let mut listed: Vec<&str> = listed.lines().collect();
        listed.sort_unstable();
        assert_eq!(
            listed,
            [
                "branch.feat/a.b.merge=refs/heads/feat/a.b",
                "core.bare=false",
                "core.filemode=true",
                "core.logallrefupdates=true",
                "core.repositoryformatversion=0",
                "remote.origin.promisor=true",
                "remote.origin.url=https://example.com/\"a\\b\".git",
            ]
        );
    }

    /// `--continue` runs a todo's `exec` lines, and a strategy `x/y` as the
    /// program `git-merge-x/y` in the checkout.
    #[test]
    fn a_stopped_rebase_or_cherry_pick_does_not_carry_its_commands_over() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init(&repo);
        let git_dir = repo.join(".git");
        std::fs::create_dir(git_dir.join("rebase-merge")).unwrap();
        std::fs::write(
            git_dir.join("rebase-merge/git-rebase-todo"),
            "exec planted\n",
        )
        .unwrap();
        std::fs::create_dir(git_dir.join("sequencer")).unwrap();
        std::fs::write(
            git_dir.join("sequencer/opts"),
            "[options]\n\tstrategy = x/y\n",
        )
        .unwrap();

        neutralise_source_git(tmp.path()).unwrap();

        assert!(!git_dir.join("rebase-merge").exists());
        assert!(!git_dir.join("sequencer").exists());
    }

    /// A submodule's git directory, a linked worktree's and one a `.git` file
    /// names are not called `.git`.
    #[test]
    fn a_git_directory_under_any_name_is_neutralised() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init(&repo);
        let module = repo.join(".git/modules/sub");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        init(&tmp.path().join("other"));
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::rename(tmp.path().join("other/.git"), &module).unwrap();
        git(&module, &["config", "core.worktree", "../../../sub"]);
        git(&module, &["config", "core.fsmonitor", "planted"]);
        let worktree = repo.join(".git/worktrees/w");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("HEAD"), "ref: refs/heads/w\n").unwrap();
        std::fs::write(worktree.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            worktree.join("config.worktree"),
            "[core]\n\tfsmonitor = planted\n",
        )
        .unwrap();

        neutralise_source_git(tmp.path()).unwrap();

        let config = std::fs::read_to_string(module.join("config")).unwrap();
        assert!(!config.contains("planted"), "{config}");
        assert!(config.contains("../../../sub"), "{config}");
        assert_eq!(
            std::fs::read_to_string(worktree.join("config.worktree")).unwrap(),
            ""
        );
    }

    #[test]
    fn a_linked_config_is_dropped_and_its_target_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        init(&workspace.join("repo"));
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "[core]\n\tfsmonitor = planted\n").unwrap();
        let config = workspace.join("repo/.git/config");
        std::fs::remove_file(&config).unwrap();
        std::os::unix::fs::symlink(&outside, &config).unwrap();

        neutralise_source_git(&workspace).unwrap();

        assert!(config.symlink_metadata().is_err());
        assert!(
            std::fs::read_to_string(&outside)
                .unwrap()
                .contains("planted")
        );
    }
}
