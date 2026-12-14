// SPDX-License-Identifier: MPL-2.0
//! CPU culling, CPU draw lists, sorted transparency and capped CPU particles for the browser
//! Low tier (spec 141 § 3, ADR-11410).
//!
//! WebGL2 has no compute and no indirect draws, so the passes that cull, sort and simulate on
//! the GPU on desktop run here instead (the substitutes [`super::PassFallback::CpuCulling`],
//! [`super::PassFallback::CpuDrawLists`], [`super::PassFallback::SortedTransparency`] and
//! [`super::PassFallback::CappedCpuParticles`] of the plan):
//!
//! - [`build_low_draw_list`] tests each draw's bounding sphere against the view frustum
//!   ([`crate::Frustum`], Gribb–Hartmann planes) and its cull distance, then orders the
//!   survivors: opaque before alpha-tested, grouped by pipeline, front to back inside a group
//!   (early depth rejection), and the blended draws (transparent and water together) back to
//!   front. Ties break on the item index, so a list is a pure function of its inputs. A draw
//!   whose bounds are not finite is never culled (it is counted in
//!   [`LowDrawList::unbounded`]): bad bounds must not make gameplay geometry vanish.
//! - [`LowParticlePool`] integrates particles on the CPU with the same implicit Euler step as
//!   the GPU update kernel (`dv/dt = g - drag·v`, exact at the terminal velocity for any step),
//!   so a particle the gameplay reads (a spawn position, a death event) is where the GPU would
//!   have put it. The pool holds at most its capacity: a spawn into a full pool overwrites the
//!   oldest particle, as the GPU ring does, and is counted in
//!   [`LowParticleStats::overwritten`]. Spawn and death counts stay exact, so the cap only ever
//!   reduces visual density.
//!
//! CPU morph targets use the existing reference [`crate::MorphTargets::apply`]; CPU skinning
//! is [`super::cpu_skin_positions`].

use std::collections::VecDeque;

use crate::Frustum;

/// What a draw is, which decides the list it goes to and its order there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LowDrawClass {
    /// Opaque surface (`fs_opaque`), drawn first.
    Opaque,
    /// Alpha-tested surface (`fs_masked`), after the opaque draws.
    Masked,
    /// Blended surface (`fs_transparent`), back to front with the water.
    Transparent,
    /// Forward water surface (`fs_water`), back to front with the transparent draws.
    Water,
}

impl LowDrawClass {
    fn is_blended(self) -> bool {
        matches!(self, Self::Transparent | Self::Water)
    }
}

/// One candidate draw: its world-space bounding sphere, class and pipeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LowDrawItem {
    /// World-space bounding sphere centre.
    pub center: [f32; 3],
    /// Bounding sphere radius (metres, >= 0).
    pub radius: f32,
    /// Class of the draw.
    pub class: LowDrawClass,
    /// Pipeline (shader variant + state) key: opaque draws are grouped by it.
    pub pipeline: u32,
    /// Farthest distance (eye to sphere surface, metres) at which the draw is kept; zero or not
    /// finite = no distance cull.
    pub cull_distance: f32,
}

/// The ordered draws of one view. Entries are indices into the item slice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LowDrawList {
    /// Opaque then alpha-tested draws, grouped by pipeline, front to back inside a group.
    pub opaque: Vec<u32>,
    /// Transparent and water draws, back to front.
    pub blended: Vec<u32>,
    /// Draws outside the frustum.
    pub frustum_culled: u32,
    /// Draws beyond their cull distance.
    pub distance_culled: u32,
    /// Draws kept because their bounds were not finite (a content bug worth reporting).
    pub unbounded: u32,
}

impl LowDrawList {
    /// Number of draws kept.
    #[must_use]
    pub fn draws(&self) -> usize {
        self.opaque.len() + self.blended.len()
    }

