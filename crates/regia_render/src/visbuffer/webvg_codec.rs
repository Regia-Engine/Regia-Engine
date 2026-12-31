// SPDX-License-Identifier: Apache-2.0
// Portions ported from webgpu-virtual-mesh (https://github.com/ericflo/webgpu-virtual-mesh,
// commit 563e2b04bdfeeb52ebbcc7da6d061f2a433a4167), Apache-2.0 licence.
// Note: the upstream LICENSE appendix leaves the copyright line unfilled
// ("Copyright [yyyy] [name of copyright owner]"), and source files carry no
// separate copyright header.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Pure-Rust VMZ8 meshlet page codec and rANS entropy coders (`docs/specs/147-web-virtual-geometry.md`
//! §§ 2–3, ADR-15788).
//!
//! Ported from `src/engine/meshlet-decoder.ts`, `src/engine/vgs-codec.ts`,
//! `tools/vgm-builder/cluster_dag.hpp`, `tools/vgm-builder/vgm_format.hpp`, and
//! `tools/pack-static.mjs` in `webgpu-virtual-mesh` at commit
//! `563e2b04bdfeeb52ebbcc7da6d061f2a433a4167`:
//! - Active-frontier Edgebreaker connectivity (six symbols `0..=5`, code 5 closes a ring edge).
//! - Deterministic global integer position lattice ([`QuantGrid`]) and octahedral normal quantizer.
//! - VMZ8 two-pass predictive page encoder/decoder (inter-cluster seam-edge zippering,
//!   multi-parallelogram + Wiener plane lifting, page-wide 360-degree geometric normals).
//! - Four-way interleaved 11-bit rANS (`M = 2048`, `L = 2^20`) for attribute streams and
//!   Order-1 8-bit 6-context rANS (`M = 256`, `L = 2^20`) for connectivity symbols.
//!
//! No GPU types, no IO, no global mutable scratch: safe to run on native threads and wasm workers.

use super::webvg_pack::WebvgError;

/// Little-endian magic of a VMZ8 page codec blob (`b"VMZ8"`).
pub const VMZ8_MAGIC: u32 = 0x385A_4D56;
/// VMZ8 flag bit 0: vertices carry 16-bit linear UVs instead of 6-bit cavity.
pub const VMZ8_FLAG_HAS_UVS: u32 = 1 << 0;
/// VMZ8 flag bit 1: 15-bit position lattice (`0..=32767`) instead of 14-bit (`0..=16383`).
pub const VMZ8_FLAG_POS15: u32 = 1 << 1;
/// VMZ8 flag bit 4: bit-packed GPU pool / VMZ8 wire page marker (`16`).
pub const VMZ8_FLAG_BITPACKED: u32 = 1 << 4;
/// VMZ8 flag bit 5: Regia rANS-compressed VMZ8 page carrying cluster metadata (`32`).
pub const VMZ8_FLAG_RANS_REGIA: u32 = 1 << 5;

/// Fixed-point frequency precision of the 4-way interleaved rANS coder (`11` bits).
pub const RANS4_BITS: u32 = 11;
/// Frequency total `M = 2048` for 4-way interleaved rANS.
pub const RANS4_M: usize = 1 << RANS4_BITS;
/// Frequency mask `M - 1 = 2047` for 4-way interleaved rANS.
pub const RANS4_MASK: u32 = (RANS4_M as u32) - 1;
/// Renormalization lower bound `L = 2^20` for 4-way interleaved rANS.
pub const RANS4_L: u32 = 1 << 20;

/// Fixed-point frequency precision of the Order-1 Edgebreaker rANS coder (`8` bits).
pub const RANS1_BITS: u32 = 8;
/// Frequency total `M = 256` for Order-1 Edgebreaker rANS.
pub const RANS1_M: usize = 1 << RANS1_BITS;
/// Renormalization lower bound `L = 2^20` for Order-1 Edgebreaker rANS.
pub const RANS1_L: u32 = 1 << 20;
/// Alphabet size (`6`: symbols `0..=5`) and context count for Order-1 Edgebreaker rANS.
pub const RANS1_ALPHA: usize = 6;

/// The 18 VMZ8 chunk indices coded by 4-way interleaved 11-bit rANS4 (`0 = clHdr`, `2..=18` =
/// predictive attribute streams; chunk `1` is Order-1 rANS1 `sEb`, chunk `19` is verbatim `sRawBits`).
pub const VGS1_R4_CHUNKS: [usize; 18] = [0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18];

/// Linear UV quantization scale (`1 / 2048` lattice covering `[-16, +16]` in biased `u16`).
const UV_QUANT_SCALE: f64 = 2048.0;

/// Hard upper bound on any single decoded VMZ8 stream length to prevent OOM on hostile fuzz input.
const MAX_VMZ8_STREAM_BYTES: usize = 4 * 1024 * 1024;
/// Hard upper bound on cluster count per VMZ8 page.
const MAX_VMZ8_CLUSTERS: usize = 4096;
/// Hard upper bound on decoded GPU bit-pack bytes per VMZ8 page.
const MAX_VMZ8_GPU_BYTES: usize = 4 * 1024 * 1024;

/// Zero words after the last cluster of a decoded page. A shader bit reader always loads the word
/// after the one it starts in, so the last field of a page needs one word behind it. The page
/// header's decoded size counts it.
const VMZ8_GPU_GUARD_WORDS: usize = 1;

/// Deterministic integer position lattice ported from `QuantGrid` in `vgm_format.hpp`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuantGrid {
    /// Minimum corner of the quantized bounding box.
    pub min_b: [f32; 3],
    /// Box extent per axis, each clamped to at least `1e-5`.
    pub extent: [f32; 3],
    /// Reciprocal extent (`1.0 / extent`).
    pub inv_extent: [f32; 3],
    /// Quantization bit depth (`14` or `15`).
    pub pos_bits: u32,
    /// Maximum integer grid coordinate (`(1 << pos_bits) - 1`).
    pub pos_max: u32,
}

impl QuantGrid {
    /// Builds a quantization grid from an object-space AABB and bit depth (`14` or `15`).
    #[must_use]
    pub fn from_aabb(aabb_min: [f32; 3], aabb_max: [f32; 3], pos_bits: u32) -> Self {
        let bits = if pos_bits == 15 { 15 } else { 14 };
        let extent = [
            (aabb_max[0] - aabb_min[0]).max(1e-5),
            (aabb_max[1] - aabb_min[1]).max(1e-5),
            (aabb_max[2] - aabb_min[2]).max(1e-5),
        ];
        Self::from_min_extent(aabb_min, extent, bits)
    }

    /// Builds a quantization grid from explicit minimum corner and extent.
    #[must_use]
    pub fn from_min_extent(min_b: [f32; 3], extent: [f32; 3], pos_bits: u32) -> Self {
        let bits = if pos_bits == 15 { 15 } else { 14 };
        let extent = [extent[0].max(1e-5), extent[1].max(1e-5), extent[2].max(1e-5)];
        Self {
            min_b,
            extent,
            inv_extent: [1.0 / extent[0], 1.0 / extent[1], 1.0 / extent[2]],
            pos_bits: bits,
            pos_max: (1u32 << bits) - 1,
        }
    }

    /// Quantizes one object-space position onto the integer lattice `[0..=pos_max]^3`.
    #[must_use]
    pub fn quantize(&self, p: [f32; 3]) -> [u32; 3] {
        let p_max_d = f64::from(self.pos_max);
        let q = |t: f32| -> u32 {
            let c = t.clamp(0.0, 1.0);
            (f64::from(c) * p_max_d).round() as u32
        };
        [
            q((p[0] - self.min_b[0]) * self.inv_extent[0]),
            q((p[1] - self.min_b[1]) * self.inv_extent[1]),
            q((p[2] - self.min_b[2]) * self.inv_extent[2]),
        ]
    }

    /// Dequantizes an integer grid coordinate back to object-space `f32` coordinates.
    #[must_use]
    pub fn dequantize(&self, g: [u32; 3]) -> [f32; 3] {
        let inv_max = 1.0_f32 / (self.pos_max as f32);
        [
            self.min_b[0] + ((g[0] as f32) * inv_max) * self.extent[0],
            self.min_b[1] + ((g[1] as f32) * inv_max) * self.extent[1],
            self.min_b[2] + ((g[2] as f32) * inv_max) * self.extent[2],
        ]
    }

    /// Quantizes and immediately dequantizes a position to its exact lattice representative.
    #[must_use]
    pub fn snap(&self, p: [f32; 3]) -> [f32; 3] {
        self.dequantize(self.quantize(p))
    }
}

/// Quantizes one UV coordinate onto the biased 16-bit linear lattice (`quantizeUvLinear`).
#[must_use]
pub fn quantize_uv_linear(t: f32) -> u16 {
    let q = ((f64::from(t) * UV_QUANT_SCALE + 0.5).floor() as i32).clamp(-32_767, 32_767);
    (q + 32_768) as u16
}

/// Bit-exact double-precision 8-bit octahedral normal quantization matching `packOctDeterministic`.
#[must_use]
pub fn pack_oct_deterministic(mut x: f64, mut y: f64, mut z: f64) -> [u8; 2] {
    let len = (x * x + y * y + z * z).sqrt();
    if len > 1e-12 {
        x /= len;
        y /= len;
        z /= len;
    } else {
        x = 0.0;
        y = 1.0;
        z = 0.0;
    }
    let l1 = x.abs() + y.abs() + z.abs();
    let mut ox = if l1 > 1e-12 { x / l1 } else { 0.0 };
    let mut oy = if l1 > 1e-12 { y / l1 } else { 0.0 };
    if z < 0.0 {
        let tx = (1.0 - oy.abs()) * if ox >= 0.0 { 1.0 } else { -1.0 };
        let ty = (1.0 - ox.abs()) * if oy >= 0.0 { 1.0 } else { -1.0 };
        ox = tx;
        oy = ty;
    }
    let ix = ((ox * 127.0 + 0.5).floor() as i32).clamp(-127, 127);
    let iy = ((oy * 127.0 + 0.5).floor() as i32).clamp(-127, 127);
    [((ix + 128) & 0xff) as u8, ((iy + 128) & 0xff) as u8]
}

#[inline]
fn ceil_log2(n: u32) -> u32 {
    if n <= 1 { 0 } else { 32 - (n - 1).leading_zeros() }
}

#[inline]
fn round_div_exact(num: i64, den: i64) -> i32 {
    let half = den >> 1;
    let adj = if num >= 0 { num + half } else { num - half };
    (adj / den) as i32
}

#[inline]
fn zigzag_encode(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)) as u32
}

#[inline]
fn zigzag_decode(u: u32) -> i32 {
    ((u >> 1) as i32) ^ -((u & 1) as i32)
}

#[inline]
fn rotate_ccw_min_first(a: u8, b: u8, c: u8) -> [u8; 3] {
    if b < a && b <= c {
        [b, c, a]
    } else if c < a && c < b {
        [c, a, b]
    } else {
        [a, b, c]
    }
}

struct RawBitWriter {
    bytes: Vec<u8>,
    bit_acc: u32,
    bit_cnt: u32,
}

impl RawBitWriter {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            bit_acc: 0,
            bit_cnt: 0,
        }
    }

    fn push_bits(&mut self, val: u32, n: u32) {
        if n == 0 {
            return;
        }
        let mask = if n >= 32 { u32::MAX } else { (1u32 << n) - 1 };
        self.bit_acc |= (val & mask) << self.bit_cnt;
        self.bit_cnt += n;
        while self.bit_cnt >= 8 {
            self.bytes.push((self.bit_acc & 0xff) as u8);
            self.bit_acc >>= 8;
            self.bit_cnt -= 8;
        }
    }

    fn flush(&mut self) {
        if self.bit_cnt > 0 {
            self.bytes.push((self.bit_acc & 0xff) as u8);
            self.bit_acc = 0;
            self.bit_cnt = 0;
        }
    }
}

struct RawBitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    bit_acc: u32,
    bit_cnt: u32,
}

impl<'a> RawBitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            bit_acc: 0,
            bit_cnt: 0,
        }
    }

    fn read_exp192(&mut self, sym: u8) -> Result<u32, WebvgError> {
        if sym < 192 {
            return Ok(u32::from(sym));
        }
        let adj = u32::from(sym - 192);
        let ex = (adj >> 2) + 2;
        if ex > 24 {
            return Err(WebvgError::PageSymbol {
                reason: "exp192 exponent out of range",
            });
        }
        while self.bit_cnt < ex {
            let b = *self.bytes.get(self.pos).ok_or(WebvgError::PageTruncated {
                reason: "truncated VMZ8 raw-bits stream",
            })?;
            self.pos += 1;
            self.bit_acc |= u32::from(b) << self.bit_cnt;
            self.bit_cnt += 8;
        }
        let low = self.bit_acc & ((1u32 << ex) - 1);
        let u = (((4 | (adj & 3)) << ex) | low)
            .checked_add(176)
            .ok_or(WebvgError::PageSymbol {
                reason: "exp192 overflow",
            })?;
        self.bit_acc >>= ex;
        self.bit_cnt -= ex;
        Ok(u)
    }

    fn finish_exact(&self) -> Result<(), WebvgError> {
        if self.pos != self.bytes.len() || self.bit_acc != 0 {
            return Err(WebvgError::PageSymbol {
                reason: "VMZ8 raw-bits stream not consumed exactly",
            });
        }
        Ok(())
    }
}

fn push_exp_sym_192(sym_out: &mut Vec<u8>, rb: &mut RawBitWriter, v: i32) {
    let u = zigzag_encode(v);
    if u < 192 {
        sym_out.push(u as u8);
    } else {
        let shifted = u - 176;
        let bl = 31 - shifted.leading_zeros();
        let extra = bl - 2;
        let top2 = (shifted >> extra) & 3;
        sym_out.push((192 + (bl - 4) * 4 + top2) as u8);
        rb.push_bits(shifted, extra);
    }
}

/// Output of Active-Frontier Edgebreaker connectivity encoding for one cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgebreakerEncoded {
    /// New-to-old vertex index map (length `nv`).
    pub new_to_old: Vec<u8>,
    /// Triangles in reordered local vertex indices (length `nt`).
    pub triangles: Vec<[u8; 3]>,
    /// Edgebreaker connectivity symbols (`0..=5`).
    pub eb_codes: Vec<u8>,
    /// Extra back-reference deltas for split (`4`) and component restart triangles.
    pub eb_extra: Vec<u8>,
    /// Largest `max(v1 - v0, v2 - v0)` after min-first CCW rotation.
    pub max_tri_delta: u32,
}

/// Output of Active-Frontier Edgebreaker connectivity decoding for one cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgebreakerDecoded {
    /// Reconstructed triangles in original walk winding (length `nt`).
    pub triangles: Vec<[u8; 3]>,
    /// Min-vertex-first cyclically rotated triangles (same CCW winding, length `nt`).
    pub rot_triangles: Vec<[u8; 3]>,
    /// Largest `max(v1 - v0, v2 - v0)` over `rot_triangles` (at least `1`).
    pub max_tri_delta: u32,
}

