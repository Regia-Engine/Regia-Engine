// SPDX-License-Identifier: MPL-2.0
//! Canopy crowns: a far proxy of a scattered forest that keeps one low-triangle hull per tree
//! (ADR-16649, spec 78 § 11.6, `book/agents/hlod-scatter-voxels.md`).
//!
//! A voxel proxy samples a stand of trees on one grid, so its silhouette is off by up to a voxel
//! wherever a crown does not fill one. [`CanopyCrowns`] stores the trees instead: a few *kinds*
//! (one simplified hull per source mesh, `regia_asset_pipeline`'s crown cook) and one
//! [`CrownInstance`] of 24 bytes per tree. The file stays below the voxel file it replaces because
//! the triangles are stored once per kind and expanded at load ([`CanopyCrowns::mesh`]) into one
//! ordinary mesh, so drawing, culling, fog and shadows are those of any other mesh.
//!
//! The reader trusts nothing: counts are bounded before anything is allocated, indices and kinds
//! are range-checked, every float is finite, and the expanded size is capped
//! ([`MAX_CROWN_VERTICES`]), so a corrupt file is a typed error.

use regia_core::glam::{Quat, Vec3};
use thiserror::Error;

use crate::LabVertex;
use crate::runtime::CpuMesh;
use crate::visbuffer::{oct_decode, oct_encode};

/// Cooked format version ([`CanopyCrowns::to_bytes`]).
pub const CANOPY_CROWNS_FORMAT_VERSION: u32 = 1;
/// Type path of a cooked canopy crowns file.
pub const CANOPY_CROWNS_TYPE_PATH: &str = "regia_render::CanopyCrowns";
/// Most vertices, and most indices divided by six, a file may expand to.
pub const MAX_CROWN_VERTICES: u64 = 1 << 22;
/// Most kinds a file may hold.
pub const MAX_CROWN_KINDS: usize = 4096;

const MAGIC: [u8; 4] = *b"RCRN";
/// Magic, version, origin, extent, tint scale and the two counts.
const HEADER_BYTES: usize = 4 + 4 + 12 + 12 + 4 + 4 + 4;
/// Largest magnitude of a stored length, meters, and of a scale or tint. It keeps every expanded
/// position finite.
const MAX_MAGNITUDE: f32 = 1.0e9;
const UNIT_STEPS: f32 = 65535.0;
const ROTATION_STEPS: f32 = 32767.0;
const TINT_STEPS: f32 = 1023.0;

/// One vertex of a kind, in the source mesh's own space (28 bytes in the blob).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CrownVertex {
    /// Position, meters at scale 1.
    pub position: [f32; 3],
    /// Octahedral unit normal (two unorm16).
    pub normal: u32,
    /// Linear base color.
    pub color: [f32; 3],
}

impl CrownVertex {
    /// A vertex from a normal of any length (a zero one encodes +Y).
    #[must_use]
    pub fn new(position: [f32; 3], normal: [f32; 3], color: [f32; 3]) -> Self {
        Self {
            position,
            normal: oct_encode(normal),
            color,
        }
    }
}

/// The triangles every instance of one source mesh draws.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CrownKind {
    /// Vertices, at most 65536.
    pub vertices: Vec<CrownVertex>,
    /// Triangle list, counterclockwise from outside.
    pub indices: Vec<u16>,
}

/// One placed tree, before quantization ([`CanopyCrowns::quantize`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrownPlacement {
    /// Index into [`CanopyCrowns::kinds`].
    pub kind: u16,
    /// Position of the mesh's origin in proxy space, meters.
    pub position: [f32; 3],
    /// Rotation, `xyzw`.
    pub rotation: [f32; 4],
    /// Uniform scale.
    pub scale: f32,
    /// Linear color factor.
    pub tint: [f32; 3],
}

/// One placed tree (24 bytes in the blob).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CrownInstance {
    /// Position in the file's box, unorm16 per axis.
    pub position: [u16; 3],
    /// Index into [`CanopyCrowns::kinds`].
    pub kind: u16,
    /// Rotation quaternion `xyzw`, snorm16. Never zero.
    pub rotation: [i16; 4],
    /// Uniform scale, above 0.
    pub scale: f32,
    /// Linear color factor as a share of [`CanopyCrowns::tint_max`]: red in bits 0-9, green in
    /// 10-19, blue in 20-29, the rest zero.
    pub tint: u32,
}