    fn clear(&mut self) {
        self.opaque.clear();
        self.blended.clear();
        self.frustum_culled = 0;
        self.distance_culled = 0;
        self.unbounded = 0;
    }
}

fn squared_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    d[0] * d[0] + d[1] * d[1] + d[2] * d[2]
}

/// Cull and order `items` for a view at `eye` with `frustum`, reusing `out`'s allocations.
pub fn build_low_draw_list(items: &[LowDrawItem], frustum: &Frustum, eye: [f32; 3], out: &mut LowDrawList) {
    let _span = tracing::trace_span!("web_low_draw_list", items = items.len()).entered();
    out.clear();
    // (sort key distance², index) per kept draw; the distance of an unbounded draw is +inf.
    let mut opaque: Vec<(u8, u32, f32, u32)> = Vec::new();
    let mut blended: Vec<(f32, u32)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Ok(index) = u32::try_from(index) else {
            break;
        };
        let bounded =
            item.center.iter().all(|c| c.is_finite()) && item.radius.is_finite() && item.radius >= 0.0;
        let distance2 = if bounded {
            if !frustum.intersects_sphere(item.center, item.radius) {
                out.frustum_culled += 1;
                continue;
            }
            let distance2 = squared_distance(item.center, eye);
            if item.cull_distance.is_finite() && item.cull_distance > 0.0 {
                let reach = item.cull_distance + item.radius;
                if distance2 > reach * reach {
                    out.distance_culled += 1;
                    continue;
                }
            }
            distance2
        } else {
            out.unbounded += 1;
            f32::INFINITY
        };
        if item.class.is_blended() {
            blended.push((distance2, index));
        } else {
            let class = u8::from(item.class == LowDrawClass::Masked);
            opaque.push((class, item.pipeline, distance2, index));
        }
    }
    opaque.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.total_cmp(&b.2))
            .then(a.3.cmp(&b.3))
    });
    blended.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    out.opaque.extend(opaque.iter().map(|d| d.3));
    out.blended.extend(blended.iter().map(|d| d.1));
}

/// One particle to add to a [`LowParticlePool`] (the CPU counterpart of a GPU spawn job).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LowParticleSpawn {
    /// World-space position.
    pub position: [f32; 3],
    /// Initial velocity (m/s).
    pub velocity: [f32; 3],
    /// Lifetime in seconds; a spawn with a lifetime that is not positive and finite is refused
    /// and counted in [`LowParticleStats::refused`].
    pub lifetime: f32,
    /// Size in metres.
    pub size: f32,
    /// Linear RGBA colour.
    pub color: [f32; 4],
}

/// The forces of one emitter's particles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LowParticleForces {
    /// World gravity (m/s²).
    pub gravity: [f32; 3],
    /// Linear drag (1/s, negative treated as zero).
    pub drag: f32,
    /// A particle below this height dies (`f32::NEG_INFINITY` disables the kill plane).
    pub kill_below_y: f32,
}

/// Why a particle left the pool through a death (overwrites are not deaths).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LowParticleDeathReason {
    /// Its age reached its lifetime.
    Expired,
    /// It fell below the kill plane.
    KillPlane,
}

/// A death the gameplay can read (the CPU counterpart of a GPU death event).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LowParticleDeath {
    /// Spawn sequence number of the particle (0 for the pool's first spawn).
    pub sequence: u64,
    /// Position at death.
    pub position: [f32; 3],
    /// Velocity at death.
    pub velocity: [f32; 3],
    /// Why it died.
    pub reason: LowParticleDeathReason,
}

/// One quad to draw, in back-to-front order from [`LowParticlePool::instances_back_to_front`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LowParticleInstance {
    /// World-space position.
    pub position: [f32; 3],
    /// Size in metres.
    pub size: f32,
    /// Linear RGBA colour.
    pub color: [f32; 4],
    /// Age over lifetime, in `0..1`.
    pub life: f32,
}

