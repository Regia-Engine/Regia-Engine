// SPDX-License-Identifier: MPL-2.0
//! [`update_foliage_dynamics`] through an app (ADR-11912, ADR-13915):
//! the T1 ring-down a demotion hands to T0, live `t0_modes` and tier mode counts, the clock's
//! tick length, and a promotion on a frame that integrates several ticks. No GPU.

use regia_app::{App, PostUpdate};
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;
use regia_scene::propagate::propagate_transforms;

use super::super::config::default_tier;
use super::super::runtime_tests::chain_model;
use super::super::{
    ClusterGroupBounds, NO_PARENT, PlantBone, PlantCylinder, PlantMode, PlantRuntimeParams, VertexBinding,
    perpendicular_axes,
};
// The system module's own imports (`Arc`, the run time and T0 items, the tier types, `Camera`,
// `SkinJoints`, `JointMatrix`, the wind resources) come in with it.
use super::*;

const HZ: f32 = 60.0;

/// An app with a camera at the origin and the chain plant at `(0, −1, −4)` under tier `tier`,
/// the scene wind `wind` (m/s on X, Z) and an optional wind field.
fn plant_app(tier: &str, wind: [f32; 2], field: Option<WindField>) -> (App, Entity, Arc<PlantDynamics>) {
    let mut app = App::new();
    app.insert_resource(SceneWind {
        velocity_m_per_s: wind,
        mean_m_per_s: wind,
        ..SceneWind::CALM
    });
    if let Some(field) = field {
        app.insert_resource(field);
    }
    let mut state = FoliageDynamicsState::default();
    state.config.tier = Some(tier.to_owned());
    app.insert_resource(state);
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(FoliageDynamicsPlugin);
    app.world_mut().spawn((Transform::default(), Camera::default()));
    let model = Arc::new(chain_model());
    let plant = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -1.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    (app, plant, model)
}

fn palette(app: &App, plant: Entity) -> Vec<JointMatrix> {
    app.world()
        .get::<SkinJoints>(plant)
        .map(|s| s.palette.clone())
        .unwrap_or_default()
}

fn max_diff(a: &[JointMatrix], b: &[JointMatrix]) -> f32 {
    assert_eq!(a.len(), b.len(), "palette lengths");
    a.iter()
        .zip(b)
        .flat_map(|(x, y)| {
            x.m.iter()
                .flatten()
                .zip(y.m.iter().flatten())
                .map(|(p, q)| (p - q).abs())
        })
        .fold(0.0, f32::max)
}

/// The palette of modal coordinates `q` without sample forces (what T0 draws).
fn palette_of(sp: &SpeciesTable, q: &[f32]) -> Vec<JointMatrix> {
    let xf = bone_transforms(sp, q, &[], &RootFrame::IDENTITY);
    interpolated_palette(sp, &xf, &xf, 1.0)
}

fn set_tick(app: &mut App, tick: u64, fraction: f32) {
    let mut clock = app.world_mut().resource_mut::<FoliageClock>();
    clock.auto_advance = false;
    clock.tick = tick;
    clock.fraction = fraction;
}

fn set_t1_distance(app: &mut App, m: f32) {
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .t1_distance_m = m;
}

fn nudge(app: &mut App, plant: Entity, dx: f32) {
    if let Some(mut t) = app.world_mut().get_mut::<Transform>(plant) {
        t.translation.x += dx;
    }
}

