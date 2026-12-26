// SPDX-License-Identifier: MPL-2.0
//! The T1 modal integration and the bone reconstruction (spec 141 § 4.1-4.4, § 5.7): the `f32`
//! CPU mirror of `shaders/foliage_modal.wgsl`, in the same evaluation order, with no fused
//! multiply-add, so the GPU passes are checked against it (`gpu_modal_matches_cpu_mirror`).
//!
//! - **Time stepping.** Dynamics advance on the fixed simulation tick; a frame integrates the
//!   ticks that elapsed since the last frame, at most [`MAX_TICKS_PER_FRAME`], and counts the rest
//!   as dropped ([`TickClock`]). Each mode advances by its exact zero-order-hold transition
//!   `[q, q̇] ← A [q, q̇] + B f` ([`zoh_transition`]), precomputed per species, mode and tick
//!   length ([`SpeciesTable`]).
//! - **Layout.** Modal state is stored mode-major (all plants' mode `k` contiguous) and plants are
//!   kept sorted by species ([`ModalBank`]); spec 141 § 15.3 measured the plant-major interleaved
//!   layout 5.2× slower on the Deck.
//! - **Forces.** Drag with reconfiguration and aerodynamic damping from up to four wind samples,
//!   point forces through the bone displacement shapes, and the base excitation `−Γ_k · a_g` of
//!   the shared world displacement field ([`WorldDisplacement`], zero until that field lands).
//! - **Reconstruction.** Each bone's rotation is the composition along its chain of the joint
//!   rotations by `α(b) = Σ φ_k(b) q_k + Σ_s R_b,s F_s` (exponential map, soft clamp
//!   `α_max tanh(|α| / α_max)`); a vertex blends its bone and the bone's parent by the cooked
//!   weight and the frame interpolates between the previous and the current tick.
//!
//! Original code (spec 141 § 17: Craig and Kurdila for the exact discretization, Chopra for base
//! excitation; ADR-10994).

use super::weather::StaticLoad;
use super::{MAX_PLANT_MODES, MAX_WIND_SAMPLES, NO_PARENT, PlantDynamics};

/// Ticks a frame integrates at most (spec 141 § 4.1); the rest are dropped and counted.
pub const MAX_TICKS_PER_FRAME: u32 = 4;

/// Air density, kg/m³ (sea level, 15 °C).
pub const AIR_DENSITY_KG_M3: f32 = 1.225;

/// Strouhal number of leaf flutter (spec 141 § 4.2).
pub const FLUTTER_STROUHAL: f32 = 0.2;

/// Flutter frequency clamp, Hz (spec 141 § 4.2).
pub const FLUTTER_HZ_RANGE: [f32; 2] = [2.0, 14.0];

/// The exact one-step transition of one mode, `q̈ + 2ζω q̇ + ω² q = f`, for a force held over the
/// tick (zero-order hold): `[q, q̇] ← A [q, q̇] + B f`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModeTransition {
    /// `A`, row-major.
    pub a: [f32; 4],
    /// `B`.
    pub b: [f32; 2],
}

/// The zero-order-hold transition of a unit-mass oscillator with angular frequency `omega`
/// (rad/s) and damping ratio `zeta` over `dt` seconds, computed in `f64` (under-, critically and
/// over-damped alike). Unconditionally stable at any `ω dt`.
pub fn zoh_transition(omega: f64, zeta: f64, dt: f64) -> ModeTransition {
    let omega = if omega.is_finite() { omega.max(1e-9) } else { 1e-9 };
    let zeta = if zeta.is_finite() { zeta.max(0.0) } else { 0.0 };
    let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
    let wz = zeta * omega;
    let disc = 1.0 - zeta * zeta;
    let (a00, a01, a10, a11) = if disc > 1e-9 {
        let e = (-wz * dt).exp();
        let wd = omega * disc.sqrt();
        let (sin_t, cos_t) = (wd * dt).sin_cos();
        let es = e * (sin_t / wd);
        let ec = e * cos_t;
        (ec + wz * es, es, -omega * omega * es, ec - wz * es)
    } else if disc < -1e-9 {
        // Evaluate using the two negative real roots r1 = -wz + wd and r2 = -wz - wd so the
        // exponentials stay in [0, 1] and never overflow sinh/cosh at large ω dt.
        let rt = (-disc).sqrt();
        let wd = omega * rt;
        let r1 = -omega / (zeta + rt);
        let r2 = -wz - wd;
        let e1 = (r1 * dt).exp();
        let e2 = (r2 * dt).exp();
        let es = e1 * -((-2.0 * wd * dt).exp_m1()) / (2.0 * wd);
        (e1 - r1 * es, es, -omega * omega * es, e2 + r1 * es)
    } else {
        let e = (-wz * dt).exp();
        let es = e * dt;
        (e + wz * es, es, -omega * omega * es, e - wz * es)
    };
    ModeTransition {
        a: [a00 as f32, a01 as f32, a10 as f32, a11 as f32],
        b: [((1.0 - a00) / (omega * omega)) as f32, a01 as f32],
    }
}

