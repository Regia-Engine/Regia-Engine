// SPDX-License-Identifier: MPL-2.0
//! Node-beam frames: a chassis as point masses joined by beams that stretch, yield and break, so it
//! can bend, twist and stay bent under load.
//!
//! # Model
//!
//! A frame is a set of **nodes** (a mass, a position and a velocity each) and **beams** (two-node
//! members that carry force along their own axis only). Bending and torsion stiffness of the whole
//! frame come from triangulation, as in a truss. A beam's force is
//! `stiffness * (length - rest length) + damping * (rate of length change)`. When its elastic
//! stretch passes the yield stretch the beam **flows**: its rest length moves so the elastic
//! stretch stays on the yield surface, the yield stretch grows with the accumulated flow (linear
//! hardening), and the new rest length stays when the load goes away. When the total elongation
//! since it was built reaches the break strain the beam **breaks** and carries no force again.
//! Beams never break in compression, and a beam stops flowing shorter once its rest length is a
//! quarter of its built length (it then pushes back elastically, standing in for crushed metal).
//!
//! # Units and parameters
//!
//! SI throughout: meters, kilograms, seconds, newtons.
//!
//! | Value | Unit | Meaning |
//! |---|---|---|
//! | node mass | kg | lumped mass, above zero |
//! | node position, velocity | m, m/s | world space at build time |
//! | [`BeamMaterial::axial_rigidity`] | N | `E A`: Young's modulus times section area; beam stiffness is `E A / length` |
//! | [`BeamMaterial::damping_time`] | s | beam damping is `stiffness * damping_time` |
//! | [`BeamMaterial::yield_strain`] | 1 | elastic strain at first yield; infinite never yields |
//! | [`BeamMaterial::hardening`] | 1 | plastic modulus as a fraction of the elastic modulus |
//! | [`BeamMaterial::break_strain`] | 1 | elongation over built length at which the beam breaks; infinite never breaks |
//! | [`BeamDef::stiffness`] | N/m | axial spring rate |
//! | [`BeamDef::damping`] | N·s/m | axial damper rate |
//! | [`ContactPlane::offset`] | m | the plane is `normal · p = offset`, solid on the negative side |
//! | [`ContactPlane::friction`] | 1 | Coulomb friction coefficient |
//! | [`StepInput::dt`] | s | frame time, split into [`SolverConfig::substeps`] equal substeps |
//! | [`StepInput::gravity`] | m/s² | acceleration applied to every node |
//!
//! # Budgets
//!
//! A frame holds at most [`MAX_NODES`] nodes and [`MAX_BEAMS`] beams; [`NodeBeamFrame::new`] refuses
//! more with [`NodeBeamError::TooManyNodes`] or [`NodeBeamError::TooManyBeams`]. A step uses at most
//! eight substeps and at most eight linear solves per substep, and the first [`MAX_PLANES`] valid
//! contact planes. The cost of a solve grows with the square of the frame's graph bandwidth: a grid
//! is cheap, a frame whose every node is joined to every other is not.
//!
//! # Integration
//!
//! Each substep is one backward (implicit) Euler step of the whole frame: the node velocities at the
//! end of the substep solve a symmetric positive definite linear system built from the node masses
//! and each beam's stiffness and damping along its current axis. The system is banded after a
//! bandwidth-reducing node ordering and is factored directly in `f64`, so the step stays stable for
//! steel stiffness at 60 Hz for any substep count from one to eight. Yielding is solved in the same
//! system: a yielding beam enters with its secant stiffness (elastic stretch after the return to
//! the yield surface, over the trial stretch), and the solve repeats until the secant stiffnesses
//! settle. Contact with planes is part of the system too: a node on a plane loses its velocity
//! component into the plane, holds still while friction can hold it, and otherwise slides against a
//! drag equal to the Coulomb limit. Backward Euler removes energy from fast vibration, so a frame
//! rings less after an impact than a real one, and fewer beams yield than a lossless integrator
//! would report.
//!
//! # Determinism
//!
//! The step is fixed-order `f32` state with `f64` arithmetic built from IEEE operations only: the
//! same frame and inputs give the same bits on every platform. [`step_frames`] steps separate
//! frames on several workers; each frame is solved alone, so the result does not depend on the
//! worker count. A frame saves through [`DetState`](crate::state::DetState) and digests through
//! [`StateHash`].
//!
//! # Precision
//!
//! Node positions are stored relative to [`NodeBeamFrame::anchor`], a whole-meter offset that
//! follows the frame's center of mass, so a frame keeps sub-micrometer position steps far from the
//! world origin. A node's world position is `anchor + position`.

