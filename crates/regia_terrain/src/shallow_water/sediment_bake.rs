// SPDX-License-Identifier: MPL-2.0
//! Explicit, bounded transfer of the visible bed into one terrain stroke.

use std::collections::BTreeSet;

use glam::IVec2;

use super::{MAX_SEDIMENT_OFFSET, SedimentLayer, ShallowWaterError, invalid};
use crate::brush::{Brush, BrushMode, StrokeRecord, StrokeSample, union_rect};
use crate::{
    DirtyRect, EDIT_CELL_SIZE, LayerStrokeUndo, StrokeUndo, Terrain, TerrainEditLayers, TerrainEdits,
    TerrainMap,
};

impl SedimentLayer {
    /// Applies this offset to the terrain as one undoable stroke, limited to `cap_m` per sample.
    /// Returns `None` when the overlap carries no relief. Each terrain sample takes its containing cell.
    ///
    /// # Errors
    /// Rejects caps outside `(0, MAX_SEDIMENT_OFFSET]` and patches larger than the undo budget before writing.
    pub fn bake(
        &self,
        terrain: &mut Terrain,
        edits: &mut TerrainEdits,
        cap_m: f32,
    ) -> Result<Option<StrokeUndo>, ShallowWaterError> {
        let _span = tracing::info_span!(target: "regia_terrain", "bake_shallow_sediment").entered();
        let Some(record) = self.bake_record(&terrain.map, cap_m)? else {
            return Ok(None);
        };
        let stroke = StrokeUndo::Height(record);
        stroke.restore(terrain, None, None, edits, false);
        Ok(Some(stroke))
    }

    /// Bakes into the active terrain layer. The composite and layer records form one undo entry.
    /// Returns `None` if no terrain sample changes.
    ///
    /// # Errors
    /// In addition to the limits of [`Self::bake`], refuses an unwritable layer or a composed
    /// height outside the cap. A refusal leaves the terrain, layer stack and edit history unchanged.
    pub fn bake_layered(
        &self,
        terrain: &mut Terrain,
        edits: &mut TerrainEdits,
        layers: &mut TerrainEditLayers,
        cap_m: f32,
    ) -> Result<Option<(StrokeUndo, LayerStrokeUndo)>, ShallowWaterError> {
        let _span = tracing::info_span!(target: "regia_terrain", "bake_layered_sediment").entered();
        let Some(mut record) = self.bake_record(&terrain.map, cap_m)? else {
            return Ok(None);
        };
        // Compose on a copy-on-write stack. The temporary map writes stay local until the
        // final heights pass the cap, so a refusal publishes no terrain or collider update.
        let mut staged = layers.clone();
        record.redo(&mut terrain.map);
        let layer = match staged.absorb_stroke(&mut record, &mut terrain.map) {
            Ok(layer) => layer,
            Err(error) => {
                record.undo(&mut terrain.map);
                return invalid(error.to_string());
            }
        };
        // Inverting and recomposing a translucent layer rounds a second time.
        if record
            .samples
            .iter()
            .any(|s| !s.after.is_finite() || (s.after - s.before).abs() > cap_m)
        {
            record.undo(&mut terrain.map);
            return invalid("the composed terrain would exceed cap_m");
        }
        if record.samples.iter().all(|s| s.before == s.after) {
            record.undo(&mut terrain.map);
            return Ok(None);
        }
        *layers = staged;
        edits.note(&terrain.map, &mut terrain.minmax, record.dirty, &record.tiles);
        Ok(Some((StrokeUndo::Height(record), layer)))
    }

    fn bake_record(
        &self,
        map: &TerrainMap,
        cap_m: f32,
    ) -> Result<Option<StrokeRecord<f32>>, ShallowWaterError> {
        if !(cap_m > 0.0 && cap_m <= MAX_SEDIMENT_OFFSET) {
            return invalid("cap_m must be positive and at most 0.1 m");
        }
        let [x0, z0, x1, z1] = self.window.world_bounds();
        let [u0, v0] = map.world_to_grid(x0, z0);
        let [u1, v1] = map.world_to_grid(x1, z1);
        let mut samples = Vec::new();
        let mut tiles = BTreeSet::new();
        let mut dirty = None;
        let cell = |v: f32, axis: usize| {
            let at = (f64::from(v) / f64::from(self.window.cell_size)).floor()
                - f64::from(self.window.origin[axis]);
            (0.0..f64::from(self.window.size))
                .contains(&at)
                .then_some(at as usize)
        };
        for row in v0.floor() as u32..(v1.ceil() as u32).saturating_add(1).min(map.height()) {
            for col in u0.floor() as u32..(u1.ceil() as u32).saturating_add(1).min(map.width()) {
                let [x, z] = map.sample_to_world(col, row);
                let (Some(i), Some(j)) = (cell(x, 0), cell(z, 1)) else {
                    continue;
                };
                let offset = self.cells[j * self.window.size as usize + i].offset;
                let before = map.height_at_sample(i64::from(col), i64::from(row));
                let mut after = before + offset.clamp(-cap_m, cap_m);
                // Rounding the addition away from the original can cross the requested bound by one ulp.
                if after - before > cap_m {
                    after = after.next_down();
                }
                if before - after > cap_m {
                    after = after.next_up();
                }
                if !after.is_finite() {
                    return invalid("nonfinite sediment offset");
                }
                if after == before {
                    continue;
                }
                if samples.len() >= crate::height_io::MAX_IMPORT_UNDO_SAMPLES {
                    return invalid("sediment bake exceeds the terrain undo limit");
                }
                samples.push(StrokeSample {
                    position: IVec2::new(col as i32, row as i32),
                    before,
                    after,
                });
                let one = DirtyRect {
                    col_start: col,
                    col_end: col + 1,
                    row_start: row,
                    row_end: row + 1,
                };
                dirty = Some(dirty.map_or(one, |r| union_rect(r, one)));
                tiles.insert((col / EDIT_CELL_SIZE, row / EDIT_CELL_SIZE));
            }
        }
        let Some(dirty) = dirty else {
            return Ok(None);
        };
        Ok(Some(StrokeRecord {
            brush: Brush {
                mode: BrushMode::Assign { value: 0.0 },
                ..Brush::default()
            },
            samples,
            dirty,
            tiles,
        }))
    }
}
