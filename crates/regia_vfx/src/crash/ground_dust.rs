// SPDX-License-Identifier: MPL-2.0
//! Blast dust that follows the ground (ADR-17543): opt-in, in place of the flat `crash_dust`.
//!
//! `crash_dust` lays every layer out on the crash's ground plane, so over hills its puffs hang in
//! the air or run underground. [`GroundDust`] places each puff on the terrain instead. The CPU
//! picks the puff's ground point, its launch velocity and the frame it is born, and hands it to
//! the normal particle path ([`VfxScene::push_direct_jobs`]). The GPU only integrates it, so
//! nothing depends on what the camera sees: a puff behind a ridge, behind the camera or around it
//! moves like any other. (`ground_follow` of `.vfx.ron` v10 reads the depth buffer and cannot.)
//!
//! Four emitters of one effect ([`crash_ground_dust`]) share the work:
//!
//! - [`FRONT_EMITTER`]: the thin skirt kicked up at the blast front past the wall.
//! - [`SURGE_EMITTER`]: the base surge near the impact, low and fast. Its head is a gravity
//!   current marched outward along the ground in every sector ([`SurgeSector`]): a hill slows or
//!   stops it, a valley leads it on.
//! - [`WALL_EMITTER`]: the dust the front lifts, taller farther out ([`wall_height`]).
//! - [`LINGER_EMITTER`]: the thin layer left behind. Parcels of it are carried over the terrain on
//!   the CPU, downhill and with the wind, and collect in low ground. Each parcel draws as a chain
//!   of overlapping puffs whose opacities add up to a constant, so none of them pops.
//!
//! Every puff waits for the shared clock ([`CrashScale::front`]) to pass its far edge, so the
//! dust never leads the front, uphill or down.
//!
//! **Launch.** The particle kernel integrates `dv/dt = a - k v`, so a puff launched at `v₀` is at
//! `v₀ E + (a/k)(t - E)` after `t`, `E = (1 - e^(-kt))/k`. [`launch`] inverts that for the
//! velocity that puts the puff at a chosen height over the ground *where it will be* at mid-life.
//!
//! **Inputs.** The effect declares [`FRONT_RADIUS_INPUT`] (metres) and [`STRENGTH_INPUT`] (0 to
//! 1), written every frame. A look (an effect with the same emitter names,
//! [`GroundDustLook`]) replaces how the puffs are drawn and may bind either input to a birth-time
//! field; motion and placement stay here.
//!
//! Sources are in `docs/provenance.md` (ADR-17543): Huppert and Simpson 1980 and Benjamin 1968 for
//! the surge, Ellison and Turner 1959 for the layer on a slope. Constants marked "look" are
//! choices, not data.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::blast_front::BlastFront;
use regia_core::math::{Vec3, det_exp, det_sin_cos};

use super::{
    CrashBurst, CrashScale, CrashTier, GroundClass, SHOCK_FRONT_SPEED, burst, colors_of, init, keys,
    lit_puff, planar, splitmix, system, unit,
};
use crate::format::{
    EmitterDef, ShapeDef, SpawnMode, SpawnModule, UpdateModule, VfxParamDef, VfxParamValue, VfxSystemDef,
};
use crate::inputs::EffectInputState;
use crate::medium::VfxMedium;
use crate::scene::VfxScene;
use crate::sim::SpawnJob;

/// Emitter of the skirt at the blast front.
pub const FRONT_EMITTER: &str = "terrain_front";
/// Emitter of the base surge.
pub const SURGE_EMITTER: &str = "terrain_surge";
/// Emitter of the dust wall.
pub const WALL_EMITTER: &str = "terrain_wall";
/// Emitter of the lingering layer.
pub const LINGER_EMITTER: &str = "terrain_linger";
/// Every emitter, in [`GroundDustStage`] order.
pub const GROUND_DUST_EMITTERS: [&str; 4] = [FRONT_EMITTER, SURGE_EMITTER, WALL_EMITTER, LINGER_EMITTER];
/// Input of the effect: the blast front's radius now, metres.
pub const FRONT_RADIUS_INPUT: &str = "front_radius_m";
/// Input of the effect: how much of the dust is up, 0 to 1.
pub const STRENGTH_INPUT: &str = "strength";
/// Layers of the shared particle art array ([`crate::art::ART_MAX_LAYERS`]) kept free for a dust
/// look: four loops of 16 frames, 2 × 2 frames to a layer, color and normal.
pub const DUST_LOOK_ART_LAYERS: u32 = 32;