/// A plant demoted while it rings under wind keeps its last T1 state; T0 takes
/// the departure from its own value as a hand-off that decays, and the hand-off follows the
/// plant when it moves.
#[test]
fn demotion_hands_the_ring_down_to_t0_under_wind() {
    // `ios`: T1 keeps four modes, as T0 does, so the two tiers draw the same modes.
    let (mut app, plant, model) = plant_app("ios", [0.0, 0.0], None);
    for _ in 0..5 {
        app.update();
    }
    // The wind rises: the plant rings up towards its deflection.
    app.insert_resource(SceneWind::manual([20.0, 0.0]));
    for _ in 0..12 {
        app.update();
    }
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    assert!(rt.is_t1(plant), "the near plant is T1");
    let q_last = rt.plant_q(plant);
    assert_eq!(q_last.len(), 4, "ios integrates four modes");
    let tick_last = app.world().resource::<FoliageClock>().tick;
    let sp = SpeciesTable::new(&model, 1.0 / HZ, 4);
    // The test has teeth: the ringing state is far from T0's static deflection.
    let gt = *app
        .world()
        .get::<GlobalTransform>(plant)
        .expect("plant transform");
    let scene = *app.world().resource::<SceneWind>();
    let stats = t0_statistics(&sp, &plant_input(&sp, &gt, None, Some(&scene), tick_last));
    let mean = t0_modes(&sp, &stats);
    let departure = (f64::from(q_last[0]) - mean[0].mean_q).abs();
    assert!(
        departure > 1e-3,
        "mode 0 still rings: q {} mean {}",
        q_last[0],
        mean[0].mean_q
    );
    // Demote on the next tick, and move the plant half a metre.
    set_t1_distance(&mut app, 0.0);
    set_tick(&mut app, tick_last + 1, 0.0);
    nudge(&mut app, plant, 0.5);
    app.update();
    assert!(
        !app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant),
        "demoted"
    );
    let at_switch = palette(&app, plant);
    let reference = palette_of(&sp, &q_last);
    let jump = max_diff(&at_switch, &reference);
    assert!(
        jump < 1e-5,
        "the demotion frame starts from the last T1 state: palette moved {jump}"
    );
    // The hand-off keeps decaying from there, and still applies after the plant moves again.
    set_tick(&mut app, tick_last + 1, 1.0);
    app.update();
    let end_of_tick = palette(&app, plant);
    set_tick(&mut app, tick_last + 2, 0.0);
    nudge(&mut app, plant, 0.5);
    app.update();
    let next_frame = palette(&app, plant);
    let gap = max_diff(&end_of_tick, &next_frame);
    assert!(
        gap < 1e-5,
        "the same tick draws the same pose after a move: {gap}"
    );
    let rest_of_t0 = palette_of(&sp, &mean.iter().map(|m| m.mean_q as f32).collect::<Vec<_>>());
    assert!(
        max_diff(&next_frame, &rest_of_t0) > 1e-4,
        "the hand-off still rings one tick after the switch"
    );
}

/// `t0_modes: 0` draws a T0 plant with no modal displacement, whatever the wind: only the static
/// residual `R·F` of the mean-wind loads bends it (T0 and T1 agree on the mean pose).
#[test]
fn t0_modes_zero_draws_t0_plants_at_rest() {
    let (mut app, plant, model) = plant_app("desktop_high", [20.0, 0.0], None);
    set_t1_distance(&mut app, 0.0);
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .t0_modes = 0;
    for _ in 0..3 {
        app.update();
    }
    assert!(!app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant));
    let sp = SpeciesTable::new(&model, 1.0 / HZ, 4);
    let gt = *app
        .world()
        .get::<GlobalTransform>(plant)
        .expect("plant transform");
    let scene = *app.world().resource::<SceneWind>();
    let tick = app.world().resource::<FoliageClock>().tick;
    let stats = t0_statistics(&sp, &plant_input(&sp, &gt, None, Some(&scene), tick));
    let forces = t0_mean_forces(&sp, &stats);
    let xf = bone_transforms(&sp, &[], &forces[..sp.samples], &RootFrame::IDENTITY);
    let residual_only = interpolated_palette(&sp, &xf, &xf, 1.0);
    // The test has teeth: the wind's static residual alone moves the plant off its rest pose.
    assert!(
        max_diff(&residual_only, &palette_of(&sp, &[])) > 1e-4,
        "the mean wind bends the fixture through the residual"
    );
    let d = max_diff(&palette(&app, plant), &residual_only);
    assert!(d < 1e-6, "t0_modes 0 adds no modal displacement: {d}");
}

