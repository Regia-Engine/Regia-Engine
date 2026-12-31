// SPDX-License-Identifier: MPL-2.0
//! One substep of a node-beam frame: a backward Euler solve for the node velocity changes with
//! yielding beams at their secant stiffness and plane contacts inside the system.
//!
//! Unknowns are the velocity changes `dv` of the nodes over the substep `h`. With the beam axis `n`
//! frozen at the start of the substep, stretch `C`, stretch rate `Cd`, stiffness `k`, damping `c`
//! and secant factor `rho`, a beam's impulse along its axis is
//! `-(rho h k C + rho (h² k + h c) (Cd + n · (dv_b - dv_a)))`. Summing the node momentum balances
//! gives a symmetric positive definite system: node masses on the diagonal plus one rank-one term
//! per beam. A node held by planes is written as `dv = P dv_free + z` with `P` the projector onto
//! the directions the planes leave free and `z` the velocity change the planes dictate, which keeps
//! the system symmetric; a sliding node adds a drag `d P` to its diagonal block, so friction acts
//! inside the solve and can only remove energy.

use super::band::{Band, node_order, spread};
use super::real::{
    IDENTITY, M3, V3, add, add_scaled, dot, length, mul, narrow, scale, solve3, sqrt64, sub, wide,
};
use super::{Beam, BreakEvent, ContactPlane, MAX_ITERATIONS, MAX_PLANES, NodeBeamFrame};
use crate::float::{det_max_f64, det_min_f64};

/// A plane is added to a node's contacts when the solved velocity would carry the node this far
/// through it within the substep, m.
const ADD_TOLERANCE: f64 = 1.0e-5;
/// A plane is dropped from a node's contacts when it would have to pull with more than this, N·s.
const RELEASE_TOLERANCE: f64 = 1.0e-9;
/// Sliding speed below which the drag stops growing, m/s; it bounds the drag coefficient.
const DRAG_SPEED_FLOOR: f64 = 1.0e-3;
/// Relative excess of friction over the Coulomb limit that asks for another solve.
const FRICTION_TOLERANCE: f64 = 0.05;
/// Fastest a node already inside a plane is pushed back out, m/s. Deeper penetration is removed
/// over several substeps so a frame placed inside a plane is not thrown out of it.
const MAX_PUSH_SPEED: f64 = 1.0;
/// A beam stops flowing shorter when its rest length is this fraction of its built length.
const CRUSH_FLOOR: f64 = 0.25;
/// Tangential speed below which a node already in contact may be held by friction, m/s.
const STICK_SPEED: f64 = 0.02;
/// Relative change of a beam's secant factor that asks for another solve.
const SECANT_TOLERANCE: f64 = 0.02;
/// A beam shorter than this has no axis and carries no force for the substep, m.
const MIN_LENGTH: f64 = 1.0e-9;
/// A plane normal is taken into a node's contact set only when the part of it not spanned by the
/// set's other normals has at least this squared length.
const INDEPENDENT: f64 = 1.0e-6;

/// A contact plane in anchor-local `f64` with a unit normal.
#[derive(Debug, Clone, Copy, Default)]
struct Plane {
    normal: V3,
    offset: f64,
    friction: f64,
}

impl Plane {
    fn distance(&self, point: V3) -> f64 {
        dot(self.normal, point) - self.offset
    }

    /// The velocity along the normal that brings a node at `distance` onto the plane in one
    /// substep; a node inside the plane is pushed out no faster than [`MAX_PUSH_SPEED`].
    fn target(distance: f64, h: f64) -> f64 {
        if distance < 0.0 {
            det_min_f64(-distance / h, MAX_PUSH_SPEED)
        } else {
            -distance / h
        }
    }
}

/// The planes one node is in contact with and how it moves along them.
#[derive(Debug, Clone, Copy, Default)]
struct Touch {
    planes: [u16; 3],
    count: u8,
    /// Held by friction: the node keeps no tangential velocity.
    stick: bool,
    /// Drag coefficient of a sliding node, kg: friction impulse per unit of sliding speed.
    drag: f64,
}

impl Touch {
    fn has(&self, plane: usize) -> bool {
        self.planes[..usize::from(self.count)]
            .iter()
            .any(|&p| usize::from(p) == plane)
    }

