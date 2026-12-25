// SPDX-License-Identifier: MPL-2.0
//! Service 2: batched spatial queries on `regia_phys_core::spatial::DetSpatial`.
//!
//! The batch holds the shape's nearest-object, nearest-enemy, radius, aim (cone) and sight
//! (segment) queries. A `DetSpatial` query takes `&mut self` (its candidate scratch and counters),
//! so the parallel run gives each lane its own grid, rebuilt from the same rows every tick; the
//! serial run builds one grid. The grid visits candidates in ascending slot order and `nearest`
//! breaks ties to the lowest slot, so every query's answer is independent of the lane it ran on.

use std::ops::ControlFlow;

use regia_phys_core::broadphase::{BroadBody, BroadphaseConfig};
use regia_phys_core::spatial::{DetSpatial, SpatialRow};

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// The kinds of query in a batch.
#[derive(Debug, Clone, Copy)]
enum Kind {
    NearestObject,
    NearestEnemy,
    Radius,
    Aim,
    Sight,
}

/// One query: who asks and what.
#[derive(Debug, Clone, Copy)]
struct Query {
    kind: Kind,
    origin: usize,
    target: usize,
}

/// A lane: its own grid and the queries it answers.
struct Lane {
    grid: DetSpatial,
    first: usize,
    count: usize,
}

/// The spatial workload.
pub struct Spatial {
    rows: Vec<SpatialRow>,
    queries: Vec<Query>,
    serial_grid: DetSpatial,
    lanes: Vec<Lane>,
    rng: Rng,
}

/// Team masks: bit 0 for side A, bit 1 for side B.
fn team_mask(slot: usize) -> u64 {
    1 << (slot % 2)
}

fn config() -> BroadphaseConfig {
    BroadphaseConfig {
        cell_size: 32.0,
        max_cells: 4096,
        ..BroadphaseConfig::default()
    }
}

impl Spatial {
    /// `shape.bodies` rows and the shape's query mix.
    ///
    /// # Errors
    ///
    /// When the grid rejects the rows.
    pub fn new(shape: &Shape, seed: u64) -> Result<Self, String> {
        let mut rng = Rng::new(seed ^ 0x02);
        let rows: Vec<SpatialRow> = (0..shape.bodies)
            .map(|slot| SpatialRow {
                slot,
                body: BroadBody::new(
                    [rng.range(-900.0, 900.0), 0.0, rng.range(-900.0, 900.0)],
                    rng.range(2.0, 6.0),
                    [-5.0, 25.0],
                ),
                group_mask: team_mask(slot),
                flags: 0,
            })
            .collect();
        let n = rows.len();
        let mut queries = Vec::new();
        for (kind, count) in [
            (Kind::NearestObject, shape.nearest_object),
            (Kind::NearestEnemy, shape.nearest_enemy),
            (Kind::Radius, shape.radius),
            (Kind::Aim, shape.aim),
            (Kind::Sight, shape.sight),
        ] {
            for _ in 0..count {
                queries.push(Query {
                    kind,
                    origin: rng.below(n),
                    target: rng.below(n),
                });
            }
        }
        let mut serial_grid = DetSpatial::new(config());
        serial_grid.build(&rows).map_err(|e| e.to_string())?;
        Ok(Spatial {
            rows,
            queries,
            serial_grid,
            lanes: Vec::new(),
            rng,
        })
    }

    /// Moves every row a little (the same for both copies: the generator is part of the state).
    fn advance(&mut self) {
        for row in &mut self.rows {
            row.body.pos[0] += self.rng.range(-1.5, 1.5);
            row.body.pos[2] += self.rng.range(-1.5, 1.5);
        }
    }
}