mod band;
mod builder;
mod real;
mod rigid;
mod solver;
mod state;

use core::fmt;
use std::sync::{Mutex, PoisonError};

pub use builder::{BoxFrameDef, StiffRegion};
pub use rigid::RigidFit;

use crate::solver::tasks::{MAX_WORKERS, TaskExecutor};
use crate::{Mode, Quaternion, StateHash, Vec3};
use real::{V3, add_scaled, dot, length, narrow, scale, sub, wide};
use solver::Scratch;

/// Most nodes one frame may hold.
pub const MAX_NODES: usize = 256;
/// Most beams one frame may hold.
pub const MAX_BEAMS: usize = 2048;
/// Most contact planes one step uses; valid planes after these are ignored.
pub const MAX_PLANES: usize = 64;
/// Most substeps per step.
pub const MAX_SUBSTEPS: u8 = 8;
/// Most linear solves per substep.
pub const MAX_ITERATIONS: u8 = 8;

/// Why a frame, a frame description or a call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeBeamError {
    /// The description has more nodes than [`MAX_NODES`].
    TooManyNodes {
        /// Nodes asked for.
        count: usize,
        /// The budget.
        max: usize,
    },
    /// The description has more beams than [`MAX_BEAMS`].
    TooManyBeams {
        /// Beams asked for.
        count: usize,
        /// The budget.
        max: usize,
    },
    /// Substeps or iterations are zero or above eight.
    BadConfig {
        /// Substeps asked for.
        substeps: u8,
        /// Iterations asked for.
        iterations: u8,
    },
    /// A node index is out of range, or a node has a non-finite value or a mass that is not above
    /// zero.
    BadNode {
        /// The node's index.
        node: usize,
    },
    /// A beam joins a node to itself or to a missing node, has no length, or has a stiffness,
    /// damping, yield, hardening or break value outside its range.
    BadBeam {
        /// The beam's index.
        beam: usize,
    },
    /// A frame description cannot be built: no nodes, empty bounds, a zero cell count, or a mass
    /// or region value outside its range.
    BadFrame {
        /// What is wrong, in plain words.
        reason: &'static str,
    },
    /// A load or its resulting force or velocity is not finite.
    BadInput,
}

impl NodeBeamError {
    /// The stable error code.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::TooManyNodes { .. } => "node_beam_too_many_nodes",
            Self::TooManyBeams { .. } => "node_beam_too_many_beams",
            Self::BadConfig { .. } => "node_beam_bad_config",
            Self::BadNode { .. } => "node_beam_bad_node",
            Self::BadBeam { .. } => "node_beam_bad_beam",
            Self::BadFrame { .. } => "node_beam_bad_frame",
            Self::BadInput => "node_beam_bad_input",
        }
    }
}

impl fmt::Display for NodeBeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::TooManyNodes { count, max } => {
                write!(
                    f,
                    "a node-beam frame holds at most {max} nodes, {count} were given"
                )
            }
            Self::TooManyBeams { count, max } => {
                write!(
                    f,
                    "a node-beam frame holds at most {max} beams, {count} were given"
                )
            }
            Self::BadConfig { substeps, iterations } => write!(
                f,
                "substeps and iterations must be 1 to 8, got {substeps} substeps and {iterations} iterations"
            ),
            Self::BadNode { node } => write!(
                f,
                "node {node} is out of range, not finite, or has a mass that is not above zero"
            ),
            Self::BadBeam { beam } => write!(
                f,
                "beam {beam} has a bad end node, no length, or a material value outside its range"
            ),
            Self::BadFrame { reason } => write!(f, "the frame description cannot be built: {reason}"),
            Self::BadInput => f.write_str("a load or its resulting force or velocity is not finite"),
        }
    }
}

