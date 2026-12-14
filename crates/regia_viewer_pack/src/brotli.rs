// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust RFC 7932 Brotli encoder and decoder for product viewer `.br` sibling assets
//! (spec 42 § 8.5, ADR-11567).
//!
//! - Zero external dependencies; compiles identically on Linux, Windows, macOS, Android and
//!   `wasm32-unknown-unknown`.
//! - Encoder produces valid RFC 7932 streams (WBITS = 16, LZ77 + length-limited canonical prefix
//!   codes, falling back to uncompressed meta-blocks for incompressible inputs), decodable by
//!   standard Brotli implementations (`brotli`, browsers with `Content-Encoding: br`) and by
//!   [`decompress`] here.
//! - Decoder enforces a hard output byte cap (`max_output`) on every write and validates every
//!   header, prefix code and back-reference before use, so damaged or hostile `.br` files are
//!   refused with `pack_bad_brotli` or `pack_too_large` instead of panicking or exhausting memory.

use crate::PackError;

/// Largest window exponent supported by RFC 7932.
const MAX_WBITS: u32 = 24;
/// Window exponent emitted by [`compress`] (65,520-byte sliding window).
const ENC_WBITS: u32 = 16;
const ENC_WINDOW_SIZE: usize = (1 << ENC_WBITS) - 16;
/// Maximum uncompressed bytes per encoded meta-block (1 MiB, 5 nibbles).
const ENC_META_BLOCK_MAX: usize = 1 << 20;
/// Maximum canonical Huffman code length allowed by RFC 7932.
const MAX_CODE_BITS: usize = 15;

/// Code-length alphabet order (RFC 7932 § 3.5).
const CL_ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// Insert-length bases (RFC 7932 § 4.3).
const INSERT_BASE: [u32; 24] = [
    0, 1, 2, 3, 4, 5, 6, 8, 10, 14, 18, 26, 34, 50, 66, 98, 130, 194, 322, 578, 1090, 2114, 6210, 22594,
];
/// Insert-length extra bits (RFC 7932 § 4.3).
const INSERT_EXTRA: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 12, 14, 24,
];

/// Copy-length bases (RFC 7932 § 4.3).
const COPY_BASE: [u32; 24] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 14, 18, 22, 30, 38, 54, 70, 102, 134, 198, 326, 582, 1094, 2118,
];
/// Copy-length extra bits (RFC 7932 § 4.3).
const COPY_EXTRA: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 24,
];

/// Insert-and-copy command range table `(ins_base, copy_base, dist_zero)` (RFC 7932 § 4.3).
const CMD_RANGES: [(usize, usize, bool); 11] = [
    (0, 0, true),
    (0, 8, true),
    (0, 0, false),
    (0, 8, false),
    (8, 0, false),
    (8, 8, false),
    (0, 16, false),
    (16, 0, false),
    (8, 16, false),
    (16, 8, false),
    (16, 16, false),
];

/// Block-length prefix code bases (RFC 7932 § 6).
const BLOCK_LEN_BASE: [u32; 26] = [
    1, 5, 9, 13, 17, 25, 33, 41, 49, 65, 81, 97, 113, 145, 177, 209, 241, 305, 369, 497, 753, 1265, 2289,
    4337, 8433, 16625,
];
/// Block-length prefix code extra bits (RFC 7932 § 6).
const BLOCK_LEN_EXTRA: [u8; 26] = [
    2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 7, 8, 9, 10, 11, 12, 13, 24,
];

/// Short distance code ring-buffer index and signed offset (RFC 7932 § 4).
const SHORT_DIST_INDEX: [usize; 16] = [0, 1, 2, 3, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1];
const SHORT_DIST_OFFSET: [i32; 16] = [0, 0, 0, 0, -1, 1, -2, 2, -3, 3, -1, 1, -2, 2, -3, 3];

/// Context LUTs for literal context modes (RFC 7932 § 7.1).
const LUT0_UTF8: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 12,
    16, 12, 12, 20, 12, 16, 24, 28, 12, 12, 32, 12, 36, 12, 44, 44, 44, 44, 44, 44, 44, 44, 44, 44, 32, 32,
    24, 40, 28, 12, 12, 48, 52, 52, 52, 48, 52, 52, 52, 48, 52, 52, 52, 52, 52, 48, 52, 52, 52, 52, 52, 48,
    52, 52, 52, 52, 52, 24, 12, 28, 12, 12, 12, 56, 60, 60, 60, 56, 60, 60, 60, 56, 60, 60, 60, 60, 60, 56,
    60, 60, 60, 60, 60, 56, 60, 60, 60, 60, 60, 24, 12, 28, 12, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1,
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0,
    1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3,
    2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2,
    3, 2, 3, 2, 3, 2, 3, 2, 3,
];

const LUT1_UTF8: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

const LUT_SIGNED: [u8; 256] = [
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 6, 6, 6, 6, 6,
    6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 7,
];

fn bad_br(msg: impl Into<String>) -> PackError {
    PackError::new("pack_bad_brotli", msg)
}

fn reverse_bits(mut v: u16, bits: u8) -> u16 {
    let mut r = 0u16;
    for _ in 0..bits {
        r = (r << 1) | (v & 1);
        v >>= 1;
    }
    r
}

fn alphabet_bits(size: usize) -> u8 {
    if size <= 1 {
        0
    } else {
        (usize::BITS - (size - 1).leading_zeros()) as u8
    }
}

// ================================================================================================
// Bit writer (LSB-first)
// ================================================================================================

struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    bits: u32,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            buf: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        if count == 0 {
            return;
        }
        let mask = if count == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << count) - 1
        };
        self.buf |= (u64::from(value) & mask) << self.bits;
        self.bits += u32::from(count);
        while self.bits >= 8 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn align_byte(&mut self) {
        if self.bits > 0 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf = 0;
            self.bits = 0;
        }
    }

    fn write_bytes_aligned(&mut self, bytes: &[u8]) {
        self.align_byte();
        self.out.extend_from_slice(bytes);
    }

    fn finish(mut self) -> Vec<u8> {
        self.align_byte();
        self.out
    }
}

// ================================================================================================
// Bit reader (LSB-first)
// ================================================================================================

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn fill(&mut self) {
        while self.bits <= 56 && self.pos < self.data.len() {
            self.buf |= u64::from(self.data[self.pos]) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
    }

    fn peek_bits(&mut self, count: u8) -> u32 {
        self.fill();
        if count == 0 {
            return 0;
        }
        let mask = if count == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << count) - 1
        };
        (self.buf & mask) as u32
    }

    fn drop_bits(&mut self, count: u8) -> Result<(), PackError> {
        if self.bits < u32::from(count) {
            return Err(bad_br("unexpected end of brotli stream"));
        }
        self.buf >>= count;
        self.bits -= u32::from(count);
        Ok(())
    }

    fn read_bits(&mut self, count: u8) -> Result<u32, PackError> {
        self.fill();
        if self.bits < u32::from(count) {
            return Err(bad_br("unexpected end of brotli stream"));
        }
        let v = self.peek_bits(count);
        self.buf >>= count;
        self.bits -= u32::from(count);
        Ok(v)
    }

    fn align_byte(&mut self) -> Result<(), PackError> {
        let rem = (self.bits & 7) as u8;
        if rem != 0 {
            let pad = self.read_bits(rem)?;
            if pad != 0 {
                return Err(bad_br("non-zero padding bits before byte boundary"));
            }
        }
        Ok(())
    }

    fn read_aligned_bytes(&mut self, len: usize) -> Result<&'a [u8], PackError> {
        self.align_byte()?;
        // Roll back any whole bytes still buffered in `self.buf`.
        let buffered_bytes = (self.bits / 8) as usize;
        self.pos -= buffered_bytes;
        self.buf = 0;
        self.bits = 0;
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| bad_br("truncated uncompressed or metadata block"))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn check_trailing(&mut self) -> Result<(), PackError> {
        self.align_byte()?;
        let buffered_bytes = (self.bits / 8) as usize;
        let actual_pos = self.pos - buffered_bytes;
        if actual_pos != self.data.len() {
            return Err(bad_br(format!(
                "{} trailing bytes after brotli stream",
                self.data.len() - actual_pos
            )));
        }
        Ok(())
    }
}

