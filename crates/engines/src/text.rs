//! Text inputs for document engines (CSV, TXT, Markdown): pick the encoding from the start of
//! the file and decode to UTF-8 as a stream. UTF-8 (BOM optional) and UTF-16 (BOM) are named
//! by their bytes; anything that isn't valid UTF-8 is read as Windows-1252, what Excel and
//! Notepad write on Western Windows. Invalid sequences become U+FFFD, never an error.

use encoding_rs::{CoderResult, Decoder, Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use std::io::{self, Read};

/// How much of the file [`sniff`] should see.
pub const SNIFF_LEN: usize = 64 * 1024;

/// The encoding of a text file that starts with `head`.
pub fn sniff(head: &[u8]) -> &'static Encoding {
    if head.starts_with(b"\xEF\xBB\xBF") {
        return UTF_8;
    }
    if head.starts_with(b"\xFF\xFE") {
        return UTF_16LE;
    }
    if head.starts_with(b"\xFE\xFF") {
        return UTF_16BE;
    }
    match std::str::from_utf8(head) {
        Ok(_) => UTF_8,
        // A code point cut off by the end of the sample is still UTF-8.
        Err(e) if e.error_len().is_none() => UTF_8,
        Err(_) => WINDOWS_1252,
    }
}

/// Decode `head` (a sample, maybe cut mid-character) for sniffing delimiters and the like.
pub fn decode_sample(head: &[u8], encoding: &'static Encoding) -> String {
    encoding.decode_with_bom_removal(head).0.into_owned()
}

/// Reads `inner` in `encoding`, yields UTF-8 (BOM removed).
pub struct DecodeReader<R> {
    inner: R,
    decoder: Decoder,
    input: Box<[u8]>,
    in_pos: usize,
    in_len: usize,
    eof: bool,
    done: bool,
    out: Box<[u8]>,
    out_pos: usize,
    out_len: usize,
}

impl<R: Read> DecodeReader<R> {
    pub fn new(inner: R, encoding: &'static Encoding) -> Self {
        DecodeReader {
            inner,
            decoder: encoding.new_decoder_with_bom_removal(),
            input: vec![0; 32 * 1024].into_boxed_slice(),
            in_pos: 0,
            in_len: 0,
            eof: false,
            done: false,
            // UTF-8 can take 3 bytes per UTF-16 unit / Windows-1252 byte: room for a full refill.
            out: vec![0; 128 * 1024].into_boxed_slice(),
            out_pos: 0,
            out_len: 0,
        }
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }
}

impl<R: Read> Read for DecodeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.out_pos < self.out_len {
                let n = buf.len().min(self.out_len - self.out_pos);
                buf[..n].copy_from_slice(&self.out[self.out_pos..self.out_pos + n]);
                self.out_pos += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            if self.in_pos == self.in_len && !self.eof {
                let n = self.inner.read(&mut self.input)?;
                (self.in_pos, self.in_len, self.eof) = (0, n, n == 0);
            }
            let src = &self.input[self.in_pos..self.in_len];
            let (result, read, written, _) = self.decoder.decode_to_utf8(src, &mut self.out, self.eof);
            self.in_pos += read;
            (self.out_pos, self.out_len) = (0, written);
            if self.eof && result == CoderResult::InputEmpty {
                self.done = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(bytes: &[u8]) -> String {
        let enc = sniff(bytes);
        let mut s = String::new();
        DecodeReader::new(bytes, enc).read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn encodings_by_bytes() {
        assert_eq!(decode_all(b"a,b\r\n"), "a,b\r\n");
        assert_eq!(decode_all("\u{feff}héllo".as_bytes()), "héllo");
        assert_eq!(decode_all(b"Caf\xE9;Stra\xDFe"), "Café;Straße");
        assert_eq!(decode_all(b"\x80 euro"), "€ euro");
        let utf16le: Vec<u8> = "\u{feff}हिंदी,1".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_all(&utf16le), "हिंदी,1");
        let utf16be: Vec<u8> = "\u{feff}x;y".encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(decode_all(&utf16be), "x;y");
    }

    #[test]
    fn long_input_across_buffers() {
        // Multi-byte characters straddling the 32 KB input buffer boundary.
        let text = "ड".repeat(40_000);
        assert_eq!(decode_all(text.as_bytes()), text);
        let latin: Vec<u8> = std::iter::repeat_n(0xE9u8, 100_000).collect();
        assert_eq!(decode_all(&latin), "é".repeat(100_000));
    }

    #[test]
    fn utf16_cut_odd_byte_is_replaced_not_an_error() {
        assert_eq!(decode_all(b"\xFF\xFEa\0b"), "a\u{fffd}");
    }
}
