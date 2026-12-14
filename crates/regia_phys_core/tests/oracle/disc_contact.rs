// SPDX-License-Identifier: MPL-2.0
//! Test-only reference oracle for the disc push and the crush test of a partner game.
//!
//! Never public API. `tests/compat_contract/disc_contact.rs` (C13) runs
//! `regia_phys_core::collide::response::DiscPushSolver` with `DiscPushParams::compat_fixture()`
//! against these functions and compares positions, velocities and records bit for bit.
//!
//! The pair pass and the slide helpers are the game's own code with the game's state reduced to
//! the fields the pure part reads ([`OracleEntity`]). Damage, wear, building smashes, team rules and
//! the bay entry rule are the game's; the bay entry and rollout rule is reduced to one flag
//! ([`OracleEntity::enters`]) because it only ever skips a pair. The tuning constants are fixture
//! values.
//!
//! # Edits made to the copy
//!
//! The arithmetic, the branch order and the statement order of both functions are the game's. The
//! text differs as follows:
//!
//! - **State.** The game's entity row is [`OracleEntity`]: the position, velocity, class, entity id,
//!   foot flag (the game's flag or its foot-character stem), airborne flag and spawn protection
//!   (`fresh` = protection ticks above zero) are fields; the mobile-anchor and waiting-for-driver
//!   predicates are the `anchor` and `parked` flags; the static-debris predicate is
//!   [`OracleClass::Debris`]; the covered-passage query is `underground`; a settled chunk that came
//!   from a building is `tall_chunk`; the per-class radius table is the stored `radius`.
//! - **Inputs.** The collider list is every entry of the slice in slice order: the game's collider
//!   filter (class, occupancy, projectile, seat rider and climber exclusions) is the caller's.
//! - **Removed.** Impact damage, wear scrapes, building smashes, the damage trace and the after-pass
//!   calls; the friendly-smash test and the building smash push; in the crush test the death and
//!   health filters, the spawn-protection and seat filters on foot characters, and the damage
//!   application. The bay entry test (`rolling || may_enter`) is `enters` on the hull.
//! - **Added.** One [`OraclePair`] per pushed pair, written after the bay entry test and before the
//!   separation, with the midpoint of the centers read before the push; the crush test returns
//!   `(hull, foot, speed)` instead of applying damage, and its side rule is the `spares` callback.
//! - **Renamed.** Game names became generic ones; `math::sqrt` is the local `sqrt` (bare
//!   `libm::sqrtf`); the crush speed helper is inlined (`(vx * vx + vz * vz).sqrt()`, std).
//! - **Reformatted** to this repository's rustfmt settings.

/// Band below a body's center (m). Fixture value.
const BODY_BAND_BELOW_M: f32 = 4.0;
/// Band above a body's center (m). Fixture value.
const BODY_BAND_ABOVE_M: f32 = 6.0;
/// Band above a tall body's center (m). Fixture value.
const BUILDING_BAND_ABOVE_M: f32 = 40.0;
/// Airborne clearance against a moving body (m). Fixture value.
const AIRBORNE_CLEAR_UNIT_M: f32 = 3.5;
/// Airborne clearance against a fixed body (m). Fixture value.
const AIRBORNE_CLEAR_STATIC_M: f32 = 12.0;
/// Slide keep. Fixture value.
const HULL_SLIDE_KEEP: f32 = 0.6;
/// Rebound off a fixed side. Fixture value.
const HULL_STATIC_RESTITUTION: f32 = 0.25;
/// Rebound threshold (m/s). Fixture value.
const HULL_BOUNCE_MIN_M_S: f32 = 3.0;
/// Hull-hull exchange restitution. Fixture value.
const HULL_HULL_RESTITUTION: f32 = 0.5;
/// Pair speed ceiling (m/s). Fixture value.
const HULL_PAIR_SPEED_CEIL_M_S: f32 = 100.0;
/// Crush speed (m/s). Fixture value.
const CRUSH_SPEED_M_S: f32 = 2.0;
/// Crush height gap (m). Fixture value.
const LAYER_GAP_M: f32 = 6.0;
/// Foot capsule radius (m). Fixture value.
const FOOT_CAPSULE_RADIUS_M: f32 = 0.35;

/// The class of an oracle entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleClass {
    /// A vehicle or a foot character.
    Unit,
    /// A building.
    Building,
    /// A settled chunk or wreck (static debris).
    Debris,
}

