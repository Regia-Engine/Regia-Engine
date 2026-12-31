// SPDX-License-Identifier: MPL-2.0
//! Cloth, soft bodies and a rolling ball against textbook mechanics: the sag of a hanging strip,
//! the shape a soft body rests in, energy without input, and the speed of a sphere on a ramp.
//!
//! Fixed inputs and fixed step counts only: no clock, no GPU, no files.

use std::collections::BTreeMap;
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_physics::cloth::{
    ClothCollider, ClothConfig, ClothGrid, ClothShape, ClothSolver, SoftModel, SoftParams, SoftSolver,
};
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsPose, RigidBody, Velocity};
use regia_scene::Transform;

const DT: f32 = 1.0 / 60.0;
const G: f64 = 9.81;

/// Icosphere: an icosahedron subdivided `level` times, projected to radius `r`, outward wound.
fn icosphere(level: usize, r: f32, center: Vec3) -> (Vec<Vec3>, Vec<[usize; 3]>) {
    let t = (1.0 + 5.0f32.sqrt()) / 2.0;
    let mut v: Vec<Vec3> = [
        (-1.0, t, 0.0),
        (1.0, t, 0.0),
        (-1.0, -t, 0.0),
        (1.0, -t, 0.0),
        (0.0, -1.0, t),
        (0.0, 1.0, t),
        (0.0, -1.0, -t),
        (0.0, 1.0, -t),
        (t, 0.0, -1.0),
        (t, 0.0, 1.0),
        (-t, 0.0, -1.0),
        (-t, 0.0, 1.0),
    ]
    .iter()
    .map(|&(x, y, z)| Vec3::new(x, y, z).normalize())
    .collect();
    let mut f: Vec<[usize; 3]> = vec![
        [0, 11, 5],
        [0, 5, 1],
        [0, 1, 7],
        [0, 7, 10],
        [0, 10, 11],
        [1, 5, 9],
        [5, 11, 4],
        [11, 10, 2],
        [10, 7, 6],
        [7, 1, 8],
        [3, 9, 4],
        [3, 4, 2],
        [3, 2, 6],
        [3, 6, 8],
        [3, 8, 9],
        [4, 9, 5],
        [2, 4, 11],
        [6, 2, 10],
        [8, 6, 7],
        [9, 8, 1],
    ];
    for _ in 0..level {
        let mut mid = BTreeMap::new();
        let mut next = Vec::with_capacity(f.len() * 4);
        let mut midpoint = |a: usize, b: usize, v: &mut Vec<Vec3>| {
            *mid.entry((a.min(b), a.max(b))).or_insert_with(|| {
                v.push(((v[a] + v[b]) * 0.5).normalize());
                v.len() - 1
            })
        };
        for [a, b, c] in f {
            let ab = midpoint(a, b, &mut v);
            let bc = midpoint(b, c, &mut v);
            let ca = midpoint(c, a, &mut v);
            next.extend([[a, ab, ca], [b, bc, ab], [c, ca, bc], [ab, bc, ca]]);
        }
        f = next;
    }
    (v.into_iter().map(|p| center + p * r).collect(), f)
}

/// A `n × n × n` block of unit `size` cubes split into 5 tets each with alternating parity.
fn tet_block(n: usize, size: f32) -> (Vec<Vec3>, Vec<[usize; 4]>) {
    let idx = |x: usize, y: usize, z: usize| x + (n + 1) * (y + (n + 1) * z);
    let mut positions = Vec::new();
    for z in 0..=n {
        for y in 0..=n {
            for x in 0..=n {
                positions.push(Vec3::new(x as f32, y as f32, z as f32) * size);
            }
        }
    }
    let mut tets = Vec::new();
    for z in 0..n {
        for y in 0..n {
            for x in 0..n {
                let c = |i: usize| idx(x + (i & 1), y + ((i >> 1) & 1), z + ((i >> 2) & 1));
                let even = (x + y + z) % 2 == 0;
                let list: [[usize; 4]; 5] = if even {
                    [
                        [1, 2, 4, 7],
                        [0, 1, 2, 4],
                        [3, 1, 2, 7],
                        [5, 1, 4, 7],
                        [6, 2, 4, 7],
                    ]
                } else {
                    [
                        [0, 3, 5, 6],
                        [1, 0, 3, 5],
                        [2, 0, 3, 6],
                        [4, 0, 5, 6],
                        [7, 3, 5, 6],
                    ]
                };
                for t in list {
                    let mut t = t.map(c);
                    let p = t.map(|i| positions[i]);
                    if (p[1] - p[0]).dot((p[2] - p[0]).cross(p[3] - p[0])) < 0.0 {
                        t.swap(2, 3);
                    }
                    tets.push(t);
                }
            }
        }
    }
    (positions, tets)
}

