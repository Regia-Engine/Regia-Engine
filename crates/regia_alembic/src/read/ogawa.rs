// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/read/ogawa.rs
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
//! Reads container records. Every length is checked against the file before memory is allocated for it.

use std::io::{Read, Seek, SeekFrom};

use crate::error::{Error, Result};
use crate::format::{
    CONTAINER_VERSION, DATA_BIT, FROZEN, FROZEN_OFFSET, HEADER_LEN, MAGIC, POSITION_LIMIT, ROOT_OFFSET,
};

/// Bytes of structure an archive may read per byte of file.
const STRUCTURE_READS_PER_BYTE: u64 = 4;
/// Structure bytes every archive may read, so that small files do not hit the limit.
const STRUCTURE_READS_BASE: u64 = 64 * 1024;

/// A child reference: a group or a data record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Record {
    Group(u64),
    Data(u64),
}

impl Record {
    fn from_reference(reference: [u8; 8]) -> Self {
        let reference = u64::from_le_bytes(reference);
        if reference & DATA_BIT == 0 {
            Record::Group(reference)
        } else {
            Record::Data(reference & POSITION_LIMIT)
        }
    }
}

pub(crate) struct OgawaReader<R> {
    stream: R,
    file_len: u64,
    /// How many more bytes [`Self::group`] and [`Self::structure`] may read. Damaged files can refer to one record
    /// many times, or form a cycle; the budget ends both.
    structure_budget: u64,
}

impl<R: Read + Seek> OgawaReader<R> {
    /// Checks the header; returns the reader and the root group.
    pub(crate) fn open(mut stream: R) -> Result<(Self, Record)> {
        let file_len = stream.seek(SeekFrom::End(0))?;
        if file_len < HEADER_LEN {
            return Err(Error::NotOgawa);
        }
        let mut reader = OgawaReader {
            stream,
            file_len,
            structure_budget: file_len
                .saturating_mul(STRUCTURE_READS_PER_BYTE)
                .saturating_add(STRUCTURE_READS_BASE),
        };
        let mut start = [0; ROOT_OFFSET as usize];
        reader.read_at(0, &mut start)?;
        if !start.starts_with(MAGIC) {
            return Err(Error::NotOgawa);
        }
        let frozen = FROZEN_OFFSET as usize;
        if start[frozen] != FROZEN {
            return Err(Error::Incomplete);
        }
        let version = &start[frozen + 1..];
        if version != CONTAINER_VERSION {
            let version = version
                .iter()
                .fold(0, |value, &byte| value << 8 | i64::from(byte));
            return Err(Error::UnsupportedVersion(version));
        }
        let mut root = [0; 8];
        reader.read_at(ROOT_OFFSET, &mut root)?;
        Ok((reader, Record::from_reference(root)))
    }

    /// All children of a group.
    pub(crate) fn group(&mut self, record: Record) -> Result<Vec<Record>> {
        let (body, count) = self.group_body(record)?;
        let bytes = self.structure_bytes(body, count * 8)?;
        Ok(bytes
            .as_chunks()
            .0
            .iter()
            .map(|&reference| Record::from_reference(reference))
            .collect())
    }

    /// One child of a group. Long animations have large groups, so only the reference is read.
    pub(crate) fn child(&mut self, record: Record, index: u64) -> Result<Record> {
        let (body, count) = self.group_body(record)?;
        if index >= count {
            return Err(Error::Corrupt(
                "a property has fewer samples than its header says",
            ));
        }
        let mut reference = [0; 8];
        self.read_at(body + index * 8, &mut reference)?;
        Ok(Record::from_reference(reference))
    }

    /// The bytes of a data record that describes structure.
    pub(crate) fn structure(&mut self, record: Record) -> Result<Vec<u8>> {
        let (body, len) = self.data_body(record)?;
        self.structure_bytes(body, len)
    }

    /// The position and length of the content of a data record.
    pub(crate) fn data_body(&mut self, record: Record) -> Result<(u64, u64)> {
        match record {
            Record::Group(_) => Err(Error::Corrupt("a group is where data is expected")),
            Record::Data(0) => Ok((0, 0)),
            Record::Data(start) => self.body(start, 1),
        }
    }

    /// Reads `len` bytes, a range inside a record this reader has checked.
    pub(crate) fn bytes(&mut self, position: u64, len: u64) -> Result<Vec<u8>> {
        let len = usize::try_from(len).map_err(|_| Error::Corrupt("a record does not fit in memory"))?;
        let mut bytes = vec![0; len];
        self.read_at(position, &mut bytes)?;
        Ok(bytes)
    }

