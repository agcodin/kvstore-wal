//! Reads a log front to back through a window that holds about one buffer, or
//! one record if that is larger, however long the log is.

use crate::record::{self, Decoded};
use crate::storage::LogFile;
use std::io;

pub(crate) struct LogReader<'a, F> {
    file: &'a mut F,
    end: u64,
    /// Bytes read per call. Longer records are still read whole.
    chunk: usize,
    buf: Vec<u8>,
    /// File offset of `buf[0]`.
    start: u64,
}

impl<'a, F: LogFile> LogReader<'a, F> {
    pub fn new(file: &'a mut F, chunk: usize) -> io::Result<Self> {
        let end = file.size()?;
        Ok(LogReader {
            file,
            end,
            chunk,
            buf: Vec::new(),
            start: 0,
        })
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    /// Up to `n` bytes at `at`, fewer only at the end of the log. Offsets must
    /// not go backwards, since everything before `at` may be dropped.
    fn peek(&mut self, at: u64, n: usize) -> io::Result<&[u8]> {
        debug_assert!(self.start <= at && at <= self.end);
        let left = self.end - at;
        let n = left.min(n as u64) as usize;
        let mut from = (at - self.start) as usize;
        if from + n > self.buf.len() {
            self.buf.drain(..from.min(self.buf.len()));
            self.start = at;
            from = 0;
            let have = self.buf.len();
            // Growing by at least what is kept bounds the cost of moving it.
            let want = n.max(self.chunk).max(2 * have);
            self.buf.resize(left.min(want as u64) as usize, 0);
            self.file.read_at(at + have as u64, &mut self.buf[have..])?;
        }
        Ok(&self.buf[from..from + n])
    }

    /// Decode the record at `at`.
    pub fn record_at(&mut self, at: u64) -> io::Result<Decoded> {
        let len = record::claimed_len(self.peek(at, record::HEADER_LEN)?);
        Ok(record::decode(
            self.peek(at, len.unwrap_or(record::HEADER_LEN))?,
        ))
    }

    /// Look for valid records from `from` on, at any offset, and return where
    /// the first one starts and how many follow each other from there.
    ///
    /// Each candidate has to look like a record before its checksum is
    /// computed, so this is close to linear on ordinary data. Data made to look
    /// like record headers can make it slow, and it only runs on a damaged log.
    pub fn find_records(&mut self, from: u64) -> io::Result<Option<(u64, usize)>> {
        for at in from..self.end {
            let left = self.end - at;
            let head = self.peek(at, record::HEAD_LEN)?;
            if !record::looks_like_record(head, left) {
                continue;
            }
            let (mut pos, mut count) = (at, 0);
            while let Decoded::Record(_, n) = self.record_at(pos)? {
                pos += n as u64;
                count += 1;
            }
            if count > 0 {
                return Ok(Some((at, count)));
            }
        }
        Ok(None)
    }
}