/// One species' run-time tables for one tick length and mode count (spec 141 § 4.1): what the
/// modal and bone passes read, flattened mode-major.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeciesTable {
    /// Modes used (≤ the model's and ≤ [`MAX_PLANT_MODES`]).
    pub modes: usize,
    /// Wind sample points (≤ [`MAX_WIND_SAMPLES`]).
    pub samples: usize,
    /// Bones.
    pub bones: usize,
    /// The tick length, seconds.
    pub dt: f32,
    /// Angular frequency per mode, rad/s.
    pub omega: Vec<f32>,
    /// Damping ratio per mode.
    pub zeta: Vec<f32>,
    /// Per-mode transitions for `dt`.
    pub transitions: Vec<ModeTransition>,
    /// Wind projections `W_k,s` (`k * samples + s`).
    pub wind_projections: Vec<[f32; 3]>,
    /// Participation factors `Γ_k` per axis.
    pub participation: Vec<[f32; 3]>,
    /// Tip displacement shapes `d_k(b)` (`k * bones + b`), for point forces.
    pub displacement_shapes: Vec<[f32; 3]>,
    /// Angle shapes `φ_k(b)` (`k * bones + b`).
    pub angle_shapes: Vec<[f32; 2]>,
    /// Static residual `R_b,s` (`b * samples + s`).
    pub residual: Vec<[[f32; 3]; 2]>,
    /// `½ ρ_air C_d A_s` per sample point (`A_s` the drag area lumped to it), N·s²/m².
    pub sample_drag: Vec<f32>,
    /// `½ ρ_air C_d A_b` per bone, N·s²/m²: the drag acts at each bone's centre of pressure on
    /// the bone's own velocity there, with the wind of its sample point (ADR-11051).
    pub bone_drag: Vec<f32>,
    /// The wind sample point each bone takes its wind from.
    pub bone_sample: Vec<u8>,
    /// Centre-of-pressure displacement shapes `w_k(b)` (`k * bones + b`): the velocity of bone
    /// `b`'s centre of pressure per unit `q̇_k`, linearized about the rest pose. Aggregated over a
    /// sample's bones by drag area they are the wind projections `W_k,s`.
    pub bone_projections: Vec<[f32; 3]>,
    /// Mass lumped to each sample point (the bones nearest it), kg: the inertial load of a base
    /// acceleration enters the residual through it.
    pub sample_mass: Vec<f32>,
    /// Object-space wind sample points.
    pub sample_points: Vec<[f32; 3]>,
    /// Reconfiguration exponent `β`.
    pub reconfiguration: f32,
    /// Leaf width, m (flutter).
    pub leaf_width_m: f32,
    /// Soft clamp `α_max`, rad.
    pub alpha_max: f32,
    /// Parent of each bone ([`NO_PARENT`] for a root).
    pub parent: Vec<u16>,
    /// Rest pivot of each bone, object space.
    pub rest_pivot: Vec<[f32; 3]>,
    /// First bending axis of each bone.
    pub axis0: Vec<[f32; 3]>,
    /// Second bending axis of each bone.
    pub axis1: Vec<[f32; 3]>,
    /// Bone tips (nearest-bone lookup of point forces).
    pub tips: Vec<[f32; 3]>,
}

impl SpeciesTable {
    /// The tables of `model` for ticks of `dt` seconds with at most `max_modes` modes.
    pub fn new(model: &PlantDynamics, dt: f32, max_modes: usize) -> Self {
        let nk = model.modes.len().min(max_modes).min(MAX_PLANT_MODES);
        let ns = model.sample_points.len().min(MAX_WIND_SAMPLES);
        let nb = model.bones.len();
        let mut area = vec![0.0f64; ns];
        let mut mass = vec![0.0f64; ns];
        for bone in &model.bones {
            if let Some(a) = area.get_mut(usize::from(bone.sample)) {
                *a += f64::from(bone.drag_area_m2);
            }
            if let Some(m) = mass.get_mut(usize::from(bone.sample)) {
                *m += f64::from(bone.mass_kg);
            }
        }
        let cd = f64::from(model.params.drag_coefficient);
        let rho = f64::from(AIR_DENSITY_KG_M3);
        let ns_model = model.sample_points.len();
        // w_k(b) = Σ over the joints j from b to the root of (φ_k(j)₀ a₀(j) + φ_k(j)₁ a₁(j)) ×
        // (cop(b) − pivot(j)): a joint rotation moves every point above it.
        let axis1: Vec<[f32; 3]> = model.bones.iter().map(|b| b.axis1().map(|c| c as f32)).collect();
        let mut bone_projections = vec![[0.0f32; 3]; nk * nb];
        for (b, bone) in model.bones.iter().enumerate() {
            let cop = bone.center_of_pressure;
            for k in 0..nk {
                let mut w = [0.0f32; 3];
                let mut j = b;
                for _ in 0..nb {
                    let phi = model.angle_shapes[k * nb + j];
                    let a = model.bones[j].axis0;
                    let c = axis1[j];
                    let u = [
                        phi[0] * a[0] + phi[1] * c[0],
                        phi[0] * a[1] + phi[1] * c[1],
                        phi[0] * a[2] + phi[1] * c[2],
                    ];
                    let p = model.bones[j].pivot;
                    let d = cross3(u, [cop[0] - p[0], cop[1] - p[1], cop[2] - p[2]]);
                    w = [w[0] + d[0], w[1] + d[1], w[2] + d[2]];
                    let parent = usize::from(model.bones[j].parent);
                    if parent >= nb {
                        break;
                    }
                    j = parent;
                }
                bone_projections[k * nb + b] = w;
            }
        }
        Self {
            modes: nk,
            samples: ns,
            bones: nb,
            dt,
            omega: model.modes[..nk].iter().map(|m| m.omega).collect(),
            zeta: model.modes[..nk].iter().map(|m| m.zeta).collect(),
            transitions: model.modes[..nk]
                .iter()
                .map(|m| zoh_transition(f64::from(m.omega), f64::from(m.zeta), f64::from(dt)))
                .collect(),
            wind_projections: (0..nk)
                .flat_map(|k| (0..ns).map(move |s| (k, s)))
                .map(|(k, s)| model.wind_projections[k * ns_model + s])
                .collect(),
            participation: model.modes[..nk].iter().map(|m| m.participation).collect(),
            displacement_shapes: model.displacement_shapes[..nk * nb].to_vec(),
            angle_shapes: model.angle_shapes[..nk * nb].to_vec(),
            residual: (0..nb)
                .flat_map(|b| (0..ns).map(move |s| (b, s)))
                .map(|(b, s)| model.residual[b * ns_model + s])
                .collect(),
            sample_drag: area.iter().map(|a| (0.5 * rho * cd * a) as f32).collect(),
            bone_drag: model
                .bones
                .iter()
                .map(|b| (0.5 * rho * cd * f64::from(b.drag_area_m2)) as f32)
                .collect(),
            bone_sample: model.bones.iter().map(|b| b.sample).collect(),
            bone_projections,
            sample_mass: mass.iter().map(|m| *m as f32).collect(),
            sample_points: model.sample_points[..ns].to_vec(),
            reconfiguration: model.params.reconfiguration_exponent.clamp(-1.0, 0.0),
            leaf_width_m: model.params.leaf_width_m.max(1e-3),
            alpha_max: model.params.alpha_max_rad.max(1e-3),
            parent: model.bones.iter().map(|b| b.parent).collect(),
            rest_pivot: model.bones.iter().map(|b| b.pivot).collect(),
            axis0: model.bones.iter().map(|b| b.axis0).collect(),
            axis1,
            tips: model.bones.iter().map(|b| b.tip).collect(),
        }
    }

