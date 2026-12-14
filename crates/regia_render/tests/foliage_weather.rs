// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Shelter" on the GPU (lavapipe, ADR-11116): the camera wind volume, filled with
//! the shelter table and canopy map in its maps buffer, equals the CPU mirror at every grid point,
//! and the lee of a 10 m wall meets its bars in the volume itself.

use regia_render::RenderDevice;
use regia_render::foliage_dynamics::{WindFieldGpu, WindLevel, WindVolumeConfig};
use regia_scene::wind_field::{
    CANOPY_CELL_DEFAULT_M, CanopyMap, GEOMETRY_CELL_DEFAULT_M, HeightGrid, ShelterInputs, ShelterSettings,
    WindField,
};

fn device() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skipping: no GPU adapter (lavapipe) available: {err}");
            None
        }
    }
}

/// Flat ground, a 10 m wall 2 m thick across the field at x = 100, a strip of forest from x = 400
/// (canopy 18 m), and a 10 m/s wind along +X with turbulence.
fn wall_field() -> WindField {
    let terrain = HeightGrid::filled([0.0, -96.0], 8.0, 80, 24, 0.0);
    let mut geometry = HeightGrid::filled([0.0, -96.0], GEOMETRY_CELL_DEFAULT_M, 320, 96, 0.0);
    geometry.raise_box([99.0, -96.0], [101.0, 96.0], 10.0);
    let mut canopy = CanopyMap::open([0.0, -96.0], CANOPY_CELL_DEFAULT_M, 160, 48);
    let mut x = 402.0;
    while x < 640.0 {
        let mut z = -94.0;
        while z < 96.0 {
            canopy.add_plant(x, z, 3.0, 18.0);
            z += 6.0;
        }
        x += 6.0;
    }
    let shelter = ShelterInputs {
        terrain,
        geometry: Some(geometry),
        canopy: Some(canopy),
        settings: ShelterSettings::default(),
        generation: 1,
    }
    .build();
    let mut field = WindField::with_mean([10.0, 0.0]);
    field.seed = 0x5be1_7e12;
    field.gustiness = 0.3;
    field.set_shelter(shelter);
    field
}

fn speed(c: [f32; 4]) -> f32 {
    (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt()
}

/// Spec 141 § 14 Shelter (`wall_shelters_the_lee`, the GPU half): the volume equals the mirror
/// within 1e-4 relative at every grid point, and in the volume the lee of the wall is at most
/// 0.5 of the free stream at 3 `H` and at least 0.8 by 15 `H` (mean speed, turbulence off).
#[test]
fn wall_shelters_the_lee() {
    let Some(device) = device() else {
        return;
    };
    let near = WindVolumeConfig {
        dims: [96, 4, 8],
        cell_m: 4.0,
        refresh_ticks: 1,
    };
    let coarse = WindVolumeConfig {
        dims: [48, 4, 8],
        cell_m: 16.0,
        refresh_ticks: 1,
    };
    let mut gpu = WindFieldGpu::new(&device, near, coarse).expect("wind volume");
    for (case, (label, field)) in [
        ("turbulent", wall_field()),
        (
            "mean only",
            WindField {
                turbulence_override: Some(0.0),
                ..wall_field()
            },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        // Each case refills on its own tick (the volume refreshes once per tick).
        let tick = 300 + case as u64;
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("test") });
        let camera = [200.0, 8.0, 0.0];
        let report = gpu.update(&device, &mut encoder, &field, camera, tick);
        device.queue.submit([encoder.finish()]);
        assert!(report.near && report.coarse);
        for level in [WindLevel::Near, WindLevel::Coarse] {
            let config = gpu.config(level);
            let [(_, slice), _] = gpu.slices(level);
            let slice = slice.expect("filled");
            let cells = gpu.read_current(&device, level).expect("readback");
            let frame = field.frame(slice.tick);
            let mut worst = 0.0f64;
            for z in 0..config.dims[2] {
                for y in 0..config.dims[1] {
                    for x in 0..config.dims[0] {
                        let p = config.point(slice.origin, [x, y, z]);
                        let world = [
                            slice.origin[0] + x as i32,
                            slice.origin[1] + y as i32,
                            slice.origin[2] + z as i32,
                        ];
                        let g = cells[config.slot(world)];
                        let c = frame.sample(p);
                        let want = [c.velocity[0], c.velocity[1], c.velocity[2], c.turbulence];
                        let scale = f64::from(speed(want).max(1.0));
                        for k in 0..4 {
                            let err = f64::from((g[k] - want[k]).abs()) / scale;
                            worst = worst.max(err);
                            assert!(
                                err <= 1.0e-4,
                                "{label} {level:?} at {p:?}: gpu {g:?}, mirror {want:?} ({err:.2e})"
                            );
                        }
                    }
                }
            }
            println!("{label} {level:?}: worst relative error {worst:.2e}");
        }
        if label == "mean only" {
            let config = gpu.config(WindLevel::Near);
            let [(_, slice), _] = gpu.slices(WindLevel::Near);
            let slice = slice.expect("filled");
            let cells = gpu.read_current(&device, WindLevel::Near).expect("readback");
            // Grid points at y = 4 m (local 1 when the origin cell's y is 0).
            let at = |x_m: f32| {
                let wx = (x_m / config.cell_m).round() as i32;
                let wy = (4.0 / config.cell_m).round() as i32;
                assert!(wx >= slice.origin[0] && wx < slice.origin[0] + config.dims[0] as i32);
                assert!(wy >= slice.origin[1] && wy < slice.origin[1] + config.dims[1] as i32);
                speed(cells[config.slot([wx, wy, 0])])
            };
            let free = at(40.0);
            let lee3 = at(132.0) / free;
            let lee15 = at(252.0) / free;
            let lee20 = at(300.0) / free;
            println!("GPU volume: free {free:.2} m/s; 3.2 H {lee3:.3}; 15.2 H {lee15:.3}; 20 H {lee20:.3}");
            assert!(lee3 <= 0.5, "3 H: {lee3}");
            assert!(lee15 >= 0.8 && lee20 >= 0.8, "15 H: {lee15}, 20 H: {lee20}");
        }
    }
}

