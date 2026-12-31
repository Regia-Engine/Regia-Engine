// SPDX-License-Identifier: MPL-2.0
//! The trample field in the app (spec 141 § 6.4, § 7, ADR-11174): [`GrassTrample`] (a resource
//! holding the CPU [`TrampleField`]), [`update_grass_trample`] (each frame: re-centre on the camera,
//! stamp every elapsed simulation tick from the foliage pushers, hand the frame to the grass
//! layer) and [`GrassTramplePlugin`].
//!
//! Pushers are the foliage run time's (`FoliagePushers`, filled by `regia_framework`'s automatic
//! pushers, plus the synthetic ones of `foliage.push`); every pusher stamps, also those over the
//! tier's pusher budget (spec 141 § 6.8). The ticks are the foliage clock's. Without pushers
//! nothing is stamped and the grass draws as before.

use regia_app::prelude::*;
use regia_render::Camera;
use regia_render::foliage_dynamics::blowdown::FoliageForceSources;
use regia_render::foliage_dynamics::config::FoliageConfig;
use regia_render::foliage_dynamics::contact::{FoliagePusher, FoliagePushers, FoliageSyntheticPushers};
use regia_render::foliage_dynamics::probe::FoliagePassProbe;
use regia_render::foliage_dynamics::system::{
    FoliageClock, prepare_foliage_blowdown, update_foliage_dynamics,
};
use regia_scene::GlobalTransform;
use regia_scene::wind_field::WindField;

use super::blade_response::{BladeFront, GRASS_MAX_FRONTS};
use super::trample::{
    TRAMPLE_MAX_AGE_TICKS, TrampleCapsule, TrampleField, TrampleFrame, TramplePusher, TrampleRecovery,
    TrampleWindow,
};

/// Ticks a frame stamps at most (a longer gap stamps its last ticks only, as the foliage run
/// time drops ticks).
pub const TRAMPLE_MAX_TICKS_PER_FRAME: u32 = 8;

/// Pushers stamped per tick at most (the rest are counted in `dropped_pushers`).
pub const TRAMPLE_MAX_PUSHERS: usize = 256;

/// The system set of [`update_grass_trample`] (`PostUpdate`, before the foliage run time, which
/// consumes the frame's pushers).
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GrassTrampleSet;

/// A ground height query: world `x`, `z` → the ground height, if known.
pub type GroundQuery = std::sync::Arc<dyn Fn(f32, f32) -> Option<f32> + Send + Sync>;

/// What the grass layer takes from the field each frame (the GPU mirror's work list).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GrassTrampleUpload {
    /// The field's frame record (scroll, rebase, clear, stamps).
    pub frame: TrampleFrame,
    /// Texels per side.
    pub side: u32,
    /// Texel size, metres.
    pub texel_m: f32,
    /// The epoch the texels are relative to.
    pub epoch: u64,
    /// The frame's time in ticks relative to the epoch (the tick minus one plus the fraction).
    pub now_ticks: f32,
    /// The previous frame's time in ticks relative to the epoch (motion vectors).
    pub prev_ticks: f32,
    /// Ticks per second.
    pub hz: f32,
    /// The trample classes (`config/foliage.ron` order), `crushed` included.
    pub classes: Vec<(String, TrampleRecovery)>,
    /// The gust fronts in flight (times relative to the epoch, seconds).
    pub fronts: Vec<BladeFront>,
}

impl GrassTrampleUpload {
    /// Folds a later frame in (the layer missed a frame): stamps append, clears and rebases add up,
    /// the clock and classes take the later frame's.
    pub fn absorb(&mut self, later: Self) {
        let mut frame = std::mem::take(&mut self.frame);
        frame.cleared |= later.frame.cleared;
        frame.rebase_ticks += later.frame.rebase_ticks;
        if later.frame.cleared {
            frame.restamps.clear();
            frame.stamps.clear();
        }
        frame.restamps.extend(later.frame.restamps);
        frame.stamps.extend(later.frame.stamps);
        if later.frame.old_window.is_none() {
            frame.old_window = None;
        }
        frame.window = later.frame.window;
        *self = Self { frame, ..later };
    }

    /// The crushed class (the `crushed` row, else the spec default).
    #[must_use]
    pub fn crushed(&self) -> TrampleRecovery {
        self.classes
            .iter()
            .find(|(n, _)| n == "crushed")
            .map_or(TrampleRecovery::CRUSHED, |(_, c)| *c)
    }
}

/// The trample field resource (see the module docs).
#[derive(Resource)]
pub struct GrassTrample {
    /// The field.
    pub field: TrampleField,
    /// Stamp at all (`false`: the field keeps what it has and the grass draws it).
    pub enabled: bool,
    classes: Vec<(String, TrampleRecovery)>,
    hz: f32,
    last_tick: Option<u64>,
    own_tick: u64,
    prev_ticks: f32,
    ground: Option<GroundQuery>,
    dropped_pushers: u64,
    last_frame: Option<TrampleFrame>,
}

