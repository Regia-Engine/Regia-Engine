// SPDX-License-Identifier: MPL-2.0
//! Integer voxel fields for deformable terrain (spec 122, ADR-8116). Pure Rust, no GPU, no floats, no other Regia
//! crate.
//!
//! A [`VoxelField`] holds 0 to [`MAX_VOLUMES`] axis-aligned volumes. Each volume is a box of 8³-point bricks on its
//! own lattice ([`VolumeSpec::voxel_mm`] millimetres apart). Every lattice point stores a signed distance in 1/4096
//! of a voxel ([`DIST_ONE`]), clamped to ±4 voxels ([`DIST_CLAMP`]), negative inside rock, and a [`Material`].
//! A brick whose points are all air or all one rock is stored as one slot value; the others are dense bricks shared
//! between clones until written (copy-on-write).
//!
//! [`Op`]s carve, fill or paint a sphere, capsule or box in world millimetres with integer arithmetic only (spec 122
//! § 6). [`VoxelField::apply_threads`] gives the same field, report and [`VoxelField::state_term`] for every thread
//! count. [`VoxelField::field_hash`] hashes the canonical bytes, so two fields with equal voxels have equal hashes
//! whatever ops produced them. [`OpLog`] is a byte-stable list of ops for tests, tools and replays ([`replay`]).
//! [`VoxelField::encode`] and [`VoxelField::decode`] are the `.voxfield` file (spec 122 § 13).
//!
//! The queries read the solid where the trilinear interpolant of the distances is negative, inside one volume's box
//! and with integer arithmetic only (spec 122 § 10): [`VoxelField::solid_at`] tests a point,
//! [`VoxelField::column`] lists the floors and roofs over a point, [`VoxelField::segment`] finds the first solid
//! point of a line, and [`VoxelField::probe_disc`] pushes a vertical disc out of a wall. None of them allocates.

#![forbid(unsafe_code)]

mod apply;
mod field;
mod hash;
mod oplog;
mod query;
mod shape;
mod voxfield;

pub use apply::OpReport;
pub use field::{VoxelField, check_volumes};
pub use oplog::{OPLOG_VERSION, OpLog, OpLogError, ReplayError, replay};
pub use query::{
    Crossing, CrossingBuf, CrossingKind, DiscPush, MAX_CROSSINGS, PROBE_DIRS, PROBE_HEIGHTS, SegmentCrossing,
};
pub use shape::{CsgMode, Op, Shape};
pub use voxfield::{
    VOXFIELD_FORMAT, VOXFIELD_VERSION, VoxfieldError, voxfield_migration_sources, voxfield_schema_fingerprint,
};

/// Field units per voxel edge: distances are stored in 1/4096 of a voxel.
pub const DIST_ONE: i32 = 4096;
/// Stored distances are clamped to ±4 voxels.
pub const DIST_CLAMP: i16 = 16_384;
/// Lattice points per brick edge.
pub const BRICK_EDGE: u32 = 8;
/// Lattice points per brick.
pub const BRICK_VOXELS: usize = 512;
/// The voxel edges a volume may use, millimetres (dyadic in metres).
pub const VOXEL_MM_ALLOWED: [u32; 4] = [125, 250, 500, 1000];
/// Most bricks along one axis of a volume.
pub const MAX_BRICKS_PER_AXIS: u16 = 128;
/// Most volumes in one field.
pub const MAX_VOLUMES: usize = 64;
/// Volume ids are below this.
pub const MAX_VOLUME_ID: u16 = 1024;
/// Smallest frozen rim, lattice points (the clamp band).
pub const MIN_RIM: u8 = 4;
/// Largest sphere or capsule radius, millimetres.
pub const MAX_RADIUS_MM: i32 = 16_000;
/// Largest capsule length or box side, millimetres.
pub const MAX_EXTENT_MM: i32 = 32_000;
/// Op coordinates lie within `±MAX_COORD_MM` millimetres (2^24, the world geometry's extent range).
pub const MAX_COORD_MM: i32 = 1 << 24;
/// Most lattice points one op may evaluate after clipping (2^22).
pub const MAX_OP_VOXELS: u64 = 1 << 22;
/// The version of the bits `apply` and the integer queries produce for the same inputs (spec 122 § 3 rule 10).
pub const VOXEL_BITS_VERSION: u32 = 1;
/// The engine's default cap on a map's resident field bytes ([`VoxelField::resident_bytes`]), 1 GiB. A project
/// sets its own cap in `Regia.toml` (`[terrain] voxel_field_cap_mib`); the cook refuses a map above it
/// (`voxel_over_budget`, spec 122 § 14.4).
pub const DEFAULT_FIELD_CAP_BYTES: u64 = 1 << 30;

