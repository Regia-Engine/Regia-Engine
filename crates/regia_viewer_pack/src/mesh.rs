// SPDX-License-Identifier: MPL-2.0
//! The cooked mesh file `mesh.rvm` (Regia viewer mesh, format version 2; v1 also read): every mesh
//! of a product package in one compact little-endian blob.
//!
//! - positions: three `u16` per vertex, quantized to the mesh's bounds (error at most half a step,
//!   1/131070 of the extent; 0.08 um for a 10 mm part);
//! - normals: two `i16` per vertex, octahedral encoding (Cigolle et al. 2014), error under 0.05 deg
//!   (largest near the fold of the lower hemisphere);
//! - texture coordinates (optional): two `u16` per vertex, quantized to their own bounds;
//! - indices: `u16` when the mesh has at most 65536 vertices, else `u32`;
//! - sparse morph targets (optional, v2, flag bit `4`): up to [`MAX_MORPH_TARGETS`] named targets
//!   per mesh, each storing sparse vertex indices and per-axis `f32x3` delta scales with quantized
//!   `i16x3` position deltas (`scale[axis] * q / 32767`).
//!
//! ```text
//! "RVM1"  u32 format_version (2; v1 also read)  u32 mesh_count  u32 reserved(0)
//! per mesh:
//!   u16 name_len  name  u16 slot_len  slot  (pad to 4)
//!   u32 flags (1 = uvs, 2 = u32 indices, 4 = morph targets [v2])  u32 vertex_count  u32 index_count
//!   f32x3 bounds_min  f32x3 bounds_max  [f32x2 uv_min  f32x2 uv_max]
//!   u16x3 positions  (pad to 4)  i16x2 normals  [u16x2 uvs]  indices  (pad to 4)
//!   [if flags & 4 (v2):
//!     u32 morph_count (1..=64)
//!     per morph target:
//!       u16 target_name_len  target_name  (pad to 4)
//!       u32 entry_count  f32x3 scale (per-axis delta scale, finite, >= 0)
//!       entry_count x u16 (u32 with flag 2) vertex indices  (pad to 4)
//!       entry_count x i16x3 position deltas: scale[axis] * q / 32767  (pad to 4)]
//! ```
//!
//! The decoder checks every count against the bytes that are left before it allocates, so a
//! damaged or hostile file is refused, never trusted (`pack_bad_mesh`).

use glam::{Vec2, Vec3};

use crate::PackError;

/// File magic.
pub const MAGIC: &[u8; 4] = b"RVM1";
/// The mesh format version this build writes (reads v1 and v2; v2 adds sparse morph targets).
pub const MESH_FORMAT_VERSION: u32 = 2;
/// Most meshes in one file.
pub const MAX_MESHES: usize = 4096;
/// Most vertices in one mesh.
pub const MAX_VERTICES: usize = 1 << 22;
/// Most indices in one mesh.
pub const MAX_INDICES: usize = 3 << 22;
/// Most morph targets on one mesh.
pub const MAX_MORPH_TARGETS: usize = 64;

const FLAG_UV: u32 = 1;
const FLAG_IDX32: u32 = 2;
const FLAG_MORPHS: u32 = 4;

/// One named sparse morph target on a mesh: per-vertex position deltas in mm, blended on the CPU
/// at pick time (spec 42 § 5.3, § 8.4).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MorphTarget {
    /// Target name (matches the kit param's `target` or the glTF morph target name).
    pub name: String,
    /// Sparse vertex indices (`< mesh.positions.len()`), unique.
    pub vertices: Vec<u32>,
    /// Position deltas in mm, one per entry in `vertices`.
    pub position_deltas: Vec<[f32; 3]>,
}

/// One mesh with full-precision attributes: what the cook writes and the decoder returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeshData {
    /// Key the runtime looks the mesh up by (`part:<part_ref>`, `cut:<cut_id>`, ...).
    pub name: String,
    /// The recipe material zone it is drawn with (`body`, `gem:s1`, ...).
    pub material_slot: String,
    /// Positions in mm.
    pub positions: Vec<[f32; 3]>,
    /// Unit normals, one per position.
    pub normals: Vec<[f32; 3]>,
    /// Optional texture coordinates, one per position.
    pub uvs: Option<Vec<[f32; 2]>>,
    /// Triangle list.
    pub indices: Vec<u32>,
    /// Optional sparse morph targets (empty when the mesh has none).
    pub morph_targets: Vec<MorphTarget>,
}

impl MeshData {
    /// Triangle count.
    pub fn triangles(&self) -> usize {
        self.indices.len() / 3
    }

    /// Axis-aligned bounds `(min, max)`; zero for an empty mesh.
    pub fn bounds(&self) -> (Vec3, Vec3) {
        if self.positions.is_empty() {
            return (Vec3::ZERO, Vec3::ZERO);
        }
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = Vec3::splat(f32::NEG_INFINITY);
        for p in &self.positions {
            let p = Vec3::from(*p);
            lo = lo.min(p);
            hi = hi.max(p);
        }
        (lo, hi)
    }