// ================================================================================================
// Prefix code (canonical Huffman)
// ================================================================================================

/// Decodable prefix code.
#[derive(Clone, Debug)]
struct PrefixTable {
    /// When `max_bits == 0`, the single symbol emitted without reading any bits.
    single: Option<u16>,
    max_bits: u8,
    /// Flat lookup table indexed by `peek_bits(max_bits)`: `(symbol, code_len)`.
    table: Vec<(u16, u8)>,
}

impl PrefixTable {
    fn from_single(sym: u16) -> Self {
        Self {
            single: Some(sym),
            max_bits: 0,
            table: Vec::new(),
        }
    }

    fn from_lengths(lengths: &[u8]) -> Result<Self, PackError> {
        let mut counts = [0u32; MAX_CODE_BITS + 1];
        let mut max_bits = 0u8;
        let mut non_zero = 0usize;
        let mut last_sym = 0u16;
        for (sym, &len) in lengths.iter().enumerate() {
            if usize::from(len) > MAX_CODE_BITS {
                return Err(bad_br("prefix code length exceeds 15"));
            }
            if len > 0 {
                counts[usize::from(len)] += 1;
                max_bits = max_bits.max(len);
                non_zero += 1;
                last_sym = sym as u16;
            }
        }
        if non_zero == 0 {
            return Err(bad_br("empty prefix code"));
        }
        if non_zero == 1 && max_bits == 1 {
            // Valid degenerate single-symbol complex code (RFC 7932 § 3.5).
            return Ok(Self::from_single(last_sym));
        }
        // Check Kraft sum == 1 << max_bits.
        let mut space = 1u32 << max_bits;
        let mut next_code = [0u16; MAX_CODE_BITS + 1];
        let mut code = 0u32;
        for bits in 1..=usize::from(max_bits) {
            code = (code + counts[bits - 1]) << 1;
            next_code[bits] = code as u16;
            let weight = counts[bits] << (usize::from(max_bits) - bits);
            if weight > space {
                return Err(bad_br("over-subscribed prefix code"));
            }
            space -= weight;
        }
        if space != 0 {
            return Err(bad_br("under-subscribed prefix code"));
        }
        let table_len = 1usize << max_bits;
        let mut table = vec![(0u16, 0u8); table_len];
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let c = next_code[usize::from(len)];
            next_code[usize::from(len)] = c.wrapping_add(1);
            let rev = reverse_bits(c, len) as usize;
            let step = 1usize << len;
            let mut idx = rev;
            while idx < table_len {
                table[idx] = (sym as u16, len);
                idx += step;
            }
        }
        Ok(Self {
            single: None,
            max_bits,
            table,
        })
    }

    fn decode(&self, r: &mut BitReader<'_>) -> Result<u16, PackError> {
        if let Some(sym) = self.single {
            return Ok(sym);
        }
        let peek = r.peek_bits(self.max_bits) as usize;
        let (sym, len) = self.table[peek];
        if len == 0 {
            return Err(bad_br("invalid prefix code symbol"));
        }
        r.drop_bits(len)?;
        Ok(sym)
    }
}

// ================================================================================================
// Decoder (RFC 7932)
// ================================================================================================

fn read_wbits(r: &mut BitReader<'_>) -> Result<u32, PackError> {
    if r.read_bits(1)? == 0 {
        return Ok(16);
    }
    let n = r.read_bits(3)?;
    if n != 0 {
        return Ok(17 + n);
    }
    let m = r.read_bits(3)?;
    match m {
        0 => Ok(17),
        1 => Err(bad_br("reserved WBITS encoding")),
        _ => Ok(8 + m),
    }
}

/// Variable-length integer for block type counts / tree counts (RFC 7932 § 9.2).
fn read_var_u16(r: &mut BitReader<'_>) -> Result<usize, PackError> {
    if r.read_bits(1)? == 0 {
        return Ok(1);
    }
    let nbits = r.read_bits(3)? as u8;
    if nbits == 0 {
        return Ok(2);
    }
    let extra = r.read_bits(nbits)? as usize;
    Ok(1 + (1usize << nbits) + extra)
}

/// Fixed Huffman table for code-length code lengths (RFC 7932 § 3.5).
/// Bit sequences (LSB-first): 00->0, 01->4, 10->3, 011->2, 0111->1, 1111->5.
fn read_cl_len(r: &mut BitReader<'_>) -> Result<u8, PackError> {
    let b2 = r.read_bits(2)?;
    match b2 {
        0 => Ok(0),
        1 => Ok(4),
        2 => Ok(3),
        3 => {
            if r.read_bits(1)? == 0 {
                Ok(2)
            } else if r.read_bits(1)? == 0 {
                Ok(1)
            } else {
                Ok(5)
            }
        }
        _ => unreachable!(),
    }
}

fn read_prefix_code(r: &mut BitReader<'_>, alphabet_size: usize) -> Result<PrefixTable, PackError> {
    let h = r.read_bits(2)?;
    if h == 1 {
        // Simple prefix code (RFC 7932 § 3.4).
        let nsym = (r.read_bits(2)? + 1) as usize;
        let abits = alphabet_bits(alphabet_size);
        let mut syms = [0u16; 4];
        for i in 0..nsym {
            let s = r.read_bits(abits)? as usize;
            if s >= alphabet_size {
                return Err(bad_br(format!(
                    "simple prefix symbol {s} >= alphabet {alphabet_size}"
                )));
            }
            if syms[..i].contains(&(s as u16)) {
                return Err(bad_br("duplicate symbol in simple prefix code"));
            }
            syms[i] = s as u16;
        }
        let mut lengths = vec![0u8; alphabet_size];
        match nsym {
            1 => return Ok(PrefixTable::from_single(syms[0])),
            2 => {
                lengths[usize::from(syms[0])] = 1;
                lengths[usize::from(syms[1])] = 1;
            }
            3 => {
                lengths[usize::from(syms[0])] = 1;
                lengths[usize::from(syms[1])] = 2;
                lengths[usize::from(syms[2])] = 2;
            }
            4 => {
                let tree_select = r.read_bits(1)?;
                if tree_select == 0 {
                    for s in syms {
                        lengths[usize::from(s)] = 2;
                    }
                } else {
                    lengths[usize::from(syms[0])] = 1;
                    lengths[usize::from(syms[1])] = 2;
                    lengths[usize::from(syms[2])] = 3;
                    lengths[usize::from(syms[3])] = 3;
                }
            }
            _ => unreachable!(),
        }
        return PrefixTable::from_lengths(&lengths);
    }

    // Complex prefix code (RFC 7932 § 3.5).
    let mut cl_lengths = [0u8; 18];
    let mut space = 32i32;
    let mut num_codes = 0usize;
    for &idx in &CL_ORDER[h as usize..] {
        let len = read_cl_len(r)?;
        cl_lengths[idx] = len;
        if len != 0 {
            space -= 32 >> len;
            num_codes += 1;
            if space <= 0 {
                break;
            }
        }
    }
    if space < 0 || (num_codes != 1 && space != 0) {
        return Err(bad_br("invalid code-length prefix table"));
    }
    let cl_table = if num_codes == 1 {
        let sym = cl_lengths
            .iter()
            .position(|&l| l != 0)
            .ok_or_else(|| bad_br("missing code-length symbol"))? as u16;
        PrefixTable::from_single(sym)
    } else {
        PrefixTable::from_lengths(&cl_lengths)?
    };

    let mut lengths = vec![0u8; alphabet_size];
    let mut sym = 0usize;
    let mut prev_code_len = 8u8;
    let mut repeat = 0usize;
    let mut repeat_code_len = 0u8;
    let mut total_space = 32768i32;
    while sym < alphabet_size && total_space > 0 {
        let code = cl_table.decode(r)?;
        if code < 16 {
            repeat = 0;
            let len = code as u8;
            lengths[sym] = len;
            sym += 1;
            if len != 0 {
                prev_code_len = len;
                total_space -= 32768 >> len;
            }
        } else {
            let (extra_bits, new_len) = if code == 16 {
                (2u8, prev_code_len)
            } else {
                (3u8, 0u8)
            };
            if repeat_code_len != new_len {
                repeat = 0;
                repeat_code_len = new_len;
            }
            let old_repeat = repeat;
            if repeat > 0 {
                repeat = (repeat - 2) << extra_bits;
            }
            repeat += r.read_bits(extra_bits)? as usize + 3;
            let delta = repeat.saturating_sub(old_repeat);
            if sym + delta > alphabet_size {
                return Err(bad_br("prefix code repeat past alphabet end"));
            }
            for _ in 0..delta {
                lengths[sym] = repeat_code_len;
                sym += 1;
                if repeat_code_len != 0 {
                    total_space -= 32768 >> repeat_code_len;
                }
            }
        }
    }
    if total_space != 0 {
        return Err(bad_br("incomplete complex prefix code"));
    }
    PrefixTable::from_lengths(&lengths)
}

