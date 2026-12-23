//! `moat gh` with a `gh` on PATH that calls back into `moat gh`. Every shim
//! stops at [`MAX_CALLS`], so a loop fails the test rather than the machine.

#![cfg(unix)]
#![expect(clippy::expect_used, reason = "tests fail by panicking")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Output;

const MAX_CALLS: usize = 8;

struct Bins {
    root: tempfile::TempDir,
    path: Vec<PathBuf>,
}

impl Bins {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp dir");
        std::fs::write(root.path().join("calls"), "").expect("call log");
        Self {
            root,
            path: Vec::new(),
        }
    }

    /// Append a PATH directory holding the script `name`.
    fn with(mut self, name: &str, body: &str) -> Self {
        let dir = self.root.path().join(self.path.len().to_string());
        std::fs::create_dir(&dir).expect("bin dir");
        write_script(&dir.join(name), body);
        self.path.push(dir);
        self
    }

    fn with_shim(self) -> Self {
        let body = format!(
            "echo shim >> \"$CALLS\"\n\
             n=0; while read -r _; do n=$((n+1)); done < \"$CALLS\"\n\
             [ $n -ge {MAX_CALLS} ] && exit 97\n\
             \"$MOAT\" gh \"$@\""
        );
        self.with("gh", &body)
    }

    fn moat_gh(&self, args: &[&str]) -> Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_moat"))
            .arg("gh")
            .args(args)
            .env_clear()
            .env("HOME", self.root.path())
            .env("MOATLESS_API_URL", "http://127.0.0.1:1")
            .env("MOATLESS_API_KEY", "mvk_test")
            .env("MOAT", env!("CARGO_BIN_EXE_moat"))
            .env("CALLS", self.root.path().join("calls"))
            .env("PATH", std::env::join_paths(&self.path).expect("PATH"))
            .output()
            .expect("run moat")
    }

    fn shim_calls(&self) -> usize {
        std::fs::read_to_string(self.root.path().join("calls"))
            .expect("call log")
            .lines()
            .count()
    }
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn a_shim_calling_moat_gh_reaches_the_real_gh_behind_it() {
    let bins = Bins::new()
        .with_shim()
        .with("gh", "echo \"real $*\"; exit 3");
    let output = bins.moat_gh(&["run", "list"]);
    assert_eq!(stdout(&output), "real run list", "{output:?}");
    assert_eq!(output.status.code(), Some(3), "the real gh's status");
    assert_eq!(bins.shim_calls(), 1);
}

#[test]
fn a_shim_with_no_real_gh_behind_it_fails_with_the_reason() {
    let bins = Bins::new().with_shim();
    let output = bins.moat_gh(&["run", "list"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("calls back into `moat gh`"), "{output:?}");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(bins.shim_calls(), 2);
}

/// A `gh` alias, extension or git hook may run `moat gh` itself.
#[test]
fn a_real_gh_may_run_moat_gh_once() {
    let bins = Bins::new().with(
        "gh",
        "if [ \"$1\" = alias ]; then \"$MOAT\" gh run list; else echo \"real $*\"; fi",
    );
    let output = bins.moat_gh(&["alias"]);
    assert_eq!(stdout(&output), "real run list", "{output:?}");
}

/// Reaches `git credential fill` only where the GitHub proxy socket is absent,
/// so inside a sandbox this covers the shim alone.
#[test]
fn a_git_credential_helper_calling_the_shim_ends() {
    let bins = Bins::new()
        .with_shim()
        .with("gh", "echo password=real")
        .with(
            "git",
            "[ \"$1\" = credential ] && exec gh auth git-credential get\nexit 1",
        );
    let output = bins.moat_gh(&["run", "list"]);
    assert_eq!(stdout(&output), "password=real", "{output:?}");
    assert!(bins.shim_calls() < MAX_CALLS);
}