/// Answers one query against `grid` with the exact predicates on `rows`.
fn answer(grid: &mut DetSpatial, rows: &[SpatialRow], q: Query) -> u64 {
    let me = rows[q.origin].body;
    let dist2 = |slot: usize| {
        let p = rows[slot].body.pos;
        let dx = p[0] - me.pos[0];
        let dz = p[2] - me.pos[2];
        dx * dx + dz * dz
    };
    match q.kind {
        Kind::NearestObject | Kind::NearestEnemy => {
            let mask = match q.kind {
                Kind::NearestEnemy => team_mask(q.origin + 1),
                _ => u64::MAX,
            };
            let hit = grid.nearest(me, mask, 300.0, |slot| {
                if slot == q.origin {
                    f32::INFINITY
                } else {
                    dist2(slot)
                }
            });
            hit.map_or(u64::MAX, |s| s as u64)
        }
        Kind::Radius => {
            let r = 120.0f32;
            let mut count = 0u64;
            let mut first = u64::MAX;
            let _ = grid.within(me, r, u64::MAX, |slot| {
                let reach = r + rows[slot].body.radius;
                if slot != q.origin && dist2(slot) < reach * reach {
                    count += 1;
                    first = first.min(slot as u64);
                }
                ControlFlow::Continue(())
            });
            (count << 32) | (first & 0xffff_ffff)
        }
        Kind::Aim => {
            let t = rows[q.target].body.pos;
            let dir = [t[0] - me.pos[0], t[2] - me.pos[2]];
            let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt().max(1e-3);
            let dir = [dir[0] / len, dir[1] / len];
            let (cos_half, r) = (0.9f32, 400.0f32);
            let mut count = 0u64;
            let _ = grid.within_sector(me, dir, cos_half, r, team_mask(q.origin + 1), |slot| {
                let p = rows[slot].body.pos;
                let d = [p[0] - me.pos[0], p[2] - me.pos[2]];
                let d2 = d[0] * d[0] + d[1] * d[1];
                let reach = r + rows[slot].body.radius;
                if d2 < reach * reach && d[0] * dir[0] + d[1] * dir[1] >= cos_half * d2.sqrt() {
                    count += 1;
                }
                ControlFlow::Continue(())
            });
            count
        }
        Kind::Sight => {
            let to = rows[q.target].body.pos;
            let (ax, az) = (me.pos[0], me.pos[2]);
            let (bx, bz) = (to[0], to[2]);
            let (ex, ez) = (bx - ax, bz - az);
            let len2 = ex * ex + ez * ez;
            let hit = grid.first_along_segment(me, [bx, bz], 0.5, u64::MAX, |slot| {
                if slot == q.origin || slot == q.target {
                    return false;
                }
                let p = rows[slot].body.pos;
                let t = (((p[0] - ax) * ex + (p[2] - az) * ez) / len2).clamp(0.0, 1.0);
                let t = if t.is_nan() { 0.0 } else { t };
                let (cx, cz) = (ax + t * ex - p[0], az + t * ez - p[2]);
                let reach = 0.5 + rows[slot].body.radius;
                cx * cx + cz * cz < reach * reach
            });
            hit.map_or(u64::MAX, |s| s as u64)
        }
    }
}

impl Kernel for Spatial {
    fn items(&self) -> usize {
        self.queries.len()
    }

    fn step(&mut self, _tick: u32, exec: Exec) -> Result<Digest, String> {
        self.advance();
        let rows = &self.rows;
        let queries = &self.queries;
        let answers: Vec<u64> = match exec {
            Exec::Serial => {
                self.serial_grid.build(rows).map_err(|e| e.to_string())?;
                queries
                    .iter()
                    .map(|&q| answer(&mut self.serial_grid, rows, q))
                    .collect()
            }
            Exec::Parallel { chunk } => {
                // About one lane per worker: each lane pays a grid build.
                let chunk = chunk.max(1) * 4;
                let want = queries.len().div_ceil(chunk);
                while self.lanes.len() < want {
                    self.lanes.push(Lane {
                        grid: DetSpatial::new(config()),
                        first: 0,
                        count: 0,
                    });
                }
                for (i, lane) in self.lanes.iter_mut().enumerate().take(want) {
                    lane.first = i * chunk;
                    lane.count = chunk.min(queries.len() - lane.first);
                }
                let per_lane =
                    ordered_map(&mut self.lanes[..want], Exec::Parallel { chunk: 1 }, |_, lane| {
                        if lane.grid.build(rows).is_err() {
                            return Vec::new();
                        }
                        queries[lane.first..lane.first + lane.count]
                            .iter()
                            .map(|&q| answer(&mut lane.grid, rows, q))
                            .collect::<Vec<u64>>()
                    });
                per_lane.into_iter().flatten().collect()
            }
        };
        if answers.len() != queries.len() {
            return Err("a lane's grid rejected the rows".into());
        }
        let mut digest = Digest::default();
        for a in answers {
            digest.push(a);
        }
        Ok(digest)
    }
}
