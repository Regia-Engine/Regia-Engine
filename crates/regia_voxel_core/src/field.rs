// SPDX-License-Identifier: MPL-2.0
//! The field: volume validation, slot tables, the shared dense-brick pool and the accessors (spec 122 § 4, § 5).

use std::sync::Arc;

use crate::hash::term;
use crate::{
    BRICK_EDGE, BRICK_VOXELS, BrickCoord, BrickCounts, BrickView, DIST_CLAMP, DenseBrick, FieldError,
    MAX_BRICKS_PER_AXIS, MAX_VOLUME_ID, MAX_VOLUMES, MIN_RIM, Material, VOXEL_MM_ALLOWED, VolumeId,
    VolumeSpec, Voxel, VoxelCoord,
};

/// Slot tag position: the top two bits of a slot hold the tag, the rest the material or the pool index.
const TAG_SHIFT: u32 = 30;
const PAYLOAD_MASK: u32 = (1 << TAG_SHIFT) - 1;
const TAG_AIR: u32 = 0;
const TAG_SOLID: u32 = 1;
const TAG_DENSE: u32 = 2;

/// Bytes of one dense brick: 512 distances and 512 materials (spec 122 § 14.1).
const DENSE_BRICK_BYTES: u64 = 1536;
/// Bytes of an `Arc` allocation's header (two reference counts).
const ARC_HEADER_BYTES: u64 = 16;
/// Bytes of one pool entry (an `Option<Arc<_>>`).
const POOL_ENTRY_BYTES: u64 = 8;
/// Bytes of one slot.
const SLOT_BYTES: u64 = 4;
/// Bytes per volume (its spec and table header, spec 122 § 14.1).
const VOLUME_BYTES: u64 = 64;
/// Bytes of one free-list entry.
const FREE_ENTRY_BYTES: u64 = 4;

/// One decoded slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    Air,
    Solid(Material),
    Dense(u32),
}

impl Slot {
    pub(crate) fn pack(self) -> u32 {
        match self {
            Slot::Air => TAG_AIR << TAG_SHIFT,
            Slot::Solid(m) => (TAG_SOLID << TAG_SHIFT) | u32::from(m.0),
            Slot::Dense(i) => (TAG_DENSE << TAG_SHIFT) | i,
        }
    }

    pub(crate) fn unpack(raw: u32) -> Slot {
        let payload = raw & PAYLOAD_MASK;
        match raw >> TAG_SHIFT {
            TAG_SOLID => Slot::Solid(Material((payload & 0xFF) as u8)),
            TAG_DENSE => Slot::Dense(payload),
            _ => Slot::Air,
        }
    }
}

/// A sparse integer signed-distance field over one or more volumes (spec 122 § 4).
///
/// `Clone` is O(brick slots) and shares every dense brick: the first write to a shared brick copies that brick only
/// (copy-on-write), so a per-tick clone for prediction or for the presentation costs one pointer per dense brick.
#[derive(Clone)]
pub struct VoxelField {
    /// The volumes, ascending by id.
    pub(crate) specs: Vec<VolumeSpec>,
    /// Per volume, one packed slot per brick, ascending linear brick index (x fastest).
    pub(crate) slots: Vec<Vec<u32>>,
    /// Dense bricks; `None` entries are on the free list. Positions never reach any output.
    pub(crate) pool: Vec<Option<Arc<DenseBrick>>>,
    /// Free pool positions.
    pub(crate) free: Vec<u32>,
    /// The running state term (spec 122 § 8.2).
    pub(crate) acc: u64,
}

impl std::fmt::Debug for VoxelField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoxelField")
            .field("volumes", &self.specs)
            .field("state_term", &self.acc)
            .finish_non_exhaustive()
    }
}

fn bad(id: VolumeId, reason: &'static str) -> FieldError {
    FieldError::BadVolume { id: id.0, reason }
}