/// A forest far proxy: simplified trees by kind, and where each one stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CanopyCrowns {
    /// Low corner of the box the instance positions are quantized in, meters.
    pub origin: [f32; 3],
    /// Size of that box per axis, meters.
    pub extent: [f32; 3],
    /// The tint a full 10-bit channel stands for.
    pub tint_max: f32,
    /// Triangles per source mesh.
    pub kinds: Vec<CrownKind>,
    /// Every tree.
    pub instances: Vec<CrownInstance>,
}

/// A cooked canopy crowns file is malformed.
#[derive(Debug, Error, PartialEq)]
#[non_exhaustive]
pub enum CanopyCrownsFormatError {
    /// The blob does not start with `RCRN`.
    #[error("not a canopy crowns blob (bad magic)")]
    BadMagic,
    /// The blob was cooked by another format version.
    #[error("canopy crowns format version {found}, expected {CANOPY_CROWNS_FORMAT_VERSION}")]
    Version {
        /// Version in the blob.
        found: u32,
    },
    /// The blob ends before its declared arrays.
    #[error("canopy crowns blob truncated")]
    Truncated,
    /// The cooked file's wrapper is unreadable.
    #[error("cooked canopy crowns file: {0}")]
    Cooked(String),
    /// The cooked file holds another asset type.
    #[error("cooked file is not canopy crowns")]
    WrongType,
    /// A count, index or number is out of range.
    #[error("canopy crowns: {0}")]
    Invalid(&'static str),
}

/// Takes the next `count` values of `T` off `bytes`, checking the length before allocating.
fn take<T: bytemuck::Pod>(bytes: &mut &[u8], count: usize) -> Result<Vec<T>, CanopyCrownsFormatError> {
    let size = count
        .checked_mul(std::mem::size_of::<T>())
        .ok_or(CanopyCrownsFormatError::Truncated)?;
    let (head, rest) = bytes
        .split_at_checked(size)
        .ok_or(CanopyCrownsFormatError::Truncated)?;
    *bytes = rest;
    Ok(head
        .chunks_exact(std::mem::size_of::<T>())
        .map(bytemuck::pod_read_unaligned)
        .collect())
}

fn take_one<T: bytemuck::Pod>(bytes: &mut &[u8]) -> Result<T, CanopyCrownsFormatError> {
    take(bytes, 1)?.pop().ok_or(CanopyCrownsFormatError::Truncated)
}

fn bounded(values: &[f32]) -> bool {
    values.iter().all(|v| v.is_finite() && v.abs() <= MAX_MAGNITUDE)
}

impl CanopyCrowns {
    /// Packs `placements` of `kinds`: positions to 1/65535 of their bounding box per axis (2 mm over
    /// 128 m), rotations to snorm16 and tints to 10 bits per channel of the largest one.
    ///
    /// # Errors
    ///
    /// [`CanopyCrownsFormatError::Invalid`] as [`Self::validate`], and for a placement whose
    /// numbers are not finite.
    pub fn quantize(
        kinds: Vec<CrownKind>,
        placements: &[CrownPlacement],
    ) -> Result<Self, CanopyCrownsFormatError> {
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        let mut tint_max = 0.0f32;
        for p in placements {
            if !(bounded(&p.position) && bounded(&p.rotation) && bounded(&p.tint)) {
                return Err(CanopyCrownsFormatError::Invalid("a placement is not finite"));
            }
            for axis in 0..3 {
                lo[axis] = lo[axis].min(p.position[axis]);
                hi[axis] = hi[axis].max(p.position[axis]);
                tint_max = tint_max.max(p.tint[axis]);
            }
        }
        if placements.is_empty() {
            (lo, hi) = ([0.0; 3], [0.0; 3]);
        }
        let extent: [f32; 3] = std::array::from_fn(|a| hi[a] - lo[a]);
        let share = |value: f32, whole: f32, steps: f32| {
            if whole > 0.0 {
                ((value / whole).clamp(0.0, 1.0) * steps).round()
            } else {
                0.0
            }
        };
        let instances = placements
            .iter()
            .map(|p| {
                let rotation = Quat::from_array(p.rotation).normalize();
                let tint = |a: usize| share(p.tint[a], tint_max, TINT_STEPS) as u32;
                CrownInstance {
                    position: std::array::from_fn(|a| {
                        share(p.position[a] - lo[a], extent[a], UNIT_STEPS) as u16
                    }),
                    kind: p.kind,
                    rotation: rotation.to_array().map(|v| (v * ROTATION_STEPS).round() as i16),
                    scale: p.scale,
                    tint: tint(0) | (tint(1) << 10) | (tint(2) << 20),
                }
            })
            .collect();
        let out = Self {
            origin: lo,
            extent,
            tint_max,
            kinds,
            instances,
        };
        out.validate()?;
        Ok(out)
    }