impl std::error::Error for NodeBeamError {}

/// What a beam is made of, per unit length, so one material serves beams of any length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeamMaterial {
    /// `E A` in newtons: Young's modulus times section area. A beam's stiffness is this over its
    /// length.
    pub axial_rigidity: f32,
    /// Seconds; a beam's damping is its stiffness times this.
    pub damping_time: f32,
    /// Elastic strain at first yield. `f32::INFINITY` never yields.
    pub yield_strain: f32,
    /// Plastic modulus as a fraction of the elastic modulus: how fast the yield strain grows with
    /// accumulated flow. Zero is perfectly plastic.
    pub hardening: f32,
    /// Elongation over built length at which the beam breaks. `f32::INFINITY` never breaks.
    pub break_strain: f32,
}

impl BeamMaterial {
    /// A thin-walled square structural steel tube, about 50 mm wide with a 2 mm wall
    /// (`E` 200 GPa, 380 mm² of section), yielding near 300 MPa and breaking at 20 % elongation.
    pub const STEEL_TUBE: Self = Self {
        axial_rigidity: 7.6e7,
        damping_time: 2.0e-4,
        yield_strain: 0.0015,
        hardening: 0.02,
        break_strain: 0.2,
    };

    fn is_valid(&self) -> bool {
        self.axial_rigidity.is_finite()
            && self.axial_rigidity > 0.0
            && self.damping_time.is_finite()
            && self.damping_time >= 0.0
            && self.yield_strain >= 0.0
            && self.hardening.is_finite()
            && self.hardening >= 0.0
            && self.break_strain > 0.0
    }
}

/// One node of a frame description.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeDef {
    /// World position, m.
    pub position: Vec3,
    /// World velocity, m/s.
    pub velocity: Vec3,
    /// Mass, kg, above zero.
    pub mass: f32,
    /// A pinned node never moves: it holds its position against any load.
    pub pinned: bool,
}

/// One beam of a frame description.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeamDef {
    /// First end node.
    pub a: u16,
    /// Second end node.
    pub b: u16,
    /// Length at which the beam carries no force, m.
    pub rest_length: f32,
    /// Axial spring rate, N/m.
    pub stiffness: f32,
    /// Axial damper rate, N·s/m.
    pub damping: f32,
    /// Elastic strain at first yield. `f32::INFINITY` never yields.
    pub yield_strain: f32,
    /// Plastic modulus as a fraction of the elastic modulus.
    pub hardening: f32,
    /// Elongation over built length at which the beam breaks. `f32::INFINITY` never breaks.
    pub break_strain: f32,
}

impl BeamDef {
    fn is_valid(&self, node_count: usize) -> bool {
        self.a != self.b
            && usize::from(self.a) < node_count
            && usize::from(self.b) < node_count
            && self.rest_length.is_finite()
            && self.rest_length > 0.0
            && self.stiffness.is_finite()
            && self.stiffness > 0.0
            && self.damping.is_finite()
            && self.damping >= 0.0
            && self.yield_strain >= 0.0
            && self.hardening.is_finite()
            && self.hardening >= 0.0
            && self.break_strain > 0.0
    }
}

/// A frame as plain values: the nodes and beams [`NodeBeamFrame::new`] builds from.
///
/// The description itself has no budget; [`NodeBeamFrame::new`] checks it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameDef {
    /// The nodes, in index order.
    pub nodes: Vec<NodeDef>,
    /// The beams, in index order. Beams break in ascending index order within a substep.
    pub beams: Vec<BeamDef>,
}

