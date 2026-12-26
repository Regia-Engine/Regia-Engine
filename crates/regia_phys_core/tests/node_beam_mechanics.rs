// SPDX-License-Identifier: MPL-2.0
//! Node-beam frame mechanics against closed-form results: a braced cantilever truss against
//! Euler-Bernoulli beam theory and the exact unit-load truss value, elastic spring-back, plastic
//! set, the order beams break in, momentum in free flight, the rigid-body exchange, and energy over
//! ten seconds of a steel frame hitting a wall at 60 Hz.
//!
//! Reference values are computed here in `f64` from the frame's public state.

use regia_phys_core::node_beam::{
    BeamMaterial, BoxFrameDef, ContactPlane, FrameDef, NodeBeamFrame, SolverConfig, StepInput, StiffRegion,
};
use regia_phys_core::{Quaternion, StateHash, Vec3};

const DT: f32 = 1.0 / 60.0;

/// Panels of the cantilever truss.
const PANELS: usize = 20;
/// Panel length and truss depth, m.
const PANEL: f32 = 0.25;
/// Axial rigidity `E A` of every truss member, N.
const RIGIDITY: f32 = 2.0e7;
/// Yield strain of the truss members in the plastic tests.
const YIELD_STRAIN: f32 = 0.002;

fn free_step(frame: &mut NodeBeamFrame) {
    frame.step(&StepInput {
        dt: DT,
        gravity: Vec3::ZERO,
        planes: &[],
    });
}

