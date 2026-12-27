//! A checkout's root instruction file, `CLAUDE.md` or `AGENTS.md`.
//!
//! The agent is handed it as the repository's standing rules: inlined into the
//! system prompt at session start, and printed by `moat repos clone` for a
//! repository cloned later.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Claude Code's instruction file first, then `AGENTS.md` for a repository
/// that commits only that name.
pub const CLAUDE_INSTRUCTION_FILENAMES: [&str; 2] = ["CLAUDE.md", "AGENTS.md"];

/// Codex's instruction file first, then `CLAUDE.md` for a repository that
/// commits only that name.
pub const CODEX_INSTRUCTION_FILENAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// The environment variable that sets how much of one instruction file is
/// inlined, from Helm `kubernetes.repoInstructionsMaxBytes`.
pub const INSTRUCTIONS_MAX_BYTES_ENV: &str = "SANDBOX_REPO_INSTRUCTIONS_MAX_BYTES";

/// How much of one instruction file is inlined when nothing sets it.
///
/// Generous enough that a normal `CLAUDE.md` lands whole; the cut only protects
/// the prompt from a runaway file, and the rest is still reachable at its path.
pub const DEFAULT_INSTRUCTIONS_MAX_BYTES: usize = 64 * 1024;

/// The largest cap a setting takes; a larger value is clamped to it, so no
/// setting turns off the bound `read_capped` puts on a repo-controlled file.
pub const MAX_INSTRUCTIONS_MAX_BYTES: usize = 1024 * 1024;

/// The inline cap `raw` sets: a positive byte count up to
/// [`MAX_INSTRUCTIONS_MAX_BYTES`], else the default.
pub fn instructions_max_bytes(raw: Option<&str>) -> usize {
    clamp_instructions_max_bytes(raw.and_then(|value| value.trim().parse().ok()))
}

/// [`instructions_max_bytes`] of a value already read as a number.
pub fn clamp_instructions_max_bytes(bytes: Option<usize>) -> usize {
    bytes
        .filter(|bytes| *bytes > 0)
        .map_or(DEFAULT_INSTRUCTIONS_MAX_BYTES, |bytes| {
            bytes.min(MAX_INSTRUCTIONS_MAX_BYTES)
        })
}

/// The first of `filenames` that exists in `dir`.
///
/// Existence follows symlinks (the `CLAUDE.md -> AGENTS.md` convention), so
/// either committed name resolves.
pub fn instruction_path(dir: &Path, filenames: [&str; 2]) -> Option<PathBuf> {
    filenames
        .into_iter()
        .map(|filename| dir.join(filename))
        .find(|path| path.exists())
}

/// Read at most `limit` bytes of `path`, and whether anything was left unread.
///
/// The text is cut back to a UTF-8 boundary.
///
/// The cap must apply *while* reading: `path` is repo-controlled and may
/// symlink to something endless (`/dev/zero`), so reading whole and trimming
/// after would let a repo dictate the reader's memory and time.
pub fn read_capped(path: &Path, limit: usize) -> std::io::Result<(String, bool)> {
    // One byte past the cap is what distinguishes "ends exactly at the cap" from
    // "there is more we are not showing".
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)?;

    let truncated = buf.len() > limit;
    buf.truncate(limit);

    let valid_up_to = match std::str::from_utf8(&buf) {
        Ok(_) => buf.len(),
        Err(error) => error.valid_up_to(),
    };
    buf.truncate(valid_up_to);

    // Lossless: the buffer is now exactly the prefix `from_utf8` accepted.
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cap cuts on a UTF-8 boundary, and a file within it is returned
    /// whole.
    #[test]
    fn read_capped_stops_at_the_limit_without_splitting_a_character() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        std::fs::write(&path, "ééé").unwrap(); // 2 bytes each

        // An odd limit lands mid-character, so the cut backs off to 2 bytes.
        let (text, truncated) = read_capped(&path, 3).unwrap();
        assert_eq!(text, "é");
        assert!(truncated);

        // Exactly at the limit is not "there is more".
        let (text, truncated) = read_capped(&path, 6).unwrap();
        assert_eq!(text, "ééé");
        assert!(!truncated);

        let (text, truncated) = read_capped(&path, 64).unwrap();
        assert_eq!(text, "ééé");
        assert!(!truncated);
    }

    /// The cap has to bound the read itself. `/dev/zero` never ends, so this
    /// only terminates if the limit is applied during I/O rather than after —
    /// the case a repo could reach by symlinking its `CLAUDE.md`.
    #[cfg(unix)]
    #[test]
    fn read_capped_terminates_on_a_non_terminating_file() {
        let (text, truncated) = read_capped(Path::new("/dev/zero"), 128).unwrap();
        assert_eq!(text.len(), 128);
        assert!(truncated);
    }

    #[test]
    fn the_first_filename_that_exists_wins() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("AGENTS.md"), "a").unwrap();
        assert_eq!(
            instruction_path(root.path(), CLAUDE_INSTRUCTION_FILENAMES),
            Some(root.path().join("AGENTS.md"))
        );
        std::fs::write(root.path().join("CLAUDE.md"), "c").unwrap();
        assert_eq!(
            instruction_path(root.path(), CLAUDE_INSTRUCTION_FILENAMES),
            Some(root.path().join("CLAUDE.md"))
        );
        assert_eq!(
            instruction_path(root.path(), CODEX_INSTRUCTION_FILENAMES),
            Some(root.path().join("AGENTS.md"))
        );
    }

    #[test]
    fn a_cap_is_clamped_and_an_unset_zero_or_unreadable_one_is_the_default() {
        assert_eq!(instructions_max_bytes(Some(" 2048 ")), 2048);
        assert_eq!(
            instructions_max_bytes(Some(&usize::MAX.to_string())),
            MAX_INSTRUCTIONS_MAX_BYTES
        );
        for raw in [None, Some(""), Some("0"), Some("-1"), Some("64k")] {
            assert_eq!(
                instructions_max_bytes(raw),
                DEFAULT_INSTRUCTIONS_MAX_BYTES,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_directory_without_one_has_no_instruction_path() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            instruction_path(root.path(), CLAUDE_INSTRUCTION_FILENAMES),
            None
        );
    }
}
