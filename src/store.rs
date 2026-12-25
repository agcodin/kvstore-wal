use crate::reader::LogReader;
use crate::record::{self, Decoded, Op};
use crate::storage::{FileStorage, LogFile, Storage};
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// Key or value too large for one record.
    TooLarge,
    /// A failed write could not be rolled back, so the log may hold a partial
    /// record. Writes are refused until the store is reopened and recovery
    /// cuts the log back to its last valid record.
    Poisoned,
    /// The log is damaged in the middle and nothing in it has been changed. See
    /// [`OnCorruption`].
    Corrupt(Corruption),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::TooLarge => write!(f, "record too large"),
            Error::Poisoned => write!(f, "store poisoned by a failed write; reopen it"),
            Error::Corrupt(c) => write!(f, "{c}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPolicy {
    /// fsync after every write. A returned `Ok` means the write is durable.
    Always,
    /// Never fsync on write. Call [`Store::sync`] yourself.
    Manual,
}

/// A damaged stretch of log with valid records behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Corruption {
    /// Where the first bad record starts. Everything before it is intact.
    pub offset: u64,
    /// Where the next valid record starts.
    pub next_valid: u64,
    /// Valid records in a row from `next_valid`. There may be more further on.
    pub records_after: usize,
    pub log_bytes: u64,
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "log is corrupt at byte {} of {}, with at least {} valid records after it, from byte {}",
            self.offset, self.log_bytes, self.records_after, self.next_valid
        )
    }
}

/// What to do when a bad record has valid ones behind it.
///
/// With `SyncPolicy::Always` a crash can only damage the last record, because
/// each one is synced before the next is written. A valid record behind a bad
/// one therefore means that acknowledged data was damaged. Skipping the bad
/// record is not offered. It may have been the newest value of a key or its
/// deletion, and the store would then return an older value as if it were
/// current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCorruption {
    /// Fail with [`Error::Corrupt`] and leave the log as it is.
    Refuse,
    /// Go back to the state before the bad record and cut off the rest for good.
    /// [`Recovery::corruption`] says what was found.
    ///
    /// Suits `SyncPolicy::Manual`, where a power loss can lose one unsynced
    /// record and keep a later one, so a gap does not imply damage.
    DiscardTail,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub sync: SyncPolicy,
    /// Compact automatically when the log is at least this big and more than
    /// twice the size of the live data. `None` disables it.
    pub auto_compact_min_bytes: Option<u64>,
    /// Recovery and compaction read and write the log this many bytes at a
    /// time. A record that is larger than this still needs its own size.
    pub io_buffer_bytes: usize,
    pub on_corruption: OnCorruption,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            sync: SyncPolicy::Always,
            auto_compact_min_bytes: Some(4 << 20),
            io_buffer_bytes: 256 << 10,
            on_corruption: OnCorruption::Refuse,
        }
    }
}

/// What recovery found when the log was opened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    pub records: usize,
    pub valid_bytes: u64,
    /// Bytes after the last valid record that were cut off.
    pub discarded_bytes: u64,
    /// Set if the discarded bytes held valid records. `None` with a non-zero
    /// `discarded_bytes` is what a torn last write looks like.
    pub corruption: Option<Corruption>,
}

pub struct Store<S: Storage = FileStorage> {
    storage: S,
    file: S::File,
    index: BTreeMap<Vec<u8>, Vec<u8>>,
    opts: Options,
    log_len: u64,
    live_bytes: u64,
    recovery: Recovery,
    poisoned: bool,
}

impl Store<FileStorage> {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(FileStorage::open(path)?, Options::default())
    }
}

impl<S: Storage> Store<S> {
    pub fn open_with(mut storage: S, opts: Options) -> Result<Self> {
        // A compaction that crashed before its rename leaves this behind.
        let _ = storage.remove_temp();
        let mut file = storage.open_log()?;
        // Syncing a new log does not make its name durable. Without this a power
        // loss can take the whole file, with every write acknowledged so far.
        storage.sync_dir()?;
        // If only the process died, the page cache may hold records that never
        // reached the disk. Make them durable before anyone can read them.
        file.sync()?;
        let mut log = LogReader::new(&mut file, opts.io_buffer_bytes)?;
        let mut index = BTreeMap::new();
        let mut live_bytes = 0u64;
        let mut pos = 0u64;
        let mut records = 0usize;
        while pos < log.end() {
            let Decoded::Record(op, n) = log.record_at(pos)? else {
                break;
            };
            apply(&mut index, &mut live_bytes, op);
            pos += n as u64;
            records += 1;
        }
        let discarded = log.end() - pos;
        let mut corruption = None;
        if discarded > 0 {
            if let Some((next_valid, records_after)) = log.find_records(pos + 1)? {
                let c = Corruption {
                    offset: pos,
                    next_valid,
                    records_after,
                    log_bytes: log.end(),
                };
                if opts.on_corruption == OnCorruption::Refuse {
                    return Err(Error::Corrupt(c));
                }
                corruption = Some(c);
            }
            file.truncate(pos)?;
            file.sync()?;
        }
        Ok(Store {
            storage,
            file,
            index,
            opts,
            log_len: pos,
            live_bytes,
            poisoned: false,
            recovery: Recovery {
                records,
                valid_bytes: pos,
                discarded_bytes: discarded,
                corruption,
            },
        })
    }

    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.index.get(key).map(|v| v.as_slice())
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn log_len(&self) -> u64 {
        self.log_len
    }