impl FrameDef {
    /// An empty description.
    pub const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            beams: Vec::new(),
        }
    }

    /// Adds a free node at rest and returns its index.
    pub fn add_node(&mut self, position: Vec3, mass: f32) -> usize {
        self.nodes.push(NodeDef {
            position,
            velocity: Vec3::ZERO,
            mass,
            pinned: false,
        });
        self.nodes.len() - 1
    }

    /// Adds a beam of `material` between nodes `a` and `b`, at rest at their current distance, and
    /// returns its index. Several beams may join the same two nodes.
    pub fn add_beam(&mut self, a: usize, b: usize, material: &BeamMaterial) -> Result<usize, NodeBeamError> {
        let index = self.beams.len();
        let node = |node: usize| match u16::try_from(node) {
            Ok(short) if node < self.nodes.len() => Ok(short),
            _ => Err(NodeBeamError::BadNode { node }),
        };
        let (short_a, short_b) = (node(a)?, node(b)?);
        let span = length(sub(wide(self.nodes[b].position), wide(self.nodes[a].position)));
        let rest_length = span as f32;
        let stiffness = material.axial_rigidity / rest_length;
        let beam = BeamDef {
            a: short_a,
            b: short_b,
            rest_length,
            stiffness,
            damping: stiffness * material.damping_time,
            yield_strain: material.yield_strain,
            hardening: material.hardening,
            break_strain: material.break_strain,
        };
        if !material.is_valid() || !beam.is_valid(self.nodes.len()) {
            return Err(NodeBeamError::BadBeam { beam: index });
        }
        self.beams.push(beam);
        Ok(index)
    }

    /// Rotates every node position and velocity by `rotation` about the origin, then moves the
    /// positions by `translation`.
    pub fn place(&mut self, rotation: Quaternion, translation: Vec3) {
        for node in &mut self.nodes {
            node.position = rotation.rotate(node.position) + translation;
            node.velocity = rotation.rotate(node.velocity);
        }
    }

    /// Sets every node's velocity to the rigid motion with velocity `linear` at the point `about`
    /// and angular velocity `angular` (rad/s).
    pub fn set_motion(&mut self, linear: Vec3, angular: Vec3, about: Vec3) {
        for node in &mut self.nodes {
            node.velocity = linear + angular.cross(node.position - about);
        }
    }
}

/// How a frame's step is split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SolverConfig {
    /// Substeps per step, 1 to 8. More substeps follow fast contact and yielding more closely and
    /// cost one linear solve each.
    pub substeps: u8,
    /// Linear solves a substep may spend refining yielding and sliding friction, 1 to 8. A change
    /// of which nodes touch which planes may use up to eight whatever this is.
    pub iterations: u8,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            substeps: 8,
            iterations: 3,
        }
    }
}

impl SolverConfig {
    fn check(self) -> Result<(), NodeBeamError> {
        let range = 1..=MAX_SUBSTEPS;
        if range.contains(&self.substeps) && (1..=MAX_ITERATIONS).contains(&self.iterations) {
            Ok(())
        } else {
            Err(NodeBeamError::BadConfig {
                substeps: self.substeps,
                iterations: self.iterations,
            })
        }
    }
}

/// A fixed half-space the nodes cannot enter: the ground, a wall.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContactPlane {
    /// The plane's normal, pointing out of the solid side. Any length above zero; a plane with a
    /// zero or non-finite normal is ignored.
    pub normal: Vec3,
    /// The plane is the points `p` with `normal · p = offset` (m, for a unit normal).
    pub offset: f32,
    /// Coulomb friction coefficient; negative or non-finite counts as zero.
    pub friction: f32,
}

/// What one step applies to a frame.
#[derive(Debug, Clone, Copy)]
pub struct StepInput<'a> {
    /// Frame time, s. A step with a time that is not finite and above zero does nothing.
    pub dt: f32,
    /// Acceleration applied to every node, m/s².
    pub gravity: Vec3,
    /// Planes the nodes collide with, in world space.
    pub planes: &'a [ContactPlane],
}