/// A volume id, unique and ascending in a field (below [`MAX_VOLUME_ID`]; at most [`MAX_VOLUMES`] volumes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VolumeId(pub u16);

/// A material id: 0 is air, 1..=255 are solid materials whose meaning the host owns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Material(pub u8);

impl Material {
    /// Air (0).
    pub const AIR: Material = Material(0);
}

/// One volume: a box of whole bricks on its own lattice (spec 122 § 4).
///
/// Lattice point `(i, j, k)` sits at world millimetres `origin_mm + (i, j, k) * voxel_mm`, with
/// `0 <= i < 8 * bricks[0]` and so on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSpec {
    /// Its id.
    pub id: VolumeId,
    /// Voxel edge, millimetres: one of [`VOXEL_MM_ALLOWED`].
    pub voxel_mm: u32,
    /// World position of lattice point (0, 0, 0), millimetres; each component a multiple of `voxel_mm`.
    pub origin_mm: [i32; 3],
    /// Bricks per axis, each `1..=MAX_BRICKS_PER_AXIS`.
    pub bricks: [u16; 3],
    /// Lattice points next to each box face that no op writes; [`MIN_RIM`] or more, and less than half of each axis.
    pub rim: u8,
    /// Material of the space under the box inside its footprint: solid rock, 1..=255, never air (spec 122 § 4).
    /// [`VoxelField::new`] refuses air here.
    pub below: Material,
    /// Material of the space over the box inside its footprint: air ([`Material::AIR`]), never a solid material
    /// (spec 122 § 4). [`VoxelField::new`] refuses any other value.
    pub above: Material,
}

impl VolumeSpec {
    /// Lattice points per axis (`8 * bricks`).
    pub fn points(&self) -> [u32; 3] {
        self.bricks.map(|b| u32::from(b) * BRICK_EDGE)
    }

    /// The box's lowest and highest lattice points, world millimetres (`i64`, so no sum can overflow).
    pub fn box_mm(&self) -> ([i64; 3], [i64; 3]) {
        let n = self.points();
        let v = i64::from(self.voxel_mm);
        let lo = self.origin_mm.map(i64::from);
        let hi = [0, 1, 2].map(|a| lo[a] + (i64::from(n[a]) - 1) * v);
        (lo, hi)
    }
}

/// A lattice point of one volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VoxelCoord {
    /// The volume.
    pub volume: VolumeId,
    /// Lattice x, below `8 * bricks[0]`.
    pub x: u16,
    /// Lattice y, below `8 * bricks[1]`.
    pub y: u16,
    /// Lattice z, below `8 * bricks[2]`.
    pub z: u16,
}

/// A brick of one volume (each component below the volume's brick count).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BrickCoord {
    /// The volume.
    pub volume: VolumeId,
    /// Brick x.
    pub x: u8,
    /// Brick y.
    pub y: u8,
    /// Brick z.
    pub z: u8,
}

/// One stored voxel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Voxel {
    /// Signed distance in 1/4096 voxel, in `-DIST_CLAMP..=DIST_CLAMP`; negative is solid.
    pub dist: i16,
    /// 0 exactly when `dist >= 0` (spec 122 § 3 rule 7).
    pub material: Material,
}

impl Voxel {
    /// The value of every point of an `Air` brick.
    pub const AIR: Voxel = Voxel {
        dist: DIST_CLAMP,
        material: Material::AIR,
    };

    /// The value of every point of a `Solid(material)` brick.
    pub const fn solid(material: Material) -> Voxel {
        Voxel {
            dist: -DIST_CLAMP,
            material,
        }
    }

    /// True when the value keeps spec 122 § 3 rule 7: `|dist| <= DIST_CLAMP` and material 0 exactly when
    /// `dist >= 0`.
    pub const fn is_canonical(self) -> bool {
        self.dist >= -DIST_CLAMP && self.dist <= DIST_CLAMP && ((self.material.0 == 0) == (self.dist >= 0))
    }
}

/// The 512 voxels of a dense brick, stored as two arrays (1536 bytes), local index `x + 8 * (y + 8 * z)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DenseBrick {
    /// Signed distances.
    pub dist: [i16; BRICK_VOXELS],
    /// Materials.
    pub material: [Material; BRICK_VOXELS],
}

