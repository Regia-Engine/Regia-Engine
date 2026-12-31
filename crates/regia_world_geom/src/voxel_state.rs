// SPDX-License-Identifier: MPL-2.0
//! The voxel field in the mutable geometry state (spec 122 § 11.4): one voxel op, what it changed, the refusal of a
//! lattice edit in a volume, and the changed bricks in the snapshot.

use std::sync::Arc;

use regia_voxel_core::{
    BRICK_EDGE, BRICK_VOXELS, BrickCoord, BrickView, DenseBrick, Material, OpReport, VolumeSpec, Voxel,
    VoxelField,
};

use crate::WorldGeom;
use crate::cooked::LatticeConstants;
use crate::edit::{Footprint, Generation, GeomEditError, GeomSnapshotError, GeomState, Reader};

/// A D2 edit: one voxel op in world integer millimeters (the sim converts with [`crate::m_to_mm`]).
pub type VoxelOp = regia_voxel_core::Op;

/// What a voxel edit changed, for the presentation (spec 122 § 12.3), nav tiles and sound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoxelDirty {
    /// Dirty bricks, ascending (volume, linear index).
    pub bricks: Vec<BrickCoord>,
    /// Their world-millimeter bounding box (inclusive min, exclusive max); all zero when no brick is dirty.
    pub bounds_mm: [[i32; 3]; 2],
}

/// Slot tags of a snapshot's bricks.
const SLOT_AIR: u8 = 0;
const SLOT_SOLID: u8 = 1;
const SLOT_DENSE: u8 = 2;

/// A state's own field and the one the map loaded with, which a snapshot is written against.
#[derive(Clone, Debug)]
pub(crate) struct VoxelState {
    field: VoxelField,
    base: Arc<VoxelField>,
}

/// Equal voxels in equal volumes: how the bricks are pooled and shared does not count.
impl PartialEq for VoxelState {
    fn eq(&self, other: &Self) -> bool {
        self.field.volumes() == other.field.volumes()
            && self.field.state_term() == other.field.state_term()
            && self.field.volumes().iter().all(|spec| {
                bricks_of(spec).all(|(_, at)| match (self.field.brick(at), other.field.brick(at)) {
                    (Ok(a), Ok(b)) => same_brick(a, b),
                    _ => false,
                })
            })
    }
}

impl Eq for VoxelState {}

impl VoxelState {
    /// The state of a fresh [`GeomState`] over `geom`; `None` without volumes.
    pub(crate) fn fresh(geom: &WorldGeom) -> Option<Self> {
        let base = geom.voxels_shared()?;
        Some(Self {
            field: VoxelField::clone(base),
            base: Arc::clone(base),
        })
    }