/// Encodes one cluster's triangle connectivity using the Active-Frontier Edgebreaker walk
/// (`0 = C, 1 = L, 2 = R, 3 = E, 4 = S, 5 = B`).
///
/// Reorders local vertices and triangles into concentric strip order while preserving exact
/// triangle winding and incidence.
///
/// # Errors
///
/// Empty or out-of-range cluster counts (`nv == 0`, `nv > 255`, `nt == 0`), an out-of-range
/// triangle index, or a cluster with no non-degenerate seed triangle.
pub fn encode_edgebreaker(nv: usize, local_indices: &[[u8; 3]]) -> Result<EdgebreakerEncoded, WebvgError> {
    let nt = local_indices.len();
    if nv == 0 || nv > 255 || nt == 0 || nt > 255 {
        return Err(WebvgError::EncodeInvalid {
            reason: format!("cluster counts out of range: nv={nv}, nt={nt}"),
        });
    }
    for &[a, b, c] in local_indices {
        if usize::from(a) >= nv || usize::from(b) >= nv || usize::from(c) >= nv {
            return Err(WebvgError::EncodeInvalid {
                reason: "triangle local index out of range".to_string(),
            });
        }
    }

    let mut he_tri = vec![-1i16; nv * nv];
    let mut he_opp = vec![-1i16; nv * nv];
    for (t, &[a, b, c]) in local_indices.iter().enumerate() {
        let (au, bu, cu) = (usize::from(a), usize::from(b), usize::from(c));
        if he_tri[au * nv + bu] < 0 {
            he_tri[au * nv + bu] = t as i16;
            he_opp[au * nv + bu] = i16::from(c);
        }
        if he_tri[bu * nv + cu] < 0 {
            he_tri[bu * nv + cu] = t as i16;
            he_opp[bu * nv + cu] = i16::from(a);
        }
        if he_tri[cu * nv + au] < 0 {
            he_tri[cu * nv + au] = t as i16;
            he_opp[cu * nv + au] = i16::from(b);
        }
    }

    let mut first_seed = None;
    let mut best_adj = -1i32;
    for (t, &[a, b, c]) in local_indices.iter().enumerate() {
        if a == b || b == c || c == a {
            continue;
        }
        let (au, bu, cu) = (usize::from(a), usize::from(b), usize::from(c));
        let adj = i32::from(he_tri[bu * nv + au] >= 0)
            + i32::from(he_tri[cu * nv + bu] >= 0)
            + i32::from(he_tri[au * nv + cu] >= 0);
        if adj > best_adj {
            best_adj = adj;
            first_seed = Some(t);
            if adj == 3 {
                break;
            }
        }
    }
    let Some(first_seed) = first_seed else {
        return Err(WebvgError::EncodeInvalid {
            reason: "cluster has no non-degenerate seed triangle".to_string(),
        });
    };

    #[derive(Clone, Copy)]
    struct EbEdge {
        u: u8,
        v: u8,
        prev: usize,
        next: usize,
    }

    let mut tri_used = vec![false; nt];
    let mut old_to_new = vec![-1i16; nv];
    let mut new_to_old: Vec<u8> = Vec::with_capacity(nv);
    let mut triangles = Vec::with_capacity(nt);
    let mut eb_codes = Vec::with_capacity(nt * 2);
    let mut eb_extra = Vec::with_capacity(16);

    let mut hwm: usize = 0;
    let mut out_t: usize = 0;
    let mut max_tri_delta: u32 = 1;
    let mut seed_cursor: usize = 0;
    let mut used_first = false;

    let mut emit_tri = |n0: u8, n1: u8, n2: u8, triangles: &mut Vec<[u8; 3]>| {
        triangles.push([n0, n1, n2]);
        let [v0, v1, v2] = rotate_ccw_min_first(n0, n1, n2);
        max_tri_delta = max_tri_delta.max(u32::from(v1 - v0)).max(u32::from(v2 - v0));
    };

    let mut edges: Vec<EbEdge> = Vec::with_capacity(512);

    while out_t < nt {
        let seed = if !used_first {
            used_first = true;
            first_seed
        } else {
            while seed_cursor < nt && tri_used[seed_cursor] {
                seed_cursor += 1;
            }
            if seed_cursor >= nt {
                break;
            }
            seed_cursor
        };
        tri_used[seed] = true;
        let [a0, b0, c0] = local_indices[seed];
        let is_restart = out_t > 0;
        let mut map_vert = |ov: u8| -> u8 {
            let ovi = usize::from(ov);
            if old_to_new[ovi] < 0 {
                if is_restart {
                    eb_extra.push(0);
                }
                old_to_new[ovi] = hwm as i16;
                new_to_old.push(ov);
                hwm += 1;
            } else if is_restart {
                eb_extra.push((hwm - old_to_new[ovi] as usize) as u8);
            }
            old_to_new[ovi] as u8
        };
        let na = map_vert(a0);
        let nb = map_vert(b0);
        let nc = map_vert(c0);
        emit_tri(na, nb, nc, &mut triangles);
        out_t += 1;
        if out_t == nt {
            break;
        }

        edges.clear();
        edges.push(EbEdge {
            u: na,
            v: nb,
            prev: 2,
            next: 1,
        });
        edges.push(EbEdge {
            u: nb,
            v: nc,
            prev: 0,
            next: 2,
        });
        edges.push(EbEdge {
            u: nc,
            v: na,
            prev: 1,
            next: 0,
        });
        let mut g: usize = 1;
        let mut ring_live: i32 = 3;

        while ring_live > 0 && out_t < nt {
            let eg = edges[g];
            let ou = usize::from(new_to_old[usize::from(eg.u)]);
            let ov = usize::from(new_to_old[usize::from(eg.v)]);
            let t2 = he_tri[ov * nv + ou];
            if t2 < 0 || tri_used[t2 as usize] {
                eb_codes.push(5);
                ring_live -= 1;
                edges[eg.prev].next = eg.next;
                edges[eg.next].prev = eg.prev;
                g = eg.next;
                continue;
            }
            let ow = he_opp[ov * nv + ou] as u8;
            tri_used[t2 as usize] = true;

            if old_to_new[usize::from(ow)] < 0 {
                eb_codes.push(0);
                let nw = hwm as u8;
                old_to_new[usize::from(ow)] = i16::from(nw);
                new_to_old.push(ow);
                hwm += 1;
                emit_tri(eg.v, eg.u, nw, &mut triangles);
                out_t += 1;
                let e_l = edges.len();
                let e_r = e_l + 1;
                edges.push(EbEdge {
                    u: eg.u,
                    v: nw,
                    prev: 0,
                    next: 0,
                });
                edges.push(EbEdge {
                    u: nw,
                    v: eg.v,
                    prev: 0,
                    next: 0,
                });
                ring_live += 1;
                if ring_live == 2 {
                    edges[e_l].prev = e_r;
                    edges[e_l].next = e_r;
                    edges[e_r].prev = e_l;
                    edges[e_r].next = e_l;
                } else {
                    let ep = eg.prev;
                    let en = eg.next;
                    edges[e_l].prev = ep;
                    edges[ep].next = e_l;
                    edges[e_l].next = e_r;
                    edges[e_r].prev = e_l;
                    edges[e_r].next = en;
                    edges[en].prev = e_r;
                }
                g = e_r;
            } else {
                let nw = old_to_new[usize::from(ow)] as u8;
                let ep = eg.prev;
                let en = eg.next;
                let p_e = edges[ep];
                let n_e = edges[en];
                let match_l = ring_live >= 2 && p_e.v == eg.u && p_e.u == nw;
                let match_r = ring_live >= 2 && n_e.u == eg.v && n_e.v == nw;

                if match_l && match_r && ring_live >= 3 {
                    eb_codes.push(3);
                    emit_tri(eg.v, eg.u, nw, &mut triangles);
                    out_t += 1;
                    ring_live -= 3;
                    if ring_live > 0 {
                        let pp = p_e.prev;
                        let nn = n_e.next;
                        edges[pp].next = nn;
                        edges[nn].prev = pp;
                        g = nn;
                    }
                } else if match_l {
                    eb_codes.push(1);
                    emit_tri(eg.v, eg.u, nw, &mut triangles);
                    out_t += 1;
                    let e_r = edges.len();
                    edges.push(EbEdge {
                        u: nw,
                        v: eg.v,
                        prev: 0,
                        next: 0,
                    });
                    ring_live -= 1;
                    if ring_live == 1 {
                        edges[e_r].prev = e_r;
                        edges[e_r].next = e_r;
                    } else {
                        let pp = p_e.prev;
                        edges[e_r].prev = pp;
                        edges[pp].next = e_r;
                        edges[e_r].next = en;
                        edges[en].prev = e_r;
                    }
                    g = e_r;
                } else if match_r {
                    eb_codes.push(2);
                    emit_tri(eg.v, eg.u, nw, &mut triangles);
                    out_t += 1;
                    let e_l = edges.len();
                    edges.push(EbEdge {
                        u: eg.u,
                        v: nw,
                        prev: 0,
                        next: 0,
                    });
                    ring_live -= 1;
                    if ring_live == 1 {
                        edges[e_l].prev = e_l;
                        edges[e_l].next = e_l;
                    } else {
                        let nn = n_e.next;
                        edges[e_l].prev = ep;
                        edges[ep].next = e_l;
                        edges[e_l].next = nn;
                        edges[nn].prev = e_l;
                    }
                    g = e_l;
                } else {
                    eb_codes.push(4);
                    eb_extra.push((hwm - usize::from(nw)) as u8);
                    emit_tri(eg.v, eg.u, nw, &mut triangles);
                    out_t += 1;
                    let e_l = edges.len();
                    let e_r = e_l + 1;
                    edges.push(EbEdge {
                        u: eg.u,
                        v: nw,
                        prev: 0,
                        next: 0,
                    });
                    edges.push(EbEdge {
                        u: nw,
                        v: eg.v,
                        prev: 0,
                        next: 0,
                    });
                    ring_live += 1;
                    if ring_live == 2 {
                        edges[e_l].prev = e_r;
                        edges[e_l].next = e_r;
                        edges[e_r].prev = e_l;
                        edges[e_r].next = e_l;
                    } else {
                        edges[e_l].prev = ep;
                        edges[ep].next = e_l;
                        edges[e_l].next = e_r;
                        edges[e_r].prev = e_l;
                        edges[e_r].next = en;
                        edges[en].prev = e_r;
                    }
                    g = e_r;
                }
            }
        }
    }

    for (v, &new) in old_to_new.iter().enumerate() {
        if new < 0 {
            new_to_old.push(v as u8);
        }
    }

    Ok(EdgebreakerEncoded {
        new_to_old,
        triangles,
        eb_codes,
        eb_extra,
        max_tri_delta,
    })
}

/// Decodes one cluster's triangle list via the ported `vmz8DecodeEdgebreaker` walk.
///
/// # Errors
///
/// Returns [`WebvgError::PageTruncated`] if `eb_bytes` or `ex_bytes` ends early, or
/// [`WebvgError::PageSymbol`] if any connectivity symbol is outside `0..=5` or references an
/// invalid vertex or frontier ring state.
pub fn decode_edgebreaker(
    eb_bytes: &[u8],
    eb_pos: &mut usize,
    ex_bytes: &[u8],
    ex_pos: &mut usize,
    nv: usize,
    nt: usize,
) -> Result<EdgebreakerDecoded, WebvgError> {
    if nv == 0 || nv > 255 || nt == 0 || nt > 255 {
        return Err(WebvgError::PageSymbol {
            reason: "cluster vertex or triangle count out of range",
        });
    }

    let mut triangles = Vec::with_capacity(nt);
    let mut rot_triangles = Vec::with_capacity(nt);
    let mut eb_u: Vec<u8> = Vec::with_capacity(nt * 2 + 4);
    let mut eb_v: Vec<u8> = Vec::with_capacity(nt * 2 + 4);
    let mut eb_prev: Vec<usize> = Vec::with_capacity(nt * 2 + 4);
    let mut eb_next: Vec<usize> = Vec::with_capacity(nt * 2 + 4);

    let mut hwm: usize = 0;
    let mut out_t: usize = 0;
    let mut max_tri_delta: u32 = 1;

    let read_ex = |ex_pos: &mut usize| -> Result<usize, WebvgError> {
        let b = *ex_bytes.get(*ex_pos).ok_or(WebvgError::PageTruncated {
            reason: "truncated Edgebreaker extra stream",
        })?;
        *ex_pos += 1;
        Ok(usize::from(b))
    };

    while out_t < nt {
        let (na, nb, nc) = if out_t == 0 {
            if nv < 3 {
                return Err(WebvgError::PageSymbol {
                    reason: "cluster has fewer than 3 vertices",
                });
            }
            hwm = 3;
            (0u8, 1u8, 2u8)
        } else {
            let mut next_v = |hwm: &mut usize| -> Result<u8, WebvgError> {
                let d = read_ex(ex_pos)?;
                if d == 0 {
                    if *hwm >= nv {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker restart vertex exceeds cluster vertex count",
                        });
                    }
                    let v = *hwm as u8;
                    *hwm += 1;
                    Ok(v)
                } else {
                    if d > *hwm {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker restart back-reference out of range",
                        });
                    }
                    Ok((*hwm - d) as u8)
                }
            };
            let na = next_v(&mut hwm)?;
            let nb = next_v(&mut hwm)?;
            let nc = next_v(&mut hwm)?;
            (na, nb, nc)
        };

        triangles.push([na, nb, nc]);
        let rot = rotate_ccw_min_first(na, nb, nc);
        rot_triangles.push(rot);
        max_tri_delta = max_tri_delta
            .max(u32::from(rot[1] - rot[0]))
            .max(u32::from(rot[2] - rot[0]));
        out_t += 1;
        if out_t == nt {
            break;
        }

        eb_u.clear();
        eb_v.clear();
        eb_prev.clear();
        eb_next.clear();
        eb_u.extend_from_slice(&[na, nb, nc]);
        eb_v.extend_from_slice(&[nb, nc, na]);
        eb_prev.extend_from_slice(&[2, 0, 1]);
        eb_next.extend_from_slice(&[1, 2, 0]);
        let mut g: usize = 1;
        let mut ring_live: usize = 3;
        let max_edges = nt * 4 + 8;

        while ring_live > 0 && out_t < nt {
            let code = *eb_bytes.get(*eb_pos).ok_or(WebvgError::PageTruncated {
                reason: "truncated Edgebreaker symbol stream",
            })?;
            *eb_pos += 1;
            let u = eb_u[g];
            let v = eb_v[g];
            let ep = eb_prev[g];
            let en = eb_next[g];

            if code == 5 {
                ring_live -= 1;
                eb_next[ep] = en;
                eb_prev[en] = ep;
                g = en;
                continue;
            }

            let nw = match code {
                0 => {
                    if hwm >= nv || eb_u.len() + 2 > max_edges {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker C symbol exceeds cluster vertex count",
                        });
                    }
                    let nw = hwm as u8;
                    hwm += 1;
                    let e_l = eb_u.len();
                    let e_r = e_l + 1;
                    eb_u.extend_from_slice(&[u, nw]);
                    eb_v.extend_from_slice(&[nw, v]);
                    eb_prev.extend_from_slice(&[0, 0]);
                    eb_next.extend_from_slice(&[0, 0]);
                    ring_live += 1;
                    if ring_live == 2 {
                        eb_prev[e_l] = e_r;
                        eb_next[e_l] = e_r;
                        eb_prev[e_r] = e_l;
                        eb_next[e_r] = e_l;
                    } else {
                        eb_prev[e_l] = ep;
                        eb_next[ep] = e_l;
                        eb_next[e_l] = e_r;
                        eb_prev[e_r] = e_l;
                        eb_next[e_r] = en;
                        eb_prev[en] = e_r;
                    }
                    g = e_r;
                    nw
                }
                1 => {
                    if ring_live < 2 || eb_u.len() + 1 > max_edges {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker L symbol with invalid frontier ring",
                        });
                    }
                    let nw = eb_u[ep];
                    let e_r = eb_u.len();
                    eb_u.push(nw);
                    eb_v.push(v);
                    eb_prev.push(0);
                    eb_next.push(0);
                    ring_live -= 1;
                    if ring_live == 1 {
                        eb_prev[e_r] = e_r;
                        eb_next[e_r] = e_r;
                    } else {
                        let pp = eb_prev[ep];
                        eb_prev[e_r] = pp;
                        eb_next[pp] = e_r;
                        eb_next[e_r] = en;
                        eb_prev[en] = e_r;
                    }
                    g = e_r;
                    nw
                }
                2 => {
                    if ring_live < 2 || eb_u.len() + 1 > max_edges {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker R symbol with invalid frontier ring",
                        });
                    }
                    let nw = eb_v[en];
                    let e_l = eb_u.len();
                    eb_u.push(u);
                    eb_v.push(nw);
                    eb_prev.push(0);
                    eb_next.push(0);
                    ring_live -= 1;
                    if ring_live == 1 {
                        eb_prev[e_l] = e_l;
                        eb_next[e_l] = e_l;
                    } else {
                        let nn = eb_next[en];
                        eb_prev[e_l] = ep;
                        eb_next[ep] = e_l;
                        eb_next[e_l] = nn;
                        eb_prev[nn] = e_l;
                    }
                    g = e_l;
                    nw
                }
                3 => {
                    if ring_live < 3 {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker E symbol with fewer than 3 ring edges",
                        });
                    }
                    let nw = eb_u[ep];
                    ring_live -= 3;
                    if ring_live > 0 {
                        let pp = eb_prev[ep];
                        let nn = eb_next[en];
                        eb_next[pp] = nn;
                        eb_prev[nn] = pp;
                        g = nn;
                    }
                    nw
                }
                4 => {
                    let d = read_ex(ex_pos)?;
                    if d == 0 || d > hwm || eb_u.len() + 2 > max_edges {
                        return Err(WebvgError::PageSymbol {
                            reason: "Edgebreaker S back-reference out of range",
                        });
                    }
                    let nw = (hwm - d) as u8;
                    let e_l = eb_u.len();
                    let e_r = e_l + 1;
                    eb_u.extend_from_slice(&[u, nw]);
                    eb_v.extend_from_slice(&[nw, v]);
                    eb_prev.extend_from_slice(&[0, 0]);
                    eb_next.extend_from_slice(&[0, 0]);
                    ring_live += 1;
                    if ring_live == 2 {
                        eb_prev[e_l] = e_r;
                        eb_next[e_l] = e_r;
                        eb_prev[e_r] = e_l;
                        eb_next[e_r] = e_l;
                    } else {
                        eb_prev[e_l] = ep;
                        eb_next[ep] = e_l;
                        eb_next[e_l] = e_r;
                        eb_prev[e_r] = e_l;
                        eb_next[e_r] = en;
                        eb_prev[en] = e_r;
                    }
                    g = e_r;
                    nw
                }
                _ => {
                    return Err(WebvgError::PageSymbol {
                        reason: "Edgebreaker symbol outside 0..=5",
                    });
                }
            };

            triangles.push([v, u, nw]);
            let rot = rotate_ccw_min_first(v, u, nw);
            rot_triangles.push(rot);
            max_tri_delta = max_tri_delta
                .max(u32::from(rot[1] - rot[0]))
                .max(u32::from(rot[2] - rot[0]));
            out_t += 1;
        }
    }

    Ok(EdgebreakerDecoded {
        triangles,
        rot_triangles,
        max_tri_delta,
    })
}

/// Per-cluster topology tables computed identically in both the VMZ8 encoder and decoder.
struct ClusterTopology {
    is_bnd: Vec<u8>,
    par_cnt: Vec<u8>,
    par_a: Vec<u8>,
    par_b: Vec<u8>,
    par_c: Vec<u8>,
    adj_cnt: Vec<u8>,
    adj_v: Vec<u8>,
    bnd_from_cnt: Vec<u8>,
    bnd_to_cnt: Vec<u8>,
    bnd_from: Vec<u8>,
    bnd_to: Vec<u8>,
    bnd_edges: Vec<(u8, u8)>,
}

fn build_cluster_topology(nv: usize, triangles: &[[u8; 3]]) -> ClusterTopology {
    let mut he_opp = vec![-1i16; nv * nv];
    for &[a, b, c0] in triangles {
        let (au, bu, cu) = (usize::from(a), usize::from(b), usize::from(c0));
        if he_opp[au * nv + bu] < 0 {
            he_opp[au * nv + bu] = i16::from(c0);
        }
        if he_opp[bu * nv + cu] < 0 {
            he_opp[bu * nv + cu] = i16::from(a);
        }
        if he_opp[cu * nv + au] < 0 {
            he_opp[cu * nv + au] = i16::from(b);
        }
    }

    let mut topo = ClusterTopology {
        is_bnd: vec![0; nv],
        par_cnt: vec![0; nv],
        par_a: vec![0; nv * 4],
        par_b: vec![0; nv * 4],
        par_c: vec![0; nv * 4],
        adj_cnt: vec![0; nv],
        adj_v: vec![0; nv * 8],
        bnd_from_cnt: vec![0; nv],
        bnd_to_cnt: vec![0; nv],
        bnd_from: vec![0; nv * 4],
        bnd_to: vec![0; nv * 4],
        bnd_edges: Vec::new(),
    };

    for &[a, b, c0] in triangles {
        let vs = [a, b, c0];
        for k in 0..3 {
            let u = vs[k];
            let v = vs[(k + 1) % 3];
            let w = vs[(k + 2) % 3];
            let (uu, vu, wu) = (usize::from(u), usize::from(v), usize::from(w));
            let opp = he_opp[vu * nv + uu];
            if opp < 0 {
                topo.is_bnd[uu] = 1;
                topo.is_bnd[vu] = 1;
                topo.bnd_edges.push((u, v));
                if u < v {
                    let c = usize::from(topo.bnd_from_cnt[vu]);
                    if c < 4 {
                        topo.bnd_from_cnt[vu] = (c + 1) as u8;
                        topo.bnd_from[(vu << 2) + c] = u;
                    }
                } else if v < u {
                    let c = usize::from(topo.bnd_to_cnt[uu]);
                    if c < 4 {
                        topo.bnd_to_cnt[uu] = (c + 1) as u8;
                        topo.bnd_to[(uu << 2) + c] = v;
                    }
                }
            } else if u < w && v < w && (opp as u8) < w {
                let c = usize::from(topo.par_cnt[wu]);
                if c < 4 {
                    let slot = (wu << 2) + c;
                    topo.par_cnt[wu] = (c + 1) as u8;
                    topo.par_a[slot] = u;
                    topo.par_b[slot] = v;
                    topo.par_c[slot] = opp as u8;
                }
            }
            if u < v {
                let c = usize::from(topo.adj_cnt[vu]);
                if c < 8 {
                    topo.adj_cnt[vu] = (c + 1) as u8;
                    topo.adj_v[(vu << 3) + c] = u;
                }
            } else if v < u {
                let c = usize::from(topo.adj_cnt[uu]);
                if c < 8 {
                    topo.adj_cnt[uu] = (c + 1) as u8;
                    topo.adj_v[(uu << 3) + c] = v;
                }
            }
        }
    }

    topo
}

