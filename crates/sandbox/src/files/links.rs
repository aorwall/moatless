//! Symlinks a search may read through.
//!
//! Both searches walk without following links, so none is walked in a loop or
//! out of the workspace. A link to a file inside it is added back here.

use std::path::{Path, PathBuf};

use sandbox_proto::UNBROWSABLE_DIRS;

/// The regular file `link` leads to, resolved, when it lies inside the already
/// canonical `workspace` and outside [`UNBROWSABLE_DIRS`].
pub(super) fn linked_file(workspace: &Path, link: &Path) -> Option<PathBuf> {
    let target = link.canonicalize().ok()?;
    let inside = target.strip_prefix(workspace).ok()?;
    let browsable = inside
        .iter()
        .all(|segment| !UNBROWSABLE_DIRS.iter().any(|dir| segment == *dir));
    (browsable && target.is_file()).then_some(target)
}
