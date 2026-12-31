// SPDX-License-Identifier: MPL-2.0
//! The voxel table of the canonical section (spec 122 § 11.2 item 7, ADR-16872): what a `<map>.meshlayers` says about
//! its `<map>.voxfield`. It sits behind the version 3 head, inside the bytes `content_hash` covers, and only when the
//! map has a volume, so a map without one keeps its bytes.
//!
//! Layout, little endian: `u32` volume count (1 to 64), then per volume `id: u16`, `voxel_mm: u32`,
//! `origin_mm: 3 × i32`, `bricks: 3 × u16`, `rim: u8`, `below: u8`, `above: u8`, the hole id (`u8` length, then its
//! bytes) and the 32-byte `field_hash` of the `.voxfield`.

use regia_voxel_core::{MAX_VOLUMES, Material, VolumeId, VolumeSpec};
use serde::Serialize;

use crate::cooked::{GeomLoadError, LatticeConstants, WorldGeomCooked};
use crate::cut::{CutError, MouthCut, MouthFootprint, cut_mouth};
use crate::meshlayers::valid_layer_id;

/// One volume of the canonical section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookedVoxelVolume {
    /// The volume as the `.voxfield` holds it.
    pub spec: VolumeSpec,
    /// The named hole the volume fills in the drawn ground.
    pub hole: String,
    /// `VoxelField::field_hash` of the map's `.voxfield` (the same in every volume of one map).
    pub field_hash: [u8; 32],
}

/// A volume's domain rectangle `R` (spec 122 § 11.2 item 3): where the field is the ground. Half-open world
/// millimetres, `[x0, x1) × [z0, z1)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DomainRect {
    /// The low corner `[x0, z0]`.
    pub min_mm: [i64; 2],
    /// The high corner `[x1, z1]`, outside the rectangle.
    pub max_mm: [i64; 2],
}

impl DomainRect {
    /// The rectangle of `spec` on a map with this ground lattice: the footprint inset by the lattice diagonal,
    /// rounded up, plus one voxel on each side.
    #[must_use]
    pub fn of(spec: &VolumeSpec, lattice: &LatticeConstants) -> Self {
        let inset = lattice_diagonal_mm(lattice) + i64::from(spec.voxel_mm);
        let (lo, hi) = spec.box_mm();
        Self {
            min_mm: [lo[0] + inset, lo[2] + inset],
            max_mm: [hi[0] - inset, hi[2] - inset],
        }
    }

    /// The point is in the rectangle (half-open).
    #[must_use]
    pub fn contains(&self, x_mm: i64, z_mm: i64) -> bool {
        let p = [x_mm, z_mm];
        (0..2).all(|a| self.min_mm[a] <= p[a] && p[a] < self.max_mm[a])
    }

    /// The four corners in the order `(x0, z0)`, `(x0, z1)`, `(x1, z1)`, `(x1, z0)`: a mouth footprint quad.
    #[must_use]
    pub fn quad(&self) -> [[i64; 2]; 4] {
        let ([x0, z0], [x1, z1]) = (self.min_mm, self.max_mm);
        [[x0, z0], [x0, z1], [x1, z1], [x1, z0]]
    }
}

/// The diagonal of the longest-sided ground lattice cell, rounded up to the millimetre.
#[must_use]
pub fn lattice_diagonal_mm(lattice: &LatticeConstants) -> i64 {
    // Vertices are rounded to the millimetre, so a cell side is the exact pitch rounded up at most.
    let side = i64::from(lattice.width_mm)
        .unsigned_abs()
        .div_ceil(u64::from(lattice.cells().max(1)));
    let square = 2 * u128::from(side) * u128::from(side);
    let root = square.isqrt();
    (root + u128::from(root * root < square)) as i64
}

/// The rectangle as a mouth the named hole `hole` fills: what the lattice cut and the drawn hole are made from.
#[must_use]
pub fn volume_footprint(hole: &str, domain: &DomainRect) -> MouthFootprint {
    MouthFootprint {
        id: hole.to_string(),
        quads: vec![domain.quad()],
    }
}

/// The lattice cut and ring of each cooked volume's hole, in table order. The canonical cut bitmaps do not hold it:
/// the simulation partitions by the rectangle itself (spec 122 § 11.2 item 3), and only the drawn ground is cut.
/// The rings are the shape of the drawn hole: the cut can take triangles round a corner of the rectangle that the
/// rectangle does not hold.
///
/// # Errors
///
/// As [`cut_mouth`]; a cooked file's own volumes cut.
pub fn volume_cuts(cooked: &WorldGeomCooked) -> Result<Vec<MouthCut>, CutError> {
    cooked
        .voxels
        .iter()
        .map(|v| {
            cut_mouth(
                &cooked.lattice,
                &volume_footprint(&v.hole, &DomainRect::of(&v.spec, &cooked.lattice)),
            )
        })
        .collect()
}

fn corrupt(reason: &str) -> GeomLoadError {
    GeomLoadError::Corrupt(format!("canonical section: voxel table: {reason}"))
}