    fn normals(&self, planes: &[Plane]) -> ([V3; 3], usize) {
        let mut normals = [[0.0; 3]; 3];
        let count = usize::from(self.count);
        for (normal, &plane) in normals.iter_mut().zip(&self.planes[..count]) {
            *normal = planes[usize::from(plane)].normal;
        }
        (normals, count)
    }

    /// Adds `plane` when there is room and its normal is independent of the ones already held.
    fn try_add(&mut self, plane: usize, planes: &[Plane]) -> bool {
        if self.count >= 3 {
            return false;
        }
        let (normals, count) = self.normals(planes);
        let (basis, rank) = orthonormal(&normals, count);
        let rest = remove_span(&basis, rank, planes[plane].normal);
        if dot(rest, rest) < INDEPENDENT {
            return false;
        }
        self.planes[count] = plane as u16;
        self.count += 1;
        true
    }

    /// Largest friction coefficient among the held planes.
    fn friction(&self, planes: &[Plane]) -> f64 {
        let mut friction = 0.0;
        for &plane in &self.planes[..usize::from(self.count)] {
            friction = det_max_f64(friction, planes[usize::from(plane)].friction);
        }
        friction
    }
}

/// An orthonormal basis of the span of the first `count` vectors (Gram-Schmidt in order).
fn orthonormal(vectors: &[V3; 3], count: usize) -> ([V3; 3], usize) {
    let mut basis = [[0.0; 3]; 3];
    let mut rank = 0;
    for vector in &vectors[..count] {
        let rest = remove_span(&basis, rank, *vector);
        let size = dot(rest, rest);
        if size >= INDEPENDENT * INDEPENDENT {
            basis[rank] = scale(rest, 1.0 / sqrt64(size));
            rank += 1;
        }
    }
    (basis, rank)
}

/// `v` without its part in the span of the first `rank` basis vectors.
fn remove_span(basis: &[V3; 3], rank: usize, v: V3) -> V3 {
    let mut rest = v;
    for q in &basis[..rank] {
        rest = add_scaled(rest, -dot(*q, v), *q);
    }
    rest
}

/// Solves `(N Nᵀ) c = rhs` for the first `count` normals `N`: the multipliers of the combination
/// of normals whose components along each normal are `rhs`.
fn gram_solve(normals: &[V3; 3], count: usize, rhs: V3) -> V3 {
    let mut gram = IDENTITY;
    let mut b = [0.0; 3];
    for i in 0..count {
        b[i] = rhs[i];
        for j in 0..count {
            gram[i][j] = dot(normals[i], normals[j]);
        }
    }
    solve3(&gram, b, 0.0).unwrap_or([0.0; 3])
}

/// Per-node working values of a substep.
#[derive(Debug, Clone, Copy, Default)]
struct NodeWork {
    /// Position and velocity at the start of the substep.
    position: V3,
    velocity: V3,
    mass: f64,
    /// `h` times the applied force and weight, N·s.
    impulse: V3,
    /// Projector onto the directions the node's contacts leave free.
    free: M3,
    /// Velocity change dictated by the node's contacts.
    shift: V3,
    /// Velocity change of the last solve; after the substep's last solve, the final velocity.
    change: V3,
    /// Net impulse the node's contacts supply, N·s.
    reaction: V3,
}

/// Per-beam working values of a substep.
#[derive(Debug, Clone, Copy, Default)]
struct BeamWork {
    live: bool,
    /// Unit axis from end `a` to end `b` at the start of the substep.
    axis: V3,
    /// Length minus rest length at the start of the substep, m.
    stretch: f64,
    /// Rate of length change at the start of the substep, m/s.
    rate: f64,
    /// Elastic stretch at which the beam yields, m.
    yield_stretch: f64,
    hardening: f64,
    /// Shortening flow left before the crush floor, m.
    room: f64,
    /// Secant factor of the current solve and the one the solve's result asks for.
    secant: f64,
    next_secant: f64,
    /// `secant * h * k * stretch` and `secant * (h² k + h c)`.
    bias: f64,
    gain: f64,
}

impl BeamWork {
    /// Elastic stretch left of a trial stretch after the return to the yield surface: flow takes
    /// the excess over the yield stretch, shared with hardening, and shortening flow stops at the
    /// crush floor.
    fn elastic_part(&self, trial: f64) -> f64 {
        let size = trial.abs();
        if size <= self.yield_stretch {
            return trial;
        }
        let mut flow = (size - self.yield_stretch) / (1.0 + self.hardening);
        if trial < 0.0 && flow > self.room {
            flow = self.room;
        }
        if trial > 0.0 { trial - flow } else { trial + flow }
    }