/// A tier switch after registration changes the T1 mode count.
#[test]
fn tier_switch_changes_the_t1_mode_count() {
    let (mut app, plant, _) = plant_app("desktop_high", [10.0, 0.0], None);
    for _ in 0..3 {
        app.update();
    }
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    assert!(rt.is_t1(plant));
    assert_eq!(rt.plant_q(plant).len(), 8, "desktop_high keeps all eight modes");
    app.world_mut().resource_mut::<FoliageDynamicsState>().config.tier = Some("ios".into());
    app.update();
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    assert!(rt.is_t1(plant));
    assert_eq!(rt.plant_q(plant).len(), 4, "ios integrates four modes");
}

/// A clock rate change after registration changes the step length.
#[test]
fn clock_rate_change_rebuilds_the_step() {
    // A registered at 60 Hz then switched to 30 Hz; B at 30 Hz from the start. Calm air keeps both
    // at rest until the wind rises, so from there they must integrate alike.
    // A host that writes the clock owns it (the fixed-step sync yields), so the rate change comes
    // with `auto_advance`: the tick still advances one per frame.
    let set_hz = |app: &mut App, hz: f32| {
        let mut clock = app.world_mut().resource_mut::<FoliageClock>();
        clock.hz = hz;
        clock.auto_advance = true;
    };
    let (mut a, pa, _) = plant_app("desktop_high", [0.0, 0.0], None);
    let (mut b, pb, _) = plant_app("desktop_high", [0.0, 0.0], None);
    set_hz(&mut b, 30.0);
    for _ in 0..3 {
        a.update();
        b.update();
    }
    set_hz(&mut a, 30.0);
    for app in [&mut a, &mut b] {
        app.insert_resource(SceneWind::manual([20.0, 0.0]));
        for _ in 0..10 {
            app.update();
        }
    }
    let qa = a.world().resource::<FoliageDynamicsRuntime>().plant_q(pa);
    let qb = b.world().resource::<FoliageDynamicsRuntime>().plant_q(pb);
    assert!(
        qb.iter().any(|v| v.abs() > 1e-3),
        "the wind drives the modes: {qb:?}"
    );
    assert_eq!(qa.len(), qb.len());
    for (k, (x, y)) in qa.iter().zip(&qb).enumerate() {
        assert!(
            (x - y).abs() < 1e-6,
            "mode {k}: {x} at the switched rate, {y} at 30 Hz"
        );
    }
}

/// With no compute, T0 still evaluates `t0_modes` modes (not the one mode a
/// zero T1 budget leaves).
#[test]
fn no_compute_t0_follows_t0_modes() {
    let (mut n, pn, _) = plant_app("no_compute", [20.0, 0.0], None);
    let (mut i, pi, _) = plant_app("ios", [20.0, 0.0], None);
    set_t1_distance(&mut i, 0.0);
    for _ in 0..3 {
        n.update();
        i.update();
    }
    assert!(!n.world().resource::<FoliageDynamicsRuntime>().is_t1(pn));
    assert!(!i.world().resource::<FoliageDynamicsRuntime>().is_t1(pi));
    let d = max_diff(&palette(&n, pn), &palette(&i, pi));
    assert!(d < 1e-6, "no_compute draws the same four T0 modes as ios T0: {d}");
}

/// A promotion on a frame that integrates four ticks lands on the frame's tick,
/// exactly where four one-tick frames land.
#[test]
fn promotion_on_a_four_tick_frame_lands_on_the_clock() {
    let field = || Some(WindField::with_mean([12.0, 0.0]));
    let (mut a, pa, _) = plant_app("desktop_high", [0.0, 0.0], field());
    let (mut b, pb, _) = plant_app("desktop_high", [0.0, 0.0], field());
    let t = 5u64;
    for app in [&mut a, &mut b] {
        set_t1_distance(app, 0.0);
        for tick in 1..=t {
            set_tick(app, tick, 1.0);
            app.update();
        }
        set_t1_distance(app, 120.0);
    }
    // A: one frame spanning four ticks. B: four one-tick frames.
    set_tick(&mut a, t + 4, 1.0);
    a.update();
    for tick in t + 1..=t + 4 {
        set_tick(&mut b, tick, 1.0);
        b.update();
    }
    let ra = a.world().resource::<FoliageDynamicsRuntime>();
    let rb = b.world().resource::<FoliageDynamicsRuntime>();
    assert!(ra.is_t1(pa) && rb.is_t1(pb), "both promoted");
    let (qa, qb) = (ra.plant_q(pa), rb.plant_q(pb));
    assert!(
        qb.iter().any(|v| v.abs() > 1e-4),
        "the field drives the modes: {qb:?}"
    );
    for (k, (x, y)) in qa.iter().zip(&qb).enumerate() {
        assert!(
            (x - y).abs() <= 1e-6 * y.abs().max(1.0),
            "mode {k}: {x} after one four-tick frame, {y} after four frames"
        );
    }
}