    /// Checks what [`Self::mesh`] relies on.
    ///
    /// # Errors
    ///
    /// [`CanopyCrownsFormatError::Invalid`] naming what is out of range.
    pub fn validate(&self) -> Result<(), CanopyCrownsFormatError> {
        let invalid = |what| Err(CanopyCrownsFormatError::Invalid(what));
        if !(bounded(&self.origin) && bounded(&self.extent) && self.extent.iter().all(|v| *v >= 0.0)) {
            return invalid("the position box is not a finite box");
        }
        if !(bounded(&[self.tint_max]) && self.tint_max >= 0.0) {
            return invalid("the tint scale is not a finite positive number");
        }
        if self.kinds.len() > MAX_CROWN_KINDS {
            return invalid("too many kinds");
        }
        for kind in &self.kinds {
            if kind.vertices.len() > usize::from(u16::MAX) + 1 {
                return invalid("a kind has more than 65536 vertices");
            }
            if !kind.indices.len().is_multiple_of(3) {
                return invalid("a kind's indices are not whole triangles");
            }
            if kind
                .indices
                .iter()
                .any(|i| usize::from(*i) >= kind.vertices.len())
            {
                return invalid("an index is past its kind's vertices");
            }
            if !kind
                .vertices
                .iter()
                .all(|v| bounded(&v.position) && bounded(&v.color))
            {
                return invalid("a vertex is not finite");
            }
        }
        for instance in &self.instances {
            if usize::from(instance.kind) >= self.kinds.len() {
                return invalid("an instance names a kind the file does not have");
            }
            if !(bounded(&[instance.scale]) && instance.scale > 0.0) {
                return invalid("an instance scale is not a positive number");
            }
            if instance.rotation == [0; 4] {
                return invalid("an instance rotation is zero");
            }
            if instance.tint >> 30 != 0 {
                return invalid("an instance tint sets reserved bits");
            }
        }
        let (vertices, triangles) = self.expanded();
        if vertices > MAX_CROWN_VERTICES || triangles > 2 * MAX_CROWN_VERTICES {
            return invalid("the crowns expand past the vertex limit");
        }
        Ok(())
    }

    /// Vertices and triangles [`Self::mesh`] writes. An instance of a missing kind counts nothing.
    #[must_use]
    pub fn expanded(&self) -> (u64, u64) {
        self.instances
            .iter()
            .filter_map(|i| self.kinds.get(usize::from(i.kind)))
            .fold((0, 0), |(v, t), kind| {
                (v + kind.vertices.len() as u64, t + kind.indices.len() as u64 / 3)
            })
    }

    /// Size of [`Self::to_bytes`].
    #[must_use]
    pub fn byte_size(&self) -> usize {
        let kinds: usize = self
            .kinds
            .iter()
            .map(|k| 8 + std::mem::size_of_val(&k.vertices[..]) + std::mem::size_of_val(&k.indices[..]))
            .sum();
        HEADER_BYTES + kinds + std::mem::size_of_val(&self.instances[..])
    }