    /// Elastic stretch over trial stretch: one while elastic, below one while yielding.
    fn secant_for(&self, trial: f64) -> f64 {
        if trial.abs() > self.yield_stretch {
            self.elastic_part(trial) / trial
        } else {
            1.0
        }
    }
}

/// Working storage of the step, sized once so a step never allocates. Not part of the saved state:
/// it is rebuilt from the beams on load.
#[derive(Debug, Clone, Default)]
pub(super) struct Scratch {
    /// Each node's place in the band ordering.
    place: Vec<u16>,
    band: Band,
    rhs: Vec<f64>,
    nodes: Vec<NodeWork>,
    beams: Vec<BeamWork>,
    touch: Vec<Touch>,
    next_touch: Vec<Touch>,
    /// Friction impulse limit of each node from the last solve, N·s.
    limit: Vec<f64>,
    /// Whether the node's free motion would reach a plane this substep.
    predicted: Vec<bool>,
    planes: Vec<Plane>,
}

impl Scratch {
    pub(super) fn new(node_count: usize, beams: &[Beam]) -> Self {
        let ends = || {
            beams
                .iter()
                .map(|beam| (usize::from(beam.a), usize::from(beam.b)))
        };
        let place = node_order(node_count, ends());
        let widest = spread(&place, ends());
        Self {
            band: Band::new(3 * node_count, 3 * widest + 2),
            place,
            rhs: vec![0.0; 3 * node_count],
            nodes: vec![NodeWork::default(); node_count],
            beams: vec![BeamWork::default(); beams.len()],
            touch: vec![Touch::default(); node_count],
            next_touch: vec![Touch::default(); node_count],
            limit: vec![0.0; node_count],
            predicted: vec![false; node_count],
            planes: Vec::with_capacity(MAX_PLANES),
        }
    }

    /// Makes room for [`MAX_PLANES`] planes; a copied plane list keeps only what it holds.
    pub(super) fn reserve_planes(&mut self) {
        let missing = MAX_PLANES.saturating_sub(self.planes.len());
        self.planes.reserve_exact(missing);
    }

    /// Entries right of the diagonal in the band matrix.
    pub(super) fn half_band(&self) -> usize {
        self.band.half_band()
    }

    /// Takes the step's planes into anchor-local `f64` with unit normals, skipping planes that
    /// are not usable and any after the first [`MAX_PLANES`].
    pub(super) fn load_planes(&mut self, planes: &[ContactPlane], anchor: [i32; 3]) {
        self.planes.clear();
        let anchor = [f64::from(anchor[0]), f64::from(anchor[1]), f64::from(anchor[2])];
        for plane in planes {
            if self.planes.len() == MAX_PLANES {
                break;
            }
            let normal = wide(plane.normal);
            let size = dot(normal, normal);
            if !(size.is_finite() && size > 1.0e-12 && plane.offset.is_finite()) {
                continue;
            }
            let inverse = 1.0 / sqrt64(size);
            let normal = scale(normal, inverse);
            let friction = if plane.friction.is_finite() && plane.friction > 0.0 {
                f64::from(plane.friction)
            } else {
                0.0
            };
            self.planes.push(Plane {
                normal,
                offset: f64::from(plane.offset) * inverse - dot(normal, anchor),
                friction,
            });
        }
    }
}