/// Applies a joint matrix to an object-space point.
fn apply_joint(jm: &JointMatrix, p: Vec3) -> Vec3 {
    Vec3::new(
        jm.m[0][0] * p.x + jm.m[0][1] * p.y + jm.m[0][2] * p.z + jm.m[0][3],
        jm.m[1][0] * p.x + jm.m[1][1] * p.y + jm.m[1][2] * p.z + jm.m[1][3],
        jm.m[2][0] * p.x + jm.m[2][1] * p.y + jm.m[2][2] * p.z + jm.m[2][3],
    )
}

/// A vertical chain of `nb` bones (0.5 m each) with eight synthetic modes and `min(nb, 4)`
/// wind samples.
fn chain_model_with_bones(nb: usize) -> PlantDynamics {
    let nk = 8usize;
    let ns = nb.min(MAX_WIND_SAMPLES);
    let (a0, _) = perpendicular_axes([0.0, 1.0, 0.0]);
    let bones = (0..nb)
        .map(|b| {
            let y0 = 0.5 * b as f32;
            PlantBone {
                parent: if b == 0 { NO_PARENT } else { (b - 1) as u16 },
                pivot: [0.0, y0, 0.0],
                tip: [0.0, y0 + 0.5, 0.0],
                axis0: a0.map(|c| c as f32),
                radius_m: 0.03,
                capsule_radius_m: 0.08,
                mass_kg: (1.5 - 0.15 * b as f32).max(0.2),
                stiffness: 400.0,
                drag_area_m2: 0.1 + 0.05 * b as f32,
                center_of_pressure: [0.0, y0 + 0.25, 0.0],
                section_modulus_m3: 2e-5,
                sample: ((b * ns) / nb) as u8,
                depth: b as u8,
            }
        })
        .collect();
    let modes = (0..nk)
        .map(|k| PlantMode {
            omega: std::f32::consts::TAU * (0.8 + 1.3 * k as f32),
            zeta: 0.05 + 0.01 * k as f32,
            participation: [0.3 / (k + 1) as f32, 0.0, 0.2 / (k + 1) as f32],
        })
        .collect();
    let mut angle_shapes = Vec::new();
    let mut displacement_shapes = Vec::new();
    for k in 0..nk {
        for b in 0..nb {
            let x = ((k + 1) * (b + 1)) as f32 * 0.4;
            let phi = [0.3 * x.sin() / (k + 1) as f32, 0.1 * x.cos() / (k + 1) as f32];
            angle_shapes.push(phi);
            let h = 0.5 * (b + 1) as f32;
            displacement_shapes.push([h * phi[0], 0.0, h * phi[1]]);
        }
    }
    let wind_projections = (0..nk)
        .flat_map(|k| (0..ns).map(move |s| (k, s)))
        .map(|(k, s)| displacement_shapes[k * nb + (s * nb) / ns])
        .collect();
    let height = 0.5 * nb as f32;
    PlantDynamics {
        preset: "shrub".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.8,
            reconfiguration_exponent: -0.6,
            leaf_width_m: 0.04,
            alpha_max_rad: 1.2,
            modulus_of_rupture_pa: 4.0e7,
            breakable: false,
        },
        bones,
        total_mass_kg: 1.0 * nb as f32,
        cylinder: PlantCylinder {
            base: [0.0; 3],
            radius: 0.5,
            height,
        },
        sample_points: (0..ns)
            .map(|s| [0.0, (s as f32 + 0.5) * (height / ns as f32), 0.0])
            .collect(),
        modes,
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[1e-4, 0.0, 0.0], [0.0, 0.0, 1e-4]]; nb * ns],
        cluster_groups: ClusterGroupBounds::default(),
        binding: (0..nb)
            .map(|b| VertexBinding {
                bone: b as u16,
                parent_weight: if b == 0 { 0 } else { 96 },
            })
            .collect(),
    }
}