/// Exact counters of a pool since it was created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LowParticleStats {
    /// Spawns accepted (including the ones that later overwrote or were overwritten).
    pub spawned: u64,
    /// Spawns refused for a lifetime that is not positive and finite.
    pub refused: u64,
    /// Live particles dropped because a spawn arrived while the pool was full.
    pub overwritten: u64,
    /// Deaths (expired or below the kill plane).
    pub died: u64,
}

#[derive(Clone, Copy, Debug)]
struct Particle {
    sequence: u64,
    position: [f32; 3],
    velocity: [f32; 3],
    age: f32,
    lifetime: f32,
    size: f32,
    color: [f32; 4],
}

/// A capped CPU particle pool. Particles are kept in spawn order, so the oldest is the one a
/// full pool overwrites.
#[derive(Clone, Debug)]
pub struct LowParticlePool {
    capacity: usize,
    particles: VecDeque<Particle>,
    next_sequence: u64,
    stats: LowParticleStats,
}

impl LowParticlePool {
    /// A pool holding at most `capacity` live particles (zero keeps none: every spawn counts as
    /// overwritten at once).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            particles: VecDeque::with_capacity(capacity),
            next_sequence: 0,
            stats: LowParticleStats::default(),
        }
    }

    /// The cap.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Live particles.
    #[must_use]
    pub fn live(&self) -> usize {
        self.particles.len()
    }

    /// Counters since creation.
    #[must_use]
    pub fn stats(&self) -> LowParticleStats {
        self.stats
    }

    /// Add particles in order; when the pool is full each spawn overwrites the oldest particle.
    pub fn spawn(&mut self, spawns: &[LowParticleSpawn]) {
        for spawn in spawns {
            if !(spawn.lifetime.is_finite() && spawn.lifetime > 0.0) {
                self.stats.refused += 1;
                continue;
            }
            let sequence = self.next_sequence;
            self.next_sequence += 1;
            self.stats.spawned += 1;
            if self.capacity == 0 {
                self.stats.overwritten += 1;
                continue;
            }
            if self.particles.len() == self.capacity {
                self.particles.pop_front();
                self.stats.overwritten += 1;
            }
            self.particles.push_back(Particle {
                sequence,
                position: spawn.position,
                velocity: spawn.velocity,
                age: 0.0,
                lifetime: spawn.lifetime,
                size: spawn.size,
                color: spawn.color,
            });
        }
    }

    /// Advance every particle by `dt` seconds, appending each death to `deaths` in spawn order.
    ///
    /// Same order as the GPU update kernel: age first (a particle whose age reaches its lifetime
    /// dies where it is), then `v = (v + g·dt) / (1 + drag·dt)`, `p += v·dt`, then the kill plane.
    pub fn step(&mut self, dt: f32, forces: &LowParticleForces, deaths: &mut Vec<LowParticleDeath>) {
        let _span = tracing::trace_span!("web_low_particles", live = self.particles.len()).entered();
        let damping = 1.0 + forces.drag.max(0.0) * dt;
        let mut died = 0_u64;
        self.particles.retain_mut(|p| {
            p.age += dt;
            if p.age >= p.lifetime {
                deaths.push(LowParticleDeath {
                    sequence: p.sequence,
                    position: p.position,
                    velocity: p.velocity,
                    reason: LowParticleDeathReason::Expired,
                });
                died += 1;
                return false;
            }
            let (v, g) = (p.velocity, forces.gravity);
            p.velocity = [0, 1, 2].map(|c| (v[c] + g[c] * dt) / damping);
            let (x, v) = (p.position, p.velocity);
            p.position = [0, 1, 2].map(|c| x[c] + v[c] * dt);
            if p.position[1] < forces.kill_below_y {
                deaths.push(LowParticleDeath {
                    sequence: p.sequence,
                    position: p.position,
                    velocity: p.velocity,
                    reason: LowParticleDeathReason::KillPlane,
                });
                died += 1;
                return false;
            }
            true
        });
        self.stats.died += died;
    }

    /// The live particles as quads, farthest from `eye` first (ties: older first), into `out`.
    pub fn instances_back_to_front(&self, eye: [f32; 3], out: &mut Vec<LowParticleInstance>) {
        let _span = tracing::trace_span!("web_low_particle_sort", live = self.particles.len()).entered();
        out.clear();
        let mut order: Vec<(f32, u64, usize)> = self
            .particles
            .iter()
            .enumerate()
            .map(|(i, p)| (squared_distance(p.position, eye), p.sequence, i))
            .collect();
        order.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        out.extend(order.iter().filter_map(|&(_, _, i)| {
            let p = self.particles.get(i)?;
            Some(LowParticleInstance {
                position: p.position,
                size: p.size,
                color: p.color,
                life: (p.age / p.lifetime).clamp(0.0, 1.0),
            })
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::Vec3;
    use regia_core::glam::camera::rh::proj::directx::perspective;
    use regia_core::glam::camera::rh::view::look_at_mat4;

    /// Camera at the origin looking down -Z, 90° vertical field of view, near 0.1, far 100.
    fn view() -> Frustum {
        let view = look_at_mat4(Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0), Vec3::Y);
        let proj = perspective(90.0_f32.to_radians(), 1.0, 0.1, 100.0);
        Frustum::from_view_proj(&(proj * view))
    }

    fn item(z: f32, class: LowDrawClass, pipeline: u32) -> LowDrawItem {
        LowDrawItem {
            center: [0.0, 0.0, z],
            radius: 0.5,
            class,
            pipeline,
            cull_distance: 0.0,
        }
    }

    #[test]
    fn the_draw_list_culls_by_frustum_and_distance_and_orders_each_list() {
        use LowDrawClass::{Masked, Opaque, Transparent, Water};
        let items = [
            item(-10.0, Opaque, 2),     // 0
            item(-3.0, Opaque, 2),      // 1
            item(-5.0, Opaque, 1),      // 2
            item(-2.0, Masked, 0),      // 3: masked after every opaque, despite pipeline 0
            item(5.0, Opaque, 0),       // 4: behind the camera
            item(-4.0, Transparent, 0), // 5
            item(-8.0, Water, 7),       // 6
            item(-6.0, Transparent, 3), // 7
            LowDrawItem {
                center: [0.0, 0.0, -50.0],
                cull_distance: 20.0,
                ..item(0.0, Opaque, 0)
            }, // 8: beyond its cull distance
            LowDrawItem {
                center: [0.0, 0.0, -20.4],
                cull_distance: 20.0,
                ..item(0.0, Opaque, 0)
            }, // 9: its surface is inside the cull distance
            LowDrawItem {
                center: [40.0, 0.0, -5.0],
                ..item(0.0, Transparent, 0)
            }, // 10: far to the right
        ];
        let mut list = LowDrawList::default();
        build_low_draw_list(&items, &view(), [0.0; 3], &mut list);
        assert_eq!(list.opaque, vec![9, 2, 1, 0, 3]);
        assert_eq!(list.blended, vec![6, 7, 5]);
        assert_eq!(
            (list.frustum_culled, list.distance_culled, list.unbounded),
            (2, 1, 0)
        );
        assert_eq!(list.draws() + 3, items.len());

        // Rebuilding into the same list gives the same answer (no state leaks between views).
        build_low_draw_list(&items, &view(), [0.0; 3], &mut list);
        assert_eq!(list.opaque, vec![9, 2, 1, 0, 3]);
        assert_eq!(list.frustum_culled, 2);
    }

    #[test]
    fn unbounded_draws_are_kept_and_counted_never_culled() {
        let items = [
            LowDrawItem {
                center: [f32::NAN, 0.0, 0.0],
                ..item(0.0, LowDrawClass::Opaque, 0)
            },
            LowDrawItem {
                radius: f32::INFINITY,
                ..item(0.0, LowDrawClass::Transparent, 0)
            },
            LowDrawItem {
                radius: -1.0,
                ..item(-3.0, LowDrawClass::Opaque, 0)
            },
            item(-3.0, LowDrawClass::Opaque, 0),
            item(-3.0, LowDrawClass::Transparent, 0),
        ];
        let mut list = LowDrawList::default();
        build_low_draw_list(&items, &view(), [0.0; 3], &mut list);
        assert_eq!(list.unbounded, 3);
        // Unbounded opaque draws sort last (no early-z benefit claimed); unbounded blended first.
        assert_eq!(list.opaque, vec![3, 0, 2]);
        assert_eq!(list.blended, vec![1, 4]);
        assert_eq!(list.frustum_culled + list.distance_culled, 0);
    }

    #[test]
    fn equal_depths_order_by_item_index_whatever_the_input_order() {
        let a = [
            item(-3.0, LowDrawClass::Transparent, 0),
            item(-3.0, LowDrawClass::Transparent, 0),
            item(-3.0, LowDrawClass::Transparent, 0),
        ];
        let mut list = LowDrawList::default();
        build_low_draw_list(&a, &view(), [0.0; 3], &mut list);
        assert_eq!(list.blended, vec![0, 1, 2]);
    }

    const SPARK: LowParticleSpawn = LowParticleSpawn {
        position: [0.0, 10.0, 0.0],
        velocity: [1.0, 0.0, 0.0],
        lifetime: 100.0,
        size: 0.1,
        color: [1.0, 0.5, 0.25, 1.0],
    };

    #[test]
    fn the_cpu_step_matches_the_gpu_kernels_implicit_euler() {
        // Without drag the scheme is v_k = v_0 + k·g·dt and p_n = p_0 + dt·Σ_{k=1..n} v_k.
        let forces = LowParticleForces {
            gravity: [0.0, -10.0, 0.0],
            drag: 0.0,
            kill_below_y: f32::NEG_INFINITY,
        };
        let mut pool = LowParticlePool::new(4);
        pool.spawn(&[SPARK]);
        let mut deaths = Vec::new();
        let dt = 0.25_f32;
        let steps = 8;
        for _ in 0..steps {
            pool.step(dt, &forces, &mut deaths);
        }
        let n = steps as f32;
        let expected_y = 10.0 + dt * (-10.0 * dt) * n * (n + 1.0) / 2.0;
        let mut out = Vec::new();
        pool.instances_back_to_front([0.0; 3], &mut out);
        assert_eq!(out.len(), 1);
        assert!(
            (out[0].position[1] - expected_y).abs() < 1e-4,
            "{} vs {expected_y}",
            out[0].position[1]
        );
        assert!((out[0].position[0] - n * dt).abs() < 1e-5);
        assert!((out[0].life - n * dt / 100.0).abs() < 1e-6);

        // With drag the velocity settles exactly at the terminal velocity g / drag for any step.
        let forces = LowParticleForces {
            gravity: [0.0, -10.0, 0.0],
            drag: 2.0,
            kill_below_y: f32::NEG_INFINITY,
        };
        let mut pool = LowParticlePool::new(1);
        pool.spawn(&[LowParticleSpawn {
            velocity: [0.0, -5.0, 0.0],
            ..SPARK
        }]);
        for _ in 0..4 {
            pool.step(1.0, &forces, &mut deaths);
        }
        let mut a = Vec::new();
        pool.instances_back_to_front([0.0; 3], &mut a);
        // Starting at the terminal velocity -5, each 1 s step moves exactly -5 m.
        assert!(
            (a[0].position[1] - (10.0 - 20.0)).abs() < 1e-4,
            "{}",
            a[0].position[1]
        );
        assert!(deaths.is_empty());
    }

    #[test]
    fn a_full_pool_overwrites_the_oldest_and_counts_stay_exact() {
        let mut pool = LowParticlePool::new(4);
        let spawns: Vec<LowParticleSpawn> = (0..10)
            .map(|i| LowParticleSpawn {
                position: [0.0, 0.0, -(i as f32)],
                ..SPARK
            })
            .collect();
        pool.spawn(&spawns);
        assert_eq!(pool.live(), 4);
        let stats = pool.stats();
        assert_eq!(
            (stats.spawned, stats.overwritten, stats.died, stats.refused),
            (10, 6, 0, 0)
        );
        // The survivors are the four newest (z = -6..-9), drawn farthest first.
        let mut out = Vec::new();
        pool.instances_back_to_front([0.0; 3], &mut out);
        let z: Vec<f32> = out.iter().map(|p| p.position[2]).collect();
        assert_eq!(z, vec![-9.0, -8.0, -7.0, -6.0]);

        // A zero-capacity pool keeps nothing and still counts every spawn.
        let mut none = LowParticlePool::new(0);
        none.spawn(&spawns);
        assert_eq!(
            (none.live(), none.stats().spawned, none.stats().overwritten),
            (0, 10, 10)
        );
    }

    #[test]
    fn deaths_are_reported_once_each_with_their_reason_and_bad_lifetimes_are_refused() {
        let forces = LowParticleForces {
            gravity: [0.0, -10.0, 0.0],
            drag: 0.0,
            kill_below_y: 0.0,
        };
        let mut pool = LowParticlePool::new(8);
        pool.spawn(&[
            LowParticleSpawn {
                lifetime: 0.5,
                ..SPARK
            }, // expires after the second 0.25 s step
            SPARK, // falls through y = 0 after a while
            LowParticleSpawn {
                lifetime: 0.0,
                ..SPARK
            }, // refused
            LowParticleSpawn {
                lifetime: f32::NAN,
                ..SPARK
            }, // refused
        ]);
        assert_eq!(pool.stats().refused, 2);
        let mut deaths = Vec::new();
        for _ in 0..40 {
            pool.step(0.25, &forces, &mut deaths);
        }
        assert_eq!(deaths.len(), 2);
        assert_eq!(deaths[0].sequence, 0);
        assert_eq!(deaths[0].reason, LowParticleDeathReason::Expired);
        assert_eq!(deaths[0].position, [0.25, 10.0 - 10.0 * 0.25 * 0.25, 0.0]);
        assert_eq!(deaths[1].sequence, 1);
        assert_eq!(deaths[1].reason, LowParticleDeathReason::KillPlane);
        assert!(deaths[1].position[1] < 0.0);
        assert_eq!(pool.stats().died, 2);
        assert_eq!(pool.live(), 0);
    }

    #[test]
    fn two_runs_with_the_same_inputs_are_bit_identical() {
        let forces = LowParticleForces {
            gravity: [0.3, -9.81, 0.1],
            drag: 0.7,
            kill_below_y: -50.0,
        };
        let run = || {
            let mut pool = LowParticlePool::new(16);
            let mut deaths = Vec::new();
            let mut out = Vec::new();
            for frame in 0..30_u32 {
                let f = frame as f32;
                pool.spawn(&[LowParticleSpawn {
                    position: [f * 0.1, 2.0, -f],
                    velocity: [0.5, 3.0 + f * 0.01, -0.2],
                    lifetime: 1.0 + (frame % 5) as f32 * 0.3,
                    ..SPARK
                }]);
                pool.step(1.0 / 60.0, &forces, &mut deaths);
            }
            pool.instances_back_to_front([1.0, 2.0, 3.0], &mut out);
            let bits: Vec<u32> = out
                .iter()
                .flat_map(|p| p.position.iter().map(|c| c.to_bits()))
                .chain(deaths.iter().flat_map(|d| d.position.map(f32::to_bits)))
                .collect();
            (bits, pool.stats())
        };
        assert_eq!(run(), run());
    }
}
