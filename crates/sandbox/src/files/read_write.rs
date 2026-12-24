//! File read and write operations within the sandbox workspace.

use std::io::{ErrorKind, Read, Seek, Write};
use std::path::Path;
use std::sync::Mutex;

use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::fs;

use super::git;
use super::{FileError, validate_path};

/// Result of reading a file (may be text or base64-encoded binary).
#[derive(Debug)]
pub struct ReadResult {
    pub content: String,
    pub is_binary: bool,
    pub media_type: Option<String>,
}

/// Result of reading a file with optional git change info.
#[derive(Debug, Default)]
pub struct ReadFileResult {
    pub content: String,
    pub old_content: Option<String>,
    pub additions: Option<i32>,
    pub deletions: Option<i32>,
    pub is_modified: Option<bool>,
    pub is_binary: bool,
    pub media_type: Option<String>,
}

/// Detect media type from file extension.
fn media_type_from_extension(path: &str) -> Option<String> {
    let ext = path.rsplit('.').next()?.to_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    };
    Some(mime.to_string())
}

/// Read a file from the workspace, falling back to base64 for binary files.
pub async fn read_file(workspace_dir: &str, path: &str) -> Result<ReadResult, FileError> {
    let full_path = validate_path(workspace_dir, path)?;

    if !full_path.exists() {
        return Err(FileError::NotFound(path.to_string()));
    }

    if full_path.is_dir() {
        return Err(FileError::IsDirectory(path.to_string()));
    }

    match fs::read_to_string(&full_path).await {
        Ok(content) => Ok(ReadResult {
            content,
            is_binary: false,
            media_type: None,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            // Not valid UTF-8 — treat as binary
            let bytes = fs::read(&full_path).await?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(ReadResult {
                content: encoded,
                is_binary: true,
                media_type: media_type_from_extension(path),
            })
        }
        Err(e) => Err(FileError::Io(e)),
    }
}

/// What one workspace path is, as [`stat`] finds it.
#[derive(Debug, PartialEq, Eq)]
pub enum PathStat {
    /// Missing, outside the workspace, or unreadable.
    Missing,
    File {
        size: u64,
        media_type: Option<String>,
    },
    Directory,
    Other,
}

/// What each workspace-relative path is, in the order given.
pub async fn stat(workspace_dir: &str, paths: &[String]) -> Vec<PathStat> {
    let mut stats = Vec::with_capacity(paths.len());
    for path in paths {
        let Ok(full_path) = validate_path(workspace_dir, path) else {
            stats.push(PathStat::Missing);
            continue;
        };
        stats.push(match fs::metadata(&full_path).await {
            Ok(metadata) if metadata.is_file() => PathStat::File {
                size: metadata.len(),
                media_type: media_type_from_extension(path),
            },
            Ok(metadata) if metadata.is_dir() => PathStat::Directory,
            Ok(_) => PathStat::Other,
            Err(_) => PathStat::Missing,
        });
    }
    stats
}

/// Write content to a file in the workspace.
///
/// Creates parent directories if they don't exist.
pub async fn write_file(workspace_dir: &str, path: &str, content: &str) -> Result<(), FileError> {
    let full_path = validate_path(workspace_dir, path)?;

    if let Some(parent) = full_path.parent()
        && !parent.exists()
    {
        fs::create_dir_all(parent).await?;
    }

    fs::write(&full_path, content).await?;
    Ok(())
}

/// The largest file a checked write compares; anything past it counts as
/// changed. Above the 1 MiB the editor opens, since a file grows while edited.
const COMPARE_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Held across one checked write, so two saves made from the same text cannot
/// both replace it.
static CHECKED_WRITE: Mutex<()> = Mutex::new(());

/// Names a file's text as the client's `fileContentRevision` does. The length
/// is JavaScript's `string.length`, so it counts UTF-16 units.
fn content_revision(text: &str) -> String {
    let digest = hex::encode(Sha256::digest(text.as_bytes()));
    format!("{}:{digest}", text.encode_utf16().count())
}

/// Write `content` to a file whose text is one of `if_revisions` or `content`
/// itself; `false` when it holds anything else or is gone, and is left alone.
pub async fn write_file_if_unchanged(
    workspace_dir: &str,
    path: &str,
    content: String,
    if_revisions: Vec<String>,
) -> Result<bool, FileError> {
    let full_path = validate_path(workspace_dir, path)?;
    if full_path.is_dir() {
        return Err(FileError::IsDirectory(path.to_string()));
    }
    tokio::task::spawn_blocking(move || {
        replace_if_unchanged(&full_path, &content, &if_revisions, || ())
    })
    .await
    .map_err(std::io::Error::other)?
    .map_err(FileError::Io)
}

/// The check and the write of [`write_file_if_unchanged`], through one handle:
/// a file renamed into place at any point keeps its text. An in-place write
/// between the read and `set_len` is overwritten; only a lock the agent also
/// takes would close that gap. `before_write` runs in it, for tests.
fn replace_if_unchanged(
    path: &Path,
    content: &str,
    if_revisions: &[String],
    before_write: impl FnOnce(),
) -> std::io::Result<bool> {
    let _writing = CHECKED_WRITE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Before the open, which would block on a FIFO.
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };

    let mut disk = Vec::new();
    Read::by_ref(&mut file)
        .take(COMPARE_MAX_BYTES + 1)
        .read_to_end(&mut disk)?;
    if disk.len() as u64 > COMPARE_MAX_BYTES {
        return Ok(false);
    }
    // The client was given no text for a file that is not UTF-8.
    let Ok(disk) = String::from_utf8(disk) else {
        return Ok(false);
    };
    if disk != content && !if_revisions.contains(&content_revision(&disk)) {
        return Ok(false);
    }

    before_write();
    if disk != content {
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(content.as_bytes())?;
    }
    still_names(path, &file)
}