/// One beam's state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeamState {
    /// First end node.
    pub a: usize,
    /// Second end node.
    pub b: usize,
    /// Length at which the beam now carries no force, m. Moves when the beam flows.
    pub rest_length: f32,
    /// Rest length when the frame was built, m.
    pub built_length: f32,
    /// `(rest_length - built_length) / built_length`: positive after stretching flow, negative
    /// after crushing flow, exactly zero while the beam has never flowed.
    pub plastic_strain: f32,
    /// Accumulated flow of either sign over built length; it raises the yield strain by
    /// `hardening` times this.
    pub hardening_strain: f32,
    /// Whether the beam has broken.
    pub broken: bool,
}

/// One beam breaking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakEvent {
    /// The frame's step count when the beam broke (the first step is 0).
    pub step: u64,
    /// The substep inside that step.
    pub substep: u8,
    /// The beam's index.
    pub beam: u16,
}

/// A beam's constants and saved state.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Beam {
    a: u16,
    b: u16,
    stiffness: f32,
    damping: f32,
    yield_strain: f32,
    hardening: f32,
    break_strain: f32,
    /// Rest length at build time, m.
    built_length: f64,
    /// Rest length now, m. Kept in `f64` so many small flow increments add up without bias.
    rest_length: f64,
    /// Accumulated flow over built length.
    hardening_strain: f64,
    broken: bool,
}

/// A simulated node-beam frame.
///
/// Build one from a [`FrameDef`] (by hand, or from [`BoxFrameDef::build`]), then call
/// [`NodeBeamFrame::step`] once per fixed tick. See the [module docs](self) for the model and units.
#[derive(Debug)]
pub struct NodeBeamFrame {
    config: SolverConfig,
    /// Whole-meter world offset of the stored positions.
    anchor: [i32; 3],
    step_count: u64,
    /// Rotation of the best-fit rigid motion since the frame was built.
    rotation: Quaternion,
    positions: Vec<Vec3>,
    velocities: Vec<Vec3>,
    masses: Vec<f32>,
    pinned: Vec<bool>,
    /// Force on each node for the next step, N.
    forces: Vec<Vec3>,
    /// Each node's position relative to the center of mass when the frame was built.
    rest_offsets: Vec<Vec3>,
    /// Whether the node ended its last substep sliding on a plane.
    slid: Vec<bool>,
    /// Whether the node was predicted to reach a plane last substep and ended it free.
    released: Vec<bool>,
    /// Friction impulse limit of the node's last substep in contact, N·s; zero when it was free.
    friction_limit: Vec<f64>,
    beams: Vec<Beam>,
    break_log: Vec<BreakEvent>,
    scratch: Scratch,
}

/// The saved parts of a frame, before validation.
struct FrameParts {
    config: SolverConfig,
    anchor: [i32; 3],
    step_count: u64,
    rotation: Quaternion,
    positions: Vec<Vec3>,
    velocities: Vec<Vec3>,
    masses: Vec<f32>,
    pinned: Vec<bool>,
    forces: Vec<Vec3>,
    rest_offsets: Vec<Vec3>,
    slid: Vec<bool>,
    released: Vec<bool>,
    friction_limit: Vec<f64>,
    beams: Vec<Beam>,
    break_log: Vec<BreakEvent>,
}