    /// The bone whose segment is nearest the object-space point `p` (point forces, § 4.2).
    pub fn nearest_bone(&self, p: [f32; 3]) -> u16 {
        let mut best = (f32::INFINITY, 0u16);
        for b in 0..self.bones {
            let d = seg_dist2(p, self.rest_pivot[b], self.tips[b]);
            if d < best.0 {
                best = (d, b as u16);
            }
        }
        best.1
    }
}

fn seg_dist2(p: [f32; 3], a: [f32; 3], b: [f32; 3]) -> f32 {
    let ab = sub3(b, a);
    let ap = sub3(p, a);
    let l = dot3(ab, ab);
    let t = if l > 0.0 {
        (dot3(ap, ab) / l).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let d = sub3(ap, scale3(ab, t));
    dot3(d, d)
}

/// The wind a plant sees this tick at each of its sample points: `xyz` velocity in m/s (object
/// axes, which are world axes for an unrotated plant) and `w` the turbulence intensity `I_u`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlantInput {
    /// Per sample point `[u.x, u.y, u.z, I_u]`.
    pub wind: [[f32; 4]; MAX_WIND_SAMPLES],
    /// The ground acceleration under the root, m/s² (`∂²D/∂t²` of the world displacement field).
    pub ground_acceleration: [f32; 3],
    /// The root's ride and tilt on the displaced ground ([`GroundMotion::root_frame`]).
    pub root: RootFrame,
}

impl PlantInput {
    /// A plant in a uniform wind `velocity` (m/s) with turbulence intensity `intensity`, on still
    /// ground.
    pub fn uniform(velocity: [f32; 3], intensity: f32) -> Self {
        let w = [velocity[0], velocity[1], velocity[2], intensity];
        Self {
            wind: [w; MAX_WIND_SAMPLES],
            ..Self::default()
        }
    }

    /// This input with the ground motion `g` under the root.
    pub fn with_ground(mut self, g: &GroundMotion) -> Self {
        if !g.is_zero() {
            self.ground_acceleration = g.acceleration;
            self.root = g.root_frame();
        }
        self
    }
}

/// A force at a bone for one tick (an impulse source, a test push; spec 141 § 4.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointForce {
    /// The plant's index in the bank.
    pub plant: u32,
    /// The bone it acts on.
    pub bone: u16,
    /// The force, newtons.
    pub force: [f32; 3],
}

/// The T1 modal state of many plants of several species (spec 141 § 4.1): mode-major `[q, q̇]`
/// for the previous and the current tick, the sample-point forces of each tick (the static
/// residual of the displayed pose) and the flutter phase.
#[derive(Clone, Debug)]
pub struct ModalBank {
    species: Vec<SpeciesTable>,
    plant_species: Vec<u32>,
    stride_modes: usize,
    state: [Vec<[f32; 2]>; 2],
    forces: [Vec<[f32; 3]>; 2],
    flutter: [Vec<f32>; 2],
    /// Constant per-plant loads (rain and snow weight, spec 141 § 10; ADR-11116).
    loads: Vec<StaticLoad>,
    cur: usize,
    ticks: u64,
    resets: u64,
}