/// Kinetic plus gravitational energy of the free particles, in joules.
fn mechanical_energy(solver: &ClothSolver, gravity: f64) -> f64 {
    solver
        .particles()
        .iter()
        .filter(|p| p.inv_mass > 0.0)
        .map(|p| {
            let mass = 1.0 / f64::from(p.inv_mass);
            let kinetic = 0.5 * mass * f64::from(p.velocity.length_squared());
            kinetic + mass * gravity * f64::from(p.position.y)
        })
        .sum()
}

/// `(smallest, largest)` of one coordinate over all particles.
fn extent(solver: &ClothSolver, axis: Vec3) -> (f32, f32) {
    solver
        .particles()
        .iter()
        .map(|p| p.position.dot(axis))
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), x| {
            (lo.min(x), hi.max(x))
        })
}

/// Relative difference `|a / b - 1|`.
fn off_by(a: f64, b: f64) -> f64 {
    (a / b - 1.0).abs()
}

/// Lowest point below the supports of a 2 m inextensible strip hung over a 1.6 m span, after 20
/// seconds. It starts as a V with every link at its rest length.
fn strip_sag(substeps: u32) -> f64 {
    const ROWS: usize = 21;
    const COLUMNS: usize = 4;
    let config = ClothConfig {
        substeps,
        damping: 2.0,
        ..ClothConfig::default()
    };
    let mut strip = ClothSolver::new(config).expect("config");
    let grid = strip
        .add_grid(&ClothGrid {
            origin: Vec3::ZERO,
            u_axis: Vec3::X,
            v_axis: Vec3::Z,
            columns: COLUMNS,
            rows: ROWS,
            spacing: 0.1,
            particle_mass: 0.05,
            stretch_compliance: 0.0,
            shear_compliance: 1e-4,
            bend_compliance: 1.0,
        })
        .expect("grid");
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let index = grid.index(column, row).expect("grid index");
            let drop = row.min(ROWS - 1 - row) as f32 * 0.06;
            let position = Vec3::new(column as f32 * 0.1, -drop, row as f32 * 0.08);
            strip.set_position(index, position).expect("position");
            if row == 0 || row == ROWS - 1 {
                strip.pin(index).expect("pin");
            }
        }
    }
    for _ in 0..1200 {
        strip.step(DT).expect("step");
    }
    -f64::from(extent(&strip, Vec3::Y).0)
}

/// Sag of a catenary of `length` over `span`: `sinh(x) = x length / span` with `x = span / 2c`,
/// sag `c (cosh(x) - 1)`.
fn catenary_sag(length: f64, span: f64) -> f64 {
    let ratio = length / span;
    let mut x = 2.0f64;
    for _ in 0..60 {
        x -= (x.sinh() - ratio * x) / (x.cosh() - ratio);
    }
    span / (2.0 * x) * (x.cosh() - 1.0)
}

/// The sag is set by length and span, so it must not follow the substep count. Tolerances: 4 % of
/// the catenary at 4 substeps (one sweep per substep leaves the links a little long), 1.5 % at the
/// default 8 and at 16, and 1 % between those two.
#[test]
fn hanging_strip_sag_matches_the_catenary_at_every_substep_count() {
    let expected = catenary_sag(2.0, 1.6);
    let [coarse, default, fine] = [4, 8, 16].map(strip_sag);
    eprintln!(
        "sag {coarse:.4} / {default:.4} / {fine:.4} m at 4 / 8 / 16 substeps, catenary {expected:.4} m"
    );
    assert!(off_by(coarse, expected) < 0.04, "4 substeps: {coarse}");
    assert!(off_by(default, expected) < 0.015, "8 substeps: {default}");
    assert!(off_by(fine, expected) < 0.015, "16 substeps: {fine}");
    assert!(off_by(default, fine) < 0.01, "8 against 16: {default}, {fine}");
}