/// Froude number of a gravity-current head much shallower than the air around it (Huppert and
/// Simpson 1980). They measured it for a current along a channel; using it for one that spreads in
/// a circle is an assumption.
const FROUDE: f32 = 1.19;
const G: f32 = 9.81;
/// Air density, kg/m³.
const AIR_DENSITY: f32 = 1.2;
/// Crater earth per kg of TNT, kg: the paraboloid `π/8 D² d` of [`CrashScale::crater`]
/// (`D = 0.8 W^(1/3)`, `d = 0.28 D`) at 1 700 kg/m³.
const CRATER_KG_PER_KG: f32 = 95.7;
/// Share of the crater's earth that runs in the surge (look: 400 m of run in 15 s at 250 t, the
/// reach the flat surge was accepted at).
const SURGE_SHARE: f32 = 0.3;
/// Depth of the surge, `W^(1/3)` (look).
const SURGE_DEPTH: f32 = 0.3;
/// Where the surge starts and the farthest it runs, `W^(1/3)`.
const SURGE_RUN: (f32, f32) = (0.875, 6.4);
/// Radial step of the surge march, `W^(1/3)`.
const SURGE_STEP: f32 = 0.25;
/// Distance over which the surge feels a rise or a drop, `W^(1/3)`.
const SURGE_WINDOW: f32 = 0.75;
/// Fastest a drop drives the surge, times its speed on the level: entrainment holds a current on
/// a slope near its level speed (Britter and Linden 1980).
const SURGE_MAX_BOOST: f32 = 1.5;
/// Drag plus entrainment of the lingering layer on a slope (Ellison and Turner 1959 measure
/// 0.02 to 0.1 on gentle slopes).
const LAYER_DRAG: f32 = 0.04;
/// Dust in the lingering layer, kg/m³, and its depth, `W^(1/3)` (look).
const LAYER: (f32, f32) = (0.02, 0.1);
/// End of the lingering layer, [`CrashScale::time_scale`]s after the detonation (look).
const LINGER_END: f32 = 14.0;
/// Fastest a puff is launched along the ground and up, as a share of the speed of sound: the sum
/// stays under the front's speed everywhere.
const LAUNCH_CAP: (f32, f32) = (0.35, 0.25);
/// Puffs one step hands over at most per emitter; the rest follow on the next steps.
const MAX_JOBS_PER_STEP: usize = 2_048;

/// The terrain height at world `(x, z)`, metres, or `None` off the terrain. The same signature as
/// `regia_framework`'s `GroundHeightFn`, so a host shares one function between them.
#[derive(Clone)]
pub struct GroundHeight(Arc<dyn Fn(f32, f32) -> Option<f32> + Send + Sync>);

impl GroundHeight {
    /// Wraps a height function.
    pub fn new(height: impl Fn(f32, f32) -> Option<f32> + Send + Sync + 'static) -> Self {
        Self(Arc::new(height))
    }

    /// Wraps a shared height function.
    #[must_use]
    pub fn from_arc(height: Arc<dyn Fn(f32, f32) -> Option<f32> + Send + Sync>) -> Self {
        Self(height)
    }

    /// The height at `(x, z)`; a non-finite height counts as off the terrain.
    #[must_use]
    pub fn at(&self, x: f32, z: f32) -> Option<f32> {
        (self.0)(x, z).filter(|y| y.is_finite())
    }
}

impl std::fmt::Debug for GroundHeight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GroundHeight")
    }
}

impl PartialEq for GroundHeight {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// The terrain the ground dust and the shock ring follow. Without a height the dust runs on the
/// crash's own ground plane.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct BlastGround {
    /// Terrain height.
    pub height: Option<GroundHeight>,
}

/// How a [`super::CrashSequence`] draws its ground dust.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroundDustLook {
    /// A registered effect whose emitters of the same names ([`GROUND_DUST_EMITTERS`]) replace the
    /// default look: render module, size, opacity and color over life, birth color, inputs bound
    /// to birth-time fields. `None`: the plain look.
    pub effect: Option<String>,
}

/// What the ground dust tells its effect this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroundDustInputs {
    /// Radius of the blast front, metres.
    pub front_radius_m: f32,
    /// How much of the dust is up, 0 to 1: 1 while the wall is lifted, then falling to 0 as the
    /// layer settles.
    pub strength: f32,
}

/// Which emitter a puff belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GroundDustStage {
    /// [`FRONT_EMITTER`].
    Front,
    /// [`SURGE_EMITTER`].
    Surge,
    /// [`WALL_EMITTER`].
    Wall,
    /// [`LINGER_EMITTER`].
    Linger,
}

impl GroundDustStage {
    /// Every stage, in emitter order.
    pub const ALL: [Self; 4] = [Self::Front, Self::Surge, Self::Wall, Self::Linger];
}

/// The effect name for `ground` at `scale` (`crash_ground_dust_mud@250t`).
#[must_use]
pub fn ground_dust_effect(ground: GroundClass, scale: CrashScale) -> String {
    format!("crash_ground_dust_{}@{}", ground.name(), scale.tag())
}

/// Height the dust wall is lifted to `distance` metres from the crash, metres: `0.35 W^(1/3)`
/// where the wall starts, rising to `0.9 W^(1/3)` (57 m at 250 t) by `5 W^(1/3)` (look).
#[must_use]
pub fn wall_height(scale: CrashScale, distance: f32) -> f32 {
    let c = scale.cbrt_kg();
    let x = ((distance / c - super::WALL_INNER) / (5.0 - super::WALL_INNER)).clamp(0.0, 1.0);
    c * (0.35 + 0.55 * x)
}

/// `u r` of the surge head on level ground, m²/s: `Fr √(g M / (π ρ))` for a surge of `M` kg.
///
/// A cylinder of volume `V` and depth `h = V/(π r²)` runs at `u = Fr √(g' h)` with
/// `g' = g M / (ρ V)` (Huppert and Simpson's box model). `V` cancels, so the mass alone sets the
/// speed, and `r² = r₀² + 2 (u r) t`.
#[must_use]
pub fn surge_run_rate(scale: CrashScale) -> f32 {
    let mass = SURGE_SHARE * CRATER_KG_PER_KG * scale.tonnes() * 1_000.0;
    FROUDE * (G * mass / (std::f32::consts::PI * AIR_DENSITY)).sqrt()
}

/// The surge head in one direction: when it passes each radius, and where the ground stopped it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SurgeSector {
    /// `(radius, seconds after the detonation, head speed)` at each step reached.
    pub steps: Vec<(f32, f32, f32)>,
}

impl SurgeSector {
    /// Farthest the head ran, metres.
    #[must_use]
    pub fn reach(&self) -> f32 {
        self.steps.last().map_or(0.0, |s| s.0)
    }
}

