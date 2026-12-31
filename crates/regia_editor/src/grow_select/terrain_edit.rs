// SPDX-License-Identifier: MPL-2.0
//! Group edits inside a terrain: a block of height samples with their materials, and painted
//! scatter. Both are planned as ordinary terrain strokes, so edit layers, saving and undo treat
//! them like brush work.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use regia_core::math::{IVec2, Vec3};
use regia_ecs::prelude::*;
use regia_terrain::brush::{StrokeRecord, StrokeSample, world_to_sample};
use regia_terrain::{
    Brush, BrushTarget, DirtyRect, EDIT_CELL_SIZE, MAX_PAINTED_INSTANCES, PaintedInstance, PaintedScatter,
    ScatterBrushMode, ScatterDelta, ScatterStroke, StrokeUndo, Terrain, TerrainMap,
};

use super::region::{GroupTransform, GrowAxis, GrowError};
use super::sources::weights_of;

/// No member at this sample.
const NONE: u32 = u32::MAX;
/// Relaxation passes over the ground a moved block leaves behind.
const RELAX_PASSES: u32 = 16;
/// How close to a whole sample counts as on it, in samples: hides the rounding of a turn.
const SNAP: f64 = 1e-4;

fn turn_axis(transform: &GroupTransform) -> Result<(), GrowError> {
    if transform.axis == GrowAxis::Y || transform.quarter_turns() == Some(0) {
        Ok(())
    } else {
        Err(GrowError::Transform(
            "terrain cells and painted scatter turn about `y` only".into(),
        ))
    }
}

/// What fills the sample a moved member left: a height, and the sample whose weights to take.
#[derive(Clone, Copy)]
struct Fill {
    height: f32,
    weights: u32,
}

/// The members of a terrain group, ready to be resampled.
pub(super) struct CellBlock {
    cells: Arc<Vec<u32>>,
    width: usize,
    height: usize,
    spacing: [f64; 2],
    /// Member index per terrain sample, [`NONE`] outside the group.
    slots: Vec<u32>,
    /// Inclusive member bounds: columns, then rows.
    bounds: [[i64; 2]; 2],
    /// The pivot's column and row.
    pivot: [i64; 2],
    /// Lowest member height: relief scales about it.
    low: f32,
    /// One per member; empty for a copy, which leaves its source alone.
    fill: Vec<Fill>,
}

impl CellBlock {
    /// Reads the group. `pivot` is rounded to the nearest sample.
    pub(super) fn new(
        world: &World,
        entity: Entity,
        cells: Arc<Vec<u32>>,
        pivot: &mut Vec3,
        copy: bool,
    ) -> Result<Self, GrowError> {
        let map = &world.get::<Terrain>(entity).ok_or(GrowError::Stale)?.map;
        let (width, height) = (map.width() as usize, map.height() as usize);
        let heights = map.heights();
        if cells.last().is_none_or(|&last| last as usize >= heights.len()) {
            return Err(GrowError::Stale);
        }
        let mut slots = vec![NONE; heights.len()];
        let mut bounds = [[i64::MAX, i64::MIN]; 2];
        let mut low = f32::INFINITY;
        for (n, &cell) in cells.iter().enumerate() {
            let cell = cell as usize;
            slots[cell] = n as u32;
            low = low.min(heights[cell]);
            for (range, at) in bounds.iter_mut().zip([cell % width, cell / width]) {
                *range = [range[0].min(at as i64), range[1].max(at as i64)];
            }
        }
        let [col, row] = map
            .world_to_grid(pivot.x, pivot.z)
            .map(|at| f64::from(at).round() as i64);
        let col = col.clamp(0, width as i64 - 1);
        let row = row.clamp(0, height as i64 - 1);
        let [x, z] = map.sample_to_world(col as u32, row as u32);
        *pivot = Vec3::new(x, pivot.y, z);
        let fill = if copy {
            Vec::new()
        } else {
            fill_hole(heights, width, height, &cells, &slots)
        };
        Ok(Self {
            cells,
            width,
            height,
            spacing: [f64::from(map.sample_spacing()), f64::from(map.sample_spacing_z())],
            slots,
            bounds,
            pivot: [col, row],
            low,
            fill,
        })
    }

    /// Rounds the horizontal movement to whole samples, so a plain move keeps every height bit.
    pub(super) fn round(&self, transform: &mut GroupTransform) {
        let whole = |meters: f32, spacing: f64| ((f64::from(meters) / spacing).round() * spacing) as f32;
        transform.translate.x = whole(transform.translate.x, self.spacing[0]);
        transform.translate.z = whole(transform.translate.z, self.spacing[1]);
    }