    /// Check the mesh is well formed: matching attribute counts, finite values, indices in range,
    /// a whole number of triangles, within the caps.
    pub fn validate(&self) -> Result<(), PackError> {
        let bad = |m: String| PackError::new("pack_bad_mesh", format!("mesh {}: {m}", self.name));
        let n = self.positions.len();
        if n > MAX_VERTICES || self.indices.len() > MAX_INDICES {
            return Err(bad(format!(
                "{n} vertices / {} indices over the cap",
                self.indices.len()
            )));
        }
        if self.normals.len() != n || self.uvs.as_ref().is_some_and(|u| u.len() != n) {
            return Err(bad("attribute counts differ".into()));
        }
        if !self.indices.len().is_multiple_of(3) {
            return Err(bad("index count is not a multiple of 3".into()));
        }
        if self.indices.iter().any(|&i| i as usize >= n) {
            return Err(bad("index out of range".into()));
        }
        let finite = |a: &[f32]| a.iter().all(|x| x.is_finite());
        if !self.positions.iter().all(|p| finite(p))
            || !self.normals.iter().all(|p| finite(p))
            || !self.uvs.iter().flatten().all(|p| finite(p))
        {
            return Err(bad("non-finite attribute".into()));
        }
        // The file quantizes to the bounds: their span must be finite too, or every coordinate comes
        // back as infinity or NaN (two finite corners near +-f32::MAX overflow their difference).
        let (lo, hi) = self.bounds();
        let uv_span_finite = self.uvs.as_ref().is_none_or(|uvs| {
            let (a, b) = uvs.iter().fold(
                (Vec2::splat(f32::INFINITY), Vec2::splat(f32::NEG_INFINITY)),
                |(a, b), uv| (a.min(Vec2::from(*uv)), b.max(Vec2::from(*uv))),
            );
            uvs.is_empty() || (b - a).is_finite()
        });
        if !(hi - lo).is_finite() || !uv_span_finite {
            return Err(bad("bounds span is not finite".into()));
        }
        if self.name.len() > u16::MAX as usize || self.material_slot.len() > u16::MAX as usize {
            return Err(bad("name too long".into()));
        }
        if self.morph_targets.len() > MAX_MORPH_TARGETS {
            return Err(bad(format!(
                "{} morph targets over the cap of {MAX_MORPH_TARGETS}",
                self.morph_targets.len()
            )));
        }
        for mt in &self.morph_targets {
            if mt.name.is_empty() || mt.name.len() > u16::MAX as usize {
                return Err(bad("morph target name is empty or too long".into()));
            }
            if mt.vertices.len() != mt.position_deltas.len() {
                return Err(bad(format!(
                    "morph target {}: vertex and delta counts differ",
                    mt.name
                )));
            }
            if mt.vertices.len() > n {
                return Err(bad(format!(
                    "morph target {}: more sparse deltas than vertices",
                    mt.name
                )));
            }
            let mut seen_v = std::collections::HashSet::with_capacity(mt.vertices.len());
            for (&vid, delta) in mt.vertices.iter().zip(&mt.position_deltas) {
                if vid as usize >= n {
                    return Err(bad(format!(
                        "morph target {}: vertex index {vid} >= {n}",
                        mt.name
                    )));
                }
                if !seen_v.insert(vid) {
                    return Err(bad(format!(
                        "morph target {}: duplicate vertex index {vid}",
                        mt.name
                    )));
                }
                if !finite(delta) {
                    return Err(bad(format!(
                        "morph target {}: non-finite position delta",
                        mt.name
                    )));
                }
            }
        }
        Ok(())
    }

    /// Blend named morph targets on the CPU at pick time (spec 42 § 5.3) and recompute vertex
    /// normals for the deformed mesh. Returns a clone unchanged when no matching target has a
    /// non-zero finite weight.
    #[must_use]
    pub fn apply_morphs(&self, weights: &[(&str, f32)]) -> MeshData {
        let active: Vec<(&MorphTarget, f32)> = weights
            .iter()
            .filter_map(|&(name, w)| {
                if !w.is_finite() || w == 0.0 {
                    return None;
                }
                self.morph_targets.iter().find(|t| t.name == name).map(|t| (t, w))
            })
            .collect();
        if active.is_empty() {
            return self.clone();
        }
        let mut out = self.clone();
        for (target, weight) in active {
            for (&vid, &delta) in target.vertices.iter().zip(&target.position_deltas) {
                if let Some(p) = out.positions.get_mut(vid as usize) {
                    p[0] += delta[0] * weight;
                    p[1] += delta[1] * weight;
                    p[2] += delta[2] * weight;
                }
            }
        }
        // Recompute area-weighted vertex normals from the deformed triangles so lighting matches
        // the morphed surface (flat meshes with unshared vertices keep crisp facet normals, smooth
        // meshes with shared vertices get smooth normals).
        let mut accum = vec![Vec3::ZERO; out.positions.len()];
        let (tris, _) = out.indices.as_chunks::<3>();
        for &[i0, i1, i2] in tris {
            let (a, b, c) = (
                Vec3::from(out.positions[i0 as usize]),
                Vec3::from(out.positions[i1 as usize]),
                Vec3::from(out.positions[i2 as usize]),
            );
            let n = (b - a).cross(c - a);
            if n.is_finite() {
                accum[i0 as usize] += n;
                accum[i1 as usize] += n;
                accum[i2 as usize] += n;
            }
        }
        for (dst, acc) in out.normals.iter_mut().zip(accum) {
            if let Some(unit) = acc.try_normalize() {
                *dst = unit.to_array();
            }
        }
        out
    }
}