/// Marches the surge head outward over `height` (the ground at a radius in this direction).
///
/// By Bernoulli along the head, `u² = u₀² - 2 g' Δh` and `g' = u₀²/(Fr² h)` for the level speed
/// `u₀`, so `u = u₀ √(1 - 2 Δh / (Fr² h))`: a rise of `0.7 h` over the window stops a surge `h`
/// deep, and a drop speeds it up, at most 1.5 times.
#[must_use]
pub fn march_surge(scale: CrashScale, step: f32, height: &dyn Fn(f32) -> Option<f32>) -> SurgeSector {
    let c = scale.cbrt_kg();
    let rate = surge_run_rate(scale);
    let depth = SURGE_DEPTH * c;
    let window = ((SURGE_WINDOW * c / step).round() as usize).max(1);
    let (mut r, end) = (SURGE_RUN.0 * c, SURGE_RUN.1 * c);
    let mut t = scale.front().arrival_seconds(f64::from(r)) as f32;
    let mut out = SurgeSector::default();
    let mut ground: Vec<f32> = Vec::new();
    while r <= end * 1.000_1 {
        let Some(y) = height(r) else { break };
        ground.push(y);
        let back = ground[ground.len().saturating_sub(window + 1)];
        let push = 1.0 - 2.0 * (y - back) / (FROUDE * FROUDE * depth);
        if push < 0.04 {
            break;
        }
        let u = rate / r * push.sqrt().min(SURGE_MAX_BOOST);
        out.steps.push((r, t, u));
        t += step / u;
        r += step;
    }
    out
}

/// `(E, F)` of the kernel's closed form: a puff launched at `v₀` under acceleration `a` and drag
/// `k` has moved `v₀ E + a F` after `t` seconds.
#[must_use]
fn travel(k: f32, t: f32) -> (f32, f32) {
    if k * t < 1e-3 {
        return (t, 0.5 * t * t);
    }
    let e = (1.0 - det_exp(-k * t)) / k;
    (e, (t - e) / k)
}

/// The launch velocity of a puff from `from` that moves along the ground at `along` at first and,
/// `t` seconds later, is `lift` metres above the ground under it. `accel` and `drag` are its
/// emitter's.
fn launch(
    from: Vec3,
    along: Vec3,
    lift: f32,
    accel: Vec3,
    drag: f32,
    t: f32,
    height: &dyn Fn(f32, f32) -> Option<f32>,
) -> Vec3 {
    let (e, f) = travel(drag, t);
    let to = from + along * e + accel * f;
    // Off the edge of the terrain the puff keeps its height.
    let y = height(to.x, to.z).map_or(from.y, |y| y + lift);
    let cap = LAUNCH_CAP.1 * SHOCK_FRONT_SPEED;
    let up = ((y - from.y - accel.y * f) / e.max(1e-4)).clamp(-cap, cap);
    Vec3::new(along.x, up, along.z)
}

/// One puff planned but not yet born.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Due {
    /// Earliest birth, seconds after the detonation.
    at: f32,
    /// Offset from the crash point along the ground.
    offset: [f32; 2],
    stage: GroundDustStage,
    /// Launch speed away from the crash, m/s.
    speed: f32,
    /// Height over the ground at mid-life, metres.
    lift: f32,
    alpha: f32,
    seed: u64,
}

/// A parcel of the lingering layer.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Parcel {
    offset: [f32; 2],
    /// Next puff, seconds after the detonation.
    next: f32,
    end: f32,
    seed: u64,
}

/// Counts and sizes that differ by tier.
#[derive(Clone, Copy, Debug)]
struct Density {
    /// Directions the surge is marched in.
    sectors: usize,
    /// Metres between puffs of the surge, the wall and the skirt, `W^(1/3)`.
    surge: f32,
    wall: f32,
    skirt: f32,
    parcels: usize,
    budget: u32,
}

fn density(tier: CrashTier) -> Density {
    tier.pick(
        Density {
            sectors: 48,
            surge: 0.33,
            wall: 0.22,
            skirt: 1.3,
            parcels: 300,
            budget: 5_120,
        },
        Density {
            sectors: 24,
            surge: 0.7,
            wall: 0.62,
            skirt: 2.6,
            parcels: 60,
            budget: 1_280,
        },
    )
}