/// Uniformly scaled, rotated-and-scaled, and mirrored plants see the same object-space wind
/// speed under a uniform world wind, and a mirrored plant's world-space tip sways with the wind.
#[test]
fn scaled_plants_see_same_object_wind_and_sway_with_wind() {
    let (mut app, unit, model) = plant_app("desktop_high", [20.0, 0.0], None);
    let scaled = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(1.0, -1.0, -4.0),
                rotation: Quat::IDENTITY,
                scale: Vec3::splat(2.0),
            },
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    let mirrored = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(-1.0, -1.0, -4.0),
                rotation: Quat::IDENTITY,
                scale: Vec3::new(-2.0, 2.0, 2.0),
            },
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    let rot = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
    let rot_unit = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(2.0, -1.0, -4.0),
                rotation: rot,
                scale: Vec3::ONE,
            },
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    let rot_scaled = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(3.0, -1.0, -4.0),
                rotation: rot,
                scale: Vec3::splat(2.0),
            },
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();

    for _ in 0..15 {
        app.update();
    }

    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    for (name, e) in [
        ("unit", unit),
        ("scaled", scaled),
        ("mirrored", mirrored),
        ("rot_unit", rot_unit),
        ("rot_scaled", rot_scaled),
    ] {
        assert!(rt.is_t1(e), "{name} should be T1");
    }

    let q_unit = rt.plant_q(unit);
    let q_scaled = rt.plant_q(scaled);
    assert!(
        q_unit.iter().any(|v| v.abs() > 1e-3),
        "wind drives unit plant: {q_unit:?}"
    );
    for (k, (a, b)) in q_unit.iter().zip(&q_scaled).enumerate() {
        assert!((a - b).abs() < 1e-5, "mode {k}: scale 1 got {a}, scale 2 got {b}");
    }

    let q_rot_unit = rt.plant_q(rot_unit);
    let q_rot_scaled = rt.plant_q(rot_scaled);
    for (k, (a, b)) in q_rot_unit.iter().zip(&q_rot_scaled).enumerate() {
        assert!(
            (a - b).abs() < 1e-5,
            "rotated mode {k}: scale 1 got {a}, scale 2 got {b}"
        );
    }

    // Check world-space tip deflection: scale 2 and mirrored (-2, 2, 2) must both sway in +X
    // (with the +X wind) at twice the scale-1 world displacement.
    let tip = Vec3::new(0.0, 2.0, 0.0);
    let world_tip_disp = |e: Entity| {
        let gt = *app.world().get::<GlobalTransform>(e).expect("global transform");
        let pal = palette(&app, e);
        let posed_obj = apply_joint(&pal[pal.len() - 1], tip);
        gt.0.transform_point3(posed_obj) - gt.0.transform_point3(tip)
    };
    let d_unit = world_tip_disp(unit);
    let d_scaled = world_tip_disp(scaled);
    let d_mirrored = world_tip_disp(mirrored);
    assert!(d_unit.x > 1e-3, "unit plant tip sways with +X wind: {d_unit:?}");
    assert!(
        (d_scaled.x - 2.0 * d_unit.x).abs() < 1e-4,
        "scale 2 tip world displacement matches 2x scale 1: {d_scaled:?} vs {d_unit:?}"
    );
    assert!(
        d_mirrored.x > 1e-3 && (d_mirrored.x - 2.0 * d_unit.x).abs() < 1e-4,
        "mirrored (-2, 2, 2) plant sways with +X wind at full magnitude: {d_mirrored:?} vs {d_unit:?}"
    );
}