    /// True once writes are refused with [`Error::Poisoned`]. Reads still work.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Entries whose key starts with `prefix`, in key order.
    pub fn scan_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
    ) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + 'a {
        self.index
            .range::<[u8], _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            ))
            .take_while(move |(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if 1 + 4 + key.len() + value.len() > record::MAX_PAYLOAD {
            return Err(Error::TooLarge);
        }
        let mut rec = Vec::with_capacity(record::put_len(key, value));
        record::encode_put(key, value, &mut rec);
        self.append(&rec)?;
        let op = Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        };
        apply(&mut self.index, &mut self.live_bytes, op);
        self.maybe_compact();
        Ok(())
    }

    /// Returns whether the key existed. Deleting a missing key writes nothing.
    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        if !self.index.contains_key(key) {
            return Ok(false);
        }
        let mut rec = Vec::new();
        record::encode_delete(key, &mut rec);
        self.append(&rec)?;
        let op = Op::Delete { key: key.to_vec() };
        apply(&mut self.index, &mut self.live_bytes, op);
        self.maybe_compact();
        Ok(true)
    }

    pub fn sync(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if let Err(e) = self.file.sync() {
            // The kernel may have dropped the unsynced pages and marked them
            // clean, so a later sync could succeed without writing them.
            self.poisoned = true;
            return Err(e.into());
        }
        Ok(())
    }

    /// Rewrite the log as one put per live key.
    pub fn compact(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let chunk = self.opts.io_buffer_bytes;
        let mut tmp = self.storage.create_temp()?;
        let mut buf = Vec::with_capacity(chunk);
        for (k, v) in &self.index {
            if !buf.is_empty() && buf.len() + record::put_len(k, v) > chunk {
                tmp.append(&buf)?;
                buf.clear();
            }
            record::encode_put(k, v, &mut buf);
        }
        tmp.append(&buf)?;
        tmp.sync()?;
        self.storage.rename_temp()?;
        // The rename has happened, so the old file has no name and nothing
        // written to it would be found again.
        self.file = tmp;
        self.log_len = self.live_bytes;
        if let Err(e) = self.storage.sync_dir() {
            // A power loss may still bring the old log back, without any write
            // made to the new one. Opening the store syncs the directory first.
            self.poisoned = true;
            return Err(e.into());
        }
        Ok(())
    }

    fn append(&mut self, rec: &[u8]) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let written = self.file.append(rec).and_then(|()| {
            if self.opts.sync == SyncPolicy::Always {
                self.file.sync()
            } else {
                Ok(())
            }
        });
        if let Err(e) = written {
            // The log may now end in a partial record, or a complete one that
            // was never confirmed. Anything appended after it would sit behind
            // bytes that recovery stops at, or would revive this failed write.
            // Cut back to the last confirmed length before accepting more.
            let rolled_back = self
                .file
                .truncate(self.log_len)
                .and_then(|()| self.file.sync());
            if rolled_back.is_err() {
                self.poisoned = true;
            }
            return Err(e.into());
        }
        self.log_len += rec.len() as u64;
        Ok(())
    }

    fn maybe_compact(&mut self) {
        if let Some(min) = self.opts.auto_compact_min_bytes {
            if self.log_len >= min && self.log_len > 2 * self.live_bytes {
                // The write that triggered this is already durable, so a failed
                // compaction only costs space.
                let _ = self.compact();
            }
        }
    }
}