impl ModalBank {
    /// A bank at rest. `plant_species[i]` indexes `species`; the plants should be sorted by species
    /// (the GPU layout, [`ModalBank::is_sorted_by_species`]); out-of-range species clamp to the last.
    pub fn new(species: Vec<SpeciesTable>, plant_species: Vec<u32>) -> Self {
        let stride_modes = species.iter().map(|s| s.modes).max().unwrap_or(0);
        let last = species.len().saturating_sub(1) as u32;
        let plant_species: Vec<u32> = plant_species.into_iter().map(|s| s.min(last)).collect();
        let n = plant_species.len();
        Self {
            species,
            plant_species,
            stride_modes,
            state: [vec![[0.0; 2]; n * stride_modes], vec![[0.0; 2]; n * stride_modes]],
            forces: [
                vec![[0.0; 3]; n * MAX_WIND_SAMPLES],
                vec![[0.0; 3]; n * MAX_WIND_SAMPLES],
            ],
            flutter: [vec![0.0; n], vec![0.0; n]],
            loads: vec![StaticLoad::default(); n],
            cur: 0,
            ticks: 0,
            resets: 0,
        }
    }

    /// Plants in the bank.
    pub fn plants(&self) -> usize {
        self.plant_species.len()
    }

    /// The mode stride of the state arrays (the largest species' mode count).
    pub fn stride_modes(&self) -> usize {
        self.stride_modes
    }

    /// The species tables.
    pub fn species(&self) -> &[SpeciesTable] {
        &self.species
    }

    /// The species of each plant.
    pub fn plant_species(&self) -> &[u32] {
        &self.plant_species
    }

    /// Whether the plants are sorted by species (the dispatch order spec 141 § 15.3 requires).
    pub fn is_sorted_by_species(&self) -> bool {
        self.plant_species.windows(2).all(|w| w[0] <= w[1])
    }

    /// Ticks integrated since the bank was made.
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// States reset to rest because they became non-finite (0 in a stable run).
    pub fn resets(&self) -> u64 {
        self.resets
    }

    /// `[q, q̇]` of plant `i`, mode `k`, on the current (`previous == false`) or previous tick.
    pub fn mode_state(&self, i: usize, k: usize, previous: bool) -> [f32; 2] {
        let s = if previous { 1 - self.cur } else { self.cur };
        self.state[s]
            .get(k * self.plants() + i)
            .copied()
            .unwrap_or([0.0; 2])
    }

    /// The modal coordinates `q` of plant `i` (its species' modes).
    pub fn q(&self, i: usize, previous: bool) -> Vec<f32> {
        let modes = self.species_of(i).map_or(0, |s| s.modes);
        (0..modes).map(|k| self.mode_state(i, k, previous)[0]).collect()
    }

    /// The sample-point forces of plant `i` on the current or previous tick, newtons.
    pub fn forces(&self, i: usize, previous: bool) -> [[f32; 3]; MAX_WIND_SAMPLES] {
        let s = if previous { 1 - self.cur } else { self.cur };
        let mut out = [[0.0; 3]; MAX_WIND_SAMPLES];
        if let Some(src) = self.forces[s].get(i * MAX_WIND_SAMPLES..(i + 1) * MAX_WIND_SAMPLES) {
            out.copy_from_slice(src);
        }
        out
    }

    /// The flutter phase of plant `i`, radians in `[0, 2π)`.
    pub fn flutter_phase(&self, i: usize, previous: bool) -> f32 {
        let s = if previous { 1 - self.cur } else { self.cur };
        self.flutter[s].get(i).copied().unwrap_or(0.0)
    }

    /// The raw mode-major state of the current tick (`k * plants + i`), as the GPU stores it.
    pub fn raw_state(&self, previous: bool) -> &[[f32; 2]] {
        let s = if previous { 1 - self.cur } else { self.cur };
        &self.state[s]
    }

    /// Sets plant `i`'s state (a promotion from T0, spec 141 § 8.4): `q[k]`, `qd[k]` for its modes.
    /// The previous tick takes the same values, so the first drawn frame does not jump.
    pub fn set_plant_state(&mut self, i: usize, q: &[f32], qd: &[f32]) {
        let n = self.plants();
        for k in 0..self.stride_modes {
            let v = [
                q.get(k).copied().unwrap_or(0.0),
                qd.get(k).copied().unwrap_or(0.0),
            ];
            for s in &mut self.state {
                if let Some(slot) = s.get_mut(k * n + i) {
                    *slot = v;
                }
            }
        }
    }

    /// Adds `dq[k]`, `dqd[k]` to plant `i`'s current-tick state (a T2 release, spec 141 § 6.3
    /// item 4); the previous tick keeps its values.
    pub fn add_plant_state(&mut self, i: usize, dq: &[f32], dqd: &[f32]) {
        let n = self.plants();
        let cur = self.cur;
        for k in 0..self.stride_modes {
            if let Some(slot) = self.state[cur].get_mut(k * n + i) {
                slot[0] += dq.get(k).copied().unwrap_or(0.0);
                slot[1] += dqd.get(k).copied().unwrap_or(0.0);
            }
        }
    }

    /// Sets plant `i`'s constant load (rain and snow weight, [`StaticLoad`]), added on every tick
    /// until changed: its generalized forces to the modes, its sample forces to the residual.
    /// The GPU modal pass does not read it yet (ADR-11116): weather-loaded plants run on this
    /// mirror.
    pub fn set_static_load(&mut self, i: usize, load: StaticLoad) {
        if let Some(slot) = self.loads.get_mut(i) {
            *slot = load;
        }
    }

