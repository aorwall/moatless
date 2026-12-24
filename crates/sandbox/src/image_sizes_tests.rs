use super::*;

fn png_of(width: u32, height: u32, extra: &[u8]) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend(extra);
    bytes
}

/// A TIFF block whose only entry is the orientation.
fn tiff(orientation: u8) -> Vec<u8> {
    let mut bytes = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    bytes.extend([orientation, 0, 0, 0]);
    bytes
}

fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xff, marker];
    bytes.extend(u16::try_from(body.len() + 2).unwrap().to_be_bytes());
    bytes.extend(body);
    bytes
}

fn jpeg_of(segments: &[Vec<u8>]) -> Vec<u8> {
    [vec![0xff, 0xd8], segments.concat()].concat()
}

fn size(width: u32, height: u32) -> ImageSize {
    ImageSize { width, height }
}

#[test]
fn a_key_is_the_decoded_path_the_client_looks_up() {
    for (destination, key) in [
        ("shots/a.png", Some("shots/a.png")),
        ("./shots/a.png", Some("./shots/a.png")),
        ("shots/my%20shot.png?raw=1#top", Some("shots/my shot.png")),
        ("/work/%C3%A5.png", Some("/work/å.png")),
        ("file:///work/a%20b.png", Some("/work/a b.png")),
        ("FILE://localhost/work/a.png", Some("/work/a.png")),
        ("https://example.com/a.png", None),
        ("data:image/png;base64,AAAA", None),
        ("//example.com/a.png", None),
        ("file://host/a.png", None),
        ("~/a.png", None),
        ("#top", None),
        ("100%.png", None),
        ("%FF.png", None),
    ] {
        assert_eq!(size_key(destination).as_deref(), key, "{destination}");
    }
}

#[test]
fn each_format_gives_its_size_from_its_header() {
    assert_eq!(header_size(&png_of(640, 360, &[])), Some(size(640, 360)));
    assert_eq!(header_size(b"GIF89a\x40\x01\xf0\0"), Some(size(320, 240)));
    let webp = |chunk: &[u8]| [b"RIFF\0\0\0\0WEBP", chunk].concat();
    assert_eq!(
        header_size(&webp(b"VP8X\0\0\0\0\0\0\0\0\x7f\x02\0\xdf\x01\0")),
        Some(size(640, 480))
    );
    assert_eq!(
        header_size(&webp(b"VP8 \0\0\0\0\0\0\0\x9d\x01\x2a\x80\x02\xe0\x01")),
        Some(size(640, 480))
    );
    assert_eq!(
        header_size(&webp(b"VP8L\0\0\0\0\x2f\x7f\xc2\x77\0")),
        Some(size(640, 480))
    );
    let frame = segment(0xc0, &[8, 0x01, 0xe0, 0x02, 0x80, 3]);
    assert_eq!(header_size(&jpeg_of(&[frame])), Some(size(640, 480)));

    assert_eq!(header_size(&png_of(0, 360, &[])), None);
    assert_eq!(header_size(b"<svg width='1'/>"), None);
    assert_eq!(header_size(b""), None);
}

#[test]
fn a_quarter_turn_swaps_the_sides() {
    let exif = |orientation| segment(0xe1, &[b"Exif\0\0".to_vec(), tiff(orientation)].concat());
    let frame = segment(0xc0, &[8, 0x01, 0xe0, 0x02, 0x80, 3]);
    assert_eq!(
        header_size(&jpeg_of(&[exif(6), frame.clone()])),
        Some(size(480, 640))
    );
    assert_eq!(
        header_size(&jpeg_of(&[frame.clone(), exif(6)])),
        Some(size(480, 640))
    );
    assert_eq!(
        header_size(&jpeg_of(&[exif(3), frame])),
        Some(size(640, 480))
    );

    let block = tiff(8);
    let mut chunk = u32::try_from(block.len()).unwrap().to_be_bytes().to_vec();
    chunk.extend(b"eXIf");
    chunk.extend(block);
    assert_eq!(header_size(&png_of(640, 360, &chunk)), Some(size(360, 640)));
}

#[test]
fn a_reply_names_the_workspace_images_it_embeds_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("work");
    std::fs::create_dir_all(workspace.join("shots")).unwrap();
    std::fs::write(workspace.join("shots/a b.png"), png_of(640, 360, &[])).unwrap();
    std::fs::write(workspace.join("broken.png"), "not an image").unwrap();
    std::fs::write(dir.path().join("secret.png"), png_of(1, 1, &[])).unwrap();
    std::os::unix::fs::symlink(dir.path().join("secret.png"), workspace.join("link.png")).unwrap();

    let absolute = workspace.join("shots/a b.png");
    let markdown = format!(
        "![one](shots/a%20b.png) ![two](<{}>)\n\n`![code](shots/a%20b.png)`\n\
         ![gone](gone.png) ![broken](broken.png) ![out](../secret.png) ![link](link.png)",
        absolute.display()
    );
    let sizes = embedded_image_sizes(&markdown, &workspace);
    let keys: Vec<&str> = sizes.keys().map(String::as_str).collect();
    let mut expected = ["shots/a b.png", absolute.to_str().unwrap()];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    assert!(sizes.values().all(|s| *s == size(640, 360)));
}

#[test]
fn a_reply_with_many_images_has_the_first_ones_measured() {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let mut markdown = String::new();
    for i in 0..MAX_IMAGES + 5 {
        std::fs::write(dir.path().join(format!("{i:02}.png")), png_of(2, 1, &[])).unwrap();
        write!(markdown, "![]({i:02}.png) ").unwrap();
    }
    let sizes = embedded_image_sizes(&markdown, dir.path());
    assert_eq!(sizes.len(), MAX_IMAGES);
    assert!(!sizes.contains_key("32.png"));
}
