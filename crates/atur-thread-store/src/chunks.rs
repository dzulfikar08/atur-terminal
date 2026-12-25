//! Sealed chunks: zstd frames in `chunks`, located by the entries of `index`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

use minicbor::Decoder;
use muxy_protocol::ThreadRecord;

/// Sealing is rare (once a turn) and opening reads only the tail, so the
/// slow, small setting pays: 11% smaller than level 3 on real threads.
const LEVEL: i32 = 19;
const ENTRY: usize = 32;
const COMPACTED: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The first and last record numbers the chunk covered when it was
    /// sealed, merged ones included.
    pub(crate) first: u64,
    pub(crate) last: u64,
    offset: u64,
    length: u32,
    count: u16,
    /// Sealing merged records away, so numbers inside the chunk are missing.
    pub(crate) compacted: bool,
}

impl Entry {
    fn to_bytes(self) -> [u8; ENTRY] {
        let mut bytes = [0; ENTRY];
        bytes[0..8].copy_from_slice(&self.first.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.last.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.offset.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.length.to_le_bytes());
        bytes[28..30].copy_from_slice(&self.count.to_le_bytes());
        let flags = if self.compacted { COMPACTED } else { 0 };
        bytes[30..32].copy_from_slice(&flags.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        let u64_at = |at: usize| {
            let mut b = [0; 8];
            b.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(b)
        };
        let mut length = [0; 4];
        length.copy_from_slice(&bytes[24..28]);
        let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        Self {
            first: u64_at(0),
            last: u64_at(8),
            offset: u64_at(16),
            length: u32::from_le_bytes(length),
            count: u16_at(28),
            compacted: u16_at(30) & COMPACTED != 0,
        }
    }

    fn end(&self) -> u64 {
        self.offset + u64::from(self.length)
    }
}

/// A chunk compressed and ready to save: `records` that covered
/// `first..=last` before they were merged.
#[derive(Debug)]
pub(crate) struct Compressed {
    pub(crate) first: u64,
    pub(crate) last: u64,
    compacted: bool,
    count: u16,
    frame: Vec<u8>,
}

/// Compresses a chunk. Slow at this level, so done without holding the log.
pub(crate) fn compress(
    records: &[ThreadRecord],
    first: u64,
    last: u64,
    compacted: bool,
) -> io::Result<Compressed> {
    let mut raw = Vec::new();
    for record in records {
        minicbor::encode(record, &mut raw).map_err(io::Error::other)?;
    }
    let mut compressor = zstd::bulk::Compressor::new(LEVEL)?;
    compressor.include_checksum(true)?;
    let frame = compressor.compress(&raw)?;
    Ok(Compressed {
        first,
        last,
        compacted,
        count: u16::try_from(records.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "chunk too large"))?,
        frame,
    })
}

#[derive(Debug)]
pub(crate) struct Chunks {
    data: File,
    index: File,
    entries: Vec<Entry>,
}

