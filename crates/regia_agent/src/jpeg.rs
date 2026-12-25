// SPDX-License-Identifier: MPL-2.0
//! A small self-contained baseline JPEG encoder (ITU-T T.81 / ISO/IEC 10918-1) for the
//! `seeing.screenshot` `format: "jpeg"` reply (ADR-16282).
//!
//! Only what a screenshot reply needs: interleaved RGB in, YCbCr 4:2:0 chroma, the standard
//! (Annex K) quantization and Huffman tables, one interleaved baseline scan, no restart markers and
//! no metadata. The transform, tables and byte layout are the published ITU-T T.81 recommendation
//! (docs/provenance.md); the code is original and pulls no third-party encoder.

use std::f32::consts::PI;
use std::sync::OnceLock;

/// Encodes 8-bit interleaved RGB (`width * height * 3` bytes) as a baseline JPEG at `quality`
/// (1..=100, clamped) with 4:2:0 chroma subsampling.
///
/// # Errors
/// An RGB buffer that does not match its size.
pub(crate) fn encode_rgb(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("jpeg: the image is empty".into());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or("jpeg: the image is too large")?;
    if rgb.len() != expected {
        return Err(format!(
            "jpeg: a {width}x{height} image needs {expected} RGB bytes, has {}",
            rgb.len()
        ));
    }
    let w = width as usize;
    let h = height as usize;

    let ql = scale_quant(&QUANT_LUM, quality);
    let qc = scale_quant(&QUANT_CHR, quality);
    let dc_lum = build_huffman(&DC_LUM_BITS, &DC_LUM_VALS);
    let dc_chr = build_huffman(&DC_CHR_BITS, &DC_CHR_VALS);
    let ac_lum = build_huffman(&AC_LUM_BITS, &AC_LUM_VALS);
    let ac_chr = build_huffman(&AC_CHR_BITS, &AC_CHR_VALS);

    // RGB -> YCbCr (full resolution), then 4:2:0 subsample Cb/Cr.
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let mut y = vec![0f32; w * h];
    let mut cb = vec![0f32; cw * ch];
    let mut cr = vec![0f32; cw * ch];
    let mut counts = vec![0u32; cw * ch];
    for j in 0..h {
        for i in 0..w {
            let p = (j * w + i) * 3;
            let r = f32::from(rgb[p]);
            let g = f32::from(rgb[p + 1]);
            let b = f32::from(rgb[p + 2]);
            y[j * w + i] = 0.299 * r + 0.587 * g + 0.114 * b;
            let cbi = -0.168_736 * r - 0.331_264 * g + 0.5 * b + 128.0;
            let cri = 0.5 * r - 0.418_688 * g - 0.081_312 * b + 128.0;
            // Accumulate into the subsampled cell, then divide by the real pixel count so a partial
            // 2x2 cell at an odd edge still averages only the pixels it covers.
            let idx = (j / 2) * cw + i / 2;
            cb[idx] += cbi;
            cr[idx] += cri;
            counts[idx] += 1;
        }
    }
    for idx in 0..cw * ch {
        let n = counts[idx];
        if n != 0 {
            cb[idx] /= n as f32;
            cr[idx] /= n as f32;
        }
    }

    let mut out = Vec::new();
    // SOI
    push_marker(&mut out, 0xD8);

    // DQT: two tables (0 = luminance, 1 = chrominance), 64 zigzag-ordered bytes each.
    let mut dqt = Vec::with_capacity(2 + 2 * 65);
    dqt.push(0x00);
    dqt.extend(ql.iter().map(|&v| v as u8));
    dqt.push(0x01);
    dqt.extend(qc.iter().map(|&v| v as u8));
    push_segment(&mut out, 0xDB, &dqt);

    // SOF0: baseline, 8-bit, three components. Y sampled 2x2, Cb/Cr 1x1.
    let mut sof = Vec::with_capacity(6 + 3 * 3);
    sof.push(8);
    sof.extend_from_slice(&(height as u16).to_be_bytes());
    sof.extend_from_slice(&(width as u16).to_be_bytes());
    sof.push(3);
    sof.extend_from_slice(&[1, 0x22, 0x00]); // Y: id 1, 2x2, table 0
    sof.extend_from_slice(&[2, 0x11, 0x01]); // Cb: id 2, 1x1, table 1
    sof.extend_from_slice(&[3, 0x11, 0x01]); // Cr: id 3, 1x1, table 1
    push_segment(&mut out, 0xC0, &sof);

    // DHT: four tables (DC lum, DC chr, AC lum, AC chr).
    let mut dht = Vec::with_capacity(
        4 * 17 + DC_LUM_VALS.len() + DC_CHR_VALS.len() + AC_LUM_VALS.len() + AC_CHR_VALS.len(),
    );
    push_dht(&mut dht, 0x00, &DC_LUM_BITS, &DC_LUM_VALS);
    push_dht(&mut dht, 0x01, &DC_CHR_BITS, &DC_CHR_VALS);
    push_dht(&mut dht, 0x10, &AC_LUM_BITS, &AC_LUM_VALS);
    push_dht(&mut dht, 0x11, &AC_CHR_BITS, &AC_CHR_VALS);
    push_segment(&mut out, 0xC4, &dht);

    // SOS: one interleaved scan of three components. Y is sampled 2x2, Cb/Cr 1x1, so each 16x16
    // minimum coded unit holds four Y blocks then one Cb and one Cr block, in raster MCU order.
    let sos = vec![3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0];
    push_segment(&mut out, 0xDA, &sos);

    let mcu_w = w.div_ceil(16);
    let mcu_h = h.div_ceil(16);
    let y_blocks = quantize_plane(&y, w, h, mcu_w * 2, mcu_h * 2, &ql);
    let cb_blocks = quantize_plane(&cb, cw, ch, mcu_w, mcu_h, &qc);
    let cr_blocks = quantize_plane(&cr, cw, ch, mcu_w, mcu_h, &qc);

    let mut bw = BitWriter {
        out: Vec::new(),
        acc: 0,
        nbits: 0,
    };
    let (mut pred_y, mut pred_cb, mut pred_cr) = (0i32, 0i32, 0i32);
    for my in 0..mcu_h {
        for mx in 0..mcu_w {
            for dy in 0..2 {
                for dx in 0..2 {
                    let idx = (my * 2 + dy) * (mcu_w * 2) + (mx * 2 + dx);
                    encode_block(&mut bw, &y_blocks[idx], &mut pred_y, &dc_lum, &ac_lum);
                }
            }
            let idx = my * mcu_w + mx;
            encode_block(&mut bw, &cb_blocks[idx], &mut pred_cb, &dc_chr, &ac_chr);
            encode_block(&mut bw, &cr_blocks[idx], &mut pred_cr, &dc_chr, &ac_chr);
        }
    }
    bw.flush();
    out.extend_from_slice(&bw.out);

    // EOI
    push_marker(&mut out, 0xD9);
    Ok(out)
}