/// Per-page seam hash table matching the reference VMZ8 seam zippering and 360-degree GeoN state.
struct SeamTable {
    ht_head: Vec<i32>,
    sv_next: Vec<i32>,
    sv_key_lo: Vec<i32>,
    sv_key_hi: Vec<i32>,
    sv_gx: Vec<i32>,
    sv_gy: Vec<i32>,
    sv_gz: Vec<i32>,
    sv_cav: Vec<u8>,
    sv_has_attr: Vec<u8>,
    sv_nx: Vec<u8>,
    sv_ny: Vec<u8>,
    sv_has_nor: Vec<u8>,
    sv_u: Vec<u16>,
    sv_v: Vec<u16>,
    sv_geo_cnt: Vec<u16>,
    sv_geo_x: Vec<f64>,
    sv_geo_y: Vec<f64>,
    sv_geo_z: Vec<f64>,
    sv_rev_next_cnt: Vec<u8>,
    sv_rev_prev_cnt: Vec<u8>,
    sv_rev_next: Vec<[i32; 4]>,
    sv_rev_prev: Vec<[i32; 4]>,
}

impl SeamTable {
    fn new(est_sv: usize) -> Self {
        Self {
            ht_head: vec![-1; 8192],
            sv_next: Vec::with_capacity(est_sv),
            sv_key_lo: Vec::with_capacity(est_sv),
            sv_key_hi: Vec::with_capacity(est_sv),
            sv_gx: Vec::with_capacity(est_sv),
            sv_gy: Vec::with_capacity(est_sv),
            sv_gz: Vec::with_capacity(est_sv),
            sv_cav: Vec::with_capacity(est_sv),
            sv_has_attr: Vec::with_capacity(est_sv),
            sv_nx: Vec::with_capacity(est_sv),
            sv_ny: Vec::with_capacity(est_sv),
            sv_has_nor: Vec::with_capacity(est_sv),
            sv_u: Vec::with_capacity(est_sv),
            sv_v: Vec::with_capacity(est_sv),
            sv_geo_cnt: Vec::with_capacity(est_sv),
            sv_geo_x: Vec::with_capacity(est_sv),
            sv_geo_y: Vec::with_capacity(est_sv),
            sv_geo_z: Vec::with_capacity(est_sv),
            sv_rev_next_cnt: Vec::with_capacity(est_sv),
            sv_rev_prev_cnt: Vec::with_capacity(est_sv),
            sv_rev_next: Vec::with_capacity(est_sv),
            sv_rev_prev: Vec::with_capacity(est_sv),
        }
    }

    fn find_or_insert(&mut self, x: i32, y: i32, z: i32) -> usize {
        let h = ((x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663) ^ z.wrapping_mul(83_492_791))
            as usize)
            & 8191;
        let k_lo = (x & 0x7fff) | ((y & 0x7fff) << 15);
        let k_hi = z & 0x7fff;
        let mut id = self.ht_head[h];
        while id >= 0 {
            let idx = id as usize;
            if self.sv_key_lo[idx] == k_lo && self.sv_key_hi[idx] == k_hi {
                return idx;
            }
            id = self.sv_next[idx];
        }
        let new_id = self.sv_next.len();
        self.sv_next.push(self.ht_head[h]);
        self.ht_head[h] = new_id as i32;
        self.sv_key_lo.push(k_lo);
        self.sv_key_hi.push(k_hi);
        self.sv_gx.push(x);
        self.sv_gy.push(y);
        self.sv_gz.push(z);
        self.sv_cav.push(0);
        self.sv_has_attr.push(0);
        self.sv_nx.push(0);
        self.sv_ny.push(0);
        self.sv_has_nor.push(0);
        self.sv_u.push(0);
        self.sv_v.push(0);
        self.sv_geo_cnt.push(0);
        self.sv_geo_x.push(0.0);
        self.sv_geo_y.push(0.0);
        self.sv_geo_z.push(0.0);
        self.sv_rev_next_cnt.push(0);
        self.sv_rev_prev_cnt.push(0);
        self.sv_rev_next.push([-1; 4]);
        self.sv_rev_prev.push([-1; 4]);
        new_id
    }

    fn gather_zip_cands(&self, i: usize, topo: &ClusterTopology, seam_ids: &[i32]) -> ([i32; 3], usize) {
        let mut cands = [-1i32; 3];
        let mut cnt = 0usize;
        let f_base = i << 2;
        for k in 0..usize::from(topo.bnd_from_cnt[i]) {
            if cnt >= 3 {
                break;
            }
            let u_sid = seam_ids[usize::from(topo.bnd_from[f_base + k])];
            if u_sid < 0 {
                continue;
            }
            let u_idx = u_sid as usize;
            for r in 0..usize::from(self.sv_rev_next_cnt[u_idx]) {
                if cnt >= 3 {
                    break;
                }
                let t_sid = self.sv_rev_next[u_idx][r];
                if !cands[..cnt].contains(&t_sid) {
                    cands[cnt] = t_sid;
                    cnt += 1;
                }
            }
        }
        for k in 0..usize::from(topo.bnd_to_cnt[i]) {
            if cnt >= 3 {
                break;
            }
            let u_sid = seam_ids[usize::from(topo.bnd_to[f_base + k])];
            if u_sid < 0 {
                continue;
            }
            let u_idx = u_sid as usize;
            for r in 0..usize::from(self.sv_rev_prev_cnt[u_idx]) {
                if cnt >= 3 {
                    break;
                }
                let t_sid = self.sv_rev_prev[u_idx][r];
                if !cands[..cnt].contains(&t_sid) {
                    cands[cnt] = t_sid;
                    cnt += 1;
                }
            }
        }
        (cands, cnt)
    }

    fn insert_boundary_edges(&mut self, topo: &ClusterTopology, seam_ids: &[i32]) {
        for &(u, v) in &topo.bnd_edges {
            let sid_a = seam_ids[usize::from(u)];
            let sid_b = seam_ids[usize::from(v)];
            if sid_a < 0 || sid_b < 0 {
                continue;
            }
            let (a, b) = (sid_a as usize, sid_b as usize);
            let n_cnt = usize::from(self.sv_rev_next_cnt[b]);
            if n_cnt < 4 && !self.sv_rev_next[b][..n_cnt].contains(&sid_a) {
                self.sv_rev_next[b][n_cnt] = sid_a;
                self.sv_rev_next_cnt[b] = (n_cnt + 1) as u8;
            }
            let p_cnt = usize::from(self.sv_rev_prev_cnt[a]);
            if p_cnt < 4 && !self.sv_rev_prev[a][..p_cnt].contains(&sid_b) {
                self.sv_rev_prev[a][p_cnt] = sid_b;
                self.sv_rev_prev_cnt[a] = (p_cnt + 1) as u8;
            }
        }
    }
}

/// One cluster's already-Edgebreaker-ordered integer vertex and triangle data for VMZ8 encoding.
#[derive(Clone, Debug)]
pub struct Vmz8ClusterInput {
    /// Quantized integer lattice positions (`[0..=pos_max]^3`) in Edgebreaker vertex order.
    pub grid_pos: Vec<[u32; 3]>,
    /// Octahedral 8-bit normals `[nx, ny]` in Edgebreaker vertex order.
    pub oct_normals: Vec<[u8; 2]>,
    /// 6-bit cavity values (`0..=63`) when `has_uvs` is false.
    pub cavity: Vec<u8>,
    /// 16-bit linear quantized UVs when `has_uvs` is true.
    pub uvs: Vec<[u16; 2]>,
    /// Triangles in Edgebreaker local vertex indices.
    pub triangles: Vec<[u8; 3]>,
    /// Edgebreaker connectivity symbols (`0..=5`).
    pub eb_codes: Vec<u8>,
    /// Edgebreaker extra back-reference deltas.
    pub eb_extra: Vec<u8>,
    /// Maximum `max(v1 - v0, v2 - v0)` after min-first rotation.
    pub max_tri_delta: u32,
}

/// All 20 SoA VMZ8 chunks (`chunk 0 = clHdr`, `chunk 1 = sEb`, `chunks 2..=18 = streams`, `chunk 19 = sRawBits`).
#[derive(Clone, Debug)]
pub struct Vmz8EncodedStreams {
    /// Byte length of the GPU bit-packed payload for this page.
    pub decoded_gpu_bytes: u32,
    /// Number of clusters in the page.
    pub cluster_count: u32,
    /// VMZ8 flags (`has_uvs | (is_pos15 << 1) | VMZ8_FLAG_BITPACKED`).
    pub vmz_flags: u32,
    /// The 20 SoA chunks: `[0] = clHdr`, `[1..=18] = 18 byte streams`, `[19] = sRawBits`.
    pub chunks: [Vec<u8>; 20],
}

impl Vmz8EncodedStreams {
    /// Assembles a self-contained raw VMZ8 blob (`magic = 0x385A4D56`) matching the reference format.
    #[must_use]
    pub fn to_raw_vmz8_blob(&self) -> Vec<u8> {
        let mut total = 92 + self.chunks[0].len();
        for ch in &self.chunks[1..] {
            total += ch.len();
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&VMZ8_MAGIC.to_le_bytes());
        out.extend_from_slice(&self.decoded_gpu_bytes.to_le_bytes());
        out.extend_from_slice(&self.cluster_count.to_le_bytes());
        out.extend_from_slice(&self.vmz_flags.to_le_bytes());
        for ch in &self.chunks[1..] {
            out.extend_from_slice(&(ch.len() as u32).to_le_bytes());
        }
        for ch in &self.chunks {
            out.extend_from_slice(ch);
        }
        out
    }
}

/// One cluster decoded from a VMZ8 page.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedVmz8Cluster {
    /// Quantized integer grid positions (`[0..=pos_max]^3`).
    pub grid_pos: Vec<[u32; 3]>,
    /// Dequantized object-space positions (`QuantGrid::dequantize`).
    pub positions: Vec<[f32; 3]>,
    /// Octahedral 8-bit normals `[nx, ny]`.
    pub oct_normals: Vec<[u8; 2]>,
    /// 6-bit cavity values (`0..=63`), empty when `has_uvs` is true.
    pub cavity: Vec<u8>,
    /// 16-bit linear quantized UVs, empty when `has_uvs` is false.
    pub uvs: Vec<[u16; 2]>,
    /// Reconstructed triangles in Edgebreaker walk winding.
    pub triangles: Vec<[u8; 3]>,
    /// Min-vertex-first rotated triangles packed into `gpu_payload`.
    pub rot_triangles: Vec<[u8; 3]>,
}

/// Complete decoded output of one VMZ8 page.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedVmz8Page {
    /// VMZ8 flags word from the header.
    pub vmz_flags: u32,
    /// Decoded per-cluster geometry and attributes.
    pub clusters: Vec<DecodedVmz8Cluster>,
    /// Exact GPU bit-packed output matching `decodeVmz8SinglePage` byte for byte.
    pub gpu_payload: Vec<u8>,
}

