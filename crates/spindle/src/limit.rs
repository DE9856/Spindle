//! An output file that refuses to grow past a byte limit (free space minus the margin),
//! failing with `StorageFull` so engines report `out_of_space` before the disk is full.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

/// Queue background writeback after this many new bytes.
const WRITEBACK_EVERY: u64 = 16 * 1024 * 1024;

pub struct LimitedOutput {
    file: File,
    pos: u64,
    len: u64,
    limit: u64,
    /// File size up to which writeback was already started.
    flushed: u64,
}

impl LimitedOutput {
    pub fn new(file: File, limit: u64) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(LimitedOutput { file, pos: 0, len, limit, flushed: len })
    }
}

impl Write for LimitedOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // The limit is on the file's size, so rewriting earlier bytes (MP4 moov, WAV header)
        // costs nothing.
        let end = self.pos.saturating_add(buf.len() as u64);
        if end > self.len && end > self.limit {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "free-space margin reached"));
        }
        let n = self.file.write(buf)?;
        self.pos += n as u64;
        self.len = self.len.max(self.pos);
        if self.len - self.flushed >= WRITEBACK_EVERY {
            spindle_platform::start_writeback(&self.file, self.flushed, self.len - self.flushed);
            self.flushed = self.len;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Read for LimitedOutput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for LimitedOutput {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.file.seek(to)?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_at_the_limit_but_allows_rewrites() {
        let f = tempfile::tempfile().unwrap();
        let mut o = LimitedOutput::new(f, 10).unwrap();
        o.write_all(b"0123456789").unwrap();
        assert_eq!(o.write(b"x").unwrap_err().kind(), io::ErrorKind::StorageFull);
        o.seek(SeekFrom::Start(2)).unwrap();
        o.write_all(b"ab").unwrap(); // patching inside the file is fine
        o.seek(SeekFrom::Start(0)).unwrap();
        let mut back = String::new();
        o.read_to_string(&mut back).unwrap();
        assert_eq!(back, "01ab456789");
    }
}