/// Level-shifts, DCTs and quantizes `plane` into `blocks_wide` x `blocks_high` quantized 8x8 blocks,
/// replicating the last row/column to pad a partial edge block (and any MCU-grid padding row).
fn quantize_plane(
    plane: &[f32],
    width: usize,
    height: usize,
    blocks_wide: usize,
    blocks_high: usize,
    quant: &[u16; 64],
) -> Vec<[i32; 64]> {
    let mut blocks = Vec::with_capacity(blocks_wide * blocks_high);
    for by in 0..blocks_high {
        for bx in 0..blocks_wide {
            let mut block = [0f32; 64];
            for y in 0..8 {
                let py = (by * 8 + y).min(height - 1);
                let row = py * width;
                for x in 0..8 {
                    let px = (bx * 8 + x).min(width - 1);
                    block[y * 8 + x] = plane[row + px] - 128.0;
                }
            }
            fdct(&mut block);
            let mut q = [0i32; 64];
            for (k, coeff) in q.iter_mut().enumerate() {
                let sample = block[ZIGZAG[k]];
                *coeff = (sample / quant[k] as f32).round() as i32;
            }
            blocks.push(q);
        }
    }
    blocks
}

/// Entropy-encodes one quantized block: DC differential + AC run-length, standard baseline Huffman.
fn encode_block(
    bw: &mut BitWriter,
    quantized: &[i32; 64],
    pred_dc: &mut i32,
    dc: &[(u16, u8)],
    ac: &[(u16, u8)],
) {
    let diff = quantized[0] - *pred_dc;
    *pred_dc = quantized[0];
    let s = category(diff);
    let (code, len) = dc[s as usize];
    bw.write(u32::from(code), u32::from(len));
    if s > 0 {
        write_vli(bw, diff, s);
    }
    let mut run = 0u32;
    for &v in &quantized[1..] {
        if v == 0 {
            run += 1;
        } else {
            // Runs of 16 zeros encode as ZRL symbols only up to a following non-zero; trailing
            // zeros are folded into the EOB below, so a run of 16 followed by more zeros is not
            // split prematurely into a ZRL.
            while run >= 16 {
                let (code, len) = ac[0xF0];
                bw.write(u32::from(code), u32::from(len));
                run -= 16;
            }
            let s = category(v);
            let (code, len) = ac[((run << 4) | s) as usize];
            bw.write(u32::from(code), u32::from(len));
            write_vli(bw, v, s);
            run = 0;
        }
    }
    if run > 0 {
        let (code, len) = ac[0x00];
        bw.write(u32::from(code), u32::from(len));
    }
}

/// The number of bits needed for `value`'s magnitude (0 for 0).
fn category(value: i32) -> u32 {
    let a = value.unsigned_abs();
    if a == 0 { 0 } else { 32 - a.leading_zeros() }
}

/// Writes the `s`-bit variable-length integer of `value` (JPEG Annex F.1.2.1.2).
fn write_vli(bw: &mut BitWriter, value: i32, s: u32) {
    let code = if value > 0 {
        value as u32
    } else {
        (value - 1) as u32 & ((1 << s) - 1)
    };
    bw.write(code, s);
}