/// An 11 x 11 sheet of 0.1 m cells, level at a height of 2 m.
fn level_sheet(substeps: u32, damping: f32, corners_only: bool) -> ClothSolver {
    let config = ClothConfig {
        substeps,
        damping,
        ..ClothConfig::default()
    };
    let mut sheet = ClothSolver::new(config).expect("config");
    let grid = sheet
        .add_grid(&ClothGrid {
            origin: Vec3::new(0.0, 2.0, 0.0),
            u_axis: Vec3::X,
            v_axis: Vec3::Z,
            columns: 11,
            rows: 11,
            spacing: 0.1,
            particle_mass: 0.05,
            stretch_compliance: 0.0,
            shear_compliance: 1e-4,
            bend_compliance: 1e-2,
        })
        .expect("grid");
    for column in 0..11 {
        let pinned_rows: &[usize] = match (corners_only, column) {
            (false, _) => &[0],
            (true, 0 | 10) => &[0, 10],
            (true, _) => &[],
        };
        for &row in pinned_rows {
            sheet
                .pin(grid.index(column, row).expect("grid index"))
                .expect("pin");
        }
    }
    sheet
}

/// A sheet pinned at its corners at exactly its rest size cannot sag at all if its links are
/// inextensible, so what is left is the residual of one sweep per substep. It must shrink with the
/// substep, by at least 1.8 times per doubling from 4 to 16.
#[test]
fn taut_sheet_sag_is_solver_residual_that_shrinks_with_the_substep() {
    let sag = [4, 8, 16].map(|substeps| {
        let mut sheet = level_sheet(substeps, 1.0, true);
        for _ in 0..1200 {
            sheet.step(DT).expect("step");
        }
        2.0 - extent(&sheet, Vec3::Y).0
    });
    eprintln!("taut sheet sag {sag:.4?} m at 4 / 8 / 16 substeps");
    assert!(sag[0] < 0.1, "4 substeps: {}", sag[0]);
    assert!(sag[0] > 1.8 * sag[1] && sag[1] > 1.8 * sag[2], "{sag:?}");
}

#[derive(Debug, Clone, Copy)]
enum Body {
    /// Closed surface that keeps its volume.
    Pressure,
    /// Tetrahedra that keep their volumes.
    Tetra,
    /// One rigid shape-matching cluster.
    RigidShape,
    /// One cluster that moves 30 % of the way to its shape per substep.
    LooseShape,
}

const BODIES: [Body; 4] = [Body::Pressure, Body::Tetra, Body::RigidShape, Body::LooseShape];

/// A ball of 1 m diameter (`Tetra`: a cube of 0.8 m) centered at height `y`, in its rest shape.
fn soft_body(body: Body, substeps: u32, damping: f32, y: f32, gravity: f32) -> SoftSolver {
    let config = ClothConfig {
        substeps,
        damping,
        gravity: Vec3::new(0.0, -gravity, 0.0),
        ..ClothConfig::default()
    };
    let params = SoftParams {
        config,
        particle_mass: 0.005,
        edge_compliance: 1e-3,
    };
    let (ball, triangles) = icosphere(2, 0.5, Vec3::Y * y);
    let shape = |stiffness| SoftModel::ShapeMatch {
        clusters: vec![(0..ball.len()).collect()],
        stiffness,
        beta: 0.0,
    };
    let solver = match body {
        Body::Pressure => {
            let model = SoftModel::Pressure {
                triangles,
                pressure: 1.0,
                volume_compliance: 0.0,
            };
            SoftSolver::new(&ball, model, params)
        }
        Body::Tetra => {
            let (block, tets) = tet_block(4, 0.2);
            let block: Vec<Vec3> = block.iter().map(|p| *p + Vec3::Y * (y - 0.4)).collect();
            let model = SoftModel::Tetra {
                tets,
                volume_compliance: 0.0,
            };
            SoftSolver::new(&block, model, params)
        }
        Body::RigidShape => SoftSolver::new(&ball, shape(1.0), params),
        Body::LooseShape => SoftSolver::new(&ball, shape(0.3), params),
    };
    solver.expect("soft body")
}

