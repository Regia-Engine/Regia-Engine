// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/write/ogawa.rs
// (https://github.com/Algebraic-UG/alembic_rust). Copyright (c) 2026 Algebraic UG. Changed for Regia Engine.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Writes the records of the Ogawa container.

use std::io::{BufWriter, Seek, SeekFrom, Write};

use crate::error::{Error, Result};
use crate::format::{
    CONTAINER_VERSION, DATA_BIT, FROZEN, FROZEN_OFFSET, HEADER_LEN, MAGIC, POSITION_LIMIT, ROOT_OFFSET,
};

/// A child reference as stored in a group record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Child(pub(crate) u64);

impl Child {
    pub(crate) const EMPTY_DATA: Child = Child(DATA_BIT);
    pub(crate) const EMPTY_GROUP: Child = Child(0);
}

pub(crate) struct OgawaWriter<W: Write> {
    out: BufWriter<W>,
    position: u64,
    poisoned: bool,
}

impl<W: Write + Seek> OgawaWriter<W> {
    /// Starts a container at the start of `out`. The header marks the file as unfinished until [`Self::finish`].
    pub(crate) fn new(out: W) -> Result<Self> {
        let mut writer = OgawaWriter {
            out: BufWriter::new(out),
            position: HEADER_LEN,
            poisoned: false,
        };
        writer.guarded(|w| {
            w.out.write_all(MAGIC)?;
            w.out.write_all(&[!FROZEN])?;
            w.out.write_all(&CONTAINER_VERSION)?;
            w.out.write_all(&0u64.to_le_bytes())?;
            Ok(())
        })?;
        Ok(writer)
    }

    /// Fails if an earlier write failed.
    pub(crate) fn ensure_usable(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::Poisoned)
        } else {
            Ok(())
        }
    }

    /// Writes a data record holding `parts` one after the other.
    pub(crate) fn write_data(&mut self, parts: &[&[u8]]) -> Result<Child> {
        let len: u64 = parts.iter().map(|part| part.len() as u64).sum();
        if len == 0 {
            return Ok(Child::EMPTY_DATA);
        }
        self.guarded(|w| {
            let start = w.claim(len)?;
            w.out.write_all(&len.to_le_bytes())?;
            for part in parts {
                w.out.write_all(part)?;
            }
            Ok(Child(start | DATA_BIT))
        })
    }

    /// Writes a group record of `children`.
    pub(crate) fn write_group(&mut self, children: &[Child]) -> Result<Child> {
        if children.is_empty() {
            return Ok(Child::EMPTY_GROUP);
        }
        self.guarded(|w| {
            let start = w.claim(size_of_val(children) as u64)?;
            w.out.write_all(&(children.len() as u64).to_le_bytes())?;
            for child in children {
                w.out.write_all(&child.0.to_le_bytes())?;
            }
            Ok(Child(start))
        })
    }

    /// Points the header at the root group and marks the file as finished, in that order on the stream.
    pub(crate) fn finish(mut self, root: Child) -> Result<W> {
        self.guarded(|w| {
            w.out.seek(SeekFrom::Start(ROOT_OFFSET))?;
            w.out.write_all(&root.0.to_le_bytes())?;
            w.out.flush()?;
            w.out.seek(SeekFrom::Start(FROZEN_OFFSET))?;
            w.out.write_all(&[FROZEN])?;
            w.out.flush()?;
            Ok(())
        })?;
        self.out
            .into_inner()
            .map_err(|error| Error::Io(error.into_error()))
    }

    /// Reserves a record with a body of `body_len` bytes and returns its start.
    fn claim(&mut self, body_len: u64) -> Result<u64> {
        let start = self.position;
        self.position = start
            .checked_add(8)
            .and_then(|body| body.checked_add(body_len))
            .filter(|&end| end < POSITION_LIMIT)
            .ok_or(Error::TooLarge { what: "the archive" })?;
        Ok(start)
    }

    /// Runs `write`; after a failure the stream position is unknown, so every later call fails.
    fn guarded<T>(&mut self, write: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.ensure_usable()?;
        let result = write(self);
        self.poisoned = result.is_err();
        result
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn writes_header_records_and_root_position() {
        let mut w = OgawaWriter::new(Cursor::new(Vec::new())).unwrap();
        let data = w.write_data(&[b"ab", b"c"]).unwrap();
        let empty = w.write_data(&[b"", b""]).unwrap();
        let root = w.write_group(&[data, empty, Child::EMPTY_GROUP]).unwrap();
        assert_eq!((data, root), (Child(16 | DATA_BIT), Child(27)));

        let bytes = w.finish(root).unwrap().into_inner();
        let mut expected = b"Ogawa\xff\x00\x01".to_vec();
        for word in [27u64, 3] {
            expected.extend_from_slice(&word.to_le_bytes());
        }
        expected.extend_from_slice(b"abc");
        for word in [3u64, 16 | DATA_BIT, DATA_BIT, 0] {
            expected.extend_from_slice(&word.to_le_bytes());
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn unfinished_containers_are_not_frozen() {
        let mut bytes = Cursor::new(Vec::new());
        let mut w = OgawaWriter::new(&mut bytes).unwrap();
        w.write_data(&[b"abc"]).unwrap();
        drop(w);
        assert_eq!(bytes.get_ref()[FROZEN_OFFSET as usize], 0);
    }

    /// Fails every write once `room` bytes are used.
    struct Full {
        inner: Cursor<Vec<u8>>,
        room: usize,
    }

    impl Write for Full {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.inner.get_ref().len() + bytes.len() > self.room {
                return Err(std::io::Error::other("disk full"));
            }
            self.inner.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Full {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(position)
        }
    }

    #[test]
    fn a_failed_write_poisons_the_container() {
        let sink = Full {
            inner: Cursor::new(Vec::new()),
            room: 1024,
        };
        let mut w = OgawaWriter::new(sink).unwrap();
        assert!(matches!(w.write_data(&[&[0; 64 * 1024]]), Err(Error::Io(_))));
        assert!(matches!(w.write_data(&[b"x"]), Err(Error::Poisoned)));
        assert!(matches!(w.finish(Child::EMPTY_GROUP), Err(Error::Poisoned)));
    }
}