/// The effect the ground dust is drawn with (`crash_ground_dust_<ground>@<scale>`): four emitters
/// that spawn nothing on their own and hold the look, the drag and the wind. [`GroundDust`]
/// spawns their puffs.
#[must_use]
pub fn crash_ground_dust(
    ground: GroundClass,
    scale: CrashScale,
    tier: CrashTier,
    medium: &VfxMedium,
) -> VfxSystemDef {
    let dust = colors_of(ground);
    let c = scale.cbrt_kg();
    let tau = scale.time_scale();
    let opacity = ground.dust_opacity();
    let drag = 2.0 / tau;
    // Near the ground the wind is slower: `ln(2 m / z₀) / ln(10 m / z₀)` = 0.72 of the reference
    // wind for grass (`z₀` = 0.03 m, the log law).
    let emitter = |name: &str,
                   life: (f32, f32),
                   size: (f32, f32),
                   drag: f32,
                   wind: f32,
                   grow: &[(f32, f32)],
                   fade: &[(f32, f32)],
                   soft: f32| EmitterDef {
        name: name.into(),
        delay: 0.0,
        duration: None,
        spawn: SpawnModule {
            mode: SpawnMode::Rate(0.0),
            ..burst(0, life)
        },
        init: init(
            ShapeDef::Point,
            planar((0.0, 0.0), (0.0, 0.0)),
            (size.0 * c, size.1 * c),
            dust,
        ),
        update: UpdateModule {
            gravity: super::drift(medium, 0.0, wind * drag),
            drag,
            size_over_life: keys(grow),
            alpha_over_life: keys(fade),
            ..UpdateModule::default()
        },
        render: lit_puff(soft * c, 0.6),
    };
    let wide = |full, lite| tier.pick(full, lite);
    let mut def = system(
        ground_dust_effect(ground, scale),
        density(tier).budget,
        None,
        vec![
            emitter(
                FRONT_EMITTER,
                (0.3 * tau, 0.45 * tau),
                wide((0.5, 0.7), (0.9, 1.2)),
                drag,
                1.0,
                &[(0.0, 0.3), (0.3, 0.8), (1.0, 1.4)],
                &[(0.0, 0.0), (1.0 / 7.0, 0.22), (4.0 / 7.0, 0.12), (1.0, 0.0)],
                0.2,
            ),
            emitter(
                SURGE_EMITTER,
                (2.0 * tau, 3.0 * tau),
                wide((0.3, 0.45), (0.5, 0.7)),
                drag,
                1.0,
                &[(0.0, 0.5), (1.0 / 7.0, 1.0), (1.0, 1.8)],
                &[
                    (0.0, 0.2 * opacity),
                    (1.0 / 7.0, 0.7 * opacity),
                    (4.0 / 7.0, 0.5 * opacity),
                    (1.0, 0.0),
                ],
                0.12,
            ),
            emitter(
                WALL_EMITTER,
                (1.5 * tau, 2.4 * tau),
                wide((0.28, 0.44), (0.46, 0.66)),
                drag,
                1.0,
                &[(0.0, 0.35), (1.0 / 7.0, 1.0), (1.0, 2.2)],
                // Visible from birth: the wall marks the front.
                &[(0.0, 0.35), (1.0 / 7.0, 0.75), (4.0 / 7.0, 0.45), (1.0, 0.0)],
                0.12,
            ),
            emitter(
                LINGER_EMITTER,
                wide((2.4 * tau, 2.4 * tau), (4.0 * tau, 4.0 * tau)),
                wide((0.6, 0.9), (1.0, 1.3)),
                0.6 / tau,
                0.72,
                &[(0.0, 0.9), (1.0, 1.2)],
                // A triangle: two puffs half a life apart add up to a constant.
                &[(0.0, 0.0), (0.5, 0.6 * opacity), (1.0, 0.0)],
                0.2,
            ),
        ],
    );
    let float = |name: &str, default: f32, max: f32| VfxParamDef {
        name: name.into(),
        default: VfxParamValue::Float(default),
        range: Some(crate::format::RangeDef { min: 0.0, max }),
    };
    def.system.parameters = vec![
        float(FRONT_RADIUS_INPUT, 0.0, super::BlastGusts::RETIRE_RADIUS),
        float(STRENGTH_INPUT, 1.0, 1.0),
    ];
    def
}

/// `base` drawn with `look`: every emitter of [`GROUND_DUST_EMITTERS`] that `look` also has takes
/// its render module, its size, opacity and color over life and its birth color, and the effect
/// takes `look`'s bindings of the two inputs. Placement, launch, size range, life, drag and wind
/// stay `base`'s.
#[must_use]
pub fn with_ground_dust_look(mut base: VfxSystemDef, look: &VfxSystemDef) -> VfxSystemDef {
    for emitter in &mut base.emitters {
        let Some(from) = look.emitters.iter().find(|e| e.name == emitter.name) else {
            continue;
        };
        emitter.render = from.render.clone();
        emitter.update.size_over_life = from.update.size_over_life.clone();
        emitter.update.alpha_over_life = from.update.alpha_over_life.clone();
        emitter.update.color_over_life = from.update.color_over_life.clone();
        emitter.init.color = from.init.color.clone();
    }
    base.system.param_bindings = look
        .system
        .param_bindings
        .iter()
        .filter(|b| [FRONT_RADIUS_INPUT, STRENGTH_INPUT].contains(&b.param.as_str()))
        .filter(|b| base.emitters.iter().any(|e| e.name == b.emitter))
        .cloned()
        .collect();
    base
}

/// Most particle-pool slots one ground dust takes over its whole run: every puff it plans and
/// every puff its parcels draw. Compare with [`super::crash_ring_slots`].
#[must_use]
pub fn ground_dust_slots(scale: CrashScale, tier: CrashTier) -> u32 {
    let flat = |_: f32, _: f32| Some(0.0);
    let def = crash_ground_dust(GroundClass::Mud, scale, tier, &VfxMedium::default());
    let dust = GroundDust::new(scale, tier, 0, Vec3::ZERO, &flat);
    let period = 0.5 * def.emitters[GroundDustStage::Linger as usize].spawn.lifetime.max;
    let per_parcel = (LINGER_END * scale.time_scale() / period).ceil() as u32;
    dust.due.len() as u32 + density(tier).parcels as u32 * per_parcel
}

/// The ground dust of one blast, from its detonation until the layer has settled.
#[derive(Clone, Debug, PartialEq)]
pub struct GroundDust {
    scale: CrashScale,
    tier: CrashTier,
    front: BlastFront,
    seed: u64,
    /// Planned puffs by birth time, and how many are born.
    due: Vec<Due>,
    born: usize,
    /// Puffs past their time whose ground is farther than their radius (a slope): the front has
    /// not reached them yet.
    late: Vec<Due>,
    parcels: Option<Vec<Parcel>>,
    inputs: GroundDustInputs,
    puffs: u32,
    finished: bool,
}