fn world(frame: &NodeBeamFrame, node: usize) -> [f64; 3] {
    let anchor = frame.anchor();
    let p = frame.positions()[node];
    [
        f64::from(anchor[0]) + f64::from(p.x),
        f64::from(anchor[1]) + f64::from(p.y),
        f64::from(anchor[2]) + f64::from(p.z),
    ]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn length_squared(a: [f64; 3]) -> f64 {
    a[0] * a[0] + a[1] * a[1] + a[2] * a[2]
}

fn wide(v: Vec3) -> [f64; 3] {
    [f64::from(v.x), f64::from(v.y), f64::from(v.z)]
}

/// Linear momentum and angular momentum about `about`, summed in `f64`.
fn momentum(frame: &NodeBeamFrame, about: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let mut linear = [0.0; 3];
    let mut angular = [0.0; 3];
    for node in 0..frame.node_count() {
        let m = f64::from(frame.masses()[node]);
        let v = wide(frame.velocities()[node]);
        let r = sub(world(frame, node), about);
        let l = cross(r, v);
        for axis in 0..3 {
            linear[axis] += m * v[axis];
            angular[axis] += m * l[axis];
        }
    }
    (linear, angular)
}

fn total_energy(frame: &NodeBeamFrame) -> f64 {
    f64::from(frame.kinetic_energy()) + f64::from(frame.elastic_energy())
}

fn truss_material(yield_strain: f32, hardening: f32) -> BeamMaterial {
    BeamMaterial {
        axial_rigidity: RIGIDITY,
        damping_time: 0.02,
        yield_strain,
        hardening,
        break_strain: f32::INFINITY,
    }
}

/// A planar Pratt truss cantilever: two chords `PANEL` apart, a vertical and a diagonal per panel,
/// both nodes at `x = 0` pinned. It is statically determinate, so member forces follow from
/// statics alone and the tip deflection has a closed form by the unit-load method.
struct Truss {
    frame: NodeBeamFrame,
    /// The loaded node: the free end of the bottom chord.
    tip: usize,
    /// Top chord member next to the support (in tension under a downward tip load).
    root_top: usize,
    /// Bottom chord member next to the support (in compression under a downward tip load).
    root_bottom: usize,
    /// Diagonal of the last panel, far below yield in every test.
    tip_diagonal: usize,
}

fn build_truss(material: &BeamMaterial) -> Truss {
    let mut def = FrameDef::new();
    for row in 0..2 {
        for j in 0..=PANELS {
            let node = def.add_node(Vec3::new(j as f32 * PANEL, row as f32 * PANEL, 0.0), 1.0);
            def.nodes[node].pinned = j == 0;
        }
    }
    let bottom = |j: usize| j;
    let top = |j: usize| PANELS + 1 + j;
    let (mut root_top, mut root_bottom, mut tip_diagonal) = (0, 0, 0);
    for j in 0..PANELS {
        let b = def
            .add_beam(bottom(j), bottom(j + 1), material)
            .expect("bottom chord");
        let t = def.add_beam(top(j), top(j + 1), material).expect("top chord");
        let d = def.add_beam(top(j), bottom(j + 1), material).expect("diagonal");
        def.add_beam(bottom(j + 1), top(j + 1), material)
            .expect("vertical");
        if j == 0 {
            root_top = t;
            root_bottom = b;
        }
        tip_diagonal = d;
    }
    let frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("truss frame");
    Truss {
        frame,
        tip: bottom(PANELS),
        root_top,
        root_bottom,
        tip_diagonal,
    }
}

impl Truss {
    /// Downward tip load going linearly from `from` to `to` newtons over `ramp` frames, then held
    /// for `hold` frames.
    fn load(&mut self, from: f32, to: f32, ramp: usize, hold: usize) {
        for f in 0..ramp + hold {
            let t = if f < ramp {
                (f + 1) as f32 / ramp as f32
            } else {
                1.0
            };
            let p = from + (to - from) * t;
            self.frame
                .add_force(self.tip, Vec3::new(0.0, -p, 0.0))
                .expect("tip node");
            free_step(&mut self.frame);
        }
    }

    /// How far the tip sits below where it was built, m.
    fn deflection(&self) -> f64 {
        -world(&self.frame, self.tip)[1]
    }

    fn tip_speed_squared(&self) -> f64 {
        length_squared(wide(self.frame.velocities()[self.tip]))
    }
}

/// Tip deflection of the truss under a tip load of `load` newtons by the unit-load method: chords
/// carry the bending moment over the depth, each diagonal the shear times `d / h`, and every
/// vertical but the last the shear.
fn truss_deflection(load: f64) -> f64 {
    let n = PANELS as f64;
    let a = f64::from(PANEL);
    let h = a;
    let d = a * std::f64::consts::SQRT_2;
    let chords = a * a * a * n * (2.0 * n * n + 1.0) / (3.0 * h * h);
    let diagonals = n * d * d * d / (h * h);
    let verticals = (n - 1.0) * h;
    load / f64::from(RIGIDITY) * (chords + diagonals + verticals)
}

/// Tip deflection of an Euler-Bernoulli cantilever with the truss's chords as flanges:
/// `P L^3 / (3 E I)` with `E I = E A h^2 / 2`.
fn beam_theory_deflection(load: f64) -> f64 {
    let length = PANELS as f64 * f64::from(PANEL);
    let h = f64::from(PANEL);
    load * length * length * length / (3.0 * f64::from(RIGIDITY) * h * h / 2.0)
}

#[test]
fn cantilever_deflection_matches_beam_theory() {
    let mut truss = build_truss(&truss_material(f32::INFINITY, 0.0));
    let load = 800.0;
    truss.load(0.0, load, 60, 360);
    let deflection = truss.deflection();
    let exact = truss_deflection(f64::from(load));
    let beam = beam_theory_deflection(f64::from(load));
    println!(
        "cantilever: tip {deflection:.6} m, unit-load truss {exact:.6} m ({:+.3} %), Euler-Bernoulli {beam:.6} m ({:+.3} %)",
        100.0 * (deflection - exact) / exact,
        100.0 * (deflection - beam) / beam,
    );
    assert!(
        truss.tip_speed_squared() < 1.0e-8,
        "the truss is still moving: tip speed squared {}",
        truss.tip_speed_squared()
    );
    assert!(
        (deflection - exact).abs() <= 0.01 * exact,
        "tip deflection {deflection} m is not within 1 % of the unit-load value {exact} m"
    );
    assert!(
        (deflection - beam).abs() <= 0.05 * beam,
        "tip deflection {deflection} m is not within 5 % of Euler-Bernoulli {beam} m"
    );
}

#[test]
fn load_below_yield_springs_back() {
    let mut truss = build_truss(&truss_material(YIELD_STRAIN, 0.1));
    // The root chords reach 40 % of the yield force at this load.
    truss.load(0.0, 800.0, 60, 300);
    let loaded = truss.deflection();
    assert!(
        (loaded - truss_deflection(800.0)).abs() <= 0.01 * truss_deflection(800.0),
        "loaded deflection {loaded} m"
    );
    truss.load(800.0, 0.0, 60, 300);
    let released = truss.deflection();
    println!("below yield: loaded {loaded:.6} m, released {released:.3e} m");
    assert!(
        released.abs() < 1.0e-4,
        "the tip did not return: {released} m left of {loaded} m"
    );
    for beam in 0..truss.frame.beam_count() {
        let state = truss.frame.beam(beam).expect("beam");
        assert_eq!(state.plastic_strain, 0.0, "beam {beam} flowed below yield");
        assert_eq!(state.hardening_strain, 0.0, "beam {beam} hardened below yield");
        assert_eq!(
            state.rest_length, state.built_length,
            "beam {beam} changed its rest length"
        );
        assert!(!state.broken);
    }
}

#[test]
fn load_above_yield_stays_bent() {
    let mut truss = build_truss(&truss_material(YIELD_STRAIN, 0.1));
    // The root chords would carry 150 % of the yield force at this load, so the chords of the
    // first panels flow until hardening carries the rest.
    let load = 3000.0;
    truss.load(0.0, load, 180, 360);
    let loaded = truss.deflection();
    let elastic = truss_deflection(f64::from(load));
    assert!(
        loaded > 1.2 * elastic,
        "no plastic deflection under load: {loaded} m against the elastic {elastic} m"
    );
    truss.load(load, 0.0, 180, 360);
    let residual = truss.deflection();
    println!(
        "above yield: loaded {loaded:.5} m, elastic part {elastic:.5} m, residual {residual:.5} m, recovered {:.5} m",
        loaded - residual
    );
    assert!(truss.tip_speed_squared() < 1.0e-8, "the truss is still moving");
    assert!(
        residual > 0.2 * loaded && residual < loaded,
        "the truss did not stay bent: residual {residual} m of {loaded} m"
    );
    // The truss is statically determinate, so unloading leaves no member force behind and gives
    // back exactly the elastic deflection (to the small change of geometry).
    let recovered = loaded - residual;
    assert!(
        (recovered - elastic).abs() <= 0.05 * elastic,
        "unloading recovered {recovered} m, the elastic deflection is {elastic} m"
    );
    let top = truss.frame.beam(truss.root_top).expect("root top chord");
    let bottom = truss.frame.beam(truss.root_bottom).expect("root bottom chord");
    let far = truss.frame.beam(truss.tip_diagonal).expect("tip diagonal");
    assert!(
        top.plastic_strain > 1.0e-3 && top.rest_length > top.built_length,
        "the tension chord did not lengthen: {top:?}"
    );
    assert!(
        bottom.plastic_strain < -1.0e-3 && bottom.rest_length < bottom.built_length,
        "the compression chord did not shorten: {bottom:?}"
    );
    assert!(top.hardening_strain > 0.0 && bottom.hardening_strain > 0.0);
    assert_eq!(far.plastic_strain, 0.0, "a member far below yield flowed");
    assert!(truss.frame.break_log().is_empty());
}

/// Six parallel beams between a pinned node and a heavy pulled node. Beams 1 and 3 break at 1 %
/// strain, 2 and 5 at 2 %, 0 and 4 at 3 %.
fn run_break_scene() -> NodeBeamFrame {
    let mut def = FrameDef::new();
    let wall = def.add_node(Vec3::new(-1.0, 0.0, 0.0), 1.0);
    def.nodes[wall].pinned = true;
    let pulled = def.add_node(Vec3::ZERO, 1000.0);
    for break_strain in [0.03, 0.01, 0.02, 0.01, 0.03, 0.02] {
        let material = BeamMaterial {
            axial_rigidity: 1.0e6,
            damping_time: 0.002,
            yield_strain: 0.002,
            hardening: 0.05,
            break_strain,
        };
        def.add_beam(wall, pulled, &material).expect("beam");
    }
    let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame");
    for f in 0..900_u32 {
        let pull = 100.0 * f as f32;
        frame.add_force(pulled, Vec3::new(pull, 0.0, 0.0)).expect("node");
        free_step(&mut frame);
        if frame.break_log().len() == 6 {
            break;
        }
    }
    frame
}

#[test]
fn beam_break_order_is_deterministic() {
    let frame = run_break_scene();
    let log = frame.break_log();
    let order: Vec<u16> = log.iter().map(|event| event.beam).collect();
    println!("break log: {log:?}");
    assert_eq!(
        order,
        [1, 3, 2, 5, 0, 4],
        "weakest first, ties in ascending beam index"
    );
    for pair in log.chunks(2) {
        assert_eq!(
            (pair[0].step, pair[0].substep),
            (pair[1].step, pair[1].substep),
            "equal beams break in the same substep"
        );
    }
    assert!(
        log.windows(2)
            .all(|w| (w[0].step, w[0].substep) <= (w[1].step, w[1].substep)),
        "the log is in time order"
    );
    assert!(log[1].step < log[2].step && log[3].step < log[4].step);
    for beam in 0..frame.beam_count() {
        assert!(frame.beam(beam).expect("beam").broken);
    }
    assert_eq!(frame.elastic_energy(), 0.0, "broken beams store no energy");

    let again = run_break_scene();
    assert_eq!(again.break_log(), log);
    assert_eq!(again.state_hash(), frame.state_hash());
}

/// A steel box frame: 4 x 3 x 6 nodes (72) and 404 beams, 1.8 m wide, 1.2 m high and 4.4 m long,
/// 1200 kg with a stiffer, heavier block at the +z end.
fn steel_box(material: BeamMaterial) -> BoxFrameDef {
    BoxFrameDef {
        bounds_min: Vec3::new(-0.9, -0.6, -2.2),
        bounds_max: Vec3::new(0.9, 0.6, 2.2),
        cells: [3, 2, 5],
        mass: 1200.0,
        material,
        engine_block: Some(StiffRegion {
            min: Vec3::new(-1.0, -0.7, 1.2),
            max: Vec3::new(1.0, 0.7, 2.3),
            stiffness_scale: 4.0,
            strength_scale: 4.0,
            mass: 200.0,
        }),
    }
}

fn elastic_steel() -> BeamMaterial {
    BeamMaterial {
        yield_strain: f32::INFINITY,
        break_strain: f32::INFINITY,
        ..BeamMaterial::STEEL_TUBE
    }
}

/// About 45 degrees off every axis.
fn tilt() -> Quaternion {
    Quaternion::new(Vec3::new(0.2, 0.3, 0.1), 0.9).normalize()
}

/// About 4 degrees, so one corner of a face touches first.
fn slight_tilt() -> Quaternion {
    Quaternion::new(Vec3::new(0.02, 0.03, 0.01), 1.0).normalize()
}

#[test]
fn node_beam_momentum_is_conserved() {
    let mut def = steel_box(elastic_steel()).build().expect("box frame");
    assert_eq!((def.nodes.len(), def.beams.len()), (72, 404));
    let centre = Vec3::new(3.0, 2.0, 1.0);
    def.place(tilt(), centre);
    def.set_motion(Vec3::new(4.0, 1.0, -2.0), Vec3::new(0.7, 2.0, -1.1), centre);
    let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame");
    // Internal vibration: opposite corners struck toward and across each other.
    frame
        .apply_impulse(0, Vec3::new(60.0, 90.0, 150.0))
        .expect("node");
    frame
        .apply_impulse(71, Vec3::new(-80.0, -40.0, -150.0))
        .expect("node");
    frame
        .apply_impulse(35, Vec3::new(30.0, -70.0, 20.0))
        .expect("node");

    let about = wide(centre);
    let (p0, l0) = momentum(&frame, about);
    let mut worst_p = 0.0_f64;
    let mut worst_l = 0.0_f64;
    let mut peak_elastic = 0.0_f32;
    for _ in 0..600 {
        free_step(&mut frame);
        let (p, l) = momentum(&frame, about);
        let dp = length_squared(sub(p, p0)) / length_squared(p0);
        let dl = length_squared(sub(l, l0)) / length_squared(l0);
        if dp > worst_p {
            worst_p = dp;
        }
        if dl > worst_l {
            worst_l = dl;
        }
        if frame.elastic_energy() > peak_elastic {
            peak_elastic = frame.elastic_energy();
        }
    }
    println!(
        "momentum over 10 s: |dP|^2/|P|^2 {worst_p:.3e}, |dL|^2/|L|^2 {worst_l:.3e}, peak elastic energy {peak_elastic:.3} J"
    );
    assert!(
        peak_elastic > 0.5,
        "the frame did not vibrate: peak elastic energy {peak_elastic} J"
    );
    assert!(
        worst_p <= 1.0e-6,
        "linear momentum drifted by more than 0.1 %: squared ratio {worst_p}"
    );
    assert!(
        worst_l <= 1.0e-6,
        "angular momentum drifted by more than 0.1 %: squared ratio {worst_l}"
    );
    // The frame travelled, so its positions were re-based on the way.
    assert_ne!(frame.anchor(), [0, 0, 0]);
}

#[test]
fn rigid_fit_and_exchange_conserve_momentum() {
    let def_local = steel_box(elastic_steel()).build().expect("box frame");
    let mut def = def_local.clone();
    let centre = Vec3::new(-2.0, 1.5, 0.5);
    def.place(tilt(), centre);
    def.set_motion(Vec3::new(1.0, -3.0, 2.0), Vec3::new(-0.4, 1.5, 0.9), centre);
    let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame");
    for _ in 0..45 {
        free_step(&mut frame);
    }

    let fit = frame.rigid_fit();
    let total: f64 = frame.masses().iter().map(|&m| f64::from(m)).sum();
    assert!((f64::from(fit.mass) - total).abs() <= 1.0e-4 * total);
    assert!(
        (total - 1200.0).abs() <= 1.0e-3 * 1200.0,
        "the builder spread {total} kg, not 1200 kg"
    );
    let (p, l) = momentum(&frame, wide(fit.center));
    let close = |a: Vec3, b: [f64; 3], scale: f64| length_squared(sub(wide(a), b)) <= 1.0e-6 * scale * scale;
    assert!(
        close(fit.momentum, p, 4000.0),
        "fit momentum {:?} against {p:?}",
        fit.momentum
    );
    assert!(
        close(fit.angular_momentum, l, 2000.0),
        "fit angular momentum {:?} against {l:?}",
        fit.angular_momentum
    );
    // The rigid motion carries the same momenta: M v = P and I w = L.
    assert!(close(fit.linear_velocity.scale(fit.mass), p, 4000.0));
    assert!(close(fit.inertia.mul_v(fit.angular_velocity), l, 2000.0));

    // The fitted rotation maps the built shape onto the moving frame: every node within 2 mm of
    // its rigid position after three quarters of a second of tumbling.
    let mut built_centre = [0.0_f64; 3];
    for node in &def.nodes {
        for (sum, position) in built_centre.iter_mut().zip(wide(node.position)) {
            *sum += f64::from(node.mass) * position / total;
        }
    }
    for (index, node) in def.nodes.iter().enumerate() {
        let offset = sub(wide(node.position), built_centre);
        let offset = Vec3::new(offset[0] as f32, offset[1] as f32, offset[2] as f32);
        let rigid = fit.center + fit.rotation.rotate(offset);
        let miss = length_squared(sub(world(&frame, index), wide(rigid)));
        assert!(
            miss < 4.0e-6,
            "node {index} is {miss:.3e} m^2 from its rigid position"
        );
    }

    // An impulse given to the fitted body arrives in the frame as the same change of momentum and
    // of angular momentum about the center of mass.
    let impulse = Vec3::new(500.0, -1200.0, 800.0);
    let point = fit.center + Vec3::new(0.6, -0.3, 1.9);
    frame.apply_rigid_impulse(impulse, point);
    let (p_after, l_after) = momentum(&frame, wide(fit.center));
    let torque = cross(sub(wide(point), wide(fit.center)), wide(impulse));
    for axis in 0..3 {
        let dp = p_after[axis] - p[axis] - wide(impulse)[axis];
        let dl = l_after[axis] - l[axis] - torque[axis];
        assert!(dp.abs() < 0.1, "axis {axis}: linear momentum off by {dp} N s");
        assert!(dl.abs() < 0.2, "axis {axis}: angular momentum off by {dl} N m s");
    }
}

/// What ten seconds of one impact scene did to the frame's energy.
struct EnergyRun {
    initial: f64,
    /// Largest rise of the energy above its lowest earlier value, J.
    worst_rise: f64,
    last: f64,
    frame: NodeBeamFrame,
}

/// Drives a box frame at 10 m/s along +z into a wall for 600 frames of 1/60 s without gravity and
/// tracks kinetic plus elastic energy.
fn wall_impact(material: BeamMaterial, substeps: u8) -> EnergyRun {
    let mut def = steel_box(material).build().expect("box frame");
    def.place(slight_tilt(), Vec3::ZERO);
    def.set_motion(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO, Vec3::ZERO);
    let config = SolverConfig {
        substeps,
        ..SolverConfig::default()
    };
    let mut frame = NodeBeamFrame::new(&def, config).expect("frame");
    let wall = [ContactPlane {
        normal: Vec3::new(0.0, 0.0, -1.0),
        offset: -3.0,
        friction: 0.6,
    }];
    let initial = total_energy(&frame);
    let mut lowest = initial;
    let mut worst_rise = 0.0_f64;
    let mut last = initial;
    for step in 0..600 {
        frame.step(&StepInput {
            dt: DT,
            gravity: Vec3::ZERO,
            planes: &wall,
        });
        last = total_energy(&frame);
        assert!(
            last.is_finite(),
            "energy is not finite at step {step} with {substeps} substeps"
        );
        if last - lowest > worst_rise {
            worst_rise = last - lowest;
        }
        if last < lowest {
            lowest = last;
        }
    }
    for node in 0..frame.node_count() {
        assert!(frame.positions()[node].is_finite() && frame.velocities()[node].is_finite());
    }
    EnergyRun {
        initial,
        worst_rise,
        last,
        frame,
    }
}

#[test]
fn node_beam_is_stable_at_60_hz() {
    for (name, material) in [
        ("elastic", elastic_steel()),
        ("plastic", BeamMaterial::STEEL_TUBE),
    ] {
        let run = wall_impact(material, 8);
        println!(
            "wall impact, {name} steel, 8 substeps: energy {:.1} J -> {:.1} J, worst rise {:.4} J ({:.2e} of initial)",
            run.initial,
            run.last,
            run.worst_rise,
            run.worst_rise / run.initial
        );
        assert!(
            (run.initial - 60_000.0).abs() < 60.0,
            "1200 kg at 10 m/s is 60 kJ, the frame has {} J",
            run.initial
        );
        assert!(
            run.worst_rise <= 1.0e-3 * run.initial,
            "{name}: energy rose by {} J over an earlier value",
            run.worst_rise
        );
        assert!(
            run.last <= run.initial,
            "{name}: more energy after 10 s than before"
        );
        let fit = run.frame.rigid_fit();
        if name == "elastic" {
            assert!(
                fit.linear_velocity.z < -1.0,
                "the elastic frame did not bounce off the wall: {:?}",
                fit.linear_velocity
            );
            assert!(run.frame.break_log().is_empty());
        } else {
            assert!(
                run.last < 0.5 * run.initial,
                "the plastic frame kept {} J of {} J",
                run.last,
                run.initial
            );
            let flowed = (0..run.frame.beam_count())
                .filter(|&beam| run.frame.beam(beam).expect("beam").plastic_strain != 0.0)
                .count();
            assert!(flowed > 10, "only {flowed} beams flowed in a 10 m/s impact");
        }
    }
}

#[test]
fn node_beam_drop_comes_to_rest() {
    // The plastic steel frame is thrown down at 10 m/s from 3 m under gravity and settles.
    let mut def = steel_box(BeamMaterial::STEEL_TUBE).build().expect("box frame");
    def.place(slight_tilt(), Vec3::new(0.0, 3.0, 0.0));
    def.set_motion(Vec3::new(0.0, -10.0, 0.0), Vec3::ZERO, Vec3::ZERO);
    let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame");
    let ground = [ContactPlane {
        normal: Vec3::Y,
        offset: 0.0,
        friction: 0.8,
    }];
    let gravity = Vec3::new(0.0, -9.81, 0.0);
    let potential = |frame: &NodeBeamFrame| -> f64 {
        (0..frame.node_count())
            .map(|node| f64::from(frame.masses()[node]) * 9.81 * world(frame, node)[1])
            .sum()
    };
    let initial = total_energy(&frame) + potential(&frame);
    let mut lowest = initial;
    let mut worst_rise = 0.0_f64;
    for step in 0..600 {
        frame.step(&StepInput {
            dt: DT,
            gravity,
            planes: &ground,
        });
        let energy = total_energy(&frame) + potential(&frame);
        assert!(energy.is_finite(), "energy is not finite at step {step}");
        if energy - lowest > worst_rise {
            worst_rise = energy - lowest;
        }
        if energy < lowest {
            lowest = energy;
        }
    }
    println!(
        "drop: energy {initial:.1} J -> {lowest:.1} J, worst rise {worst_rise:.4} J, kinetic at rest {:.3e} J",
        frame.kinetic_energy()
    );
    assert!(worst_rise <= 1.0e-3 * initial, "energy rose by {worst_rise} J");
    assert!(
        frame.kinetic_energy() < 1.0,
        "the frame is still moving after 10 s: {} J",
        frame.kinetic_energy()
    );
    for node in 0..frame.node_count() {
        let height = world(&frame, node)[1];
        assert!(height > -1.0e-3, "node {node} is {height} m under the ground");
    }
}

#[test]
fn overflowing_loads_leave_the_previous_state_intact() {
    let mut def = FrameDef::new();
    def.add_node(Vec3::ZERO, 0.5);
    let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("free node");
    let load = Vec3::new(f32::MAX, 0.0, 0.0);
    frame.add_force(0, load).expect("finite force");
    let before = frame.digest();
    assert!(frame.add_force(0, load).is_err());
    assert_eq!(frame.digest(), before);
    assert!(frame.apply_impulse(0, load).is_err());
    assert_eq!(frame.velocities()[0], Vec3::ZERO);
}