fn read_context_map(
    r: &mut BitReader<'_>,
    context_map_size: usize,
    num_trees: usize,
) -> Result<Vec<u8>, PackError> {
    if num_trees <= 1 {
        return Ok(vec![0u8; context_map_size]);
    }
    let use_rle = r.read_bits(1)? != 0;
    let max_run_length_prefix = if use_rle { r.read_bits(4)? as usize + 1 } else { 0 };
    let table = read_prefix_code(r, num_trees + max_run_length_prefix)?;
    let mut map = Vec::with_capacity(context_map_size);
    while map.len() < context_map_size {
        let code = table.decode(r)? as usize;
        if code == 0 {
            map.push(0);
        } else if code <= max_run_length_prefix {
            let reps = (1usize << code) + r.read_bits(code as u8)? as usize;
            if map.len() + reps > context_map_size {
                return Err(bad_br("context map RLE past end"));
            }
            map.resize(map.len() + reps, 0);
        } else {
            map.push((code - max_run_length_prefix) as u8);
        }
    }
    if r.read_bits(1)? != 0 {
        // Inverse move-to-front transform (RFC 7932 § 7.3).
        let mut mtf: Vec<u8> = (0..=255u8).collect();
        for v in &mut map {
            let idx = usize::from(*v);
            let value = mtf[idx];
            *v = value;
            if idx > 0 {
                mtf.copy_within(0..idx, 1);
                mtf[0] = value;
            }
        }
    }
    Ok(map)
}

struct BlockTrack {
    num_types: usize,
    cur_type: usize,
    prev_type: usize,
    remaining: u32,
    type_tree: Option<PrefixTable>,
    len_tree: Option<PrefixTable>,
}

impl BlockTrack {
    fn read(r: &mut BitReader<'_>) -> Result<Self, PackError> {
        let num_types = read_var_u16(r)?;
        if num_types == 1 {
            return Ok(Self {
                num_types: 1,
                cur_type: 0,
                prev_type: 1,
                remaining: u32::MAX,
                type_tree: None,
                len_tree: None,
            });
        }
        let type_tree = read_prefix_code(r, num_types + 2)?;
        let len_tree = read_prefix_code(r, 26)?;
        let len_code = len_tree.decode(r)? as usize;
        let remaining = BLOCK_LEN_BASE[len_code] + r.read_bits(BLOCK_LEN_EXTRA[len_code])?;
        Ok(Self {
            num_types,
            cur_type: 0,
            prev_type: 1,
            remaining,
            type_tree: Some(type_tree),
            len_tree: Some(len_tree),
        })
    }

    fn next(&mut self, r: &mut BitReader<'_>) -> Result<(), PackError> {
        if self.num_types == 1 {
            return Ok(());
        }
        if self.remaining == 0 {
            let Some(type_tree) = &self.type_tree else {
                return Err(bad_br("missing block type tree"));
            };
            let Some(len_tree) = &self.len_tree else {
                return Err(bad_br("missing block length tree"));
            };
            let code = type_tree.decode(r)? as usize;
            let next_type = match code {
                0 => self.prev_type,
                1 => (self.cur_type + 1) % self.num_types,
                c => c - 2,
            };
            self.prev_type = self.cur_type;
            self.cur_type = next_type;
            let len_code = len_tree.decode(r)? as usize;
            self.remaining = BLOCK_LEN_BASE[len_code] + r.read_bits(BLOCK_LEN_EXTRA[len_code])?;
        }
        self.remaining -= 1;
        Ok(())
    }
}

fn literal_context(mode: u8, prev1: u8, prev2: u8) -> usize {
    match mode {
        0 => usize::from(prev1 & 0x3f),
        1 => usize::from(prev1 >> 2),
        2 => usize::from(LUT0_UTF8[usize::from(prev1)] | LUT1_UTF8[usize::from(prev2)]),
        3 => usize::from((LUT_SIGNED[usize::from(prev1)] << 3) | LUT_SIGNED[usize::from(prev2)]),
        _ => 0,
    }
}

