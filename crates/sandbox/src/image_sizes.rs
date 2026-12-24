//! The pixel sizes of the workspace images a reply embeds, read from their
//! headers as the reply is recorded.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Parser, Tag};
use serde::{Deserialize, Serialize};

/// Later images of one reply are left out.
const MAX_IMAGES: usize = 32;

/// Room for several 64 KiB JPEG metadata segments before the frame header.
const HEADER_BYTES: u64 = 256 * 1024;

const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

/// An image's size in pixels, as a browser shows it: EXIF rotation applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSize {
    pub width: u32,
    pub height: u32,
}

impl ImageSize {
    /// `None` for an empty image, which the T3 contract refuses.
    pub fn new(width: u32, height: u32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self { width, height })
    }
}

/// The sizes of the images `markdown` embeds from files under `workspace`, by
/// [`size_key`]. Blocks on the filesystem.
///
/// An image outside the workspace, or one whose header gives no size, is left
/// out: the client reserves no space for it.
pub fn embedded_image_sizes(markdown: &str, workspace: &Path) -> BTreeMap<String, ImageSize> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for key in embedded_keys(markdown) {
        let path = workspace.join(&key);
        let is_image = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
        if is_image && !files.iter().any(|(held, _)| *held == key) {
            files.push((key, path));
        }
        if files.len() == MAX_IMAGES {
            break;
        }
    }
    let Ok(root) = workspace.canonicalize() else {
        return BTreeMap::new();
    };
    files
        .into_iter()
        .filter_map(|(key, path)| Some((key, read_size(&path, &root)?)))
        .collect()
}

fn embedded_keys(markdown: &str) -> impl Iterator<Item = String> {
    // Most replies embed no image; only those pay for the parse.
    let parser = markdown.contains("![").then(|| Parser::new(markdown));
    parser
        .into_iter()
        .flatten()
        .filter_map(|event| match event {
            Event::Start(Tag::Image { dest_url, .. }) => size_key(&dest_url),
            _ => None,
        })
}

/// The key the T3 client looks an image's size up by: `markdownImageSizeKey`
/// in t3code's `packages/shared/src/markdownLinks.ts`. `None` for a source
/// that names no host file, and for one whose escapes do not decode, which the
/// client keys by a re-encoded form.
fn size_key(destination: &str) -> Option<String> {
    let is_file_url = destination
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"));
    let path = if is_file_url {
        let path = &destination[5..];
        path.strip_prefix("//localhost")
            .or_else(|| path.strip_prefix("//"))
            .unwrap_or(path)
    } else {
        destination
    };
    let path = path.split(['#', '?']).next()?;
    let network = path.starts_with("//");
    let relative_url = is_file_url && !path.starts_with('/');
    if path.is_empty() || network || relative_url {
        return None;
    }
    let escapes_decode = path.split('%').skip(1).all(|rest| {
        rest.as_bytes()
            .get(..2)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    });
    let key = urlencoding::decode(path)
        .ok()
        .filter(|_| escapes_decode)?
        .into_owned();
    let home = key.starts_with("~/");
    (!home && !has_scheme(&key)).then_some(key)
}

fn has_scheme(path: &str) -> bool {
    path.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    })
}

fn read_size(path: &Path, root: &Path) -> Option<ImageSize> {
    let path = path.canonicalize().ok()?;
    // A FIFO blocks its reader, so only a regular file is opened.
    if !path.starts_with(root) || !path.metadata().ok()?.is_file() {
        return None;
    }
    let mut header = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(HEADER_BYTES)
        .read_to_end(&mut header)
        .ok()?;
    header_size(&header)
}

/// Mirrors t3code's `packages/shared/src/imageDimensions.ts`, so the space a
/// client reserves is the one it settles on.
fn header_size(bytes: &[u8]) -> Option<ImageSize> {
    let (width, height) = png(bytes)
        .or_else(|| gif(bytes))
        .or_else(|| webp(bytes))
        .or_else(|| jpeg(bytes))?;
    ImageSize::new(width, height)
}

type Size = (u32, u32);

/// Integers at an offset; `None` past the end.
#[derive(Clone, Copy)]
struct Reader<'a> {
    bytes: &'a [u8],
    little_endian: bool,
}