impl NodeBeamFrame {
    /// Builds a frame from `def`.
    ///
    /// Refuses a description over the node or beam budget, a bad `config`, an empty description,
    /// and any node or beam with a value outside its range, each with a named error.
    pub fn new(def: &FrameDef, config: SolverConfig) -> Result<Self, NodeBeamError> {
        let node_count = def.nodes.len();
        if node_count > MAX_NODES {
            return Err(NodeBeamError::TooManyNodes {
                count: node_count,
                max: MAX_NODES,
            });
        }
        if def.beams.len() > MAX_BEAMS {
            return Err(NodeBeamError::TooManyBeams {
                count: def.beams.len(),
                max: MAX_BEAMS,
            });
        }
        config.check()?;
        if node_count == 0 {
            return Err(NodeBeamError::BadFrame {
                reason: "the frame has no nodes",
            });
        }
        for (node, n) in def.nodes.iter().enumerate() {
            if !(n.position.is_finite() && n.velocity.is_finite() && n.mass.is_finite() && n.mass > 0.0) {
                return Err(NodeBeamError::BadNode { node });
            }
        }
        for (beam, b) in def.beams.iter().enumerate() {
            if !b.is_valid(node_count) {
                return Err(NodeBeamError::BadBeam { beam });
            }
        }

        let mut total = 0.0;
        let mut center = [0.0; 3];
        for n in &def.nodes {
            let mass = f64::from(n.mass);
            total += mass;
            center = add_scaled(center, mass, wide(n.position));
        }
        let center = scale(center, 1.0 / total);
        let parts = FrameParts {
            config,
            anchor: [0; 3],
            step_count: 0,
            rotation: Quaternion::IDENTITY,
            positions: def.nodes.iter().map(|n| n.position).collect(),
            velocities: def
                .nodes
                .iter()
                .map(|n| if n.pinned { Vec3::ZERO } else { n.velocity })
                .collect(),
            masses: def.nodes.iter().map(|n| n.mass).collect(),
            pinned: def.nodes.iter().map(|n| n.pinned).collect(),
            forces: vec![Vec3::ZERO; node_count],
            rest_offsets: def
                .nodes
                .iter()
                .map(|n| narrow(sub(wide(n.position), center)))
                .collect(),
            slid: vec![false; node_count],
            released: vec![false; node_count],
            friction_limit: vec![0.0; node_count],
            beams: def
                .beams
                .iter()
                .map(|b| Beam {
                    a: b.a,
                    b: b.b,
                    stiffness: b.stiffness,
                    damping: b.damping,
                    yield_strain: b.yield_strain,
                    hardening: b.hardening,
                    break_strain: b.break_strain,
                    built_length: f64::from(b.rest_length),
                    rest_length: f64::from(b.rest_length),
                    hardening_strain: 0.0,
                    broken: false,
                })
                .collect(),
            break_log: Vec::new(),
        };
        let mut frame = Self::from_parts(parts);
        frame.re_anchor();
        Ok(frame)
    }

    /// Assembles a frame from checked parts and builds the solver's working storage, sized so a
    /// step never allocates.
    fn from_parts(parts: FrameParts) -> Self {
        let scratch = Scratch::new(parts.positions.len(), &parts.beams);
        let mut frame = Self {
            config: parts.config,
            anchor: parts.anchor,
            step_count: parts.step_count,
            rotation: parts.rotation,
            positions: parts.positions,
            velocities: parts.velocities,
            masses: parts.masses,
            pinned: parts.pinned,
            forces: parts.forces,
            rest_offsets: parts.rest_offsets,
            slid: parts.slid,
            released: parts.released,
            friction_limit: parts.friction_limit,
            beams: parts.beams,
            break_log: parts.break_log,
            scratch,
        };
        frame.reserve();
        frame
    }

    /// Reserves room for every break the frame can still log and for a full set of planes, so a
    /// step never grows either list.
    fn reserve(&mut self) {
        let unlogged = self.beams.len().saturating_sub(self.break_log.len());
        self.break_log.reserve_exact(unlogged);
        self.scratch.reserve_planes();
    }