/// Decompress an RFC 7932 Brotli stream, refusing outputs larger than `max_output` bytes.
///
/// # Errors
/// - `pack_too_large` when the uncompressed output would exceed `max_output`.
/// - `pack_bad_brotli` when the stream is malformed, truncated, or references the optional
///   RFC 7932 static dictionary.
pub fn decompress(input: &[u8], max_output: u64) -> Result<Vec<u8>, PackError> {
    let mut r = BitReader::new(input);
    let wbits = read_wbits(&mut r)?;
    if wbits > MAX_WBITS {
        return Err(bad_br(format!("unsupported WBITS {wbits}")));
    }
    let max_backward = (1usize << wbits) - 16;
    let mut out = Vec::new();
    let mut dist_rb = [16usize, 15, 11, 4];
    let mut dist_rb_idx = 0usize;

    loop {
        let is_last = r.read_bits(1)? != 0;
        if is_last && r.read_bits(1)? != 0 {
            // ISLASTEMPTY
            break;
        }
        let mnibbles_code = r.read_bits(2)?;
        if mnibbles_code == 3 {
            // Metadata block (RFC 7932 § 9.2).
            if r.read_bits(1)? != 0 {
                return Err(bad_br("non-zero reserved bit in metadata block"));
            }
            let mskipbytes = r.read_bits(2)? as usize;
            if mskipbytes > 0 {
                let mskiplen = r.read_bits((mskipbytes * 8) as u8)? as usize + 1;
                let _ = r.read_aligned_bytes(mskiplen)?;
            } else {
                r.align_byte()?;
            }
            if is_last {
                break;
            }
            continue;
        }
        let mnibbles = (mnibbles_code + 4) as u8;
        let mlen = r.read_bits(mnibbles * 4)? as usize + 1;
        if (out.len() as u64).saturating_add(mlen as u64) > max_output {
            return Err(PackError::new(
                "pack_too_large",
                format!(
                    "brotli output ({} bytes) exceeds cap of {max_output} bytes",
                    out.len().saturating_add(mlen)
                ),
            ));
        }

        if !is_last && r.read_bits(1)? != 0 {
            // Uncompressed meta-block.
            let raw = r.read_aligned_bytes(mlen)?;
            out.extend_from_slice(raw);
            continue;
        }

        // Compressed meta-block.
        let mut lit_track = BlockTrack::read(&mut r)?;
        let mut cmd_track = BlockTrack::read(&mut r)?;
        let mut dist_track = BlockTrack::read(&mut r)?;

        let npostfix = r.read_bits(2)? as usize;
        let ndirect = (r.read_bits(4)? as usize) << npostfix;
        let postfix_mask = (1usize << npostfix) - 1;

        let mut context_modes = Vec::with_capacity(lit_track.num_types);
        for _ in 0..lit_track.num_types {
            context_modes.push(r.read_bits(2)? as u8);
        }

        let ntrees_l = read_var_u16(&mut r)?;
        let lit_cmap = read_context_map(&mut r, lit_track.num_types * 64, ntrees_l)?;
        let ntrees_d = read_var_u16(&mut r)?;
        let dist_cmap = read_context_map(&mut r, dist_track.num_types * 4, ntrees_d)?;

        let mut lit_trees = Vec::with_capacity(ntrees_l);
        for _ in 0..ntrees_l {
            lit_trees.push(read_prefix_code(&mut r, 256)?);
        }
        let mut cmd_trees = Vec::with_capacity(cmd_track.num_types);
        for _ in 0..cmd_track.num_types {
            cmd_trees.push(read_prefix_code(&mut r, 704)?);
        }
        let dist_alphabet = 16 + ndirect + (48 << npostfix);
        let mut dist_trees = Vec::with_capacity(ntrees_d);
        for _ in 0..ntrees_d {
            dist_trees.push(read_prefix_code(&mut r, dist_alphabet)?);
        }

        let target_len = out.len() + mlen;
        while out.len() < target_len {
            cmd_track.next(&mut r)?;
            let cmd = cmd_trees[cmd_track.cur_type].decode(&mut r)? as usize;
            let range = cmd >> 6;
            if range >= CMD_RANGES.len() {
                return Err(bad_br(format!("insert-and-copy command {cmd} out of range")));
            }
            let (ins_base, copy_base, dist_zero) = CMD_RANGES[range];
            let ins_code = ins_base + ((cmd >> 3) & 7);
            let copy_code = copy_base + (cmd & 7);
            let ins_len = INSERT_BASE[ins_code] as usize + r.read_bits(INSERT_EXTRA[ins_code])? as usize;
            let copy_len = COPY_BASE[copy_code] as usize + r.read_bits(COPY_EXTRA[copy_code])? as usize;

            if out.len() + ins_len > target_len {
                return Err(bad_br("literal run exceeds meta-block length"));
            }
            for _ in 0..ins_len {
                lit_track.next(&mut r)?;
                let prev1 = out.last().copied().unwrap_or(0);
                let prev2 = if out.len() >= 2 { out[out.len() - 2] } else { 0 };
                let ctx = literal_context(context_modes[lit_track.cur_type], prev1, prev2);
                let tree_idx = usize::from(lit_cmap[lit_track.cur_type * 64 + ctx]);
                let byte = lit_trees[tree_idx].decode(&mut r)? as u8;
                out.push(byte);
            }
            if out.len() == target_len {
                break;
            }

            let distance = if dist_zero {
                dist_rb[(dist_rb_idx + 3) & 3]
            } else {
                dist_track.next(&mut r)?;
                let dctx = (copy_len - 2).min(3);
                let tree_idx = usize::from(dist_cmap[dist_track.cur_type * 4 + dctx]);
                let dcode = dist_trees[tree_idx].decode(&mut r)? as usize;
                let dist = if dcode < 16 {
                    let rb_val = dist_rb[(dist_rb_idx + 3 - SHORT_DIST_INDEX[dcode]) & 3] as i64;
                    let d = rb_val + i64::from(SHORT_DIST_OFFSET[dcode]);
                    if d <= 0 {
                        return Err(bad_br("short distance underflow"));
                    }
                    d as usize
                } else if dcode < 16 + ndirect {
                    dcode - 15
                } else {
                    let d = dcode - 16 - ndirect;
                    let nbits = 1 + (d >> (npostfix + 1));
                    if nbits > 24 {
                        return Err(bad_br("distance extra bits exceed 24"));
                    }
                    let offset = ((2 + ((d >> npostfix) & 1)) << nbits) - 4;
                    let extra = r.read_bits(nbits as u8)? as usize;
                    ((offset + extra) << npostfix) + (d & postfix_mask) + ndirect + 1
                };
                if dcode != 0 && dist <= max_backward.min(out.len()) {
                    dist_rb[dist_rb_idx & 3] = dist;
                    dist_rb_idx = dist_rb_idx.wrapping_add(1);
                }
                dist
            };

            let max_dist = max_backward.min(out.len());
            if distance == 0 || distance > max_dist {
                return Err(bad_br(format!(
                    "distance {distance} exceeds available history {max_dist} (static dictionary references are unsupported)"
                )));
            }
            if out.len() + copy_len > target_len {
                return Err(bad_br("copy run exceeds meta-block length"));
            }
            for _ in 0..copy_len {
                let b = out[out.len() - distance];
                out.push(b);
            }
        }

        if is_last {
            break;
        }
    }

    r.check_trailing()?;
    Ok(out)
}

// ================================================================================================
// Encoder (RFC 7932: WBITS=16, LZ77 + length-limited canonical prefix codes)
// ================================================================================================

/// A single LZ77 command: `literals` followed by an optional backward match `(copy_len, distance)`.
struct Command {
    lit_start: usize,
    lit_len: usize,
    copy_len: usize,
    distance: usize,
}

fn find_insert_code(len: usize) -> (usize, u32, u8) {
    let l = len as u32;
    for i in (0..INSERT_BASE.len()).rev() {
        if l >= INSERT_BASE[i] {
            return (i, l - INSERT_BASE[i], INSERT_EXTRA[i]);
        }
    }
    (0, 0, 0)
}

fn find_copy_code(len: usize) -> (usize, u32, u8) {
    let l = len as u32;
    for i in (0..COPY_BASE.len()).rev() {
        if l >= COPY_BASE[i] {
            return (i, l - COPY_BASE[i], COPY_EXTRA[i]);
        }
    }
    (0, 0, 0)
}

fn combine_cmd(ins_code: usize, copy_code: usize, dist_zero: bool) -> u16 {
    let ins_grp = ins_code / 8;
    let copy_grp = copy_code / 8;
    let range = match (ins_grp, copy_grp, dist_zero) {
        (0, 0, true) => 0,
        (0, 1, true) => 1,
        (0, 0, false) => 2,
        (0, 1, false) => 3,
        (1, 0, false) => 4,
        (1, 1, false) => 5,
        (0, 2, false) => 6,
        (2, 0, false) => 7,
        (1, 2, false) => 8,
        (2, 1, false) => 9,
        (2, 2, false) => 10,
        // dist_zero is only valid for ins_grp == 0 && copy_grp <= 1.
        _ => unreachable!("dist_zero only passed for ins < 8 && copy < 16"),
    };
    ((range << 6) | ((ins_code & 7) << 3) | (copy_code & 7)) as u16
}

/// Encode `distance` (`>= 1`) with `NPOSTFIX = 0, NDIRECT = 0` into `(dcode, extra_val, extra_bits)`.
fn encode_distance(distance: usize) -> (u16, u32, u8) {
    // d = distance + 3 >= 4.
    // Let nbits = floor(log2(d)) - 1 >= 1, lcode = 2 * (nbits - 1) + ((d >> nbits) & 1),
    // extra = d & ((1 << nbits) - 1), dcode = 16 + lcode.
    let d = distance + 3;
    let high_bit = (usize::BITS - 1 - d.leading_zeros()) as usize;
    let nbits = high_bit - 1;
    let half = (d >> nbits) & 1;
    let lcode = 2 * (nbits - 1) + half;
    let extra = (d & ((1usize << nbits) - 1)) as u32;
    ((16 + lcode) as u16, extra, nbits as u8)
}

