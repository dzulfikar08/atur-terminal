//! An agent thread's records on disk.
//!
//! A thread is a directory of three files:
//!
//! | File | Holds |
//! | --- | --- |
//! | `live` | the records of the open chunk, uncompressed: per record a little-endian `u32` length, then its CBOR |
//! | `chunks` | sealed chunks, each one zstd frame of records' CBOR back to back |
//! | `index` | 32 bytes per sealed chunk: first and last record number, offset, length, record count, flags |
//!
//! The open chunk is sealed when its turn ends, when the agent exits, or when
//! it passes [`LIVE_LIMIT`] bytes. Sealing merges each item's text, reasoning
//! and output deltas into one record and keeps only the last turn diff, so
//! sealed history skips the numbers of the records it merged. A client that
//! reconnects after a record that was merged away is told to restart from the
//! start of that chunk ([`Resume::restart`]).
//!
//! Measured on 1,985 threads of another agent app's history, this layout
//! takes 224 MB where that app's database took 3.3 GB of JSON for the same
//! records, and opening a thread decompresses its tail in about a millisecond.
//!
//! Writes are ordered so a crash leaves a readable thread: a chunk is synced
//! before its index entry, and the index entry before the live log is cleared.
//! Opening drops a torn tail of any file, and live records a sealed chunk
//! already holds. Live records reach the disk at [`ThreadLog::sync`]; a
//! server calls it before showing them to anyone, so a power cut never
//! takes back a record number a client has seen.
//!
//! Compressing takes a while, so a server seals in three steps: it takes a
//! [`SealJob`] while holding the log, compresses it without, and hands the
//! result back to [`ThreadLog::finish_seal`]. Records appended meanwhile stay
//! in the live log.

mod chunks;
mod compact;
mod live;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use muxy_protocol::{ThreadEvent, ThreadRecord};

use chunks::{Chunks, Compressed};
use live::Live;

/// The open chunk is sealed once its records take this many bytes.
pub const LIVE_LIMIT: u64 = 1 << 20;
/// The open chunk is sealed once it holds this many records.
pub const LIVE_RECORDS: usize = 4096;

/// Records in order, and whether older ones exist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub records: Vec<ThreadRecord>,
    pub more_before: bool,
}

/// The records after a client's last one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resume {
    pub records: Vec<ThreadRecord>,
    /// The client's record was merged away: it drops its records from this
    /// number on, and `records` start there.
    pub restart: Option<u64>,
    /// Older records than the first of `records` exist.
    pub more_before: bool,
    /// More records follow the last of `records`.
    pub more_after: bool,
}

/// One thread's records. Not shared between threads of the server: the
/// session that owns the thread owns its log.
#[derive(Debug)]
pub struct ThreadLog {
    directory: PathBuf,
    live: Live,
    chunks: Chunks,
    next: u64,
    /// A turn or the agent ended since the last seal was taken.
    ended: bool,
    /// The last record of the seal being compressed.
    sealing: Option<u64>,
    /// Records were appended since the last sync.
    unsynced: bool,
    /// A sync failed: the next one writes the live log whole again.
    sync_failed: bool,
    /// When sealing last failed, such as on a full disk.
    seal_failed: Option<std::time::Instant>,
}

/// The open chunk's records, to compress without holding the log.
#[derive(Debug)]
pub struct SealJob {
    parts: Vec<Vec<ThreadRecord>>,
}

/// A compressed [`SealJob`], for [`ThreadLog::finish_seal`].
#[derive(Debug)]
pub struct Sealed {
    chunks: Vec<Compressed>,
}

impl SealJob {
    /// Merges and compresses the records: the slow part of sealing.
    pub fn compress(self) -> io::Result<Sealed> {
        let mut chunks = Vec::with_capacity(self.parts.len());
        for part in self.parts {
            let (Some(first), Some(last)) = (part.first(), part.last()) else {
                continue;
            };
            let (first, last) = (first.seq, last.seq);
            let (merged, compacted) = compact::compact(part);
            chunks.push(chunks::compress(&merged, first, last, compacted)?);
        }
        Ok(Sealed { chunks })
    }
}

/// How long after a failed seal the next append tries again.
const SEAL_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

impl ThreadLog {
    /// Opens the thread in `directory`, creating it if needed.
    pub fn open(directory: &Path) -> io::Result<Self> {
        // The folders this creates, and the first one that existed.
        let created: Vec<&Path> = directory
            .ancestors()
            .take_while(|folder| !folder.as_os_str().is_empty() && !folder.exists())
            .collect();
        fs::create_dir_all(directory)?;
        let chunks = Chunks::open(directory)?;
        let live = Live::open(&directory.join("live"), chunks.last_seq())?;
        let next = live.last_seq().unwrap_or(chunks.last_seq()) + 1;
        if !created.is_empty() {
            // The files' names, and each new folder's in its parent.
            sync_folder(directory)?;
            for folder in &created {
                if let Some(parent) = folder.parent().filter(|p| !p.as_os_str().is_empty()) {
                    sync_folder(parent)?;
                }
            }
        }
        // A turn that ended before its seal, which a stopped server left.
        let ended = live.records().last().is_some_and(|record| {
            matches!(
                record.event,
                ThreadEvent::TurnFinished(_) | ThreadEvent::Exited(_)
            )
        });
        // A server killed before it synced leaves records only the page
        // cache holds.
        let unsynced = !live.records().is_empty();
        Ok(Self {
            directory: directory.to_owned(),
            live,
            chunks,
            next,
            ended,
            sealing: None,
            unsynced,
            sync_failed: false,
            seal_failed: None,
        })
    }