    /// Advances the frame by `input.dt`.
    ///
    /// Forces added with [`NodeBeamFrame::add_force`] act through this step and are then cleared.
    /// The step does not allocate. A step with a `dt` that is not finite and above zero, or a
    /// non-finite gravity, does nothing.
    pub fn step(&mut self, input: &StepInput<'_>) {
        let _span = tracing::trace_span!(
            "node_beam_step",
            nodes = self.positions.len(),
            beams = self.beams.len()
        )
        .entered();
        let _fp = Mode::Strict.enter_step();
        if !(input.dt.is_finite() && input.dt > 0.0 && input.gravity.is_finite()) {
            return;
        }
        let mut scratch = core::mem::take(&mut self.scratch);
        scratch.load_planes(input.planes, self.anchor);
        let substeps = self.config.substeps;
        let h = f64::from(input.dt) / f64::from(substeps);
        let gravity = wide(input.gravity);
        for index in 0..substeps {
            solver::substep(self, &mut scratch, h, gravity, index);
        }
        self.scratch = scratch;
        self.forces.fill(Vec3::ZERO);
        self.step_count = self.step_count.wrapping_add(1);
        self.re_anchor();
        self.update_rotation();
    }

    /// Moves the anchor by whole meters when the center of mass has drifted more than a meter from
    /// the local origin, so stored positions stay small.
    fn re_anchor(&mut self) {
        let (_, center) = self.mass_center();
        let mut shift = [0.0; 3];
        let mut moved = false;
        for axis in 0..3 {
            if center[axis].abs() > 1.0 {
                let old = self.anchor[axis];
                self.anchor[axis] = old.saturating_add(center[axis] as i32);
                // The anchor may have stopped at the end of its range.
                shift[axis] = f64::from(self.anchor[axis]) - f64::from(old);
                moved |= shift[axis] != 0.0;
            }
        }
        if moved {
            for position in &mut self.positions {
                *position = narrow(sub(wide(*position), shift));
            }
        }
    }

    /// Total mass and the anchor-local center of mass.
    fn mass_center(&self) -> (f64, V3) {
        let mut total = 0.0;
        let mut center = [0.0; 3];
        for (position, mass) in self.positions.iter().zip(&self.masses) {
            let mass = f64::from(*mass);
            total += mass;
            center = add_scaled(center, mass, wide(*position));
        }
        (total, scale(center, 1.0 / total))
    }

    /// Number of nodes.
    pub fn node_count(&self) -> usize {
        self.positions.len()
    }

    /// Number of beams, broken ones included.
    pub fn beam_count(&self) -> usize {
        self.beams.len()
    }

    /// The solver configuration the frame was built with.
    pub fn config(&self) -> SolverConfig {
        self.config
    }

    /// Steps taken so far.
    pub fn step_count(&self) -> u64 {
        self.step_count
    }

    /// Half band width of the step's linear system: the farthest two beam-joined nodes sit apart in
    /// the solver's node ordering, times three, plus two. The cost of a step grows with the node
    /// count times the square of this, so a frame whose beams join only nearby nodes steps fastest.
    pub fn solver_band(&self) -> usize {
        self.scratch.half_band()
    }

    /// Whole-meter world offset of [`NodeBeamFrame::positions`].
    pub fn anchor(&self) -> [i32; 3] {
        self.anchor
    }

    /// Node positions relative to [`NodeBeamFrame::anchor`], m.
    pub fn positions(&self) -> &[Vec3] {
        &self.positions
    }

    /// Node velocities, m/s.
    pub fn velocities(&self) -> &[Vec3] {
        &self.velocities
    }

    /// Node masses, kg.
    pub fn masses(&self) -> &[f32] {
        &self.masses
    }

    /// Which nodes are pinned.
    pub fn pinned(&self) -> &[bool] {
        &self.pinned
    }

    /// Adds `force` (N) to `node` for the next step; the step clears it.
    pub fn add_force(&mut self, node: usize, force: Vec3) -> Result<(), NodeBeamError> {
        if !force.is_finite() {
            return Err(NodeBeamError::BadInput);
        }
        let slot = self.forces.get_mut(node).ok_or(NodeBeamError::BadNode { node })?;
        let total = *slot + force;
        if !total.is_finite() {
            return Err(NodeBeamError::BadInput);
        }
        *slot = total;
        Ok(())
    }