fn validate_volume(spec: &VolumeSpec) -> Result<(), FieldError> {
    let id = spec.id;
    if id.0 >= MAX_VOLUME_ID {
        return Err(bad(id, "id is 1024 or more"));
    }
    if !VOXEL_MM_ALLOWED.contains(&spec.voxel_mm) {
        return Err(bad(id, "voxel_mm is not 125, 250, 500 or 1000"));
    }
    let v = i64::from(spec.voxel_mm);
    if spec.origin_mm.iter().any(|&o| i64::from(o).rem_euclid(v) != 0) {
        return Err(bad(id, "origin_mm is not a multiple of voxel_mm"));
    }
    if spec.bricks.iter().any(|&b| b == 0 || b > MAX_BRICKS_PER_AXIS) {
        return Err(bad(id, "bricks per axis is outside 1..=128"));
    }
    if spec.rim < MIN_RIM {
        return Err(bad(id, "rim is below 4"));
    }
    if spec.points().iter().any(|&n| 2 * u32::from(spec.rim) >= n) {
        return Err(bad(id, "rim is not less than half of an axis"));
    }
    // Spec 122 § 4: the space under the box is solid rock and the space over it is air.
    if spec.below == Material::AIR {
        return Err(bad(id, "below is air, not solid rock"));
    }
    if spec.above != Material::AIR {
        return Err(bad(id, "above is not air"));
    }
    Ok(())
}

/// True when the closed boxes of two volumes overlap or share a face, edge or corner.
fn boxes_touch(a: &VolumeSpec, b: &VolumeSpec) -> bool {
    let (alo, ahi) = a.box_mm();
    let (blo, bhi) = b.box_mm();
    (0..3).all(|i| alo[i] <= bhi[i] && blo[i] <= ahi[i])
}

/// Checks spec 122 § 4 for a whole volume list. An error comes with the index of the volume it was found at: the later
/// one when two are out of order or touch.
pub(crate) fn validate_volumes(volumes: &[VolumeSpec]) -> Result<(), (usize, FieldError)> {
    if volumes.len() > MAX_VOLUMES {
        return Err((MAX_VOLUMES, FieldError::TooManyVolumes));
    }
    for (i, spec) in volumes.iter().enumerate() {
        validate_volume(spec).map_err(|error| (i, error))?;
        if i > 0 && volumes[i - 1].id >= spec.id {
            return Err((i, bad(spec.id, "ids are not ascending and unique")));
        }
    }
    for (i, a) in volumes.iter().enumerate() {
        for (j, b) in volumes.iter().enumerate().skip(i + 1) {
            if boxes_touch(a, b) {
                return Err((j, FieldError::VolumesTouch { a: a.id.0, b: b.id.0 }));
            }
        }
    }
    Ok(())
}

/// Checks a volume list without building a field: what [`VoxelField::new`] checks (`voxel_bad_volume`,
/// `voxel_volumes_touch`, `voxel_too_many_volumes`), so a reader can refuse a list before it allocates.
pub fn check_volumes(volumes: &[VolumeSpec]) -> Result<(), FieldError> {
    validate_volumes(volumes).map_err(|(_, error)| error)
}

/// Linear brick index of brick `(x, y, z)` in a volume with `bricks` per axis.
pub(crate) fn brick_index(bricks: [u16; 3], b: [u32; 3]) -> usize {
    let [nx, ny, _] = bricks.map(usize::from);
    b[0] as usize + nx * (b[1] as usize + ny * b[2] as usize)
}

/// Local index of point `(x, y, z)` in a brick (each below 8).
pub(crate) fn local_index(l: [u32; 3]) -> usize {
    (l[0] + BRICK_EDGE * (l[1] + BRICK_EDGE * l[2])) as usize
}

/// Linear voxel index `i + nx * (j + ny * k)` in a volume, below 2^30.
pub(crate) fn voxel_index(points: [u32; 3], p: [u32; 3]) -> u64 {
    let [nx, ny, _] = points.map(u64::from);
    u64::from(p[0]) + nx * (u64::from(p[1]) + ny * u64::from(p[2]))
}