/// Encodes one page of Edgebreaker-ordered clusters into the 20 VMZ8 SoA chunks.
///
/// # Errors
///
/// Empty cluster list or mismatched per-cluster array lengths.
pub fn encode_vmz8_streams(
    clusters: &[Vmz8ClusterInput],
    grid: &QuantGrid,
    has_uvs: bool,
) -> Result<Vmz8EncodedStreams, WebvgError> {
    if clusters.is_empty() || clusters.len() > MAX_VMZ8_CLUSTERS {
        return Err(WebvgError::EncodeInvalid {
            reason: format!("invalid page cluster count {}", clusters.len()),
        });
    }

    let sx = f64::from(grid.extent[0]) / f64::from(grid.pos_max);
    let sy = f64::from(grid.extent[1]) / f64::from(grid.pos_max);
    let sz = f64::from(grid.extent[2]) / f64::from(grid.pos_max);

    let cl_count = clusters.len();
    let mut cl_hdr = Vec::with_capacity(cl_count * 2);
    let mut s_eb = Vec::with_capacity(cl_count * 160);
    let mut s_eb_extra = Vec::with_capacity(cl_count * 12);
    let mut s_zip = Vec::with_capacity(cl_count * 32);
    let mut s_seam_attr = Vec::with_capacity(cl_count * 32);
    let mut s_seam_nor = Vec::with_capacity(cl_count * 32);
    let mut s_dx_p = Vec::with_capacity(cl_count * 80);
    let mut s_dy_p = Vec::with_capacity(cl_count * 80);
    let mut s_dz_p = Vec::with_capacity(cl_count * 80);
    let mut s_dx_o = Vec::with_capacity(cl_count * 24);
    let mut s_dy_o = Vec::with_capacity(cl_count * 24);
    let mut s_dz_o = Vec::with_capacity(cl_count * 24);
    let mut s_nx_int = Vec::with_capacity(cl_count * 80);
    let mut s_ny_int = Vec::with_capacity(cl_count * 80);
    let mut s_nx_bnd = Vec::with_capacity(cl_count * 32);
    let mut s_ny_bnd = Vec::with_capacity(cl_count * 32);
    let mut s_cav = Vec::with_capacity(if has_uvs { 0 } else { cl_count * 80 });
    let mut s_uv_u = Vec::with_capacity(if has_uvs { cl_count * 80 } else { 0 });
    let mut s_uv_v = Vec::with_capacity(if has_uvs { cl_count * 80 } else { 0 });
    let mut s_raw_bits = RawBitWriter::new(cl_count * 112);

    let mut seam = SeamTable::new(cl_count * 48 + 64);

    struct Pass1Cluster {
        nv: usize,
        oct_normals: Vec<[u8; 2]>,
        is_bnd: Vec<u8>,
        seam_ids: Vec<i32>,
        adj_cnt: Vec<u8>,
        adj_v: Vec<u8>,
        gnx: Vec<f64>,
        gny: Vec<f64>,
        gnz: Vec<f64>,
    }

    let mut pass1 = Vec::with_capacity(cl_count);
    let mut prev_cl_x0 = 0i32;
    let mut prev_cl_y0 = 0i32;
    let mut prev_cl_z0 = 0i32;
    let mut prev_cl_u0 = 32_768i32;
    let mut prev_cl_v0 = 32_768i32;
    let mut total_gpu_words: u32 = 0;

    let hdr_words: u32 = if has_uvs { 5 } else { 3 };
    let nor_bits: u32 = 8;
    let cav_bits: u32 = if has_uvs { 0 } else { 6 };

    for cl in clusters {
        let nv = cl.grid_pos.len();
        let nt = cl.triangles.len();
        if nv == 0 || nv > 255 || nt == 0 || nt > 255 || cl.oct_normals.len() != nv {
            return Err(WebvgError::EncodeInvalid {
                reason: "invalid cluster buffer lengths for VMZ8".to_string(),
            });
        }
        if has_uvs && cl.uvs.len() != nv {
            return Err(WebvgError::EncodeInvalid {
                reason: "missing UV array for VMZ8 UV cluster".to_string(),
            });
        }
        if !has_uvs && cl.cavity.len() != nv {
            return Err(WebvgError::EncodeInvalid {
                reason: "missing cavity array for VMZ8 cluster".to_string(),
            });
        }

        cl_hdr.push(nv as u8);
        cl_hdr.push(nt as u8);
        s_eb.extend_from_slice(&cl.eb_codes);
        s_eb_extra.extend_from_slice(&cl.eb_extra);

        let topo = build_cluster_topology(nv, &cl.triangles);
        let mut seam_ids = vec![-1i32; nv];
        let mut min_x = grid.pos_max;
        let mut min_y = grid.pos_max;
        let mut min_z = grid.pos_max;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut max_z = 0u32;
        let mut min_u = 65_535u32;
        let mut max_u = 0u32;
        let mut min_v = 65_535u32;
        let mut max_v = 0u32;

        for i in 0..nv {
            let [gx_u, gy_u, gz_u] = cl.grid_pos[i];
            min_x = min_x.min(gx_u);
            max_x = max_x.max(gx_u);
            min_y = min_y.min(gy_u);
            max_y = max_y.max(gy_u);
            min_z = min_z.min(gz_u);
            max_z = max_z.max(gz_u);
            let (gx, gy, gz) = (gx_u as i32, gy_u as i32, gz_u as i32);

            let n_par = usize::from(topo.par_cnt[i]);
            let base_par = i << 2;
            let mut zipped = false;
            let mut hit_sid = -1i32;

            if topo.is_bnd[i] != 0 && (topo.bnd_from_cnt[i] | topo.bnd_to_cnt[i]) != 0 {
                let (cands, cand_cnt) = seam.gather_zip_cands(i, &topo, &seam_ids);
                if cand_cnt > 0 {
                    let mut match_idx: Option<usize> = None;
                    for (m, &cs) in cands[..cand_cnt].iter().enumerate() {
                        let csu = cs as usize;
                        if seam.sv_gx[csu] == gx && seam.sv_gy[csu] == gy && seam.sv_gz[csu] == gz {
                            match_idx = Some(m);
                            break;
                        }
                    }
                    match match_idx {
                        Some(m) => {
                            s_zip.push((m + 1) as u8);
                            zipped = true;
                            hit_sid = cands[m];
                        }
                        None => s_zip.push(0),
                    }
                }
            }

            if !zipped {
                let (mut px, mut py, mut pz) = (prev_cl_x0, prev_cl_y0, prev_cl_z0);
                if n_par > 0 {
                    let ref_a = usize::from(topo.par_a[base_par]);
                    let ref_b = usize::from(topo.par_b[base_par]);
                    let ref_c = usize::from(topo.par_c[base_par]);
                    let (mut sum_x, mut sum_y, mut sum_z) = (0i64, 0i64, 0i64);
                    for k in 0..n_par {
                        let a = usize::from(topo.par_a[base_par + k]);
                        let b = usize::from(topo.par_b[base_par + k]);
                        let c0 = usize::from(topo.par_c[base_par + k]);
                        sum_x += i64::from(cl.grid_pos[a][0]) + i64::from(cl.grid_pos[b][0])
                            - i64::from(cl.grid_pos[c0][0]);
                        sum_y += i64::from(cl.grid_pos[a][1]) + i64::from(cl.grid_pos[b][1])
                            - i64::from(cl.grid_pos[c0][1]);
                        sum_z += i64::from(cl.grid_pos[a][2]) + i64::from(cl.grid_pos[b][2])
                            - i64::from(cl.grid_pos[c0][2]);
                    }
                    px = round_div_exact(sum_x, n_par as i64);
                    py = round_div_exact(sum_y, n_par as i64);
                    pz = round_div_exact(sum_z, n_par as i64);
                    let dx = gx - px;
                    let dy = gy - py;
                    let dz = gz - pz;
                    let (mut ldx, mut ldy, mut ldz) = (dx, dy, dz);
                    let e1x = i64::from(cl.grid_pos[ref_a][0]) - i64::from(cl.grid_pos[ref_c][0]);
                    let e1y = i64::from(cl.grid_pos[ref_a][1]) - i64::from(cl.grid_pos[ref_c][1]);
                    let e1z = i64::from(cl.grid_pos[ref_a][2]) - i64::from(cl.grid_pos[ref_c][2]);
                    let e2x = i64::from(cl.grid_pos[ref_b][0]) - i64::from(cl.grid_pos[ref_c][0]);
                    let e2y = i64::from(cl.grid_pos[ref_b][1]) - i64::from(cl.grid_pos[ref_c][1]);
                    let e2z = i64::from(cl.grid_pos[ref_b][2]) - i64::from(cl.grid_pos[ref_c][2]);
                    let nx_t = e1y * e2z - e1z * e2y;
                    let ny_t = e1z * e2x - e1x * e2z;
                    let nz_t = e1x * e2y - e1y * e2x;
                    let (ax, ay, az) = (nx_t.abs(), ny_t.abs(), nz_t.abs());
                    if az >= ax && az >= ay && az > 0 {
                        ldz = dz - ((-3 * (nx_t * i64::from(dx) + ny_t * i64::from(dy))) / (4 * nz_t)) as i32;
                    } else if ay >= ax && ay > 0 {
                        ldy = dy - ((-3 * (nx_t * i64::from(dx) + nz_t * i64::from(dz))) / (4 * ny_t)) as i32;
                    } else if ax > 0 {
                        ldx = dx - ((-3 * (ny_t * i64::from(dy) + nz_t * i64::from(dz))) / (4 * nx_t)) as i32;
                    }
                    push_exp_sym_192(&mut s_dx_p, &mut s_raw_bits, ldx);
                    push_exp_sym_192(&mut s_dy_p, &mut s_raw_bits, ldy);
                    push_exp_sym_192(&mut s_dz_p, &mut s_raw_bits, ldz);
                } else {
                    let k_cnt = usize::from(topo.adj_cnt[i]);
                    if k_cnt > 0 {
                        let (mut sum_x, mut sum_y, mut sum_z) = (0i64, 0i64, 0i64);
                        let base = i << 3;
                        for k in 0..k_cnt {
                            let u = usize::from(topo.adj_v[base + k]);
                            sum_x += i64::from(cl.grid_pos[u][0]);
                            sum_y += i64::from(cl.grid_pos[u][1]);
                            sum_z += i64::from(cl.grid_pos[u][2]);
                        }
                        px = round_div_exact(sum_x, k_cnt as i64);
                        py = round_div_exact(sum_y, k_cnt as i64);
                        pz = round_div_exact(sum_z, k_cnt as i64);
                    } else if i > 0 {
                        px = cl.grid_pos[i - 1][0] as i32;
                        py = cl.grid_pos[i - 1][1] as i32;
                        pz = cl.grid_pos[i - 1][2] as i32;
                    }
                    push_exp_sym_192(&mut s_dx_o, &mut s_raw_bits, gx - px);
                    push_exp_sym_192(&mut s_dy_o, &mut s_raw_bits, gy - py);
                    push_exp_sym_192(&mut s_dz_o, &mut s_raw_bits, gz - pz);
                }
            }

            let sid = if topo.is_bnd[i] != 0 {
                if zipped {
                    hit_sid
                } else {
                    seam.find_or_insert(gx, gy, gz) as i32
                }
            } else {
                -1
            };
            seam_ids[i] = sid;

            if !has_uvs {
                let cav_i = cl.cavity[i] & 0x3f;
                if sid >= 0 && seam.sv_has_attr[sid as usize] != 0 {
                    let su = sid as usize;
                    if cav_i == seam.sv_cav[su] {
                        s_seam_attr.push(0);
                    } else {
                        s_seam_attr.push(1);
                        let mut dc = (i32::from(cav_i) - i32::from(seam.sv_cav[su])) & 0x3f;
                        if dc >= 32 {
                            dc -= 64;
                        }
                        s_cav.push((zigzag_encode(dc) & 0x3f) as u8);
                    }
                } else {
                    let mut p_cav = 32i32;
                    if n_par > 0 {
                        let mut sum_cav = 0i64;
                        for k in 0..n_par {
                            sum_cav += i64::from(cl.cavity[usize::from(topo.par_a[base_par + k])] & 0x3f)
                                + i64::from(cl.cavity[usize::from(topo.par_b[base_par + k])] & 0x3f);
                        }
                        p_cav = ((sum_cav + n_par as i64) / (2 * n_par as i64)) as i32;
                    } else if topo.adj_cnt[i] > 0 {
                        let k_cnt = usize::from(topo.adj_cnt[i]);
                        let base = i << 3;
                        let mut sum_cav = 0i64;
                        for k in 0..k_cnt {
                            sum_cav += i64::from(cl.cavity[usize::from(topo.adj_v[base + k])] & 0x3f);
                        }
                        p_cav = round_div_exact(sum_cav, k_cnt as i64);
                    } else if i > 0 {
                        p_cav = i32::from(cl.cavity[i - 1] & 0x3f);
                    }
                    let mut dc = (i32::from(cav_i) - p_cav) & 0x3f;
                    if dc >= 32 {
                        dc -= 64;
                    }
                    s_cav.push((zigzag_encode(dc) & 0x3f) as u8);
                    if sid >= 0 {
                        let su = sid as usize;
                        seam.sv_cav[su] = cav_i;
                        seam.sv_has_attr[su] = 1;
                    }
                }
            } else {
                let [qu, qv] = cl.uvs[i];
                min_u = min_u.min(u32::from(qu));
                max_u = max_u.max(u32::from(qu));
                min_v = min_v.min(u32::from(qv));
                max_v = max_v.max(u32::from(qv));
                let mut need_uv = true;
                if sid >= 0 && seam.sv_has_attr[sid as usize] != 0 {
                    let su = sid as usize;
                    if qu == seam.sv_u[su] && qv == seam.sv_v[su] {
                        s_seam_attr.push(0);
                        need_uv = false;
                    } else {
                        s_seam_attr.push(1);
                    }
                }
                if need_uv {
                    let (mut pu, mut pv) = (prev_cl_u0, prev_cl_v0);
                    if n_par > 0 {
                        let ref_a = usize::from(topo.par_a[base_par]);
                        let ref_b = usize::from(topo.par_b[base_par]);
                        let ref_c = usize::from(topo.par_c[base_par]);
                        let (mut sum_u, mut sum_v) = (0i64, 0i64);
                        for k in 0..n_par {
                            let a = usize::from(topo.par_a[base_par + k]);
                            let b = usize::from(topo.par_b[base_par + k]);
                            let c0 = usize::from(topo.par_c[base_par + k]);
                            sum_u +=
                                i64::from(cl.uvs[a][0]) + i64::from(cl.uvs[b][0]) - i64::from(cl.uvs[c0][0]);
                            sum_v +=
                                i64::from(cl.uvs[a][1]) + i64::from(cl.uvs[b][1]) - i64::from(cl.uvs[c0][1]);
                        }
                        pu = round_div_exact(sum_u, n_par as i64);
                        pv = round_div_exact(sum_v, n_par as i64);

                        let e1x = cl.grid_pos[ref_a][0] as i32 - cl.grid_pos[ref_c][0] as i32;
                        let e1y = cl.grid_pos[ref_a][1] as i32 - cl.grid_pos[ref_c][1] as i32;
                        let e1z = cl.grid_pos[ref_a][2] as i32 - cl.grid_pos[ref_c][2] as i32;
                        let e2x = cl.grid_pos[ref_b][0] as i32 - cl.grid_pos[ref_c][0] as i32;
                        let e2y = cl.grid_pos[ref_b][1] as i32 - cl.grid_pos[ref_c][1] as i32;
                        let e2z = cl.grid_pos[ref_b][2] as i32 - cl.grid_pos[ref_c][2] as i32;
                        let dpx = gx - cl.grid_pos[ref_c][0] as i32;
                        let dpy = gy - cl.grid_pos[ref_c][1] as i32;
                        let dpz = gz - cl.grid_pos[ref_c][2] as i32;
                        let m = e1x.unsigned_abs()
                            | e1y.unsigned_abs()
                            | e1z.unsigned_abs()
                            | e2x.unsigned_abs()
                            | e2y.unsigned_abs()
                            | e2z.unsigned_abs()
                            | dpx.unsigned_abs()
                            | dpy.unsigned_abs()
                            | dpz.unsigned_abs();
                        let sh = if m > 255 { 24 - m.leading_zeros() } else { 0 };
                        let (a1x, a1y, a1z) =
                            (i64::from(e1x >> sh), i64::from(e1y >> sh), i64::from(e1z >> sh));
                        let (a2x, a2y, a2z) =
                            (i64::from(e2x >> sh), i64::from(e2y >> sh), i64::from(e2z >> sh));
                        let (bpx, bpy, bpz) =
                            (i64::from(dpx >> sh), i64::from(dpy >> sh), i64::from(dpz >> sh));
                        let d11 = a1x * a1x + a1y * a1y + a1z * a1z;
                        let d12 = a1x * a2x + a1y * a2y + a1z * a2z;
                        let d22 = a2x * a2x + a2y * a2y + a2z * a2z;
                        let det = d11 * d22 - d12 * d12;
                        if det > 0 {
                            let r1 = bpx * a1x + bpy * a1y + bpz * a1z;
                            let r2 = bpx * a2x + bpy * a2y + bpz * a2z;
                            let al_q = ((r1 * d22 - r2 * d12) * 256) / det;
                            let be_q = ((d11 * r2 - d12 * r1) * 256) / det;
                            if al_q > -1024 && al_q < 1024 && be_q > -1024 && be_q < 1024 {
                                let u_c = i32::from(cl.uvs[ref_c][0]);
                                let v_c = i32::from(cl.uvs[ref_c][1]);
                                let du_a = ((i32::from(cl.uvs[ref_a][0]) - u_c + 32_768) & 0xffff) - 32_768;
                                let du_b = ((i32::from(cl.uvs[ref_b][0]) - u_c + 32_768) & 0xffff) - 32_768;
                                let dv_a = ((i32::from(cl.uvs[ref_a][1]) - v_c + 32_768) & 0xffff) - 32_768;
                                let dv_b = ((i32::from(cl.uvs[ref_b][1]) - v_c + 32_768) & 0xffff) - 32_768;
                                let su = al_q * i64::from(du_a) + be_q * i64::from(du_b);
                                let sv = al_q * i64::from(dv_a) + be_q * i64::from(dv_b);
                                pu = (u_c + (su / 256) as i32) & 0xffff;
                                pv = (v_c + (sv / 256) as i32) & 0xffff;
                            }
                        }
                    } else if topo.adj_cnt[i] > 0 {
                        let k_cnt = usize::from(topo.adj_cnt[i]);
                        let base = i << 3;
                        let (mut sum_u, mut sum_v) = (0i64, 0i64);
                        for k in 0..k_cnt {
                            let u = usize::from(topo.adj_v[base + k]);
                            sum_u += i64::from(cl.uvs[u][0]);
                            sum_v += i64::from(cl.uvs[u][1]);
                        }
                        pu = round_div_exact(sum_u, k_cnt as i64);
                        pv = round_div_exact(sum_v, k_cnt as i64);
                    } else if i > 0 {
                        pu = i32::from(cl.uvs[i - 1][0]);
                        pv = i32::from(cl.uvs[i - 1][1]);
                    }
                    let mut du = (i32::from(qu) - pu) & 0xffff;
                    if du >= 32_768 {
                        du -= 65_536;
                    }
                    let mut dv = (i32::from(qv) - pv) & 0xffff;
                    if dv >= 32_768 {
                        dv -= 65_536;
                    }
                    push_exp_sym_192(&mut s_uv_u, &mut s_raw_bits, du);
                    push_exp_sym_192(&mut s_uv_v, &mut s_raw_bits, dv);
                    if sid >= 0 && seam.sv_has_attr[sid as usize] == 0 {
                        let su = sid as usize;
                        seam.sv_u[su] = qu;
                        seam.sv_v[su] = qv;
                        seam.sv_has_attr[su] = 1;
                    }
                }
            }
        }

        prev_cl_x0 = cl.grid_pos[0][0] as i32;
        prev_cl_y0 = cl.grid_pos[0][1] as i32;
        prev_cl_z0 = cl.grid_pos[0][2] as i32;
        if has_uvs {
            prev_cl_u0 = i32::from(cl.uvs[0][0]);
            prev_cl_v0 = i32::from(cl.uvs[0][1]);
        }

        let mut gnx = vec![0.0f64; nv];
        let mut gny = vec![0.0f64; nv];
        let mut gnz = vec![0.0f64; nv];
        for &[n0, n1, n2] in &cl.triangles {
            let (i0, i1, i2) = (usize::from(n0), usize::from(n1), usize::from(n2));
            let e1x = (f64::from(cl.grid_pos[i1][0]) - f64::from(cl.grid_pos[i0][0])) * sx;
            let e1y = (f64::from(cl.grid_pos[i1][1]) - f64::from(cl.grid_pos[i0][1])) * sy;
            let e1z = (f64::from(cl.grid_pos[i1][2]) - f64::from(cl.grid_pos[i0][2])) * sz;
            let e2x = (f64::from(cl.grid_pos[i2][0]) - f64::from(cl.grid_pos[i0][0])) * sx;
            let e2y = (f64::from(cl.grid_pos[i2][1]) - f64::from(cl.grid_pos[i0][1])) * sy;
            let e2z = (f64::from(cl.grid_pos[i2][2]) - f64::from(cl.grid_pos[i0][2])) * sz;
            let cx = e1y * e2z - e1z * e2y;
            let cy = e1z * e2x - e1x * e2z;
            let cz = e1x * e2y - e1y * e2x;
            for idx in [i0, i1, i2] {
                gnx[idx] += cx;
                gny[idx] += cy;
                gnz[idx] += cz;
            }
        }
        for i in 0..nv {
            let sid = seam_ids[i];
            if sid >= 0 {
                let su = sid as usize;
                seam.sv_geo_x[su] += gnx[i];
                seam.sv_geo_y[su] += gny[i];
                seam.sv_geo_z[su] += gnz[i];
                seam.sv_geo_cnt[su] = seam.sv_geo_cnt[su].saturating_add(1);
            }
        }
        seam.insert_boundary_edges(&topo, &seam_ids);

        let bx = ceil_log2(max_x - min_x + 1);
        let by = ceil_log2(max_y - min_y + 1);
        let bz = ceil_log2(max_z - min_z + 1);
        let bu = if has_uvs { ceil_log2(max_u - min_u + 1) } else { 0 };
        let bv = if has_uvs { ceil_log2(max_v - min_v + 1) } else { 0 };
        let idx_bits = ceil_log2(nv as u32).max(1);
        let tri_delta_bits = ceil_log2(cl.max_tri_delta + 1).max(1);
        let vert_bits = bx + by + bz + 2 * nor_bits + cav_bits + bu + bv;
        let tri_bit_off = (nv as u32) * vert_bits;
        let tri_bits = idx_bits + 2 * tri_delta_bits;
        let data_words = (tri_bit_off + (nt as u32) * tri_bits).div_ceil(32);
        total_gpu_words = total_gpu_words.saturating_add(hdr_words + data_words);

        pass1.push(Pass1Cluster {
            nv,
            oct_normals: cl.oct_normals.clone(),
            is_bnd: topo.is_bnd,
            seam_ids,
            adj_cnt: topo.adj_cnt,
            adj_v: topo.adj_v,
            gnx,
            gny,
            gnz,
        });
    }

    // Pass 2: page-wide 360-degree GeoN normal residuals + seam normal copy.
    for pc1 in &pass1 {
        let mut dnx_arr = vec![0i32; pc1.nv];
        let mut dny_arr = vec![0i32; pc1.nv];
        for i in 0..pc1.nv {
            let [nx_i, ny_i] = pc1.oct_normals[i];
            if pc1.is_bnd[i] == 0 {
                let [pgnx, pgny] = pack_oct_deterministic(pc1.gnx[i], pc1.gny[i], pc1.gnz[i]);
                let mut dnx = (i32::from(nx_i) - i32::from(pgnx)) & 0xff;
                if dnx >= 128 {
                    dnx -= 256;
                }
                let mut dny = (i32::from(ny_i) - i32::from(pgny)) & 0xff;
                if dny >= 128 {
                    dny -= 256;
                }
                dnx_arr[i] = dnx;
                dny_arr[i] = dny;
                s_nx_int.push((zigzag_encode(dnx) & 0xff) as u8);
                s_ny_int.push((zigzag_encode(dny) & 0xff) as u8);
            } else {
                let su = pc1.seam_ids[i] as usize;
                if seam.sv_has_nor[su] != 0 {
                    if nx_i == seam.sv_nx[su] && ny_i == seam.sv_ny[su] {
                        s_seam_nor.push(0);
                    } else {
                        s_seam_nor.push(1);
                        let mut rx = (i32::from(nx_i) - i32::from(seam.sv_nx[su])) & 0xff;
                        if rx >= 128 {
                            rx -= 256;
                        }
                        let mut ry = (i32::from(ny_i) - i32::from(seam.sv_ny[su])) & 0xff;
                        if ry >= 128 {
                            ry -= 256;
                        }
                        s_nx_bnd.push((zigzag_encode(rx) & 0xff) as u8);
                        s_ny_bnd.push((zigzag_encode(ry) & 0xff) as u8);
                    }
                    dnx_arr[i] = 0;
                    dny_arr[i] = 0;
                } else {
                    let [pgnx, pgny] =
                        pack_oct_deterministic(seam.sv_geo_x[su], seam.sv_geo_y[su], seam.sv_geo_z[su]);
                    let mut dnx = (i32::from(nx_i) - i32::from(pgnx)) & 0xff;
                    if dnx >= 128 {
                        dnx -= 256;
                    }
                    let mut dny = (i32::from(ny_i) - i32::from(pgny)) & 0xff;
                    if dny >= 128 {
                        dny -= 256;
                    }
                    dnx_arr[i] = dnx;
                    dny_arr[i] = dny;
                    if seam.sv_geo_cnt[su] >= 2 {
                        s_nx_int.push((zigzag_encode(dnx) & 0xff) as u8);
                        s_ny_int.push((zigzag_encode(dny) & 0xff) as u8);
                    } else {
                        let (mut sx_r, mut sy_r, mut k_r) = (0i32, 0i32, 0i32);
                        let k_cnt = usize::from(pc1.adj_cnt[i]);
                        let base = i << 3;
                        for k in 0..k_cnt {
                            let u = usize::from(pc1.adj_v[base + k]);
                            if pc1.is_bnd[u] != 0 {
                                sx_r += dnx_arr[u];
                                sy_r += dny_arr[u];
                                k_r += 1;
                            }
                        }
                        let p_rx = if k_r > 0 { sx_r / (2 * k_r) } else { 0 };
                        let p_ry = if k_r > 0 { sy_r / (2 * k_r) } else { 0 };
                        let mut rdx = (dnx - p_rx) & 0xff;
                        if rdx >= 128 {
                            rdx -= 256;
                        }
                        let mut rdy = (dny - p_ry) & 0xff;
                        if rdy >= 128 {
                            rdy -= 256;
                        }
                        s_nx_bnd.push((zigzag_encode(rdx) & 0xff) as u8);
                        s_ny_bnd.push((zigzag_encode(rdy) & 0xff) as u8);
                    }
                    seam.sv_nx[su] = nx_i;
                    seam.sv_ny[su] = ny_i;
                    seam.sv_has_nor[su] = 1;
                }
            }
        }
    }

    s_raw_bits.flush();

    let vmz_flags = (if has_uvs { VMZ8_FLAG_HAS_UVS } else { 0 })
        | (if grid.pos_bits == 15 { VMZ8_FLAG_POS15 } else { 0 })
        | VMZ8_FLAG_BITPACKED;

    Ok(Vmz8EncodedStreams {
        decoded_gpu_bytes: total_gpu_words
            .saturating_add(VMZ8_GPU_GUARD_WORDS as u32)
            .saturating_mul(4),
        cluster_count: cl_count as u32,
        vmz_flags,
        chunks: [
            cl_hdr,
            s_eb,
            s_eb_extra,
            s_zip,
            s_seam_attr,
            s_seam_nor,
            s_dx_p,
            s_dy_p,
            s_dz_p,
            s_dx_o,
            s_dy_o,
            s_dz_o,
            s_nx_int,
            s_ny_int,
            s_nx_bnd,
            s_ny_bnd,
            s_cav,
            s_uv_u,
            s_uv_v,
            s_raw_bits.bytes,
        ],
    })
}