    /// Changes `node`'s momentum by `impulse` (N·s) at once. A pinned node ignores it.
    pub fn apply_impulse(&mut self, node: usize, impulse: Vec3) -> Result<(), NodeBeamError> {
        if !impulse.is_finite() {
            return Err(NodeBeamError::BadInput);
        }
        if node >= self.velocities.len() {
            return Err(NodeBeamError::BadNode { node });
        }
        if !self.pinned[node] {
            let velocity = add_scaled(
                wide(self.velocities[node]),
                1.0 / f64::from(self.masses[node]),
                wide(impulse),
            );
            let velocity = narrow(velocity);
            if !velocity.is_finite() {
                return Err(NodeBeamError::BadInput);
            }
            self.velocities[node] = velocity;
        }
        Ok(())
    }

    /// One beam's state; `None` when `beam` is out of range.
    pub fn beam(&self, beam: usize) -> Option<BeamState> {
        let b = self.beams.get(beam)?;
        Some(BeamState {
            a: usize::from(b.a),
            b: usize::from(b.b),
            rest_length: b.rest_length as f32,
            built_length: b.built_length as f32,
            plastic_strain: ((b.rest_length - b.built_length) / b.built_length) as f32,
            hardening_strain: b.hardening_strain as f32,
            broken: b.broken,
        })
    }

    /// Every beam break so far, oldest first. Beams that break in the same substep are listed in
    /// ascending beam index.
    pub fn break_log(&self) -> &[BreakEvent] {
        &self.break_log
    }

    /// Kinetic energy of the nodes, J.
    pub fn kinetic_energy(&self) -> f32 {
        let mut twice = 0.0;
        for (velocity, mass) in self.velocities.iter().zip(&self.masses) {
            let v = wide(*velocity);
            twice += f64::from(*mass) * dot(v, v);
        }
        (0.5 * twice) as f32
    }

    /// Elastic energy stored in the unbroken beams, J.
    pub fn elastic_energy(&self) -> f32 {
        let mut twice = 0.0;
        for beam in self.beams.iter().filter(|beam| !beam.broken) {
            let a = wide(self.positions[usize::from(beam.a)]);
            let b = wide(self.positions[usize::from(beam.b)]);
            let stretch = length(sub(b, a)) - beam.rest_length;
            twice += f64::from(beam.stiffness) * stretch * stretch;
        }
        (0.5 * twice) as f32
    }

    /// A digest of the whole saved state: equal digests mean equal frames.
    pub fn digest(&self) -> u64 {
        self.state_hash()
    }
}

impl Clone for NodeBeamFrame {
    /// A copy that steps to the same bits as the original. A derived copy would drop the reserved
    /// room of the break log and the plane list, and its first step would allocate.
    fn clone(&self) -> Self {
        let mut frame = Self {
            config: self.config,
            anchor: self.anchor,
            step_count: self.step_count,
            rotation: self.rotation,
            positions: self.positions.clone(),
            velocities: self.velocities.clone(),
            masses: self.masses.clone(),
            pinned: self.pinned.clone(),
            forces: self.forces.clone(),
            rest_offsets: self.rest_offsets.clone(),
            slid: self.slid.clone(),
            released: self.released.clone(),
            friction_limit: self.friction_limit.clone(),
            beams: self.beams.clone(),
            break_log: self.break_log.clone(),
            scratch: self.scratch.clone(),
        };
        frame.reserve();
        frame
    }
}

/// Steps every frame in `frames` by the same `input`, sharing them out over the executor's
/// workers. Each frame is solved on its own in a fixed order, so the result is the same bits for
/// any worker count. Does not allocate.
pub fn step_frames(frames: &mut [NodeBeamFrame], input: &StepInput<'_>, executor: &dyn TaskExecutor) {
    let workers = core::cmp::min(
        core::cmp::min(frames.len(), executor.max_concurrency()),
        MAX_WORKERS,
    );
    if workers <= 1 {
        for frame in frames {
            frame.step(input);
        }
        return;
    }
    let queue = Mutex::new(frames.iter_mut());
    executor.run_workers(workers, &|_| {
        loop {
            let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
            match next {
                Some(frame) => frame.step(input),
                None => break,
            }
        }
    });
}