impl GroundDust {
    /// Plans the dust of a blast of `scale` at `origin` over `height` (world `(x, z)` to world
    /// height). About a thousand height reads on Full, a few hundred on Lite.
    #[must_use]
    pub fn new(
        scale: CrashScale,
        tier: CrashTier,
        seed: u64,
        origin: Vec3,
        height: &dyn Fn(f32, f32) -> Option<f32>,
    ) -> Self {
        let _span = tracing::debug_span!("ground_dust_plan").entered();
        let c = scale.cbrt_kg();
        let front = scale.front();
        let tau = scale.time_scale();
        let d = density(tier);
        let mut state = seed ^ 0x6772_6f75_6e64_6475;
        let mut due = Vec::new();
        let arrival = |r: f32| front.arrival_seconds(f64::from(r)) as f32;
        let mut plan =
            |stage, r: f32, angle: f32, at: f32, speed: f32, lift: f32, alpha: f32, state: &mut u64| {
                let (s, co) = det_sin_cos(angle);
                due.push(Due {
                    at,
                    offset: [r * co, r * s],
                    stage,
                    speed: speed.min(LAUNCH_CAP.0 * SHOCK_FRONT_SPEED),
                    lift,
                    alpha,
                    seed: splitmix(state),
                });
            };
        // The wall: one ring of puffs per band the front crosses, jittered inside the band.
        let rings = scale.wall_rings(tier);
        let ratio = tier.pick(super::WALL_RING_RATIO, super::WALL_RING_RATIO_LITE);
        let inner = rings.first().copied().unwrap_or(c);
        for &ring in &rings {
            let n = ((std::f32::consts::TAU * ring / (d.wall * c)).round() as u32).max(6);
            // The overpressure, and the dust it lifts, falls about as 1/r here.
            let fade = (inner / ring).sqrt();
            for i in 0..n {
                let angle = (i as f32 + unit(&mut state)) * std::f32::consts::TAU / n as f32;
                let r = ring * (1.0 - (1.0 - 1.0 / ratio) * unit(&mut state));
                let lift = wall_height(scale, r) * (0.1 + 0.9 * unit(&mut state));
                // Carried outward by a share of the wind behind the front.
                let speed = 0.25 * scale.blast_wind(r).peak_wind * (0.4 + 0.6 * unit(&mut state));
                plan(
                    GroundDustStage::Wall,
                    r,
                    angle,
                    arrival(r),
                    speed,
                    lift,
                    fade,
                    &mut state,
                );
            }
        }
        // The skirt past the wall, thinning out to the ring's reach.
        let (from, reach) = (scale.wall_reach(), scale.blast_reach());
        let step = d.skirt * c;
        let mut ring = from + 0.5 * step;
        while ring < reach {
            let n = ((std::f32::consts::TAU * ring / step).round() as u32).max(6);
            for i in 0..n {
                let angle = (i as f32 + unit(&mut state)) * std::f32::consts::TAU / n as f32;
                let r = ring + (unit(&mut state) - 0.5) * step;
                let lift = 0.05 * c * unit(&mut state);
                let fade = (from / r) * ((reach - r) / (reach - from)).clamp(0.0, 1.0).sqrt();
                let speed = 0.3 * SHOCK_FRONT_SPEED;
                plan(
                    GroundDustStage::Front,
                    r,
                    angle,
                    arrival(r),
                    speed,
                    lift,
                    fade,
                    &mut state,
                );
            }
            ring += step;
        }
        // The slow core the surge leaves around the impact.
        let core = SURGE_RUN.0 * c;
        let slow = 0.1 * surge_run_rate(scale) / core;
        let n = (std::f32::consts::PI * (SURGE_RUN.0 / d.surge).powi(2)).ceil() as u32;
        for i in 0..2 * n {
            let r = core * ((i as f32 + unit(&mut state)) / (2 * n) as f32).sqrt();
            let angle = unit(&mut state) * std::f32::consts::TAU;
            let lift = SURGE_DEPTH * c * (0.1 + 0.5 * unit(&mut state));
            let born = arrival(core) + 0.3 * tau * unit(&mut state);
            plan(
                GroundDustStage::Surge,
                r,
                angle,
                born,
                slow * r / core,
                lift,
                1.0,
                &mut state,
            );
        }
        // The surge, marched over the ground in every sector.
        let step = SURGE_STEP * c;
        let wedge = std::f32::consts::TAU / d.sectors as f32;
        for sector in 0..d.sectors {
            let (s, co) = det_sin_cos((sector as f32 + 0.5) * wedge);
            let march = march_surge(scale, step, &|r| height(origin.x + r * co, origin.z + r * s));
            for &(r, t, u) in &march.steps {
                let cells = wedge * r * step / (d.surge * c * d.surge * c);
                for _ in 0..(cells + unit(&mut state)) as u32 {
                    let angle = (sector as f32 + unit(&mut state)) * wedge;
                    let lag = unit(&mut state);
                    let lift = SURGE_DEPTH * c * (0.1 + 0.5 * unit(&mut state));
                    let born = t + lag * step / u;
                    // The head leaves its dust behind at a share of its own speed.
                    plan(
                        GroundDustStage::Surge,
                        r + lag * step,
                        angle,
                        born,
                        (0.3 + 0.4 * lag) * u,
                        lift,
                        // Thinner as it spreads.
                        1.0 - 0.6 * r / (SURGE_RUN.1 * c),
                        &mut state,
                    );
                }
            }
        }
        due.sort_by(|a, b| a.at.total_cmp(&b.at).then(a.seed.cmp(&b.seed)));
        Self {
            scale,
            tier,
            front,
            seed,
            due,
            born: 0,
            late: Vec::new(),
            parcels: None,
            inputs: GroundDustInputs::default(),
            puffs: 0,
            finished: false,
        }
    }