impl std::fmt::Debug for GrassTrample {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrassTrample")
            .field("window", &self.field.window())
            .field("enabled", &self.enabled)
            .field("classes", &self.classes)
            .field("hz", &self.hz)
            .finish_non_exhaustive()
    }
}

impl Default for GrassTrample {
    fn default() -> Self {
        Self::from_config(&FoliageConfig::default(), "desktop_high")
    }
}

impl GrassTrample {
    /// A field sized by `config`'s tier `tier` (its `trample_texels` and `trample_texel_m`; the
    /// `desktop_high` row when the tier is unknown) with `config`'s trample classes, at 60 Hz.
    #[must_use]
    pub fn from_config(config: &FoliageConfig, tier: &str) -> Self {
        let budget = config
            .budget(tier)
            .or_else(|| config.budget("desktop_high"))
            .map_or((512, 0.125), |b| (b.trample_texels, b.trample_texel_m));
        let mut classes: Vec<(String, TrampleRecovery)> = config
            .trample_classes
            .iter()
            .map(|c| (c.name.clone(), TrampleRecovery::new(c.hold_s, c.recovery_s)))
            .collect();
        if !classes.iter().any(|(n, _)| n == "crushed") {
            classes.push(("crushed".to_owned(), TrampleRecovery::CRUSHED));
        }
        let longest = classes.iter().map(|(_, c)| c.total_s()).fold(0.0f32, f32::max);
        let hz = 60.0;
        Self {
            field: TrampleField::new(budget.0.max(1), budget.1, longest, hz),
            enabled: budget.0 > 0,
            classes,
            hz,
            last_tick: None,
            own_tick: 0,
            prev_ticks: 0.0,
            ground: None,
            dropped_pushers: 0,
            last_frame: None,
        }
    }

    /// The trample classes, `crushed` last unless the config names it.
    #[must_use]
    pub fn classes(&self) -> &[(String, TrampleRecovery)] {
        &self.classes
    }

    /// The class named `name`.
    #[must_use]
    pub fn class(&self, name: &str) -> Option<TrampleRecovery> {
        self.classes.iter().find(|(n, _)| n == name).map(|(_, c)| *c)
    }

    /// Ticks per second the field was last stamped at.
    #[must_use]
    pub fn hz(&self) -> f32 {
        self.hz
    }

    /// The last tick stamped.
    #[must_use]
    pub fn last_tick(&self) -> Option<u64> {
        self.last_tick
    }

    /// Pushers dropped over [`TRAMPLE_MAX_PUSHERS`] since the field was made.
    #[must_use]
    pub fn dropped_pushers(&self) -> u64 {
        self.dropped_pushers
    }

    /// Sets the ground query (a capsule stamps only within the reach above the ground; without a
    /// query every capsule counts as on the ground).
    pub fn set_ground(&mut self, ground: Option<GroundQuery>) {
        self.ground = ground;
    }

    /// Clears the field (`foliage.clear_trample`).
    pub fn clear(&mut self) {
        self.field.clear();
    }

    /// The last frame's record (the stamps it applied), for the agent and tests.
    #[must_use]
    pub fn last_frame(&self) -> Option<&TrampleFrame> {
        self.last_frame.as_ref()
    }

    fn pusher(&self, p: &FoliagePusher) -> TramplePusher {
        let center = p.center;
        let low = p
            .capsules
            .iter()
            .map(|c| c.a.y.min(c.b.y) - c.radius)
            .fold(f32::INFINITY, f32::min);
        let ground_y = self
            .ground
            .as_ref()
            .and_then(|g| g(center.x, center.z))
            .filter(|h| h.is_finite())
            .unwrap_or(if low.is_finite() { low } else { center.y });
        TramplePusher {
            key: p.key,
            capsules: p
                .capsules
                .iter()
                .map(|c| TrampleCapsule {
                    a: c.a.to_array(),
                    b: c.b.to_array(),
                    radius: c.radius,
                })
                .collect(),
            velocity: if p.velocity.is_finite() {
                p.velocity.to_array()
            } else {
                [0.0; 3]
            },
            mass_kg: p.mass_kg,
            strength: p.strength,
            ground_y,
        }
    }
}