    /// Plant `i`'s constant load.
    pub fn static_load(&self, i: usize) -> StaticLoad {
        self.loads.get(i).copied().unwrap_or_default()
    }

    /// Replaces the species tables (a weather change re-tunes the frequencies, spec 141 § 10.1);
    /// every plant keeps its state. A table with a different mode or bone count is refused.
    pub fn set_species_table(&mut self, species: usize, table: SpeciesTable) -> bool {
        match self.species.get_mut(species) {
            Some(old)
                if old.modes == table.modes && old.bones == table.bones && old.samples == table.samples =>
            {
                *old = table;
                true
            }
            _ => false,
        }
    }

    /// Rescales plant `i`'s stored modal coordinates and velocities (both kept ticks) by
    /// `scale[k]` per mode `k` so `shape * q` stays continuous when a species table's mode
    /// normalization changes (spec 141 § 4.1, § 10.1).
    pub fn scale_plant_state(&mut self, i: usize, scale: &[f64]) {
        let n = self.plants();
        if i >= n {
            return;
        }
        for (k, &factor) in scale.iter().enumerate().take(self.stride_modes) {
            if !(factor.is_finite() && factor > 0.0) {
                continue;
            }
            for buf in &mut self.state {
                if let Some(slot) = buf.get_mut(k * n + i) {
                    slot[0] = (f64::from(slot[0]) * factor) as f32;
                    slot[1] = (f64::from(slot[1]) * factor) as f32;
                }
            }
        }
    }

    fn species_of(&self, i: usize) -> Option<&SpeciesTable> {
        self.plant_species
            .get(i)
            .and_then(|s| self.species.get(*s as usize))
    }

    /// Advances every plant one tick. `inputs[i]` is plant `i`'s wind and ground motion (missing
    /// entries are calm and still); `points` are this tick's point forces.
    pub fn step(&mut self, inputs: &[PlantInput], points: &[PointForce]) {
        let n = self.plants();
        let stride = self.stride_modes;
        let (cur, next) = (self.cur, 1 - self.cur);
        let mut extra = vec![0.0f32; n * stride];
        for p in points {
            let i = p.plant as usize;
            let Some(sp) = self.species_of(i) else {
                continue;
            };
            let b = usize::from(p.bone);
            if b >= sp.bones {
                continue;
            }
            for k in 0..sp.modes {
                extra[i * stride + k] += dot3(sp.displacement_shapes[k * sp.bones + b], p.force);
            }
        }
        let calm = PlantInput::default();
        let (state_in, state_out) = split_pair(&mut self.state, cur, next);
        let (_, forces_out) = split_pair(&mut self.forces, cur, next);
        let (flutter_in, flutter_out) = split_pair(&mut self.flutter, cur, next);
        let mut resets = 0u64;
        for i in 0..n {
            let s = self.plant_species[i] as usize;
            let Some(sp) = self.species.get(s) else {
                continue;
            };
            let input = inputs.get(i).unwrap_or(&calm);
            let mut fs = [[0.0f32; 3]; MAX_WIND_SAMPLES];
            let mut genf = [0.0f32; MAX_PLANT_MODES];
            plant_forces(sp, input, |k| state_in[k * n + i], &mut fs, &mut genf);
            let load = &self.loads[i];
            for (f, l) in fs.iter_mut().zip(&load.sample).take(sp.samples) {
                *f = [f[0] + l[0], f[1] + l[1], f[2] + l[2]];
            }
            let mut finite = true;
            for k in 0..sp.modes {
                let f = genf[k] + extra[i * stride + k] + load.modal[k];
                let t = &sp.transitions[k];
                let st = state_in[k * n + i];
                let out = [
                    t.a[0] * st[0] + t.a[1] * st[1] + t.b[0] * f,
                    t.a[2] * st[0] + t.a[3] * st[1] + t.b[1] * f,
                ];
                finite &= out[0].is_finite() && out[1].is_finite();
                state_out[k * n + i] = out;
            }
            if !finite {
                resets += 1;
                for k in 0..sp.modes {
                    state_out[k * n + i] = [0.0; 2];
                }
                fs = [[0.0; 3]; MAX_WIND_SAMPLES];
            }
            forces_out[i * MAX_WIND_SAMPLES..(i + 1) * MAX_WIND_SAMPLES].copy_from_slice(&fs);
            flutter_out[i] = advance_flutter(flutter_in[i], sp, input);
        }
        self.resets += resets;
        self.cur = next;
        self.ticks += 1;
    }
}

fn split_pair<T>(pair: &mut [Vec<T>; 2], read: usize, write: usize) -> (&[T], &mut [T]) {
    let (a, b) = pair.split_at_mut(1);
    if read == 0 && write == 1 {
        (&a[0], &mut b[0])
    } else {
        (&b[0], &mut a[0])
    }
}

