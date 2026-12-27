//! Telling a binary file from text.

use std::io::Read;

/// Whether `path` holds a NUL in its first 8000 bytes, which is how git tells a
/// binary file. An unreadable file does not.
pub(super) fn starts_binary(path: &std::path::Path) -> bool {
    let mut start = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(8_000).read_to_end(&mut start))
        .is_ok_and(|_| start.contains(&0))
}
