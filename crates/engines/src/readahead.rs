//! Read-ahead for engine inputs: a background thread owns the file and reads the next chunks
//! while the engine works on the current one, overlapping disk reads with demuxing/muxing
//! (what the `ffmpeg` CLI gets from its separate demux thread).
//!
//! Seeks go to the thread as requests; chunks read before a seek are discarded. Position
//! queries and seeks inside the current chunk are answered locally.

use crate::Input;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread::JoinHandle;

const CHUNK: usize = 1024 * 1024;
/// Chunks buffered ahead (8 MiB).
const AHEAD: usize = 8;

enum Req {
    Seek(u64),
}

enum Msg {
    Chunk(io::Result<Vec<u8>>),
    Seeked(io::Result<u64>),
}

pub struct ReadAhead {
    req: Option<SyncSender<Req>>,
    msgs: Option<Receiver<Msg>>,
    thread: Option<JoinHandle<()>>,
    cur: Vec<u8>,
    cur_pos: usize,
    /// Logical position of the next byte `read` returns.
    pos: u64,
    len: u64,
    eof: bool,
}

fn worker(mut input: Box<dyn Input>, req: Receiver<Req>, msgs: SyncSender<Msg>) {
    let mut eof = false;
    loop {
        let r = if eof {
            match req.recv() {
                Ok(r) => Some(r),
                Err(_) => return,
            }
        } else {
            match req.try_recv() {
                Ok(r) => Some(r),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        };
        if let Some(Req::Seek(to)) = r {
            let res = input.seek(SeekFrom::Start(to));
            eof = false;
            if msgs.send(Msg::Seeked(res)).is_err() {
                return;
            }
            continue;
        }
        let mut buf = vec![0u8; CHUNK];
        let res = loop {
            match input.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => break other,
            }
        };
        let msg = match res {
            Ok(n) => {
                eof = n == 0;
                buf.truncate(n);
                Msg::Chunk(Ok(buf))
            }
            Err(e) => {
                eof = true;
                Msg::Chunk(Err(e))
            }
        };
        if msgs.send(msg).is_err() {
            return;
        }
    }
}

impl ReadAhead {
    pub fn new(mut input: Box<dyn Input>) -> io::Result<Self> {
        let len = input.seek(SeekFrom::End(0))?;
        input.seek(SeekFrom::Start(0))?;
        let (req_tx, req_rx) = sync_channel(1);
        let (msg_tx, msg_rx) = sync_channel(AHEAD);
        let thread = std::thread::Builder::new()
            .name("spindle-readahead".into())
            .spawn(move || worker(input, req_rx, msg_tx))?;
        Ok(ReadAhead {
            req: Some(req_tx),
            msgs: Some(msg_rx),
            thread: Some(thread),
            cur: Vec::new(),
            cur_pos: 0,
            pos: 0,
            len,
            eof: false,
        })
    }

    /// File length at open (FFmpeg asks for it often; answered without I/O).
    pub fn len(&self) -> u64 {
        self.len
    }

    fn msgs(&self) -> &Receiver<Msg> {
        self.msgs.as_ref().expect("alive until drop")
    }

    fn gone() -> io::Error {
        io::Error::other("read-ahead thread stopped")
    }
}

impl Read for ReadAhead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.cur_pos >= self.cur.len() {
            if self.eof || out.is_empty() {
                return Ok(0);
            }
            match self.msgs().recv().map_err(|_| Self::gone())? {
                Msg::Chunk(Ok(v)) if v.is_empty() => self.eof = true,
                Msg::Chunk(Ok(v)) => {
                    self.cur = v;
                    self.cur_pos = 0;
                }
                Msg::Chunk(Err(e)) => {
                    self.eof = true;
                    return Err(e);
                }
                Msg::Seeked(_) => {} // stale reply; can't happen outside `seek`
            }
        }
        let n = out.len().min(self.cur.len() - self.cur_pos);
        out[..n].copy_from_slice(&self.cur[self.cur_pos..self.cur_pos + n]);
        self.cur_pos += n;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ReadAhead {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?;
        // Inside the current chunk: just move within it.
        let chunk_start = self.pos - self.cur_pos as u64;
        if target >= chunk_start && target <= chunk_start + self.cur.len() as u64 && !self.cur.is_empty() {
            self.cur_pos = (target - chunk_start) as usize;
            self.pos = target;
            return Ok(target);
        }
        if target == self.pos && self.cur_pos >= self.cur.len() && !self.eof {
            return Ok(target); // nothing buffered here yet; the next chunk starts at `pos`
        }
        self.req.as_ref().expect("alive until drop").send(Req::Seek(target)).map_err(|_| Self::gone())?;
        // Chunks read before the seek are stale: drop them until the reply.
        let res = loop {
            match self.msgs().recv().map_err(|_| Self::gone())? {
                Msg::Seeked(r) => break r,
                Msg::Chunk(_) => {}
            }
        };
        self.cur.clear();
        self.cur_pos = 0;
        self.eof = false;
        self.pos = res?;
        Ok(self.pos)
    }
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        // Closing both channels unblocks the thread wherever it waits; then reap it.
        drop(self.req.take());
        drop(self.msgs.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn reads_everything_in_order() {
        let d = data(3 * CHUNK + 12345);
        let mut r = ReadAhead::new(Box::new(Cursor::new(d.clone()))).unwrap();
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, d);
        assert_eq!(r.len(), d.len() as u64);
        assert_eq!(r.read(&mut [0; 10]).unwrap(), 0);
    }

    #[test]
    fn seeks_anywhere_and_after_eof() {
        let d = data(5 * CHUNK + 77);
        let mut r = ReadAhead::new(Box::new(Cursor::new(d.clone()))).unwrap();
        let mut buf = vec![0u8; 1000];
        for &at in &[0u64, 10, (2 * CHUNK + 5) as u64, 3, (5 * CHUNK) as u64, 100, 999_999] {
            assert_eq!(r.seek(SeekFrom::Start(at)).unwrap(), at);
            let n = r.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], &d[at as usize..at as usize + n], "at {at}");
            assert_eq!(r.stream_position().unwrap(), at + n as u64);
        }
        assert_eq!(r.seek(SeekFrom::End(-10)).unwrap(), d.len() as u64 - 10);
        let mut tail = Vec::new();
        r.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, &d[d.len() - 10..]);
        // After EOF, seeking back works.
        r.seek(SeekFrom::Start(1)).unwrap();
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        assert_eq!(all, &d[1..]);
        assert!(r.seek(SeekFrom::Current(-(d.len() as i64) - 5)).is_err());
    }

    #[test]
    fn short_seeks_stay_local() {
        let d = data(2 * CHUNK);
        let mut r = ReadAhead::new(Box::new(Cursor::new(d.clone()))).unwrap();
        let mut b = [0u8; 100];
        r.read_exact(&mut b).unwrap();
        r.seek(SeekFrom::Current(-50)).unwrap();
        r.read_exact(&mut b).unwrap();
        assert_eq!(&b[..], &d[50..150]);
    }
}