/// Build length-limited canonical Huffman code lengths (`<= max_bits`) from symbol frequencies.
fn build_code_lengths(freqs: &[u32], max_bits: u8) -> Vec<u8> {
    let n = freqs.len();
    let mut active: Vec<(u32, usize)> = freqs
        .iter()
        .enumerate()
        .filter_map(|(i, &f)| (f > 0).then_some((f, i)))
        .collect();
    let mut lengths = vec![0u8; n];
    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[active[0].1] = 1;
        return lengths;
    }

    // Standard Huffman tree construction; if depth exceeds `max_bits`, scale frequencies up and retry
    // (converges in a few iterations because compressing the dynamic range flattens the tree).
    let mut min_freq = 1u32;
    loop {
        let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<(u64, usize)>> =
            std::collections::BinaryHeap::with_capacity(active.len());
        let mut nodes: Vec<(Option<usize>, Option<usize>, Option<usize>)> =
            Vec::with_capacity(active.len() * 2);
        for &(f, sym) in &active {
            let idx = nodes.len();
            nodes.push((None, None, Some(sym)));
            heap.push(std::cmp::Reverse((u64::from(f.max(min_freq)), idx)));
        }
        while heap.len() > 1 {
            let Some(std::cmp::Reverse((wa, a))) = heap.pop() else {
                break;
            };
            let Some(std::cmp::Reverse((wb, b))) = heap.pop() else {
                break;
            };
            let idx = nodes.len();
            nodes.push((Some(a), Some(b), None));
            heap.push(std::cmp::Reverse((wa + wb, idx)));
        }
        let Some(std::cmp::Reverse((_, root))) = heap.pop() else {
            break;
        };
        lengths.fill(0);
        let mut stack = vec![(root, 0u8)];
        let mut deepest = 0u8;
        while let Some((idx, depth)) = stack.pop() {
            let (left, right, sym) = nodes[idx];
            if let Some(s) = sym {
                lengths[s] = depth;
                deepest = deepest.max(depth);
            } else {
                if let Some(l) = left {
                    stack.push((l, depth + 1));
                }
                if let Some(ri) = right {
                    stack.push((ri, depth + 1));
                }
            }
        }
        if deepest <= max_bits {
            return lengths;
        }
        // Raise floor to flatten the tree until all lengths fit in `max_bits`.
        let max_f = active.iter().map(|&(f, _)| f).max().unwrap_or(1);
        if min_freq >= max_f {
            // Uniform lengths: ceil(log2(k)) <= 10 for all Brotli alphabets (<= 704).
            for (f, _) in &mut active {
                *f = 1;
            }
        } else {
            min_freq = min_freq.saturating_mul(2).max(2);
        }
    }
    lengths
}

fn canonical_codes(lengths: &[u8]) -> Vec<(u16, u8)> {
    let mut counts = [0u32; MAX_CODE_BITS + 1];
    let mut max_bits = 0usize;
    for &l in lengths {
        if l > 0 {
            counts[usize::from(l)] += 1;
            max_bits = max_bits.max(usize::from(l));
        }
    }
    let mut next_code = [0u16; MAX_CODE_BITS + 1];
    let mut code = 0u32;
    for bits in 1..=max_bits {
        code = (code + counts[bits - 1]) << 1;
        next_code[bits] = code as u16;
    }
    lengths
        .iter()
        .map(|&l| {
            if l == 0 {
                (0, 0)
            } else {
                let c = next_code[usize::from(l)];
                next_code[usize::from(l)] = c.wrapping_add(1);
                (reverse_bits(c, l), l)
            }
        })
        .collect()
}

fn write_cl_len(w: &mut BitWriter, len: u8) {
    match len {
        0 => w.write_bits(0b00, 2),
        4 => w.write_bits(0b01, 2),
        3 => w.write_bits(0b10, 2),
        2 => w.write_bits(0b011, 3),
        1 => w.write_bits(0b0111, 4),
        5 => w.write_bits(0b1111, 4),
        _ => unreachable!("code-length code lengths are in 0..=5"),
    }
}

/// Write a prefix code (simple for 1..=4 symbols, complex canonical otherwise) and return the
/// `(reversed_code, bit_len)` table for encoding symbols.
fn write_prefix_code(w: &mut BitWriter, lengths: &[u8]) -> Vec<(u16, u8)> {
    let alphabet_size = lengths.len();
    let active: Vec<usize> = lengths
        .iter()
        .enumerate()
        .filter_map(|(i, &l)| (l > 0).then_some(i))
        .collect();
    if active.is_empty() {
        // Emit a trivial single-symbol prefix code for symbol 0.
        w.write_bits(1, 2); // H = 1 (simple)
        w.write_bits(0, 2); // NSYM - 1 = 0
        w.write_bits(0, alphabet_bits(alphabet_size));
        return vec![(0, 0); alphabet_size];
    }
    if active.len() <= 4 {
        w.write_bits(1, 2); // H = 1 (simple)
        w.write_bits((active.len() - 1) as u32, 2);
        let abits = alphabet_bits(alphabet_size);
        let mut norm = vec![0u8; alphabet_size];
        match active.len() {
            1 => {
                w.write_bits(active[0] as u32, abits);
                return vec![(0, 0); alphabet_size];
            }
            2 => {
                w.write_bits(active[0] as u32, abits);
                w.write_bits(active[1] as u32, abits);
                norm[active[0]] = 1;
                norm[active[1]] = 1;
            }
            3 => {
                w.write_bits(active[0] as u32, abits);
                w.write_bits(active[1] as u32, abits);
                w.write_bits(active[2] as u32, abits);
                norm[active[0]] = 1;
                norm[active[1]] = 2;
                norm[active[2]] = 2;
            }
            4 => {
                for &s in &active {
                    w.write_bits(s as u32, abits);
                    norm[s] = 2;
                }
                w.write_bits(0, 1); // tree-select = 0 ([2, 2, 2, 2])
            }
            _ => unreachable!(),
        }
        return canonical_codes(&norm);
    }

    // Complex prefix code (H = 0). Encode symbol lengths up to the last non-zero symbol.
    let last_nonzero = lengths.iter().rposition(|&l| l > 0).unwrap_or(0);
    let trimmed = &lengths[..=last_nonzero];

    // RLE-encode zero runs of length >= 3 using RFC 7932 § 3.5 accumulating code 17.
    let mut tokens: Vec<(u8, u8, u8)> = Vec::with_capacity(trimmed.len());
    let mut i = 0;
    while i < trimmed.len() {
        if trimmed[i] == 0 {
            let mut run = 0;
            while i + run < trimmed.len() && trimmed[i + run] == 0 {
                run += 1;
            }
            if run >= 3 {
                let mut digits = Vec::new();
                let mut rem = run - 2;
                while rem > 0 {
                    rem -= 1;
                    digits.push((rem & 7) as u8);
                    rem >>= 3;
                }
                for &d in digits.iter().rev() {
                    tokens.push((17, d, 3));
                }
            } else {
                for _ in 0..run {
                    tokens.push((0, 0, 0));
                }
            }
            i += run;
            continue;
        }
        tokens.push((trimmed[i], 0, 0));
        i += 1;
    }

    let mut cl_freqs = [0u32; 18];
    for &(sym, _, _) in &tokens {
        cl_freqs[usize::from(sym)] += 1;
    }
    let cl_lengths = build_code_lengths(&cl_freqs, 5);
    let cl_codes = canonical_codes(&cl_lengths);

    // Emit H = 0 and code-length code lengths until space == 0 (or all 18 entries).
    w.write_bits(0, 2);
    let mut space = 32i32;
    let cl_nonzero = cl_lengths.iter().filter(|&&l| l > 0).count();
    for &idx in &CL_ORDER {
        let l = cl_lengths[idx];
        write_cl_len(w, l);
        if l > 0 {
            space -= 32 >> l;
            if space <= 0 {
                break;
            }
        }
    }
    // Emit the code-length tokens.
    for &(sym, extra, extra_bits) in &tokens {
        if cl_nonzero > 1 {
            let (c, len) = cl_codes[usize::from(sym)];
            w.write_bits(u32::from(c), len);
        }
        if extra_bits > 0 {
            w.write_bits(u32::from(extra), extra_bits);
        }
    }
    canonical_codes(lengths)
}

