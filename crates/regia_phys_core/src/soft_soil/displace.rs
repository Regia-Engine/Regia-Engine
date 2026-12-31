// SPDX-License-Identifier: BSD-3-Clause
// Portions ported from Project Chrono (https://github.com/projectchrono/chrono, commit
// bfb9e63c403b021bb2acc23bc8c80eba4cdc3b56), src/chrono_vehicle/terrain/SCMTerrain.h and
// src/chrono_vehicle/terrain/SCMTerrain.cpp, BSD-3-Clause license.
// Copyright (c) 2016, Project Chrono Development Team
// All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification, are permitted
// provided that the following conditions are met:
//
//  - Redistributions of source code must retain the above copyright notice, this list of conditions
//    and the following disclaimer.
//  - Redistributions in binary form must reproduce the above copyright notice, this list of
//    conditions and the following disclaimer in the documentation and/or other materials provided
//    with the distribution.
//  - Neither the name of the copyright holder nor the names of its contributors may be used to
//    endorse or promote products derived from this software without specific prior written
//    permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR
// IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
// FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR
// CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
// DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER
// IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT
// OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//
//
// ADR-16973. Mark: adapt. Ported: the bulldozing stage of SCMLoader::ComputeInternalForces: the soil
// pressed down in a contact patch is raised on the ring of nodes around the patch, and raised soil
// then erodes until no step between neighbors is steeper than the erosion angle. Changed: no flow
// factor, so the raised volume equals the sunk volume; soil that finds no room under a footprint
// waits and spreads until it does; erosion runs on a list of disturbed nodes as an exchange between
// two neighbors that keeps their sum, a few rounds per step, instead of a fixed number of sweeps over
// the patch border.

//! Side displacement: soil pressed out of a rut goes to its borders and slides to the bulldozing
//! angle. Every move takes from one cell what it gives to another, so the soil volume is kept.

use crate::det_math::DetMath;
use crate::float::{det_max, det_min};

use super::contact::{Cand, Scratch, SoilStepReport, cover, ensure};
use super::grid::{
    Cursor, MAX_INDEX, SoilGrid, SoilSurface, cell_key, key_cell, local_of, sample_height, tile_of,
};

/// The four neighbors of a cell, as index offsets.
const NEIGHBORS: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
/// Waiting soil spreads between two cells while they differ by more than this height, in meters.
const WAIT_STEP: f32 = 1.0e-7;
/// Soil slides between two cells while their step exceeds the limit by more than this, in meters.
const SLIDE_STEP: f32 = 1.0e-5;
/// Waiting soil is laid down under a footprint only into more room than this, in meters.
const MIN_ROOM: f32 = 1.0e-6;
/// The share of the difference in waiting soil that one visit moves between two cells.
const WAIT_SHARE: f32 = 0.25;

impl SoilGrid {
    /// Move the soil pressed down in this step to the borders of its patches, then let disturbed
    /// soil slide.
    pub(super) fn displace<M: DetMath + ?Sized, S: SoilSurface + ?Sized>(
        &mut self,
        s: &mut Scratch,
        math: &M,
        surface: &S,
        report: &mut SoilStepReport,
    ) {
        self.deposit(s);
        let step_limit = self.config.cell_size * DetMath::tan(math, self.config.params.bulldozing_angle);
        self.relax(s, step_limit, surface, report);
    }

