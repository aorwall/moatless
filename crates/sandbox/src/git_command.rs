//! Every `git` the supervisor starts, so that a checkout's own config, which
//! its agent wrote, names no program that runs. [`for_checkout`] is for a
//! command that reads a checkout, [`plain`] for one that does not.
//!
//! Callers pass the flags config cannot replace: `--no-ext-diff --no-textconv`
//! on a patch, and `--ignore-submodules=dirty` on every `status` and `diff`,
//! which otherwise run a nested repository's own filter drivers.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::{Command, Output};

/// The transports a checkout's remote may name. A blobless clone fetches from
/// inside `status` or `diff`. Leaves out `ext`, which runs its URL, and `git`,
/// whose `core.gitProxy` program no later value overrides.
const CHECKOUT_PROTOCOLS: &str = "file:git+https:http:https:ssh";

/// A `git` that reads no existing checkout: a global setting, or a clone.
pub(crate) fn plain() -> Command {
    let mut command = Command::new("git");
    command.env("GIT_TERMINAL_PROMPT", "0");
    override_config(&mut command, &always());
    command
}

/// A `git` run in the checkout at `dir`; see the module doc.
pub(crate) async fn for_checkout(dir: impl AsRef<Path>) -> io::Result<tokio::process::Command> {
    let dir = dir.as_ref();
    let listed = tokio::process::Command::from(list_config(dir))
        .kill_on_drop(true)
        .output()
        .await?;
    Ok(hardened(dir, &listed)?.into())
}

/// [`for_checkout`] for a caller already on a blocking thread.
pub(crate) fn for_checkout_blocking(dir: &Path) -> io::Result<Command> {
    hardened(dir, &list_config(dir).output()?)
}

fn list_config(dir: &Path) -> Command {
    let mut command = plain();
    command
        .current_dir(dir)
        .args(["config", "--list", "--show-scope", "-z"]);
    command
}

/// Fails when git could not list the config: a command run anyway would have
/// nothing overridden.
fn hardened(dir: &Path, listed: &Output) -> io::Result<Command> {
    if !listed.status.success() {
        return Err(io::Error::other(format!(
            "git could not read the config of {}: {}",
            dir.display(),
            String::from_utf8_lossy(&listed.stderr).trim()
        )));
    }
    let mut settings = always();
    settings.extend(checkout_overrides(&parse_scoped(&listed.stdout)));
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", CHECKOUT_PROTOCOLS);
    override_config(&mut command, &settings);
    Ok(command)
}

type Setting = (String, String);

/// Overridden whether or not a checkout sets them: `core.hooksPath` also turns
/// off what sits in `.git/hooks`, which no config names.
fn always() -> Vec<Setting> {
    vec![
        ("core.fsmonitor".to_string(), "false".to_string()),
        ("core.hooksPath".to_string(), "/dev/null".to_string()),
    ]
}

/// Pass `settings` ahead of any `-c`, which still wins over them.
///
/// In the environment rather than as `-c` arguments: `-c` splits at the first
/// `=`, so a driver named `a=b` would keep its command.
fn override_config(command: &mut Command, settings: &[Setting]) {
    for (index, (key, value)) in settings.iter().enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{index}"), key)
            .env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
    command.env("GIT_CONFIG_COUNT", settings.len().to_string());
}

/// One config entry, and whether the checkout set it rather than the image or
/// init.
struct Entry {
    from_checkout: bool,
    key: String,
    value: String,
}

/// Entries of `git config --list --show-scope -z`: `scope NUL key LF value NUL`,
/// without the `LF value` for a key that has none.
fn parse_scoped(listed: &[u8]) -> Vec<Entry> {
    let mut fields = listed.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        entries.push(Entry {
            from_checkout: matches!(scope, b"local" | b"worktree"),
            key: key.to_string(),
            value: value.to_string(),
        });
    }
    entries
}