fn apply(index: &mut BTreeMap<Vec<u8>, Vec<u8>>, live_bytes: &mut u64, op: Op) {
    match op {
        Op::Put { key, value } => {
            *live_bytes += record::put_len(&key, &value) as u64;
            if let Some(old) = index.insert(key.clone(), value) {
                *live_bytes -= record::put_len(&key, &old) as u64;
            }
        }
        Op::Delete { key } => {
            if let Some(old) = index.remove(&key) {
                *live_bytes -= record::put_len(&key, &old) as u64;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimDisk;

    fn opts() -> Options {
        Options {
            sync: SyncPolicy::Always,
            auto_compact_min_bytes: None,
            ..Options::default()
        }
    }

    #[test]
    fn put_get_delete() {
        let mut s = Store::open_with(SimDisk::new(1), opts()).unwrap();
        assert_eq!(s.get(b"a"), None);
        s.put(b"a", b"1").unwrap();
        s.put(b"a", b"2").unwrap();
        assert_eq!(s.get(b"a"), Some(&b"2"[..]));
        assert!(s.delete(b"a").unwrap());
        assert!(!s.delete(b"a").unwrap());
        assert_eq!(s.get(b"a"), None);
    }

    #[test]
    fn scan_prefix_is_ordered_and_bounded() {
        let mut s = Store::open_with(SimDisk::new(1), opts()).unwrap();
        for k in ["ab", "aa", "b", "abc", "a", "ac"] {
            s.put(k.as_bytes(), b"v").unwrap();
        }
        let got: Vec<_> = s.scan_prefix(b"ab").map(|(k, _)| k.to_vec()).collect();
        assert_eq!(got, vec![b"ab".to_vec(), b"abc".to_vec()]);
        assert_eq!(s.scan_prefix(b"").count(), 6);
        assert_eq!(s.scan_prefix(b"zz").count(), 0);
    }

    #[test]
    fn reopen_replays_log() {
        let disk = SimDisk::new(1);
        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        s.put(b"a", b"1").unwrap();
        s.put(b"b", b"2").unwrap();
        s.delete(b"a").unwrap();
        drop(s);
        let s = Store::open_with(disk, opts()).unwrap();
        assert_eq!(s.get(b"a"), None);
        assert_eq!(s.get(b"b"), Some(&b"2"[..]));
        assert_eq!(s.recovery().records, 3);
        assert_eq!(s.recovery().discarded_bytes, 0);
    }

    #[test]
    fn compaction_shrinks_log_and_preserves_state() {
        let disk = SimDisk::new(1);
        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        for i in 0..100 {
            s.put(b"hot", format!("v{i}").as_bytes()).unwrap();
        }
        s.put(b"cold", b"x").unwrap();
        let before = s.log_len();
        s.compact().unwrap();
        assert!(s.log_len() < before / 10);
        s.put(b"after", b"y").unwrap();
        drop(s);
        let s = Store::open_with(disk, opts()).unwrap();
        assert_eq!(s.get(b"hot"), Some(&b"v99"[..]));
        assert_eq!(s.get(b"cold"), Some(&b"x"[..]));
        assert_eq!(s.get(b"after"), Some(&b"y"[..]));
        assert_eq!(s.len(), 3);
    }

    #[test]
    fn auto_compaction_triggers() {
        let o = Options {
            sync: SyncPolicy::Always,
            auto_compact_min_bytes: Some(512),
            ..Options::default()
        };
        let mut s = Store::open_with(SimDisk::new(1), o).unwrap();
        for i in 0..200 {
            s.put(b"k", format!("value-{i}").as_bytes()).unwrap();
        }
        assert!(s.log_len() < 2048, "log_len={}", s.log_len());
    }

    #[test]
    fn torn_tail_is_cut_and_new_writes_survive() {
        let disk = SimDisk::new(1);
        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        s.put(b"a", b"1").unwrap();
        drop(s);
        // Append half a record by hand.
        let mut rec = Vec::new();
        record::encode_put(b"b", b"2", &mut rec);
        let mut f = disk.clone().open_log().unwrap();
        f.append(&rec[..rec.len() - 3]).unwrap();
        f.sync().unwrap();

        let mut s = Store::open_with(disk.clone(), opts()).unwrap();
        assert_eq!(s.recovery().discarded_bytes as usize, rec.len() - 3);
        assert_eq!(s.get(b"b"), None);
        s.put(b"c", b"3").unwrap();
        drop(s);
        let s = Store::open_with(disk, opts()).unwrap();
        assert_eq!(s.get(b"a"), Some(&b"1"[..]));
        assert_eq!(s.get(b"c"), Some(&b"3"[..]));
    }

    #[test]
    fn oversized_record_rejected() {
        let mut s = Store::open_with(SimDisk::new(1), opts()).unwrap();
        let big = vec![0u8; record::MAX_PAYLOAD];
        assert!(matches!(s.put(b"k", &big), Err(Error::TooLarge)));
    }
}