    /// Raise the ring of free cells around each patch by the soil the patch pressed down, in equal
    /// shares. Under a footprint a cell rises only as far as the footprint leaves room; the rest
    /// waits on the cell. A patch with no ring keeps the soil waiting on its own cells.
    fn deposit(&mut self, s: &mut Scratch) {
        s.boundary.clear();
        ensure(&mut s.boundary, 4 * s.contacts.len());
        let mut cursor = Cursor::new();
        for contact in &s.contacts {
            for (dx, dz) in NEIGHBORS {
                let key = cell_key(contact.ix + dx, contact.iz + dz);
                let free = s.contacts.binary_search_by_key(&key, |c| c.key).is_err();
                if free && self.find(&mut cursor, tile_of(key)).is_some() {
                    s.boundary.push((contact.patch, key));
                }
            }
        }
        s.boundary.sort_unstable();
        s.boundary.dedup();
        for &(patch, _) in &s.boundary {
            s.patches[patch as usize].boundary += 1;
        }
        s.seeds.clear();
        ensure(
            &mut s.seeds,
            s.boundary.len() + s.contacts.len() + s.released.len(),
        );
        for &(patch, key) in &s.boundary {
            let patch = s.patches[patch as usize];
            if patch.moved <= 0.0 {
                continue;
            }
            let Some(slot) = self.find(&mut cursor, tile_of(key)) else {
                continue;
            };
            let share = patch.moved / patch.boundary as f32;
            let soil = &mut self.tiles[slot as usize].cells[local_of(key)];
            let laid = match cover(&s.cands, key) {
                Some(ceil) => det_min(share, det_max(ceil - soil.height(), 0.0)),
                None => share,
            };
            soil.fill += laid;
            soil.pending += share - laid;
            s.seeds.push(key);
        }
        for contact in &s.contacts {
            if s.patches[contact.patch as usize].boundary == 0 && contact.dplastic > 0.0 {
                let soil = &mut self.tiles[contact.slot as usize].cells[local_of(contact.key)];
                soil.pending += contact.dplastic / soil.normal.y;
                s.seeds.push(contact.key);
            }
        }
        // A cell a footprint has just left may now stand steeper than the soil holds.
        s.seeds.extend_from_slice(&s.released);
    }

    /// Run the sliding rounds over the disturbed cells and keep those still moving for the next step.
    fn relax<S: SoilSurface + ?Sized>(
        &mut self,
        s: &mut Scratch,
        step_limit: f32,
        surface: &S,
        report: &mut SoilStepReport,
    ) {
        // The list leaves the grid for the rounds so the tiles can be changed while it is walked.
        let mut active = core::mem::take(&mut self.active);
        let wanted = active.len() + s.seeds.len();
        ensure(&mut active, wanted);
        active.extend_from_slice(&s.seeds);
        active.sort_unstable();
        active.dedup();
        // Tiles with sliding cells count as used, so building a tile below never evicts one of them.
        let mut cursor = Cursor::new();
        for &key in &active {
            if let Some(slot) = self.find(&mut cursor, tile_of(key)) {
                self.tiles[slot as usize].last_touch = self.tick;
            }
        }
        for _ in 0..self.config.relax_rounds {
            s.next.clear();
            ensure(&mut s.next, 5 * active.len());
            for &key in &active {
                self.relax_cell(key, &s.cands, step_limit, surface, report, &mut s.next);
            }
            core::mem::swap(&mut active, &mut s.next);
            active.sort_unstable();
            active.dedup();
        }
        active.truncate(self.config.max_active as usize);
        self.active = active;
    }