    fn is_member(&self, col: i64, row: i64) -> bool {
        col >= 0
            && row >= 0
            && (col as usize) < self.width
            && (row as usize) < self.height
            && self.slots[row as usize * self.width + col as usize] != NONE
    }

    /// The strokes that put the block at `transform`, and the samples it then covers. The terrain
    /// must be as it was in [`CellBlock::new`].
    pub(super) fn plan(
        &self,
        world: &World,
        entity: Entity,
        transform: &GroupTransform,
    ) -> Result<(Vec<StrokeUndo>, Vec<u32>), GrowError> {
        turn_axis(transform)?;
        let map = &world.get::<Terrain>(entity).ok_or(GrowError::Stale)?.map;
        if map.heights().len() != self.slots.len() || map.width() as usize != self.width {
            return Err(GrowError::Stale);
        }
        if transform.is_identity() {
            return Ok((Vec::new(), self.cells.as_ref().clone()));
        }
        let placed = self.placed(map.heights(), transform)?;
        if placed.is_empty() {
            return Err(GrowError::OutsideTerrain);
        }
        let after: Vec<u32> = placed.iter().map(|p| p.0).collect();
        // A sample the block still covers takes its new value, not the fill.
        let mut edits = placed;
        for (fill, &cell) in self.fill.iter().zip(self.cells.iter()) {
            if after.binary_search(&cell).is_err() {
                edits.push((cell, fill.height, fill.weights));
            }
        }
        edits.sort_unstable_by_key(|e| e.0);
        Ok((self.strokes(world, entity, map, &edits)?, after))
    }

    /// `(sample, height, sample to take the weights of)` for every sample the moved block covers,
    /// ascending.
    fn placed(&self, heights: &[f32], transform: &GroupTransform) -> Result<Vec<(u32, f32, u32)>, GrowError> {
        let (sin, cos) = transform.sin_cos();
        let scale = f64::from(transform.scale);
        let [sx, sz] = self.spacing;
        let shift = [
            (f64::from(transform.translate.x) / sx).round(),
            (f64::from(transform.translate.z) / sz).round(),
        ];
        let [pc, pr] = self.pivot.map(|p| p as f64);
        // Destination rectangle: the turned corners of the member bounds, one sample wider.
        let mut dest = [[f64::INFINITY, f64::NEG_INFINITY]; 2];
        for col in self.bounds[0] {
            for row in self.bounds[1] {
                let (x, z) = ((col as f64 - pc) * sx * scale, (row as f64 - pr) * sz * scale);
                let to = [
                    pc + (x * cos + z * sin) / sx + shift[0],
                    pr + (z * cos - x * sin) / sz + shift[1],
                ];
                for (range, at) in dest.iter_mut().zip(to) {
                    *range = [range[0].min(at), range[1].max(at)];
                }
            }
        }
        // A scale moves a member's half-cell border out by more than one sample.
        let pad = 1.0 + scale * (sx.max(sz) / sx.min(sz));
        let clip = |[lo, hi]: [f64; 2], count: usize| {
            let first = (lo - pad).floor().max(0.0);
            let last = (hi + pad).ceil().min(count as f64 - 1.0);
            // An empty range when the block left the terrain.
            if last < first {
                0..0
            } else {
                first as i64..last as i64 + 1
            }
        };
        let columns = clip(dest[0], self.width);
        let mut out = Vec::new();
        for row in clip(dest[1], self.height) {
            for col in columns.clone() {
                let x = (col as f64 - shift[0] - pc) * sx;
                let z = (row as f64 - shift[1] - pr) * sz;
                let u = snap(pc + (x * cos - z * sin) / (scale * sx));
                let v = snap(pr + (x * sin + z * cos) / (scale * sz));
                let (near_col, near_row) = (u.round() as i64, v.round() as i64);
                if !self.is_member(near_col, near_row) {
                    continue;
                }
                let source = near_row as usize * self.width + near_col as usize;
                let mut height = self.height_at(heights, u, v).unwrap_or(heights[source]);
                if transform.scale != 1.0 {
                    height = self.low + (height - self.low) * transform.scale;
                }
                if transform.translate.y != 0.0 {
                    height += transform.translate.y;
                }
                if !height.is_finite() {
                    return Err(GrowError::Transform(
                        "a height would leave the number range".into(),
                    ));
                }
                out.push((
                    (row as usize * self.width + col as usize) as u32,
                    height,
                    source as u32,
                ));
            }
        }
        Ok(out)
    }