/// Each frame: re-centre on the first camera, stamp the elapsed ticks, hand the frame to the
/// grass layer (`TerrainGrassHandle::set_trample`).
// A system's parameters are its data access (ADR-10994 item 11, as the render systems).
#[allow(clippy::too_many_arguments)]
pub fn update_grass_trample(
    mut trample: ResMut<GrassTrample>,
    pushers: Option<Res<FoliagePushers>>,
    synthetic: Option<Res<FoliageSyntheticPushers>>,
    clock: Option<Res<FoliageClock>>,
    field: Option<Res<WindField>>,
    handle: Option<Res<super::TerrainGrassHandle>>,
    probe: Option<ResMut<FoliagePassProbe>>,
    cameras: Query<&GlobalTransform, With<Camera>>,
) {
    let _span = tracing::info_span!("grass_trample::update").entered();
    let started = std::time::Instant::now();
    let t = &mut *trample;
    // The tick the foliage run time reaches this frame (it advances an auto clock itself).
    let (tick, fraction, hz) = match clock.as_deref() {
        Some(c) => (
            c.tick + u64::from(c.auto_advance),
            if c.auto_advance {
                1.0
            } else {
                c.fraction.clamp(0.0, 1.0)
            },
            if c.hz.is_finite() && c.hz > 0.0 {
                c.hz
            } else {
                60.0
            },
        ),
        None => {
            t.own_tick += 1;
            (t.own_tick, 1.0, 60.0)
        }
    };
    t.hz = hz;
    // Stamp up through the latest whole simulation tick that the interpolated frame time
    // `tick - (1 - fraction)` has reached, so fractional frames do not overwrite the previous
    // tick's stamp with a future tick whose negative age zeroes the bend envelope.
    let stamp_tick = if fraction >= 1.0 {
        tick
    } else {
        tick.saturating_sub(1)
    };
    let first = match t.last_tick {
        None => stamp_tick,
        Some(last) if stamp_tick > last => {
            (last + 1).max(stamp_tick.saturating_sub(u64::from(TRAMPLE_MAX_TICKS_PER_FRAME) - 1))
        }
        Some(_) => stamp_tick + 1,
    };
    t.field.rebase_for(stamp_tick);
    if handle
        .as_deref()
        .is_some_and(super::TerrainGrassHandle::take_trample_resync)
    {
        t.field.resync();
    }
    if let Some(eye) = cameras.iter().next() {
        let e = eye.translation();
        t.field.recenter([e.x, e.z]);
    }
    let mut all: Vec<FoliagePusher> = pushers.as_deref().map(|p| p.pushers.clone()).unwrap_or_default();
    if let Some(s) = synthetic.as_deref() {
        all.extend(s.active.iter().map(|s| s.pusher.clone()));
    }
    if all.len() > TRAMPLE_MAX_PUSHERS {
        all.sort_by_key(|p| p.key);
        t.dropped_pushers += (all.len() - TRAMPLE_MAX_PUSHERS) as u64;
        all.truncate(TRAMPLE_MAX_PUSHERS);
    }
    let now: Vec<TramplePusher> = all.iter().map(|p| t.pusher(p)).collect();
    if t.enabled && first <= stamp_tick {
        let dt = 1.0 / hz;
        for k in first..=stamp_tick {
            // Earlier ticks of a multi-tick or interpolated frame: move the pusher back along its velocity.
            let back = (tick - k) as f32 * dt;
            let at: Vec<TramplePusher> = if back == 0.0 {
                now.clone()
            } else {
                now.iter()
                    .map(|p| {
                        let d = [p.velocity[0] * back, p.velocity[1] * back, p.velocity[2] * back];
                        let mut q = p.clone();
                        for c in &mut q.capsules {
                            for (a, o) in c.a.iter_mut().zip(d) {
                                *a -= o;
                            }
                            for (b, o) in c.b.iter_mut().zip(d) {
                                *b -= o;
                            }
                        }
                        q
                    })
                    .collect()
            };
            t.field.stamp_tick(k, hz, &at);
        }
    }
    if t.last_tick.is_none_or(|l| stamp_tick > l) {
        t.last_tick = Some(stamp_tick);
    }
    let frame = t.field.take_frame();
    if let Some(mut probe) = probe {
        // The trample pass's stamps this frame (spec 141 § 15): ticks stamped plus re-stamps of
        // the texels entering the window.
        let applied = (frame.stamps.len() + frame.restamps.len()) as u32;
        let at = probe.frame;
        probe.trample.record(at, applied, applied);
        probe.trample_cpu_ms = started.elapsed().as_secs_f32() * 1000.0;
    }
    let epoch = t.field.epoch();
    let now_ticks = (tick.saturating_sub(epoch) as f32 - (1.0 - fraction)).max(0.0);
    let shifted_prev = t.prev_ticks - frame.rebase_ticks as f32;
    let prev_ticks = if t.prev_ticks > 0.0 && shifted_prev >= 0.0 && shifted_prev <= now_ticks {
        shifted_prev
    } else {
        now_ticks
    };
    let fronts: Vec<BladeFront> = field
        .as_deref()
        .filter(|f| !f.off)
        .map(|f| {
            f.gusts
                .iter()
                .take(GRASS_MAX_FRONTS)
                .map(|g| BladeFront::from_gust(g, hz, epoch))
                .collect()
        })
        .unwrap_or_default();
    if let Some(h) = handle.as_deref() {
        h.set_trample(GrassTrampleUpload {
            frame: frame.clone(),
            side: t.field.window().side,
            texel_m: t.field.texel_m(),
            epoch,
            now_ticks,
            prev_ticks,
            hz,
            classes: t.classes.clone(),
            fronts,
        });
    }
    // The next frame's previous time: this frame's, shifted by a rebase.
    t.prev_ticks = now_ticks;
    t.last_frame = Some(frame);
}