    /// One visit of a disturbed cell: lay down its waiting soil, then exchange with each neighbor.
    /// Every cell the visit changes, and the cell itself while it still has work, goes on `next`.
    fn relax_cell<S: SoilSurface + ?Sized>(
        &mut self,
        key: u64,
        cands: &[Cand],
        step_limit: f32,
        surface: &S,
        report: &mut SoilStepReport,
        next: &mut Vec<u64>,
    ) {
        let mut cursor = Cursor::new();
        // A cell whose tile was evicted has nothing left to slide.
        let Some(slot) = self.find(&mut cursor, tile_of(key)) else {
            return;
        };
        let cell = self.config.cell_size;
        let tick = self.tick;
        let local = local_of(key);
        // The cell is worked on as a copy and written back at the end. Its tile is marked as used
        // first, so no tile built during the visit takes its slot.
        self.tiles[slot as usize].last_touch = tick;
        let mut here = self.tiles[slot as usize].cells[local];
        let here_ceil = cover(cands, key);
        let mut changed = false;
        let mut blocked = false;

        if here.pending > 0.0 {
            let room = here_ceil.map_or(f32::INFINITY, |ceil| ceil - here.height());
            if room > MIN_ROOM {
                let laid = det_min(here.pending, room);
                here.fill += laid;
                here.pending -= laid;
                changed = true;
            }
        }

        let (ix, iz) = key_cell(key);
        for (dx, dz) in NEIGHBORS {
            let (nx, nz) = (ix + dx, iz + dz);
            // The tile that starts at `MAX_INDEX` crosses the index range, so soil stops before it.
            if !(-MAX_INDEX..MAX_INDEX).contains(&nx) || !(-MAX_INDEX..MAX_INDEX).contains(&nz) {
                continue;
            }
            let there_key = cell_key(nx, nz);
            let there_tile = tile_of(there_key);
            let there_slot = if let Some(found) = self.find(&mut cursor, there_tile) {
                found
            } else {
                // Undisturbed ground no tile holds yet: its tile is built only when soil would move
                // onto it or off it. When the tile budget is full of tiles in use, the neighbor acts
                // as a wall.
                let ground = sample_height(surface, nx as f32 * cell, nz as f32 * cell);
                let step = here.height() - ground;
                let excess = step.abs() - det_max(step_limit, (here.base - ground).abs());
                let wanted = here.pending > WAIT_STEP || excess > SLIDE_STEP;
                if !wanted {
                    continue;
                }
                let (made, created, evicted) = self.find_or_create(surface, there_tile);
                report.tiles_created += u32::from(created);
                report.tiles_evicted += u32::from(evicted);
                // An eviction may have reused the slot the cursor remembers.
                cursor = Cursor::new();
                let Some(made) = made else { continue };
                made
            };
            let there_local = local_of(there_key);
            let mut there = self.tiles[there_slot as usize].cells[there_local];
            let there_ceil = cover(cands, there_key);
            let mut moved = false;

            // Waiting soil evens out between neighbors, so it reaches a cell with room.
            let waiting = here.pending - there.pending;
            if waiting.abs() > WAIT_STEP {
                let part = WAIT_SHARE * waiting;
                here.pending -= part;
                there.pending += part;
                moved = true;
            }

            // Soil slides down a step steeper than the soil holds; a step the undisturbed ground
            // already had is left alone. A footprint closer than one cell size above either cell
            // holds the pair still, and soil sliding under a footprint stops at the footprint.
            let (here_top, there_top) = (here.height(), there.height());
            let step = here_top - there_top;
            let excess = step.abs() - det_max(step_limit, (here.base - there.base).abs());
            if excess > SLIDE_STEP {
                let here_room = here_ceil.map_or(f32::INFINITY, |ceil| ceil - here_top);
                let there_room = there_ceil.map_or(f32::INFINITY, |ceil| ceil - there_top);
                if here_room < cell || there_room < cell {
                    blocked = true;
                } else {
                    let low_room = if step > 0.0 { there_room } else { here_room };
                    let part = det_min(0.5 * excess, low_room);
                    let downhill = if step > 0.0 { part } else { -part };
                    here.fill -= downhill;
                    there.fill += downhill;
                    moved = true;
                }
            }

            if moved {
                let tile = &mut self.tiles[there_slot as usize];
                tile.cells[there_local] = there;
                tile.last_touch = tick;
                next.push(there_key);
                changed = true;
            }
        }

        self.tiles[slot as usize].cells[local] = here;
        if changed || blocked || here.pending > 0.0 {
            next.push(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::soft_soil::{FlatSurface, Footprint, SoilGrid, SoilGridConfig, SoilParams};
    use crate::{DetMath, PinnedLibm, Vec3};

    const CELL: f32 = 0.05;

    fn grid(max_tiles: u32) -> SoilGrid {
        SoilGrid::new(SoilGridConfig {
            cell_size: CELL,
            max_tiles,
            ..SoilGridConfig::new(SoilParams::DRY_SAND)
        })
        .expect("valid")
    }

    fn square(y: f32) -> Footprint {
        let corners = [[-0.2, -0.2], [0.2, -0.2], [0.2, 0.2], [-0.2, 0.2]];
        Footprint::plate(1, Vec3::new(0.0, y, 0.0), Vec3::X, Vec3::Y, &corners).expect("convex")
    }

    #[test]
    fn pressed_soil_goes_to_the_ring_and_keeps_volume() {
        let mut grid = grid(1024);
        let mut out = Vec::new();
        grid.step(
            &PinnedLibm,
            &FlatSurface(0.0),
            1.0 / 60.0,
            &[square(-0.03)],
            &mut out,
        )
        .expect("valid step");
        let volume = grid.volume();
        assert!(volume.sunk > 1.0e-3, "{volume:?}");
        assert!(
            (volume.raised + volume.pending - volume.sunk).abs() < 1.0e-6 * volume.sunk,
            "{volume:?}"
        );
        // The plate covers cells -4..=4; the ring around it took the soil.
        assert!(grid.cell(5, 0).expect("ring").height() > 0.0);
        assert!(grid.cell(0, 0).expect("under the plate").height() < -0.02);
        assert_eq!(grid.cell(0, 0).expect("under the plate").fill, 0.0);
    }

    #[test]
    fn a_free_pit_slumps_to_the_angle() {
        let mut grid = grid(1024);
        let mut out = Vec::new();
        grid.step(
            &PinnedLibm,
            &FlatSurface(0.0),
            1.0 / 60.0,
            &[square(-0.08)],
            &mut out,
        )
        .expect("valid step");
        for _ in 0..600 {
            grid.step(&PinnedLibm, &FlatSurface(0.0), 1.0 / 60.0, &[], &mut out)
                .expect("valid step");
        }
        let limit = CELL * PinnedLibm.tan(SoilParams::DRY_SAND.bulldozing_angle);
        let mut pairs = 0;
        for iz in -20..20 {
            for ix in -20..20 {
                let Some(here) = grid.cell(ix, iz) else { continue };
                for (nx, nz) in [(ix + 1, iz), (ix, iz + 1)] {
                    let Some(there) = grid.cell(nx, nz) else { continue };
                    let step = (here.height() - there.height()).abs();
                    assert!(
                        step <= limit * 1.01 + 2.0e-5,
                        "step {step} at ({ix}, {iz}), limit {limit}"
                    );
                    pairs += 1;
                }
            }
        }
        assert!(pairs > 500);
        let volume = grid.volume();
        assert!(
            (volume.raised + volume.pending - volume.sunk).abs() < 1.0e-4 * volume.sunk,
            "{volume:?}"
        );
    }

    #[test]
    fn a_full_budget_walls_the_soil_in() {
        // One tile and a plate inside it: the ring is in the tile, the slide stops at its edge.
        let mut grid = grid(1);
        let corners = [[-0.1, -0.1], [0.1, -0.1], [0.1, 0.1], [-0.1, 0.1]];
        let plate =
            Footprint::plate(1, Vec3::new(0.4, -0.1, 0.4), Vec3::X, Vec3::Y, &corners).expect("convex");
        let mut out = Vec::new();
        let mut dropped = 0;
        let pressed = [plate];
        for n in 0..300 {
            let list: &[Footprint] = if n == 0 { &pressed } else { &[] };
            let report = grid
                .step(&PinnedLibm, &FlatSurface(0.0), 1.0 / 60.0, list, &mut out)
                .expect("valid step");
            dropped += report.cells_dropped;
        }
        assert_eq!(grid.tile_count(), 1);
        assert_eq!(dropped, 0);
        let volume = grid.volume();
        assert!(
            (volume.raised + volume.pending - volume.sunk).abs() < 1.0e-4 * volume.sunk,
            "{volume:?}"
        );
    }
}