impl Chunks {
    /// Opens both files and drops what follows the last whole chunk: an index
    /// entry without its chunk, or a chunk without its entry.
    pub(crate) fn open(directory: &Path) -> io::Result<Self> {
        let options = || {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            options
        };
        let mut data_file = options().open(directory.join("chunks"))?;
        let mut index = options().open(directory.join("index"))?;
        let chunks_length = data_file.metadata()?.len();
        let mut data = Vec::new();
        index.read_to_end(&mut data)?;

        let mut entries: Vec<Entry> = Vec::with_capacity(data.len() / ENTRY);
        for bytes in data.as_chunks::<ENTRY>().0 {
            let entry = Entry::from_bytes(bytes);
            let after_previous = entries
                .last()
                .map_or(entry.offset == 0 && entry.first >= 1, |previous| {
                    entry.offset == previous.end() && entry.first > previous.last
                });
            if !after_previous
                || entry.first > entry.last
                || entry.count == 0
                || entry.end() > chunks_length
            {
                break;
            }
            entries.push(entry);
        }
        let index_length = (entries.len() * ENTRY) as u64;
        if index_length != data.len() as u64 {
            log::warn!(
                "thread index {}: dropped {} bytes after the last whole chunk",
                directory.display(),
                data.len() as u64 - index_length
            );
            index.set_len(index_length)?;
        }
        let end = entries.last().map_or(0, Entry::end);
        if end != chunks_length {
            data_file.set_len(end)?;
        }
        index.seek(SeekFrom::End(0))?;
        data_file.seek(SeekFrom::End(0))?;
        Ok(Self {
            data: data_file,
            index,
            entries,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn entry(&self, index: usize) -> Entry {
        self.entries[index]
    }

    /// The first chunk that covers a record above `seq`.
    pub(crate) fn first_ending_after(&self, seq: u64) -> usize {
        self.entries.partition_point(|entry| entry.last <= seq)
    }

    pub(crate) fn last_seq(&self) -> u64 {
        self.entries.last().map_or(0, |entry| entry.last)
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.entries.last().map_or(0, Entry::end) + (self.entries.len() * ENTRY) as u64
    }

    /// Saves a compressed chunk after the last one.
    pub(crate) fn append(&mut self, chunk: &Compressed) -> io::Result<()> {
        if chunk.first <= self.last_seq() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "chunk overlaps the chunks before it",
            ));
        }
        let too_large = || io::Error::new(io::ErrorKind::InvalidInput, "chunk too large");
        let entry = Entry {
            first: chunk.first,
            last: chunk.last,
            offset: self.entries.last().map_or(0, Entry::end),
            length: u32::try_from(chunk.frame.len()).map_err(|_| too_large())?,
            count: chunk.count,
            compacted: chunk.compacted,
        };
        // Written at the entry's offset, and cut back on failure, so a
        // partial write never shifts the chunks after it.
        if let Err(error) = self
            .data
            .write_all_at(&chunk.frame, entry.offset)
            .and_then(|()| self.data.sync_data())
        {
            let _ = self.data.set_len(entry.offset);
            return Err(error);
        }
        let at = (self.entries.len() * ENTRY) as u64;
        if let Err(error) = self
            .index
            .write_all_at(&entry.to_bytes(), at)
            .and_then(|()| self.index.sync_data())
        {
            let _ = self.index.set_len(at);
            return Err(error);
        }
        self.entries.push(entry);
        Ok(())
    }

    /// The records of a chunk, in order.
    pub(crate) fn read(&self, index: usize) -> io::Result<Vec<ThreadRecord>> {
        let entry = self.entries[index];
        let mut frame = vec![0; entry.length as usize];
        self.data.read_exact_at(&mut frame, entry.offset)?;
        let raw = zstd::stream::decode_all(frame.as_slice())?;
        let mut decoder = Decoder::new(&raw);
        let mut records = Vec::with_capacity(usize::from(entry.count));
        while decoder.position() < raw.len() {
            records.push(
                decoder
                    .decode::<ThreadRecord>()
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            );
        }
        Ok(records)
    }
}

/// When the newest record of the last sealed chunk happened, read without
/// changing any file; `None` for no chunk or an unreadable one.
pub(crate) fn last_time(directory: &Path) -> Option<u64> {
    let index = std::fs::read(directory.join("index")).ok()?;
    let bytes = index.as_chunks::<ENTRY>().0.iter().last()?;
    let entry = Entry::from_bytes(bytes);
    let data = File::open(directory.join("chunks")).ok()?;
    let mut frame = vec![0; entry.length as usize];
    data.read_exact_at(&mut frame, entry.offset).ok()?;
    let raw = zstd::stream::decode_all(frame.as_slice()).ok()?;
    let mut decoder = Decoder::new(&raw);
    let mut newest = None;
    while decoder.position() < raw.len() {
        let Ok(record) = decoder.decode::<ThreadRecord>() else {
            break;
        };
        newest = newest.max(Some(record.time));
    }
    newest
}