struct BitPackWriter<'a> {
    out: &'a mut [u32],
    w_pos: usize,
    w_acc: u32,
    w_bits: u32,
}

impl<'a> BitPackWriter<'a> {
    fn new(out: &'a mut [u32], start: usize) -> Self {
        Self {
            out,
            w_pos: start,
            w_acc: 0,
            w_bits: 0,
        }
    }

    fn push(&mut self, val: u32, n: u32) -> Result<(), WebvgError> {
        if n == 0 {
            return Ok(());
        }
        let mask = if n >= 32 { u32::MAX } else { (1u32 << n) - 1 };
        let v = val & mask;
        self.w_acc |= v << self.w_bits;
        self.w_bits += n;
        if self.w_bits >= 32 {
            let slot = self.out.get_mut(self.w_pos).ok_or(WebvgError::PageSymbol {
                reason: "VMZ8 decoded GPU buffer too small",
            })?;
            *slot = self.w_acc;
            self.w_pos += 1;
            self.w_bits -= 32;
            self.w_acc = if self.w_bits > 0 {
                v >> (n - self.w_bits)
            } else {
                0
            };
        }
        Ok(())
    }

    fn flush(self) -> Result<(), WebvgError> {
        if self.w_bits > 0 {
            let slot = self.out.get_mut(self.w_pos).ok_or(WebvgError::PageSymbol {
                reason: "VMZ8 decoded GPU buffer too small on flush",
            })?;
            *slot = self.w_acc;
        }
        Ok(())
    }
}

/// Decodes a self-contained raw VMZ8 page blob (magic `0x385A4D56`, matching `decodeVmz8SinglePage`).
///
/// # Errors
///
/// Returns [`WebvgError::PageTruncated`] on short input and [`WebvgError::PageSymbol`] on bad magic,
/// unknown flags, out-of-range symbols, or trailing unconsumed bytes.
pub fn decode_vmz8_raw_page(
    blob: &[u8],
    aabb_min: [f32; 3],
    aabb_extent: [f32; 3],
) -> Result<DecodedVmz8Page, WebvgError> {
    if blob.len() < 92 {
        return Err(WebvgError::PageTruncated {
            reason: "VMZ8 header shorter than 92 bytes",
        });
    }
    let read_u32_at =
        |off: usize| -> u32 { u32::from_le_bytes([blob[off], blob[off + 1], blob[off + 2], blob[off + 3]]) };
    let magic = read_u32_at(0);
    if magic != VMZ8_MAGIC {
        return Err(WebvgError::PageSymbol {
            reason: "bad VMZ8 magic",
        });
    }
    let decoded_gpu_bytes = read_u32_at(4);
    let cl_count = read_u32_at(8) as usize;
    let vmz_flags = read_u32_at(12);
    if cl_count == 0 || cl_count > MAX_VMZ8_CLUSTERS {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 cluster count out of range",
        });
    }
    let allowed_flags = VMZ8_FLAG_HAS_UVS | VMZ8_FLAG_POS15 | VMZ8_FLAG_BITPACKED;
    if (vmz_flags & !allowed_flags) != 0 {
        return Err(WebvgError::PageSymbol {
            reason: "unknown VMZ8 flag bits",
        });
    }

    let cl_hdr_end = 92usize
        .checked_add(cl_count * 2)
        .ok_or(WebvgError::PageTruncated {
            reason: "VMZ8 cluster header overflow",
        })?;
    if blob.len() < cl_hdr_end {
        return Err(WebvgError::PageTruncated {
            reason: "VMZ8 truncated inside cluster headers",
        });
    }
    let mut chunks: [&[u8]; 20] = [&[]; 20];
    chunks[0] = &blob[92..cl_hdr_end];
    let mut off = cl_hdr_end;
    for (s, chunk_slot) in chunks[1..].iter_mut().enumerate() {
        let len = read_u32_at(16 + s * 4) as usize;
        if len > MAX_VMZ8_STREAM_BYTES {
            return Err(WebvgError::PageSymbol {
                reason: "VMZ8 stream length exceeds limit",
            });
        }
        let end = off.checked_add(len).ok_or(WebvgError::PageTruncated {
            reason: "VMZ8 stream offset overflow",
        })?;
        let slice = blob.get(off..end).ok_or(WebvgError::PageTruncated {
            reason: "VMZ8 blob truncated inside streams",
        })?;
        *chunk_slot = slice;
        off = end;
    }
    if off != blob.len() {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 blob has trailing unconsumed bytes",
        });
    }

    decode_vmz8_from_chunks(
        &chunks,
        cl_count,
        decoded_gpu_bytes,
        vmz_flags,
        aabb_min,
        aabb_extent,
    )
}