    /// The effect's inputs as of the last step.
    #[must_use]
    pub fn inputs(&self) -> GroundDustInputs {
        self.inputs
    }

    /// Puffs born so far.
    #[must_use]
    pub fn puffs(&self) -> u32 {
        self.puffs
    }

    /// Parcels of the lingering layer still moving.
    #[must_use]
    pub fn parcels(&self) -> usize {
        self.parcels.as_ref().map_or(0, Vec::len)
    }

    /// Whether every puff is born and the layer is over.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// How much dust is up `t` seconds after the detonation: 1 until the front has left the wall
    /// behind, then an exponential settling that reaches 0 at the layer's end.
    #[must_use]
    pub fn strength_at(&self, t: f32) -> f32 {
        let tau = self.scale.time_scale();
        let from = self.front.arrival_seconds(f64::from(self.scale.wall_reach())) as f32 + tau;
        let end = LINGER_END * tau;
        if t <= from {
            return 1.0;
        }
        let x = ((end - t) / (0.4 * (end - from))).clamp(0.0, 1.0);
        det_exp(-(t - from) / (10.0 * tau)) * x * x * (3.0 - 2.0 * x)
    }

    /// The puffs born by `elapsed` seconds after the detonation, into `out` (one list per
    /// [`GroundDustStage`], in emitter order). `def` is the effect they are drawn with
    /// ([`crash_ground_dust`], with a look or not); `origin` is the crash point.
    pub fn step(
        &mut self,
        elapsed: f64,
        origin: Vec3,
        def: &VfxSystemDef,
        height: &dyn Fn(f32, f32) -> Option<f32>,
        out: &mut [Vec<SpawnJob>; 4],
    ) {
        out.iter_mut().for_each(Vec::clear);
        let now = elapsed as f32;
        self.inputs = GroundDustInputs {
            front_radius_m: self.front.radius(elapsed) as f32,
            strength: self.strength_at(now),
        };
        if self.finished {
            return;
        }
        let bound;
        let def = if def.system.param_bindings.is_empty() {
            def
        } else {
            bound = self.bind_inputs(def);
            &bound
        };
        let emitters = GROUND_DUST_EMITTERS.map(|name| def.emitters.iter().find(|e| e.name == name));
        let mut late = std::mem::take(&mut self.late);
        late.retain(|puff| !self.bear(puff, elapsed, origin, &emitters, height, out));
        while let Some(&puff) = self.due.get(self.born) {
            if puff.at > now || out[puff.stage as usize].len() >= MAX_JOBS_PER_STEP {
                break;
            }
            self.born += 1;
            if !self.bear(&puff, elapsed, origin, &emitters, height, out) {
                late.push(puff);
            }
        }
        self.late = late;
        self.linger(
            now,
            origin,
            emitters[GroundDustStage::Linger as usize],
            height,
            out,
        );
        self.puffs += out.iter().map(|jobs| jobs.len() as u32).sum::<u32>();
        // Never on a step that bore a puff: ending the effect drops the puffs of that step.
        self.finished = out.iter().all(Vec::is_empty)
            && self.born == self.due.len()
            && self.late.is_empty()
            && now > LINGER_END * self.scale.time_scale();
    }

    /// `def` with this step's inputs applied, for the bindings a look makes.
    fn bind_inputs(&self, def: &VfxSystemDef) -> VfxSystemDef {
        let mut state = EffectInputState::from_def(def);
        for (name, value) in [
            (FRONT_RADIUS_INPUT, self.inputs.front_radius_m),
            (STRENGTH_INPUT, self.inputs.strength),
        ] {
            if let Err(err) = state.set_runtime(name, VfxParamValue::Float(value)) {
                tracing::debug!(target: "regia_vfx", "ground dust input {name}: {}", err.code());
            }
        }
        state.apply_to_def(def)
    }

    /// Bears `puff` if the front has passed its far edge. `true`: it is dealt with (born, or off
    /// the terrain, or its emitter is missing).
    fn bear(
        &self,
        puff: &Due,
        elapsed: f64,
        origin: Vec3,
        emitters: &[Option<&EmitterDef>; 4],
        height: &dyn Fn(f32, f32) -> Option<f32>,
        out: &mut [Vec<SpawnJob>; 4],
    ) -> bool {
        let Some(emitter) = emitters[puff.stage as usize] else {
            return true;
        };
        let (x, z) = (origin.x + puff.offset[0], origin.z + puff.offset[1]);
        let Some(ground) = height(x, z) else {
            return true;
        };
        let mut job = birth(emitter, puff.seed, puff.alpha);
        let radius = 0.5 * job.size * crate::curves::sample_scalar(&emitter.update.size_over_life, 0.0, 1.0);
        let from = Vec3::new(x, ground + (0.3 * radius).min(puff.lift), z);
        if !self
            .front
            .reached(elapsed, f64::from(from.distance(origin) + radius))
        {
            return false;
        }
        let away = Vec3::new(puff.offset[0], 0.0, puff.offset[1]).normalize_or_zero();
        let accel = tuple(emitter.update.gravity);
        let velocity = launch(
            from,
            away * puff.speed,
            puff.lift,
            accel,
            emitter.update.drag,
            0.5 * job.lifetime,
            height,
        );
        job.position = from.to_array();
        job.velocity = velocity.to_array();
        out[puff.stage as usize].push(job);
        true
    }