/// The sample-point forces `F_s` (drag with reconfiguration on the relative velocity, plus the
/// inertial load of the base acceleration for the residual) and the generalized forces `f_k` of
/// one plant, in the GPU's order.
fn plant_forces(
    sp: &SpeciesTable,
    input: &PlantInput,
    state: impl Fn(usize) -> [f32; 2],
    fs: &mut [[f32; 3]; MAX_WIND_SAMPLES],
    genf: &mut [f32; MAX_PLANT_MODES],
) {
    let exponent = 1.0 + sp.reconfiguration;
    let a_g = input.ground_acceleration;
    let ground = a_g != [0.0; 3];
    // The drag of each bone on its own relative velocity at its centre of pressure (the plant's
    // own velocity there damps it: aerodynamic damping), with the wind of its sample point. The
    // sample forces are the sums over each sample's bones (ADR-11051: a sample's mean velocity
    // averages away independent branches' motion, and with it their damping).
    let mut drag = [[0.0f32; 3]; MAX_WIND_SAMPLES];
    genf.fill(0.0);
    for b in 0..sp.bones {
        let c = sp.bone_drag[b];
        let s = usize::from(sp.bone_sample[b]);
        if c <= 0.0 || s >= sp.samples {
            continue;
        }
        let mut v = [0.0f32; 3];
        for k in 0..sp.modes {
            let w = sp.bone_projections[k * sp.bones + b];
            let qd = state(k)[1];
            v = [v[0] + w[0] * qd, v[1] + w[1] * qd, v[2] + w[2] * qd];
        }
        let u = input.wind[s];
        let rel = [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
        let mag = dot3(rel, rel).sqrt();
        let g = if mag > 0.0 { c * mag.powf(exponent) } else { 0.0 };
        let f = [g * rel[0], g * rel[1], g * rel[2]];
        drag[s] = [drag[s][0] + f[0], drag[s][1] + f[1], drag[s][2] + f[2]];
        for (k, out) in genf.iter_mut().enumerate().take(sp.modes) {
            *out += dot3(sp.bone_projections[k * sp.bones + b], f);
        }
    }
    for (s, (out, f)) in fs.iter_mut().zip(drag).enumerate().take(sp.samples) {
        *out = if ground {
            // The residual sees the inertial load of the base acceleration lumped per sample.
            let m = sp.sample_mass[s];
            [f[0] - m * a_g[0], f[1] - m * a_g[1], f[2] - m * a_g[2]]
        } else {
            f
        };
    }
    if ground {
        for (k, out) in genf.iter_mut().enumerate().take(sp.modes) {
            *out -= dot3(sp.participation[k], a_g);
        }
    }
}

fn advance_flutter(psi: f32, sp: &SpeciesTable, input: &PlantInput) -> f32 {
    let top = input.wind[sp.samples.saturating_sub(1)];
    let speed = (top[0] * top[0] + top[1] * top[1] + top[2] * top[2]).sqrt();
    let hz = (FLUTTER_STROUHAL * speed / sp.leaf_width_m).clamp(FLUTTER_HZ_RANGE[0], FLUTTER_HZ_RANGE[1]);
    let tau = std::f32::consts::TAU;
    let next = psi + tau * hz * sp.dt;
    if next >= tau { next - tau } else { next }
}

/// Counts the fixed ticks a frame integrates (spec 141 § 4.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickClock {
    last: Option<u64>,
    /// Ticks dropped because more than [`MAX_TICKS_PER_FRAME`] elapsed between two frames.
    pub dropped_ticks: u64,
    /// Ticks integrated in total.
    pub integrated_ticks: u64,
}

impl TickClock {
    /// Seeds the clock's last seen tick if no tick has been processed yet.
    pub(crate) fn seed_if_unset(&mut self, tick: u64) {
        if self.last.is_none() {
            self.last = Some(tick);
        }
    }

    /// The ticks to integrate this frame, with `current_tick` the simulation tick now. The first
    /// call integrates one tick; a clock that went backwards integrates none.
    pub fn advance(&mut self, current_tick: u64) -> u32 {
        let elapsed = match self.last {
            None => 1,
            Some(last) if current_tick > last => current_tick - last,
            Some(_) => 0,
        };
        self.last = Some(current_tick.max(self.last.unwrap_or(0)));
        let run = elapsed.min(u64::from(MAX_TICKS_PER_FRAME));
        self.dropped_ticks += elapsed - run;
        self.integrated_ticks += run;
        run as u32
    }
}

/// The shared world displacement field (spec 141 § 5.7) as foliage reads it: one field drives
/// terrain, water, lava, scatter, foliage and grass. Foliage has no mechanism of its own;
/// [`ZeroDisplacement`] answers when no displacement field provider is active.
pub trait WorldDisplacement {
    /// The ground's motion under world `x`, `z` at simulation time `tick` (fractional ticks
    /// allowed).
    fn ground_motion(&self, x: f32, z: f32, tick: f64) -> GroundMotion;
}

/// The ground's motion at one point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroundMotion {
    /// Displacement `D`, metres.
    pub displacement: [f32; 3],
    /// Slope of the displaced ground, `[∂D_y/∂x, ∂D_y/∂z]`.
    pub slope: [f32; 2],
    /// Acceleration `∂²D/∂t²`, m/s².
    pub acceleration: [f32; 3],
}

impl GroundMotion {
    /// Whether the ground is at rest here (every component exactly zero).
    pub fn is_zero(&self) -> bool {
        self.displacement == [0.0; 3] && self.slope == [0.0; 2] && self.acceleration == [0.0; 3]
    }

    /// The root frame: the root rides the displacement and tilts with the displaced ground normal.
    pub fn root_frame(&self) -> RootFrame {
        if self.displacement == [0.0; 3] && self.slope == [0.0; 2] {
            return RootFrame::IDENTITY;
        }
        let n = normalize3([-self.slope[0], 1.0, -self.slope[1]]);
        // Rotation taking +Y to n: axis = Y × n, cos = n.y.
        let axis = [n[2], 0.0, -n[0]];
        let s = dot3(axis, axis).sqrt();
        let tilt = if s > 0.0 {
            let angle = s.atan2(n[1]);
            let h = 0.5 * angle;
            let k = h.sin() / s;
            [axis[0] * k, axis[1] * k, axis[2] * k, h.cos()]
        } else {
            [0.0, 0.0, 0.0, 1.0]
        };
        RootFrame {
            translation: self.displacement,
            tilt,
        }
    }
}