    /// Appends the bricks that differ from the loaded field: `u32` count, then each as volume id `u16`, linear brick
    /// index `u32`, slot tag `u8`, material `u8` and, for a dense brick, 512 `i16` distances and 512 material bytes,
    /// ascending (volume, index), little-endian.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let count_at = out.len();
        out.extend_from_slice(&[0; 4]);
        let mut count = 0u32;
        for spec in self.field.volumes() {
            for (index, at) in bricks_of(spec) {
                let (Ok(now), Ok(base)) = (self.field.brick(at), self.base.brick(at)) else {
                    continue; // Both fields hold every brick of their own volumes.
                };
                if same_brick(now, base) {
                    continue;
                }
                count += 1;
                out.extend_from_slice(&spec.id.0.to_le_bytes());
                out.extend_from_slice(&index.to_le_bytes());
                match now {
                    BrickView::Air => out.extend_from_slice(&[SLOT_AIR, 0]),
                    BrickView::Solid(m) => out.extend_from_slice(&[SLOT_SOLID, m.0]),
                    BrickView::Dense(brick) => {
                        out.extend_from_slice(&[SLOT_DENSE, 0]);
                        for dist in &brick.dist {
                            out.extend_from_slice(&dist.to_le_bytes());
                        }
                        out.extend(brick.material.iter().map(|m| m.0));
                    }
                }
            }
        }
        out[count_at..count_at + 4].copy_from_slice(&count.to_le_bytes());
    }

    /// Reads [`VoxelState::encode`]'s bricks into this fresh state. Refuses what `encode` never writes: bricks out of
    /// order or outside the volumes, values that are not canonical, a brick in another form than its shortest, and a
    /// brick equal to the loaded one.
    pub(crate) fn decode(&mut self, r: &mut Reader<'_>) -> Result<(), GeomSnapshotError> {
        let corrupt = GeomSnapshotError::Corrupt;
        let count = r.u32()?;
        let mut last = None;
        for _ in 0..count {
            let key = (r.u16()?, r.u32()?);
            if last.is_some_and(|p| key <= p) {
                return Err(corrupt);
            }
            last = Some(key);
            let volumes = self.field.volumes();
            let spec = volumes.iter().find(|s| s.id.0 == key.0).ok_or(corrupt.clone())?;
            let at = brick_at(spec, key.1).ok_or(corrupt.clone())?;
            let (tag, material) = (r.u8()?, Material(r.u8()?));
            let voxels = match tag {
                SLOT_AIR if material.0 == 0 => [Voxel::AIR; BRICK_VOXELS],
                SLOT_SOLID => [Voxel::solid(material); BRICK_VOXELS],
                SLOT_DENSE if material.0 == 0 => {
                    let mut voxels = [Voxel::AIR; BRICK_VOXELS];
                    let (dist, _) = r.take(2 * BRICK_VOXELS)?.as_chunks::<2>();
                    for (v, d) in voxels.iter_mut().zip(dist) {
                        v.dist = i16::from_le_bytes(*d);
                    }
                    for (v, m) in voxels.iter_mut().zip(r.take(BRICK_VOXELS)?) {
                        v.material = Material(*m);
                    }
                    voxels
                }
                _ => return Err(corrupt),
            };
            self.field.write_brick(at, &voxels).map_err(|_| corrupt.clone())?;
            let (Ok(now), Ok(base)) = (self.field.brick(at), self.base.brick(at)) else {
                return Err(corrupt);
            };
            let shortest = match now {
                BrickView::Air => tag == SLOT_AIR,
                BrickView::Solid(_) => tag == SLOT_SOLID,
                BrickView::Dense(_) => tag == SLOT_DENSE,
            };
            if !shortest || same_brick(now, base) {
                return Err(corrupt);
            }
        }
        Ok(())
    }

    /// The field's term in the state hash.
    pub(crate) fn term(&self) -> u64 {
        self.field.state_term()
    }
}

impl GeomState {
    /// Applies one voxel op (spec 122 § 6) to every volume it reaches and bumps the generation once when anything
    /// changed. `out` is overwritten and its brick list reused.
    ///
    /// Allocates only when a brick becomes dense or a shared brick is first written (copy-on-write). On a map without
    /// volumes a valid op changes nothing.
    ///
    /// # Errors
    ///
    /// [`GeomEditError::VoxelOp`]: the op itself is refused, and nothing changes.
    pub fn apply_voxel_op(
        &mut self,
        geom: &WorldGeom,
        op: &VoxelOp,
        out: &mut VoxelDirty,
    ) -> Result<Generation, GeomEditError> {
        let _span = tracing::trace_span!("world_geom_voxel_op").entered();
        out.bricks.clear();
        out.bounds_mm = [[0; 3]; 2];
        op.validate().map_err(GeomEditError::VoxelOp)?;
        if self.voxels.is_none() {
            // A state made before the field was loaded reads the loaded field, so its first edit starts from it.
            self.voxels = VoxelState::fresh(geom);
        }
        let Some(voxels) = self.voxels.as_mut() else {
            return Ok(self.generation());
        };
        let mut report = OpReport {
            dirty: std::mem::take(&mut out.bricks),
            ..OpReport::default()
        };
        let before = voxels.term();
        let applied = voxels.field.apply(op, &mut report);
        let delta = before ^ voxels.term();
        out.bricks = report.dirty;
        if let Err(error) = applied {
            out.bricks.clear();
            return Err(GeomEditError::VoxelOp(error));
        }
        out.bounds_mm = bounds_mm(voxels.field.volumes(), &out.bricks);
        if report.changed_voxels > 0 {
            self.voxels_changed(delta);
        }
        Ok(self.generation())
    }