/// The fields of a game entity the pure part reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OracleEntity {
    /// Entity id.
    pub entity_id: u32,
    /// Class.
    pub class: OracleClass,
    /// A foot character.
    pub is_foot: bool,
    /// A mobile anchor.
    pub anchor: bool,
    /// A hull waiting for its driver.
    pub parked: bool,
    /// In the air.
    pub airborne: bool,
    /// Spawn protection still running.
    pub fresh: bool,
    /// A hull that a building lets in (bay entry or rollout): the pair is skipped.
    pub enters: bool,
    /// Stands in a covered passage.
    pub underground: bool,
    /// A chunk that came from a building and settled (fills the tall band).
    pub tall_chunk: bool,
    /// Position.
    pub position: [f32; 3],
    /// Velocity.
    pub velocity: [f32; 3],
    /// Disc radius.
    pub radius: f32,
}

impl OracleEntity {
    fn is_static_debris(&self) -> bool {
        self.class == OracleClass::Debris
    }
}

/// One pushed pair as the oracle saw it: slice indices, normal from `ia` to `ib`, the midpoint of
/// the centers before the push, the overlap and the closing speed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OraclePair {
    /// Index of the first body.
    pub ia: usize,
    /// Index of the second body.
    pub ib: usize,
    /// Normal `x`.
    pub nx: f32,
    /// Normal `z`.
    pub nz: f32,
    /// Midpoint before the push.
    pub point: [f32; 3],
    /// Overlap.
    pub overlap: f32,
    /// Closing speed (may be negative).
    pub closing: f32,
}

fn sqrt(x: f32) -> f32 {
    libm::sqrtf(x)
}

fn body_band(entity: &OracleEntity) -> [f32; 2] {
    let y = entity.position[1];
    let building = entity.class == OracleClass::Building || entity.tall_chunk;
    let above = if building {
        BUILDING_BAND_ABOVE_M
    } else {
        BODY_BAND_ABOVE_M
    };
    [y - BODY_BAND_BELOW_M, y + above]
}

fn bodies_on_different_floors(
    a_underground: bool,
    a_band: [f32; 2],
    b_underground: bool,
    b_band: [f32; 2],
) -> bool {
    (a_underground || b_underground) && (a_band[1] < b_band[0] || b_band[1] < a_band[0])
}

fn hull_slide_tangent(v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, bias: f32) {
    if blocked > 0.0 {
        hull_slide(v, nx, nz, blocked, bias);
    }
}

fn hull_slide(v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, bias: f32) {
    let (tx, tz) = (-nz, nx);
    let along = v[0] * tx + v[2] * tz;
    let sign = if along.abs() > 0.05 { along.signum() } else { bias };
    let kept = HULL_SLIDE_KEEP * blocked;
    let target = sign * sqrt(along * along + kept * kept);
    let delta = target - along;
    v[0] += tx * delta;
    v[2] += tz * delta;
}