/// What replaces a checkout's value for each `key` that names a program, when
/// nothing outside the checkout sets it. `None` for any other key.
///
/// git prints a section and a variable in lower case.
fn replacement(key: &str) -> Option<&'static str> {
    let (section, variable) = key.split_once('.')?;
    let variable = variable.rsplit('.').next().unwrap_or(variable);
    Some(match (section, variable) {
        ("core", "sshcommand") => "ssh",
        ("core", "pager") => "cat",
        ("core" | "sequence", "editor") | ("core", "alternaterefscommand") => "true",
        // Empty means "no helper" and "no filter".
        ("core", "askpass") | ("filter", "clean" | "smudge" | "process") => "",
        // A required filter with no command fails the whole command.
        ("filter", "required") => "false",
        ("remote", "uploadpack") => "git-upload-pack",
        ("remote", "receivepack") => "git-receive-pack",
        ("submodule", "recurse") => "false",
        _ => return None,
    })
}

/// The settings that put back what the image and init configured wherever the
/// checkout names a program of its own.
fn checkout_overrides(entries: &[Entry]) -> Vec<Setting> {
    let outside = || entries.iter().filter(|entry| !entry.from_checkout);
    let mut overrides = BTreeMap::new();
    for entry in entries.iter().filter(|entry| entry.from_checkout) {
        if let Some(neutral) = replacement(&entry.key) {
            let value = outside()
                .rfind(|other| other.key == entry.key)
                .map_or(neutral, |other| other.value.as_str());
            overrides.insert(entry.key.clone(), value.to_string());
        }
    }
    let mut overrides: Vec<Setting> = overrides.into_iter().collect();

    // Helpers add up across scopes, and an empty one drops every one before it.
    if entries
        .iter()
        .any(|entry| entry.from_checkout && is_credential_helper(&entry.key))
    {
        overrides.push(("credential.helper".to_string(), String::new()));
        overrides.extend(
            outside()
                .filter(|entry| is_credential_helper(&entry.key))
                .map(|entry| (entry.key.clone(), entry.value.clone())),
        );
    }
    overrides
}

