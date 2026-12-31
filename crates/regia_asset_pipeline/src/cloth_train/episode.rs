// SPDX-License-Identifier: MPL-2.0
//! One simulated garment: the learned solver loop with contact and step truncation, in `f64`.
//!
//! An iteration does what the runtime solver does, then evaluates the incremental potential at the
//! proposed positions. That potential is the training loss; its gradient goes back through the one network
//! pass that made the proposal, and no further.

use regia_core::glam::{DVec3, Vec3};
use regia_physics::cloth::learned::contact::{
    BodyProxy, ContactMesh, ContactPairs, ContactParams, ContactState, contact_energy_and_grad,
    extract_pairs_cpu,
};
use regia_physics::cloth::learned::dat::{DatParams, DatState, truncate_cpu};
use regia_physics::cloth::learned::guard::{
    GpuGuardTriangle, MAX_SUBSTEP_DISPLACEMENT, SolverFault, all_finite, check_edges, guard_triangles,
};
use regia_physics::cloth::learned::net::NetGraph;
use regia_physics::cloth::learned::ref_energy::evaluate_total_energy_f64;
use regia_physics::cloth::learned::solver::LearnedSolverParams;
use regia_physics::cloth::learned::weights::ClothNetMeta;
use regia_physics::cloth::learned::{LearnedEnergyMesh, LearnedEnergyParams, MIN_LOG_SCALE};
use serde::{Deserialize, Serialize};

use super::backprop::{NetTape, encode_inputs};
use super::body::{Body, PosedBody};
use super::dataset::CheckedDataset;
use super::error::ClothTrainError;
use super::garments::{Garment, GarmentSpec};
use super::motion::Clip;
use super::rng::SeededRng;

/// Air density times half the drag coefficient of cloth seen edge to face, in kg/m³.
const DRAG: f64 = 0.5 * 1.2 * 0.3;
/// Edge length over rest length above which an edge counts as overstretched (spec 55 § 11.10).
const OVERSTRETCHED: f64 = 2.5;
/// Share of overstretched edges that ends an episode (spec 55 § 11.10).
const OVERSTRETCHED_SHARE: f64 = 0.05;
/// Pair capacity per vertex, twice the runtime default, so that no pair is dropped in training.
const PAIRS_PER_VERTEX: u32 = 32;
/// Garments drawn for one episode before the generator gives up.
const GENERATION_ATTEMPTS: u64 = 32;

/// Everything about an episode that does not change while it runs.
pub struct Scene {
    /// The body.
    pub body: Body,
    /// The motion of the body.
    pub clip: Clip,
    /// The mesh of the energy terms.
    pub mesh: LearnedEnergyMesh,
    /// Positions at the start of the episode.
    pub rest: Vec<DVec3>,
    /// Network iterations per substep.
    pub iterations: u32,
    garment: Option<Garment>,
    vertex_area: Vec<f64>,
    pinned: Vec<bool>,
    graph: NetGraph,
    edges: Vec<([u32; 2], f64)>,
    guard: Vec<GpuGuardTriangle>,
    contact_mesh: ContactMesh,
    contact: ContactParams,
    self_contact: bool,
    energy: LearnedEnergyParams,
    solver: LearnedSolverParams,
    dat: DatParams,
    net: ClothNetMeta,
}

/// Settings of a scene besides body, garment and motion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneSettings {
    /// Substep length in seconds.
    pub dt: f64,
    /// Network iterations per substep.
    pub iterations: u32,
    /// Whether the cloth collides with itself and between layers.
    pub self_contact: bool,
}

impl Scene {
    /// Puts a garment on a body.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the mesh is refused.
    pub fn new(
        body: Body,
        garment: Garment,
        clip: Clip,
        settings: SceneSettings,
    ) -> Result<Self, ClothTrainError> {
        let (mesh, rest) = (garment.mesh.clone(), garment.rest.clone());
        let mut scene = Self::from_mesh(body, mesh, rest, clip, settings)?;
        scene.garment = Some(garment);
        Ok(scene)
    }

