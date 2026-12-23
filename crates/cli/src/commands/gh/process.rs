//! Spawning the real `gh`, and the exit status its failure travels on.

use super::resolve::resolve_gh;
use super::token::github_token_for_gh;
use crate::commands::CommandExit;
use crate::config::{Config, GH_SPAWNED_ENV, GhEnv};

/// What a spawned `gh` gets from this process: where to find it, and the token
/// it authenticates with.
pub(crate) struct Gh<'a> {
    env: &'a GhEnv,
    token: Option<String>,
}

impl<'a> Gh<'a> {
    /// Fetches the token, which may run `git credential fill`.
    pub(super) fn new(env: &'a GhEnv) -> Self {
        Self {
            env,
            token: github_token_for_gh(env),
        }
    }
}

pub(super) fn command_status(code: i32) -> Result<(), Box<dyn std::error::Error>> {
    if code == 0 {
        Ok(())
    } else {
        Err(Box::new(CommandExit(code)))
    }
}

/// Exec the local `gh` binary with the original args, inheriting stdio, and
/// propagate its exit code.
pub(super) fn passthrough(
    cfg: &Config,
    args: &[String],
    gh_repo: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Thread the git-credential token exactly as the typed and stack paths do,
    // so a passthrough (`pr view`, `api`, `run watch`, …) authenticates the
    // same way. See [`super::token::resolve_gh_token`] for which source wins.
    let gh = Gh::new(&cfg.gh_env);
    let status = gh_command(args, &gh, gh_repo)?
        .status()
        .map_err(|e| format!("failed to run gh: {e} (is the gh CLI installed?)"))?;
    command_status(status.code().unwrap_or(1))
}

/// The `gh` [`resolve_gh`] picks, with `args`, the token and the repository set.
pub(super) fn gh_command(
    args: &[String],
    gh: &Gh<'_>,
    gh_repo: Option<&str>,
) -> Result<std::process::Command, Box<dyn std::error::Error>> {
    let mut cmd = match resolve_gh(&gh.env.path, &gh.env.spawned)? {
        Some((program, spawned)) => {
            let mut cmd = std::process::Command::new(program);
            cmd.env(GH_SPAWNED_ENV, spawned);
            cmd
        }
        None => std::process::Command::new("gh"),
    };
    cmd.args(args);
    if let Some(token) = &gh.token {
        cmd.env("GH_TOKEN", token);
    }
    // An explicit `-R` on the command line still wins: gh reads the flag first.
    if let Some(gh_repo) = gh_repo {
        cmd.env("GH_REPO", gh_repo);
    }
    Ok(cmd)
}

pub(crate) fn gh_command_output(
    args: &[String],
    gh: &Gh<'_>,
    gh_repo: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let output = gh_command(args, gh, gh_repo)?
        .output()
        .map_err(|e| format!("failed to run gh: {e} (is the gh CLI installed?)"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(format!(
        "`gh {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into())
}

#[cfg(test)]
mod tests;