mod ecs {
    use std::sync::Arc;

    use regia_app::prelude::*;
    use regia_render::foliage_dynamics::system::{FoliageDynamicsRuntime, FoliageWeatherEvent};
    use regia_render::foliage_dynamics::weather::PlantWeather;
    use regia_render::foliage_dynamics::{
        FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel, PlantDynamics,
    };
    use regia_render::{Camera, SkinJoints};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;
    use regia_scene::weather::SurfaceWeather;

    /// The blessed `.plantdyn.bin` v1 corpus plant (two bones), with leaves on its top bone (its
    /// mass raised) so rain has something to wet.
    fn leafy_corpus_plant() -> PlantDynamics {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin");
        let bytes = std::fs::read(&path).expect("the plantdyn-bin corpus fixture");
        let mut model = PlantDynamics::from_bytes(&bytes).expect("a cooked plant");
        let last = model.bones.len() - 1;
        model.bones[last].mass_kg += 2.0;
        model
    }

    fn app(model: PlantDynamics) -> (App, Entity) {
        let mut app = App::new();
        app.add_systems(PostUpdate, propagate_transforms);
        app.add_plugins(FoliageDynamicsPlugin);
        regia_app::enable_fixed_step(&mut app, 60.0);
        app.world_mut().spawn((Transform::default(), Camera::default()));
        let plant = app
            .world_mut()
            .spawn((
                Transform::from_translation(regia_core::math::Vec3::new(0.0, -1.0, -4.0)),
                FoliageDynamics::default(),
                FoliagePlantModel(Arc::new(model)),
            ))
            .id();
        (app, plant)
    }

    /// Spec 141 § 10.1 in the app: a wet `SurfaceWeather` re-tunes the plant's table (its
    /// frequencies fall) and drying restores the dry table exactly.
    #[test]
    fn surface_wetness_retunes_the_plant() {
        let (mut app, plant) = app(leafy_corpus_plant());
        for _ in 0..3 {
            app.update();
        }
        let rt = app.world().resource::<FoliageDynamicsRuntime>();
        assert!(rt.is_t1(plant), "a near plant is T1");
        let dry = rt.plant_omega(plant);
        assert!(!dry.is_empty());
        app.insert_resource(SurfaceWeather {
            wetness: 1.0,
            ..SurfaceWeather::DRY
        });
        app.update();
        let rt = app.world().resource::<FoliageDynamicsRuntime>();
        assert_eq!(
            rt.weather(),
            PlantWeather {
                wetness: 1.0,
                snow_depth_m: 0.0
            }
        );
        let wet = rt.plant_omega(plant);
        println!("dry {dry:?} rad/s, wet {wet:?} rad/s");
        assert!(
            wet.iter().zip(&dry).all(|(w, d)| w <= d),
            "rain never raises a mode"
        );
        assert!(
            wet.iter().zip(&dry).any(|(w, d)| w < d),
            "the wet leaves lower a mode"
        );
        app.insert_resource(SurfaceWeather::DRY);
        app.update();
        assert_eq!(
            app.world()
                .resource::<FoliageDynamicsRuntime>()
                .plant_omega(plant),
            dry
        );
    }

    /// Spec 141 § 10.3 / § 12 (`foliage.break`): breaking a bone hides its subtree in the drawn
    /// palette (bone scale 0 at the break) and queues the debris event with the cooked mass.
    #[test]
    fn agent_break_hides_the_subtree() {
        let model = leafy_corpus_plant();
        let bone = model.bones.len() - 1;
        let cooked = model.bones[bone].mass_kg;
        let (mut app, plant) = app(model);
        for _ in 0..3 {
            app.update();
        }
        let before = app.world().get::<SkinJoints>(plant).expect("palette").palette[bone];
        assert!(before.m[0][0].abs() > 0.5, "an unbroken bone draws its rotation");
        let debris = app
            .world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .break_bone(plant, bone as u16, 3, ([0.0, -1.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
            .expect("break");
        assert_eq!(usize::from(debris.bone), bone);
        assert!((debris.mass_kg - cooked).abs() < 1e-4);
        let again = app
            .world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .break_bone(plant, bone as u16, 4, ([0.0; 3], [0.0, 0.0, 0.0, 1.0]));
        assert_eq!(again.err(), Some("foliage_unknown_bone"));
        app.update();
        let after = app.world().get::<SkinJoints>(plant).expect("palette").palette[bone];
        for row in after.m {
            assert_eq!(
                &row[..3],
                &[0.0, 0.0, 0.0],
                "the hidden bone's linear part is zero"
            );
        }
        let mut rt = app.world_mut().resource_mut::<FoliageDynamicsRuntime>();
        assert_eq!(rt.hidden_bones(plant), vec![bone as u16]);
        assert_eq!(rt.break_count(), 1);
        let events = rt.take_weather_events();
        assert!(matches!(
            events.as_slice(),
            [FoliageWeatherEvent::Break { entity, debris, .. }] if *entity == plant && usize::from(debris.bone) == bone
        ));
        assert!(rt.take_weather_events().is_empty());
    }
}