    /// Puts any mesh near a body; its pose targets stay at `rest`.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the mesh is refused.
    pub fn from_mesh(
        body: Body,
        mesh: LearnedEnergyMesh,
        rest: Vec<DVec3>,
        clip: Clip,
        settings: SceneSettings,
    ) -> Result<Self, ClothTrainError> {
        let energy = LearnedEnergyParams {
            dt: settings.dt as f32,
            ..LearnedEnergyParams::default()
        };
        let solver = LearnedSolverParams {
            energy,
            iterations: settings.iterations,
            ..LearnedSolverParams::default()
        };
        let contact = ContactParams {
            dt: energy.dt,
            query_radius: solver.query_radius,
            max_vt_pairs: rest.len() as u32 * PAIRS_PER_VERTEX,
            max_ee_pairs: rest.len() as u32 * PAIRS_PER_VERTEX,
            ..ContactParams::for_vertex_count(rest.len())
        };
        let dat = DatParams {
            gamma: solver.gamma,
            truncation_radius: solver.truncation_radius(),
            refresh_radius: solver.refresh_radius(),
            ..DatParams::default()
        };
        let mut edges: Vec<[u32; 2]> = Vec::new();
        for t in &mesh.triangles {
            for k in 0..3 {
                let (u, v) = (t.indices[k], t.indices[(k + 1) % 3]);
                edges.push([u.min(v), u.max(v)]);
            }
        }
        edges.sort_unstable();
        edges.dedup();
        let mut vertex_area = vec![0.0; rest.len()];
        for t in &mesh.triangles {
            for i in t.indices {
                vertex_area[i as usize] += f64::from(t.area) / 3.0;
            }
        }
        Ok(Self {
            body,
            clip,
            iterations: settings.iterations,
            garment: None,
            vertex_area,
            pinned: mesh.vertices.iter().map(|v| v.pin).collect(),
            graph: NetGraph::from_mesh(&mesh)?,
            edges: edges
                .into_iter()
                .map(|e| (e, rest[e[0] as usize].distance(rest[e[1] as usize])))
                .collect(),
            guard: guard_triangles(&mesh),
            contact_mesh: ContactMesh::from_energy_mesh(&mesh, 0, &[])?,
            contact,
            self_contact: settings.self_contact,
            energy,
            solver,
            dat,
            net: ClothNetMeta::default(),
            mesh,
            rest,
        })
    }

    /// Draws the scene with the keys `key`; the same keys give the same scene.
    ///
    /// # Errors
    /// [`ClothTrainError::ConfigInvalid`] when the data set is empty or no usable garment comes up.
    pub fn sample(dataset: &CheckedDataset, key: [u64; 3]) -> Result<Self, ClothTrainError> {
        if dataset.garments.is_empty() || dataset.clips.is_empty() {
            return Err(ClothTrainError::ConfigInvalid(
                "the data set needs a garment and a motion".to_owned(),
            ));
        }
        let mut last = None;
        for attempt in 0..GENERATION_ATTEMPTS {
            let mut rng = SeededRng::keyed(&[key[0], key[1], key[2], attempt]);
            let kind = dataset.garments[rng.index(dataset.garments.len())];
            let clip = Clip::sample(dataset.clips[rng.index(dataset.clips.len())], &mut rng);
            let body = Body::sample(&mut rng);
            let settings = SceneSettings {
                dt: rng.log_range(1.0 / 300.0, 1.0 / 120.0),
                iterations: 5 + rng.index(26) as u32,
                self_contact: rng.chance(0.7),
            };
            match Garment::generate(&GarmentSpec::sample(kind, &mut rng), &body) {
                Ok(garment) => return Self::new(body, garment, clip, settings),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| ClothTrainError::ConfigInvalid("no garment was generated".to_owned())))
    }

    /// Substep length in seconds.
    #[must_use]
    pub fn dt(&self) -> f64 {
        f64::from(self.energy.dt)
    }

    /// Vertex triangles, for intersection counts.
    #[must_use]
    pub fn triangles(&self) -> Vec<[u32; 3]> {
        self.mesh.triangles.iter().map(|t| t.indices).collect()
    }

    fn pose(&self, substep: u32) -> PosedBody {
        self.body.place(&self.clip.pose(f64::from(substep) * self.dt()))
    }