/// The game's pair pass over `entities` (every entry a collider, in pass order). Returns the
/// pushed pairs in pass order.
#[allow(clippy::too_many_lines)]
#[expect(
    clippy::disallowed_methods,
    reason = "the reference copy keeps its std float max calls as written"
)]
pub fn resolve_entity_collisions(entities: &mut [OracleEntity]) -> Vec<OraclePair> {
    let mut pairs = Vec::new();
    let colliders: Vec<usize> = (0..entities.len()).collect();
    let radius = |e: &OracleEntity| e.radius;
    let layers: Vec<(bool, [f32; 2])> = colliders
        .iter()
        .map(|&i| {
            let e = &entities[i];
            (e.underground, body_band(e))
        })
        .collect();
    let mut discs: Vec<[f32; 3]> = colliders
        .iter()
        .map(|&i| {
            let e = &entities[i];
            let p = e.position;
            [p[0], p[2], radius(e)]
        })
        .collect();
    for a_pos in 0..colliders.len() {
        for b_pos in (a_pos + 1)..colliders.len() {
            {
                let (da, db) = (discs[a_pos], discs[b_pos]);
                let (dx, dz) = (db[0] - da[0], db[1] - da[1]);
                let dist_sq = dx * dx + dz * dz;
                let min_dist = da[2] + db[2];
                if dist_sq >= min_dist * min_dist {
                    continue;
                }
            }
            let (ia, ib) = (colliders[a_pos], colliders[b_pos]);
            let a_wreck = entities[ia].is_static_debris();
            let b_wreck = entities[ib].is_static_debris();
            let a_building = entities[ia].class == OracleClass::Building;
            let b_building = entities[ib].class == OracleClass::Building;
            let a_anchor = entities[ia].anchor;
            let b_anchor = entities[ib].anchor;
            let a_parked = entities[ia].parked;
            let b_parked = entities[ib].parked;
            let a_structure = a_building || a_wreck;
            let b_structure = b_building || b_wreck;
            if (a_structure || a_parked) && (b_structure || b_parked) {
                continue;
            }
            if a_anchor && b_anchor {
                continue;
            }
            let a_static = a_structure || (a_parked && !b_anchor) || (a_anchor && !b_structure);
            let b_static = b_structure || (b_parked && !a_anchor) || (b_anchor && !a_structure);
            if a_static && b_static {
                continue;
            }
            let (a_under, a_band) = layers[a_pos];
            let (b_under, b_band) = layers[b_pos];
            if bodies_on_different_floors(a_under, a_band, b_under, b_band) {
                continue;
            }
            let a_foot = entities[ia].is_foot;
            let b_foot = entities[ib].is_foot;
            if a_foot || b_foot {
                let (pa, pb) = (&entities[ia], &entities[ib]);
                if pa.airborne || pb.airborne {
                    let dy = (pa.position[1] - pb.position[1]).abs();
                    let clear = if a_static || b_static {
                        AIRBORNE_CLEAR_STATIC_M
                    } else {
                        AIRBORNE_CLEAR_UNIT_M
                    };
                    if dy > clear {
                        continue;
                    }
                }
            }
            let fresh = |e: &OracleEntity| e.fresh;
            if (a_foot && fresh(&entities[ia]) && entities[ib].parked)
                || (b_foot && fresh(&entities[ib]) && entities[ia].parked)
            {
                continue;
            }
            if (a_foot && b_building) || (b_foot && a_building) {
                continue;
            }
            if (a_foot && b_anchor) || (b_foot && a_anchor) {
                continue;
            }
            let pa = entities[ia].position;
            let pb = entities[ib].position;
            let (dx, dz) = (pb[0] - pa[0], pb[2] - pa[2]);
            let dist_sq = dx * dx + dz * dz;
            let min_dist = radius(&entities[ia]) + radius(&entities[ib]);
            if dist_sq >= min_dist * min_dist {
                continue;
            }
            let dist = sqrt(dist_sq);
            let (nx, nz) = if dist > 1e-4 {
                (dx / dist, dz / dist)
            } else {
                (1.0, 0.0)
            };
            let overlap = min_dist - dist;

            let va = entities[ia].velocity;
            let vb = entities[ib].velocity;
            let closing = (va[0] - vb[0]) * nx + (va[2] - vb[2]) * nz;

            let a_hull = !a_static && !a_foot && entities[ia].class == OracleClass::Unit;
            let b_hull = !b_static && !b_foot && entities[ib].class == OracleClass::Unit;
            if a_building && b_hull {
                if entities[ib].enters {
                    continue;
                }
            } else if b_building && a_hull && entities[ia].enters {
                continue;
            }

            pairs.push(OraclePair {
                ia,
                ib,
                nx,
                nz,
                point: [
                    (pa[0] + pb[0]) * 0.5,
                    (pa[1] + pb[1]) * 0.5,
                    (pa[2] + pb[2]) * 0.5,
                ],
                overlap,
                closing,
            });

            let (push_a, push_b) = match (a_static, b_static) {
                (true, false) => (0.0, overlap),
                (false, true) => (overlap, 0.0),
                _ => (overlap * 0.5, overlap * 0.5),
            };
            if push_a > 0.0 {
                let p = &mut entities[ia].position;
                p[0] -= nx * push_a;
                p[2] -= nz * push_a;
                (discs[a_pos][0], discs[a_pos][1]) = (p[0], p[2]);
            }
            if push_b > 0.0 {
                let p = &mut entities[ib].position;
                p[0] += nx * push_b;
                p[2] += nz * push_b;
                (discs[b_pos][0], discs[b_pos][1]) = (p[0], p[2]);
            }

            if closing > 0.0 {
                let hull_pair = a_hull && b_hull;
                let bias = if (entities[ia].entity_id ^ entities[ib].entity_id) & 1 == 0 {
                    1.0
                } else {
                    -1.0
                };
                let (vel_a, vel_b) = (entities[ia].velocity, entities[ib].velocity);
                let toward_a = (vel_a[0] * nx + vel_a[2] * nz).max(0.0);
                let toward_b = (-(vel_b[0] * nx + vel_b[2] * nz)).max(0.0);
                if hull_pair && !a_static && !b_static {
                    let jn = 0.5 * (1.0 + HULL_HULL_RESTITUTION) * closing;
                    {
                        let v = &mut entities[ia].velocity;
                        v[0] -= nx * jn;
                        v[2] -= nz * jn;
                        hull_slide_tangent(v, nx, nz, toward_a, bias);
                    }
                    {
                        let v = &mut entities[ib].velocity;
                        v[0] += nx * jn;
                        v[2] += nz * jn;
                        hull_slide_tangent(v, nx, nz, toward_b, -bias);
                    }
                    for k in [ia, ib] {
                        let v = &mut entities[k].velocity;
                        let sp = sqrt(v[0] * v[0] + v[2] * v[2]);
                        if sp > HULL_PAIR_SPEED_CEIL_M_S {
                            let f = HULL_PAIR_SPEED_CEIL_M_S / sp;
                            v[0] *= f;
                            v[2] *= f;
                        }
                    }
                } else {
                    if !a_static {
                        let v = &mut entities[ia].velocity;
                        let toward = v[0] * nx + v[2] * nz;
                        if toward > 0.0 {
                            v[0] -= nx * toward;
                            v[2] -= nz * toward;
                            if hull_pair {
                                hull_slide(v, nx, nz, toward, bias);
                            }
                            if a_hull && b_static && toward > HULL_BOUNCE_MIN_M_S {
                                v[0] -= nx * toward * HULL_STATIC_RESTITUTION;
                                v[2] -= nz * toward * HULL_STATIC_RESTITUTION;
                            }
                        }
                    }
                    if !b_static {
                        let v = &mut entities[ib].velocity;
                        let toward = v[0] * nx + v[2] * nz;
                        if toward < 0.0 {
                            v[0] -= nx * toward;
                            v[2] -= nz * toward;
                            if hull_pair {
                                hull_slide(v, nx, nz, -toward, -bias);
                            }
                            if b_hull && a_static && -toward > HULL_BOUNCE_MIN_M_S {
                                v[0] += nx * -toward * HULL_STATIC_RESTITUTION;
                                v[2] += nz * -toward * HULL_STATIC_RESTITUTION;
                            }
                        }
                    }
                }
            }
        }
    }
    pairs
}