    /// The voxel field (read-only; the presentation meshes it). `None` on a map without volumes, and in a state made
    /// from a [`WorldGeom`] that was loaded without its field.
    #[must_use]
    pub fn voxels(&self) -> Option<&VoxelField> {
        self.voxels.as_ref().map(|v| &v.field)
    }
}

/// Refuses a lattice edit that would write a vertex on or inside the footprint of a volume's box: the ground there is
/// the field's, and the cooked ground between the domain and the box faces must stay equal to the frozen rim.
pub(crate) fn refuse_edit_in_volume(
    geom: &WorldGeom,
    lattice: &LatticeConstants,
    footprint: &Footprint,
) -> Result<(), GeomEditError> {
    for volume in &geom.cooked().voxels {
        let (lo, hi) = volume.spec.box_mm();
        let mut inside = false;
        footprint.for_each_vertex(|i, j| {
            let (x, z) = (lattice.vertex_mm(i), lattice.vertex_mm(j));
            inside |= lo[0] <= x && x <= hi[0] && lo[2] <= z && z <= hi[2];
        });
        if inside {
            return Err(GeomEditError::InVoxelVolume(volume.spec.id.0));
        }
    }
    Ok(())
}

/// Every brick of a volume with its linear index, ascending.
fn bricks_of(spec: &VolumeSpec) -> impl Iterator<Item = (u32, BrickCoord)> + '_ {
    let count = spec.bricks.iter().map(|&n| u32::from(n)).product::<u32>();
    (0..count).filter_map(|index| brick_at(spec, index).map(|at| (index, at)))
}

/// The brick at a linear index (x fastest, then y, then z); `None` past the last one.
fn brick_at(spec: &VolumeSpec, index: u32) -> Option<BrickCoord> {
    let [nx, ny, nz] = spec.bricks.map(u32::from);
    if index >= nx * ny * nz {
        return None;
    }
    Some(BrickCoord {
        volume: spec.id,
        x: u8::try_from(index % nx).ok()?,
        y: u8::try_from(index / nx % ny).ok()?,
        z: u8::try_from(index / (nx * ny)).ok()?,
    })
}

/// Whether two bricks hold the same voxels. Bricks are stored in their shortest form, so forms compare too.
fn same_brick(a: BrickView<'_>, b: BrickView<'_>) -> bool {
    match (a, b) {
        (BrickView::Air, BrickView::Air) => true,
        (BrickView::Solid(a), BrickView::Solid(b)) => a == b,
        (BrickView::Dense(a), BrickView::Dense(b)) => {
            std::ptr::eq::<DenseBrick>(a, b) || (a.dist == b.dist && a.material == b.material)
        }
        _ => false,
    }
}

/// The world box of a brick list, inclusive min and exclusive max; zero for an empty list.
fn bounds_mm(volumes: &[VolumeSpec], bricks: &[BrickCoord]) -> [[i32; 3]; 2] {
    let mut bounds: Option<[[i32; 3]; 2]> = None;
    for at in bricks {
        let Some(spec) = volumes.iter().find(|s| s.id == at.volume) else {
            continue;
        };
        let edge = (BRICK_EDGE * spec.voxel_mm) as i32;
        let brick = [at.x, at.y, at.z];
        let lo: [i32; 3] = std::array::from_fn(|k| spec.origin_mm[k] + i32::from(brick[k]) * edge);
        let hi = lo.map(|v| v + edge);
        bounds = Some(bounds.map_or([lo, hi], |[a, b]| {
            [
                std::array::from_fn(|k| a[k].min(lo[k])),
                std::array::from_fn(|k| b[k].max(hi[k])),
            ]
        }));
    }
    bounds.unwrap_or_default()
}
