//! Images of threads: stored once in `<threads>/blobs` by
//! [`atur_blob_store`], and listed per thread in `<thread>/blobs`, one hash
//! per line. An image goes when no thread lists it: when the last thread
//! listing it is discarded, or in the hourly sweep that catches what a crash
//! left behind.
//!
//! One lock orders "store and list" against "check the lists and delete", so
//! an image a thread just listed is never deleted under it. Encoding, the
//! slow part, runs outside the lock.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use atur_blob_store::{BlobStore, MAX_INPUT_BYTES, Stored};
use muxy_protocol::{ImageEvent, MAX_BLOB_CHUNK, TextEvent, ThreadEvent};

/// The file in a thread's folder that lists the images it uses.
const LIST: &str = "blobs";
/// How old an unlisted image must be before a sweep deletes it: longer than
/// any encoding between storing an image and listing it.
const SWEEP_GRACE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug)]
pub(crate) struct Images {
    /// The threads' folder, whose thread folders hold the lists.
    root: PathBuf,
    store: BlobStore,
    lock: Mutex<()>,
    /// One encoding at a time across threads: a big image takes hundreds of
    /// megabytes while it is encoded.
    encoding: Mutex<()>,
}

impl Images {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            store: BlobStore::in_folder(root.join("blobs")),
            lock: Mutex::new(()),
            encoding: Mutex::new(()),
        }
    }

    /// Stores an image the agent reported for the thread in `folder` and
    /// returns its record, or a warning when it can't be kept.
    pub(crate) fn event(
        &self,
        folder: &Path,
        item: String,
        image: atur_agent::Image,
    ) -> ThreadEvent {
        let data = match image {
            atur_agent::Image::Bytes { data, .. } => data,
            atur_agent::Image::File { path } => match read_image_file(Path::new(&path)) {
                Ok(data) => data,
                Err(error) => {
                    return warning(format!("Atur could not read the image {path}: {error}"));
                }
            },
        };
        match self.store_for(folder, &data) {
            Ok(stored) => ThreadEvent::Image(ImageEvent {
                item: super::convert::id(item),
                hash: stored.hash,
                size: stored.size,
                width: stored.width,
                height: stored.height,
                thumbnail_size: stored.thumbnail_size,
            }),
            Err(error) => warning(format!("Atur could not keep an image: {error}")),
        }
    }

    /// Stores an image the user sent with a prompt for the thread in
    /// `folder` and returns its record.
    pub(crate) fn prompt_image(
        &self,
        folder: &Path,
        item: String,
        data: &[u8],
    ) -> Result<ImageEvent, atur_blob_store::Error> {
        let stored = self.store_for(folder, data)?;
        Ok(ImageEvent {
            item,
            hash: stored.hash,
            size: stored.size,
            width: stored.width,
            height: stored.height,
            thumbnail_size: stored.thumbnail_size,
        })
    }

    fn store_for(&self, folder: &Path, data: &[u8]) -> Result<Stored, atur_blob_store::Error> {
        let hash = atur_blob_store::hash(data);
        {
            let _guard = self.lock();
            if let Some(stored) = self.store.get(&hash)? {
                list(folder, &hash)?;
                return Ok(stored);
            }
        }
        let encoded = {
            let _encoding = self.encoding.lock().unwrap_or_else(PoisonError::into_inner);
            // A decoder that panics on a bad image fails the image, not the
            // thread's reader.
            std::panic::catch_unwind(|| atur_blob_store::encode_hashed(data, hash.clone()))
                .unwrap_or_else(|_| {
                    Err(atur_blob_store::Error::Image(
                        "decoding it failed".to_owned(),
                    ))
                })?
        };
        let _guard = self.lock();
        let stored = self.store.put(&encoded)?;
        list(folder, &hash)?;
        Ok(stored)
    }

    /// Up to [`MAX_BLOB_CHUNK`] bytes of an image the thread in `folder`
    /// lists, and the image's whole size.
    pub(crate) fn read(
        &self,
        folder: &Path,
        hash: &str,
        thumbnail: bool,
        offset: u64,
    ) -> io::Result<(Vec<u8>, u64)> {
        if !listed(folder)?.contains(hash) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such image"));
        }
        self.store.read(hash, thumbnail, offset, MAX_BLOB_CHUNK)
    }

    /// Lists images other threads' records refer to in the thread in
    /// `folder` too, as a fork needs: deleting the original must not delete
    /// the images the fork shows.
    pub(crate) fn share(&self, folder: &Path, hashes: &HashSet<String>) -> io::Result<()> {
        let _guard = self.lock();
        for hash in hashes {
            list(folder, hash)?;
        }
        Ok(())
    }

    /// Deletes a thread's folder with `remove`, then the images only it
    /// listed. Under the lock, so the thread can't list another image
    /// meanwhile.
    pub(crate) fn remove_thread(&self, folder: &Path, remove: impl FnOnce() -> io::Result<()>) {
        let _guard = self.lock();
        let hashes = listed(folder).unwrap_or_else(|error| {
            log::error!("could not read the images of {}: {error}", folder.display());
            HashSet::new()
        });
        if let Err(error) = remove() {
            log::error!("could not delete thread {}: {error}", folder.display());
        }
        // Kept if the folder is still there: its list still names them.
        if !folder.exists() {
            self.release_locked(&hashes);
        }
    }

    /// Deletes images of a deleted thread that no other thread lists.
    #[cfg(test)]
    fn release(&self, hashes: &HashSet<String>) {
        let _guard = self.lock();
        self.release_locked(hashes);
    }

    fn release_locked(&self, hashes: &HashSet<String>) {
        if hashes.is_empty() {
            return;
        }
        let used = match self.used() {
            Ok(used) => used,
            Err(error) => {
                // The sweep tries again later.
                log::error!("could not list the threads' images: {error}");
                return;
            }
        };
        for hash in hashes.difference(&used) {
            if let Err(error) = self.store.delete(hash) {
                log::error!("could not delete image {hash}: {error}");
            }
        }
    }

    /// Deletes images no thread lists, as [`Images::release`] does, for
    /// what it missed.
    pub(crate) fn sweep(&self) {
        self.sweep_older_than(SWEEP_GRACE);
    }

    pub(crate) fn sweep_older_than(&self, grace: Duration) {
        let _guard = self.lock();
        let swept = self.used().and_then(|used| self.store.sweep(&used, grace));
        match swept {
            Ok(0) => {}
            Ok(count) => log::info!("deleted {count} images no thread uses"),
            Err(error) => log::error!("image sweep failed: {error}"),
        }
    }

    /// Every hash any thread lists. Only thread folders count: a folder
    /// whose `meta.json` is gone is a thread being deleted.
    fn used(&self) -> io::Result<HashSet<String>> {
        let folders = match fs::read_dir(&self.root) {
            Ok(folders) => folders,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
            Err(error) => return Err(error),
        };
        let mut used = HashSet::new();
        for folder in folders {
            let folder = folder?.path();
            if folder.join(LIST).is_file() && folder.join("meta.json").is_file() {
                used.extend(listed(&folder)?);
            }
        }
        Ok(used)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn stored(&self, hash: &str) -> bool {
        self.store.get(hash).ok().flatten().is_some()
    }
}