/// The game's crush test: for each foot character (entity order) the first moving hull (entity
/// order) that runs it over, as `(hull index, foot index, hull speed)`. `spares(hull, foot)` is the
/// game's side rule (an AI hull spares its own side).
#[expect(
    clippy::disallowed_methods,
    reason = "the reference copy keeps its std float sqrt call as written"
)]
pub fn crush_feet(
    entities: &[OracleEntity],
    spares: &mut dyn FnMut(&OracleEntity, &OracleEntity) -> bool,
) -> Vec<(usize, usize, f32)> {
    let hulls: Vec<(usize, [f32; 3], f32, f32)> = entities
        .iter()
        .enumerate()
        .filter(|(_, e)| e.class == OracleClass::Unit && !e.is_foot)
        .filter_map(|(i, e)| {
            let v = e.velocity;
            let speed = (v[0] * v[0] + v[2] * v[2]).sqrt();
            if speed <= CRUSH_SPEED_M_S {
                return None;
            }
            Some((i, e.position, e.radius, speed))
        })
        .collect();
    let mut out = Vec::new();
    if hulls.is_empty() {
        return out;
    }
    let feet: Vec<(usize, u32, [f32; 3])> = entities
        .iter()
        .enumerate()
        .filter(|(_, e)| e.is_foot)
        .map(|(index, e)| (index, e.entity_id, e.position))
        .collect();
    for (index, foot_id, pos) in feet {
        let hit = hulls.iter().find(|(hi, hull_pos, radius, _)| {
            if spares(&entities[*hi], &entities[index]) {
                return false;
            }
            let dx = pos[0] - hull_pos[0];
            let dz = pos[2] - hull_pos[2];
            let reach = radius + FOOT_CAPSULE_RADIUS_M;
            (pos[1] - hull_pos[1]).abs() <= LAYER_GAP_M && dx * dx + dz * dz <= reach * reach && foot_id != 0
        });
        if let Some(&(hi, _, _, speed)) = hit {
            out.push((hi, index, speed));
        }
    }
    out
}