    /// The versioned blob, little endian.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.byte_size());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&CANOPY_CROWNS_FORMAT_VERSION.to_le_bytes());
        for v in self.origin.iter().chain(&self.extent).chain([&self.tint_max]) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(self.kinds.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.instances.len() as u32).to_le_bytes());
        for kind in &self.kinds {
            out.extend_from_slice(&(kind.vertices.len() as u32).to_le_bytes());
            out.extend_from_slice(&(kind.indices.len() as u32).to_le_bytes());
            out.extend_from_slice(bytemuck::cast_slice(&kind.vertices));
            out.extend_from_slice(bytemuck::cast_slice(&kind.indices));
        }
        out.extend_from_slice(bytemuck::cast_slice(&self.instances));
        out
    }

    /// Parses and validates a cooked blob.
    ///
    /// # Errors
    ///
    /// Bad magic, another version, truncation, trailing bytes, or a value out of range.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CanopyCrownsFormatError> {
        let mut rest = bytes
            .strip_prefix(&MAGIC)
            .ok_or(CanopyCrownsFormatError::BadMagic)?;
        let version: u32 = take_one(&mut rest)?;
        if version != CANOPY_CROWNS_FORMAT_VERSION {
            return Err(CanopyCrownsFormatError::Version { found: version });
        }
        let origin = take_one(&mut rest)?;
        let extent = take_one(&mut rest)?;
        let tint_max = take_one(&mut rest)?;
        let kind_count = take_one::<u32>(&mut rest)? as usize;
        let instance_count = take_one::<u32>(&mut rest)? as usize;
        if kind_count > MAX_CROWN_KINDS {
            return Err(CanopyCrownsFormatError::Invalid("too many kinds"));
        }
        let mut kinds = Vec::with_capacity(kind_count);
        for _ in 0..kind_count {
            let vertices = take_one::<u32>(&mut rest)? as usize;
            let indices = take_one::<u32>(&mut rest)? as usize;
            kinds.push(CrownKind {
                vertices: take(&mut rest, vertices)?,
                indices: take(&mut rest, indices)?,
            });
        }
        let out = Self {
            origin,
            extent,
            tint_max,
            kinds,
            instances: take(&mut rest, instance_count)?,
        };
        if !rest.is_empty() {
            return Err(CanopyCrownsFormatError::Invalid("bytes past the declared arrays"));
        }
        out.validate()?;
        Ok(out)
    }

    /// Reads a cooked file: the cooked header with a [`CANOPY_CROWNS_TYPE_PATH`] type tag, then the
    /// blob.
    ///
    /// # Errors
    ///
    /// A bad wrapper, another asset type, or any [`Self::from_bytes`] error.
    pub fn from_cooked_file(bytes: &[u8]) -> Result<Self, CanopyCrownsFormatError> {
        let (header, payload) = regia_asset::decode_cooked_file(bytes)
            .map_err(|e| CanopyCrownsFormatError::Cooked(e.to_string()))?;
        if header.type_tag != regia_core::id::TypePathHash::of(CANOPY_CROWNS_TYPE_PATH) {
            return Err(CanopyCrownsFormatError::WrongType);
        }
        Self::from_bytes(payload)
    }

    /// Every tree as one mesh in proxy space, colored per vertex. `None` when nothing is drawn.
    #[must_use]
    pub fn mesh(&self) -> Option<CpuMesh> {
        let _span = tracing::info_span!("canopy_crowns_expand", instances = self.instances.len()).entered();
        let (vertex_count, triangle_count) = self.expanded();
        if triangle_count == 0 {
            return None;
        }
        let mut vertices = Vec::with_capacity(vertex_count as usize);
        let mut indices = Vec::with_capacity(triangle_count as usize * 3);
        for instance in &self.instances {
            let Some(kind) = self.kinds.get(usize::from(instance.kind)) else {
                continue;
            };
            let base = vertices.len() as u32;
            let at = Vec3::from_array(std::array::from_fn(|a| {
                self.origin[a] + self.extent[a] * (f32::from(instance.position[a]) / UNIT_STEPS)
            }));
            let rotation =
                Quat::from_array(instance.rotation.map(|v| f32::from(v) / ROTATION_STEPS)).normalize();
            let tint: [f32; 3] = std::array::from_fn(|a| {
                ((instance.tint >> (10 * a)) & 0x3ff) as f32 / TINT_STEPS * self.tint_max
            });
            vertices.extend(kind.vertices.iter().map(|v| {
                let normal = rotation * Vec3::from_array(oct_decode(v.normal));
                LabVertex {
                    position: (at + rotation * (Vec3::from_array(v.position) * instance.scale)).to_array(),
                    normal: normal.to_array(),
                    uv: [0.0; 2],
                    tangent: normal.any_orthonormal_vector().extend(1.0).to_array(),
                    color: [
                        v.color[0] * tint[0],
                        v.color[1] * tint[1],
                        v.color[2] * tint[2],
                        1.0,
                    ],
                    joints: [0; 4],
                    weights: [0.0; 4],
                }
            }));
            indices.extend(kind.indices.iter().map(|i| base + u32::from(*i)));
        }
        Some(CpuMesh { vertices, indices })
    }
}