/// Advances `frame` by one substep of `h` seconds; `index` is the substep's number in the step.
pub(super) fn substep(frame: &mut NodeBeamFrame, scratch: &mut Scratch, h: f64, gravity: V3, index: u8) {
    let Scratch {
        place,
        band,
        rhs,
        nodes,
        beams,
        touch,
        next_touch,
        limit,
        predicted,
        planes,
    } = scratch;
    let planes: &[Plane] = planes;
    let node_count = nodes.len();

    for (i, node) in nodes.iter_mut().enumerate() {
        node.position = wide(frame.positions[i]);
        node.velocity = wide(frame.velocities[i]);
        node.mass = f64::from(frame.masses[i]);
        node.impulse = scale(add(wide(frame.forces[i]), scale(gravity, node.mass)), h);
    }

    for (beam, work) in frame.beams.iter().zip(beams.iter_mut()) {
        *work = BeamWork {
            secant: 1.0,
            next_secant: 1.0,
            ..BeamWork::default()
        };
        if beam.broken {
            continue;
        }
        let (a, b) = (&nodes[usize::from(beam.a)], &nodes[usize::from(beam.b)]);
        let span = sub(b.position, a.position);
        let size = length(span);
        if size.is_nan() || size < MIN_LENGTH {
            continue;
        }
        work.live = true;
        work.axis = scale(span, 1.0 / size);
        work.stretch = size - beam.rest_length;
        work.rate = dot(work.axis, sub(b.velocity, a.velocity));
        work.hardening = f64::from(beam.hardening);
        work.yield_stretch =
            beam.built_length * (f64::from(beam.yield_strain) + work.hardening * beam.hardening_strain);
        work.room = det_max_f64(beam.rest_length - CRUSH_FLOOR * beam.built_length, 0.0);
        work.secant = work.secant_for(work.stretch + h * work.rate);
    }

    // First guess of the contacts: every plane the node's free motion would cross, unless the node
    // came off its planes in the last substep (the check after the solve puts it back if needed).
    for i in 0..node_count {
        touch[i] = Touch::default();
        predicted[i] = false;
        limit[i] = 0.0;
        if frame.pinned[i] {
            continue;
        }
        let node = &nodes[i];
        let free = add_scaled(node.velocity, 1.0 / node.mass, node.impulse);
        let mut approach = 0.0;
        for (p, plane) in planes.iter().enumerate() {
            let distance = plane.distance(node.position);
            let along = dot(free, plane.normal);
            if distance + h * along < 0.0 {
                predicted[i] = true;
                if !frame.released[i] && touch[i].try_add(p, planes) {
                    approach = det_max_f64(approach, -distance / h - along);
                }
            }
        }
        if touch[i].count > 0 {
            let (normals, count) = touch[i].normals(planes);
            let (basis, rank) = orthonormal(&normals, count);
            let slide = remove_span(&basis, rank, node.velocity);
            let speed_squared = dot(slide, slide);
            let friction = touch[i].friction(planes);
            let memory = frame.friction_limit[i];
            // Friction may hold only a node that was already in contact and nearly still; a node
            // that slid earlier in this step keeps sliding until the next step.
            touch[i].stick = speed_squared < STICK_SPEED * STICK_SPEED
                && friction > 0.0
                && memory > 0.0
                && (index == 0 || !frame.slid[i]);
            let first_limit = if memory > 0.0 {
                memory
            } else {
                friction * node.mass * approach
            };
            touch[i].drag = first_limit / det_max_f64(sqrt64(speed_squared), DRAG_SPEED_FLOOR);
        }
    }

    let mut solves = 0_u8;
    loop {
        solves += 1;

        for i in 0..node_count {
            let node = &mut nodes[i];
            if frame.pinned[i] {
                node.free = [[0.0; 3]; 3];
                node.shift = scale(node.velocity, -1.0);
                continue;
            }
            let held = &touch[i];
            if held.count == 0 {
                node.free = IDENTITY;
                node.shift = [0.0; 3];
                continue;
            }
            let (normals, count) = held.normals(planes);
            let mut targets = [0.0; 3];
            for (target, &plane) in targets.iter_mut().zip(&held.planes[..count]) {
                *target = Plane::target(planes[usize::from(plane)].distance(node.position), h);
            }
            // The smallest velocity that meets every plane's target.
            let weights = gram_solve(&normals, count, targets);
            let mut dictated = [0.0; 3];
            for (weight, normal) in weights.iter().zip(&normals).take(count) {
                dictated = add_scaled(dictated, *weight, *normal);
            }
            if held.stick {
                node.free = [[0.0; 3]; 3];
                node.shift = sub(dictated, node.velocity);
            } else {
                let (basis, rank) = orthonormal(&normals, count);
                let mut free = IDENTITY;
                for q in &basis[..rank] {
                    for r in 0..3 {
                        for c in 0..3 {
                            free[r][c] -= q[r] * q[c];
                        }
                    }
                }
                node.free = free;
                node.shift = sub(dictated, sub(node.velocity, mul(&free, node.velocity)));
            }
        }

        band.clear();
        for i in 0..node_count {
            let node = &nodes[i];
            let row = 3 * usize::from(place[i]);
            let held = &touch[i];
            let drag = if !frame.pinned[i] && held.count > 0 && !held.stick {
                held.drag
            } else {
                0.0
            };
            let force = mul(&node.free, node.impulse);
            let slide = mul(&node.free, node.velocity);
            for r in 0..3 {
                band.add(row + r, row + r, node.mass + drag * node.free[r][r]);
                for c in r + 1..3 {
                    band.add(row + r, row + c, drag * node.free[r][c]);
                }
                rhs[row + r] = force[r] - drag * slide[r];
            }
        }
        for (beam, work) in frame.beams.iter().zip(beams.iter_mut()) {
            if !work.live {
                continue;
            }
            let stiffness = f64::from(beam.stiffness);
            work.bias = work.secant * h * stiffness * work.stretch;
            work.gain = work.secant * (h * h * stiffness + h * f64::from(beam.damping));
            let (a, b) = (usize::from(beam.a), usize::from(beam.b));
            let at_a = scale(mul(&nodes[a].free, work.axis), -1.0);
            let at_b = mul(&nodes[b].free, work.axis);
            let rate = work.rate + dot(work.axis, sub(nodes[b].shift, nodes[a].shift));
            let push = work.bias + work.gain * rate;
            let (row_a, row_b) = (3 * usize::from(place[a]), 3 * usize::from(place[b]));
            for r in 0..3 {
                rhs[row_a + r] -= push * at_a[r];
                rhs[row_b + r] -= push * at_b[r];
                for c in r..3 {
                    band.add(row_a + r, row_a + c, work.gain * at_a[r] * at_a[c]);
                    band.add(row_b + r, row_b + c, work.gain * at_b[r] * at_b[c]);
                }
                for c in 0..3 {
                    if row_a < row_b {
                        band.add(row_a + r, row_b + c, work.gain * at_a[r] * at_b[c]);
                    } else {
                        band.add(row_b + r, row_a + c, work.gain * at_b[r] * at_a[c]);
                    }
                }
            }
        }
        band.factor();
        band.solve(rhs);

        for i in 0..node_count {
            let node = &mut nodes[i];
            let row = 3 * usize::from(place[i]);
            let solved = [rhs[row], rhs[row + 1], rhs[row + 2]];
            node.change = add(mul(&node.free, solved), node.shift);
            node.reaction = sub(scale(node.change, node.mass), node.impulse);
        }

        // Yielding and sliding friction that moved ask for another solve within the iteration
        // budget; a change of the contact sets asks for one within the hard cap.
        let mut refine = false;
        let mut contacts_changed = false;
        for (beam, work) in frame.beams.iter().zip(beams.iter_mut()) {
            if !work.live {
                continue;
            }
            let (a, b) = (usize::from(beam.a), usize::from(beam.b));
            let rate = work.rate + dot(work.axis, sub(nodes[b].change, nodes[a].change));
            let impulse = -(work.bias + work.gain * rate);
            work.next_secant = work.secant_for(work.stretch + h * rate);
            if (work.next_secant - work.secant).abs() > SECANT_TOLERANCE * work.secant {
                refine = true;
            }
            nodes[a].reaction = add_scaled(nodes[a].reaction, impulse, work.axis);
            nodes[b].reaction = add_scaled(nodes[b].reaction, -impulse, work.axis);
        }

        for i in 0..node_count {
            let held = touch[i];
            next_touch[i] = held;
            limit[i] = 0.0;
            if frame.pinned[i] {
                continue;
            }
            let node = &nodes[i];
            let moved = add(node.velocity, node.change);
            let count = usize::from(held.count);
            if count > 0 {
                let (normals, _) = held.normals(planes);
                let mut along = [0.0; 3];
                for (value, normal) in along.iter_mut().zip(&normals).take(count) {
                    *value = dot(*normal, node.reaction);
                }
                let pushes = gram_solve(&normals, count, along);
                if pushes[..count].iter().any(|&push| push < -RELEASE_TOLERANCE) {
                    // A plane cannot pull: drop the planes that would have to.
                    let mut kept = Touch {
                        stick: held.stick,
                        drag: held.drag,
                        ..Touch::default()
                    };
                    for (push, &plane) in pushes.iter().zip(&held.planes).take(count) {
                        if *push >= -RELEASE_TOLERANCE {
                            kept.planes[usize::from(kept.count)] = plane;
                            kept.count += 1;
                        }
                    }
                    if kept.count == 0 {
                        kept.stick = false;
                    }
                    next_touch[i] = kept;
                    contacts_changed = true;
                    continue;
                }
                let mut coulomb = 0.0;
                let mut tangential = node.reaction;
                for ((push, normal), &plane) in pushes.iter().zip(&normals).zip(&held.planes).take(count) {
                    coulomb += planes[usize::from(plane)].friction * *push;
                    tangential = add_scaled(tangential, -*push, *normal);
                }
                limit[i] = coulomb;
                let friction = length(tangential);
                if held.stick {
                    if friction > coulomb * 1.0001 + 1.0e-12 {
                        // Holding takes more than friction has: slide, with the drag that would
                        // have met the limit in this solve.
                        next_touch[i].stick = false;
                        next_touch[i].drag = if coulomb > 0.0 {
                            node.mass * coulomb / (friction - coulomb)
                        } else {
                            0.0
                        };
                        contacts_changed = true;
                    }
                } else {
                    let (basis, rank) = orthonormal(&normals, count);
                    let speed = length(remove_span(&basis, rank, moved));
                    next_touch[i].drag = coulomb / det_max_f64(speed, DRAG_SPEED_FLOOR);
                    if friction > coulomb * (1.0 + FRICTION_TOLERANCE) + 1.0e-9 {
                        refine = true;
                    }
                }
            }
            for (p, plane) in planes.iter().enumerate() {
                if next_touch[i].count >= 3 {
                    break;
                }
                if held.has(p) {
                    continue;
                }
                let ahead = plane.distance(node.position) + h * dot(moved, plane.normal);
                if ahead < -ADD_TOLERANCE && next_touch[i].try_add(p, planes) {
                    contacts_changed = true;
                }
            }
        }

        let settled = !(refine || contacts_changed);
        if settled || solves >= MAX_ITERATIONS || (!contacts_changed && solves >= frame.config.iterations) {
            break;
        }
        for work in beams.iter_mut() {
            work.secant = work.next_secant;
        }
        core::mem::swap(touch, next_touch);
    }

    for i in 0..node_count {
        let node = &mut nodes[i];
        let held = &touch[i];
        let mut velocity = add(node.velocity, node.change);
        frame.slid[i] = held.count > 0 && !held.stick;
        frame.friction_limit[i] = if held.count > 0 { limit[i] } else { 0.0 };
        frame.released[i] = predicted[i] && held.count == 0;
        if !frame.pinned[i] {
            // A node the last solve left moving into a plane it was not in contact with is
            // stopped at the plane.
            for plane in planes {
                let target = Plane::target(plane.distance(node.position), h);
                let along = dot(velocity, plane.normal);
                if along < target - 1.0e-9 {
                    velocity = add_scaled(velocity, target - along, plane.normal);
                }
            }
        }
        node.change = velocity;
        frame.velocities[i] = narrow(velocity);
        frame.positions[i] = narrow(add_scaled(node.position, h, velocity));
    }

    // Flow and breaking from the stretch each beam ends the substep with, in beam index order. The
    // stored elastic stretch never exceeds what the solve's secant stiffness carried, so the stored
    // elastic energy is never above what the solve accounted for.
    let substep_number = index;
    for (index, (beam, work)) in frame.beams.iter_mut().zip(beams.iter()).enumerate() {
        if !work.live {
            continue;
        }
        let (a, b) = (usize::from(beam.a), usize::from(beam.b));
        let rate = dot(work.axis, sub(nodes[b].change, nodes[a].change));
        let trial = work.stretch + h * rate;
        let mut elastic = work.elastic_part(trial);
        if elastic.abs() > work.secant * trial.abs() {
            elastic = work.secant * trial;
        }
        let mut flow = trial - elastic;
        if flow < -work.room {
            // The secant cap may not push the flow past the crush floor.
            flow = -work.room;
        }
        if flow != 0.0 {
            beam.rest_length += flow;
            beam.hardening_strain += flow.abs() / beam.built_length;
        }
        let elongation = (beam.rest_length + elastic - beam.built_length) / beam.built_length;
        if elongation >= f64::from(beam.break_strain) {
            beam.broken = true;
            frame.break_log.push(BreakEvent {
                step: frame.step_count,
                substep: substep_number,
                beam: index as u16,
            });
        }
    }
}
