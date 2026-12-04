//! Images of agent threads, stored once each.
//!
//! An image is keyed by the SHA-256 of the bytes the agent reported, so the
//! same screenshot read twice is stored once and never encoded again. What is
//! stored is a WebP re-encoding (quality 80) and a WebP thumbnail that fits
//! [`THUMBNAIL_SIDE`]; a thread's records hold only the hash and the sizes.
//!
//! Where the bytes live is a [`Backend`]: [`FsBackend`] keeps them in a folder,
//! and an S3 backend (Cloudflare R2, `RustFS`) can be added for syncing later.
//! Which threads use an image is the caller's business; [`BlobStore::sweep`]
//! removes what the caller says nothing uses.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use image::{DynamicImage, GenericImageView, ImageReader, Limits};
use sha2::{Digest, Sha256};

/// The longest side of a thumbnail, in pixels.
pub const THUMBNAIL_SIDE: u32 = 480;
/// The most bytes of an image the store reads.
pub const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
/// The longest side decoded, WebP's own limit, so an image is never scaled
/// to fit.
const MAX_SIDE: u32 = 16_383;
/// The most memory the decoded pixels may take (64 million RGBA pixels), so a
/// tiny file can't claim a huge canvas. Encoding takes about twice that again.
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;
const QUALITY: f32 = 80.0;
const THUMBNAIL_QUALITY: f32 = 70.0;

/// A stored image, as a thread's record refers to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stored {
    /// Lowercase hex SHA-256 of the image as the agent reported it.
    pub hash: String,
    /// Bytes of the stored WebP.
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// Bytes of the WebP thumbnail.
    pub thumbnail_size: u64,
}

/// An image encoded for storing, not stored yet.
pub struct Encoded {
    hash: String,
    full: Vec<u8>,
    thumbnail: Vec<u8>,
    width: u32,
    height: u32,
}

impl Encoded {
    pub fn hash(&self) -> &str {
        &self.hash
    }
}

