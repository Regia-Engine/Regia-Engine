// SPDX-License-Identifier: MPL-2.0
//! Bodies that fly from their own shape (`regia_physics::aero::shell_body`, ADR-16987): the load source of
//! an aircraft, hinged parts, the overlap of panels and shape, rollback, the file format, and
//! `AeroShellBody` on plain dynamic bodies. All headless.

use regia_app::FixedTime;
use regia_core::math::det::quat_normalize;
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::*;
use regia_physics::aero::asset::{
    AIRCRAFT_FORMAT_VERSION, AircraftAsset, aircraft_migration_sources, migrate_aircraft,
};
use regia_physics::aero::shell::{AeroShell, ShellCache, ShellSource};
use regia_physics::aero::shell_body::{
    AeroShapes, AeroShellBody, AeroShellState, HingedPart, LoadSource, ShellBox, ShellConfig, ShellHinge,
    ShellModel, ShellShape, drive_shell_bodies,
};
use regia_physics::aero::trim::{TrimTarget, solve};
use regia_physics::aero::{
    AeroEnvironment, AeroSurface, Aircraft, AircraftConfig, AircraftInput, ControlChannel, ControlLink,
    Kinematics, SurfaceKind, SurfaceState, evaluate_loads, evaluate_loads_with_shell, trainer,
};
use regia_physics::{
    BodyDescriptor, BodyHandle, ColliderDescriptor, ColliderShape, ExternalForce, PhysicsWorld, ShapeAxis,
    sync_velocity_and_forces,
};

const DT: f32 = 1.0 / 60.0;
const GRAVITY: Vec3 = Vec3::new(0.0, -9.81, 0.0);

/// A rotation about +X by a small angle in degrees, + nose up.
fn nose_up(degrees: f32) -> Quat {
    let half = degrees.to_radians() * 0.5;
    Quat::from_xyzw(half.sin(), 0.0, 0.0, half.cos())
}

fn part(name: &str, center: Vec3, size: Vec3) -> ShellBox {
    ShellBox {
        name: name.into(),
        center,
        half_extents: size * 0.5,
        ..ShellBox::default()
    }
}

fn hinge(origin: Vec3, channel: ControlChannel, degrees: f32) -> Option<ShellHinge> {
    Some(ShellHinge {
        origin,
        axis: Vec3::X,
        controls: vec![ControlLink {
            channel,
            max_deflection_deg: degrees,
        }],
    })
}

/// A sailplane from plain boxes: a slim fuselage, a thin wing at 6° with raised tips, a tail with an elevator
/// behind it. No panels, no engine, no gear.
fn box_glider() -> AircraftConfig {
    let mut boxes = vec![part(
        "fuselage",
        Vec3::new(0.0, 0.0, 0.475),
        Vec3::new(0.4, 0.5, 5.35),
    )];
    for side in [-1.0_f32, 1.0] {
        let raise = (side * 7.0_f32).to_radians() * 0.5;
        boxes.push(ShellBox {
            rotation: Quat::from_xyzw(0.0, 0.0, raise.sin(), raise.cos()) * nose_up(6.0),
            ..part(
                if side < 0.0 { "left wing" } else { "right wing" },
                Vec3::new(side * 2.7, 0.35, -0.2),
                Vec3::new(5.4, 0.03, 1.0),
            )
        });
    }
    boxes.push(part(
        "tailplane",
        Vec3::new(0.0, 0.2, 2.9),
        Vec3::new(3.0, 0.02, 0.5),
    ));
    boxes.push(ShellBox {
        hinge: hinge(Vec3::new(0.0, 0.2, 3.15), ControlChannel::Pitch, -20.0),
        ..part("elevator", Vec3::new(0.0, 0.2, 3.3), Vec3::new(3.0, 0.02, 0.3))
    });
    boxes.push(part("fin", Vec3::new(0.0, 0.8, 2.9), Vec3::new(0.02, 1.1, 0.8)));
    AircraftConfig {
        mass: 300.0,
        center_of_mass: Vec3::new(0.0, 0.0, -0.5),
        inertia: Vec3::new(500.0, 1300.0, 900.0),
        fuselage_half_extents: Vec3::new(0.2, 0.25, 2.675),
        parasite_drag_area: 0.0,
        surfaces: Vec::new(),
        engines: Vec::new(),
        gear: Vec::new(),
        shell: ShellConfig {
            source: LoadSource::Shell,
            boxes,
            ..ShellConfig::default()
        },
        ..AircraftConfig::default()
    }
}