/// Octahedral encoding of a unit vector into two snorm16 values (Cigolle et al. 2014, § 3.1).
pub fn oct_encode(n: Vec3) -> [i16; 2] {
    let n = n.normalize_or(Vec3::Z);
    let l1 = n.x.abs() + n.y.abs() + n.z.abs();
    let mut p = Vec2::new(n.x, n.y) / l1;
    if n.z < 0.0 {
        let s = Vec2::new(p.x.signum_or_one(), p.y.signum_or_one());
        p = (Vec2::ONE - Vec2::new(p.y.abs(), p.x.abs())) * s;
    }
    let q = |x: f32| (x.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    [q(p.x), q(p.y)]
}

/// Decode `oct_encode`.
pub fn oct_decode(e: [i16; 2]) -> Vec3 {
    let p = Vec2::new(e[0] as f32 / 32767.0, e[1] as f32 / 32767.0).clamp(Vec2::splat(-1.0), Vec2::ONE);
    let mut v = Vec3::new(p.x, p.y, 1.0 - p.x.abs() - p.y.abs());
    if v.z < 0.0 {
        let s = Vec2::new(v.x.signum_or_one(), v.y.signum_or_one());
        let xy = (Vec2::ONE - Vec2::new(v.y.abs(), v.x.abs())) * s;
        v.x = xy.x;
        v.y = xy.y;
    }
    v.normalize()
}

trait SignumOrOne {
    fn signum_or_one(self) -> f32;
}

impl SignumOrOne for f32 {
    fn signum_or_one(self) -> f32 {
        if self >= 0.0 { 1.0 } else { -1.0 }
    }
}

fn quant(x: f32, lo: f32, hi: f32) -> u16 {
    if hi <= lo {
        return 0;
    }
    (((x - lo) / (hi - lo)).clamp(0.0, 1.0) * 65535.0).round() as u16
}

fn dequant(q: u16, lo: f32, hi: f32) -> f32 {
    lo + (hi - lo) * (q as f32 / 65535.0)
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Encode meshes into one `mesh.rvm` blob. Every mesh is validated first.
pub fn encode(meshes: &[MeshData]) -> Result<Vec<u8>, PackError> {
    if meshes.len() > MAX_MESHES {
        return Err(PackError::new(
            "pack_bad_mesh",
            format!("{} meshes over the cap", meshes.len()),
        ));
    }
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&MESH_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(meshes.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for m in meshes {
        m.validate()?;
        for s in [&m.name, &m.material_slot] {
            out.extend_from_slice(&(s.len() as u16).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        pad4(&mut out);
        let n = m.positions.len();
        let idx32 = n > 65536;
        let has_morphs = !m.morph_targets.is_empty();
        let flags = if m.uvs.is_some() { FLAG_UV } else { 0 }
            | if idx32 { FLAG_IDX32 } else { 0 }
            | if has_morphs { FLAG_MORPHS } else { 0 };
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(n as u32).to_le_bytes());
        out.extend_from_slice(&(m.indices.len() as u32).to_le_bytes());
        let (lo, hi) = m.bounds();
        for v in lo.to_array().into_iter().chain(hi.to_array()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let uv_bounds = m.uvs.as_ref().map(|uvs| {
            let mut a = Vec2::splat(f32::INFINITY);
            let mut b = Vec2::splat(f32::NEG_INFINITY);
            for uv in uvs {
                a = a.min(Vec2::from(*uv));
                b = b.max(Vec2::from(*uv));
            }
            if uvs.is_empty() {
                (Vec2::ZERO, Vec2::ZERO)
            } else {
                (a, b)
            }
        });
        if let Some((a, b)) = uv_bounds {
            for v in [a.x, a.y, b.x, b.y] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for p in &m.positions {
            for ((&x, a), b) in p.iter().zip(lo.to_array()).zip(hi.to_array()) {
                out.extend_from_slice(&quant(x, a, b).to_le_bytes());
            }
        }
        pad4(&mut out);
        for nrm in &m.normals {
            for c in oct_encode(Vec3::from(*nrm)) {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
        if let (Some(uvs), Some((a, b))) = (&m.uvs, uv_bounds) {
            for uv in uvs {
                out.extend_from_slice(&quant(uv[0], a.x, b.x).to_le_bytes());
                out.extend_from_slice(&quant(uv[1], a.y, b.y).to_le_bytes());
            }
        }
        for &i in &m.indices {
            if idx32 {
                out.extend_from_slice(&i.to_le_bytes());
            } else {
                out.extend_from_slice(&(i as u16).to_le_bytes());
            }
        }
        pad4(&mut out);
        if has_morphs {
            out.extend_from_slice(&(m.morph_targets.len() as u32).to_le_bytes());
            for mt in &m.morph_targets {
                out.extend_from_slice(&(mt.name.len() as u16).to_le_bytes());
                out.extend_from_slice(mt.name.as_bytes());
                pad4(&mut out);
                out.extend_from_slice(&(mt.vertices.len() as u32).to_le_bytes());
                let mut scale = [0.0f32; 3];
                for d in &mt.position_deltas {
                    for axis in 0..3 {
                        scale[axis] = scale[axis].max(d[axis].abs());
                    }
                }
                for s in scale {
                    out.extend_from_slice(&s.to_le_bytes());
                }
                for &v in &mt.vertices {
                    if idx32 {
                        out.extend_from_slice(&v.to_le_bytes());
                    } else {
                        out.extend_from_slice(&(v as u16).to_le_bytes());
                    }
                }
                pad4(&mut out);
                for d in &mt.position_deltas {
                    for axis in 0..3 {
                        let q = if scale[axis] > 0.0 {
                            ((d[axis] / scale[axis]).clamp(-1.0, 1.0) * 32767.0).round() as i16
                        } else {
                            0i16
                        };
                        out.extend_from_slice(&q.to_le_bytes());
                    }
                }
                pad4(&mut out);
            }
        }
    }
    Ok(out)
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], PackError> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&e| e <= self.b.len())
            .ok_or_else(|| {
                PackError::new(
                    "pack_bad_mesh",
                    format!("truncated at byte {} (wanted {n} more)", self.at),
                )
            })?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, PackError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, PackError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn f32(&mut self) -> Result<f32, PackError> {
        let v = f32::from_bits(self.u32()?);
        if v.is_finite() {
            Ok(v)
        } else {
            Err(PackError::new("pack_bad_mesh", "non-finite bound"))
        }
    }
    fn string(&mut self) -> Result<String, PackError> {
        let n = self.u16()? as usize;
        let s = self.take(n)?;
        String::from_utf8(s.to_vec()).map_err(|_| PackError::new("pack_bad_mesh", "name is not utf-8"))
    }
    fn pad4(&mut self) -> Result<(), PackError> {
        let n = (4 - self.at % 4) % 4;
        self.take(n).map(|_| ())
    }
    fn left(&self) -> usize {
        self.b.len() - self.at
    }
}

/// Bytes from `at` through this mesh's closing pad: bounds, positions, normals, optional UVs,
/// indices, and the 4-byte pads the encoder writes. `None` on overflow.
fn mesh_payload_bytes(at: usize, n: usize, index_count: usize, has_uv: bool, idx32: bool) -> Option<usize> {
    let mut rel = 24usize;
    if has_uv {
        rel = rel.checked_add(16)?;
    }
    rel = rel.checked_add(n.checked_mul(6)?)?;
    let mut end = at.checked_add(rel)?.checked_next_multiple_of(4)?;
    rel = end.checked_sub(at)?;
    rel = rel.checked_add(n.checked_mul(4)?)?;
    if has_uv {
        rel = rel.checked_add(n.checked_mul(4)?)?;
    }
    let index_bytes = if idx32 { 4 } else { 2 };
    rel = rel.checked_add(index_count.checked_mul(index_bytes)?)?;
    end = at.checked_add(rel)?.checked_next_multiple_of(4)?;
    end.checked_sub(at)
}

/// Migrate a v1 `mesh.rvm` blob to v2 (bumps the header version word; v1 mesh records have
/// `FLAG_MORPHS == 0` and are byte-compatible with v2).
pub fn migrate_v1_to_v2(bytes: &[u8]) -> Result<Vec<u8>, PackError> {
    if bytes.len() < 16 || &bytes[..4] != MAGIC {
        return Err(PackError::new("pack_bad_mesh", "not a Regia viewer mesh (magic)"));
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 1 {
        return Err(PackError::new(
            "pack_version",
            format!("expected mesh format_version 1 to migrate, got {version}"),
        ));
    }
    // Verify the v1 payload decodes cleanly before bumping the header.
    let _ = decode(bytes)?;
    let mut out = bytes.to_vec();
    out[4..8].copy_from_slice(&MESH_FORMAT_VERSION.to_le_bytes());
    Ok(out)
}

/// Decode a `mesh.rvm` blob (reads v1 and v2).
pub fn decode(bytes: &[u8]) -> Result<Vec<MeshData>, PackError> {
    let mut r = Reader { b: bytes, at: 0 };
    if r.take(4)? != MAGIC {
        return Err(PackError::new("pack_bad_mesh", "not a Regia viewer mesh (magic)"));
    }
    let version = r.u32()?;
    if version == 0 || version > MESH_FORMAT_VERSION {
        return Err(PackError::new(
            "pack_version",
            format!("mesh format_version {version}; this build reads 1..={MESH_FORMAT_VERSION}"),
        ));
    }
    let allowed_flags = if version >= 2 {
        FLAG_UV | FLAG_IDX32 | FLAG_MORPHS
    } else {
        FLAG_UV | FLAG_IDX32
    };
    let count = r.u32()? as usize;
    let _reserved = r.u32()?;
    if count > MAX_MESHES {
        return Err(PackError::new(
            "pack_bad_mesh",
            format!("{count} meshes over the cap"),
        ));
    }
    let mut meshes = Vec::with_capacity(count.min(r.left() / 40 + 1));
    for _ in 0..count {
        let name = r.string()?;
        let material_slot = r.string()?;
        r.pad4()?;
        let flags = r.u32()?;
        if flags & !allowed_flags != 0 {
            return Err(PackError::new(
                "pack_bad_mesh",
                format!("mesh {name}: unknown flags {flags:#x}"),
            ));
        }
        let n = r.u32()? as usize;
        let ic = r.u32()? as usize;
        if n > MAX_VERTICES || ic > MAX_INDICES || !ic.is_multiple_of(3) {
            return Err(PackError::new(
                "pack_bad_mesh",
                format!("mesh {name}: {n} vertices / {ic} indices"),
            ));
        }
        let has_uv = flags & FLAG_UV != 0;
        let idx32 = flags & FLAG_IDX32 != 0;
        let has_morphs = flags & FLAG_MORPHS != 0;
        // Everything this mesh still needs must be in the file before anything is allocated.
        let Some(need) = mesh_payload_bytes(r.at, n, ic, has_uv, idx32) else {
            return Err(PackError::new(
                "pack_bad_mesh",
                format!("mesh {name}: counts exceed the file"),
            ));
        };
        if need > r.left() {
            return Err(PackError::new(
                "pack_bad_mesh",
                format!("mesh {name}: counts exceed the file"),
            ));
        }
        let mut lo = [0f32; 3];
        let mut hi = [0f32; 3];
        for v in lo.iter_mut().chain(hi.iter_mut()) {
            *v = r.f32()?;
        }
        let uvb = if has_uv {
            Some([r.f32()?, r.f32()?, r.f32()?, r.f32()?])
        } else {
            None
        };
        let mut positions = Vec::with_capacity(n);
        for _ in 0..n {
            let mut p = [0f32; 3];
            for ((slot, a), b) in p.iter_mut().zip(lo).zip(hi) {
                *slot = dequant(r.u16()?, a, b);
            }
            positions.push(p);
        }
        r.pad4()?;
        let mut normals = Vec::with_capacity(n);
        for _ in 0..n {
            let e = [r.u16()? as i16, r.u16()? as i16];
            normals.push(oct_decode(e).to_array());
        }
        let uvs = match uvb {
            Some([ax, ay, bx, by]) => {
                let mut uvs = Vec::with_capacity(n);
                for _ in 0..n {
                    uvs.push([dequant(r.u16()?, ax, bx), dequant(r.u16()?, ay, by)]);
                }
                Some(uvs)
            }
            None => None,
        };
        let mut indices = Vec::with_capacity(ic);
        for _ in 0..ic {
            let i = if idx32 { r.u32()? } else { r.u16()? as u32 };
            if i as usize >= n {
                return Err(PackError::new(
                    "pack_bad_mesh",
                    format!("mesh {name}: index {i} >= {n}"),
                ));
            }
            indices.push(i);
        }
        r.pad4()?;
        let mut morph_targets = Vec::new();
        if has_morphs {
            let morph_count = r.u32()? as usize;
            if morph_count == 0 || morph_count > MAX_MORPH_TARGETS {
                return Err(PackError::new(
                    "pack_bad_mesh",
                    format!("mesh {name}: {morph_count} morph targets out of range 1..={MAX_MORPH_TARGETS}"),
                ));
            }
            morph_targets.reserve(morph_count.min(r.left() / 20 + 1));
            let vid_bytes = if idx32 { 4usize } else { 2usize };
            for _ in 0..morph_count {
                let mt_name = r.string()?;
                r.pad4()?;
                let sparse_count = r.u32()? as usize;
                if sparse_count > n {
                    return Err(PackError::new(
                        "pack_bad_mesh",
                        format!("mesh {name} morph {mt_name}: sparse count {sparse_count} > {n}"),
                    ));
                }
                let scale = [r.f32()?, r.f32()?, r.f32()?];
                if scale.iter().any(|&s| s < 0.0) {
                    return Err(PackError::new(
                        "pack_bad_mesh",
                        format!("mesh {name} morph {mt_name}: negative delta scale"),
                    ));
                }
                let Some(vid_need) = sparse_count
                    .checked_mul(vid_bytes)
                    .and_then(|b| r.at.checked_add(b))
                    .and_then(|end| end.checked_next_multiple_of(4))
                    .and_then(|end| end.checked_sub(r.at))
                else {
                    return Err(PackError::new(
                        "pack_bad_mesh",
                        format!("mesh {name} morph {mt_name}: vertex ids exceed file"),
                    ));
                };
                let Some(delta_need) = sparse_count
                    .checked_mul(6)
                    .and_then(|b| b.checked_next_multiple_of(4))
                else {
                    return Err(PackError::new(
                        "pack_bad_mesh",
                        format!("mesh {name} morph {mt_name}: deltas exceed file"),
                    ));
                };
                if vid_need.saturating_add(delta_need) > r.left() {
                    return Err(PackError::new(
                        "pack_bad_mesh",
                        format!("mesh {name} morph {mt_name}: truncated morph data"),
                    ));
                }
                let mut vertices = Vec::with_capacity(sparse_count);
                for _ in 0..sparse_count {
                    let v = if idx32 { r.u32()? } else { r.u16()? as u32 };
                    if v as usize >= n {
                        return Err(PackError::new(
                            "pack_bad_mesh",
                            format!("mesh {name} morph {mt_name}: vertex index {v} >= {n}"),
                        ));
                    }
                    vertices.push(v);
                }
                r.pad4()?;
                let mut position_deltas = Vec::with_capacity(sparse_count);
                for _ in 0..sparse_count {
                    let mut d = [0.0f32; 3];
                    for (axis, slot) in d.iter_mut().enumerate() {
                        let q = r.u16()? as i16;
                        *slot = (q as f32 / 32767.0) * scale[axis];
                    }
                    position_deltas.push(d);
                }
                r.pad4()?;
                morph_targets.push(MorphTarget {
                    name: mt_name,
                    vertices,
                    position_deltas,
                });
            }
        }
        let mesh = MeshData {
            name,
            material_slot,
            positions,
            normals,
            uvs,
            indices,
            morph_targets,
        };
        // Finite bounds can still dequantize to infinity or NaN (a span past f32::MAX): what comes
        // out must pass the same check the encoder applies, or a hostile file feeds NaN downstream.
        mesh.validate()?;
        meshes.push(mesh);
    }
    if r.left() != 0 {
        return Err(PackError::new(
            "pack_bad_mesh",
            format!("{} trailing bytes", r.left()),
        ));
    }
    Ok(meshes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tri() -> MeshData {
        MeshData {
            name: "part:x".into(),
            material_slot: "body".into(),
            positions: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 5.0, -2.0]],
            normals: vec![[0.0, 0.0, 1.0], [0.0, -1.0, 0.0], [0.577, -0.577, -0.577]],
            uvs: Some(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]),
            indices: vec![0, 1, 2],
            morph_targets: Vec::new(),
        }
    }

    #[test]
    fn round_trip_within_quantization_error() {
        let m = tri();
        let back = decode(&encode(std::slice::from_ref(&m)).expect("ok")).expect("ok");
        assert_eq!(back.len(), 1);
        let b = &back[0];
        assert_eq!((b.name.as_str(), b.material_slot.as_str()), ("part:x", "body"));
        assert_eq!(b.indices, m.indices);
        for (p, q) in m.positions.iter().zip(&b.positions) {
            for (x, y) in p.iter().zip(q) {
                assert!((x - y).abs() <= 10.0 / 65535.0, "{p:?} {q:?}");
            }
        }
        for (n, q) in m.normals.iter().zip(&b.normals) {
            let angle = Vec3::from(*n)
                .normalize()
                .angle_between(Vec3::from(*q))
                .to_degrees();
            assert!(angle < 0.05, "{angle}");
        }
    }

    #[test]
    fn octahedral_covers_the_sphere() {
        let mut worst: f32 = 0.0;
        for i in 0..2000 {
            let z = -1.0 + 2.0 * (i as f32 + 0.5) / 2000.0;
            let phi = i as f32 * 2.399_963;
            let r = (1.0 - z * z).sqrt();
            let n = Vec3::new(r * phi.cos(), r * phi.sin(), z);
            worst = worst.max(n.angle_between(oct_decode(oct_encode(n))).to_degrees());
        }
        for n in [Vec3::X, Vec3::NEG_X, Vec3::Y, Vec3::NEG_Y, Vec3::Z, Vec3::NEG_Z] {
            worst = worst.max(n.angle_between(oct_decode(oct_encode(n))).to_degrees());
        }
        assert!(worst < 0.05, "{worst}");
    }

    #[test]
    fn large_meshes_use_32_bit_indices() {
        let n = 70_000;
        let m = MeshData {
            name: "big".into(),
            material_slot: "body".into(),
            positions: (0..n).map(|i| [i as f32, 0.0, 0.0]).collect(),
            normals: vec![[0.0, 0.0, 1.0]; n],
            uvs: None,
            indices: vec![0, 1, 69_999],
            morph_targets: Vec::new(),
        };
        let back = decode(&encode(std::slice::from_ref(&m)).expect("ok")).expect("ok");
        assert_eq!(back[0].indices, vec![0, 1, 69_999]);
    }

    #[test]
    fn every_truncation_and_bit_flip_is_refused_or_valid() {
        let bytes = encode(&[
            tri(),
            MeshData {
                name: "b".into(),
                uvs: None,
                ..tri()
            },
        ])
        .expect("ok");
        for cut in 0..bytes.len() {
            assert!(decode(&bytes[..cut]).is_err(), "truncated at {cut} decoded");
        }
        for i in 0..bytes.len() {
            for bit in 0..8 {
                let mut b = bytes.clone();
                b[i] ^= 1 << bit;
                if let Ok(meshes) = decode(&b) {
                    for m in meshes {
                        m.validate().expect("ok");
                    }
                }
            }
        }
    }

    /// Finite bounds whose span overflows f32 dequantize to NaN.
    /// The decoder refuses such a file instead of handing NaN positions to the renderer.
    #[test]
    fn corr_overflowing_bounds_are_refused_by_the_decoder() {
        let mut bytes = encode(&[tri()]).expect("ok");
        // tri()'s bounds: min (0, 0, -2), max (10, 5, 0), stored as six f32 in a row.
        let pattern: Vec<u8> = [0.0f32, 0.0, -2.0, 10.0, 5.0, 0.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let at = bytes
            .windows(pattern.len())
            .position(|w| w == pattern.as_slice())
            .expect("bounds in the file");
        bytes[at..at + 4].copy_from_slice(&(-3.0e38f32).to_le_bytes());
        bytes[at + 12..at + 16].copy_from_slice(&3.0e38f32.to_le_bytes());
        let err = decode(&bytes).expect_err("a span past f32::MAX is refused");
        assert_eq!(err.code, "pack_bad_mesh", "{err}");
    }

    /// The encoder refuses a mesh it cannot quantize, instead of
    /// writing a file that decodes to NaN.
    #[test]
    fn corr_overflowing_extent_is_not_encoded() {
        let mut m = tri();
        m.positions[0][0] = -3.0e38;
        m.positions[1][0] = 3.0e38;
        assert_eq!(encode(&[m]).expect_err("refused").code, "pack_bad_mesh");
        let mut m = tri();
        m.uvs = Some(vec![[-3.0e38, 0.0], [3.0e38, 0.0], [0.0, 1.0]]);
        assert_eq!(encode(&[m]).expect_err("refused").code, "pack_bad_mesh");
    }

    #[test]
    fn invalid_meshes_are_not_encoded() {
        let mut m = tri();
        m.indices = vec![0, 1, 3];
        assert_eq!(encode(&[m]).expect_err("refused").code, "pack_bad_mesh");
        let mut m = tri();
        m.positions[0][0] = f32::NAN;
        assert_eq!(encode(&[m]).expect_err("refused").code, "pack_bad_mesh");
    }

    /// Spec 42 § 5.3, § 8.4: sparse morph targets round-trip through `.rvm` v2 within i16 delta
    /// quantization and blend on the CPU at pick time.
    #[test]
    fn morph_targets_round_trip_and_blend_on_cpu() {
        let mut m = tri();
        m.morph_targets.push(MorphTarget {
            name: "tall_prongs".into(),
            vertices: vec![1, 2],
            position_deltas: vec![[0.0, 2.5, 1.0], [-1.0, 0.0, 3.0]],
        });
        let bytes = encode(std::slice::from_ref(&m)).expect("encode v2 with morphs");
        let back = decode(&bytes).expect("decode v2 with morphs");
        assert_eq!(back.len(), 1);
        let decoded = &back[0];
        assert_eq!(decoded.morph_targets.len(), 1);
        let mt = &decoded.morph_targets[0];
        assert_eq!(mt.name, "tall_prongs");
        assert_eq!(mt.vertices, vec![1, 2]);
        for (want, got) in m.morph_targets[0].position_deltas.iter().zip(&mt.position_deltas) {
            for (a, b) in want.iter().zip(got) {
                assert!((a - b).abs() < 1e-3, "delta {want:?} vs {got:?}");
            }
        }
        // CPU morph blending at weight 0.5 moves only the sparse vertices.
        let blended = decoded.apply_morphs(&[("tall_prongs", 0.5)]);
        assert_eq!(blended.positions[0], decoded.positions[0]);
        assert!((blended.positions[1][1] - (decoded.positions[1][1] + 1.25)).abs() < 1e-3);
        assert!((blended.positions[2][2] - (decoded.positions[2][2] + 1.5)).abs() < 1e-3);
        // Zero weight is a no-op.
        assert_eq!(decoded.apply_morphs(&[("tall_prongs", 0.0)]), *decoded);
    }

    /// A v1 `mesh.rvm` (without morph targets) decodes cleanly and migrates to v2.
    #[test]
    fn v1_mesh_decodes_and_migrates_to_v2() {
        let mut v1 = encode(&[tri()]).expect("encode");
        v1[4..8].copy_from_slice(&1u32.to_le_bytes());
        let decoded = decode(&v1).expect("v1 decodes");
        assert_eq!(decoded.len(), 1);
        assert!(decoded[0].morph_targets.is_empty());
        let v2 = migrate_v1_to_v2(&v1).expect("migrates v1 -> v2");
        assert_eq!(u32::from_le_bytes([v2[4], v2[5], v2[6], v2[7]]), 2);
        assert_eq!(decode(&v2).expect("v2 decodes"), decoded);
    }

    /// Pins the exact `mesh.rvm` v2 byte layout (including `u32 morph_count` and per-axis `f32x3`
    /// delta scales) and verifies `docs/formats/viewer-package.md` documents the same fields.
    #[test]
    fn mesh_rvm_v2_morph_byte_layout_matches_format_doc() {
        let mut m = tri();
        m.morph_targets.push(MorphTarget {
            name: "tall_prongs".into(),
            vertices: vec![1, 2],
            position_deltas: vec![[0.5, 2.5, 1.0], [-1.0, 0.0, 3.0]],
        });
        let bytes = encode(std::slice::from_ref(&m)).expect("encode v2");

        let mut at = 0usize;
        let take = |at: &mut usize, n: usize| -> &[u8] {
            let slice = &bytes[*at..*at + n];
            *at += n;
            slice
        };
        let take_u16 = |at: &mut usize| u16::from_le_bytes(take(at, 2).try_into().expect("u16"));
        let take_i16 = |at: &mut usize| i16::from_le_bytes(take(at, 2).try_into().expect("i16"));
        let take_u32 = |at: &mut usize| u32::from_le_bytes(take(at, 4).try_into().expect("u32"));
        let take_f32 = |at: &mut usize| f32::from_le_bytes(take(at, 4).try_into().expect("f32"));
        let pad4 = |at: &mut usize| {
            while !(*at).is_multiple_of(4) {
                assert_eq!(bytes[*at], 0, "non-zero pad byte at {}", *at);
                *at += 1;
            }
        };

        // File header: "RVM1", u32 format_version (2), u32 mesh_count (1), u32 reserved (0).
        assert_eq!(take(&mut at, 4), b"RVM1");
        assert_eq!(take_u32(&mut at), 2);
        assert_eq!(take_u32(&mut at), 1);
        assert_eq!(take_u32(&mut at), 0);

        // Mesh header: u16 name_len + name, u16 slot_len + slot, pad4.
        let name_len = usize::from(take_u16(&mut at));
        assert_eq!(take(&mut at, name_len), b"part:x");
        let slot_len = usize::from(take_u16(&mut at));
        assert_eq!(take(&mut at, slot_len), b"body");
        pad4(&mut at);

        // u32 flags (FLAG_UV | FLAG_MORPHS = 5), u32 vertex_count (3), u32 index_count (3).
        assert_eq!(take_u32(&mut at), FLAG_UV | FLAG_MORPHS);
        assert_eq!(take_u32(&mut at), 3);
        assert_eq!(take_u32(&mut at), 3);

        // Bounds: f32x3 bounds_min, f32x3 bounds_max, f32x2 uv_min, f32x2 uv_max.
        assert_eq!(
            [
                take_f32(&mut at),
                take_f32(&mut at),
                take_f32(&mut at),
                take_f32(&mut at),
                take_f32(&mut at),
                take_f32(&mut at),
            ],
            [0.0, 0.0, -2.0, 10.0, 5.0, 0.0]
        );
        assert_eq!(
            [
                take_f32(&mut at),
                take_f32(&mut at),
                take_f32(&mut at),
                take_f32(&mut at),
            ],
            [0.0, 0.0, 1.0, 1.0]
        );

        // Positions (3 * u16x3, pad4), normals (3 * i16x2), uvs (3 * u16x2), indices (3 * u16, pad4).
        let _ = take(&mut at, 3 * 6);
        pad4(&mut at);
        let _ = take(&mut at, 3 * 4);
        let _ = take(&mut at, 3 * 4);
        assert_eq!(
            [take_u16(&mut at), take_u16(&mut at), take_u16(&mut at)],
            [0, 1, 2]
        );
        pad4(&mut at);

        // Morph block (v2, flags & 4):
        //   u32 morph_count (1..=64)
        //   per target:
        //     u16 target_name_len, target_name (UTF-8), pad4
        //     u32 entry_count
        //     f32x3 scale (per-axis delta scale)
        //     entry_count x u16 (or u32 with flag 2) vertex indices, pad4
        //     entry_count x i16x3 position deltas: scale[axis] * q / 32767, pad4
        assert_eq!(take_u32(&mut at), 1, "morph_count is u32");
        let target_name_len = usize::from(take_u16(&mut at));
        assert_eq!(take(&mut at, target_name_len), b"tall_prongs");
        pad4(&mut at);
        assert_eq!(take_u32(&mut at), 2, "entry_count is u32");
        let scale = [take_f32(&mut at), take_f32(&mut at), take_f32(&mut at)];
        assert_eq!(scale, [1.0f32, 2.5f32, 3.0f32], "per-axis f32x3 delta scale");
        assert_eq!([take_u16(&mut at), take_u16(&mut at)], [1, 2]);
        pad4(&mut at);
        let expected_deltas = [[0.5f32, 2.5, 1.0], [-1.0, 0.0, 3.0]];
        for want in expected_deltas {
            for (axis, want_axis) in want.into_iter().enumerate() {
                let q = take_i16(&mut at);
                let got = scale[axis] * (q as f32 / 32767.0);
                let tol = scale[axis] / 65534.0 + 1e-6;
                assert!(
                    (got - want_axis).abs() <= tol,
                    "axis {axis}: got {got} want {want_axis} (tol {tol})"
                );
            }
        }
        pad4(&mut at);
        assert_eq!(at, bytes.len(), "no trailing bytes past morph block");

        // Verify the idx32 morph path writes u32 vertex indices after f32x3 scale.
        let n = 65_537usize;
        let big = MeshData {
            name: "big".into(),
            material_slot: "body".into(),
            positions: (0..n).map(|i| [i as f32, 0.0, 0.0]).collect(),
            normals: vec![[0.0, 0.0, 1.0]; n],
            uvs: None,
            indices: vec![0, 1, 65_536],
            morph_targets: vec![MorphTarget {
                name: "tip".into(),
                vertices: vec![65_536],
                position_deltas: vec![[0.25, 0.5, 0.75]],
            }],
        };
        let big_bytes = encode(&[big]).expect("encode idx32 with morph");
        // Tail layout of the 1-target, 1-entry idx32 morph block:
        // u32 morph_count(4) + u16 len(2) + "tip"(3) + pad(3) + u32 entry_count(4)
        // + f32x3 scale(12) + u32 vid(4) + i16x3 delta(6) + pad(2) = 40 bytes.
        let morph_tail = &big_bytes[big_bytes.len() - 40..];
        assert_eq!(u32::from_le_bytes(morph_tail[0..4].try_into().expect("mc")), 1);
        assert_eq!(u16::from_le_bytes(morph_tail[4..6].try_into().expect("nl")), 3);
        assert_eq!(&morph_tail[6..9], b"tip");
        assert_eq!(&morph_tail[9..12], &[0, 0, 0]);
        assert_eq!(u32::from_le_bytes(morph_tail[12..16].try_into().expect("ec")), 1);
        let big_scale = [
            f32::from_le_bytes(morph_tail[16..20].try_into().expect("sx")),
            f32::from_le_bytes(morph_tail[20..24].try_into().expect("sy")),
            f32::from_le_bytes(morph_tail[24..28].try_into().expect("sz")),
        ];
        assert_eq!(big_scale, [0.25f32, 0.5, 0.75]);
        assert_eq!(
            u32::from_le_bytes(morph_tail[28..32].try_into().expect("vid")),
            65_536
        );

        // Pin `docs/formats/viewer-package.md` to the exact encoded field layout.
        const FORMAT_DOC: &str = include_str!("../../../docs/formats/viewer-package.md");
        assert!(
            FORMAT_DOC.contains("u32 morph_count"),
            "viewer-package.md must document `u32 morph_count`"
        );
        assert!(
            !FORMAT_DOC.contains("u16 morph_count"),
            "viewer-package.md must not document stale `u16 morph_count`"
        );
        assert!(
            FORMAT_DOC.contains("f32x3 scale"),
            "viewer-package.md must document per-axis `f32x3 scale`"
        );
        assert!(
            !FORMAT_DOC.contains("f32 delta_scale"),
            "viewer-package.md must not document single `f32 delta_scale`"
        );
        assert!(
            FORMAT_DOC.contains("scale[axis] * q / 32767"),
            "viewer-package.md must document per-axis `scale[axis] * q / 32767` dequantization"
        );
    }
}