    fn targets(&self, pose: &PosedBody) -> Vec<DVec3> {
        match &self.garment {
            Some(garment) => garment.targets(&self.body, pose),
            None => self.rest.clone(),
        }
    }

    /// Drag of the air that the figure would run through, at the start of a substep.
    fn wind_forces(&self, x: &[DVec3], v: &[DVec3]) -> Vec<DVec3> {
        let mut normals = vec![DVec3::ZERO; x.len()];
        for t in &self.mesh.triangles {
            let [a, b, c] = t.indices.map(|i| x[i as usize]);
            let n = (b - a).cross(c - a);
            for i in t.indices {
                normals[i as usize] += n;
            }
        }
        let air = DVec3::NEG_Z * self.clip.travel_speed();
        normals
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let n = n.normalize_or_zero();
                let through = (air - v[i]).dot(n);
                n * (DRAG * through.abs() * through * self.vertex_area[i])
            })
            .collect()
    }

    fn pairs(&self, x_ref: &[DVec3]) -> ContactPairs {
        if self.self_contact {
            extract_pairs_cpu(&self.contact_mesh, &self.contact, &narrow(x_ref), &[])
        } else {
            ContactPairs::default()
        }
    }

    fn overstretched(&self, x: &[DVec3]) -> bool {
        let over = |([a, b], rest): &&([u32; 2], f64)| {
            x[*a as usize].distance(x[*b as usize]) > OVERSTRETCHED * rest
        };
        self.edges.iter().filter(over).count() as f64 > OVERSTRETCHED_SHARE * self.edges.len() as f64
    }

    fn log_scale_bounds(&self) -> (f64, f64) {
        (f64::from(MIN_LOG_SCALE), f64::from(self.solver.log_scale_cap()))
    }
}

fn narrow(values: &[DVec3]) -> Vec<Vec3> {
    values.iter().map(|v| v.as_vec3()).collect()
}

/// The part of an episode that a checkpoint has to keep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeState {
    /// Keys the scene was drawn with.
    pub key: [u64; 3],
    /// Substeps after which the episode ends.
    pub horizon: u32,
    /// Current substep.
    pub substep: u32,
    /// Next iteration of the substep.
    pub iteration: u32,
    /// Positions.
    pub x: Vec<DVec3>,
    /// Velocities at the start of the substep.
    pub v: Vec<DVec3>,
    /// Positions at the start of the substep, before pins moved.
    pub x_start: Vec<DVec3>,
    /// Positions at the last pair refresh.
    pub x_ref: Vec<DVec3>,
    /// Gradient of the previous iteration.
    pub prev_grad: Vec<DVec3>,
    /// Update of the previous iteration.
    pub prev_update: Vec<DVec3>,
    /// Log step scale of the previous iteration.
    pub prev_log_scale: [f64; 3],
}

/// What stays fixed during a substep. Derived from the scene and the state.
struct Substep {
    targets: Vec<DVec3>,
    proxies: Vec<BodyProxy>,
    wind: Vec<DVec3>,
    x_inertial: Vec<DVec3>,
    pairs: ContactPairs,
    /// Added to the potential so that gravity and wind count from the inertial prediction.
    offset: f64,
}

/// Result of one iteration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Iterated {
    /// The proposal was accepted.
    Accepted {
        /// Incremental potential at the proposal in joules; zero when no gradient was asked for.
        loss: f64,
        /// Whether a substep ended with this iteration.
        substep_ended: bool,
    },
    /// The guard refused the state; nothing was committed.
    Refused(SolverFault),
}

/// A running garment.
pub struct Episode {
    /// The fixed part.
    pub scene: Scene,
    /// The moving part.
    pub state: EpisodeState,
    substep: Substep,
}

impl Episode {
    /// Starts `scene` at rest.
    #[must_use]
    pub fn start(scene: Scene, key: [u64; 3], horizon: u32) -> Self {
        let zero = vec![DVec3::ZERO; scene.rest.len()];
        let state = EpisodeState {
            key,
            horizon,
            substep: 0,
            iteration: 0,
            x: scene.rest.clone(),
            v: zero.clone(),
            x_start: scene.rest.clone(),
            x_ref: scene.rest.clone(),
            prev_grad: zero.clone(),
            prev_update: zero,
            prev_log_scale: [0.0; 3],
        };
        let substep = derive(&scene, &state);
        let mut episode = Self {
            scene,
            state,
            substep,
        };
        episode.begin_substep();
        episode
    }