/// The separable 2-D DCT-II with the JPEG scaling (each 1-D pass multiplies by `1/2 * C(u)`).
fn fdct(block: &mut [f32; 64]) {
    let mut tmp = [0f32; 64];
    for i in 0..8 {
        dct1d(&block[i * 8..i * 8 + 8], &mut tmp[i * 8..i * 8 + 8]);
    }
    for j in 0..8 {
        let mut col = [0f32; 8];
        for (i, item) in col.iter_mut().enumerate() {
            *item = tmp[i * 8 + j];
        }
        let mut out = [0f32; 8];
        dct1d(&col, &mut out);
        for (i, item) in out.iter().enumerate() {
            block[i * 8 + j] = *item;
        }
    }
}

fn dct1d(input: &[f32], output: &mut [f32]) {
    let cos = cos_table();
    for u in 0..8 {
        let mut sum = 0.0;
        for x in 0..8 {
            sum += input[x] * cos[u][x];
        }
        let scale = 0.5
            * if u == 0 {
                std::f32::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
        output[u] = sum * scale;
    }
}

fn cos_table() -> &'static [[f32; 8]; 8] {
    static COS: OnceLock<[[f32; 8]; 8]> = OnceLock::new();
    COS.get_or_init(|| {
        let mut t = [[0f32; 8]; 8];
        for (u, row) in t.iter_mut().enumerate() {
            for (x, cell) in row.iter_mut().enumerate() {
                *cell = (((2 * x + 1) as f32) * (u as f32) * PI / 16.0).cos();
            }
        }
        t
    })
}

/// Builds canonical Huffman codes from the Annex K `BITS`/`HUFFVAL` arrays, indexed by symbol.
fn build_huffman(bits: &[u8; 16], values: &[u8]) -> Vec<(u16, u8)> {
    let mut table = vec![(0u16, 0u8); 256];
    let mut code: u16 = 0;
    let mut k = 0;
    for len in 1..=16u8 {
        for _ in 0..bits[(len - 1) as usize] {
            table[values[k] as usize] = (code, len);
            k += 1;
            code += 1;
        }
        code <<= 1;
    }
    table
}

/// Appends one DHT table (`id` already encodes the class and table number) to `out`.
fn push_dht(out: &mut Vec<u8>, id: u8, bits: &[u8; 16], values: &[u8]) {
    out.push(id);
    out.extend_from_slice(bits);
    out.extend_from_slice(values);
}

/// Scales the Annex K base table by `quality` on the IJG 1..=100 scale.
fn scale_quant(base: &[u8; 64], quality: u8) -> [u16; 64] {
    let q = u32::from(quality.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut out = [0u16; 64];
    for (i, &b) in base.iter().enumerate() {
        out[i] = (((u32::from(b) * scale) + 50) / 100).clamp(1, 255) as u16;
    }
    out
}

fn push_marker(out: &mut Vec<u8>, marker: u8) {
    out.push(0xFF);
    out.push(marker);
}

fn push_segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    out.push(0xFF);
    out.push(marker);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

/// A bit writer with JPEG's 0xFF byte-stuffing and 1-bit final padding.
struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    nbits: u32,
}

impl BitWriter {
    fn write(&mut self, code: u32, n: u32) {
        debug_assert!(n > 0 && n <= 16 && code >> n == 0, "code exceeds {n} bits");
        self.acc = (self.acc << n) | code;
        self.nbits += n;
        while self.nbits >= 8 {
            self.nbits -= 8;
            let byte = (self.acc >> self.nbits) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
        self.acc &= if self.nbits == 0 { 0 } else { (1 << self.nbits) - 1 };
    }

    fn flush(&mut self) {
        if self.nbits > 0 {
            let pad = 8 - self.nbits;
            self.write((1 << pad) - 1, pad);
        }
    }
}

/// Zigzag order of the 8x8 coefficient block (T.81 Fig. A.6), from zigzag index to linear index.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7,
    14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39,
    46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Standard luminance quantization table (T.81 Annex K.1), zigzag order.
const QUANT_LUM: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17,
    22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78,
    87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

/// Standard chrominance quantization table (T.81 Annex K.2), zigzag order.
const QUANT_CHR: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// DC luminance Huffman code lengths and symbols (T.81 Annex K.3.1).
const DC_LUM_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_LUM_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// DC chrominance Huffman code lengths and symbols (T.81 Annex K.3.2).
const DC_CHR_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_CHR_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// AC luminance Huffman code lengths (T.81 Annex K.3.3): 162 symbols over lengths 1..=16.
const AC_LUM_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const AC_LUM_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22,
    0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33,
    0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34,
    0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55,
    0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76,
    0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96,
    0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5,
    0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4,
    0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1,
    0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// AC chrominance Huffman code lengths (T.81 Annex K.3.4).
const AC_CHR_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const AC_CHR_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13,
    0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62,
    0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29,
    0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54,
    0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
    0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94,
    0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3,
    0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2,
    0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea,
    0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];