impl<'a> Reader<'a> {
    fn big(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            little_endian: false,
        }
    }

    fn little(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            little_endian: true,
        }
    }

    fn uint(self, at: usize, len: usize) -> Option<u32> {
        let bytes = self.bytes.get(at..at.checked_add(len)?)?;
        let join = |value: u32, byte: &u8| (value << 8) | u32::from(*byte);
        Some(if self.little_endian {
            bytes.iter().rev().fold(0, join)
        } else {
            bytes.iter().fold(0, join)
        })
    }

    fn offset(self, at: usize) -> Option<usize> {
        usize::try_from(self.uint(at, 4)?).ok()
    }
}

fn png(bytes: &[u8]) -> Option<Size> {
    if !bytes.starts_with(b"\x89PNG") || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    let read = Reader::big(bytes);
    let (width, height) = (read.uint(16, 4)?, read.uint(20, 4)?);
    let mut at = 8usize;
    while let (Some(len), Some(kind)) = (read.offset(at), bytes.get(at + 4..at + 8)) {
        let data = at + 8;
        let Some(body) = data
            .checked_add(len)
            .filter(|_| kind != b"IDAT")
            .and_then(|end| bytes.get(data..end))
        else {
            break;
        };
        if kind == b"eXIf" {
            if tiff_swaps_axes(body) {
                return Some((height, width));
            }
            break;
        }
        at = data + len + 4;
    }
    Some((width, height))
}

fn gif(bytes: &[u8]) -> Option<Size> {
    if !bytes.starts_with(b"GIF8") {
        return None;
    }
    let read = Reader::little(bytes);
    Some((read.uint(6, 2)?, read.uint(8, 2)?))
}

fn webp(bytes: &[u8]) -> Option<Size> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let read = Reader::little(bytes);
    match bytes.get(12..16)? {
        b"VP8 " => Some((read.uint(26, 2)? & 0x3fff, read.uint(28, 2)? & 0x3fff)),
        b"VP8L" => {
            let packed = read.uint(21, 4)?;
            Some(((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => Some((read.uint(24, 3)? + 1, read.uint(27, 3)? + 1)),
        _ => None,
    }
}

fn jpeg(bytes: &[u8]) -> Option<Size> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let read = Reader::big(bytes);
    let mut at = 2usize;
    let mut frame = None;
    let mut turned = false;
    while bytes.get(at) == Some(&0xff) && !(turned && frame.is_some()) {
        let Some(marker) = bytes.get(at + 1).copied() else {
            break;
        };
        match marker {
            0xff => {
                at += 1;
                continue;
            }
            // TEM and the restart markers have no length field.
            0x01 | 0xd0..=0xd7 => {
                at += 2;
                continue;
            }
            0xd9 | 0xda => break,
            // The other codes of this range are tables, not frame headers.
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                frame = frame.or_else(|| read.uint(at + 7, 2).zip(read.uint(at + 5, 2)));
            }
            _ => {}
        }
        let Some(len) = read.uint(at + 2, 2).filter(|len| *len >= 2) else {
            break;
        };
        let end = at + 2 + len as usize;
        turned |= marker == 0xe1
            && bytes
                .get(at + 4..end.min(bytes.len()))
                .and_then(|segment| segment.strip_prefix(b"Exif\0\0"))
                .is_some_and(tiff_swaps_axes);
        at = end;
    }
    let (width, height) = frame?;
    Some(if turned {
        (height, width)
    } else {
        (width, height)
    })
}

/// Whether a TIFF block's orientation turns the image a quarter.
fn tiff_swaps_axes(tiff: &[u8]) -> bool {
    let read = match tiff.get(..2) {
        Some(b"II") => Reader::little(tiff),
        Some(b"MM") => Reader::big(tiff),
        _ => return false,
    };
    let orientation = || {
        let ifd = read.offset(4)?;
        let entries = read.uint(ifd, 2)? as usize;
        (0..entries)
            .map_while(|i| {
                let entry = ifd.checked_add(2 + i * 12)?;
                Some((read.uint(entry, 2)?, read.uint(entry + 8, 2)?))
            })
            .find(|(tag, _)| *tag == 0x0112)
    };
    orientation().is_some_and(|(_, value)| (5..=8).contains(&value))
}

#[cfg(test)]
#[path = "image_sizes_tests.rs"]
mod tests;