/// Appends the table; writes nothing for an empty list.
pub(crate) fn encode(volumes: &[CookedVoxelVolume], out: &mut Vec<u8>) -> Result<(), GeomLoadError> {
    if volumes.is_empty() {
        return Ok(());
    }
    check(volumes)?;
    out.extend_from_slice(&(volumes.len() as u32).to_le_bytes());
    for volume in volumes {
        let spec = &volume.spec;
        out.extend_from_slice(&spec.id.0.to_le_bytes());
        out.extend_from_slice(&spec.voxel_mm.to_le_bytes());
        for c in spec.origin_mm {
            out.extend_from_slice(&c.to_le_bytes());
        }
        for b in spec.bricks {
            out.extend_from_slice(&b.to_le_bytes());
        }
        // `check` bounds the hole id to 64 bytes.
        out.extend_from_slice(&[spec.rim, spec.below.0, spec.above.0, volume.hole.len() as u8]);
        out.extend_from_slice(volume.hole.as_bytes());
        out.extend_from_slice(&volume.field_hash);
    }
    Ok(())
}

/// The next `N` bytes of `at`, which moves past them.
fn take<const N: usize>(at: &mut &[u8]) -> Result<[u8; N], GeomLoadError> {
    let (head, rest) = at
        .split_first_chunk::<N>()
        .ok_or_else(|| corrupt("ends inside a volume"))?;
    *at = rest;
    Ok(*head)
}

/// Reads the bytes behind the version 3 head: none is no volume. Refuses a count of 0, a volume the field would refuse
/// and trailing bytes, so each table has one encoding.
pub(crate) fn decode(mut at: &[u8]) -> Result<Vec<CookedVoxelVolume>, GeomLoadError> {
    if at.is_empty() {
        return Ok(Vec::new());
    }
    let count = u32::from_le_bytes(take(&mut at)?) as usize;
    if count == 0 || count > MAX_VOLUMES {
        return Err(corrupt("the volume count is not 1 to 64"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let id = VolumeId(u16::from_le_bytes(take(&mut at)?));
        let voxel_mm = u32::from_le_bytes(take(&mut at)?);
        let mut origin_mm = [0i32; 3];
        for c in &mut origin_mm {
            *c = i32::from_le_bytes(take(&mut at)?);
        }
        let mut bricks = [0u16; 3];
        for b in &mut bricks {
            *b = u16::from_le_bytes(take(&mut at)?);
        }
        let [rim, below, above, hole_len] = take(&mut at)?;
        let (hole, rest) = at
            .split_at_checked(usize::from(hole_len))
            .ok_or_else(|| corrupt("ends inside a hole id"))?;
        at = rest;
        out.push(CookedVoxelVolume {
            spec: VolumeSpec {
                id,
                voxel_mm,
                origin_mm,
                bricks,
                rim,
                below: Material(below),
                above: Material(above),
            },
            hole: String::from_utf8(hole.to_vec()).map_err(|_| corrupt("a hole id is not UTF-8"))?,
            field_hash: take(&mut at)?,
        });
    }
    if !at.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    check(&out)?;
    Ok(out)
}

/// The field's own volume rules, a valid hole id that no other volume names, and one field hash.
pub(crate) fn check(volumes: &[CookedVoxelVolume]) -> Result<(), GeomLoadError> {
    let specs: Vec<VolumeSpec> = volumes.iter().map(|v| v.spec).collect();
    regia_voxel_core::check_volumes(&specs).map_err(|e| corrupt(&e.to_string()))?;
    for (i, volume) in volumes.iter().enumerate() {
        if !valid_layer_id(&volume.hole) {
            return Err(corrupt("a hole id is not valid"));
        }
        if volumes[..i].iter().any(|other| other.hole == volume.hole) {
            return Err(corrupt("two volumes fill one hole"));
        }
        if volume.field_hash != volumes[0].field_hash {
            return Err(corrupt("two field hashes in one map"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(id: u16, x: i32) -> CookedVoxelVolume {
        CookedVoxelVolume {
            spec: VolumeSpec {
                id: VolumeId(id),
                voxel_mm: 250,
                origin_mm: [x, -4000, 0],
                bricks: [3, 4, 5],
                rim: 6,
                below: Material(2),
                above: Material::AIR,
            },
            hole: format!("pit-{id}"),
            field_hash: [7; 32],
        }
    }

    #[test]
    fn table_round_trips_and_refuses_every_cut() {
        let volumes = vec![volume(0, 0), volume(3, 20_000)];
        let mut bytes = Vec::new();
        encode(&volumes, &mut bytes).expect("encodes");
        // 4 + 2 * (2 + 4 + 12 + 6 + 4 + 5 + 32), spec 122 § 11.2 item 7.
        assert_eq!(bytes.len(), 4 + 2 * 65);
        assert_eq!(bytes[..4], 2u32.to_le_bytes());
        assert_eq!(decode(&bytes).expect("decodes"), volumes);
        for cut in 1..bytes.len() {
            assert!(decode(&bytes[..cut]).is_err(), "cut at {cut} decoded");
        }
        bytes.push(0);
        assert!(decode(&bytes).is_err(), "a trailing byte decoded");
    }

    #[test]
    fn empty_table_is_no_byte_and_a_zero_count_is_refused() {
        let mut bytes = Vec::new();
        encode(&[], &mut bytes).expect("encodes");
        assert!(bytes.is_empty());
        assert!(decode(&[]).expect("no table").is_empty());
        assert!(decode(&0u32.to_le_bytes()).is_err());
    }

    #[test]
    fn table_refuses_volumes_the_field_refuses() {
        let mut touching = vec![volume(0, 0), volume(1, 5000)];
        let mut bytes = Vec::new();
        assert!(encode(&touching, &mut bytes).is_err(), "touching boxes encoded");
        touching[1] = volume(1, 20_000);
        touching[1].hole = "pit-0".into();
        assert!(
            encode(&touching, &mut bytes).is_err(),
            "one hole for two volumes encoded"
        );
    }
}
