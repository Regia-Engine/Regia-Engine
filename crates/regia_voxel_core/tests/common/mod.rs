// SPDX-License-Identifier: MPL-2.0
//! Shared fixtures: the two fixture volumes, their base field and the spec 122 § 7.3 op generator.
//!
//! The generator draws from SplitMix64 (Steele, Lea and Flood, OOPSLA 2014) with integer arithmetic only (modulo and
//! adds), so its stream is the same on every target. It is part of the tests: changing it moves the committed
//! constants.

#![allow(dead_code)] // Each test binary uses a different subset; a shared test module cannot say which.

use regia_voxel_core::{
    BrickCoord, CsgMode, Material, Op, OpLog, Shape, VolumeId, VolumeSpec, Voxel, VoxelCoord, VoxelField,
};

/// The generator seed (spec 122 § 7.3).
pub const SEED: u64 = 0x5EED_D2D2_0000_0001;

/// The SplitMix64 generator.
pub struct SplitMix64(u64);

impl SplitMix64 {
    /// A generator at `seed`.
    pub fn new(seed: u64) -> SplitMix64 {
        SplitMix64(seed)
    }

    /// The next output.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A draw in `0..n` (`n > 0`) by modulo.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    /// A draw in `lo..=hi` as `i32`.
    pub fn range(&mut self, lo: i32, hi: i32) -> i32 {
        let span = u64::from(hi.abs_diff(lo)) + 1;
        let offset = i64::try_from(self.below(span)).expect("span fits i64");
        i32::try_from(i64::from(lo) + offset).expect("draw stays in lo..=hi")
    }
}

/// The 250 mm fixture volume: 32 x 24 x 32 points from the origin.
pub const FINE: VolumeSpec = VolumeSpec {
    id: VolumeId(1),
    voxel_mm: 250,
    origin_mm: [0, 0, 0],
    bricks: [4, 3, 4],
    rim: 4,
    below: Material(1),
    above: Material::AIR,
};

/// The 500 mm fixture volume: 32 x 24 x 32 points, 4.25 m past the fine one on x.
pub const COARSE: VolumeSpec = VolumeSpec {
    id: VolumeId(2),
    voxel_mm: 500,
    origin_mm: [12_000, -2_000, 1_000],
    bricks: [4, 3, 4],
    rim: 4,
    below: Material(1),
    above: Material::AIR,
};

/// The fixture volumes, ascending by id.
pub const VOLUMES: [VolumeSpec; 2] = [FINE, COARSE];

/// The base field: both volumes solid rock of material 1.
pub fn base() -> VoxelField {
    VoxelField::new(&VOLUMES, Material(1)).expect("the fixture volumes are valid")
}

/// Smallest and largest generated radius, millimetres.
pub const RADIUS_MM: (i32, i32) = (250, 6_000);

/// A point inside one of the fixture volumes' boxes.
fn centre(rng: &mut SplitMix64) -> [i32; 3] {
    let spec = VOLUMES[usize::try_from(rng.below(VOLUMES.len() as u64)).expect("index fits")];
    let (lo, hi) = spec.box_mm();
    [0, 1, 2].map(|a| {
        rng.range(
            i32::try_from(lo[a]).expect("box fits i32"),
            i32::try_from(hi[a]).expect("box fits i32"),
        )
    })
}

/// One generated op (spec 122 § 7.3): mode 60 % carve, 30 % fill, 10 % paint; shape 50 % sphere, 35 % capsule,
/// 15 % box; centres inside the fixture volumes; radii and box half-sides 250..=6000 mm; capsule axes up to 4 m per
/// axis. Fill and paint materials are 1..=4.
pub fn gen_op(rng: &mut SplitMix64) -> Op {
    let mode_draw = rng.below(100);
    let material = Material(u8::try_from(1 + rng.below(4)).expect("material fits"));
    let mode = if mode_draw < 60 {
        CsgMode::Carve
    } else if mode_draw < 90 {
        CsgMode::Fill(material)
    } else {
        CsgMode::Paint(material)
    };
    let shape_draw = rng.below(100);
    let c = centre(rng);
    let shape = if shape_draw < 50 {
        Shape::Sphere {
            center_mm: c,
            radius_mm: rng.range(RADIUS_MM.0, RADIUS_MM.1),
        }
    } else if shape_draw < 85 {
        let b = c.map(|x| x + rng.range(-4_000, 4_000));
        Shape::Capsule {
            a_mm: c,
            b_mm: b,
            radius_mm: rng.range(RADIUS_MM.0, RADIUS_MM.1),
        }
    } else {
        let lo = c.map(|x| x - rng.range(RADIUS_MM.0, RADIUS_MM.1));
        let hi = c.map(|x| x + rng.range(RADIUS_MM.0, RADIUS_MM.1));
        Shape::Box {
            min_mm: lo,
            max_mm: hi,
        }
    };
    Op { mode, shape }
}

/// The first `count` generated ops from [`SEED`].
pub fn gen_log(count: usize) -> OpLog {
    let mut rng = SplitMix64::new(SEED);
    (0..count).map(|_| gen_op(&mut rng)).collect()
}

/// Lower-case hex of a hash.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every voxel of every volume, ascending (volume, z, y, x).
pub fn all_voxels(field: &VoxelField) -> Vec<(VoxelCoord, Voxel)> {
    let mut out = Vec::new();
    for spec in field.volumes() {
        let n = spec.points();
        for z in 0..n[2] {
            for y in 0..n[1] {
                for x in 0..n[0] {
                    let at = VoxelCoord {
                        volume: spec.id,
                        x: u16::try_from(x).expect("fits"),
                        y: u16::try_from(y).expect("fits"),
                        z: u16::try_from(z).expect("fits"),
                    };
                    out.push((at, field.voxel(at).expect("inside the volume")));
                }
            }
        }
    }
    out
}

/// Every brick coordinate, ascending (volume, linear index).
pub fn all_bricks(field: &VoxelField) -> Vec<BrickCoord> {
    let mut out = Vec::new();
    for spec in field.volumes() {
        for z in 0..spec.bricks[2] {
            for y in 0..spec.bricks[1] {
                for x in 0..spec.bricks[0] {
                    out.push(BrickCoord {
                        volume: spec.id,
                        x: u8::try_from(x).expect("fits"),
                        y: u8::try_from(y).expect("fits"),
                        z: u8::try_from(z).expect("fits"),
                    });
                }
            }
        }
    }
    out
}

/// The fixture spec with id `id`.
pub fn spec_of(id: VolumeId) -> VolumeSpec {
    *VOLUMES.iter().find(|s| s.id == id).expect("a fixture volume")
}