/// The canonical slot of a brick's voxels when it is uniform.
pub(crate) fn uniform_slot(brick: &DenseBrick) -> Option<Slot> {
    let first = brick.voxel(0);
    let uniform =
        brick.dist.iter().all(|&d| d == first.dist) && brick.material.iter().all(|&m| m == first.material);
    if !uniform {
        return None;
    }
    if first == Voxel::AIR {
        Some(Slot::Air)
    } else if first.dist == -DIST_CLAMP {
        Some(Slot::Solid(first.material))
    } else {
        None
    }
}

impl VoxelField {
    /// A field whose every brick is uniform: `Solid(fill)`, or `Air` when `fill` is 0. Validates the volumes
    /// (`voxel_bad_volume`, `voxel_volumes_touch`, `voxel_too_many_volumes`). State term 0.
    pub fn new(volumes: &[VolumeSpec], fill: Material) -> Result<VoxelField, FieldError> {
        validate_volumes(volumes).map_err(|(_, error)| error)?;
        let slot = if fill.0 == 0 { Slot::Air } else { Slot::Solid(fill) }.pack();
        let slots = volumes
            .iter()
            .map(|s| vec![slot; s.bricks.iter().map(|&b| usize::from(b)).product()])
            .collect();
        Ok(VoxelField {
            specs: volumes.to_vec(),
            slots,
            pool: Vec::new(),
            free: Vec::new(),
            acc: 0,
        })
    }

    /// The volumes, ascending by id.
    pub fn volumes(&self) -> &[VolumeSpec] {
        &self.specs
    }

    pub(crate) fn volume_index(&self, id: VolumeId) -> Result<usize, FieldError> {
        self.specs
            .binary_search_by_key(&id, |s| s.id)
            .map_err(|_| FieldError::UnknownVolume(id))
    }

    /// The slot index of a brick coordinate, checked.
    fn brick_slot(&self, at: BrickCoord) -> Result<(usize, usize), FieldError> {
        let vi = self.volume_index(at.volume)?;
        let bricks = self.specs[vi].bricks;
        let b = [at.x, at.y, at.z].map(u32::from);
        if (0..3).any(|a| b[a] >= u32::from(bricks[a])) {
            return Err(FieldError::OutOfVolume);
        }
        Ok((vi, brick_index(bricks, b)))
    }