/// Default world displacement field when no displacement provider is active: zero everywhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZeroDisplacement;

impl WorldDisplacement for ZeroDisplacement {
    fn ground_motion(&self, _x: f32, _z: f32, _tick: f64) -> GroundMotion {
        GroundMotion::default()
    }
}

/// The plant's root frame: `x ↦ tilt (x − root_pivot) + root_pivot + translation`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RootFrame {
    /// Root displacement, metres.
    pub translation: [f32; 3],
    /// Tilt quaternion `[x, y, z, w]` about the root pivot.
    pub tilt: [f32; 4],
}

impl RootFrame {
    /// No ride, no tilt.
    pub const IDENTITY: Self = Self {
        translation: [0.0; 3],
        tilt: [0.0, 0.0, 0.0, 1.0],
    };
}

impl Default for RootFrame {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// One bone's posed transform as the bone pass writes it: `x ↦ rotate(rotation, x − rest_pivot)
/// + pivot` (two `vec4` per bone per tick on the GPU).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoneXform {
    /// Rotation quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// The bone's posed pivot, object space.
    pub pivot: [f32; 3],
}

/// The unclamped joint bending angles `[α₀, α₁]` of bone `b` along its two local bending axes
/// (`α = Σ_k φ_k(b) q_k + Σ_s R_b,s F_s`), radians.
pub fn raw_angle_vec(sp: &SpeciesTable, b: usize, q: &[f32], forces: &[[f32; 3]]) -> [f32; 2] {
    let mut a0 = 0.0f32;
    let mut a1 = 0.0f32;
    for k in 0..sp.modes {
        let phi = sp.angle_shapes[k * sp.bones + b];
        let qk = q.get(k).copied().unwrap_or(0.0);
        a0 += phi[0] * qk;
        a1 += phi[1] * qk;
    }
    for s in 0..sp.samples {
        let r = sp.residual[b * sp.samples + s];
        let f = forces.get(s).copied().unwrap_or([0.0; 3]);
        a0 += dot3(r[0], f);
        a1 += dot3(r[1], f);
    }
    [a0, a1]
}

