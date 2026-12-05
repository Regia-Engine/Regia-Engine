// SPDX-License-Identifier: MPL-2.0
//! A small ZIP writer for report bundles: stored entries, UTF-8 names, no ZIP64. Written from the
//! public PKWARE `APPNOTE.TXT` (§ 4.3 file structure, § 4.4 fields), like
//! `regia_framework::feedback::zip`; the CRC-32 is IEEE 802.3 (reflected `0xEDB88320`). A report is
//! at most 9.5 MiB of text, so storing keeps it simple and every OS opens it.

const LOCAL_SIG: u32 = 0x0403_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const END_SIG: u32 = 0x0605_4b50;
const VERSION: u16 = 20;
const FLAG_UTF8: u16 = 0x0800;

/// Bytes one entry adds besides its data: local header + central header + the name twice.
pub(crate) fn entry_overhead(name_len: usize) -> u64 {
    (30 + 46 + 2 * name_len) as u64
}

/// The end-of-central-directory record.
pub(crate) const END_BYTES: u64 = 22;

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = CRC_TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Builds an archive in memory.
#[derive(Debug, Default)]
pub(crate) struct ZipWriter {
    out: Vec<u8>,
    central: Vec<u8>,
    count: u16,
}

impl ZipWriter {
    /// Adds one stored file. `false` (nothing added) past 65 535 entries or 4 GiB.
    pub(crate) fn add(&mut self, name: &str, data: &[u8]) -> bool {
        let (Ok(size), Ok(offset), Ok(name_len)) = (
            u32::try_from(data.len()),
            u32::try_from(self.out.len()),
            u16::try_from(name.len()),
        ) else {
            return false;
        };
        if self.count == u16::MAX
            || (self.out.len() as u64
                + self.central.len() as u64
                + entry_overhead(name.len())
                + data.len() as u64)
                > u64::from(u32::MAX)
        {
            return false;
        }
        let crc = crc32(data);
        // 1980-01-01 00:00 (no time stamps: a report carries its time range in manifest.json).
        let (time, date) = (0u16, 0x21u16);
        let out = &mut self.out;
        put32(out, LOCAL_SIG);
        put16(out, VERSION);
        put16(out, FLAG_UTF8);
        put16(out, 0);
        put16(out, time);
        put16(out, date);
        put32(out, crc);
        put32(out, size);
        put32(out, size);
        put16(out, name_len);
        put16(out, 0);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        let c = &mut self.central;
        put32(c, CENTRAL_SIG);
        put16(c, VERSION);
        put16(c, VERSION);
        put16(c, FLAG_UTF8);
        put16(c, 0);
        put16(c, time);
        put16(c, date);
        put32(c, crc);
        put32(c, size);
        put32(c, size);
        put16(c, name_len);
        put16(c, 0);
        put16(c, 0);
        put16(c, 0);
        put16(c, 0);
        put32(c, 0);
        put32(c, offset);
        c.extend_from_slice(name.as_bytes());
        self.count += 1;
        true
    }

    /// The archive bytes.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.out.len() as u32;
        let cd_size = self.central.len() as u32;
        self.out.extend_from_slice(&self.central);
        let out = &mut self.out;
        put32(out, END_SIG);
        put16(out, 0);
        put16(out, 0);
        put16(out, self.count);
        put16(out, self.count);
        put32(out, cd_size);
        put32(out, cd_offset);
        put16(out, 0);
        self.out
    }
}

/// The stored entries of an archive this writer made: `(name, data)`, or `None` when it is not
/// one (the outbox checks a queued report before sending it; tests read reports back).
#[must_use]
pub(crate) fn read_stored(bytes: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let get16 =
        |at: usize| -> Option<u16> { Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?)) };
    let get32 =
        |at: usize| -> Option<u32> { Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) };
    let end = bytes.len().checked_sub(END_BYTES as usize)?;
    if get32(end)? != END_SIG {
        return None;
    }
    let count = usize::from(get16(end + 10)?);
    let mut at = get32(end + 16)? as usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if get32(at)? != CENTRAL_SIG || get16(at + 10)? != 0 {
            return None;
        }
        let crc = get32(at + 16)?;
        let size = get32(at + 20)? as usize;
        let name_len = usize::from(get16(at + 28)?);
        let extra = usize::from(get16(at + 30)?);
        let comment = usize::from(get16(at + 32)?);
        let offset = get32(at + 42)? as usize;
        let name = String::from_utf8(bytes.get(at + 46..at + 46 + name_len)?.to_vec()).ok()?;
        if get32(offset)? != LOCAL_SIG {
            return None;
        }
        let local_name = usize::from(get16(offset + 26)?);
        let local_extra = usize::from(get16(offset + 28)?);
        let data_start = offset + 30 + local_name + local_extra;
        let data = bytes.get(data_start..data_start + size)?.to_vec();
        if crc32(&data) != crc {
            return None;
        }
        entries.push((name, data));
        at += 46 + name_len + extra + comment;
    }
    Some(entries)
}