    fn structure_bytes(&mut self, position: u64, len: u64) -> Result<Vec<u8>> {
        self.structure_budget = self.structure_budget.checked_sub(len).ok_or(Error::Corrupt(
            "records refer to each other in a cycle or too often",
        ))?;
        self.bytes(position, len)
    }

    /// The position of a group's references and their number.
    fn group_body(&mut self, record: Record) -> Result<(u64, u64)> {
        match record {
            Record::Data(_) => Err(Error::Corrupt("data is where a group is expected")),
            Record::Group(0) => Ok((0, 0)),
            Record::Group(start) => {
                let (body, len) = self.body(start, 8)?;
                Ok((body, len / 8))
            }
        }
    }

    /// The position and byte length of the body of the record at `start`, whose length field counts `unit` bytes.
    fn body(&mut self, start: u64, unit: u64) -> Result<(u64, u64)> {
        const OUTSIDE: Error = Error::Corrupt("a record extends past the end of the file");
        let body = start
            .checked_add(8)
            .filter(|&body| body <= self.file_len)
            .ok_or(OUTSIDE)?;
        let mut count = [0; 8];
        self.read_at(start, &mut count)?;
        let len = u64::from_le_bytes(count)
            .checked_mul(unit)
            .filter(|&len| len <= self.file_len - body)
            .ok_or(OUTSIDE)?;
        Ok((body, len))
    }

    fn read_at(&mut self, position: u64, into: &mut [u8]) -> Result<()> {
        if into.is_empty() {
            return Ok(());
        }
        self.stream.seek(SeekFrom::Start(position))?;
        self.stream.read_exact(into)?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::write::ogawa::{Child, OgawaWriter};

    fn one_data_child() -> Vec<u8> {
        let mut writer = OgawaWriter::new(Cursor::new(Vec::new())).unwrap();
        let data = writer.write_data(&[b"abc"]).unwrap();
        let root = writer
            .write_group(&[data, Child::EMPTY_DATA, Child::EMPTY_GROUP])
            .unwrap();
        writer.finish(root).unwrap().into_inner()
    }

    fn open(file: Vec<u8>) -> Result<(OgawaReader<Cursor<Vec<u8>>>, Record)> {
        OgawaReader::open(Cursor::new(file))
    }

    #[test]
    fn reads_back_groups_and_data() {
        let (mut reader, root) = open(one_data_child()).unwrap();
        let children = reader.group(root).unwrap();
        assert_eq!(children[1..], [Record::Data(0), Record::Group(0)]);
        assert_eq!(reader.structure(children[0]).unwrap(), b"abc");
        assert_eq!(reader.structure(children[1]).unwrap(), b"");
        assert!(reader.group(children[2]).unwrap().is_empty());
        assert_eq!(reader.child(root, 0).unwrap(), children[0]);
        assert!(matches!(reader.child(root, 3), Err(Error::Corrupt(_))));
        assert!(matches!(reader.group(children[0]), Err(Error::Corrupt(_))));
        assert!(matches!(reader.structure(root), Err(Error::Corrupt(_))));
    }

    #[test]
    fn refuses_other_and_unfinished_files() {
        assert!(matches!(open(Vec::new()), Err(Error::NotOgawa)));
        let changed = |at: usize, to: u8| {
            let mut file = one_data_child();
            file[at] = to;
            open(file).map(|_| ())
        };
        assert!(matches!(changed(0, b'o'), Err(Error::NotOgawa)));
        assert!(matches!(changed(5, 0), Err(Error::Incomplete)));
        assert!(matches!(changed(6, 9), Err(Error::UnsupportedVersion(_))));
    }

    #[test]
    fn records_past_the_end_are_errors() {
        let mut file = one_data_child();
        file.pop();
        let (mut reader, root) = open(file).unwrap();
        assert!(matches!(reader.group(root), Err(Error::Corrupt(_))));

        let mut file = one_data_child();
        file[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        let (mut reader, root) = open(file).unwrap();
        let data = reader.group(root).unwrap()[0];
        assert!(matches!(reader.structure(data), Err(Error::Corrupt(_))));
    }

    #[test]
    fn repeated_reads_of_one_record_end() {
        let (mut reader, root) = open(one_data_child()).unwrap();
        assert!((0..10_000).any(|_| reader.group(root).is_err()));
    }
}