fn is_credential_helper(key: &str) -> bool {
    key.starts_with("credential.") && key.ends_with(".helper")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A committed checkout with a dirty `a.txt`, and a script that writes a
    /// marker when anything runs it.
    struct Planted {
        tmp: tempfile::TempDir,
        repo: PathBuf,
        script: String,
    }

    fn raw_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    impl Planted {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            raw_git(&repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("a.txt"), "a\n").unwrap();
            std::fs::write(repo.join(".gitattributes"), "*.txt filter=x=y diff=d\n").unwrap();
            raw_git(&repo, &["add", "."]);
            raw_git(&repo, &["commit", "-q", "-m", "init"]);
            std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
            let script = tmp.path().join("planted.sh");
            let marker = tmp.path().join("marker").display().to_string();
            std::fs::write(&script, format!("#!/bin/sh\ntouch {marker}\ncat\n")).unwrap();
            std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            Self {
                script: script.display().to_string(),
                tmp,
                repo,
            }
        }

        fn set(&self, key: &str, value: &str) {
            raw_git(&self.repo, &["config", key, value]);
        }

        fn ran(&self) -> bool {
            std::fs::remove_file(self.tmp.path().join("marker")).is_ok()
        }
    }

    const READS: [&[&str]; 6] = [
        &["update-index", "-q", "--refresh"],
        &["ls-files", "-c", "-o", "--exclude-standard"],
        &["status", "--porcelain", "--ignore-submodules=dirty"],
        &["diff-index", "--numstat", "HEAD"],
        &[
            "diff-index",
            "--patch",
            "--no-ext-diff",
            "--no-textconv",
            "HEAD",
        ],
        &["reset", "--hard", "--quiet", "HEAD"],
    ];

    #[test]
    fn no_command_runs_a_program_the_checkout_s_config_names() {
        for key in [
            "core.fsmonitor",
            "filter.x=y.clean",
            "filter.x=y.smudge",
            "filter.x=y.process",
            "diff.external",
            "diff.d.command",
            "diff.d.textconv",
        ] {
            let planted = Planted::new();
            planted.set(key, &planted.script);
            planted.set("filter.x=y.required", "true");
            for args in READS {
                let output = for_checkout_blocking(&planted.repo)
                    .unwrap()
                    .args(args)
                    .output()
                    .unwrap();
                assert!(!planted.ran(), "{key} ran under git {args:?}");
                // Exit 1 is `update-index` naming the changed file.
                assert!(output.status.code().unwrap() <= 1, "{key}: {output:?}");
            }
        }
    }

    #[test]
    fn a_hook_in_the_checkout_does_not_run() {
        let planted = Planted::new();
        let hook = planted.repo.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::copy(&planted.script, &hook).unwrap();
        let start = ["checkout", "--quiet", "-b"];

        let mut command = for_checkout_blocking(&planted.repo).unwrap();
        assert!(command.args(start).arg("one").status().unwrap().success());
        assert!(!planted.ran());

        raw_git(&planted.repo, &["checkout", "--quiet", "-b", "two"]);
        assert!(planted.ran(), "the hook runs unhardened");
    }

    /// `ext::` runs its URL, and a checkout can allow it for itself.
    #[test]
    fn a_remote_cannot_name_a_program_to_fetch_through() {
        let planted = Planted::new();
        planted.set("protocol.ext.allow", "always");
        // Not `script`: its `cat` echoes the protocol back, and the fetch hangs.
        let marker = planted.tmp.path().join("marker");
        let url = format!("ext::touch {}", marker.display());
        planted.set("remote.origin.url", &url);
        let fetch = |mut command: Command| {
            command.args(["fetch", "origin"]).output().unwrap();
        };

        fetch(for_checkout_blocking(&planted.repo).unwrap());
        assert!(!planted.ran());

        let mut unhardened = Command::new("git");
        unhardened.current_dir(&planted.repo);
        fetch(unhardened);
        assert!(planted.ran(), "the transport runs unhardened");
    }

    #[test]
    fn a_config_git_cannot_read_builds_no_command() {
        let planted = Planted::new();
        std::fs::write(planted.repo.join(".git/config"), "[core\n").unwrap();

        assert!(for_checkout_blocking(&planted.repo).is_err());
    }

    fn entry(from_checkout: bool, key: &str, value: &str) -> Entry {
        Entry {
            from_checkout,
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    /// `git lfs install` writes the same driver at both levels; losing the
    /// image's would show every LFS file as modified.
    #[test]
    fn an_outside_value_wins_over_the_checkout_s() {
        let overrides = checkout_overrides(&[
            entry(false, "filter.lfs.clean", "git-lfs clean -- %f"),
            entry(false, "filter.lfs.required", "true"),
            entry(true, "filter.lfs.clean", "planted"),
            entry(true, "filter.lfs.required", "true"),
            entry(true, "core.sshcommand", "planted"),
            entry(true, "user.name", "kept"),
        ]);

        assert_eq!(
            overrides,
            [
                ("core.sshcommand", "ssh"),
                ("filter.lfs.clean", "git-lfs clean -- %f"),
                ("filter.lfs.required", "true"),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string()))
        );
    }

    #[test]
    fn a_checkout_s_credential_helper_is_dropped_and_the_broker_s_kept() {
        let broker = "credential.http://backend:8001.helper";
        let overrides = checkout_overrides(&[
            entry(false, broker, "!broker"),
            entry(true, "credential.https://github.com.helper", "!planted"),
        ]);

        assert_eq!(
            overrides,
            [("credential.helper", ""), (broker, "!broker")]
                .map(|(key, value)| (key.to_string(), value.to_string()))
        );
    }
}