impl fmt::Debug for Encoded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoded")
            .field("hash", &self.hash)
            .field("full", &self.full.len())
            .field("thumbnail", &self.thumbnail.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum Error {
    /// Not an image the store can read, or too big.
    Image(String),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Image(reason) => write!(f, "unreadable image: {reason}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Lowercase hex SHA-256 of `data`.
pub fn hash(data: &[u8]) -> String {
    use fmt::Write as _;
    Sha256::digest(data)
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// Whether `text` is a hash as [`hash`] writes it.
pub fn is_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Decodes an image (PNG, JPEG, GIF's first frame, WebP, BMP) and encodes it
/// and its thumbnail as WebP. Slow for big images: call it without locks held.
pub fn encode(data: &[u8]) -> Result<Encoded, Error> {
    encode_hashed(data, hash(data))
}

/// [`encode`] with the image's [`hash`] already known.
pub fn encode_hashed(data: &[u8], hash: String) -> Result<Encoded, Error> {
    if data.len() > MAX_INPUT_BYTES {
        return Err(Error::Image("too large".to_owned()));
    }
    let mut reader = ImageReader::new(io::Cursor::new(data))
        .with_guessed_format()
        .map_err(Error::Io)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| Error::Image(error.to_string()))?;
    let full = webp(&image, QUALITY)?;
    let thumbnail = if image.width() > THUMBNAIL_SIDE || image.height() > THUMBNAIL_SIDE {
        webp(
            &image.thumbnail(THUMBNAIL_SIDE, THUMBNAIL_SIDE),
            THUMBNAIL_QUALITY,
        )?
    } else {
        webp(&image, THUMBNAIL_QUALITY)?
    };
    Ok(Encoded {
        hash,
        full,
        thumbnail,
        width: image.width(),
        height: image.height(),
    })
}

fn webp(image: &DynamicImage, quality: f32) -> Result<Vec<u8>, Error> {
    let (width, height) = image.dimensions();
    // 8-bit RGB and RGBA, as screenshots usually are, are encoded as they
    // are; other layouts are converted first.
    let encoded = match image {
        DynamicImage::ImageRgba8(pixels) => {
            webp::Encoder::from_rgba(pixels, width, height).encode_simple(false, quality)
        }
        DynamicImage::ImageRgb8(pixels) => {
            webp::Encoder::from_rgb(pixels, width, height).encode_simple(false, quality)
        }
        _ if image.color().has_alpha() => {
            let pixels = image.to_rgba8();
            webp::Encoder::from_rgba(&pixels, width, height).encode_simple(false, quality)
        }
        _ => {
            let pixels = image.to_rgb8();
            webp::Encoder::from_rgb(&pixels, width, height).encode_simple(false, quality)
        }
    };
    encoded
        .map(|memory| memory.to_vec())
        .map_err(|error| Error::Image(format!("WebP encoding failed: {error:?}")))
}

/// Where blobs live. Keys are short ASCII names (`<hash>.webp`); writing a
/// key that exists replaces it with the same bytes.
pub trait Backend: Send + Sync {
    /// Writes `bytes` so that a reader sees all of them or none.
    fn put(&self, key: &str, bytes: &[u8]) -> io::Result<()>;
    /// Up to `max` bytes from `offset`, and the blob's whole size.
    fn read(&self, key: &str, offset: u64, max: usize) -> io::Result<(Vec<u8>, u64)>;
    /// The blob's size, or `None` when it doesn't exist.
    fn size(&self, key: &str) -> io::Result<Option<u64>>;
    /// Removes a blob; a missing one is not an error.
    fn delete(&self, key: &str) -> io::Result<()>;
    /// Every key and when it was written.
    fn list(&self) -> io::Result<Vec<(String, SystemTime)>>;
}

/// Blobs as files in one folder, created with the first blob.
#[derive(Debug)]
pub struct FsBackend {
    root: PathBuf,
}

impl FsBackend {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, key: &str) -> io::Result<PathBuf> {
        if key.is_empty()
            || key.starts_with('.')
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad blob key"));
        }
        Ok(self.root.join(key))
    }
}

impl Backend for FsBackend {
    fn put(&self, key: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(key)?;
        fs::create_dir_all(&self.root)?;
        let temporary = self.root.join(format!("{key}.{}.tmp", std::process::id()));
        let written = (|| {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }

    fn read(&self, key: &str, offset: u64, max: usize) -> io::Result<(Vec<u8>, u64)> {
        let mut file = fs::File::open(self.path(key)?)?;
        let total = file.metadata()?.len();
        file.seek(SeekFrom::Start(offset.min(total)))?;
        let mut bytes = Vec::with_capacity(max.min(usize::try_from(total).unwrap_or(max)));
        file.take(max as u64).read_to_end(&mut bytes)?;
        Ok((bytes, total))
    }

    fn size(&self, key: &str) -> io::Result<Option<u64>> {
        match fs::metadata(self.path(key)?) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        match fs::remove_file(self.path(key)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    fn list(&self) -> io::Result<Vec<(String, SystemTime)>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // Only blobs: files with names this backend writes.
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) || self.path(&name).is_err() {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            keys.push((name, modified));
        }
        Ok(keys)
    }
}

fn full_key(hash: &str) -> String {
    format!("{hash}.webp")
}

fn thumbnail_key(hash: &str) -> String {
    format!("{hash}.thumb.webp")
}

/// Images by hash in a [`Backend`].
#[derive(Debug)]
pub struct BlobStore<B = FsBackend> {
    backend: B,
}

impl BlobStore<FsBackend> {
    /// A store in a folder, created with the first image.
    pub fn in_folder(root: PathBuf) -> Self {
        Self::new(FsBackend::new(root))
    }
}

impl<B: Backend> BlobStore<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    /// The image stored under `hash`, or `None` when it isn't (whole).
    pub fn get(&self, hash: &str) -> io::Result<Option<Stored>> {
        if !is_hash(hash) {
            return Ok(None);
        }
        let Some(thumbnail_size) = self.backend.size(&thumbnail_key(hash))? else {
            return Ok(None);
        };
        let Some(size) = self.backend.size(&full_key(hash))? else {
            return Ok(None);
        };
        let (head, _) = self.backend.read(&full_key(hash), 0, 64)?;
        let (width, height) = webp_dimensions(&head).unwrap_or((0, 0));
        Ok(Some(Stored {
            hash: hash.to_owned(),
            size,
            width,
            height,
            thumbnail_size,
        }))
    }

    /// Stores an encoded image unless it is stored already. The thumbnail is
    /// written first and the full image last, so [`BlobStore::get`] finds
    /// only whole images.
    pub fn put(&self, encoded: &Encoded) -> io::Result<Stored> {
        if let Some(stored) = self.get(&encoded.hash)? {
            return Ok(stored);
        }
        self.backend
            .put(&thumbnail_key(&encoded.hash), &encoded.thumbnail)?;
        self.backend.put(&full_key(&encoded.hash), &encoded.full)?;
        Ok(Stored {
            hash: encoded.hash.clone(),
            size: encoded.full.len() as u64,
            width: encoded.width,
            height: encoded.height,
            thumbnail_size: encoded.thumbnail.len() as u64,
        })
    }

    /// Up to `max` bytes of the image or its thumbnail from `offset`, and
    /// its whole size.
    pub fn read(
        &self,
        hash: &str,
        thumbnail: bool,
        offset: u64,
        max: usize,
    ) -> io::Result<(Vec<u8>, u64)> {
        if !is_hash(hash) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such image"));
        }
        let key = if thumbnail {
            thumbnail_key(hash)
        } else {
            full_key(hash)
        };
        self.backend.read(&key, offset, max)
    }

    /// Deletes an image and its thumbnail.
    pub fn delete(&self, hash: &str) -> io::Result<()> {
        if !is_hash(hash) {
            return Ok(());
        }
        // The full image first: without it the pair counts as missing.
        self.backend.delete(&full_key(hash))?;
        self.backend.delete(&thumbnail_key(hash))
    }

    /// Deletes every blob older than `grace` whose hash `used` doesn't hold,
    /// including leftovers of interrupted writes. Returns how many images
    /// it deleted.
    pub fn sweep(&self, used: &HashSet<String>, grace: Duration) -> io::Result<usize> {
        let now = SystemTime::now();
        let mut deleted = HashSet::new();
        for (key, written) in self.backend.list()? {
            if now.duration_since(written).unwrap_or_default() < grace {
                continue;
            }
            let hash = key.split('.').next().unwrap_or("");
            // Leftovers of an interrupted write go whatever their hash.
            let partial = Path::new(&key)
                .extension()
                .is_some_and(|extension| extension == "tmp");
            if !partial && is_hash(hash) && used.contains(hash) {
                continue;
            }
            // One blob that can't go doesn't keep the others.
            if self.backend.delete(&key).is_ok() && !partial && is_hash(hash) {
                deleted.insert(hash.to_owned());
            }
        }
        Ok(deleted.len())
    }
}

/// Width and height from a WebP file's first bytes (`VP8 `, `VP8L` or
/// `VP8X` chunk).
fn webp_dimensions(head: &[u8]) -> Option<(u32, u32)> {
    if head.len() < 30 || &head[0..4] != b"RIFF" || &head[8..12] != b"WEBP" {
        return None;
    }
    let le24 = |b: &[u8]| u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16;
    let le16 = |b: &[u8]| u32::from(b[0]) | u32::from(b[1]) << 8;
    match &head[12..16] {
        b"VP8 " => Some((le16(&head[26..28]) & 0x3fff, le16(&head[28..30]) & 0x3fff)),
        b"VP8L" => {
            let bits = u32::from_le_bytes([head[21], head[22], head[23], head[24]]);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => Some((le24(&head[24..27]) + 1, le24(&head[27..30]) + 1)),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