fn add_floor(body: &mut SoftSolver) {
    let floor = ClothCollider {
        shape: ClothShape::Plane {
            normal: Vec3::Y,
            offset: 0.0,
        },
        friction: 0.5,
    };
    body.cloth_mut().add_collider(floor).expect("floor");
}

/// Metric: height and width of the body 20 seconds after it was set down on a floor. 8 and 16
/// substeps must agree within 1.5 %; volume models must also keep their volume within 0.1 %.
#[test]
fn soft_body_rest_shape_does_not_depend_on_the_substep_count() {
    for kind in BODIES {
        let [default, fine] = [8, 16].map(|substeps| {
            let mut body = soft_body(kind, substeps, 1.0, 0.52, 9.81);
            add_floor(&mut body);
            for _ in 0..1200 {
                body.step(DT).expect("step");
            }
            if matches!(kind, Body::Pressure | Body::Tetra) {
                let kept = f64::from(body.volume()) / f64::from(body.rest_volume());
                assert!(
                    (kept - 1.0).abs() < 1e-3,
                    "{kind:?}, {substeps} substeps: volume {kept}"
                );
            }
            let (low, high) = extent(body.cloth(), Vec3::Y);
            let (left, right) = extent(body.cloth(), Vec3::X);
            [f64::from(high - low), f64::from(right - left)]
        });
        eprintln!("{kind:?}: height, width {default:.4?} m at 8 substeps, {fine:.4?} m at 16");
        for (a, b) in default.into_iter().zip(fine) {
            assert!(off_by(a, b) < 0.015, "{kind:?}: {default:?} against {fine:?}");
        }
    }
}

/// Steps a solver 600 times and checks its mechanical energy after every step.
///
/// Every body starts in its rest shape, so its elastic energy starts at zero and is never negative:
/// if the total never grows, kinetic plus gravitational energy never exceeds its start. Elastic
/// energy that turns back into motion may raise the mechanical part from one step to the next, so
/// the second check compares the peaks of successive 60-step windows and allows 0.5 % of `scale`
/// for what the body still stores.
fn assert_no_energy_gain(name: &str, scale: f64, mut energy_after_step: impl FnMut(bool) -> f64) {
    let start = energy_after_step(false);
    let mut last_peak = start;
    for window in 0..10 {
        let mut peak = f64::NEG_INFINITY;
        for step in 0..60 {
            let energy = energy_after_step(true);
            assert!(
                energy <= start,
                "{name}: gained {} J by step {}",
                energy - start,
                window * 60 + step + 1
            );
            peak = peak.max(energy);
        }
        assert!(
            peak <= last_peak + 0.005 * scale,
            "{name}: peak rose from {last_peak} to {peak} J in window {window}"
        );
        last_peak = peak;
    }
}

#[test]
fn swinging_cloth_gains_no_energy() {
    for corners_only in [true, false] {
        for damping in [0.0, 0.1] {
            for substeps in [4, 8, 16] {
                let mut sheet = level_sheet(substeps, damping, corners_only);
                // The weight of the sheet times its 1 m side.
                let scale = 0.05 * 121.0 * G;
                let name = format!("corners {corners_only}, damping {damping}, {substeps} substeps");
                assert_no_energy_gain(&name, scale, |step| {
                    if step {
                        sheet.step(DT).expect("step");
                    }
                    mechanical_energy(&sheet, G)
                });
            }
        }
    }
}

#[test]
fn dropped_soft_bodies_gain_no_energy() {
    for kind in BODIES {
        for damping in [0.0, 0.1] {
            for substeps in [4, 8, 16] {
                let mut body = soft_body(kind, substeps, damping, 1.5, 9.81);
                add_floor(&mut body);
                // The weight of the body times 1 m, the height it falls.
                let scale = 0.005 * body.cloth().particles().len() as f64 * G;
                let name = format!("{kind:?}, damping {damping}, {substeps} substeps");
                assert_no_energy_gain(&name, scale, |step| {
                    if step {
                        body.step(DT).expect("step");
                    }
                    mechanical_energy(body.cloth(), G)
                });
            }
        }
    }
}