    /// Bilinear height at column `u`, row `v` when every sample it reads is a member: a sample
    /// outside would pull the block's edge towards the old surroundings.
    fn height_at(&self, heights: &[f32], u: f64, v: f64) -> Option<f32> {
        let (c0, r0) = (u.floor(), v.floor());
        let (fu, fv) = (u - c0, v - r0);
        let mut sum = 0.0f64;
        for (dc, dr, weight) in [
            (0, 0, (1.0 - fu) * (1.0 - fv)),
            (1, 0, fu * (1.0 - fv)),
            (0, 1, (1.0 - fu) * fv),
            (1, 1, fu * fv),
        ] {
            if weight == 0.0 {
                continue;
            }
            let (col, row) = (c0 as i64 + dc, r0 as i64 + dr);
            if !self.is_member(col, row) {
                return None;
            }
            let height = heights[row as usize * self.width + col as usize];
            if weight == 1.0 {
                return Some(height);
            }
            sum += f64::from(height) * weight;
        }
        Some(sum as f32)
    }

    /// `edits` (ascending samples) as one height stroke and one stroke per changed weight layer.
    fn strokes(
        &self,
        world: &World,
        entity: Entity,
        map: &TerrainMap,
        edits: &[(u32, f32, u32)],
    ) -> Result<Vec<StrokeUndo>, GrowError> {
        let split = |cell: u32| {
            let cell = cell as usize;
            ((cell % self.width) as u32, (cell / self.width) as u32)
        };
        let mut dirty: Option<DirtyRect> = None;
        let mut samples = Vec::new();
        let mut tiles = BTreeSet::new();
        let weights = weights_of(world, entity, map);
        let mut painted: Vec<Vec<StrokeSample<u8>>> = weights
            .map(|w| (0..w.layers()).map(|_| Vec::new()).collect())
            .unwrap_or_default();
        for &(cell, after, from) in edits {
            let (col, row) = split(cell);
            let position = IVec2::new(col as i32, row as i32);
            let before = map.heights()[cell as usize];
            let mut changed = before.to_bits() != after.to_bits();
            if changed {
                samples.push(StrokeSample {
                    position,
                    before,
                    after,
                });
                tiles.insert((col / EDIT_CELL_SIZE, row / EDIT_CELL_SIZE));
            }
            if let Some(weights) = weights
                && from != cell
            {
                let (from_col, from_row) = split(from);
                for (layer, samples) in painted.iter_mut().enumerate() {
                    let before = weights.get(layer as u32, col, row);
                    let after = weights.get(layer as u32, from_col, from_row);
                    if before != after {
                        changed = true;
                        samples.push(StrokeSample {
                            position,
                            before,
                            after,
                        });
                    }
                }
            }
            if changed {
                grow_rect(&mut dirty, col, row);
            }
        }
        let Some(dirty) = dirty else {
            return Ok(Vec::new());
        };
        let mut strokes = Vec::new();
        if !samples.is_empty() {
            strokes.push(StrokeUndo::Height(StrokeRecord {
                brush: Brush::default(),
                samples,
                dirty,
                tiles,
            }));
        }
        for (layer, samples) in painted.into_iter().enumerate() {
            if !samples.is_empty() {
                strokes.push(StrokeUndo::LayerWeight {
                    layer,
                    record: StrokeRecord {
                        brush: Brush {
                            target: BrushTarget::LayerWeight { layer },
                            ..Brush::default()
                        },
                        samples,
                        dirty,
                        tiles: BTreeSet::new(),
                    },
                });
            }
        }
        Ok(strokes)
    }
}

fn snap(at: f64) -> f64 {
    let whole = at.round();
    if (at - whole).abs() < SNAP { whole } else { at }
}

fn grow_rect(rect: &mut Option<DirtyRect>, col: u32, row: u32) {
    let r = rect.get_or_insert(DirtyRect {
        col_start: col,
        col_end: col + 1,
        row_start: row,
        row_end: row + 1,
    });
    r.col_start = r.col_start.min(col);
    r.col_end = r.col_end.max(col + 1);
    r.row_start = r.row_start.min(row);
    r.row_end = r.row_end.max(row + 1);
}