fn warning(text: String) -> ThreadEvent {
    ThreadEvent::Warning(TextEvent {
        text: super::convert::cut(text),
    })
}

fn listed(folder: &Path) -> io::Result<HashSet<String>> {
    match fs::read_to_string(folder.join(LIST)) {
        Ok(text) => Ok(text
            .lines()
            .filter(|line| atur_blob_store::is_hash(line))
            .map(str::to_owned)
            .collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(error) => Err(error),
    }
}

/// Adds a hash to a thread's list. Fails when the thread is being deleted,
/// so a discarded thread lists nothing.
fn list(folder: &Path, hash: &str) -> io::Result<()> {
    if listed(folder)?.contains(hash) {
        return Ok(());
    }
    if !folder.join("meta.json").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the thread is gone",
        ));
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(folder.join(LIST))?;
    file.write_all(format!("{hash}\n").as_bytes())?;
    file.sync_data()
}

/// A file an agent viewed: an absolute path to a regular file, at most
/// [`MAX_INPUT_BYTES`]. Checked before opening, so a FIFO never blocks.
fn read_image_file(path: &Path) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an absolute path",
        ));
    }
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
    }
    if meta.len() > MAX_INPUT_BYTES as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too large"));
    }
    // Non-blocking, in case the path became a FIFO since.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
    }
    let mut data = Vec::new();
    file.take(MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A 2×2 PNG.
    fn png() -> Vec<u8> {
        b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00\xfd\xd4\x9a\x73\x00\x00\x00\x10\x49\x44\x41\x54\x78\x9c\x63\xf8\xcf\xc0\x00\x44\x0c\x10\x0a\x00\x1f\xee\x03\xfd\x8b\x5f\x14\xd4\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82".to_vec()
    }

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "atur-images-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn thread_folder(root: &Path, name: &str) -> PathBuf {
        let folder = root.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("meta.json"), b"{}").unwrap();
        folder
    }

    fn warned(event: &ThreadEvent) -> bool {
        matches!(event, ThreadEvent::Warning(_))
    }

    #[test]
    fn viewed_files_must_be_absolute_regular_files() {
        let root = Root::new();
        let images = Images::new(root.path());
        let folder = thread_folder(root.path(), "1");
        let file = |path: &Path| atur_agent::Image::File {
            path: path.to_string_lossy().into_owned(),
        };
        let shot = root.path().join("shot.png");
        fs::write(&shot, png()).unwrap();
        assert!(matches!(
            images.event(&folder, "v".into(), file(&shot)),
            ThreadEvent::Image(_)
        ));
        assert!(warned(&images.event(
            &folder,
            "v".into(),
            file(Path::new("shot.png"))
        )));
        assert!(warned(&images.event(
            &folder,
            "v".into(),
            file(root.path())
        )));
        // A FIFO is refused without opening it, which would block.
        let fifo = root.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(warned(&images.event(&folder, "v".into(), file(&fifo))));
    }

    #[test]
    fn a_thread_being_deleted_lists_nothing_and_keeps_nothing() {
        let root = Root::new();
        let images = Images::new(root.path());
        let kept = thread_folder(root.path(), "1");
        let going = thread_folder(root.path(), "2");
        let bytes = atur_agent::Image::Bytes {
            mime: "image/png".into(),
            data: png(),
        };
        let ThreadEvent::Image(image) = images.event(&kept, "a".into(), bytes.clone()) else {
            panic!("not stored");
        };
        // Without its `meta.json` nothing more is listed for it.
        fs::remove_file(going.join("meta.json")).unwrap();
        assert!(warned(&images.event(&going, "a".into(), bytes)));
        // A list left in such a folder doesn't keep its images.
        fs::write(going.join(LIST), format!("{}\n", "cd".repeat(32))).unwrap();
        assert_eq!(images.used().unwrap(), HashSet::from([image.hash.clone()]));
        images.release(&HashSet::from([image.hash.clone()]));
        assert!(images.stored(&image.hash));
        fs::remove_dir_all(&kept).unwrap();
        images.release(&HashSet::from([image.hash.clone()]));
        assert!(!images.stored(&image.hash));
    }
}