    /// Deletes a thread's files.
    pub fn remove(directory: &Path) -> io::Result<()> {
        match fs::remove_dir_all(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The number of the last record, 0 for a new thread.
    pub fn last_seq(&self) -> u64 {
        self.next - 1
    }

    /// Bytes the thread takes on disk.
    pub fn disk_bytes(&self) -> u64 {
        self.live.bytes() + self.chunks.bytes()
    }

    /// Numbers and saves an event. The end of a turn or of the agent seals
    /// the open chunk.
    pub fn append(&mut self, time: u64, event: ThreadEvent) -> io::Result<ThreadRecord> {
        let record = self.push(time, event)?;
        if self.wants_seal() {
            // The record is saved either way; a failed seal is retried later.
            if let Err(error) = self.seal() {
                log::error!(
                    "thread {}: sealing failed: {error}",
                    self.directory.display()
                );
            }
        }
        Ok(record)
    }

    /// Numbers and saves an event without sealing; see [`Self::wants_seal`].
    pub fn push(&mut self, time: u64, event: ThreadEvent) -> io::Result<ThreadRecord> {
        let ends = matches!(event, ThreadEvent::TurnFinished(_) | ThreadEvent::Exited(_));
        let record = ThreadRecord {
            seq: self.next,
            time,
            event,
        };
        self.live.append(&record)?;
        self.next += 1;
        self.unsynced = true;
        self.ended |= ends;
        Ok(record)
    }

    /// Whether the open chunk should be sealed: its turn ended or it is
    /// full, no seal is being compressed, and a failed one is due for retry.
    pub fn wants_seal(&self) -> bool {
        let full = self.live.bytes() >= LIVE_LIMIT || self.live.len() >= LIVE_RECORDS;
        let retry = self
            .seal_failed
            .is_none_or(|failed| failed.elapsed() >= SEAL_RETRY);
        (self.ended || full) && self.sealing.is_none() && retry && self.live.len() > 0
    }

    /// Whether a seal is being compressed.
    pub fn is_sealing(&self) -> bool {
        self.sealing.is_some()
    }

    /// Makes the records appended so far survive a power cut.
    pub fn sync(&mut self) -> io::Result<()> {
        if !self.unsynced {
            return Ok(());
        }
        // After a failed fdatasync the kernel may have marked the pages
        // clean, so syncing again would claim data it lost.
        let result = if self.sync_failed {
            self.live.rewrite_all()
        } else {
            self.live.sync()
        };
        match result {
            Ok(()) => {
                self.unsynced = false;
                self.sync_failed = false;
                Ok(())
            }
            Err(error) => {
                self.sync_failed = true;
                Err(error)
            }
        }
    }

    /// Whether every record is on disk.
    pub fn is_synced(&self) -> bool {
        !self.unsynced
    }

    /// The records of the open chunk: the running turn, or one that never
    /// ended because the server stopped.
    pub fn open_turn(&self) -> &[ThreadRecord] {
        self.live.records()
    }

    /// Compacts and compresses the open chunk, holding the log throughout.
    pub fn seal(&mut self) -> io::Result<()> {
        match self.take_seal() {
            Some(job) => self.finish_seal(job.compress()),
            None => Ok(()),
        }
    }

    /// The open chunk's records to seal, `None` when it is empty or a seal
    /// is already being compressed. Every job must come back through
    /// [`Self::finish_seal`], or no other seal starts.
    pub fn take_seal(&mut self) -> Option<SealJob> {
        if self.sealing.is_some() {
            return None;
        }
        let sealed_through = self.chunks.last_seq();
        let records: Vec<ThreadRecord> = self
            .live
            .records()
            .iter()
            .filter(|record| record.seq > sealed_through)
            .cloned()
            .collect();
        let last = records.last()?.seq;
        self.sealing = Some(last);
        self.ended = false;
        // In parts of at most `LIVE_RECORDS`, so a chunk's record count
        // always fits its index entry, even after sealing failed for a while.
        let parts = records
            .chunks(LIVE_RECORDS)
            .map(<[ThreadRecord]>::to_vec)
            .collect();
        Some(SealJob { parts })
    }

    /// Saves a compressed seal and drops its records from the live log.
    pub fn finish_seal(&mut self, sealed: io::Result<Sealed>) -> io::Result<()> {
        let Some(through) = self.sealing.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no seal was taken",
            ));
        };
        let result = sealed.and_then(|sealed| self.save_sealed(sealed));
        if result.is_ok() {
            self.seal_failed = None;
        } else {
            self.seal_failed = Some(std::time::Instant::now());
            // Sealed again once the retry is due.
            self.ended = true;
        }
        debug_assert!(result.is_err() || self.chunks.last_seq() >= through);
        result
    }

    fn save_sealed(&mut self, sealed: Sealed) -> io::Result<()> {
        for chunk in sealed.chunks {
            if chunk.last <= self.chunks.last_seq() {
                continue; // Sealed by an earlier, partly failed attempt.
            }
            self.chunks.append(&chunk)?;
            // Read from the chunk from now on, even if a later part fails.
            self.live.forget_through(chunk.last);
        }
        // The chunks hold these records now, even if rewriting the file
        // fails: reopening skips live records a chunk already holds.
        self.live.drop_forgotten()?;
        // What is left of the file was written and synced whole.
        self.unsynced = false;
        self.sync_failed = false;
        Ok(())
    }

    /// Up to `max` of the latest records.
    pub fn latest(&self, max: usize) -> io::Result<Page> {
        self.before(u64::MAX, max)
    }

    /// Up to `max` records numbered below `seq`, the newest of them.
    pub fn before(&self, seq: u64, max: usize) -> io::Result<Page> {
        let mut newest_first: Vec<ThreadRecord> = Vec::new();
        let wanted = max.saturating_add(1);
        for record in self.live.records().iter().rev() {
            if record.seq < seq {
                newest_first.push(record.clone());
                if newest_first.len() == wanted {
                    break;
                }
            }
        }
        let mut index = self.chunks.len();
        while newest_first.len() < wanted && index > 0 {
            index -= 1;
            if self.chunks.entry(index).first >= seq {
                continue;
            }
            for record in self.chunks.read(index)?.into_iter().rev() {
                if record.seq < seq {
                    newest_first.push(record);
                    if newest_first.len() == wanted {
                        break;
                    }
                }
            }
        }
        let more_before = newest_first.len() > max;
        newest_first.truncate(max);
        newest_first.reverse();
        Ok(Page {
            records: newest_first,
            more_before,
        })
    }

    /// Up to `max` records after `seq`, the last record a client has.
    pub fn after(&self, seq: u64, max: usize) -> io::Result<Resume> {
        if seq > self.last_seq() {
            // The client knows records this thread never had: start over.
            let page = self.latest(max)?;
            return Ok(Resume {
                restart: Some(page.records.first().map_or(self.next, |r| r.seq)),
                more_before: page.more_before,
                more_after: false,
                records: page.records,
            });
        }
        let mut from = seq;
        let mut restart = None;
        let index = self.chunks.first_ending_after(seq);
        if index < self.chunks.len() {
            let entry = self.chunks.entry(index);
            if entry.compacted && entry.first <= seq {
                restart = Some(entry.first);
                from = entry.first - 1;
            }
        }
        let (records, more_after) = self.since(from, max)?;
        let more_before = match records.first() {
            Some(first) => self.has_before(first.seq)?,
            None => self.last_seq() > 0,
        };
        Ok(Resume {
            records,
            restart,
            more_before,
            more_after,
        })
    }

    /// Up to `max` records numbered above `from`, and whether more follow.
    /// Unlike [`Self::after`], this never restarts: it is the cursor for
    /// reading on from the last record returned.
    pub fn since(&self, from: u64, max: usize) -> io::Result<(Vec<ThreadRecord>, bool)> {
        let mut records = Vec::new();
        let wanted = max.saturating_add(1);
        for index in self.chunks.first_ending_after(from)..self.chunks.len() {
            records.extend(
                self.chunks
                    .read(index)?
                    .into_iter()
                    .filter(|r| r.seq > from),
            );
            if records.len() >= wanted {
                break;
            }
        }
        if records.len() < wanted {
            records.extend(self.live.records().iter().filter(|r| r.seq > from).cloned());
        }
        let more = records.len() > max;
        records.truncate(max);
        Ok((records, more))
    }

    fn has_before(&self, seq: u64) -> io::Result<bool> {
        Ok(!self.before(seq, 1)?.records.is_empty())
    }
}

/// When the newest record of the thread in `directory` happened, in Unix
/// milliseconds, or `None` for a thread without records. Reads only the
/// open chunk and the last sealed one and changes no file, so it is safe on
/// a thread another part of the server has open.
#[must_use]
pub fn last_record_time(directory: &Path) -> Option<u64> {
    live::last_time(&directory.join("live")).or_else(|| chunks::last_time(directory))
}

/// Makes the names in a folder durable: new files and renames.
pub(crate) fn sync_folder(folder: &Path) -> io::Result<()> {
    fs::File::open(folder)?.sync_all()
}