/// No gravity, no floor, no damping: a spin of 4 rad/s with a squash on top.
#[test]
fn spinning_soft_bodies_gain_no_energy() {
    for kind in BODIES {
        for substeps in [4, 8, 16] {
            let mut body = soft_body(kind, substeps, 0.0, 0.0, 0.0);
            for i in 0..body.cloth().particles().len() {
                let p = body.cloth().particles()[i].position;
                let velocity = Vec3::new(p.x * 0.5 - p.y * 4.0, p.x * 4.0 - p.y * 0.5, 0.0);
                body.cloth_mut().set_velocity(i, velocity).expect("velocity");
            }
            let scale = mechanical_energy(body.cloth(), 0.0);
            let name = format!("{kind:?}, {substeps} substeps");
            assert_no_energy_gain(&name, scale, |step| {
                if step {
                    body.step(DT).expect("step");
                }
                mechanical_energy(body.cloth(), 0.0)
            });
        }
    }
}

/// Outcome of two seconds on a ramp.
struct Descent {
    /// Height lost, in meters.
    drop: f64,
    /// Squared speed at the start of the measured stretch.
    start_speed_squared: f64,
    speed: f64,
    /// Speed of the contact point over the ramp.
    slip: f64,
}

/// A solid sphere released on a ramp of `degrees`.
fn roll(degrees: f32, radius: f32, friction: f32, hz: u32) -> Descent {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / f64::from(hz),
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = f64::from(hz);
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    let tilt = Quat::from_rotation_z(-degrees.to_radians());
    app.world_mut().spawn((
        Transform {
            translation: tilt * Vec3::new(0.0, -0.5, 0.0),
            rotation: tilt,
            ..Transform::IDENTITY
        },
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(40.0, 0.5, 4.0),
            },
            friction,
            ..Collider::default()
        },
    ));
    let ball = app
        .world_mut()
        .spawn((
            Transform::from_translation(tilt * Vec3::new(-30.0, radius, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius },
                friction,
                ..Collider::default()
            },
            Velocity::default(),
        ))
        .id();
    let read = |app: &App| {
        let height = app.world().get::<PhysicsPose>(ball).expect("pose").translation.y;
        let velocity = app.world().get::<Velocity>(ball).expect("velocity");
        (height, velocity.linear.length(), velocity.angular.length())
    };
    app.update();
    let (start_height, start_speed, _) = read(&app);
    for _ in 0..2 * hz {
        app.update();
    }
    let (height, speed, spin) = read(&app);
    Descent {
        drop: f64::from(start_height - height),
        start_speed_squared: f64::from(start_speed).powi(2),
        speed: f64::from(speed),
        slip: f64::from((speed - spin * radius).abs()),
    }
}

/// A rolling solid sphere has `v^2 = 10/7 g h` (two sevenths of its energy is spin). Tolerance 1 %
/// on speed and on slip. The frictionless control must reach the sliding speed `v^2 = 2 g h`
/// instead, within 0.5 %, which is 18 % faster: the friction does turn the ball.
#[test]
fn a_ball_rolls_down_a_ramp_at_the_analytic_speed() {
    for degrees in [5.0, 10.0, 20.0, 30.0] {
        for hz in [60, 120] {
            for radius in [0.25, 0.5] {
                let run = roll(degrees, radius, 0.8, hz);
                let expected = (run.start_speed_squared + 10.0 / 7.0 * G * run.drop).sqrt();
                eprintln!(
                    "{degrees} degrees, radius {radius}, {hz} Hz: {:.4} m/s, expected {expected:.4}, slip {:.4}",
                    run.speed, run.slip
                );
                assert!(run.drop > 0.1, "{degrees} degrees: dropped {} m", run.drop);
                assert!(
                    off_by(run.speed, expected) < 0.01,
                    "{degrees} degrees, radius {radius}, {hz} Hz: {} m/s, expected {expected}",
                    run.speed
                );
                assert!(
                    run.slip < 0.01 * run.speed,
                    "{degrees} degrees, radius {radius}, {hz} Hz: slips at {} m/s",
                    run.slip
                );
            }
            let run = roll(degrees, 0.25, 0.0, hz);
            let expected = (run.start_speed_squared + 2.0 * G * run.drop).sqrt();
            assert!(
                off_by(run.speed, expected) < 0.005,
                "{degrees} degrees, no friction, {hz} Hz: {} m/s, expected {expected}",
                run.speed
            );
        }
    }
}