/// Whether `path` still names the file `handle` has open.
#[cfg(unix)]
fn still_names(path: &Path, handle: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let open = handle.metadata()?;
    match std::fs::metadata(path) {
        Ok(named) => Ok(named.dev() == open.dev() && named.ino() == open.ino()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn still_names(_path: &Path, _handle: &std::fs::File) -> std::io::Result<bool> {
    Ok(true)
}

/// Read a file and include its git change information.
///
/// If git is unavailable or the file has no changes, the change fields are
/// `None` / zero. Binary files skip git change detection.
pub async fn read_file_with_changes(
    workspace_dir: &str,
    path: &str,
) -> Result<ReadFileResult, FileError> {
    let result = read_file(workspace_dir, path).await?;

    if result.is_binary {
        return Ok(ReadFileResult {
            content: result.content,
            is_binary: true,
            media_type: result.media_type,
            ..Default::default()
        });
    }

    let change_info = git::get_file_change_info(workspace_dir, path).await;

    if change_info.is_modified {
        Ok(ReadFileResult {
            content: result.content,
            old_content: change_info.old_content,
            additions: Some(change_info.additions),
            deletions: Some(change_info.deletions),
            is_modified: Some(true),
            is_binary: false,
            media_type: None,
        })
    } else {
        Ok(ReadFileResult {
            content: result.content,
            old_content: None,
            additions: None,
            deletions: None,
            is_modified: None,
            is_binary: false,
            media_type: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A path that escapes the workspace is answered like a missing one, so
    /// the answer says nothing about what lies outside it.
    #[tokio::test]
    async fn stat_answers_every_path_in_order() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("logo.png"), [1, 2, 3]).unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();

        let stats = stat(
            tmp.path().to_str().unwrap(),
            &[
                "src".into(),
                "logo.png".into(),
                "gone.txt".into(),
                "../etc/passwd".into(),
            ],
        )
        .await;
        assert_eq!(
            stats,
            vec![
                PathStat::Directory,
                PathStat::File {
                    size: 3,
                    media_type: Some("image/png".into())
                },
                PathStat::Missing,
                PathStat::Missing,
            ]
        );
    }

    #[tokio::test]
    async fn read_existing_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), "world").unwrap();

        let result = read_file(tmp.path().to_str().unwrap(), "hello.txt")
            .await
            .unwrap();
        assert_eq!(result.content, "world");
        assert!(!result.is_binary);
        assert!(result.media_type.is_none());
    }

    #[tokio::test]
    async fn read_nonexistent_file() {
        let tmp = TempDir::new().unwrap();
        let result = read_file(tmp.path().to_str().unwrap(), "nope.txt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn read_directory_returns_is_directory() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();
        let result = read_file(tmp.path().to_str().unwrap(), "subdir").await;
        assert!(matches!(result, Err(FileError::IsDirectory(_))));
    }

    #[tokio::test]
    async fn read_binary_file_returns_base64() {
        let tmp = TempDir::new().unwrap();
        // Write invalid UTF-8 bytes with PNG-like extension
        let bytes: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0xFF, 0xFE];
        std::fs::write(tmp.path().join("image.png"), &bytes).unwrap();

        let result = read_file(tmp.path().to_str().unwrap(), "image.png")
            .await
            .unwrap();
        assert!(result.is_binary);
        assert_eq!(result.media_type.as_deref(), Some("image/png"));

        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&result.content)
            .unwrap();
        assert_eq!(decoded, bytes);
    }

    #[tokio::test]
    async fn write_new_file() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path().to_str().unwrap(), "out.txt", "hello")
            .await
            .unwrap();

        let content = std::fs::read_to_string(tmp.path().join("out.txt")).unwrap();
        assert_eq!(content, "hello");
    }

    #[tokio::test]
    async fn write_creates_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path().to_str().unwrap(), "a/b/c.txt", "nested")
            .await
            .unwrap();

        let content = std::fs::read_to_string(tmp.path().join("a/b/c.txt")).unwrap();
        assert_eq!(content, "nested");
    }

    #[tokio::test]
    async fn write_rejects_path_traversal() {
        let tmp = TempDir::new().unwrap();
        let result = write_file(tmp.path().to_str().unwrap(), "../escape.txt", "bad").await;
        assert!(result.is_err());
    }

    /// The value is the client's own `fileContentRevision("🎉 é\n")`.
    #[test]
    fn content_revision_matches_the_client() {
        assert_eq!(
            content_revision("🎉 é\n"),
            "5:744621366144794218aa5ad419875f6b0b9dd8e8fbcdb0e1ef27d91d53e70f44"
        );
    }

    /// Saves `content` over `disk` as a client that was shown `shown`, and
    /// answers whether it was written and what the file holds after.
    async fn save(disk: Option<&[u8]>, shown: &str, content: &str) -> (bool, Option<Vec<u8>>) {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("a.txt");
        if let Some(disk) = disk {
            std::fs::write(&file, disk).unwrap();
        }
        let written = write_file_if_unchanged(
            tmp.path().to_str().unwrap(),
            "a.txt",
            content.to_string(),
            vec![content_revision(shown)],
        )
        .await
        .unwrap();
        (written, std::fs::read(&file).ok())
    }

    /// Each text is read back through `read_file`, so the check compares what
    /// the client was given.
    #[tokio::test]
    async fn a_checked_write_replaces_the_text_the_client_was_given() {
        for disk in [
            "",
            "one\n",
            "a\r\nb\n",
            "\u{feff}bom\n",
            "🎉 é\n",
            "nul\0\n",
        ] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().to_str().unwrap();
            std::fs::write(tmp.path().join("a.txt"), disk).unwrap();
            let given = read_file(root, "a.txt").await.unwrap().content;
            assert_eq!(
                save(Some(disk.as_bytes()), &given, "mine 🎉").await,
                (true, Some("mine 🎉".into())),
                "{disk:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_checked_write_leaves_any_other_text_alone() {
        let large = vec![b'a'; usize::try_from(COMPARE_MAX_BYTES).unwrap() + 1];
        let large_text = String::from_utf8(large.clone()).unwrap();
        for (disk, shown) in [
            (Some(b"agent".as_slice()), "one"),
            (Some(b"a\r\n".as_slice()), "a\n"),
            (Some([0xFF, 0xFE].as_slice()), "one"),
            (Some(large.as_slice()), large_text.as_str()),
            (None, ""),
        ] {
            assert_eq!(
                save(disk, shown, "mine").await,
                (false, disk.map(<[u8]>::to_vec))
            );
        }
    }

    /// A save whose answer got lost is sent again.
    #[tokio::test]
    async fn a_checked_write_accepts_its_own_text() {
        assert_eq!(
            save(Some(b"mine"), "one", "mine").await,
            (true, Some(b"mine".to_vec()))
        );
    }

    #[tokio::test]
    async fn a_checked_write_with_no_revisions_still_checks() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "agent").unwrap();
        let root = tmp.path().to_str().unwrap();
        let written = write_file_if_unchanged(root, "a.txt", "mine".into(), vec![])
            .await
            .unwrap();
        assert!(!written);
    }

    #[test]
    fn a_file_renamed_into_place_during_a_checked_write_survives() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let written = replace_if_unchanged(&file, "mine", &[content_revision("one")], || {
            let staged = tmp.path().join("staged");
            std::fs::write(&staged, "agent").unwrap();
            std::fs::rename(&staged, &file).unwrap();
        })
        .unwrap();
        assert!(!written);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "agent");
    }

    #[tokio::test]
    async fn read_file_with_changes_no_git() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("file.txt"), "content").unwrap();

        let result = read_file_with_changes(tmp.path().to_str().unwrap(), "file.txt")
            .await
            .unwrap();
        assert_eq!(result.content, "content");
        assert!(!result.is_binary);
        assert!(result.old_content.is_none());
        assert!(result.is_modified.is_none());
    }
}