/// Decodes one VMZ8 page from its 20 SoA chunks (`clHdr`, 18 byte streams, and `sRawBits`).
///
/// # Errors
///
/// Returns [`WebvgError::PageTruncated`] when a stream ends early and [`WebvgError::PageSymbol`]
/// on any invalid Edgebreaker code, out-of-range seam index, mismatched GPU size, or leftover bytes.
pub fn decode_vmz8_from_chunks(
    chunks: &[&[u8]; 20],
    cl_count: usize,
    decoded_gpu_bytes: u32,
    vmz_flags: u32,
    aabb_min: [f32; 3],
    aabb_extent: [f32; 3],
) -> Result<DecodedVmz8Page, WebvgError> {
    if cl_count == 0 || cl_count > MAX_VMZ8_CLUSTERS {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 cluster count out of range",
        });
    }
    if chunks[0].len() != cl_count * 2 {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 cluster header length mismatch",
        });
    }
    let decoded_gpu_len = decoded_gpu_bytes as usize;
    if !decoded_gpu_len.is_multiple_of(4) || decoded_gpu_len > MAX_VMZ8_GPU_BYTES {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 decoded GPU byte size invalid",
        });
    }
    if !aabb_min.iter().all(|v| v.is_finite()) || !aabb_extent.iter().all(|v| v.is_finite() && *v > 0.0) {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 quantization bounds non-finite",
        });
    }

    let has_uvs = (vmz_flags & VMZ8_FLAG_HAS_UVS) != 0;
    let is_pos15 = (vmz_flags & VMZ8_FLAG_POS15) != 0;
    let pos_bits = if is_pos15 { 15 } else { 14 };
    let grid = QuantGrid::from_min_extent(aabb_min, aabb_extent, pos_bits);
    let pos_max = grid.pos_max as i32;
    let sx = f64::from(aabb_extent[0]) / f64::from(grid.pos_max);
    let sy = f64::from(aabb_extent[1]) / f64::from(grid.pos_max);
    let sz = f64::from(aabb_extent[2]) / f64::from(grid.pos_max);

    let cl_hdr = chunks[0];
    let s_eb = chunks[1];
    let s_ex = chunks[2];
    let s_zip = chunks[3];
    let s_sa = chunks[4];
    let s_sn = chunks[5];
    let s_dx_p = chunks[6];
    let s_dy_p = chunks[7];
    let s_dz_p = chunks[8];
    let s_dx_o = chunks[9];
    let s_dy_o = chunks[10];
    let s_dz_o = chunks[11];
    let s_nx_i = chunks[12];
    let s_ny_i = chunks[13];
    let s_nx_b = chunks[14];
    let s_ny_b = chunks[15];
    let s_cav = chunks[16];
    let s_uv_u = chunks[17];
    let s_uv_v = chunks[18];
    let mut rb = RawBitReader::new(chunks[19]);

    let mut eb_pos = 0usize;
    let mut ex_pos = 0usize;
    let mut zip_pos = 0usize;
    let mut sa_pos = 0usize;
    let mut sn_pos = 0usize;
    let mut dx_p_pos = 0usize;
    let mut dy_p_pos = 0usize;
    let mut dz_p_pos = 0usize;
    let mut dx_o_pos = 0usize;
    let mut dy_o_pos = 0usize;
    let mut dz_o_pos = 0usize;
    let mut nx_i_pos = 0usize;
    let mut ny_i_pos = 0usize;
    let mut nx_b_pos = 0usize;
    let mut ny_b_pos = 0usize;
    let mut cav_pos = 0usize;
    let mut uv_u_pos = 0usize;
    let mut uv_v_pos = 0usize;

    let read_byte = |buf: &[u8], pos: &mut usize| -> Result<u8, WebvgError> {
        let b = *buf.get(*pos).ok_or(WebvgError::PageTruncated {
            reason: "VMZ8 attribute stream truncated",
        })?;
        *pos += 1;
        Ok(b)
    };

    let mut seam = SeamTable::new(cl_count * 48 + 64);

    struct DecodedPass1 {
        nv: usize,
        nt: usize,
        max_tri_delta: u32,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        min_z: i32,
        max_z: i32,
        min_u: i32,
        max_u: i32,
        min_v: i32,
        max_v: i32,
        gx: Vec<i32>,
        gy: Vec<i32>,
        gz: Vec<i32>,
        cav: Vec<u8>,
        u16_v: Vec<u16>,
        v16_v: Vec<u16>,
        is_bnd: Vec<u8>,
        seam_ids: Vec<i32>,
        adj_cnt: Vec<u8>,
        adj_v: Vec<u8>,
        gnx: Vec<f64>,
        gny: Vec<f64>,
        gnz: Vec<f64>,
        triangles: Vec<[u8; 3]>,
        rot_triangles: Vec<[u8; 3]>,
    }

    let mut pass1 = Vec::with_capacity(cl_count);
    let mut prev_cl_x0 = 0i32;
    let mut prev_cl_y0 = 0i32;
    let mut prev_cl_z0 = 0i32;
    let mut prev_cl_u0 = 32_768i32;
    let mut prev_cl_v0 = 32_768i32;

    for c in 0..cl_count {
        let nv = usize::from(cl_hdr[c * 2]);
        let nt = usize::from(cl_hdr[c * 2 + 1]);
        let eb = decode_edgebreaker(s_eb, &mut eb_pos, s_ex, &mut ex_pos, nv, nt)?;
        let topo = build_cluster_topology(nv, &eb.triangles);
        let has_prior_seams = !seam.sv_next.is_empty();

        let mut gx_arr = vec![0i32; nv];
        let mut gy_arr = vec![0i32; nv];
        let mut gz_arr = vec![0i32; nv];
        let mut cav_arr = if has_uvs { Vec::new() } else { vec![0u8; nv] };
        let mut u16_arr = if has_uvs { vec![0u16; nv] } else { Vec::new() };
        let mut v16_arr = if has_uvs { vec![0u16; nv] } else { Vec::new() };
        let mut seam_ids = vec![-1i32; nv];

        let mut min_x = pos_max;
        let mut min_y = pos_max;
        let mut min_z = pos_max;
        let mut max_x = 0i32;
        let mut max_y = 0i32;
        let mut max_z = 0i32;
        let mut min_u = 65_535i32;
        let mut max_u = 0i32;
        let mut min_v = 65_535i32;
        let mut max_v = 0i32;

        for i in 0..nv {
            let bnd = topo.is_bnd[i];
            let n_par = usize::from(topo.par_cnt[i]);
            let base_par = i << 2;
            let mut gx = 0i32;
            let mut gy = 0i32;
            let mut gz = 0i32;
            let mut zipped = false;
            let mut hit_sid = -1i32;
            let mut e1x = 0i64;
            let mut e1y = 0i64;
            let mut e1z = 0i64;
            let mut e2x = 0i64;
            let mut e2y = 0i64;
            let mut e2z = 0i64;
            let mut has_edges = false;

            if has_prior_seams && (topo.bnd_from_cnt[i] | topo.bnd_to_cnt[i]) != 0 {
                let (cands, c_cnt) = seam.gather_zip_cands(i, &topo, &seam_ids);
                if c_cnt > 0 {
                    let z = usize::from(read_byte(s_zip, &mut zip_pos)?);
                    if z > c_cnt {
                        return Err(WebvgError::PageSymbol {
                            reason: "VMZ8 seam zipper index out of range",
                        });
                    }
                    if z > 0 {
                        hit_sid = cands[z - 1];
                        let hu = hit_sid as usize;
                        gx = seam.sv_gx[hu];
                        gy = seam.sv_gy[hu];
                        gz = seam.sv_gz[hu];
                        zipped = true;
                    }
                }
            }

            if !zipped {
                let (mut px, mut py, mut pz) = (prev_cl_x0, prev_cl_y0, prev_cl_z0);
                let (dx, dy, dz);
                if n_par > 0 {
                    let ref_a = usize::from(topo.par_a[base_par]);
                    let ref_b = usize::from(topo.par_b[base_par]);
                    let ref_c = usize::from(topo.par_c[base_par]);
                    let (mut sum_x, mut sum_y, mut sum_z) = (0i64, 0i64, 0i64);
                    for k in 0..n_par {
                        let a = usize::from(topo.par_a[base_par + k]);
                        let b = usize::from(topo.par_b[base_par + k]);
                        let c0 = usize::from(topo.par_c[base_par + k]);
                        sum_x += i64::from(gx_arr[a]) + i64::from(gx_arr[b]) - i64::from(gx_arr[c0]);
                        sum_y += i64::from(gy_arr[a]) + i64::from(gy_arr[b]) - i64::from(gy_arr[c0]);
                        sum_z += i64::from(gz_arr[a]) + i64::from(gz_arr[b]) - i64::from(gz_arr[c0]);
                    }
                    px = round_div_exact(sum_x, n_par as i64);
                    py = round_div_exact(sum_y, n_par as i64);
                    pz = round_div_exact(sum_z, n_par as i64);

                    let sx_sym = read_byte(s_dx_p, &mut dx_p_pos)?;
                    let ldx = zigzag_decode(rb.read_exp192(sx_sym)?);
                    let sy_sym = read_byte(s_dy_p, &mut dy_p_pos)?;
                    let ldy = zigzag_decode(rb.read_exp192(sy_sym)?);
                    let sz_sym = read_byte(s_dz_p, &mut dz_p_pos)?;
                    let ldz = zigzag_decode(rb.read_exp192(sz_sym)?);

                    e1x = i64::from(gx_arr[ref_a]) - i64::from(gx_arr[ref_c]);
                    e1y = i64::from(gy_arr[ref_a]) - i64::from(gy_arr[ref_c]);
                    e1z = i64::from(gz_arr[ref_a]) - i64::from(gz_arr[ref_c]);
                    e2x = i64::from(gx_arr[ref_b]) - i64::from(gx_arr[ref_c]);
                    e2y = i64::from(gy_arr[ref_b]) - i64::from(gy_arr[ref_c]);
                    e2z = i64::from(gz_arr[ref_b]) - i64::from(gz_arr[ref_c]);
                    has_edges = true;

                    let nx_t = e1y * e2z - e1z * e2y;
                    let ny_t = e1z * e2x - e1x * e2z;
                    let nz_t = e1x * e2y - e1y * e2x;
                    let (ax, ay, az) = (nx_t.abs(), ny_t.abs(), nz_t.abs());
                    if az >= ax && az >= ay && az > 0 {
                        dx = ldx;
                        dy = ldy;
                        let num = nx_t * i64::from(dx) + ny_t * i64::from(dy);
                        dz = if num != 0 {
                            ldz.wrapping_add(((-3 * num) / (4 * nz_t)) as i32)
                        } else {
                            ldz
                        };
                    } else if ay >= ax && ay > 0 {
                        dx = ldx;
                        dz = ldz;
                        let num = nx_t * i64::from(dx) + nz_t * i64::from(dz);
                        dy = if num != 0 {
                            ldy.wrapping_add(((-3 * num) / (4 * ny_t)) as i32)
                        } else {
                            ldy
                        };
                    } else if ax > 0 {
                        dy = ldy;
                        dz = ldz;
                        let num = ny_t * i64::from(dy) + nz_t * i64::from(dz);
                        dx = if num != 0 {
                            ldx.wrapping_add(((-3 * num) / (4 * nx_t)) as i32)
                        } else {
                            ldx
                        };
                    } else {
                        dx = ldx;
                        dy = ldy;
                        dz = ldz;
                    }
                } else {
                    let k_cnt = usize::from(topo.adj_cnt[i]);
                    if k_cnt > 0 {
                        let (mut sum_x, mut sum_y, mut sum_z) = (0i64, 0i64, 0i64);
                        let base = i << 3;
                        for k in 0..k_cnt {
                            let u0 = usize::from(topo.adj_v[base + k]);
                            sum_x += i64::from(gx_arr[u0]);
                            sum_y += i64::from(gy_arr[u0]);
                            sum_z += i64::from(gz_arr[u0]);
                        }
                        px = round_div_exact(sum_x, k_cnt as i64);
                        py = round_div_exact(sum_y, k_cnt as i64);
                        pz = round_div_exact(sum_z, k_cnt as i64);
                    } else if i > 0 {
                        px = gx_arr[i - 1];
                        py = gy_arr[i - 1];
                        pz = gz_arr[i - 1];
                    }
                    let sx_sym = read_byte(s_dx_o, &mut dx_o_pos)?;
                    dx = zigzag_decode(rb.read_exp192(sx_sym)?);
                    let sy_sym = read_byte(s_dy_o, &mut dy_o_pos)?;
                    dy = zigzag_decode(rb.read_exp192(sy_sym)?);
                    let sz_sym = read_byte(s_dz_o, &mut dz_o_pos)?;
                    dz = zigzag_decode(rb.read_exp192(sz_sym)?);
                }
                gx = px.wrapping_add(dx);
                gy = py.wrapping_add(dy);
                gz = pz.wrapping_add(dz);
            }

            if [gx, gy, gz].iter().any(|g| !(0..=pos_max).contains(g)) {
                return Err(WebvgError::PageSymbol {
                    reason: "decoded VMZ8 vertex position outside lattice range",
                });
            }

            gx_arr[i] = gx;
            gy_arr[i] = gy;
            gz_arr[i] = gz;
            min_x = min_x.min(gx);
            max_x = max_x.max(gx);
            min_y = min_y.min(gy);
            max_y = max_y.max(gy);
            min_z = min_z.min(gz);
            max_z = max_z.max(gz);

            let sid = if bnd != 0 {
                if zipped {
                    hit_sid
                } else {
                    seam.find_or_insert(gx, gy, gz) as i32
                }
            } else {
                -1
            };
            seam_ids[i] = sid;

            if !has_uvs {
                if sid >= 0 && seam.sv_has_attr[sid as usize] != 0 {
                    let flag = read_byte(s_sa, &mut sa_pos)?;
                    if flag > 1 {
                        return Err(WebvgError::PageSymbol {
                            reason: "VMZ8 seam attr flag outside 0..=1",
                        });
                    }
                    let su = sid as usize;
                    if flag == 0 {
                        cav_arr[i] = seam.sv_cav[su];
                    } else {
                        let cs = read_byte(s_cav, &mut cav_pos)?;
                        let dc = zigzag_decode(u32::from(cs));
                        cav_arr[i] = ((i32::from(seam.sv_cav[su]).wrapping_add(dc)) & 0x3f) as u8;
                    }
                } else {
                    let mut p_cav = 32i32;
                    if n_par > 0 {
                        let mut sum_cav = 0i64;
                        for k in 0..n_par {
                            sum_cav += i64::from(cav_arr[usize::from(topo.par_a[base_par + k])])
                                + i64::from(cav_arr[usize::from(topo.par_b[base_par + k])]);
                        }
                        p_cav = ((sum_cav + n_par as i64) / (2 * n_par as i64)) as i32;
                    } else if topo.adj_cnt[i] > 0 {
                        let k_cnt = usize::from(topo.adj_cnt[i]);
                        let base = i << 3;
                        let mut sum_cav = 0i64;
                        for k in 0..k_cnt {
                            sum_cav += i64::from(cav_arr[usize::from(topo.adj_v[base + k])]);
                        }
                        p_cav = round_div_exact(sum_cav, k_cnt as i64);
                    } else if i > 0 {
                        p_cav = i32::from(cav_arr[i - 1]);
                    }
                    let cs = read_byte(s_cav, &mut cav_pos)?;
                    let dc = zigzag_decode(u32::from(cs));
                    let cv = ((p_cav.wrapping_add(dc)) & 0x3f) as u8;
                    cav_arr[i] = cv;
                    if sid >= 0 {
                        let su = sid as usize;
                        seam.sv_cav[su] = cv;
                        seam.sv_has_attr[su] = 1;
                    }
                }
            } else {
                let (qu, qv);
                let seam_copy = if sid >= 0 && seam.sv_has_attr[sid as usize] != 0 {
                    let flag = read_byte(s_sa, &mut sa_pos)?;
                    if flag > 1 {
                        return Err(WebvgError::PageSymbol {
                            reason: "VMZ8 seam UV flag outside 0..=1",
                        });
                    }
                    flag == 0
                } else {
                    false
                };
                if seam_copy {
                    let su = sid as usize;
                    qu = i32::from(seam.sv_u[su]);
                    qv = i32::from(seam.sv_v[su]);
                } else {
                    let (mut pu, mut pv) = (prev_cl_u0, prev_cl_v0);
                    if n_par > 0 {
                        let ref_a = usize::from(topo.par_a[base_par]);
                        let ref_b = usize::from(topo.par_b[base_par]);
                        let ref_c = usize::from(topo.par_c[base_par]);
                        if !has_edges {
                            e1x = i64::from(gx_arr[ref_a]) - i64::from(gx_arr[ref_c]);
                            e1y = i64::from(gy_arr[ref_a]) - i64::from(gy_arr[ref_c]);
                            e1z = i64::from(gz_arr[ref_a]) - i64::from(gz_arr[ref_c]);
                            e2x = i64::from(gx_arr[ref_b]) - i64::from(gx_arr[ref_c]);
                            e2y = i64::from(gy_arr[ref_b]) - i64::from(gy_arr[ref_c]);
                            e2z = i64::from(gz_arr[ref_b]) - i64::from(gz_arr[ref_c]);
                        }
                        let dpx = gx - gx_arr[ref_c];
                        let dpy = gy - gy_arr[ref_c];
                        let dpz = gz - gz_arr[ref_c];
                        let m = (e1x.unsigned_abs()
                            | e1y.unsigned_abs()
                            | e1z.unsigned_abs()
                            | e2x.unsigned_abs()
                            | e2y.unsigned_abs()
                            | e2z.unsigned_abs()
                            | u64::from(dpx.unsigned_abs())
                            | u64::from(dpy.unsigned_abs())
                            | u64::from(dpz.unsigned_abs())) as u32;
                        let sh = if m > 255 { 24 - m.leading_zeros() } else { 0 };
                        let (a1x, a1y, a1z) = (e1x >> sh, e1y >> sh, e1z >> sh);
                        let (a2x, a2y, a2z) = (e2x >> sh, e2y >> sh, e2z >> sh);
                        let (bpx, bpy, bpz) =
                            (i64::from(dpx >> sh), i64::from(dpy >> sh), i64::from(dpz >> sh));
                        let d11 = a1x * a1x + a1y * a1y + a1z * a1z;
                        let d12 = a1x * a2x + a1y * a2y + a1z * a2z;
                        let d22 = a2x * a2x + a2y * a2y + a2z * a2z;
                        let det = d11 * d22 - d12 * d12;
                        let mut bary_ok = false;
                        if det > 0 {
                            let r1 = bpx * a1x + bpy * a1y + bpz * a1z;
                            let r2 = bpx * a2x + bpy * a2y + bpz * a2z;
                            let al_q = ((r1 * d22 - r2 * d12) * 256) / det;
                            let be_q = ((d11 * r2 - d12 * r1) * 256) / det;
                            if al_q > -1024 && al_q < 1024 && be_q > -1024 && be_q < 1024 {
                                let u_c = i32::from(u16_arr[ref_c]);
                                let v_c = i32::from(v16_arr[ref_c]);
                                let du_a = ((i32::from(u16_arr[ref_a]) - u_c + 32_768) & 0xffff) - 32_768;
                                let du_b = ((i32::from(u16_arr[ref_b]) - u_c + 32_768) & 0xffff) - 32_768;
                                let dv_a = ((i32::from(v16_arr[ref_a]) - v_c + 32_768) & 0xffff) - 32_768;
                                let dv_b = ((i32::from(v16_arr[ref_b]) - v_c + 32_768) & 0xffff) - 32_768;
                                let su = al_q * i64::from(du_a) + be_q * i64::from(du_b);
                                let sv = al_q * i64::from(dv_a) + be_q * i64::from(dv_b);
                                pu = (u_c + (su / 256) as i32) & 0xffff;
                                pv = (v_c + (sv / 256) as i32) & 0xffff;
                                bary_ok = true;
                            }
                        }
                        if !bary_ok {
                            let (mut sum_u, mut sum_v) = (0i64, 0i64);
                            for k in 0..n_par {
                                let a = usize::from(topo.par_a[base_par + k]);
                                let b = usize::from(topo.par_b[base_par + k]);
                                let c0 = usize::from(topo.par_c[base_par + k]);
                                sum_u +=
                                    i64::from(u16_arr[a]) + i64::from(u16_arr[b]) - i64::from(u16_arr[c0]);
                                sum_v +=
                                    i64::from(v16_arr[a]) + i64::from(v16_arr[b]) - i64::from(v16_arr[c0]);
                            }
                            pu = round_div_exact(sum_u, n_par as i64);
                            pv = round_div_exact(sum_v, n_par as i64);
                        }
                    } else if topo.adj_cnt[i] > 0 {
                        let k_cnt = usize::from(topo.adj_cnt[i]);
                        let base = i << 3;
                        let (mut sum_u, mut sum_v) = (0i64, 0i64);
                        for k in 0..k_cnt {
                            let u0 = usize::from(topo.adj_v[base + k]);
                            sum_u += i64::from(u16_arr[u0]);
                            sum_v += i64::from(v16_arr[u0]);
                        }
                        pu = round_div_exact(sum_u, k_cnt as i64);
                        pv = round_div_exact(sum_v, k_cnt as i64);
                    } else if i > 0 {
                        pu = i32::from(u16_arr[i - 1]);
                        pv = i32::from(v16_arr[i - 1]);
                    }
                    let su_sym = read_byte(s_uv_u, &mut uv_u_pos)?;
                    let du = zigzag_decode(rb.read_exp192(su_sym)?);
                    qu = (pu.wrapping_add(du)) & 0xffff;
                    let sv_sym = read_byte(s_uv_v, &mut uv_v_pos)?;
                    let dv = zigzag_decode(rb.read_exp192(sv_sym)?);
                    qv = (pv.wrapping_add(dv)) & 0xffff;
                    if sid >= 0 && seam.sv_has_attr[sid as usize] == 0 {
                        let su = sid as usize;
                        seam.sv_u[su] = qu as u16;
                        seam.sv_v[su] = qv as u16;
                        seam.sv_has_attr[su] = 1;
                    }
                }
                u16_arr[i] = qu as u16;
                v16_arr[i] = qv as u16;
                min_u = min_u.min(qu);
                max_u = max_u.max(qu);
                min_v = min_v.min(qv);
                max_v = max_v.max(qv);
            }
        }

        prev_cl_x0 = gx_arr[0];
        prev_cl_y0 = gy_arr[0];
        prev_cl_z0 = gz_arr[0];
        if has_uvs {
            prev_cl_u0 = i32::from(u16_arr[0]);
            prev_cl_v0 = i32::from(v16_arr[0]);
        }

        let mut gnx = vec![0.0f64; nv];
        let mut gny = vec![0.0f64; nv];
        let mut gnz = vec![0.0f64; nv];
        for &[n0, n1, n2] in &eb.triangles {
            let (i0, i1, i2) = (usize::from(n0), usize::from(n1), usize::from(n2));
            let e1x = f64::from(gx_arr[i1] - gx_arr[i0]) * sx;
            let e1y = f64::from(gy_arr[i1] - gy_arr[i0]) * sy;
            let e1z = f64::from(gz_arr[i1] - gz_arr[i0]) * sz;
            let e2x = f64::from(gx_arr[i2] - gx_arr[i0]) * sx;
            let e2y = f64::from(gy_arr[i2] - gy_arr[i0]) * sy;
            let e2z = f64::from(gz_arr[i2] - gz_arr[i0]) * sz;
            let cx = e1y * e2z - e1z * e2y;
            let cy = e1z * e2x - e1x * e2z;
            let cz = e1x * e2y - e1y * e2x;
            for idx in [i0, i1, i2] {
                gnx[idx] += cx;
                gny[idx] += cy;
                gnz[idx] += cz;
            }
        }
        for i in 0..nv {
            let sid = seam_ids[i];
            if sid >= 0 {
                let su = sid as usize;
                seam.sv_geo_x[su] += gnx[i];
                seam.sv_geo_y[su] += gny[i];
                seam.sv_geo_z[su] += gnz[i];
                seam.sv_geo_cnt[su] = seam.sv_geo_cnt[su].saturating_add(1);
            }
        }
        seam.insert_boundary_edges(&topo, &seam_ids);

        pass1.push(DecodedPass1 {
            nv,
            nt,
            max_tri_delta: eb.max_tri_delta,
            min_x,
            max_x,
            min_y,
            max_y,
            min_z,
            max_z,
            min_u,
            max_u,
            min_v,
            max_v,
            gx: gx_arr,
            gy: gy_arr,
            gz: gz_arr,
            cav: cav_arr,
            u16_v: u16_arr,
            v16_v: v16_arr,
            is_bnd: topo.is_bnd,
            seam_ids,
            adj_cnt: topo.adj_cnt,
            adj_v: topo.adj_v,
            gnx,
            gny,
            gnz,
            triangles: eb.triangles,
            rot_triangles: eb.rot_triangles,
        });
    }

    // Pass 2: normals + GPU bit-pack + cluster output construction.
    let mut out_u32 = vec![0u32; decoded_gpu_len / 4];
    let mut word_cursor = 0usize;
    let hdr_words = if has_uvs { 5usize } else { 3usize };
    let nor_bits = 8u32;
    let cav_bits = if has_uvs { 0u32 } else { 6u32 };
    let pos15_flag: u32 = if is_pos15 { 0x8000_0000 } else { 0 };
    let mut decoded_clusters = Vec::with_capacity(cl_count);

    for p1 in pass1 {
        let bx = ceil_log2((p1.max_x - p1.min_x + 1) as u32);
        let by = ceil_log2((p1.max_y - p1.min_y + 1) as u32);
        let bz = ceil_log2((p1.max_z - p1.min_z + 1) as u32);
        let bu = if has_uvs {
            ceil_log2((p1.max_u - p1.min_u + 1) as u32)
        } else {
            0
        };
        let bv = if has_uvs {
            ceil_log2((p1.max_v - p1.min_v + 1) as u32)
        } else {
            0
        };
        let idx_bits = ceil_log2(p1.nv as u32).max(1);
        let tri_delta_bits = ceil_log2(p1.max_tri_delta + 1).max(1);
        let vert_bits = bx + by + bz + 2 * nor_bits + cav_bits + bu + bv;
        let tri_bit_off = (p1.nv as u32) * vert_bits;
        let tri_bits = idx_bits + 2 * tri_delta_bits;
        let data_words = (tri_bit_off + (p1.nt as u32) * tri_bits).div_ceil(32) as usize;

        let data_off = word_cursor;
        word_cursor = word_cursor
            .checked_add(hdr_words + data_words)
            .ok_or(WebvgError::PageSymbol {
                reason: "VMZ8 GPU word offset overflow",
            })?;
        if word_cursor > out_u32.len() {
            return Err(WebvgError::PageSymbol {
                reason: "VMZ8 decoded GPU words exceed header decoded_gpu_bytes",
            });
        }

        out_u32[data_off] = ((p1.min_x as u32) & 0xffff) | (((p1.min_y as u32) & 0xffff) << 16);
        out_u32[data_off + 1] = ((p1.min_z as u32) & 0xffff)
            | ((bx & 31) << 16)
            | ((by & 31) << 21)
            | ((bz & 31) << 26)
            | pos15_flag;
        out_u32[data_off + 2] = (idx_bits & 15)
            | ((tri_delta_bits & 15) << 4)
            | ((nor_bits & 15) << 8)
            | ((cav_bits & 15) << 12)
            | ((tri_bit_off & 0xffff) << 16);
        if has_uvs {
            out_u32[data_off + 3] = ((p1.min_u as u32) & 0xffff) | (((p1.min_v as u32) & 0xffff) << 16);
            out_u32[data_off + 4] = (bu & 31) | ((bv & 31) << 5);
        }

        let mut writer = BitPackWriter::new(&mut out_u32, data_off + hdr_words);
        let mut dnx_arr = vec![0i32; p1.nv];
        let mut dny_arr = vec![0i32; p1.nv];
        let mut oct_normals = Vec::with_capacity(p1.nv);
        let mut grid_pos = Vec::with_capacity(p1.nv);
        let mut positions = Vec::with_capacity(p1.nv);

        for i in 0..p1.nv {
            let bnd = p1.is_bnd[i];
            // Set when an earlier cluster already decoded this seam vertex's octahedral normal.
            let mut seam_normal: Option<(u8, u8)> = None;
            let (mut gnx_v, mut gny_v, mut gnz_v) = (0.0f64, 0.0f64, 0.0f64);
            let mut sid = -1i32;

            if bnd == 0 {
                gnx_v = p1.gnx[i];
                gny_v = p1.gny[i];
                gnz_v = p1.gnz[i];
            } else {
                sid = p1.seam_ids[i];
                let su = sid as usize;
                if seam.sv_has_nor[su] != 0 {
                    let flag = read_byte(s_sn, &mut sn_pos)?;
                    if flag > 1 {
                        return Err(WebvgError::PageSymbol {
                            reason: "VMZ8 seam normal flag outside 0..=1",
                        });
                    }
                    let (mut nx, mut ny) = (seam.sv_nx[su], seam.sv_ny[su]);
                    if flag == 1 {
                        let s_nx = read_byte(s_nx_b, &mut nx_b_pos)?;
                        let s_ny = read_byte(s_ny_b, &mut ny_b_pos)?;
                        nx = (i32::from(nx).wrapping_add(zigzag_decode(u32::from(s_nx))) & 0xff) as u8;
                        ny = (i32::from(ny).wrapping_add(zigzag_decode(u32::from(s_ny))) & 0xff) as u8;
                    }
                    seam_normal = Some((nx, ny));
                    dnx_arr[i] = 0;
                    dny_arr[i] = 0;
                } else {
                    gnx_v = seam.sv_geo_x[su];
                    gny_v = seam.sv_geo_y[su];
                    gnz_v = seam.sv_geo_z[su];
                }
            }

            let (nx, ny) = if let Some(normal) = seam_normal {
                normal
            } else {
                let [pgnx, pgny] = pack_oct_deterministic(gnx_v, gny_v, gnz_v);
                let (dnx, dny);
                if bnd == 0 || seam.sv_geo_cnt[sid as usize] >= 2 {
                    let s_nx = read_byte(s_nx_i, &mut nx_i_pos)?;
                    let s_ny = read_byte(s_ny_i, &mut ny_i_pos)?;
                    dnx = zigzag_decode(u32::from(s_nx));
                    dny = zigzag_decode(u32::from(s_ny));
                } else {
                    let (mut sx_r, mut sy_r, mut k_r) = (0i32, 0i32, 0i32);
                    let k_cnt = usize::from(p1.adj_cnt[i]);
                    let base = i << 3;
                    for k in 0..k_cnt {
                        let u0 = usize::from(p1.adj_v[base + k]);
                        if p1.is_bnd[u0] != 0 {
                            sx_r += dnx_arr[u0];
                            sy_r += dny_arr[u0];
                            k_r += 1;
                        }
                    }
                    let p_rx = if k_r > 0 { sx_r / (k_r << 1) } else { 0 };
                    let p_ry = if k_r > 0 { sy_r / (k_r << 1) } else { 0 };
                    let s_nx = read_byte(s_nx_b, &mut nx_b_pos)?;
                    let s_ny = read_byte(s_ny_b, &mut ny_b_pos)?;
                    let mut dx_v = (p_rx + zigzag_decode(u32::from(s_nx))) & 0xff;
                    if dx_v >= 128 {
                        dx_v -= 256;
                    }
                    let mut dy_v = (p_ry + zigzag_decode(u32::from(s_ny))) & 0xff;
                    if dy_v >= 128 {
                        dy_v -= 256;
                    }
                    dnx = dx_v;
                    dny = dy_v;
                }
                dnx_arr[i] = dnx;
                dny_arr[i] = dny;
                let nx_v = ((i32::from(pgnx).wrapping_add(dnx)) & 0xff) as u8;
                let ny_v = ((i32::from(pgny).wrapping_add(dny)) & 0xff) as u8;
                if bnd != 0 {
                    let su = sid as usize;
                    seam.sv_nx[su] = nx_v;
                    seam.sv_ny[su] = ny_v;
                    seam.sv_has_nor[su] = 1;
                }
                (nx_v, ny_v)
            };

            oct_normals.push([nx, ny]);
            let gp = [p1.gx[i] as u32, p1.gy[i] as u32, p1.gz[i] as u32];
            grid_pos.push(gp);
            positions.push(grid.dequantize(gp));

            writer.push((p1.gx[i] - p1.min_x) as u32, bx)?;
            writer.push((p1.gy[i] - p1.min_y) as u32, by)?;
            writer.push((p1.gz[i] - p1.min_z) as u32, bz)?;
            if !has_uvs {
                let v = u32::from(nx) | (u32::from(ny) << 8) | (u32::from(p1.cav[i] & 0x3f) << 16);
                writer.push(v, 22)?;
            } else {
                let v = u32::from(nx) | (u32::from(ny) << 8);
                writer.push(v, 16)?;
                writer.push((i32::from(p1.u16_v[i]) - p1.min_u) as u32, bu)?;
                writer.push((i32::from(p1.v16_v[i]) - p1.min_v) as u32, bv)?;
            }
        }

        let idx_mask = (1u32 << idx_bits) - 1;
        let d_mask = (1u32 << tri_delta_bits) - 1;
        let d2_shift = idx_bits + tri_delta_bits;
        for &[v0, v1, v2] in &p1.rot_triangles {
            let packed_tri = (u32::from(v0) & idx_mask)
                | ((u32::from(v1 - v0) & d_mask) << idx_bits)
                | ((u32::from(v2 - v0) & d_mask) << d2_shift);
            writer.push(packed_tri, tri_bits)?;
        }
        writer.flush()?;

        let uvs = if has_uvs {
            p1.u16_v.into_iter().zip(p1.v16_v).map(|(u, v)| [u, v]).collect()
        } else {
            Vec::new()
        };

        decoded_clusters.push(DecodedVmz8Cluster {
            grid_pos,
            positions,
            oct_normals,
            cavity: p1.cav,
            uvs,
            triangles: p1.triangles,
            rot_triangles: p1.rot_triangles,
        });
    }

    // The clusters fill every word but the guard, which stays zero.
    if word_cursor + VMZ8_GPU_GUARD_WORDS != out_u32.len() {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 GPU bit-pack word count does not match decoded_gpu_bytes",
        });
    }

    // Exact consumption check across all 19 streams.
    if eb_pos != s_eb.len()
        || ex_pos != s_ex.len()
        || zip_pos != s_zip.len()
        || sa_pos != s_sa.len()
        || sn_pos != s_sn.len()
        || dx_p_pos != s_dx_p.len()
        || dy_p_pos != s_dy_p.len()
        || dz_p_pos != s_dz_p.len()
        || dx_o_pos != s_dx_o.len()
        || dy_o_pos != s_dy_o.len()
        || dz_o_pos != s_dz_o.len()
        || nx_i_pos != s_nx_i.len()
        || ny_i_pos != s_ny_i.len()
        || nx_b_pos != s_nx_b.len()
        || ny_b_pos != s_ny_b.len()
        || cav_pos != s_cav.len()
        || uv_u_pos != s_uv_u.len()
        || uv_v_pos != s_uv_v.len()
    {
        return Err(WebvgError::PageSymbol {
            reason: "VMZ8 stream bytes were not consumed exactly",
        });
    }
    rb.finish_exact()?;

    let mut gpu_payload = Vec::with_capacity(decoded_gpu_len);
    for w in out_u32 {
        gpu_payload.extend_from_slice(&w.to_le_bytes());
    }

    Ok(DecodedVmz8Page {
        vmz_flags,
        clusters: decoded_clusters,
        gpu_payload,
    })
}