/// Find LZ77 commands for `block` using a 4-byte hash chain over the sliding window.
fn lz77_tokenize(block: &[u8]) -> Vec<Command> {
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const CHAIN_LIMIT: usize = 16;

    let hash4 = |p: &[u8]| -> usize {
        let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
        ((v.wrapping_mul(0x1e35_a7bd)) >> (32 - HASH_BITS)) as usize
    };

    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; block.len()];
    let mut commands = Vec::new();

    let mut pos = 0usize;
    let mut lit_start = 0usize;

    while pos + 4 <= block.len() {
        let h = hash4(&block[pos..pos + 4]);
        let mut cand = head[h];
        prev[pos] = cand;
        head[h] = pos as u32;

        let mut best_len = 3usize;
        let mut best_dist = 0usize;
        let max_len = (block.len() - pos).min(16_384);
        let mut steps = 0usize;
        while cand != u32::MAX && steps < CHAIN_LIMIT {
            let cpos = cand as usize;
            let dist = pos - cpos;
            if dist > ENC_WINDOW_SIZE || best_len >= max_len {
                break;
            }
            if block[cpos + best_len] == block[pos + best_len] && block[cpos..cpos + 4] == block[pos..pos + 4]
            {
                let mut l = 4usize;
                while l < max_len && block[cpos + l] == block[pos + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best_dist = dist;
                    if l >= 128 {
                        break;
                    }
                }
            }
            cand = prev[cpos];
            steps += 1;
        }

        if best_len >= 4 {
            commands.push(Command {
                lit_start,
                lit_len: pos - lit_start,
                copy_len: best_len,
                distance: best_dist,
            });
            let end = pos + best_len;
            pos += 1;
            while pos < end && pos + 4 <= block.len() {
                let hh = hash4(&block[pos..pos + 4]);
                prev[pos] = head[hh];
                head[hh] = pos as u32;
                pos += 1;
            }
            pos = end;
            lit_start = pos;
        } else {
            pos += 1;
        }
    }

    if lit_start < block.len() {
        commands.push(Command {
            lit_start,
            lit_len: block.len() - lit_start,
            copy_len: 0,
            distance: 0,
        });
    }

    commands
}

fn write_mlen_header(w: &mut BitWriter, is_last: bool, mlen: usize) {
    w.write_bits(u32::from(is_last), 1);
    if is_last {
        w.write_bits(0, 1); // ISLASTEMPTY = 0
    }
    let m = (mlen - 1) as u32;
    if m < (1 << 16) {
        w.write_bits(0, 2); // 4 nibbles
        w.write_bits(m, 16);
    } else if m < (1 << 20) {
        w.write_bits(1, 2); // 5 nibbles
        w.write_bits(m, 20);
    } else {
        w.write_bits(2, 2); // 6 nibbles
        w.write_bits(m, 24);
    }
}

fn write_compressed_block_into(w: &mut BitWriter, block: &[u8], is_last: bool, last_dist: &mut usize) {
    let cmds = lz77_tokenize(block);
    let mut lit_freqs = [0u32; 256];
    let mut cmd_freqs = [0u32; 704];
    let mut dist_freqs = [0u32; 64];

    struct EncodedCmd {
        cmd_sym: u16,
        ins_extra: u32,
        ins_extra_bits: u8,
        copy_extra: u32,
        copy_extra_bits: u8,
        lit_start: usize,
        lit_len: usize,
        dist_sym: Option<(u16, u32, u8)>,
    }

    let mut encoded = Vec::with_capacity(cmds.len());

    for c in &cmds {
        for &b in &block[c.lit_start..c.lit_start + c.lit_len] {
            lit_freqs[usize::from(b)] += 1;
        }
        let (ins_code, ins_extra, ins_extra_bits) = find_insert_code(c.lit_len);
        if c.copy_len == 0 {
            let cmd_sym = combine_cmd(ins_code, 0, false);
            cmd_freqs[usize::from(cmd_sym)] += 1;
            encoded.push(EncodedCmd {
                cmd_sym,
                ins_extra,
                ins_extra_bits,
                copy_extra: 0,
                copy_extra_bits: 0,
                lit_start: c.lit_start,
                lit_len: c.lit_len,
                dist_sym: None,
            });
            continue;
        }
        let (copy_code, copy_extra, copy_extra_bits) = find_copy_code(c.copy_len);
        let can_zero = c.distance == *last_dist && ins_code < 8 && copy_code < 16;
        let cmd_sym = combine_cmd(ins_code, copy_code, can_zero);
        cmd_freqs[usize::from(cmd_sym)] += 1;
        let dist_sym = if can_zero {
            None
        } else {
            let (dsym, dextra, dbits) = encode_distance(c.distance);
            dist_freqs[usize::from(dsym)] += 1;
            *last_dist = c.distance;
            Some((dsym, dextra, dbits))
        };
        encoded.push(EncodedCmd {
            cmd_sym,
            ins_extra,
            ins_extra_bits,
            copy_extra,
            copy_extra_bits,
            lit_start: c.lit_start,
            lit_len: c.lit_len,
            dist_sym,
        });
    }

    let lit_lens = build_code_lengths(&lit_freqs, MAX_CODE_BITS as u8);
    let cmd_lens = build_code_lengths(&cmd_freqs, MAX_CODE_BITS as u8);
    let dist_lens = build_code_lengths(&dist_freqs, MAX_CODE_BITS as u8);

    write_mlen_header(w, is_last, block.len());
    if !is_last {
        w.write_bits(0, 1); // ISUNCOMPRESSED = 0
    }
    // NBLTYPESL = 1, NBLTYPESI = 1, NBLTYPESD = 1.
    w.write_bits(0, 3);
    // NPOSTFIX = 0 (2 bits), NDIRECT = 0 (4 bits).
    w.write_bits(0, 6);
    // Literal context mode for block type 0: LSB6 (00).
    w.write_bits(0, 2);
    // NTREESL = 1, NTREESD = 1.
    w.write_bits(0, 2);

    let lit_codes = write_prefix_code(w, &lit_lens);
    let cmd_codes = write_prefix_code(w, &cmd_lens);
    let dist_codes = write_prefix_code(w, &dist_lens);

    for ec in &encoded {
        let (cc, cl) = cmd_codes[usize::from(ec.cmd_sym)];
        w.write_bits(u32::from(cc), cl);
        w.write_bits(ec.ins_extra, ec.ins_extra_bits);
        w.write_bits(ec.copy_extra, ec.copy_extra_bits);
        for &b in &block[ec.lit_start..ec.lit_start + ec.lit_len] {
            let (lc, ll) = lit_codes[usize::from(b)];
            w.write_bits(u32::from(lc), ll);
        }
        if let Some((dsym, dextra, dbits)) = ec.dist_sym {
            let (dc, dl) = dist_codes[usize::from(dsym)];
            w.write_bits(u32::from(dc), dl);
            w.write_bits(dextra, dbits);
        }
    }
}