fn fly(physics: &mut PhysicsWorld, plane: &mut Aircraft, input: AircraftInput, steps: usize) {
    let env = AeroEnvironment::default();
    for _ in 0..steps {
        plane
            .update_with_layers(physics, input, &env, DT, None)
            .expect("update");
        physics.step_simulation(GRAVITY, DT);
    }
}

fn release(config: AircraftConfig, speed: f32) -> (PhysicsWorld, Aircraft) {
    let mut physics = PhysicsWorld::default();
    let plane = Aircraft::spawn(
        &mut physics,
        config,
        Vec3::new(0.0, 1500.0, 0.0),
        Quat::IDENTITY,
        Vec3::new(0.0, 0.0, -speed),
    )
    .expect("spawn");
    (physics, plane)
}

/// Loads, surface states and thrusts of `config` at a sweep of attitudes, speeds and inputs, as one
/// number. It covers the same values in the same order as the digest in `tests/aircraft.rs`.
fn loads_digest(config: &AircraftConfig, with_shell_entry: bool) -> u64 {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |value: f32| {
        for byte in value.to_bits().to_le_bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let env = AeroEnvironment {
        wind: Vec3::new(2.0, 0.0, -1.0),
        ..AeroEnvironment::default()
    };
    let mut model = config.shell_model(None).expect("shell");
    for i in 0..240_u8 {
        let t = f32::from(i);
        let kin = Kinematics {
            rotation: quat_normalize(Quat::from_xyzw(
                0.01 * (t % 17.0) - 0.05,
                0.02,
                0.003 * (t % 29.0),
                1.0,
            )),
            center_of_mass: Vec3::new(t, 40.0 * t, -3.0 * t),
            linear_velocity: Vec3::new(0.1 * (t % 11.0), 3.0 - 0.3 * (t % 23.0), -1.3 * t),
            angular_velocity: Vec3::new(0.02 * (t % 7.0), -0.03 * (t % 5.0), 0.1 * (t % 3.0)),
        };
        let input = AircraftInput {
            pitch: 0.1 * (t % 13.0) - 0.6,
            roll: 0.1 * (t % 19.0) - 0.9,
            yaw: 0.2 * (t % 9.0) - 0.8,
            throttle: 0.05 * (t % 21.0),
            flaps: 0.25 * (t % 5.0),
            ..AircraftInput::default()
        };
        let mut surfaces = vec![SurfaceState::default(); config.active_surfaces().len()];
        let mut thrusts = vec![0.0; config.engines.len()];
        let loads = if with_shell_entry {
            let model = model.as_mut();
            evaluate_loads_with_shell(config, model, &kin, &input, &env, &mut surfaces, &mut thrusts)
        } else {
            evaluate_loads(config, &kin, &input, &env, &mut surfaces, &mut thrusts)
        };
        for v in [loads.aero_force, loads.thrust_force, loads.torque] {
            v.to_array().into_iter().for_each(&mut mix);
        }
        [loads.cl, loads.cd, f32::from(u8::from(loads.stalled))]
            .into_iter()
            .for_each(&mut mix);
        for s in &surfaces {
            [
                s.alpha,
                s.deflection,
                s.coefficients.cl,
                s.coefficients.cd,
                s.coefficients.cm,
                s.dynamic_pressure,
                s.lift,
                s.drag,
            ]
            .into_iter()
            .for_each(&mut mix);
            s.force.to_array().into_iter().for_each(&mut mix);
        }
        thrusts.into_iter().for_each(&mut mix);
    }
    digest
}

/// The trainer's loads as they were before an aircraft had a load source.
const TRAINER_LOADS_PIN: u64 = 0x49ab_7c1a_e3be_2127;

#[test]
fn panel_aircraft_keep_every_pin() {
    let config = trainer();
    assert_eq!(config.shell, ShellConfig::default());
    assert_eq!(config.shell.source, LoadSource::Panels);
    let digest = loads_digest(&config, false);
    assert_eq!(digest, TRAINER_LOADS_PIN, "{digest:#x}");
    assert_eq!(digest, loads_digest(&config, true));

    // Boxes and overrides without a source that reads them change nothing.
    let mut dressed = config;
    dressed.shell.boxes = box_glider().shell.boxes;
    dressed.shell.parasite_drag_area = Some(3.0);
    dressed.shell.reference_area = Some(2.0);
    assert!(dressed.shell_model(None).expect("valid").is_none());
    assert_eq!(digest, loads_digest(&dressed, true));
}

#[test]
fn box_glider_flies_and_settles() {
    let (mut physics, mut plane) = release(box_glider(), 26.0);
    let mut last = None;
    for second in 0..90 {
        fly(&mut physics, &mut plane, AircraftInput::default(), 60);
        let state = plane.state(&physics).expect("state");
        assert!(
            state.bank.abs() < 0.35 && state.pitch.abs() < 0.8,
            "{second} s: {state:?}"
        );
        last = Some(state);
    }
    let start = last.expect("flew");
    // Steady: speed, attitude and glide angle hold for the next ten seconds.
    fly(&mut physics, &mut plane, AircraftInput::default(), 600);
    let end = plane.state(&physics).expect("state");
    let (v0, v1) = (start.linear_velocity.length(), end.linear_velocity.length());
    assert!((v1 - v0).abs() < 0.03 * v0, "{v0} then {v1}");
    assert!(
        (end.pitch - start.pitch).abs() < 0.02,
        "{} then {}",
        start.pitch,
        end.pitch
    );
    assert!(end.bank.abs() < 0.2, "{}", end.bank);
    assert!(v1 > 12.0 && v1 < 60.0, "{v1}");
    let (ahead, down) = (end.linear_velocity.with_y(0.0).length(), -end.linear_velocity.y);
    assert!(down > 0.0 && ahead / down > 5.0, "glide ratio {}", ahead / down);
    // The shape carries the weight.
    let lift = plane.shell_loads().force.y / (300.0 * 9.81);
    assert!((lift - 1.0).abs() < 0.05, "{lift}");
}

#[test]
fn glider_with_mass_aft_departs() {
    let mut config = box_glider();
    config.center_of_mass.z = 1.2;
    let (mut physics, mut plane) = release(config, 26.0);
    let mut worst_pitch = 0.0_f32;
    for _ in 0..600 {
        fly(&mut physics, &mut plane, AircraftInput::default(), 1);
        let state = plane.state(&physics).expect("state");
        worst_pitch = worst_pitch.max(state.air.alpha.abs());
    }
    assert!(worst_pitch > 0.7, "angle of attack stayed within {worst_pitch}");
}

#[test]
fn the_glider_trims_from_its_shape() {
    let config = box_glider();
    let trim = solve(&config, &TrimTarget::glide(30.0, 1000.0)).expect("trim");
    assert!(trim.flight_path < 0.0 && trim.flight_path > -0.2, "{trim:?}");
    let (mut physics, _) = release(config.clone(), 30.0);
    let mut plane = Aircraft::spawn(
        &mut physics,
        config,
        Vec3::new(0.0, 1000.0, 50.0),
        trim.rotation(),
        trim.velocity(),
    )
    .expect("spawn");
    fly(&mut physics, &mut plane, trim.input(), 300);
    let state = plane.state(&physics).expect("state");
    assert!((state.linear_velocity.length() - 30.0).abs() < 0.6, "{state:?}");
}

#[test]
fn hinged_part_turns_patches_without_rescan() {
    let config = box_glider();
    let mut cache = ShellCache::default();
    let mut source = ShellSource::new();
    for part in &config.shell.boxes {
        source
            .add_box(part.center, part.half_extents, part.rotation)
            .expect("box");
    }
    let elevator = HingedPart {
        center: Vec3::new(0.0, 0.2, 3.3),
        half_extents: Vec3::new(1.5, 0.01, 0.15),
        rotation: Quat::IDENTITY,
        origin: Vec3::new(0.0, 0.2, 3.15),
        axis: Vec3::X,
        angle: 0.0,
    };
    source
        .split_box(elevator.center, elevator.half_extents, elevator.rotation)
        .expect("split");
    let rest = cache.get_or_scan(&source).expect("scan");
    let mut model = ShellModel::new(rest.clone(), &[elevator]);
    let turned: Vec<usize> = model.hinge_patches(0).iter().map(|i| usize::from(*i)).collect();
    assert!(
        !turned.is_empty() && turned.len() < rest.patches().len() / 2,
        "{turned:?}"
    );
    // The part turns its whole surface and nothing of the tailplane that touches it: two skins, the
    // trailing edge and the tips.
    let turned_area: f32 = turned.iter().map(|index| rest.patches()[*index].area).sum();
    let surface = 2.0 * 3.0 * 0.3 + 3.0 * 0.02 + 2.0 * 0.3 * 0.02;
    assert!(
        (turned_area - surface).abs() < 0.05 * surface,
        "{turned_area} of {surface}"
    );
    let kin = Kinematics {
        center_of_mass: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        linear_velocity: Vec3::new(0.0, 0.0, -30.0),
        angular_velocity: Vec3::ZERO,
    };
    let env = AeroEnvironment::default();
    let level = model.loads(&kin, &env, Vec3::ZERO);

    // About +X a positive angle moves the trailing edge down: more lift behind, nose down.
    assert!(model.turn(0, 0.3));
    let down = model.loads(&kin, &env, Vec3::ZERO);
    assert!(down.force.y > level.force.y && down.torque.x < level.torque.x);
    for (index, (now, was)) in model.shell().patches().iter().zip(rest.patches()).enumerate() {
        if turned.contains(&index) {
            // The tips face along the hinge line, so only their place changes.
            let moved = if was.normal.x.abs() > 0.9 {
                (now.center - was.center).length() > 0.01
            } else {
                (now.normal - was.normal).length() > 0.1
            };
            assert!(moved, "patch {index} did not turn");
            assert!((now.normal.length() - 1.0).abs() < 1.0e-5);
            assert_eq!(now.area, was.area);
        } else {
            assert_eq!(now, was, "patch {index} moved");
        }
    }
    // Any number of turns comes back to the same bits, and none of them scanned.
    for step in 0..500 {
        assert!(model.turn(0, 0.001 * step as f32));
    }
    assert!(model.turn(0, 0.0));
    assert_eq!(model.shell(), rest.as_ref());
    assert_eq!(cache.scans(), 1);
    assert!(!model.turn(1, 0.1) && !model.turn(0, f32::NAN));

    // The stick turns it on an aircraft: a pull raises the elevator.
    let (mut physics, mut plane) = release(config, 30.0);
    let pull = AircraftInput {
        pitch: 1.0,
        ..AircraftInput::default()
    };
    fly(&mut physics, &mut plane, pull, 1);
    let angle = plane
        .shell()
        .and_then(|shell| shell.hinge_angle(0))
        .expect("hinge");
    assert!((angle + 20.0_f32.to_radians()).abs() < 1.0e-6, "{angle}");
    assert!(plane.shell_loads().torque.x > 0.0);
}

/// A wing slab with a fuselage through it, and a panel over the right half of the wing.
fn winged_box(source: LoadSource) -> AircraftConfig {
    AircraftConfig {
        surfaces: vec![AeroSurface {
            name: "right wing".into(),
            kind: SurfaceKind::Wing,
            position: Vec3::new(2.25, 0.0, -0.25),
            span: 3.5,
            chord: 1.0,
            ..AeroSurface::default()
        }],
        shell: ShellConfig {
            source,
            boxes: vec![
                part("fuselage", Vec3::ZERO, Vec3::new(1.0, 1.0, 5.0)),
                part("left wing", Vec3::new(-2.25, 0.0, 0.0), Vec3::new(3.5, 0.1, 1.0)),
                part("right wing", Vec3::new(2.25, 0.0, 0.0), Vec3::new(3.5, 0.1, 1.0)),
            ],
            ..ShellConfig::default()
        },
        ..box_glider()
    }
}

#[test]
fn panel_region_is_not_counted_twice() {
    let config = winged_box(LoadSource::Both);
    let model = config.shell_model(None).expect("shell").expect("in use");
    let patches = model.shell().patches();
    let mut covered_area = 0.0;
    for (index, patch) in patches.iter().enumerate() {
        let on_right_wing = patch.center.x > 0.6 && patch.center.z.abs() < 0.6;
        assert_eq!(model.is_covered(index), on_right_wing, "patch {index} {patch:?}");
        if on_right_wing {
            covered_area += patch.area;
        }
    }
    // Both skins, the two long edges and the tip.
    let skin = 2.0 * 3.5 + 2.0 * 3.5 * 0.1 + 0.1;
    assert!(
        (covered_area - skin).abs() < 0.1 * skin,
        "{covered_area} of {skin}"
    );

    // The sum has to be the panel, plus the fuselage, plus half of what the two wings add to it. Cutting
    // the covered wing off the shape is no fair comparison: the other one would lose half its span.
    let mut bare = winged_box(LoadSource::Shell);
    bare.shell.boxes.truncate(1);
    let kin = Kinematics {
        center_of_mass: Vec3::ZERO,
        rotation: nose_up(4.0),
        linear_velocity: Vec3::new(0.0, 0.0, -40.0),
        angular_velocity: Vec3::ZERO,
    };
    let total = |config: &AircraftConfig| {
        let mut model = config.shell_model(None).expect("shell");
        evaluate_loads_with_shell(
            config,
            model.as_mut(),
            &kin,
            &AircraftInput::default(),
            &AeroEnvironment::default(),
            &mut vec![SurfaceState::default(); config.active_surfaces().len()],
            &mut [],
        )
        .aero_force
    };
    let both = total(&config);
    let panels = total(&winged_box(LoadSource::Panels));
    let shape = total(&winged_box(LoadSource::Shell));
    let expected = panels + (shape + total(&bare)) * 0.5;
    assert!(
        (both - expected).length() < 0.05 * expected.length(),
        "{both} vs {expected}"
    );
    assert!(both.y < 0.8 * (panels.y + shape.y), "{both}, {panels}, {shape}");
}

#[test]
fn shell_aircraft_rollback_is_bit_equal() {
    let input = |step: usize| AircraftInput {
        pitch: 0.4 * ((step / 20) % 3) as f32 - 0.4,
        ..AircraftInput::default()
    };
    let (mut physics, mut plane) = release(box_glider(), 28.0);
    let step = |physics: &mut PhysicsWorld, plane: &mut Aircraft, index: usize| {
        fly(physics, plane, input(index), 1);
        let s = plane.state(physics).expect("state");
        let l = *plane.shell_loads();
        [
            s.translation,
            s.linear_velocity,
            s.body_rates,
            Vec3::from_slice(&s.rotation.to_array()[..3]),
            l.force,
            l.torque,
        ]
        .map(|v| v.to_array().map(f32::to_bits))
    };
    for index in 0..60 {
        step(&mut physics, &mut plane, index);
    }
    let saved = plane.snapshot(&physics).expect("snapshot");
    let ahead: Vec<_> = (60..180)
        .map(|index| step(&mut physics, &mut plane, index))
        .collect();
    plane.restore(&mut physics, &saved).expect("restore");
    let again: Vec<_> = (60..180)
        .map(|index| step(&mut physics, &mut plane, index))
        .collect();
    assert_eq!(ahead.len(), 120);
    assert_eq!(ahead, again);

    // Another shape is another aircraft.
    let mut box_source = ShellSource::new();
    box_source
        .add_box(Vec3::ZERO, Vec3::new(1.0, 0.1, 1.0), Quat::IDENTITY)
        .expect("box");
    plane.set_shell_source(Some(box_source)).expect("scan");
    let refused = plane.restore(&mut physics, &saved).expect_err("other shape");
    assert_eq!(refused.code(), "aircraft_invalid_config");
}

#[test]
fn aircraft_ron_load_source_round_trip() {
    assert_eq!(AIRCRAFT_FORMAT_VERSION, 2);
    let mut config = box_glider();
    config.shell.parasite_drag_area = Some(0.05);
    config.shell.reference_area = Some(10.8);
    for source in LoadSource::ALL {
        config.shell.source = source;
        config.surfaces = trainer().surfaces;
        let asset = AircraftAsset {
            name: "glider".into(),
            config: config.clone(),
            ..AircraftAsset::default()
        };
        let text = asset.to_ron().expect("write");
        assert_eq!(AircraftAsset::from_ron(&text).expect("read"), asset);
        assert_eq!(LoadSource::from_name(source.name()), Some(source));
    }
    let sparse = r#"(format_version: 2, name: "x", config: (surfaces: [], shell: (source: Shell)))"#;
    let sparse = AircraftAsset::from_ron(sparse).expect("read").config;
    assert!(sparse.shell_model(None).expect("scan").is_some());
}

#[test]
fn older_aircraft_ron_migrates() {
    assert_eq!(aircraft_migration_sources(), [1]);
    let old = "// kept\n(format_version: 1, name: \"old\", config: (mass: 900.0))";
    let new = migrate_aircraft(old).expect("migrate");
    assert!(
        new.contains("// kept") && new.contains("format_version: 2"),
        "{new}"
    );
    let asset = AircraftAsset::from_ron(&new).expect("read");
    assert_eq!(asset, AircraftAsset::from_ron(old).expect("read the old text"));
    assert_eq!(asset.config.shell, ShellConfig::default());
    // A v1 reader would drop the block without a word, so a v1 file that has it is refused.
    let early = "(format_version: 1, name: \"x\", config: (shell: (source: Both)))";
    assert_eq!(
        AircraftAsset::from_ron(early).map_err(|e| e.code()),
        Err("aircraft_parse")
    );
}

#[test]
fn bad_load_source_is_refused() {
    let read = |shell: &str| {
        let text = format!("(format_version: 2, name: \"x\", config: (shell: ({shell})))");
        AircraftAsset::from_ron(&text).map_err(|e| e.to_string())
    };
    for (shell, says) in [
        ("source: Water", "Water"),
        (
            "boxes: [(half_extents: (0.0, 1.0, 1.0))]",
            "shell.boxes[0].half_extents",
        ),
        (
            "boxes: [(rotation: (0.0, 0.0, 0.0, 0.0))]",
            "shell.boxes[0].rotation",
        ),
        (
            "boxes: [(hinge: Some((controls: [])))]",
            "shell.boxes[0].hinge.controls",
        ),
        (
            "boxes: [(hinge: Some((axis: (0.0, 0.0, 0.0))))]",
            "shell.boxes[0].hinge.axis",
        ),
        (
            "boxes: [(hinge: Some((controls: [(max_deflection_deg: 80.0)])))]",
            "max_deflection_deg",
        ),
        ("parasite_drag_area: Some(-1.0)", "shell.parasite_drag_area"),
        ("reference_area: Some(0.0)", "shell.reference_area"),
    ] {
        let error = read(shell).expect_err(shell);
        assert!(error.contains(says), "{shell}: {error}");
    }
    // Panels are only optional when the shape carries every load.
    let mut config = box_glider();
    for source in [LoadSource::Panels, LoadSource::Both] {
        config.shell.source = source;
        assert_eq!(
            config.validate().map_err(|e| e.code()),
            Err("aircraft_no_surfaces")
        );
    }
    config.shell.source = LoadSource::Shell;
    config.validate().expect("no panels needed");
}

// ---------------------------------------------------------------------------
// Any dynamic body
// ---------------------------------------------------------------------------

/// A world with the resources the shell bodies' system reads.
fn shell_world(env: AeroEnvironment) -> World {
    let mut world = World::new();
    world.insert_resource(FixedTime::default());
    world.insert_resource(PhysicsWorld::default());
    world.insert_resource(ShellCache::default());
    world.insert_resource(AeroShapes::default());
    world.insert_resource(env);
    world
}

/// A flat plate of 100 kg, 2 m × 0.1 m × 1 m, moving at `velocity`.
fn plate(world: &mut World, velocity: Vec3) -> (Entity, BodyHandle) {
    let mut physics = world.resource_mut::<PhysicsWorld>();
    let body = physics.spawn_body(
        &BodyDescriptor::dynamic()
            .with_translation(Vec3::new(0.0, 100.0, 0.0))
            .with_linear_velocity(velocity),
    );
    physics.spawn_collider(
        &ColliderDescriptor::cuboid(1.0, 0.05, 0.5).with_density(500.0),
        Some(body),
    );
    (world.spawn((body, AeroShellBody::default())).id(), body)
}

fn drive(world: &mut World, gravity: Vec3) {
    world.run_system_once(drive_shell_bodies).expect("drive");
    world.resource_mut::<PhysicsWorld>().step_simulation(gravity, DT);
}

fn state(world: &World, entity: Entity) -> &AeroShellState {
    world
        .get::<AeroShellState>(entity)
        .expect("state comes with the body")
}

#[test]
fn a_plate_falls_to_its_terminal_speed_from_its_collider() {
    let mut world = shell_world(AeroEnvironment::default());
    let (entity, body) = plate(&mut world, Vec3::ZERO);
    for _ in 0..1200 {
        drive(&mut world, GRAVITY);
    }
    let physics = world.resource::<PhysicsWorld>();
    let velocity = physics.body_velocity(body).expect("body").0;
    let weight = 100.0 * 9.81;
    let state = state(&world, entity);
    assert!(
        (state.loads().force.y / weight - 1.0).abs() < 0.05,
        "{:?}",
        state.loads()
    );
    assert!(velocity.y < -10.0 && velocity.y > -60.0, "{velocity}");
    assert_eq!(state.steps(), 1200);
    assert_eq!(world.resource::<ShellCache>().scans(), 1);
}

#[test]
fn a_changed_collider_is_scanned_again_and_an_open_one_is_an_error() {
    let mut world = shell_world(AeroEnvironment::default());
    let (entity, body) = plate(&mut world, Vec3::new(0.0, -20.0, 0.0));
    drive(&mut world, Vec3::ZERO);
    let small = state(&world, entity).loads().force.y;
    let extra = {
        let mut physics = world.resource_mut::<PhysicsWorld>();
        let offset = ColliderDescriptor::cuboid(1.0, 0.05, 0.5).with_translation(Vec3::new(2.0, 0.0, 0.0));
        physics.spawn_collider(&offset, Some(body))
    };
    drive(&mut world, Vec3::ZERO);
    let large = state(&world, entity).loads().force.y;
    assert!(large > 1.5 * small, "{small} then {large}");
    assert_eq!(world.resource::<ShellCache>().scans(), 2);
    let _ = extra;

    world.get_mut::<AeroShellBody>(entity).expect("component").shape = ShellShape::Named("hull".into());
    drive(&mut world, Vec3::ZERO);
    let missing = state(&world, entity);
    assert_eq!(
        missing.last_error().map(|e| e.code()),
        Some("aero_shell_unknown_shape")
    );
    assert_eq!(missing.loads().force, Vec3::ZERO);
    let mut hull = ShellSource::new();
    hull.add_box(Vec3::ZERO, Vec3::new(1.0, 0.05, 0.5), Quat::IDENTITY)
        .expect("box");
    world.resource_mut::<AeroShapes>().insert("hull", hull);
    drive(&mut world, Vec3::ZERO);
    assert_eq!(state(&world, entity).last_error(), None);
    assert!(state(&world, entity).loads().force.y > 0.0);
}

/// The force left on a body after the shell has run, without the world stepping.
fn user_force(world: &mut World, body: BodyHandle) -> Vec3 {
    let mut physics = world.resource_mut::<PhysicsWorld>();
    let before = physics.body_velocity(body).expect("body").0;
    physics.step_simulation(Vec3::ZERO, DT);
    (physics.body_velocity(body).expect("body").0 - before) * 100.0 / DT
}

#[test]
fn shell_loads_and_an_external_force_add_up() {
    // A heavy wind on a body at rest, so the loads barely change from step to step.
    let env = AeroEnvironment {
        wind: Vec3::new(0.0, 10.0, 0.0),
        ..AeroEnvironment::default()
    };
    let mut world = shell_world(env);
    let (entity, body) = plate(&mut world, Vec3::ZERO);
    let push = |world: &mut World, force: Vec3| {
        world.entity_mut(entity).insert(ExternalForce {
            force,
            torque: Vec3::ZERO,
        });
        // The engine's own sync of a changed component.
        world.run_system_cached(sync_velocity_and_forces).expect("sync");
    };
    let check = |world: &mut World, external: Vec3, when: &str| {
        world.run_system_cached(drive_shell_bodies).expect("drive");
        let want = state(world, entity).loads().force + external;
        let got = user_force(world, body);
        assert!(
            (got - want).length() < 0.02 * want.length().max(1.0),
            "{when}: {got} for {want}"
        );
    };
    check(&mut world, Vec3::ZERO, "alone");
    push(&mut world, Vec3::new(200.0, 0.0, 0.0));
    check(&mut world, Vec3::new(200.0, 0.0, 0.0), "a new force");
    check(&mut world, Vec3::new(200.0, 0.0, 0.0), "the same force");
    push(&mut world, Vec3::new(0.0, 0.0, 300.0));
    check(&mut world, Vec3::new(0.0, 0.0, 300.0), "a changed force");
    // The plugin's hook zeroes the body's force for a removed component.
    push(&mut world, Vec3::ZERO);
    world.entity_mut(entity).remove::<ExternalForce>();
    check(&mut world, Vec3::ZERO, "the force removed");
    world.entity_mut(entity).remove::<AeroShellBody>();
    check(&mut world, Vec3::ZERO, "the shell removed");
    assert_eq!(state(&world, entity).loads().force, Vec3::ZERO);
}

#[test]
fn the_scan_of_every_solid_shape_is_closed() {
    use regia_physics::aero::shell_body::collider_source;
    let mut physics = PhysicsWorld::default();
    for (shape, area) in [
        (ColliderDescriptor::cuboid(0.5, 1.0, 1.5), 22.0),
        (ColliderDescriptor::ball(1.0), 12.57),
        (ColliderDescriptor::capsule_y(1.0, 0.5), 9.42),
        (
            ColliderDescriptor::new(ColliderShape::Cylinder {
                half_height: 1.0,
                radius: 0.5,
                axis: ShapeAxis::Y,
            }),
            7.85,
        ),
        (
            ColliderDescriptor::new(ColliderShape::Cone {
                half_height: 1.0,
                radius: 0.5,
                axis: ShapeAxis::Y,
            }),
            4.02,
        ),
    ] {
        let body = physics.spawn_body(&BodyDescriptor::dynamic());
        physics.spawn_collider(&shape, Some(body));
        let shell = AeroShell::scan(&collider_source(&physics, body).expect("source")).expect("scan");
        assert!(
            (shell.area() - area).abs() < 0.08 * area,
            "{} for {area}",
            shell.area()
        );
    }
    let bare = physics.spawn_body(&BodyDescriptor::dynamic());
    assert_eq!(
        collider_source(&physics, bare).map(|_| ()).map_err(|e| e.code()),
        Err("aero_shell_empty")
    );
}