/// A scaled plant has a larger projected screen radius and outranks a slightly closer unscaled
/// copy when T1 slots are contested.
#[test]
fn scaled_plant_outranks_smaller_closer_plant_by_screen_size() {
    let mut app = App::new();
    let mut single_slot = default_tier("desktop_high").expect("desktop_high tier");
    single_slot.t1_plants = 1;
    let mut state = FoliageDynamicsState::default();
    state.config.tier = Some("desktop_high".to_owned());
    state.config.tiers = vec![single_slot];
    app.insert_resource(state);
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(FoliageDynamicsPlugin);
    app.world_mut().spawn((Transform::default(), Camera::default()));

    let model = Arc::new(chain_model());
    // Unscaled at 10 m has screen_size 2/10 = 0.20; scale-2 at 12 m has 4/12 = 0.333 (but only
    // 2/12 = 0.167 if screen radius ignores entity scale).
    let small = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, -10.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    let large = app
        .world_mut()
        .spawn((
            Transform {
                translation: Vec3::new(0.0, 0.0, -12.0),
                rotation: Quat::IDENTITY,
                scale: Vec3::splat(2.0),
            },
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();

    app.update();

    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    assert!(
        rt.is_t1(large) && !rt.is_t1(small),
        "scale-2 plant at 12 m must outrank scale-1 plant at 10 m (large={}, small={})",
        rt.is_t1(large),
        rt.is_t1(small)
    );
}

/// Replacing `FoliagePlantModel` on a live entity retargets its run, rebuilds its bank for the new
/// skeleton's bone count and rest pose, and clears any stale T0 hand-off.
#[test]
fn model_swap_retargets_live_entity_bone_count_and_clears_handoff() {
    let (mut app, plant, _model4) = plant_app("ios", [20.0, 0.0], None);
    for _ in 0..10 {
        app.update();
    }
    assert!(app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant));
    assert_eq!(palette(&app, plant).len(), 4, "initial 4-bone palette");

    // Swap to a 6-bone model while the entity is live in T1.
    let model6 = Arc::new(chain_model_with_bones(6));
    app.world_mut()
        .entity_mut(plant)
        .insert(FoliagePlantModel(Arc::clone(&model6)));
    app.update();

    assert!(
        app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant),
        "still T1 after swap"
    );
    let pal6 = palette(&app, plant);
    assert_eq!(pal6.len(), 6, "palette length updates to 6 bones after swap");
    assert!(
        pal6.iter()
            .flat_map(|jm| jm.m.iter().flatten())
            .all(|v| v.is_finite()),
        "6-bone palette is finite"
    );

    // Run several T1 ticks with the 6-bone model under wind so it rings, then demote to T0
    // (creating a hand-off on the 6-bone model).
    for _ in 0..8 {
        app.update();
    }
    let tick_before_demote = app.world().resource::<FoliageClock>().tick;
    set_t1_distance(&mut app, 0.0);
    set_tick(&mut app, tick_before_demote + 1, 1.0);
    app.update();
    assert!(
        !app.world().resource::<FoliageDynamicsRuntime>().is_t1(plant),
        "demoted to T0"
    );

    // Swap to a 2-bone model while in T0 with a live hand-off from the 6-bone model, and compare
    // against a fresh T0 entity using the same 2-bone model at the same tick.
    let model2 = Arc::new(chain_model_with_bones(2));
    let fresh = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -1.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model2)),
        ))
        .id();
    app.world_mut()
        .entity_mut(plant)
        .insert(FoliagePlantModel(Arc::clone(&model2)));
    set_tick(&mut app, tick_before_demote + 2, 1.0);
    app.update();

    let pal2 = palette(&app, plant);
    let pal2_fresh = palette(&app, fresh);
    assert_eq!(pal2.len(), 2, "palette length updates to 2 bones after T0 swap");
    let diff = max_diff(&pal2, &pal2_fresh);
    assert!(
        diff < 1e-6,
        "stale hand-off from old model was cleared on swap: palette diff {diff}"
    );
}