    /// Moves the lingering layer: starts its parcels once the front has crossed the wall, and
    /// lets each due parcel draw a puff and run on over the ground.
    fn linger(
        &mut self,
        now: f32,
        origin: Vec3,
        emitter: Option<&EmitterDef>,
        height: &dyn Fn(f32, f32) -> Option<f32>,
        out: &mut [Vec<SpawnJob>; 4],
    ) {
        let start = self.front.arrival_seconds(f64::from(self.scale.wall_reach())) as f32;
        let Some(emitter) = emitter.filter(|_| now >= start) else {
            return;
        };
        let mut parcels = match self.parcels.take() {
            Some(parcels) => parcels,
            None => self.settle_parcels(origin, height),
        };
        let field = Layer {
            scale: self.scale,
            height,
        };
        let drag = emitter.update.drag;
        let accel = tuple(emitter.update.gravity);
        // Where the emitter's wind takes a puff in the long run.
        let wind = if drag > 0.0 { accel / drag } else { Vec3::ZERO }.with_y(0.0);
        // A chain of puffs half a life apart, each at its fullest when the last one fades.
        let period = (0.5 * emitter.spawn.lifetime.max).max(0.05);
        let jobs = &mut out[GroundDustStage::Linger as usize];
        parcels.retain_mut(|parcel| {
            while parcel.next <= now {
                if parcel.next > parcel.end || jobs.len() >= MAX_JOBS_PER_STEP {
                    return parcel.next <= parcel.end;
                }
                let at = Vec3::new(origin.x + parcel.offset[0], 0.0, origin.z + parcel.offset[1]);
                let Some((ground, hollow)) = field.at(at) else {
                    return false;
                };
                let alpha = self.strength_at(parcel.next) * (0.5 + 0.5 * hollow);
                let mut job = birth(emitter, splitmix(&mut parcel.seed), alpha);
                // Mean velocity over the period, from its middle.
                let half = at + field.velocity(at, wind) * (0.5 * period);
                let along = field.velocity(half, wind);
                let end = at + along * period;
                // Low over the ground: the puff's lower half is in it, which leaves a thin layer.
                let lift = 0.08 * job.size;
                let from = Vec3::new(at.x, ground + lift, at.z);
                let (e, f) = travel(drag, period);
                let first = ((along * period - accel * f) / e.max(1e-4)).with_y(0.0);
                job.position = from.to_array();
                job.velocity = launch(from, first, lift, accel, drag, period, height).to_array();
                jobs.push(job);
                parcel.offset = [end.x - origin.x, end.z - origin.z];
                parcel.next += period;
            }
            true
        });
        self.parcels = Some(parcels);
    }

    /// Where the layer starts: points of the wall's disc, more of them in low ground.
    fn settle_parcels(&self, origin: Vec3, height: &dyn Fn(f32, f32) -> Option<f32>) -> Vec<Parcel> {
        let _span = tracing::debug_span!("ground_dust_settle").entered();
        let tau = self.scale.time_scale();
        let reach = self.scale.wall_reach();
        let want = density(self.tier).parcels;
        let mut state = self.seed ^ 0x6c69_6e67_6572;
        let field = Layer {
            scale: self.scale,
            height,
        };
        let mut out = Vec::with_capacity(want);
        for _ in 0..6 * want {
            if out.len() == want {
                break;
            }
            let r = reach * unit(&mut state).sqrt();
            let (s, c) = det_sin_cos(unit(&mut state) * std::f32::consts::TAU);
            let (take, delay, end) = (unit(&mut state), unit(&mut state), unit(&mut state));
            let at = Vec3::new(origin.x + r * c, 0.0, origin.z + r * s);
            let Some((_, hollow)) = field.at(at) else { continue };
            // `hollow` is 0 on a crest, 0.5 on the level, 1 in a hollow.
            if take > 0.1 + 0.9 * hollow * hollow {
                continue;
            }
            let from = self.front.arrival_seconds(f64::from(reach)) as f32;
            out.push(Parcel {
                offset: [r * c, r * s],
                next: from + 1.2 * delay * tau,
                end: LINGER_END * tau * (0.7 + 0.3 * end),
                seed: splitmix(&mut state),
            });
        }
        out
    }
}

/// The ground as the lingering layer feels it.
struct Layer<'a> {
    scale: CrashScale,
    height: &'a dyn Fn(f32, f32) -> Option<f32>,
}

impl Layer<'_> {
    /// Height at `p` and how low it lies: 0 on a crest, 0.5 on the level or an even slope, 1 in a
    /// hollow a layer depth or more deep.
    fn at(&self, p: Vec3) -> Option<(f32, f32)> {
        let c = self.scale.cbrt_kg();
        let y = (self.height)(p.x, p.z)?;
        let around = [(c, 0.0), (-c, 0.0), (0.0, c), (0.0, -c)]
            .map(|(dx, dz)| (self.height)(p.x + dx, p.z + dz).unwrap_or(y));
        let above = 0.25 * around.iter().sum::<f32>() - y;
        Some((y, (0.5 + 0.5 * above / (LAYER.1 * c)).clamp(0.0, 1.0)))
    }

    /// Velocity along the ground at `p`: the wind, weaker in a hollow, plus the layer's own run
    /// downhill at `√(g' h sin θ / C_d)` (Ellison and Turner 1959).
    fn velocity(&self, p: Vec3, wind: Vec3) -> Vec3 {
        let c = self.scale.cbrt_kg();
        let Some((_, hollow)) = self.at(p) else {
            return wind;
        };
        let d = (0.1 * c).max(0.5);
        let side = |dx: f32, dz: f32| (self.height)(p.x + dx, p.z + dz);
        let slope = |a: Option<f32>, b: Option<f32>| match (a, b) {
            (Some(a), Some(b)) => (a - b) / (2.0 * d),
            _ => 0.0,
        };
        let grad = Vec3::new(
            slope(side(d, 0.0), side(-d, 0.0)),
            0.0,
            slope(side(0.0, d), side(0.0, -d)),
        );
        let rise = grad.length();
        let sin = rise / (1.0 + rise * rise).sqrt();
        let reduced = G * LAYER.0 / AIR_DENSITY;
        let down = (reduced * LAYER.1 * c * sin / LAYER_DRAG).sqrt();
        // Shelter: full wind on the level, a fifth of it deep in a hollow (look).
        let shelter = 1.0 - 0.8 * (2.0 * hollow - 1.0).max(0.0);
        wind * shelter - grad.normalize_or_zero() * down
    }
}

