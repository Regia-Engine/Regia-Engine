// SPDX-License-Identifier: MPL-2.0
//! When a failed read moved the reader and the seek back to the read's offset fails too, the
//! retry must not read again from wherever the reader is: a swallowed seek error would let the
//! retry fill the buffer from a shifted offset and the demuxer parse the wrong bytes.

use std::io::{self, Read, Seek, SeekFrom};

use regia_media::ebml::Source;

/// Bytes `0..=255` whose read at `split` returns two bytes and then fails once (so `read_exact`
/// leaves the reader two bytes on), and whose next seek fails once.
struct ShiftingReader {
    data: Vec<u8>,
    pos: u64,
    split: u64,
    read_failures: u32,
    seek_failures: u32,
    armed: bool,
}

impl Read for ShiftingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.armed && self.pos == self.split {
            // First visit: hand out two bytes, the next call fails.
            let n = buf.len().min(2);
            let start = self.pos as usize;
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            self.pos += n as u64;
            self.armed = false;
            self.read_failures = 1;
            return Ok(n);
        }
        if self.read_failures > 0 {
            self.read_failures -= 1;
            self.seek_failures = 1;
            return Err(io::Error::other("injected failure after a partial read"));
        }
        let start = (self.pos as usize).min(self.data.len());
        let n = buf.len().min(self.data.len() - start);
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ShiftingReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        if self.seek_failures > 0 {
            self.seek_failures -= 1;
            return Err(io::Error::other("injected seek failure"));
        }
        self.pos = match from {
            SeekFrom::Start(p) => p,
            SeekFrom::End(d) => (self.data.len() as i64 + d).max(0) as u64,
            SeekFrom::Current(d) => (self.pos as i64 + d).max(0) as u64,
        };
        Ok(self.pos)
    }
}

/// A read that fails part-way and whose seek back fails is `io_failed` at once: the source never
/// hands out bytes from a shifted offset.
#[test]
fn a_failed_seek_back_after_a_partial_read_is_io_failed_not_shifted_bytes() {
    let reader = ShiftingReader {
        data: (0..=255u8).collect(),
        pos: 0,
        split: 8,
        read_failures: 0,
        seek_failures: 0,
        armed: true,
    };
    let mut source = Source::new(reader).expect("an in-memory source opens");
    assert_eq!(
        source.read_vec(8).expect("the first eight bytes"),
        (0..8).collect::<Vec<u8>>()
    );
    match source.read_vec(4) {
        Ok(bytes) => panic!(
            "the retry read from a shifted offset: got {bytes:?}, the bytes at offset 8 are [8, 9, 10, 11]"
        ),
        Err(e) => assert_eq!(e.code(), "io_failed", "{e}"),
    }
}