/// A description of the layout for `cargo xtask check-formats` (the format has no serde shape, so
/// the description is what is fingerprinted, registered as `canopy-crowns`).
#[must_use]
pub fn canopy_crowns_schema_fingerprint() -> String {
    format!(
        "RCRN;v{CANOPY_CROWNS_FORMAT_VERSION};f32x3 origin;f32x3 extent;f32 tint_max;\
         u32 kind_count(<={MAX_CROWN_KINDS});u32 instance_count;\
         kind:[u32 vertex_count(<=65536);u32 index_count;\
         vertex:[f32x3 position;u32 normal(oct16:16);f32x3 color];u16 index];\
         instance:[unorm16x3 position;u16 kind;snorm16x4 rotation(xyzw);f32 scale;u32 tint(10:10:10)];\
         expanded vertices<={MAX_CROWN_VERTICES}"
    )
}

/// The `from` versions of the format's migration steps: none, version 1 is the first.
#[must_use]
pub fn canopy_crowns_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The payload version of a cooked canopy crowns file, `Ok(None)` when the file is another cooked
/// type or not a cooked file (for `regia upgrade-project`).
///
/// # Errors
///
/// A canopy crowns file whose payload is too short or has a bad magic.
pub fn cooked_canopy_crowns_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let Ok((header, payload)) = regia_asset::decode_cooked_file(bytes) else {
        return Ok(None);
    };
    if header.type_tag != regia_core::id::TypePathHash::of(CANOPY_CROWNS_TYPE_PATH) {
        return Ok(None);
    }
    payload
        .strip_prefix(&MAGIC)
        .and_then(|rest| rest.first_chunk::<4>())
        .map(|version| Some(u32::from_le_bytes(*version)))
        .ok_or_else(|| "cooked canopy crowns file has a bad magic".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One tetrahedron kind, two trees: one plain, one turned a quarter about Y at half size.
    fn crowns() -> CanopyCrowns {
        let corner = |p: [f32; 3]| CrownVertex::new(p, p, [0.5, 0.25, 1.0]);
        let kind = CrownKind {
            vertices: vec![
                corner([1.0, 1.0, 1.0]),
                corner([1.0, -1.0, -1.0]),
                corner([-1.0, 1.0, -1.0]),
                corner([-1.0, -1.0, 1.0]),
            ],
            indices: vec![0, 1, 2, 0, 3, 1, 0, 2, 3, 1, 3, 2],
        };
        let place = |position, rotation: Quat, scale, tint| CrownPlacement {
            kind: 0,
            position,
            rotation: rotation.to_array(),
            scale,
            tint,
        };
        CanopyCrowns::quantize(
            vec![kind],
            &[
                place([-64.0, 1.0, 3.0], Quat::IDENTITY, 1.0, [1.0; 3]),
                place(
                    [64.0, 5.0, 40.0],
                    Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
                    0.5,
                    [2.0, 1.0, 0.5],
                ),
            ],
        )
        .expect("crowns")
    }

    #[test]
    fn a_blob_round_trips_at_its_declared_size() {
        let crowns = crowns();
        let bytes = crowns.to_bytes();
        assert_eq!(bytes.len(), crowns.byte_size());
        assert_eq!(CanopyCrowns::from_bytes(&bytes).expect("read"), crowns);
        assert_eq!(std::mem::size_of::<CrownInstance>(), 24);
        assert_eq!(std::mem::size_of::<CrownVertex>(), 28);
    }

    #[test]
    fn every_tree_expands_to_its_kind_posed_and_tinted() {
        let mesh = crowns().mesh().expect("mesh");
        assert_eq!((mesh.vertices.len(), mesh.indices.len()), (8, 24));
        let near = |got: &[f32], want: &[f32], bound: f32| {
            assert!(
                got.iter().zip(want).all(|(g, w)| (g - w).abs() <= bound),
                "{got:?} is not {want:?}"
            );
        };
        near(&mesh.vertices[0].position, &[-63.0, 2.0, 4.0], 3e-3);
        // A quarter turn about Y takes +Z to +X and +X to -Z.
        near(&mesh.vertices[4].position, &[64.5, 5.5, 39.5], 3e-3);
        near(&mesh.vertices[4].color, &[1.0, 0.25, 0.5, 1.0], 2e-3);
        let third = 3f32.sqrt().recip();
        near(&mesh.vertices[4].normal, &[third, third, -third], 2e-3);
        assert!(mesh.indices[12..].iter().all(|i| (4..8).contains(i)));
        assert!(CanopyCrowns::default().mesh().is_none());
    }

    /// The runtime draws proxies single-sided: a kind's front faces look outward, as the engine's
    /// own box does.
    #[test]
    fn expanded_triangles_wind_as_the_engine_box_does() {
        let outward = |vertices: &[LabVertex], indices: &[u32]| {
            indices.as_chunks::<3>().0.iter().all(|t| {
                let [a, b, c] = t.map(|i| Vec3::from_array(vertices[i as usize].position));
                let normal = Vec3::from_array(vertices[t[0] as usize].normal);
                (b - a).cross(c - a).dot(normal) > 0.0
            })
        };
        let (vertices, indices) = crate::primitives::box_mesh([0.5; 3]);
        assert!(outward(&vertices, &indices), "counterclockwise is the front");
        let mesh = crowns().mesh().expect("mesh");
        assert!(outward(&mesh.vertices, &mesh.indices));
    }

    #[test]
    fn a_bad_blob_is_a_typed_error() {
        use CanopyCrownsFormatError as E;
        let good = crowns().to_bytes();
        assert_eq!(CanopyCrowns::from_bytes(b"FVOX"), Err(E::BadMagic));
        for cut in 4..good.len() {
            assert_eq!(
                CanopyCrowns::from_bytes(&good[..cut]),
                Err(E::Truncated),
                "cut {cut}"
            );
        }
        let mut newer = good.clone();
        newer[4] = 2;
        assert_eq!(CanopyCrowns::from_bytes(&newer), Err(E::Version { found: 2 }));
        let mut long = good.clone();
        long.push(0);
        assert!(matches!(CanopyCrowns::from_bytes(&long), Err(E::Invalid(_))));
        // A count that asks for more than the file holds fails before it allocates.
        let mut greedy = good;
        greedy[HEADER_BYTES - 4..HEADER_BYTES].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(CanopyCrowns::from_bytes(&greedy), Err(E::Truncated));
    }

    #[test]
    fn values_out_of_range_are_refused() {
        let refused = |edit: &dyn Fn(&mut CanopyCrowns)| {
            let mut crowns = crowns();
            edit(&mut crowns);
            matches!(
                CanopyCrowns::from_bytes(&crowns.to_bytes()),
                Err(CanopyCrownsFormatError::Invalid(_))
            )
        };
        assert!(!refused(&|_| {}));
        assert!(refused(&|c| c.origin[1] = f32::NAN));
        assert!(refused(&|c| c.extent[0] = -1.0));
        assert!(refused(&|c| c.tint_max = f32::INFINITY));
        assert!(refused(&|c| c.kinds[0].indices[0] = 4));
        assert!(refused(&|c| {
            c.kinds[0].indices.pop();
        }));
        assert!(refused(&|c| c.kinds[0].vertices[2].color[0] = f32::NAN));
        assert!(refused(&|c| c.instances[1].kind = 1));
        assert!(refused(&|c| c.instances[1].scale = 0.0));
        assert!(refused(&|c| c.instances[1].rotation = [0; 4]));
        assert!(refused(&|c| c.instances[1].tint |= 1 << 30));
        // A small file cannot ask for a mesh past the limit.
        assert!(refused(&|c| {
            c.kinds[0].vertices = vec![c.kinds[0].vertices[0]; 65536];
            c.instances = vec![c.instances[0]; 65];
        }));
    }
}