impl DenseBrick {
    /// A brick whose every voxel is `value`.
    pub fn uniform(value: Voxel) -> DenseBrick {
        DenseBrick {
            dist: [value.dist; BRICK_VOXELS],
            material: [value.material; BRICK_VOXELS],
        }
    }

    /// The voxel at a local index (`x + 8 * (y + 8 * z)`, below 512).
    pub fn voxel(&self, local: usize) -> Voxel {
        Voxel {
            dist: self.dist[local],
            material: self.material[local],
        }
    }
}

/// A read view of one brick slot.
#[derive(Clone, Copy, Debug)]
pub enum BrickView<'a> {
    /// Every voxel `+DIST_CLAMP`, material 0.
    Air,
    /// Every voxel `-DIST_CLAMP` with this material.
    Solid(Material),
    /// 512 stored voxels, local index `x + 8 * (y + 8 * z)`. Never uniform (spec 122 § 3 rule 7).
    Dense(&'a DenseBrick),
}

impl BrickView<'_> {
    /// The voxel at a local index (`x + 8 * (y + 8 * z)`, below 512).
    pub fn voxel(&self, local: usize) -> Voxel {
        match self {
            BrickView::Air => Voxel::AIR,
            BrickView::Solid(m) => Voxel::solid(*m),
            BrickView::Dense(b) => b.voxel(local),
        }
    }
}

/// Air, solid and dense brick counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrickCounts {
    /// `Air` slots.
    pub air: u32,
    /// `Solid` slots.
    pub solid: u32,
    /// Dense bricks.
    pub dense: u32,
}

/// Field errors (agent codes in parentheses).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FieldError {
    /// (`voxel_bad_volume`) a spec breaks spec 122 § 4: voxel edge, origin, brick counts, rim, ids, materials
    /// (`below` is air, or `above` is not air).
    #[error("volume {id}: {reason}")]
    BadVolume {
        /// The volume's id.
        id: u16,
        /// Which rule it breaks.
        reason: &'static str,
    },
    /// (`voxel_volumes_touch`) two volumes overlap or share a face, edge or corner.
    #[error("volumes {a} and {b} touch")]
    VolumesTouch {
        /// The lower id.
        a: u16,
        /// The higher id.
        b: u16,
    },
    /// (`voxel_too_many_volumes`) more than [`MAX_VOLUMES`].
    #[error("more than {MAX_VOLUMES} volumes")]
    TooManyVolumes,
    /// (`voxel_unknown_volume`) no volume has this id.
    #[error("no volume {0:?}")]
    UnknownVolume(VolumeId),
    /// (`voxel_out_of_volume`) a coordinate or point outside the volume.
    #[error("outside the volume")]
    OutOfVolume,
    /// (`voxel_bad_value`) a voxel breaks spec 122 § 3 rule 7, or a distance outside the clamp.
    #[error("a voxel value breaks the canonical form")]
    BadValue,
}

impl FieldError {
    /// The agent error code.
    pub fn code(&self) -> &'static str {
        match self {
            FieldError::BadVolume { .. } => "voxel_bad_volume",
            FieldError::VolumesTouch { .. } => "voxel_volumes_touch",
            FieldError::TooManyVolumes => "voxel_too_many_volumes",
            FieldError::UnknownVolume(_) => "voxel_unknown_volume",
            FieldError::OutOfVolume => "voxel_out_of_volume",
            FieldError::BadValue => "voxel_bad_value",
        }
    }
}

/// Op errors (agent codes in parentheses). An error leaves the field unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpError {
    /// (`voxel_op_bad_shape`) a radius, extent, box or coordinate outside spec 122 § 6.4's bounds.
    #[error("the op's shape is outside the bounds")]
    BadShape,
    /// (`voxel_op_bad_material`) `Fill(0)` or `Paint(0)`.
    #[error("fill and paint need a material in 1..=255")]
    BadMaterial,
    /// (`voxel_op_too_large`) more than [`MAX_OP_VOXELS`] lattice points after clipping.
    #[error("the op evaluates more than {MAX_OP_VOXELS} lattice points")]
    TooLarge,
}

impl OpError {
    /// The agent error code.
    pub const fn code(&self) -> &'static str {
        match self {
            OpError::BadShape => "voxel_op_bad_shape",
            OpError::BadMaterial => "voxel_op_bad_material",
            OpError::TooLarge => "voxel_op_too_large",
        }
    }
}