    /// Continues from a saved state.
    ///
    /// # Errors
    /// [`ClothTrainError::CheckpointInvalid`] when the state does not fit the scene.
    pub fn resume(scene: Scene, state: EpisodeState) -> Result<Self, ClothTrainError> {
        let n = scene.rest.len();
        let vectors = [
            &state.x,
            &state.v,
            &state.x_start,
            &state.x_ref,
            &state.prev_grad,
            &state.prev_update,
        ];
        if vectors.iter().any(|v| v.len() != n || !all_finite(v)) {
            return Err(ClothTrainError::CheckpointInvalid(
                "an episode does not fit its garment".to_owned(),
            ));
        }
        let substep = derive(&scene, &state);
        Ok(Self {
            scene,
            state,
            substep,
        })
    }

    /// Whether the episode reached its horizon.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.state.substep >= self.state.horizon
    }

    /// Pose targets at the end of the current substep.
    #[must_use]
    pub fn targets(&self) -> &[DVec3] {
        &self.substep.targets
    }

    /// Positions at the end of the last finished substep, before the pins moved on.
    #[must_use]
    pub fn frame_positions(&self) -> &[DVec3] {
        &self.state.x_start
    }

    /// Positions the substep would reach without any force.
    #[must_use]
    pub fn x_inertial(&self) -> &[DVec3] {
        &self.substep.x_inertial
    }

    fn begin_substep(&mut self) {
        let (floor, cap) = self.scene.log_scale_bounds();
        let state = &mut self.state;
        state.iteration = 0;
        state.x_start.clone_from(&state.x);
        state.prev_grad.fill(DVec3::ZERO);
        state.prev_update.fill(DVec3::ZERO);
        state.prev_log_scale = self
            .scene
            .net
            .log_scale_init
            .map(|v| f64::from(v).clamp(floor, cap));
        let targets = self.scene.targets(&self.scene.pose(state.substep + 1));
        for ((x, target), pin) in state.x.iter_mut().zip(&targets).zip(&self.scene.pinned) {
            if *pin {
                *x = *target;
            }
        }
        state.x_ref.clone_from(&state.x);
        self.substep = derive(&self.scene, &self.state);
    }

    fn end_substep(&mut self) {
        let dt = self.scene.dt();
        let damping = (-f64::from(self.scene.solver.damping) * dt).exp();
        let state = &mut self.state;
        for (i, v) in state.v.iter_mut().enumerate() {
            *v = if self.scene.pinned[i] {
                DVec3::ZERO
            } else {
                (state.x[i] - state.x_start[i]) / dt * damping
            };
        }
        state.substep += 1;
        self.begin_substep();
    }

    /// Puts the garment on its pose targets at rest, as the runtime guard does, and goes on with the next
    /// substep.
    pub fn reset_to_pose(&mut self) {
        self.state.x.clone_from(&self.substep.targets);
        self.state.v.fill(DVec3::ZERO);
        self.state.substep += 1;
        self.begin_substep();
    }

    /// Incremental potential at `x` and its gradient; pinned vertices get no gradient. `lag` are the
    /// positions that fix the friction forces.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the energy refuses the state.
    pub fn potential(&self, x: &[DVec3], lag: &[DVec3]) -> Result<(f64, Vec<DVec3>), ClothTrainError> {
        let (scene, now) = (&self.scene, &self.substep);
        let energy = evaluate_total_energy_f64(
            &scene.mesh,
            x,
            &now.x_inertial,
            &now.targets,
            &now.wind,
            &scene.energy,
            true,
        )?;
        let state = ContactState {
            positions: x,
            start: &self.state.x_start,
            body: &[],
            body_start: &[],
            proxies: &now.proxies,
        };
        let mut contact_grad = vec![DVec3::ZERO; x.len()];
        let contact = contact_energy_and_grad(
            &scene.contact_mesh,
            &scene.contact,
            &now.pairs,
            &state,
            lag,
            &mut contact_grad,
        );
        let mut grad = energy.gradients;
        for ((g, c), pin) in grad.iter_mut().zip(&contact_grad).zip(&scene.pinned) {
            if !*pin {
                *g += *c;
            }
        }
        Ok((energy.breakdown.total() + contact + now.offset, grad))
    }

    /// Network inputs at the current positions, and the potential gradient they hold.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the energy refuses the state.
    pub fn net_inputs(&self) -> Result<(Vec<f64>, Vec<DVec3>), ClothTrainError> {
        let state = &self.state;
        let (_, grad) = self.potential(&state.x, &state.x)?;
        let input = encode_inputs(
            &grad,
            &state.prev_grad,
            &state.prev_update,
            state.prev_log_scale,
            &self.scene.pinned,
            f64::from(self.scene.net.rms_eps),
        );
        Ok((input, grad))
    }

    /// Runs the network on `input`.
    #[must_use]
    pub fn run_net(&self, params: &[f64], input: Vec<f64>) -> NetTape {
        NetTape::forward(
            params,
            &self.scene.graph,
            input,
            f64::from(self.scene.net.layernorm_eps),
        )
    }

    /// The message graph of the network.
    #[must_use]
    pub fn graph(&self) -> &NetGraph {
        &self.scene.graph
    }

    /// Update and log scale that a network pass proposes.
    #[must_use]
    pub fn proposal(&self, tape: &NetTape) -> (Vec<DVec3>, [f64; 3]) {
        let (floor, cap) = self.scene.log_scale_bounds();
        let (before, change) = (self.state.prev_log_scale, tape.increment());
        let log_scale = std::array::from_fn(|k| (before[k] + change[k]).clamp(floor, cap));
        let scale = DVec3::from_array(log_scale.map(f64::exp));
        let update = self.scene.pinned.iter().enumerate();
        let update = update.map(|(i, pin)| {
            if *pin {
                DVec3::ZERO
            } else {
                scale * tape.direction(i)
            }
        });
        (update.collect(), log_scale)
    }

    /// Potential at the proposal of `tape`. With `grads`, adds the gradient with respect to every network
    /// parameter.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the energy refuses the state.
    pub fn loss(
        &self,
        params: &[f64],
        tape: &NetTape,
        grads: Option<&mut [f64]>,
    ) -> Result<f64, ClothTrainError> {
        let (update, log_scale) = self.proposal(tape);
        let x: Vec<DVec3> = self.state.x.iter().zip(&update).map(|(x, u)| *x + *u).collect();
        let (loss, d_x) = self.potential(&x, &self.state.x)?;
        if let Some(grads) = grads
            && loss.is_finite()
            && all_finite(&d_x)
        {
            let scale = DVec3::from_array(log_scale.map(f64::exp));
            let d_direction: Vec<DVec3> = d_x.iter().map(|g| scale * *g).collect();
            // d exp(s) * direction / ds is the update itself. A clamped scale does not move.
            let along: DVec3 = d_x.iter().zip(&update).map(|(g, u)| *g * *u).sum();
            let (floor, cap) = self.scene.log_scale_bounds();
            let change = tape.increment();
            let d_increment = std::array::from_fn(|k| {
                let raw = self.state.prev_log_scale[k] + change[k];
                if raw > floor && raw < cap { along[k] } else { 0.0 }
            });
            tape.backward(params, &self.scene.graph, &d_direction, d_increment, grads);
        }
        Ok(loss)
    }

    /// Runs one iteration with the network `params`. With `grads`, evaluates the loss and adds its
    /// gradient.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the energy refuses the mesh.
    pub fn iterate(
        &mut self,
        params: &[f64],
        grads: Option<&mut [f64]>,
    ) -> Result<Iterated, ClothTrainError> {
        let outcome = self.solve(params, grads)?;
        self.close(outcome);
        Ok(outcome)
    }

    /// [`Episode::iterate`] without a gradient; also returns the potential at the accepted positions.
    ///
    /// # Errors
    /// [`ClothTrainError::Cloth`] when the energy refuses the mesh.
    pub fn iterate_measured(&mut self, params: &[f64]) -> Result<(Iterated, f64), ClothTrainError> {
        let outcome = self.solve(params, None)?;
        let potential = self.potential(&self.state.x, &self.state.x)?.0;
        self.close(outcome);
        Ok((outcome, potential))
    }

    /// Starts the next substep after the last iteration of this one.
    fn close(&mut self, outcome: Iterated) {
        if let Iterated::Accepted {
            substep_ended: true, ..
        } = outcome
        {
            self.end_substep();
        }
    }

    /// The iteration itself; leaves the substep open.
    fn solve(&mut self, params: &[f64], grads: Option<&mut [f64]>) -> Result<Iterated, ClothTrainError> {
        let (input, grad) = self.net_inputs()?;
        if !all_finite(&grad) {
            return Ok(Iterated::Refused(SolverFault::NonFinite));
        }
        let tape = self.run_net(params, input);
        let (update, log_scale) = self.proposal(&tape);
        if !all_finite(&update) || log_scale.iter().any(|v| !v.is_finite()) {
            return Ok(Iterated::Refused(SolverFault::NonFinite));
        }
        let loss = match grads {
            Some(grads) => self.loss(params, &tape, Some(grads))?,
            None => 0.0,
        };
        if !loss.is_finite() {
            return Ok(Iterated::Refused(SolverFault::NonFinite));
        }

        let state = &self.state;
        let (from, reference) = (narrow(&state.x), narrow(&state.x_ref));
        let to: Vec<Vec3> = state
            .x
            .iter()
            .zip(&update)
            .map(|(x, u)| (*x + *u).as_vec3())
            .collect();
        let step = truncate_cpu(
            &self.scene.contact_mesh,
            &self.substep.pairs,
            &self.scene.dat,
            &DatState {
                positions: &from,
                proposal: &to,
                x_ref: &reference,
                body: &[],
                proxies: &self.substep.proxies,
            },
        );
        let next: Vec<DVec3> = step.next.iter().map(|p| p.as_dvec3()).collect();
        let limit = f64::from(MAX_SUBSTEP_DISPLACEMENT);
        let far = next
            .iter()
            .zip(&state.x_start)
            .zip(&self.scene.pinned)
            .any(|((x, start), pin)| !*pin && x.distance(*start) > limit);
        if far {
            return Ok(Iterated::Refused(SolverFault::Explosion));
        }
        let last = state.iteration + 1 >= self.scene.iterations;
        if last && let Some(fault) = check_edges(&next, &self.scene.guard) {
            return Ok(Iterated::Refused(fault));
        }

        let state = &mut self.state;
        for ((x, new), pin) in state.x.iter_mut().zip(next).zip(&self.scene.pinned) {
            if !*pin {
                *x = new;
            }
        }
        state.prev_grad = grad;
        state.prev_update = update;
        state.prev_log_scale = log_scale;
        state.iteration += 1;
        if !last && step.refresh_needed {
            self.state.x_ref.clone_from(&self.state.x);
            self.substep.pairs = self.scene.pairs(&self.state.x_ref);
        }
        Ok(Iterated::Accepted {
            loss,
            substep_ended: last,
        })
    }

    /// Whether so many edges are overstretched that the episode should end.
    #[must_use]
    pub fn overstretched(&self) -> bool {
        self.scene.overstretched(&self.state.x)
    }
}

fn derive(scene: &Scene, state: &EpisodeState) -> Substep {
    let (start, end) = (scene.pose(state.substep), scene.pose(state.substep + 1));
    let dt = scene.dt();
    let friction = scene.mesh.vertices.first().map_or(0.0, |v| v.friction);
    let x_inertial: Vec<DVec3> = state
        .x_start
        .iter()
        .zip(&state.v)
        .map(|(x, v)| *x + dt * *v)
        .collect();
    let wind = scene.wind_forces(&state.x_start, &state.v);
    let gravity = scene.energy.gravity.as_dvec3();
    let offset = x_inertial
        .iter()
        .zip(&wind)
        .zip(&scene.mesh.vertices)
        .map(|((x, f), v)| (f64::from(v.mass) * gravity + f64::from(scene.energy.wind_scale) * *f).dot(*x))
        .sum();
    Substep {
        targets: scene.targets(&end),
        proxies: scene.body.proxies(&start, &end, friction),
        wind,
        x_inertial,
        pairs: scene.pairs(&state.x_ref),
        offset,
    }
}