/// The joint rotation of bone `b`: `α = Σ_k φ_k(b) q_k + Σ_s R_b,s F_s`, softly clamped to
/// `α_max`, as a quaternion.
pub fn local_rotation(sp: &SpeciesTable, b: usize, q: &[f32], forces: &[[f32; 3]]) -> [f32; 4] {
    let [a0, a1] = raw_angle_vec(sp, b, q, forces);
    let x0 = sp.axis0[b];
    let x1 = sp.axis1[b];
    let v = [
        a0 * x0[0] + a1 * x1[0],
        a0 * x0[1] + a1 * x1[1],
        a0 * x0[2] + a1 * x1[2],
    ];
    let m = dot3(v, v).sqrt();
    if m > 0.0 {
        let clamped = sp.alpha_max * (m / sp.alpha_max).tanh();
        let h = 0.5 * clamped;
        let k = h.sin() / m;
        [v[0] * k, v[1] * k, v[2] * k, h.cos()]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// The joint rotation of bone `b` with an additive permanent plastic bend `plastic` (radians along
/// `axis0` / `axis1`). Falls back bit-for-bit to [`local_rotation`] when `plastic` is zero.
pub fn local_rotation_with_plastic(
    sp: &SpeciesTable,
    b: usize,
    q: &[f32],
    forces: &[[f32; 3]],
    plastic: [f32; 2],
) -> [f32; 4] {
    if plastic[0] == 0.0 && plastic[1] == 0.0 {
        return local_rotation(sp, b, q, forces);
    }
    let [mut a0, mut a1] = raw_angle_vec(sp, b, q, forces);
    a0 += plastic[0];
    a1 += plastic[1];
    let x0 = sp.axis0[b];
    let x1 = sp.axis1[b];
    let v = [
        a0 * x0[0] + a1 * x1[0],
        a0 * x0[1] + a1 * x1[1],
        a0 * x0[2] + a1 * x1[2],
    ];
    let m = dot3(v, v).sqrt();
    if m > 0.0 {
        let cap = sp.alpha_max.max(super::blowdown::MAX_PERMANENT_LEAN_RAD);
        let clamped = cap * (m / cap).tanh();
        let h = 0.5 * clamped;
        let k = h.sin() / m;
        [v[0] * k, v[1] * k, v[2] * k, h.cos()]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// The displayed (clamped) joint angle magnitude `|α(b)|` of bone `b`, radians.
pub fn displayed_angle(sp: &SpeciesTable, b: usize, q: &[f32], forces: &[[f32; 3]]) -> f32 {
    let r = local_rotation(sp, b, q, forces);
    2.0 * dot3([r[0], r[1], r[2]], [r[0], r[1], r[2]]).sqrt().atan2(r[3])
}

/// Every bone's posed transform for modal coordinates `q`, sample forces `forces` and the root
/// frame `root` (spec 141 § 4.3-4.4, § 5.7), composed along each chain from the bone up to its
/// root in the order the GPU bone pass uses.
pub fn bone_transforms(
    sp: &SpeciesTable,
    q: &[f32],
    forces: &[[f32; 3]],
    root: &RootFrame,
) -> Vec<BoneXform> {
    let local: Vec<[f32; 4]> = (0..sp.bones).map(|b| local_rotation(sp, b, q, forces)).collect();
    (0..sp.bones)
        .map(|b| compose_chain(sp, b, |a| local[a], root))
        .collect()
}

/// Every bone's posed transform with additive per-bone plastic bend `plastic` (empty or shorter
/// slices default missing entries to `[0.0, 0.0]`).
pub fn bone_transforms_with_plastic(
    sp: &SpeciesTable,
    q: &[f32],
    forces: &[[f32; 3]],
    root: &RootFrame,
    plastic: &[[f32; 2]],
) -> Vec<BoneXform> {
    if plastic.is_empty() {
        return bone_transforms(sp, q, forces, root);
    }
    let local: Vec<[f32; 4]> = (0..sp.bones)
        .map(|b| {
            let p = plastic.get(b).copied().unwrap_or([0.0; 2]);
            local_rotation_with_plastic(sp, b, q, forces, p)
        })
        .collect();
    (0..sp.bones)
        .map(|b| compose_chain(sp, b, |a| local[a], root))
        .collect()
}

/// Composes bone `b`'s chain walking up to its root (no stack): `R = L_root ⋯ L_b` and the posed
/// pivot by the Horner form `p_b = p_root + L_root((p_1 − p_root) + L_1(⋯))`.
pub(crate) fn compose_chain(
    sp: &SpeciesTable,
    b: usize,
    local: impl Fn(usize) -> [f32; 4],
    root: &RootFrame,
) -> BoneXform {
    let mut rot = local(b);
    let mut acc = [0.0f32; 3];
    let mut child = b;
    let mut parent = sp.parent[b];
    let mut guard = 0usize;
    while parent != NO_PARENT && guard < sp.bones {
        let p = usize::from(parent);
        let lp = local(p);
        acc = quat_rotate(lp, add3(sub3(sp.rest_pivot[child], sp.rest_pivot[p]), acc));
        rot = quat_mul(lp, rot);
        child = p;
        parent = sp.parent[p];
        guard += 1;
    }
    let base = sp.rest_pivot[child];
    if *root == RootFrame::IDENTITY {
        BoneXform {
            rotation: rot,
            pivot: add3(base, acc),
        }
    } else {
        BoneXform {
            rotation: quat_mul(root.tilt, rot),
            pivot: add3(add3(base, root.translation), quat_rotate(root.tilt, acc)),
        }
    }
}

/// A rest-space point carried by bone `b` under `xf`.
pub fn transform_point(xf: &BoneXform, rest_pivot: [f32; 3], p: [f32; 3]) -> [f32; 3] {
    add3(quat_rotate(xf.rotation, sub3(p, rest_pivot)), xf.pivot)
}

/// A vertex's posed position (spec 141 § 4.4): its bone and the bone's parent blended by the
/// cooked weight (`parent_weight / 255`).
pub fn deform_vertex(
    sp: &SpeciesTable,
    bones: &[BoneXform],
    bone: u16,
    parent_weight: u8,
    rest: [f32; 3],
) -> [f32; 3] {
    let b = usize::from(bone);
    let (Some(own), Some(rp)) = (bones.get(b), sp.rest_pivot.get(b)) else {
        return rest;
    };
    let p_own = transform_point(own, *rp, rest);
    let w = f32::from(parent_weight) / 255.0;
    let parent = sp.parent.get(b).copied().unwrap_or(NO_PARENT);
    if parent == NO_PARENT || w <= 0.0 {
        return p_own;
    }
    let pi = usize::from(parent);
    match (bones.get(pi), sp.rest_pivot.get(pi)) {
        (Some(par), Some(prp)) => {
            let p_par = transform_point(par, *prp, rest);
            [0, 1, 2].map(|c| (1.0 - w) * p_own[c] + w * p_par[c])
        }
        _ => p_own,
    }
}

/// A vertex at the frame's tick fraction `frac` (0 = the previous tick, 1 = the current one):
/// the two posed positions interpolated linearly, so the path is continuous across ticks.
pub fn interpolate_vertex(
    sp: &SpeciesTable,
    previous: &[BoneXform],
    current: &[BoneXform],
    bone: u16,
    parent_weight: u8,
    rest: [f32; 3],
    frac: f32,
) -> [f32; 3] {
    let a = deform_vertex(sp, previous, bone, parent_weight, rest);
    let b = deform_vertex(sp, current, bone, parent_weight, rest);
    let t = frac.clamp(0.0, 1.0);
    [0, 1, 2].map(|c| a[c] + (b[c] - a[c]) * t)
}

pub(crate) fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

/// `q v q*` as `v + 2w (u × v) + 2 u × (u × v)`.
pub(crate) fn quat_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let u = [q[0], q[1], q[2]];
    let t = scale3(cross3(u, v), 2.0);
    add3(add3(v, scale3(t, q[3])), cross3(u, t))
}

pub(crate) fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

pub(crate) fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn normalize3(a: [f32; 3]) -> [f32; 3] {
    let l = dot3(a, a).sqrt();
    if l > 0.0 { scale3(a, 1.0 / l) } else { a }
}