// =================================================================================================
// rANS4 (11-bit, M = 2048, L = 2^20) & Order-1 rANS1 (8-bit, M = 256, L = 2^20, 6 contexts)
// Ported from src/engine/vgs-codec.ts and tools/pack-static.mjs.
// =================================================================================================

fn normalize_freqs(counts: &[u32], m: usize) -> Vec<u16> {
    let alpha = counts.len();
    let mut freqs = vec![0u16; alpha];
    let total: u64 = counts.iter().map(|&c| u64::from(c)).sum();
    if total == 0 {
        freqs[0] = m as u16;
        return freqs;
    }
    let scale = (m as f64) / (total as f64);
    let mut sum: usize = 0;
    let mut max_s: usize = 0;
    for (s, &c) in counts.iter().enumerate() {
        if c > 0 {
            let f = ((f64::from(c) * scale + 0.5) as usize).max(1);
            freqs[s] = f as u16;
            sum += f;
            if freqs[s] > freqs[max_s] {
                max_s = s;
            }
        }
    }
    while sum > m {
        let mut best = max_s;
        let mut best_score = f64::MAX;
        for (s, &c) in counts.iter().enumerate() {
            let f = usize::from(freqs[s]);
            if f > 1 {
                let sc = f64::from(c) / ((f * (f - 1)) as f64);
                if sc < best_score {
                    best_score = sc;
                    best = s;
                }
            }
        }
        freqs[best] -= 1;
        sum -= 1;
    }
    while sum < m {
        let mut best = max_s;
        let mut best_score = -1.0f64;
        for (s, &c) in counts.iter().enumerate() {
            let f = usize::from(freqs[s]);
            if f > 0 {
                let sc = f64::from(c) / ((f * (f + 1)) as f64);
                if sc > best_score {
                    best_score = sc;
                    best = s;
                }
            }
        }
        freqs[best] += 1;
        sum += 1;
    }
    freqs
}

/// Encoded symbol table for one VMZ8 page (`18` rANS4 tables + `6` Order-1 rANS1 tables).
#[derive(Clone, Debug)]
pub struct VgsCodebook {
    /// Per-stream frequencies (`None` for empty streams), indexed by chunk `0..19` (`[1]` is `None`).
    pub r4_freqs: [Option<[u16; 256]>; 19],
    /// Order-1 6-context frequencies for chunk `1` (`sEb`, symbols `0..=5`).
    pub r1_freqs: [[u16; RANS1_ALPHA]; RANS1_ALPHA],
}

impl VgsCodebook {
    /// Builds a normalized static codebook covering all 20 VMZ8 chunks of one page.
    ///
    /// # Errors
    ///
    /// Returns [`WebvgError::PageSymbol`] if any Edgebreaker symbol in `chunks[1]` is `> 5`.
    pub fn from_chunks(chunks: &[Vec<u8>; 20]) -> Result<Self, WebvgError> {
        let mut r4_freqs: [Option<[u16; 256]>; 19] = [None; 19];
        for &k in &VGS1_R4_CHUNKS {
            let ch = &chunks[k];
            if ch.is_empty() {
                continue;
            }
            let mut counts = [0u32; 256];
            for &b in ch {
                counts[usize::from(b)] += 1;
            }
            let norm = normalize_freqs(&counts, RANS4_M);
            let mut arr = [0u16; 256];
            arr.copy_from_slice(&norm);
            r4_freqs[k] = Some(arr);
        }

        let mut c1 = [[0u32; RANS1_ALPHA]; RANS1_ALPHA];
        let mut prev = 0usize;
        for &s in &chunks[1] {
            if usize::from(s) >= RANS1_ALPHA {
                return Err(WebvgError::PageSymbol {
                    reason: "Edgebreaker symbol outside 0..=5 during codebook build",
                });
            }
            c1[prev][usize::from(s)] += 1;
            prev = usize::from(s);
        }
        let mut r1_freqs = [[0u16; RANS1_ALPHA]; RANS1_ALPHA];
        for (counts_ctx, freq_ctx) in c1.iter().zip(r1_freqs.iter_mut()) {
            let norm = normalize_freqs(counts_ctx, RANS1_M);
            freq_ctx.copy_from_slice(&norm);
        }

        Ok(Self { r4_freqs, r1_freqs })
    }

    /// Serializes this codebook in the exact `vgs-codec.ts` `parseVgsCodebooks` wire format.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        for &k in &VGS1_R4_CHUNKS {
            let Some(freqs) = self.r4_freqs[k] else {
                out.push(0);
                continue;
            };
            let n_sym = freqs.iter().filter(|&&f| f > 0).count();
            out.push(1);
            out.push((n_sym - 1) as u8);
            for (s, &f) in freqs.iter().enumerate() {
                if f > 0 {
                    out.push(s as u8);
                    if f < 128 {
                        out.push(f as u8);
                    } else {
                        out.push(((f & 0x7f) | 0x80) as u8);
                        out.push((f >> 7) as u8);
                    }
                }
            }
        }
        for row in &self.r1_freqs {
            let mut mask = 0u8;
            for (s, &f) in row.iter().enumerate() {
                if f > 0 {
                    mask |= 1 << s;
                }
            }
            out.push(mask);
            for &f in row {
                if f > 0 {
                    out.push((f - 1) as u8);
                }
            }
        }
        out
    }

    /// Parses one serialized codebook and builds decode lookup tables (`parseVgsCodebooks`).
    ///
    /// # Errors
    ///
    /// [`WebvgError::PageTruncated`] on EOF or [`WebvgError::PageSymbol`] on corrupt sums/trailing bytes.
    pub fn parse_luts(bytes: &[u8]) -> Result<VgsDecodeLuts, WebvgError> {
        let mut p = 0usize;
        let read_u8 = |p: &mut usize| -> Result<u8, WebvgError> {
            let b = *bytes.get(*p).ok_or(WebvgError::PageTruncated {
                reason: "truncated VGS codebook",
            })?;
            *p += 1;
            Ok(b)
        };

        let mut r4_luts: [Option<Vec<u32>>; 19] = std::array::from_fn(|_| None);
        for &k in &VGS1_R4_CHUNKS {
            let tag = read_u8(&mut p)?;
            if tag == 0 {
                continue;
            }
            let n_sym = if tag == 1 {
                usize::from(read_u8(&mut p)?) + 1
            } else {
                usize::from(tag)
            };
            let mut lut = vec![0u32; RANS4_M];
            let mut acc = 0usize;
            for _ in 0..n_sym {
                let s = u32::from(read_u8(&mut p)?);
                let b0 = u32::from(read_u8(&mut p)?);
                let f = if (b0 & 0x80) != 0 {
                    let b1 = u32::from(read_u8(&mut p)?);
                    (b0 & 0x7f) | (b1 << 7)
                } else {
                    b0
                } as usize;
                if f == 0 || acc + f > RANS4_M {
                    return Err(WebvgError::PageSymbol {
                        reason: "corrupt rANS4 codebook frequency sum",
                    });
                }
                let base = s | ((f as u32) << 8);
                for (j, slot) in lut[acc..acc + f].iter_mut().enumerate() {
                    *slot = base | ((j as u32) << 20);
                }
                acc += f;
            }
            if acc != RANS4_M {
                return Err(WebvgError::PageSymbol {
                    reason: "rANS4 codebook frequency total != 2048",
                });
            }
            r4_luts[k] = Some(lut);
        }

        let mut r1_lut = vec![0u32; RANS1_ALPHA * RANS1_M];
        for ctx in 0..RANS1_ALPHA {
            let mask = read_u8(&mut p)?;
            if (mask & !0x3f) != 0 {
                return Err(WebvgError::PageSymbol {
                    reason: "rANS1 context mask sets bits past 0..=5",
                });
            }
            let c_base = ctx << RANS1_BITS;
            let mut acc = 0usize;
            for s in 0..RANS1_ALPHA {
                if (mask & (1 << s)) != 0 {
                    let f = usize::from(read_u8(&mut p)?) + 1;
                    if acc + f > RANS1_M {
                        return Err(WebvgError::PageSymbol {
                            reason: "corrupt rANS1 codebook frequency sum",
                        });
                    }
                    let entry_base = (s as u32) | ((f as u32) << 4);
                    for (j, slot) in r1_lut[c_base + acc..c_base + acc + f].iter_mut().enumerate() {
                        *slot = entry_base | ((j as u32) << 16);
                    }
                    acc += f;
                }
            }
            if acc != RANS1_M {
                return Err(WebvgError::PageSymbol {
                    reason: "rANS1 codebook frequency total != 256",
                });
            }
        }

        if p != bytes.len() {
            return Err(WebvgError::PageSymbol {
                reason: "trailing bytes in VGS codebook",
            });
        }

        Ok(VgsDecodeLuts { r4_luts, r1_lut })
    }
}

/// Precomputed L1 decode lookup tables for one VGS codebook (`VgsCodebook` in `vgs-codec.ts`).
#[derive(Clone, Debug)]
pub struct VgsDecodeLuts {
    /// 2048-entry decode tables for the 18 rANS4 chunks (`None` for empty streams and chunk `1`).
    pub r4_luts: [Option<Vec<u32>>; 19],
    /// `6 * 256` Order-1 rANS decode table for Edgebreaker chunk `1`.
    pub r1_lut: Vec<u32>,
}

pub(crate) fn write_uvarint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(((v & 0x7f) | 0x80) as u8);
        v >>= 7;
    }
    out.push((v & 0x7f) as u8);
}

