//! Which `gh` on PATH to spawn, so that a `gh` shim calling `moat gh` ends at
//! the real one.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Two rather than one: a real `gh` alias, extension or git hook may itself
/// run `moat gh`.
const MAX_SPAWNS_PER_GH: usize = 2;

/// The `gh` to spawn, and the [`GH_SPAWNED_ENV`](crate::config::GH_SPAWNED_ENV) value to spawn it with: the first
/// on `path` among those `spawned` names least often. Returns `None` when
/// `path` holds no `gh`, and an error once each was spawned
/// [`MAX_SPAWNS_PER_GH`] times.
pub(super) fn resolve_gh(
    path: &OsStr,
    spawned: &OsStr,
) -> Result<Option<(PathBuf, std::ffi::OsString)>, Box<dyn std::error::Error>> {
    let mut spawned: Vec<PathBuf> = std::env::split_paths(spawned)
        .filter(|entry| !entry.as_os_str().is_empty())
        .collect();
    let Some((spawns, gh, identity)) = std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(format!("gh{}", std::env::consts::EXE_SUFFIX)))
        .filter(|gh| is_executable(gh))
        .filter_map(|gh| {
            // `/bin/gh` and `/usr/bin/gh` are one `gh` where `/bin` is a link.
            let identity = gh.canonicalize().ok()?;
            let spawns = spawned.iter().filter(|entry| **entry == identity).count();
            Some((spawns, gh, identity))
        })
        .min_by_key(|(spawns, ..)| *spawns)
    else {
        return Ok(None);
    };
    if spawns >= MAX_SPAWNS_PER_GH {
        return Err(format!(
            "the `gh` on PATH ({}) calls back into `moat gh`, and PATH holds no other `gh` \
             to run. Remove that `gh` from PATH, or put the real one on PATH too",
            gh.display()
        )
        .into());
    }
    spawned.push(identity);
    Ok(Some((gh, std::env::join_paths(spawned)?)))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}
