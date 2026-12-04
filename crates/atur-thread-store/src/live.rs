//! The open chunk: records appended uncompressed, also kept in memory.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use muxy_protocol::ThreadRecord;

#[derive(Debug)]
pub(crate) struct Live {
    path: PathBuf,
    file: File,
    records: Vec<ThreadRecord>,
    bytes: u64,
}

impl Live {
    /// Opens the live log, dropping a torn last frame and the records a
    /// sealed chunk already holds (`sealed_through` and below).
    pub(crate) fn open(path: &Path, sealed_through: u64) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        let (records, valid) = parse(&data);
        let parsed = records.len();
        let kept: Vec<ThreadRecord> = records
            .into_iter()
            .filter(|record| record.seq > sealed_through)
            .collect();
        let mut live = Self {
            path: path.to_owned(),
            file,
            records: Vec::new(),
            bytes: 0,
        };
        if valid == data.len() && kept.len() == parsed {
            live.bytes = valid as u64;
            live.records = kept;
            live.file.seek(SeekFrom::End(0))?;
        } else {
            if valid != data.len() {
                log::warn!(
                    "thread log {}: dropped a torn tail of {} bytes",
                    path.display(),
                    data.len() - valid
                );
            }
            live.records = kept;
            live.rewrite()?;
        }
        Ok(live)
    }

    pub(crate) fn records(&self) -> &[ThreadRecord] {
        &self.records
    }

    pub(crate) fn len(&self) -> usize {
        self.records.len()
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn last_seq(&self) -> Option<u64> {
        self.records.last().map(|record| record.seq)
    }

    pub(crate) fn append(&mut self, record: &ThreadRecord) -> io::Result<()> {
        let frame = frame(record)?;
        if let Err(error) = self.file.write_all_at(&frame, self.bytes) {
            // Never leave a torn frame that would hide the records after it.
            let _ = self.file.set_len(self.bytes);
            return Err(error);
        }
        self.bytes += frame.len() as u64;
        self.records.push(record.clone());
        Ok(())
    }

    /// Stops serving records a sealed chunk now holds. They stay in the file
    /// until it is cleared; reopening skips them.
    pub(crate) fn forget_through(&mut self, seq: u64) {
        self.records.retain(|record| record.seq > seq);
    }

    /// Leaves only the records not forgotten in the file: those that came
    /// while their predecessors were being sealed.
    pub(crate) fn drop_forgotten(&mut self) -> io::Result<()> {
        if self.records.is_empty() {
            self.clear()
        } else {
            self.rewrite()
        }
    }

    /// Writes the whole file again, for when a sync failed and the kernel
    /// may have dropped the pages it couldn't write.
    pub(crate) fn rewrite_all(&mut self) -> io::Result<()> {
        self.rewrite()
    }

    /// Writes the records beside the file and renames that over it, so a
    /// crash meanwhile keeps the old file rather than an empty one.
    fn rewrite(&mut self) -> io::Result<()> {
        let temporary = self.path.with_extension("tmp");
        let mut frames = Vec::new();
        for record in &self.records {
            frames.extend(frame(record)?);
        }
        fs::write(&temporary, &frames)?;
        // Opened before the rename, so appends never go to a replaced file.
        let file = OpenOptions::new().read(true).write(true).open(&temporary)?;
        file.sync_all()?;
        fs::rename(&temporary, &self.path)?;
        // The new file is in place whatever happens next.
        self.file = file;
        self.bytes = frames.len() as u64;
        // The rename itself, so a power cut can't bring back the old file.
        match self.path.parent() {
            Some(folder) => crate::sync_folder(folder),
            None => Ok(()),
        }
    }

    /// Makes the appended records survive a power cut.
    pub(crate) fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    pub(crate) fn clear(&mut self) -> io::Result<()> {
        // Forgotten first: the records are in a chunk, whatever the file
        // does next.
        self.records.clear();
        self.bytes = 0;
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.sync_data()
    }
}

/// A record as the live log stores it: its length, then its CBOR.
/// When the newest record in the live log at `path` happened, read without
/// changing the file.
pub(crate) fn last_time(path: &Path) -> Option<u64> {
    let data = fs::read(path).ok()?;
    parse(&data).0.iter().map(|record| record.time).max()
}

fn frame(record: &ThreadRecord) -> io::Result<Vec<u8>> {
    let body = minicbor::to_vec(record).map_err(io::Error::other)?;
    let length = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "record too large"))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// The records of whole frames, and how many bytes they take.
fn parse(data: &[u8]) -> (Vec<ThreadRecord>, usize) {
    let mut records = Vec::new();
    let mut at = 0;
    while let Some(header) = data.get(at..at + 4) {
        let mut length = [0; 4];
        length.copy_from_slice(header);
        let end = at + 4 + u32::from_le_bytes(length) as usize;
        let Some(body) = data.get(at + 4..end) else {
            break;
        };
        let Ok(record) = minicbor::decode::<ThreadRecord>(body) else {
            break;
        };
        if records
            .last()
            .is_some_and(|last: &ThreadRecord| last.seq >= record.seq)
        {
            break;
        }
        records.push(record);
        at = end;
    }
    (records, at)
}