/// `PostUpdate` system (before [`update_grass_trample`]): stamps active external foliage force
/// sources (downwash cones and expanding radial shock fronts) into [`GrassTrample`] so grass
/// bends under rotor wash and flattens radially away from a shock origin (ADR-15928).
pub fn update_grass_blowdown(
    mut trample: ResMut<GrassTrample>,
    sources: Option<Res<FoliageForceSources>>,
    clock: Option<Res<FoliageClock>>,
    cameras: Query<&GlobalTransform, With<Camera>>,
) {
    let Some(sources) = sources.as_deref() else {
        return;
    };
    if !trample.enabled || sources.is_empty() {
        return;
    }
    let _span = tracing::debug_span!("grass_trample::blowdown").entered();
    let (tick, fraction, hz) = match clock.as_deref() {
        Some(c) => (
            c.tick + u64::from(c.auto_advance),
            if c.auto_advance {
                1.0
            } else {
                c.fraction.clamp(0.0, 1.0)
            },
            if c.hz.is_finite() && c.hz > 0.0 {
                c.hz
            } else {
                60.0
            },
        ),
        None => (trample.own_tick + 1, 1.0, trample.hz),
    };
    let stamp_tick = if fraction >= 1.0 {
        tick
    } else {
        tick.saturating_sub(1)
    };
    let first = match trample.last_tick {
        None => stamp_tick,
        Some(last) if stamp_tick > last => {
            (last + 1).max(stamp_tick.saturating_sub(u64::from(TRAMPLE_MAX_TICKS_PER_FRAME) - 1))
        }
        Some(_) => stamp_tick + 1,
    };
    if first > stamp_tick {
        return;
    }
    trample.field.rebase_for(stamp_tick);
    if let Some(eye) = cameras.iter().next() {
        let e = eye.translation();
        trample.field.recenter([e.x, e.z]);
    }
    for k in first..=stamp_tick {
        let prepared = sources.prepare(k, hz);
        if prepared.is_empty() {
            continue;
        }
        for fp in prepared.downwash_footprints() {
            if fp.speed_m_per_s >= 5.0 {
                let strength = ((fp.speed_m_per_s - 3.0) / 28.0).clamp(0.15, 1.0);
                let crushed = fp.speed_m_per_s >= 26.0;
                trample.field.stamp_radial_blowdown(
                    fp.center_xz,
                    [0.0, fp.radius_m],
                    strength,
                    crushed,
                    false,
                    k,
                );
            }
        }
        for shock in prepared.shock_stamps() {
            if shock.front_overpressure_pa >= 1_200.0 {
                let strength = (shock.front_overpressure_pa / 12_000.0).clamp(0.35, 1.0);
                let crushed = shock.front_overpressure_pa >= 3_500.0;
                trample.field.stamp_radial_blowdown(
                    [shock.origin[0], shock.origin[2]],
                    [shock.r_inner_m, shock.r_outer_m],
                    strength,
                    crushed,
                    crushed,
                    k,
                );
            }
        }
    }
}

/// Registers [`GrassTrample`], [`update_grass_blowdown`], and [`update_grass_trample`]
/// (`PostUpdate`, after transform propagation, before the foliage run time).
pub struct GrassTramplePlugin;

impl Plugin for GrassTramplePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<GrassTrample>();
        app.add_systems(
            PostUpdate,
            (update_grass_blowdown, update_grass_trample)
                .chain()
                .in_set(GrassTrampleSet)
                .after(regia_scene::propagate::propagate_transforms)
                .after(prepare_foliage_blowdown)
                .before(update_foliage_dynamics),
        );
    }
}

/// The window's world bounds `[min x, min z, max x, max z]`.
#[must_use]
pub fn window_bounds(window: TrampleWindow, texel_m: f32) -> [f32; 4] {
    let n = window.side as f32 * texel_m;
    let x = window.origin[0] as f32 * texel_m;
    let z = window.origin[1] as f32 * texel_m;
    [x, z, x + n, z + n]
}

/// Longest texel age the field keeps, seconds at `hz`.
#[must_use]
pub fn max_age_s(hz: f32) -> f32 {
    TRAMPLE_MAX_AGE_TICKS as f32 / hz.max(1.0e-3)
}