fn tuple(v: (f32, f32, f32)) -> Vec3 {
    Vec3::new(v.0, v.1, v.2)
}

/// A puff of `emitter` with its birth values drawn from `seed`, at the origin and at rest.
fn birth(emitter: &EmitterDef, seed: u64, alpha: f32) -> SpawnJob {
    let mut state = seed;
    let mut draw = |r: &crate::format::RangeDef| r.min + (r.max - r.min) * unit(&mut state);
    let lifetime = draw(&emitter.spawn.lifetime).max(0.01);
    let size = draw(&emitter.init.size).max(0.001);
    let rotation = draw(&emitter.init.rotation);
    let spin = draw(&emitter.init.spin);
    let phase = unit(&mut state);
    let mut color = crate::curves::sample_color(&emitter.init.color, 0.0);
    color[3] *= alpha;
    SpawnJob {
        position: [0.0; 3],
        velocity: [0.0; 3],
        lifetime,
        size,
        rotation,
        spin,
        color,
        // A random start frame, so neighbors never show the same picture.
        phase: if emitter.render.flipbook.is_some_and(|f| f.random_start) {
            phase
        } else {
            0.0
        },
        initial_age: 0.0,
    }
}

/// The height function `crash` stands on: `ground`, or its own ground plane without one.
fn height_under<'a>(
    crash: &CrashBurst,
    ground: Option<&'a GroundHeight>,
) -> impl Fn(f32, f32) -> Option<f32> + use<'a> {
    let (p, n) = (crash.position, crash.normal.normalize_or(Vec3::Y));
    move |x, z| match ground {
        Some(ground) => ground.at(x, z),
        // A plane steeper than 80 degrees has no usable height.
        None => (n.y > 0.17).then(|| p.y - (n.x * (x - p.x) + n.z * (z - p.z)) / n.y),
    }
}

/// The ground dust a [`super::CrashSequence`] runs.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GroundDustRun {
    dust: GroundDust,
    instance: u64,
}

impl GroundDustRun {
    pub(super) fn dust(&self) -> &GroundDust {
        &self.dust
    }

    /// Registers the effect (with `look`'s drawing) and starts the dust of `crash`. Returns the
    /// effect name with the run.
    pub(super) fn start(
        scene: &mut VfxScene,
        crash: &CrashBurst,
        tier: CrashTier,
        wind: Option<Vec3>,
        look: &GroundDustLook,
        ground: Option<&GroundHeight>,
    ) -> Option<(String, u64, Self)> {
        let mut medium = scene.medium();
        if let Some(wind) = wind.filter(|w| w.is_finite()) {
            medium.wind = wind;
        }
        let mut def = crash_ground_dust(crash.ground, crash.scale, tier, &medium);
        if let Some(name) = &look.effect {
            match scene.library().index(name) {
                Some(index) => def = with_ground_dust_look(def, scene.library().def(index)),
                None => tracing::warn!(target: "regia_vfx", "ground dust look '{name}' is not registered"),
            }
        }
        let name = def.name.clone();
        let same = scene
            .library()
            .index(&name)
            .is_some_and(|i| *scene.library().def(i) == def);
        if !same && let Err(err) = scene.library_mut().upsert(def) {
            tracing::warn!(target: "regia_vfx", "ground dust effect {name} rejected: {err}");
            return None;
        }
        let normal = crash.normal.normalize_or(Vec3::Y);
        let instance = scene.spawn(&name, crash.position, normal, crash.seed)?;
        if let Some(live) = scene.instance_mut(instance) {
            // A camera inside the dust: puffs fade out before their center passes it.
            live.set_camera_fade(1.0);
        }
        let height = height_under(crash, ground);
        let dust = GroundDust::new(crash.scale, tier, crash.seed, crash.position, &height);
        Some((name, instance, Self { dust, instance }))
    }

    /// One frame at `elapsed` seconds after the detonation. Stops the instance once the dust is
    /// over (its last puffs play out).
    pub(super) fn step(
        &mut self,
        scene: &mut VfxScene,
        crash: &CrashBurst,
        elapsed: f64,
        ground: Option<&GroundHeight>,
    ) {
        let _span = tracing::debug_span!("ground_dust_step").entered();
        if self.dust.finished() {
            return;
        }
        let Some(index) = scene.instance(self.instance).map(|i| i.def_index()) else {
            return;
        };
        let height = height_under(crash, ground);
        let mut jobs: [Vec<SpawnJob>; 4] = Default::default();
        let def = scene.library().def(index);
        self.dust.step(elapsed, crash.position, def, &height, &mut jobs);
        let slots = GROUND_DUST_EMITTERS.map(|name| def.emitters.iter().position(|e| e.name == name));
        for (jobs, slot) in jobs.iter().zip(slots) {
            if let (Some(slot), false) = (slot, jobs.is_empty()) {
                scene.push_direct_jobs(self.instance, slot, jobs);
            }
        }
        if self.dust.finished() {
            scene.stop(self.instance);
        }
    }
}

#[cfg(test)]
mod tests;