/// The four grid neighbors of `cell`: north, west, east, south, `None` past the edge.
fn four(cell: usize, width: usize, height: usize) -> [Option<usize>; 4] {
    let (col, row) = (cell % width, cell / width);
    [
        (row > 0).then(|| cell - width),
        (col > 0).then(|| cell - 1),
        (col + 1 < width).then(|| cell + 1),
        (row + 1 < height).then(|| cell + width),
    ]
}

/// The ground under a moved block, from the ground around it: filled inward ring by ring with the
/// mean of the filled neighbors, then relaxed. A block that is the whole terrain leaves it as is.
fn fill_hole(heights: &[f32], width: usize, height: usize, cells: &[u32], slots: &[u32]) -> Vec<Fill> {
    let _span = tracing::info_span!(target: "regia_editor", "grow_region.fill").entered();
    let mut fill: Vec<Fill> = cells
        .iter()
        .map(|&cell| Fill {
            height: heights[cell as usize],
            weights: cell,
        })
        .collect();
    let mut filled = vec![false; cells.len()];
    let near = |cell: u32| four(cell as usize, width, height).into_iter().flatten();
    let mut ring: Vec<u32> = cells
        .iter()
        .copied()
        .filter(|&cell| near(cell).any(|n| slots[n] == NONE))
        .collect();
    if ring.is_empty() {
        return fill;
    }
    while !ring.is_empty() {
        // Every value of a ring is read before the ring is marked, so the order within it does
        // not matter.
        let values: Vec<Fill> = ring
            .iter()
            .map(|&cell| {
                let (mut sum, mut count, mut weights) = (0.0f64, 0u32, None);
                for n in near(cell) {
                    let (height, from) = match slots[n] {
                        NONE => (heights[n], n as u32),
                        slot if filled[slot as usize] => {
                            let f = fill[slot as usize];
                            (f.height, f.weights)
                        }
                        _ => continue,
                    };
                    sum += f64::from(height);
                    count += 1;
                    weights.get_or_insert(from);
                }
                Fill {
                    height: (sum / f64::from(count.max(1))) as f32,
                    weights: weights.unwrap_or(cell),
                }
            })
            .collect();
        let mut next = BTreeSet::new();
        for (&cell, value) in ring.iter().zip(values) {
            let slot = slots[cell as usize] as usize;
            fill[slot] = value;
            filled[slot] = true;
        }
        for &cell in &ring {
            next.extend(
                near(cell)
                    .filter(|&n| slots[n] != NONE && !filled[slots[n] as usize])
                    .map(|n| n as u32),
            );
        }
        ring = next.into_iter().collect();
    }
    // Members cut off from the outside by the terrain's border alone cannot exist: every connected
    // part of the group either touches a sample outside it or is the whole terrain.
    for _ in 0..RELAX_PASSES {
        let relaxed: Vec<f32> = cells
            .iter()
            .map(|&cell| {
                let (mut sum, mut count) = (0.0f64, 0u32);
                for n in near(cell) {
                    sum += f64::from(match slots[n] {
                        NONE => heights[n],
                        slot => fill[slot as usize].height,
                    });
                    count += 1;
                }
                (sum / f64::from(count.max(1))) as f32
            })
            .collect();
        for (fill, height) in fill.iter_mut().zip(relaxed) {
            fill.height = height;
        }
    }
    fill
}

/// The members of a painted group and the ids their moved versions get.
pub(super) struct PaintedBlock {
    class: String,
    meshes: Vec<String>,
    /// Members, ascending by id; `mesh` indexes [`PaintedBlock::meshes`].
    members: Vec<PaintedInstance>,
    /// One id per member. The painter names an instance after the spot it chose, and skips a spot
    /// whose id its tile already holds; a moved instance that kept its id could block or double a
    /// later stroke.
    fresh: Vec<u64>,
    copy: bool,
}