pub(crate) fn read_uvarint(bytes: &[u8], pos: &mut usize) -> Result<u32, WebvgError> {
    let mut v = 0u32;
    let mut shift = 0u32;
    loop {
        if shift >= 35 {
            return Err(WebvgError::PageSymbol {
                reason: "uvarint exceeds 32 bits",
            });
        }
        let b = *bytes.get(*pos).ok_or(WebvgError::PageTruncated {
            reason: "truncated uvarint",
        })?;
        *pos += 1;
        if shift == 28 && (b & 0xf0) != 0 {
            return Err(WebvgError::PageSymbol {
                reason: "uvarint overflows u32",
            });
        }
        v |= u32::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

/// Encodes all 20 VMZ8 chunks into one VGS1 page record (`encodeVgs1Page`).
///
/// # Errors
///
/// Returns [`WebvgError::PageSymbol`] if any symbol has zero frequency in `cb`.
pub fn encode_vgs_page_streams(chunks: &[Vec<u8>; 20], cb: &VgsCodebook) -> Result<Vec<u8>, WebvgError> {
    let shift_lim4 = (RANS4_L >> RANS4_BITS) << 8;
    let shift_lim1 = (RANS1_L >> RANS1_BITS) << 8;

    let mut r4_cum: [Option<[u16; 256]>; 19] = [None; 19];
    for &k in &VGS1_R4_CHUNKS {
        if let Some(freqs) = cb.r4_freqs[k] {
            let mut cum = [0u16; 256];
            let mut acc = 0u16;
            for (c_slot, &f) in cum.iter_mut().zip(freqs.iter()) {
                *c_slot = acc;
                acc += f;
            }
            r4_cum[k] = Some(cum);
        }
    }

    let mut r1_cum = [[0u16; RANS1_ALPHA]; RANS1_ALPHA];
    for (cum_row, freq_row) in r1_cum.iter_mut().zip(cb.r1_freqs.iter()) {
        let mut acc = 0u16;
        for (c_slot, &f) in cum_row.iter_mut().zip(freq_row.iter()) {
            *c_slot = acc;
            acc += f;
        }
    }

    // 1. Interleaved 4-way rANS4 over VGS1_R4_CHUNKS in reverse order.
    let r4_total_syms: usize = VGS1_R4_CHUNKS.iter().map(|&k| chunks[k].len()).sum();
    let mut r4_states: Option<[u32; 4]> = None;
    let mut r4_rev_bytes: Vec<u8> = Vec::new();

    if r4_total_syms > 0 {
        r4_rev_bytes.reserve(r4_total_syms + 64);
        let mut states = [RANS4_L; 4];
        let mut g_idx = r4_total_syms - 1;
        for &k in VGS1_R4_CHUNKS.iter().rev() {
            let ch = &chunks[k];
            if ch.is_empty() {
                continue;
            }
            let freqs = cb.r4_freqs[k].ok_or(WebvgError::PageSymbol {
                reason: "missing rANS4 table for non-empty stream",
            })?;
            let cum = r4_cum[k].ok_or(WebvgError::PageSymbol {
                reason: "missing rANS4 cumulative table",
            })?;
            for &sym_u8 in ch.iter().rev() {
                let sym = usize::from(sym_u8);
                let f = u32::from(freqs[sym]);
                if f == 0 {
                    return Err(WebvgError::PageSymbol {
                        reason: "zero frequency symbol in rANS4 encoder",
                    });
                }
                let c = u32::from(cum[sym]);
                let lim = shift_lim4 * f;
                let lane = g_idx & 3;
                let mut x = states[lane];
                while x >= lim {
                    r4_rev_bytes.push((x & 0xff) as u8);
                    x >>= 8;
                }
                let q = x / f;
                let r = x - q * f;
                states[lane] = (q << RANS4_BITS) + r + c;
                g_idx = g_idx.wrapping_sub(1);
            }
        }
        r4_rev_bytes.reverse();
        r4_states = Some(states);
    }

    // 2. Order-1 rANS1 over chunk 1 (Edgebreaker codes 0..=5) in reverse order.
    let eb = &chunks[1];
    let mut r1_state: Option<u32> = None;
    let mut r1_rev_bytes: Vec<u8> = Vec::new();
    if !eb.is_empty() {
        r1_rev_bytes.reserve(eb.len() + 32);
        let mut x = RANS1_L;
        for i in (0..eb.len()).rev() {
            let ctx = if i == 0 { 0 } else { usize::from(eb[i - 1]) };
            let sym = usize::from(eb[i]);
            if ctx >= RANS1_ALPHA || sym >= RANS1_ALPHA {
                return Err(WebvgError::PageSymbol {
                    reason: "Edgebreaker symbol outside 0..=5 during rANS1 encode",
                });
            }
            let f = u32::from(cb.r1_freqs[ctx][sym]);
            if f == 0 {
                return Err(WebvgError::PageSymbol {
                    reason: "zero frequency symbol in rANS1 encoder",
                });
            }
            let c = u32::from(r1_cum[ctx][sym]);
            let lim = shift_lim1 * f;
            while x >= lim {
                r1_rev_bytes.push((x & 0xff) as u8);
                x >>= 8;
            }
            let q = x / f;
            let r = x - q * f;
            x = (q << RANS1_BITS) + r + c;
        }
        r1_rev_bytes.reverse();
        r1_state = Some(x);
    }

    let mut out = Vec::with_capacity(64 + r4_rev_bytes.len() + r1_rev_bytes.len() + chunks[19].len());
    out.push(0); // cbIdx = 0 (single per-page codebook)
    for ch in chunks {
        write_uvarint(&mut out, ch.len() as u32);
    }
    write_uvarint(&mut out, r4_rev_bytes.len() as u32);
    write_uvarint(&mut out, r1_rev_bytes.len() as u32);

    if let Some(states) = r4_states {
        for s in states {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out.extend_from_slice(&r4_rev_bytes);
    }
    if let Some(state) = r1_state {
        out.extend_from_slice(&state.to_le_bytes());
        out.extend_from_slice(&r1_rev_bytes);
    }
    out.extend_from_slice(&chunks[19]);
    Ok(out)
}

/// Decodes one VGS1 page record using `luts` into its 20 VMZ8 chunks (`decodeVgs1PageStreams`).
///
/// # Errors
///
/// [`WebvgError::PageTruncated`] on truncated input, or [`WebvgError::PageSymbol`] on corrupt
/// states, unknown codebook index, invalid symbol, or unconsumed trailing bytes.
pub fn decode_vgs_page_streams(src: &[u8], luts: &VgsDecodeLuts) -> Result<[Vec<u8>; 20], WebvgError> {
    let mut p = 0usize;
    let cb_idx = *src.get(p).ok_or(WebvgError::PageTruncated {
        reason: "empty VGS page record",
    })?;
    p += 1;
    if cb_idx != 0 {
        return Err(WebvgError::PageSymbol {
            reason: "unexpected VGS codebook index",
        });
    }

    let mut raw_lens = [0usize; 20];
    let mut r4_total_syms = 0usize;
    for (k, len_slot) in raw_lens.iter_mut().enumerate() {
        let len = read_uvarint(src, &mut p)? as usize;
        if len > MAX_VMZ8_STREAM_BYTES {
            return Err(WebvgError::PageSymbol {
                reason: "VGS stream length exceeds limit",
            });
        }
        *len_slot = len;
        if k != 1 && k != 19 {
            r4_total_syms = r4_total_syms
                .checked_add(len)
                .filter(|&n| n <= MAX_VMZ8_STREAM_BYTES)
                .ok_or(WebvgError::PageSymbol {
                    reason: "VGS total rANS4 symbols exceed limit",
                })?;
        }
    }
    let r4_pay_len = read_uvarint(src, &mut p)? as usize;
    let r1_pay_len = read_uvarint(src, &mut p)? as usize;

    let mut chunks: [Vec<u8>; 20] = std::array::from_fn(|_| Vec::new());

    if r4_total_syms > 0 {
        let state_slice = src.get(p..p + 16).ok_or(WebvgError::PageTruncated {
            reason: "truncated rANS4 initial states",
        })?;
        let mut states = [
            u32::from_le_bytes([state_slice[0], state_slice[1], state_slice[2], state_slice[3]]),
            u32::from_le_bytes([state_slice[4], state_slice[5], state_slice[6], state_slice[7]]),
            u32::from_le_bytes([state_slice[8], state_slice[9], state_slice[10], state_slice[11]]),
            u32::from_le_bytes([state_slice[12], state_slice[13], state_slice[14], state_slice[15]]),
        ];
        p += 16;
        let r4_end = p.checked_add(r4_pay_len).ok_or(WebvgError::PageTruncated {
            reason: "rANS4 payload length overflow",
        })?;
        if r4_end > src.len() {
            return Err(WebvgError::PageTruncated {
                reason: "truncated rANS4 payload",
            });
        }
        for &st in &states {
            if st < RANS4_L {
                return Err(WebvgError::PageSymbol {
                    reason: "rANS4 initial state below L",
                });
            }
        }
        let mut g_idx = 0usize;
        for &k in &VGS1_R4_CHUNKS {
            let len = raw_lens[k];
            if len == 0 {
                continue;
            }
            let lut = luts.r4_luts[k].as_ref().ok_or(WebvgError::PageSymbol {
                reason: "missing rANS4 LUT for non-empty stream",
            })?;
            let mut out = vec![0u8; len];
            for slot in &mut out {
                let lane = g_idx & 3;
                let mut x = states[lane];
                let e = lut[(x & RANS4_MASK) as usize];
                *slot = (e & 0xff) as u8;
                let freq = (e >> 8) & 0xfff;
                let rem = e >> 20;
                x = freq.wrapping_mul(x >> RANS4_BITS).wrapping_add(rem);
                if x < RANS4_L {
                    if p >= r4_end {
                        return Err(WebvgError::PageTruncated {
                            reason: "rANS4 payload exhausted early",
                        });
                    }
                    x = (x << 8) | u32::from(src[p]);
                    p += 1;
                    if x < RANS4_L {
                        if p >= r4_end {
                            return Err(WebvgError::PageTruncated {
                                reason: "rANS4 payload exhausted on second renorm byte",
                            });
                        }
                        x = (x << 8) | u32::from(src[p]);
                        p += 1;
                    }
                }
                states[lane] = x;
                g_idx += 1;
            }
            chunks[k] = out;
        }
        if p != r4_end || states != [RANS4_L; 4] {
            return Err(WebvgError::PageSymbol {
                reason: "rANS4 final state or byte consumption mismatch",
            });
        }
    } else if r4_pay_len != 0 {
        return Err(WebvgError::PageSymbol {
            reason: "non-zero rANS4 payload with zero symbols",
        });
    }

    let eb_len = raw_lens[1];
    if eb_len > 0 {
        let state_slice = src.get(p..p + 4).ok_or(WebvgError::PageTruncated {
            reason: "truncated rANS1 initial state",
        })?;
        let mut x = u32::from_le_bytes([state_slice[0], state_slice[1], state_slice[2], state_slice[3]]);
        p += 4;
        let r1_end = p.checked_add(r1_pay_len).ok_or(WebvgError::PageTruncated {
            reason: "rANS1 payload length overflow",
        })?;
        if r1_end > src.len() {
            return Err(WebvgError::PageTruncated {
                reason: "truncated rANS1 payload",
            });
        }
        if x < RANS1_L {
            return Err(WebvgError::PageSymbol {
                reason: "rANS1 initial state below L",
            });
        }
        let mut out = vec![0u8; eb_len];
        let mut ctx = 0usize;
        for slot in &mut out {
            let e = luts.r1_lut[(ctx << RANS1_BITS) | ((x & 0xff) as usize)];
            let sym = (e & 0xf) as u8;
            if usize::from(sym) >= RANS1_ALPHA {
                return Err(WebvgError::PageSymbol {
                    reason: "rANS1 decoded Edgebreaker symbol outside 0..=5",
                });
            }
            *slot = sym;
            ctx = usize::from(sym);
            let freq = (e >> 4) & 0x1ff;
            let rem = e >> 16;
            x = freq.wrapping_mul(x >> RANS1_BITS).wrapping_add(rem);
            if x < RANS1_L {
                if p >= r1_end {
                    return Err(WebvgError::PageTruncated {
                        reason: "rANS1 payload exhausted early",
                    });
                }
                x = (x << 8) | u32::from(src[p]);
                p += 1;
                if x < RANS1_L {
                    if p >= r1_end {
                        return Err(WebvgError::PageTruncated {
                            reason: "rANS1 payload exhausted on second renorm byte",
                        });
                    }
                    x = (x << 8) | u32::from(src[p]);
                    p += 1;
                }
            }
        }
        if p != r1_end || x != RANS1_L {
            return Err(WebvgError::PageSymbol {
                reason: "rANS1 final state or byte consumption mismatch",
            });
        }
        chunks[1] = out;
    } else if r1_pay_len != 0 {
        return Err(WebvgError::PageSymbol {
            reason: "non-zero rANS1 payload with zero Edgebreaker symbols",
        });
    }

    let rb_len = raw_lens[19];
    let rb_end = p.checked_add(rb_len).ok_or(WebvgError::PageTruncated {
        reason: "raw-bits length overflow",
    })?;
    let rb_slice = src.get(p..rb_end).ok_or(WebvgError::PageTruncated {
        reason: "truncated VGS raw-bits tail",
    })?;
    if rb_end != src.len() {
        return Err(WebvgError::PageSymbol {
            reason: "trailing unconsumed bytes after VGS raw-bits",
        });
    }
    chunks[19] = rb_slice.to_vec();

    Ok(chunks)
}

/// Compresses one arbitrary byte buffer using the same 4-way interleaved 11-bit rANS4 coder
/// (`RANS4_BITS = 11`, `M = 2048`, `L = 2^20`).
pub(crate) fn rans4_encode_single(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut counts = [0u32; 256];
    for &b in data {
        counts[usize::from(b)] += 1;
    }
    let norm = normalize_freqs(&counts, RANS4_M);
    let mut cum = [0u16; 256];
    let mut acc = 0u16;
    for (c_slot, &f) in cum.iter_mut().zip(norm.iter()) {
        *c_slot = acc;
        acc += f;
    }

    let shift_lim4 = (RANS4_L >> RANS4_BITS) << 8;
    let mut states = [RANS4_L; 4];
    let mut rev = Vec::with_capacity(data.len() + 32);
    for (idx, &sym_u8) in data.iter().enumerate().rev() {
        let sym = usize::from(sym_u8);
        let f = u32::from(norm[sym]);
        let c = u32::from(cum[sym]);
        let lim = shift_lim4 * f;
        let lane = idx & 3;
        let mut x = states[lane];
        while x >= lim {
            rev.push((x & 0xff) as u8);
            x >>= 8;
        }
        let q = x / f;
        let r = x - q * f;
        states[lane] = (q << RANS4_BITS) + r + c;
    }
    rev.reverse();

    let n_sym = norm.iter().filter(|&&f| f > 0).count();
    let mut out = Vec::with_capacity(32 + n_sym * 3 + rev.len());
    write_uvarint(&mut out, data.len() as u32);
    out.push((n_sym - 1) as u8);
    for (s, &f) in norm.iter().enumerate() {
        if f > 0 {
            out.push(s as u8);
            if f < 128 {
                out.push(f as u8);
            } else {
                out.push(((f & 0x7f) | 0x80) as u8);
                out.push((f >> 7) as u8);
            }
        }
    }
    for s in states {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out.extend_from_slice(&rev);
    out
}

/// Decodes one byte buffer encoded by [`rans4_encode_single`].
pub(crate) fn rans4_decode_single(src: &[u8]) -> Result<Vec<u8>, WebvgError> {
    if src.is_empty() {
        return Ok(Vec::new());
    }
    let mut p = 0usize;
    let out_len = read_uvarint(src, &mut p)? as usize;
    if out_len == 0 || out_len > MAX_VMZ8_STREAM_BYTES {
        return Err(WebvgError::PageSymbol {
            reason: "rANS4 single-stream length invalid",
        });
    }
    let read_u8 = |p: &mut usize| -> Result<u8, WebvgError> {
        let b = *src.get(*p).ok_or(WebvgError::PageTruncated {
            reason: "truncated rANS4 single-stream table",
        })?;
        *p += 1;
        Ok(b)
    };
    let n_sym = usize::from(read_u8(&mut p)?) + 1;
    let mut lut = vec![0u32; RANS4_M];
    let mut acc = 0usize;
    for _ in 0..n_sym {
        let s = u32::from(read_u8(&mut p)?);
        let b0 = u32::from(read_u8(&mut p)?);
        let f = if (b0 & 0x80) != 0 {
            let b1 = u32::from(read_u8(&mut p)?);
            (b0 & 0x7f) | (b1 << 7)
        } else {
            b0
        } as usize;
        if f == 0 || acc + f > RANS4_M {
            return Err(WebvgError::PageSymbol {
                reason: "corrupt rANS4 single-stream frequency table",
            });
        }
        let base = s | ((f as u32) << 8);
        for (j, slot) in lut[acc..acc + f].iter_mut().enumerate() {
            *slot = base | ((j as u32) << 20);
        }
        acc += f;
    }
    if acc != RANS4_M {
        return Err(WebvgError::PageSymbol {
            reason: "rANS4 single-stream frequency sum != 2048",
        });
    }
    let state_slice = src.get(p..p + 16).ok_or(WebvgError::PageTruncated {
        reason: "truncated rANS4 single-stream states",
    })?;
    let mut states = [
        u32::from_le_bytes([state_slice[0], state_slice[1], state_slice[2], state_slice[3]]),
        u32::from_le_bytes([state_slice[4], state_slice[5], state_slice[6], state_slice[7]]),
        u32::from_le_bytes([state_slice[8], state_slice[9], state_slice[10], state_slice[11]]),
        u32::from_le_bytes([state_slice[12], state_slice[13], state_slice[14], state_slice[15]]),
    ];
    p += 16;
    for &st in &states {
        if st < RANS4_L {
            return Err(WebvgError::PageSymbol {
                reason: "rANS4 single-stream state below L",
            });
        }
    }
    let mut out = vec![0u8; out_len];
    for (idx, slot) in out.iter_mut().enumerate() {
        let lane = idx & 3;
        let mut x = states[lane];
        let e = lut[(x & RANS4_MASK) as usize];
        *slot = (e & 0xff) as u8;
        let freq = (e >> 8) & 0xfff;
        let rem = e >> 20;
        x = freq.wrapping_mul(x >> RANS4_BITS).wrapping_add(rem);
        if x < RANS4_L {
            if p >= src.len() {
                return Err(WebvgError::PageTruncated {
                    reason: "rANS4 single-stream exhausted",
                });
            }
            x = (x << 8) | u32::from(src[p]);
            p += 1;
            if x < RANS4_L {
                if p >= src.len() {
                    return Err(WebvgError::PageTruncated {
                        reason: "rANS4 single-stream exhausted on second renorm byte",
                    });
                }
                x = (x << 8) | u32::from(src[p]);
                p += 1;
            }
        }
        states[lane] = x;
    }
    if p != src.len() || states != [RANS4_L; 4] {
        return Err(WebvgError::PageSymbol {
            reason: "rANS4 single-stream final state mismatch",
        });
    }
    Ok(out)
}