/// Compress `input` as a valid RFC 7932 Brotli stream.
///
/// Uses LZ77 matching and length-limited canonical prefix codes per meta-block, automatically
/// falling back to an uncompressed meta-block when `input` does not compress smaller.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    let mut w = BitWriter::new(input.len() / 2 + 16);
    // Stream header: WBITS = 16 (single 0 bit).
    w.write_bits(0, 1);
    if input.is_empty() {
        // ISLAST = 1, ISLASTEMPTY = 1.
        w.write_bits(0b11, 2);
        return w.finish();
    }

    // Try compressed encoding first; for incompressible inputs, fall back to uncompressed framing.
    let mut compressed = BitWriter::new(input.len() / 2 + 16);
    compressed.write_bits(0, 1); // WBITS = 16
    let chunks: Vec<&[u8]> = input.chunks(ENC_META_BLOCK_MAX).collect();
    let mut last_dist = 4usize; // Initial most-recent dist_rb[3] = 4 (RFC 7932 § 4).
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        write_compressed_block_into(&mut compressed, chunk, is_last, &mut last_dist);
    }
    let comp_bytes = compressed.finish();

    if comp_bytes.len() <= input.len() + 6 {
        return comp_bytes;
    }

    // Fallback: uncompressed meta-blocks + empty last block.
    for chunk in input.chunks(ENC_META_BLOCK_MAX) {
        write_mlen_header(&mut w, false, chunk.len());
        w.write_bits(1, 1); // ISUNCOMPRESSED = 1
        w.write_bytes_aligned(chunk);
    }
    w.write_bits(0b11, 2); // ISLAST = 1, ISLASTEMPTY = 1
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brotli_round_trips_empty_small_json_and_incompressible_inputs() {
        let json_sample = serde_json::json!({
            "schema": "regia.viewer_package/1",
            "format_version": 2,
            "groups": (0..32).map(|i| serde_json::json!({
                "group": format!("Group-{i}"),
                "visual": true,
                "values": ["Titanium", "14K Rose Gold", "14K Yellow Gold", "18K White Gold"]
            })).collect::<Vec<_>>()
        })
        .to_string()
        .into_bytes();

        // Deterministic pseudo-random (incompressible) bytes.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let random: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            })
            .collect();

        let repeated = b"regia_product_viewer_brotli_test_".repeat(500);
        let single_byte = vec![0x42u8; 2000];
        let two_bytes: Vec<u8> = (0usize..1000)
            .map(|i| if i.is_multiple_of(2) { b'A' } else { b'B' })
            .collect();
        let three_bytes: Vec<u8> = (0..1000).map(|i| b'A' + (i % 3) as u8).collect();
        let four_bytes: Vec<u8> = (0..1000).map(|i| b'A' + (i % 4) as u8).collect();
        let dist4_first = b"abcdabcdabcdabcd".repeat(32);
        let dist16_first = b"0123456789abcdef0123456789abcdef".repeat(32);

        for (label, data) in [
            ("empty", Vec::new()),
            ("one", vec![b'x']),
            ("single_repeated", single_byte),
            ("two_syms", two_bytes),
            ("three_syms", three_bytes),
            ("four_syms", four_bytes),
            ("dist4_first", dist4_first),
            ("dist16_first", dist16_first),
            ("repeated", repeated),
            ("json", json_sample.clone()),
            ("random", random),
        ] {
            let br = compress(&data);
            let back = decompress(&br, data.len() as u64 + 64)
                .unwrap_or_else(|e| panic!("{label}: decompress failed: {e}"));
            assert_eq!(back, data, "{label}: round-trip mismatch");
        }

        // JSON must actually compress significantly smaller.
        let br_json = compress(&json_sample);
        assert!(
            br_json.len() * 2 < json_sample.len(),
            "expected >50% compression on JSON: raw {}, br {}",
            json_sample.len(),
            br_json.len()
        );
    }

    #[test]
    fn brotli_enforces_output_cap_and_rejects_corrupt_streams() {
        let data = b"hello world ".repeat(1000);
        let br = compress(&data);
        let err = decompress(&br, 100).expect_err("must refuse output over cap");
        assert_eq!(err.code, "pack_too_large");

        // Truncated streams fail cleanly without panicking.
        for cut in 0..br.len() {
            let _ = decompress(&br[..cut], data.len() as u64 + 64);
        }
        // Single-bit flips fail cleanly or produce valid bounded output without panicking.
        for i in 0..br.len().min(64) {
            let mut mutated = br.clone();
            mutated[i] ^= 0x55;
            let _ = decompress(&mutated, data.len() as u64 + 64);
        }
    }

    #[test]
    fn brotli_decodes_rfc7932_initial_distance_ring_fixtures() {
        // Independent RFC 7932 streams generated by reference `brotli 1.2.1 -c` at qualities 6 and 11
        // whose first copy exercises the initial distance ring buffer `[16, 15, 11, 4]` (oldest to
        // newest, so last distance = 4) and short-code offsets without using the static dictionary.
        let rep4 = b"abcd".repeat(64);
        let rep11 = b"0123456789A".repeat(32);
        let rep15 = b"0123456789ABCDE".repeat(32);
        let rep16 = b"0123456789ABCDEF".repeat(32);
        let rep3 = b"xyz".repeat(64);
        let rep5 = b"qwert".repeat(64);
        let rep10 = b"0123456789".repeat(32);
        let rep12 = b"0123456789AB".repeat(32);

        let fixtures: &[(&str, &[u8], &[u8])] = &[
            (
                "rep4_q6",
                &[
                    0x1f, 0xff, 0x00, 0x00, 0xa4, 0xc3, 0xc4, 0xc6, 0xc8, 0xc4, 0x68, 0x01, 0xd8, 0xb0, 0x01,
                ],
                &rep4,
            ),
            (
                "rep4_q11",
                &[
                    0x1f, 0xff, 0x00, 0xf8, 0xa5, 0xc3, 0xc4, 0xc6, 0xc8, 0xc4, 0x68, 0x01, 0x80, 0x0d, 0x1b,
                ],
                &rep4,
            ),
            (
                "rep11_q6",
                &[
                    0x1f, 0x5f, 0x01, 0x00, 0xc4, 0x0d, 0xc6, 0xe6, 0xa5, 0xac, 0x69, 0x10, 0x18, 0x41, 0x0f,
                    0xa0, 0x9c, 0xea, 0xd9, 0x7b,
                ],
                &rep11,
            ),
            (
                "rep11_q11",
                &[
                    0x1f, 0x5f, 0x01, 0xf8, 0xc5, 0x0d, 0xc6, 0xe6, 0xa5, 0xac, 0x69, 0x10, 0x18, 0x01, 0xf4,
                    0x00, 0xca, 0xa9, 0x9e, 0xbd, 0x07,
                ],
                &rep11,
            ),
            (
                "rep15_q6",
                &[
                    0x1f, 0xdf, 0x01, 0x00, 0x44, 0x85, 0x71, 0xb1, 0xee, 0x50, 0x64, 0x30, 0x18, 0x42, 0x8b,
                    0x20, 0x16, 0x35, 0x8f, 0xac, 0x9e, 0xbd, 0x07,
                ],
                &rep15,
            ),
            (
                "rep15_q11",
                &[
                    0x1f, 0xdf, 0x01, 0xf8, 0x45, 0x85, 0x71, 0xb1, 0xee, 0x50, 0x64, 0x30, 0x18, 0x02, 0xb4,
                    0x08, 0x62, 0x51, 0xf3, 0xc8, 0xea, 0xd9, 0x7b,
                ],
                &rep15,
            ),
            (
                "rep16_q6",
                &[
                    0x1f, 0xff, 0x01, 0x00, 0xe4, 0xc1, 0xb8, 0x79, 0x03, 0xa7, 0x83, 0xc1, 0x18, 0x54, 0x05,
                    0x24, 0x16, 0x35, 0x8f, 0xac, 0x9e, 0xbd, 0x07,
                ],
                &rep16,
            ),
            (
                "rep16_q11",
                &[
                    0x1f, 0xff, 0x01, 0xf8, 0xe5, 0xc1, 0xb8, 0x79, 0x03, 0xa7, 0x83, 0xc1, 0x18, 0x40, 0x55,
                    0x40, 0x62, 0x51, 0xf3, 0xc8, 0xea, 0xd9, 0x7b,
                ],
                &rep16,
            ),
            (
                "rep3_q6",
                &[
                    0x1f, 0xbf, 0x00, 0x00, 0x24, 0xf1, 0xf2, 0xf4, 0x42, 0xb3, 0x20, 0x6e, 0x0d,
                ],
                &rep3,
            ),
            (
                "rep5_q6",
                &[
                    0x1f, 0x3f, 0x01, 0x00, 0x04, 0x36, 0xc6, 0xc6, 0x5b, 0xf2, 0x95, 0xa0, 0x58, 0x2d, 0x8a,
                    0xba, 0xa7, 0x01,
                ],
                &rep5,
            ),
            (
                "rep10_q6",
                &[
                    0x1f, 0x3f, 0x01, 0x00, 0xc4, 0x0d, 0xc6, 0xe6, 0x25, 0x8d, 0x18, 0x30, 0x14, 0xe0, 0xa0,
                    0x9c, 0xce, 0xde, 0x03,
                ],
                &rep10,
            ),
            (
                "rep12_q6",
                &[
                    0x1f, 0x7f, 0x01, 0x00, 0xc4, 0x0d, 0xc6, 0xe6, 0x25, 0xcc, 0xa9, 0x41, 0x60, 0x2c, 0xba,
                    0x80, 0x72, 0x64, 0xf5, 0xec, 0x3d,
                ],
                &rep12,
            ),
        ];

        for &(label, encoded, expected) in fixtures {
            let decoded = decompress(encoded, expected.len() as u64 + 64)
                .unwrap_or_else(|e| panic!("{label}: decompress failed: {e}"));
            assert_eq!(decoded, expected, "{label}: decoded output differed");
        }
    }

    #[test]
    fn brotli_encoder_uses_rfc7932_initial_last_dist_four() {
        // First LZ77 match is lit_len=4 (ins_code=4 < 8), copy_len=60 (copy_code=15 < 16), dist=4.
        // With RFC 7932 initial `last_dist = 4`, the encoder emits an implicit distance-0 command
        // (`cmd < 128`, range 0 or 1).
        let data = b"abcd".repeat(16);
        let encoded = compress(&data);
        let back = decompress(&encoded, data.len() as u64 + 64).expect("round-trip");
        assert_eq!(back, data);

        // Parse the compressed meta-block header up to the first insert-and-copy command symbol.
        let mut r = BitReader::new(&encoded);
        let wbits = read_wbits(&mut r).expect("wbits");
        assert_eq!(wbits, ENC_WBITS);
        let is_last = r.read_bits(1).expect("is_last") != 0;
        assert!(is_last);
        let is_last_empty = r.read_bits(1).expect("is_last_empty") != 0;
        assert!(!is_last_empty);
        let mnibbles = (r.read_bits(2).expect("mnibbles") + 4) as u8;
        let mlen = r.read_bits(mnibbles * 4).expect("mlen") as usize + 1;
        assert_eq!(mlen, data.len());
        let lit_track = BlockTrack::read(&mut r).expect("lit_track");
        let cmd_track = BlockTrack::read(&mut r).expect("cmd_track");
        let dist_track = BlockTrack::read(&mut r).expect("dist_track");
        let npostfix = r.read_bits(2).expect("npostfix") as usize;
        let ndirect = (r.read_bits(4).expect("ndirect") as usize) << npostfix;
        for _ in 0..lit_track.num_types {
            let _ = r.read_bits(2).expect("context_mode");
        }
        let ntrees_l = read_var_u16(&mut r).expect("ntrees_l");
        let _ = read_context_map(&mut r, lit_track.num_types * 64, ntrees_l).expect("lit_cmap");
        let ntrees_d = read_var_u16(&mut r).expect("ntrees_d");
        let _ = read_context_map(&mut r, dist_track.num_types * 4, ntrees_d).expect("dist_cmap");
        for _ in 0..ntrees_l {
            let _ = read_prefix_code(&mut r, 256).expect("lit_tree");
        }
        let mut cmd_trees = Vec::with_capacity(cmd_track.num_types);
        for _ in 0..cmd_track.num_types {
            cmd_trees.push(read_prefix_code(&mut r, 704).expect("cmd_tree"));
        }
        let dist_alphabet = 16 + ndirect + (48 << npostfix);
        for _ in 0..ntrees_d {
            let _ = read_prefix_code(&mut r, dist_alphabet).expect("dist_tree");
        }
        let first_cmd = cmd_trees[0].decode(&mut r).expect("first_cmd") as usize;
        let (_, _, dist_zero) = CMD_RANGES[first_cmd >> 6];
        assert!(
            dist_zero,
            "expected implicit distance-0 command for initial distance 4, got cmd={first_cmd} (range={})",
            first_cmd >> 6
        );
    }

    #[test]
    fn brotli_interoperates_with_system_brotli_cli() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let ver = Command::new("brotli").arg("--version").output();
        let available = matches!(&ver, Ok(out) if out.status.success());
        if !available {
            assert!(
                std::env::var_os("CI").is_none(),
                "system `brotli` binary is missing on CI host"
            );
            return;
        }

        let run_brotli = |args: &[&str], input: &[u8]| -> Vec<u8> {
            let mut child = Command::new("brotli")
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn brotli");
            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(input)
                .expect("write stdin");
            let output = child.wait_with_output().expect("wait brotli");
            assert!(
                output.status.success(),
                "system brotli {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };

        let json_sample = serde_json::json!({
            "schema": "regia.viewer_package/1",
            "format_version": 2,
            "items": (0..64).map(|i| format!("part:shared/bezel_{i}@1")).collect::<Vec<_>>()
        })
        .to_string()
        .into_bytes();
        let rep4_16 = b"abcd".repeat(16);
        let rep4_64 = b"abcd".repeat(64);
        let rep11_32 = b"0123456789A".repeat(32);
        let rep15_32 = b"0123456789ABCDE".repeat(32);
        let rep16_32 = b"0123456789ABCDEF".repeat(32);
        let rep3_64 = b"xyz".repeat(64);
        let rep5_64 = b"qwert".repeat(64);
        let mut multi_dist = Vec::new();
        multi_dist.extend_from_slice(&rep4_16);
        multi_dist.extend_from_slice(&rep11_32);
        multi_dist.extend_from_slice(&rep15_32);
        multi_dist.extend_from_slice(&rep16_32);

        // Direction 1: our encoder -> system `brotli -d`.
        for (label, sample) in [
            ("json", json_sample.as_slice()),
            ("rep4_16_initial_dist_zero", rep4_16.as_slice()),
            ("rep4_64", rep4_64.as_slice()),
            ("rep16_32", rep16_32.as_slice()),
            ("multi_dist", multi_dist.as_slice()),
        ] {
            let encoded = compress(sample);
            let decoded = run_brotli(&["-d"], &encoded);
            assert_eq!(
                decoded, sample,
                "{label}: system brotli -d output differed from input"
            );
        }

        // Direction 2: system `brotli -c` -> our decoder (inputs stay inside the sliding window and
        // do not reference the omitted static dictionary).
        for (label, sample) in [
            ("rep4_64", rep4_64.as_slice()),
            ("rep11_32", rep11_32.as_slice()),
            ("rep15_32", rep15_32.as_slice()),
            ("rep16_32", rep16_32.as_slice()),
            ("rep3_64", rep3_64.as_slice()),
            ("rep5_64", rep5_64.as_slice()),
        ] {
            for q in ["1", "6", "11"] {
                let encoded = run_brotli(&["-c", "-q", q], sample);
                let decoded = decompress(&encoded, sample.len() as u64 + 64)
                    .unwrap_or_else(|e| panic!("{label} (q={q}): decompress failed: {e}"));
                assert_eq!(
                    decoded, sample,
                    "{label} (q={q}): decompress of system brotli -c output differed"
                );
            }
        }
    }
}
