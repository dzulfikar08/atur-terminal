#![allow(clippy::unwrap_used)]

use std::collections::HashSet;
use std::time::Duration;

use image::ImageEncoder as _;

use super::*;

/// A PNG screenshot stand-in: a gradient of `width`×`height`.
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        let byte = |v: u32| u8::try_from(v % 256).unwrap();
        image::Rgb([byte(x), byte(y), byte(x + y)])
    });
    let mut bytes = Vec::new();
    DynamicImage::ImageRgb8(image)
        .write_to(&mut io::Cursor::new(&mut bytes), image::ImageFormat::Png)
        .unwrap();
    bytes
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn an_image_is_stored_as_webp_with_a_thumbnail() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::in_folder(dir.path().join("blobs"));
    let data = png(1280, 800);
    let encoded = encode(&data).unwrap();
    let stored = store.put(&encoded).unwrap();
    assert_eq!(stored.hash, hash(&data));
    assert_eq!((stored.width, stored.height), (1280, 800));
    assert!(stored.size > 0 && stored.size < data.len() as u64);
    assert!(stored.thumbnail_size < stored.size);
    assert_eq!(
        files(&dir.path().join("blobs")),
        vec![
            format!("{}.thumb.webp", stored.hash),
            format!("{}.webp", stored.hash)
        ]
    );
    let (thumbnail, total) = store.read(&stored.hash, true, 0, usize::MAX).unwrap();
    assert_eq!(total, stored.thumbnail_size);
    assert_eq!(webp_dimensions(&thumbnail), Some((480, 300)));
    let decoded = image::load_from_memory(&thumbnail).unwrap();
    assert_eq!(decoded.dimensions(), (480, 300));
    assert_eq!(store.get(&stored.hash).unwrap(), Some(stored));
}

#[test]
fn the_same_image_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::in_folder(dir.path().to_path_buf());
    let data = png(64, 64);
    let first = store.put(&encode(&data).unwrap()).unwrap();
    let second = store.put(&encode(&data).unwrap()).unwrap();
    assert_eq!(first, second);
    assert_eq!(files(dir.path()).len(), 2);
    // Small images keep their size in the thumbnail.
    assert_eq!((first.width, first.height), (64, 64));
}

#[test]
fn reads_come_in_pieces() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::in_folder(dir.path().to_path_buf());
    let stored = store.put(&encode(&png(300, 200)).unwrap()).unwrap();
    let mut whole = Vec::new();
    loop {
        let (piece, total) = store
            .read(&stored.hash, false, whole.len() as u64, 100)
            .unwrap();
        assert_eq!(total, stored.size);
        if piece.is_empty() {
            break;
        }
        assert!(piece.len() <= 100);
        whole.extend(piece);
    }
    assert_eq!(whole.len() as u64, stored.size);
    assert_eq!(
        image::load_from_memory(&whole).unwrap().dimensions(),
        (300, 200)
    );
}

#[test]
fn what_is_not_an_image_is_refused() {
    assert!(matches!(encode(b"not an image"), Err(Error::Image(_))));
    assert!(matches!(encode(&[]), Err(Error::Image(_))));
    let mut truncated = png(50, 50);
    truncated.truncate(40);
    assert!(encode(&truncated).is_err());
}

#[test]
fn images_too_large_to_decode_are_refused() {
    // A valid PNG header claiming 16384×16384, past WebP's limit: refused
    // before any pixel is decoded.
    let mut huge = Vec::new();
    image::codecs::png::PngEncoder::new(&mut huge)
        .write_image(&[0; 3], 1, 1, image::ExtendedColorType::Rgb8)
        .unwrap();
    huge[16..20].copy_from_slice(&16_384u32.to_be_bytes());
    huge[20..24].copy_from_slice(&16_384u32.to_be_bytes());
    assert!(matches!(encode(&huge), Err(Error::Image(_))));
    // 10000×10000 RGBA would take 400 MB decoded.
    huge[16..20].copy_from_slice(&10_000u32.to_be_bytes());
    huge[20..24].copy_from_slice(&10_000u32.to_be_bytes());
    huge[25] = 6;
    assert!(matches!(encode(&huge), Err(Error::Image(_))));
}

#[test]
fn bad_hashes_find_nothing_and_touch_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::in_folder(dir.path().to_path_buf());
    for bad in ["", "../etc/passwd", &"A".repeat(64), &"0".repeat(63)] {
        assert!(!is_hash(bad));
        assert_eq!(store.get(bad).unwrap(), None);
        assert!(store.read(bad, false, 0, 10).is_err());
        store.delete(bad).unwrap();
    }
}

#[test]
fn a_sweep_deletes_only_unused_images_past_the_grace_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::in_folder(dir.path().to_path_buf());
    let kept = store.put(&encode(&png(10, 10)).unwrap()).unwrap();
    let dropped = store.put(&encode(&png(20, 20)).unwrap()).unwrap();
    fs::write(dir.path().join(format!("{}.webp.77.tmp", kept.hash)), b"x").unwrap();
    let used: HashSet<String> = [kept.hash.clone()].into();
    // What isn't a blob is neither listed nor in the sweep's way.
    fs::create_dir(dir.path().join("old")).unwrap();
    fs::write(dir.path().join(".DS_Store"), b"x").unwrap();

    assert_eq!(store.sweep(&used, Duration::from_secs(3600)).unwrap(), 0);
    assert_eq!(files(dir.path()).len(), 7);

    assert_eq!(store.sweep(&used, Duration::ZERO).unwrap(), 1);
    assert_eq!(store.get(&dropped.hash).unwrap(), None);
    assert_eq!(store.get(&kept.hash).unwrap(), Some(kept.clone()));
    assert_eq!(
        files(dir.path()),
        [
            ".DS_Store",
            &format!("{}.thumb.webp", kept.hash),
            &format!("{}.webp", kept.hash),
            "old"
        ]
    );

    store.delete(&kept.hash).unwrap();
    assert_eq!(files(dir.path()), [".DS_Store", "old"]);
}