impl PaintedBlock {
    pub(super) fn new(
        store: &PaintedScatter,
        class: &str,
        ids: &[u64],
        copy: bool,
    ) -> Result<Self, GrowError> {
        if copy && store.len() + ids.len() > MAX_PAINTED_INSTANCES {
            return Err(GrowError::Full(format!(
                "the copy would leave more than {MAX_PAINTED_INSTANCES} painted instances"
            )));
        }
        let mut taken = HashSet::new();
        let mut meshes: Vec<String> = Vec::new();
        let mut members = Vec::with_capacity(ids.len());
        for instance in store.instances(class) {
            taken.insert(instance.id);
            if ids.binary_search(&instance.id).is_err() {
                continue;
            }
            let path = store.mesh_path(class, instance).ok_or(GrowError::Stale)?;
            let mesh = match meshes.iter().position(|m| m == path) {
                Some(mesh) => mesh,
                None => {
                    meshes.push(path.to_owned());
                    meshes.len() - 1
                }
            };
            members.push(PaintedInstance {
                mesh: mesh as u16,
                ..*instance
            });
        }
        if members.len() != ids.len() {
            return Err(GrowError::Stale);
        }
        members.sort_unstable_by_key(|i| i.id);
        let fresh = members.iter().map(|i| fresh_id(i.id, &mut taken)).collect();
        Ok(Self {
            class: class.to_owned(),
            meshes,
            members,
            fresh,
            copy,
        })
    }

    /// The members' ids before the gesture, ascending.
    pub(super) fn old_ids(&self) -> Arc<Vec<u64>> {
        Arc::new(self.members.iter().map(|i| i.id).collect())
    }

    /// The moved members' (or the copies') ids, ascending.
    pub(super) fn new_ids(&self) -> Arc<Vec<u64>> {
        let mut ids = self.fresh.clone();
        ids.sort_unstable();
        Arc::new(ids)
    }

    /// The stroke that puts the group at `transform`, seated on `map`; `None` when nothing moves.
    pub(super) fn plan(
        &self,
        map: &TerrainMap,
        pivot: Vec3,
        transform: &GroupTransform,
    ) -> Result<Option<StrokeUndo>, GrowError> {
        turn_axis(transform)?;
        if transform.translate.y != 0.0 {
            return Err(GrowError::Transform(
                "painted scatter stays on the ground: translate y must be 0".into(),
            ));
        }
        if transform.is_identity() {
            return Ok(None);
        }
        let (min, max) = (map.world_min(), map.world_max());
        let turned = transform.quarter_turns() != Some(0);
        let mut dirty = None;
        let mut tiles = BTreeSet::new();
        let mut added = Vec::with_capacity(self.members.len());
        for (member, &id) in self.members.iter().zip(&self.fresh) {
            let from = Vec3::from_array(member.position);
            let to = transform.apply(pivot, from);
            let mut moved = PaintedInstance { id, ..*member };
            if (to.x, to.z) != (from.x, from.z) {
                if !(min[0]..=max[0]).contains(&to.x) || !(min[1]..=max[1]).contains(&to.z) {
                    return Err(GrowError::OutsideTerrain);
                }
                moved.position = [to.x, map.sample_bilinear(to.x, to.z), to.z];
                moved.normal = map.normal_at(to.x, to.z);
            }
            if turned {
                moved.yaw = (member.yaw + transform.degrees.to_radians()).rem_euclid(std::f32::consts::TAU);
            }
            moved.scale = member.scale * transform.scale;
            if !moved.scale.is_finite() || moved.scale <= 0.0 {
                return Err(GrowError::Transform(
                    "a member would leave the number range".into(),
                ));
            }
            for [x, _, z] in [member.position, moved.position] {
                let at = world_to_sample(map, x, z);
                let col = (at.x.max(0.0) as u32).min(map.width() - 1);
                let row = (at.y.max(0.0) as u32).min(map.height() - 1);
                grow_rect(&mut dirty, col, row);
                tiles.insert((col / EDIT_CELL_SIZE, row / EDIT_CELL_SIZE));
            }
            added.push(moved);
        }
        let Some(dirty) = dirty else {
            return Ok(None);
        };
        let delta = |instances: Vec<PaintedInstance>| {
            vec![ScatterDelta {
                class: self.class.clone(),
                meshes: self.meshes.clone(),
                instances,
            }]
        };
        Ok(Some(StrokeUndo::Scatter(ScatterStroke {
            mode: ScatterBrushMode::Paint,
            added: delta(added),
            removed: if self.copy {
                Vec::new()
            } else {
                delta(self.members.clone())
            },
            brush: Brush::default(),
            dirty,
            tiles,
        })))
    }
}

/// An id that is not in `taken` (and now is), the same for the same input.
fn fresh_id(id: u64, taken: &mut HashSet<u64>) -> u64 {
    let mut state = id;
    loop {
        // SplitMix64: the state visits every value, so the walk always reaches a free id.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        if taken.insert(z) {
            return z;
        }
    }
}