    pub(crate) fn view(&self, raw: u32) -> BrickView<'_> {
        match Slot::unpack(raw) {
            Slot::Air => BrickView::Air,
            Slot::Solid(m) => BrickView::Solid(m),
            Slot::Dense(i) => match self.pool.get(i as usize).and_then(|e| e.as_deref()) {
                Some(brick) => BrickView::Dense(brick),
                // Never reached: a dense slot always names a live pool entry.
                None => BrickView::Air,
            },
        }
    }

    /// One brick.
    pub fn brick(&self, at: BrickCoord) -> Result<BrickView<'_>, FieldError> {
        let (vi, si) = self.brick_slot(at)?;
        Ok(self.view(self.slots[vi][si]))
    }

    /// One voxel.
    pub fn voxel(&self, at: VoxelCoord) -> Result<Voxel, FieldError> {
        let vi = self.volume_index(at.volume)?;
        let spec = &self.specs[vi];
        let p = [at.x, at.y, at.z].map(u32::from);
        let n = spec.points();
        if (0..3).any(|a| p[a] >= n[a]) {
            return Err(FieldError::OutOfVolume);
        }
        let si = brick_index(spec.bricks, p.map(|c| c / BRICK_EDGE));
        Ok(self
            .view(self.slots[vi][si])
            .voxel(local_index(p.map(|c| c % BRICK_EDGE))))
    }

    /// Takes a free pool position (or a new one) for `brick`.
    pub(crate) fn alloc(&mut self, brick: Arc<DenseBrick>) -> u32 {
        match self.free.pop() {
            Some(i) => {
                self.pool[i as usize] = Some(brick);
                i
            }
            None => {
                // Pool positions stay below 2^30: a field holds at most 64 volumes of 2^21 bricks.
                let i = self.pool.len() as u32;
                self.pool.push(Some(brick));
                i
            }
        }
    }

    /// Releases a pool position.
    pub(crate) fn release(&mut self, i: u32) {
        self.pool[i as usize] = None;
        self.free.push(i);
    }

    /// Stores `brick` at slot `si` of volume `vi` canonically: uniform bricks become `Air` or `Solid`, others take
    /// the slot's pool position (or a new one).
    pub(crate) fn store(&mut self, vi: usize, si: usize, brick: Arc<DenseBrick>) {
        let old = Slot::unpack(self.slots[vi][si]);
        let new = match uniform_slot(&brick) {
            Some(slot) => {
                if let Slot::Dense(i) = old {
                    self.release(i);
                }
                slot
            }
            None => match old {
                Slot::Dense(i) => {
                    self.pool[i as usize] = Some(brick);
                    Slot::Dense(i)
                }
                Slot::Air | Slot::Solid(_) => Slot::Dense(self.alloc(brick)),
            },
        };
        self.slots[vi][si] = new.pack();
    }

    /// Replaces one brick (the cook and the editor; the sim uses `apply`). Refuses values that break spec 122 § 3
    /// rule 7 (`voxel_bad_value`), stores the brick canonically and updates the state term.
    pub fn write_brick(&mut self, at: BrickCoord, voxels: &[Voxel; BRICK_VOXELS]) -> Result<(), FieldError> {
        let (vi, si) = self.brick_slot(at)?;
        if voxels.iter().any(|v| !v.is_canonical()) {
            return Err(FieldError::BadValue);
        }
        let spec = self.specs[vi];
        let points = spec.points();
        let base = [at.x, at.y, at.z].map(|c| u32::from(c) * BRICK_EDGE);
        let mut acc = 0;
        let mut brick = DenseBrick::uniform(Voxel::AIR);
        {
            let old = self.view(self.slots[vi][si]);
            for z in 0..BRICK_EDGE {
                for y in 0..BRICK_EDGE {
                    for x in 0..BRICK_EDGE {
                        let li = local_index([x, y, z]);
                        let (was, now) = (old.voxel(li), voxels[li]);
                        if was != now {
                            let index = voxel_index(points, [base[0] + x, base[1] + y, base[2] + z]);
                            acc ^= term(spec.id, index, was) ^ term(spec.id, index, now);
                        }
                        brick.dist[li] = now.dist;
                        brick.material[li] = now.material;
                    }
                }
            }
        }
        self.acc ^= acc;
        self.store(vi, si, Arc::new(brick));
        Ok(())
    }

    /// The running state term, O(1): the XOR over every voxel of `term(now) ^ term(at creation)` (spec 122 § 8.2).
    /// 0 for a fresh field; a function of the current voxels only.
    pub fn state_term(&self) -> u64 {
        self.acc
    }

    /// Resident bytes after spec 122 § 14.1: 64 per volume, 4 per slot, 8 per pool entry (free ones included) and
    /// 4 per free-list entry, 1552 per dense brick (its 1536 bytes and the `Arc` header). A brick shared with a
    /// clone counts in each field that holds it.
    pub fn resident_bytes(&self) -> u64 {
        let slots: u64 = self.slots.iter().map(|s| s.len() as u64).sum();
        let dense = self.pool.iter().filter(|e| e.is_some()).count() as u64;
        self.specs.len() as u64 * VOLUME_BYTES
            + slots * SLOT_BYTES
            + self.pool.len() as u64 * POOL_ENTRY_BYTES
            + self.free.len() as u64 * FREE_ENTRY_BYTES
            + dense * (DENSE_BRICK_BYTES + ARC_HEADER_BYTES)
    }

    /// Air, solid and dense brick counts per volume, ascending by id.
    pub fn brick_counts(&self) -> Vec<(VolumeId, BrickCounts)> {
        self.specs
            .iter()
            .zip(&self.slots)
            .map(|(spec, slots)| {
                let mut c = BrickCounts::default();
                for &raw in slots {
                    match Slot::unpack(raw) {
                        Slot::Air => c.air += 1,
                        Slot::Solid(_) => c.solid += 1,
                        Slot::Dense(_) => c.dense += 1,
                    }
                }
                (spec.id, c)
            })
            .collect()
    }
}
