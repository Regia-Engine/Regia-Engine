// SPDX-License-Identifier: MPL-2.0
//! Regression tests for the app-facing foliage runtime.

use super::*;
use crate::foliage_dynamics::runtime_tests::chain_model;

fn plant_app(t0_only: bool) -> (regia_app::App, Entity) {
    let mut app = regia_app::App::new();
    app.add_plugins(FoliageDynamicsPlugin);
    app.insert_resource(FoliageClock {
        auto_advance: false,
        tick: 1,
        ..FoliageClock::default()
    });
    app.insert_resource(SceneWind::manual([12.0, 3.0]));
    let entity = app
        .world_mut()
        .spawn((
            FoliageDynamics {
                plant: "plants/review.plantdyn.bin".into(),
                t0_only,
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(chain_model())),
            GlobalTransform::default(),
        ))
        .id();
    (app, entity)
}

fn palette(app: &regia_app::App, entity: Entity) -> Vec<JointMatrix> {
    app.world()
        .get::<SkinJoints>(entity)
        .expect("plant palette")
        .palette
        .clone()
}

fn palette_gap(a: &[JointMatrix], b: &[JointMatrix]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .flat_map(|(a, b)| a.m.iter().flatten().zip(b.m.iter().flatten()))
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f32::max)
}

#[test]
fn review_live_mode_budget_applies_to_existing_plants() {
    let (mut app, entity) = plant_app(false);
    app.update();
    assert_eq!(
        app.world()
            .resource::<FoliageDynamicsRuntime>()
            .plant_q(entity)
            .len(),
        8
    );
    let mut state = app.world_mut().resource_mut::<FoliageDynamicsState>();
    let mut budget = state.budget();
    budget.t1_modes = 2;
    state.config.tiers.push(budget);
    app.world_mut().resource_mut::<FoliageClock>().tick += 1;
    app.update();
    assert_eq!(
        app.world().resource::<FoliageDynamicsState>().budget().t1_modes,
        2
    );
    assert_eq!(
        app.world()
            .resource::<FoliageDynamicsRuntime>()
            .plant_q(entity)
            .len(),
        2,
        "existing plants must obey the mode budget reported by foliage.dynamics"
    );
}

#[test]
fn review_changed_tick_rate_uses_the_new_transition() {
    let (mut app, entity) = plant_app(false);
    app.update();
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    let run = &rt.plants[&entity];
    let old_states: Vec<_> = (0..run.bank.stride_modes())
        .map(|k| run.bank.mode_state(0, k, false))
        .collect();
    let sp = SpeciesTable::new(&chain_model(), 1.0 / 120.0, 8);
    let mut expected = ModalBank::new(vec![sp], vec![0]);
    expected.set_plant_state(
        0,
        &old_states.iter().map(|s| s[0]).collect::<Vec<_>>(),
        &old_states.iter().map(|s| s[1]).collect::<Vec<_>>(),
    );
    expected.step(&[PlantInput::uniform([12.0, 0.0, 3.0], 0.0)], &[]);
    let mut clock = app.world_mut().resource_mut::<FoliageClock>();
    clock.hz = 120.0;
    clock.tick += 1;
    app.update();
    let actual = app.world().resource::<FoliageDynamicsRuntime>().plant_q(entity);
    let error = actual
        .iter()
        .zip(expected.q(0, false))
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f32::max);
    assert!(
        error < 1e-6,
        "a 120 Hz tick must use a 1/120 s transition; error {error}"
    );
}

#[test]
fn review_t0_mode_setting_controls_the_drawn_pose() {
    let (mut app, entity) = plant_app(true);
    // Isolate modal motion: no static residual can move this fixture when K0 is zero.
    let mut model = chain_model();
    model.residual.fill([[0.0; 3]; 2]);
    app.world_mut()
        .entity_mut(entity)
        .insert(FoliagePlantModel(Arc::new(model)));
    app.update();
    let identity = vec![JointMatrix::identity(); chain_model().bones.len()];
    assert!(
        palette_gap(&palette(&app, entity), &identity) > 1e-4,
        "fixture bends in wind"
    );
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .t0_modes = 0;
    // The tick stays fixed: only the setting changes.
    app.update();
    let error = palette_gap(&palette(&app, entity), &identity);
    assert!(
        error < 1e-6,
        "t0_modes=0 must evaluate no modal displacement; palette error {error}"
    );
}

#[test]
fn review_t0_mean_wind_pose_includes_the_static_residual() {
    let (mut app, entity) = plant_app(true);
    app.update();
    let sp = SpeciesTable::new(&chain_model(), 1.0 / 60.0, 8);
    let input = PlantInput::uniform([12.0, 0.0, 3.0], 0.0);
    let stats = t0_statistics(&sp, &input);
    let modes = t0_modes(&sp, &stats);
    let q: Vec<f32> = t0_modal(&sp, &modes, &stats, [0.0; 3], &[], 1.0 / 60.0, 60.0)
        .iter()
        .take(modes.len())
        .map(|v| *v as f32)
        .collect();
    // From rest, one force evaluation has zero plant velocity, so it gives exactly the held
    // mean wind's sample loads. Only those loads, not the integrated coordinates, enter R*F.
    let mut bank = ModalBank::new(vec![sp.clone()], vec![0]);
    bank.step(&[input], &[]);
    let bones = bone_transforms(&sp, &q, &bank.forces(0, false), &RootFrame::IDENTITY);
    let expected = interpolated_palette(&sp, &bones, &bones, 1.0);
    let error = palette_gap(&palette(&app, entity), &expected);
    assert!(
        error < 1e-6,
        "T0 reconstruction must include the cooked R*F term; error {error}"
    );
}

#[test]
fn review_demotion_preserves_the_current_pose_at_the_same_tick() {
    let (mut app, entity) = plant_app(false);
    // Four modes fit in the T0 handoff without truncation. No residual is present, so a
    // discontinuity cannot be attributed to a lost high mode or a changed residual load.
    let mut model = chain_model();
    model.residual.fill([[0.0; 3]; 2]);
    app.world_mut()
        .entity_mut(entity)
        .insert(FoliagePlantModel(Arc::new(model)));
    let mut state = app.world_mut().resource_mut::<FoliageDynamicsState>();
    let mut budget = state.budget();
    budget.t1_modes = 4;
    state.config.tiers.push(budget);
    for tick in 1..=120 {
        app.world_mut().resource_mut::<FoliageClock>().tick = tick;
        app.update();
    }
    // Remove the load for one tick; the plant is now ringing in otherwise still air.
    app.insert_resource(SceneWind::CALM);
    // Drag is irrelevant to this same-tick test; the last integrated state is the handoff.
    app.world_mut().resource_mut::<FoliageClock>().tick += 1;
    app.update();
    let before = palette(&app, entity);
    let identity = vec![JointMatrix::identity(); before.len()];
    assert!(palette_gap(&before, &identity) > 1e-4, "fixture is ringing");
    app.world_mut()
        .get_mut::<FoliageDynamics>(entity)
        .expect("plant")
        .t0_only = true;
    app.update();
    assert_eq!(app.world().resource::<FoliageDynamicsState>().counts.demoted, 1);
    let error = palette_gap(&before, &palette(&app, entity));
    assert!(
        error < 1e-5,
        "demotion at unchanged time must hand off the ringing pose; error {error}"
    );
}

#[test]
fn review_demotion_in_wind_preserves_ringing_without_double_counting_mean() {
    let (mut app, entity) = plant_app(false);
    // Four modes fit in T0 without truncation; zero residual isolates modal coordinates so any
    // handoff error or double-counted mean deflection shows directly in the palette.
    let mut model = chain_model();
    model.residual.fill([[0.0; 3]; 2]);
    let model = Arc::new(model);
    app.world_mut()
        .entity_mut(entity)
        .insert(FoliagePlantModel(Arc::clone(&model)));
    let mut state = app.world_mut().resource_mut::<FoliageDynamicsState>();
    let mut budget = state.budget();
    budget.t1_modes = 4;
    state.config.tiers.push(budget);
    // Keep the wind ON: after 15 ticks (~0.25 s, 1/5 of mode 0's period) the plant is actively
    // moving and ringing away from its static mean deflection.
    for tick in 1..=15 {
        app.world_mut().resource_mut::<FoliageClock>().tick = tick;
        app.update();
    }
    let before = palette(&app, entity);
    let sp = SpeciesTable::new(&model, 1.0 / 60.0, 4);
    let input = PlantInput::uniform([12.0, 0.0, 3.0], 0.0);
    let stats = t0_statistics(&sp, &input);
    let modes = t0_modes(&sp, &stats);
    let stat_q: Vec<f32> = t0_modal(&sp, &modes, &stats, [0.0; 3], &[], 15.0 / 60.0, 60.0)
        .iter()
        .take(modes.len())
        .map(|v| *v as f32)
        .collect();
    let stat_bones = bone_transforms(&sp, &stat_q, &[], &RootFrame::IDENTITY);
    let stationary = interpolated_palette(&sp, &stat_bones, &stat_bones, 1.0);
    let identity = vec![JointMatrix::identity(); before.len()];
    assert!(
        palette_gap(&stationary, &identity) > 1e-3,
        "wind must produce a nonzero mean deflection"
    );
    assert!(
        palette_gap(&before, &stationary) > 1e-3,
        "plant must be actively ringing away from stationary mean"
    );
    app.world_mut()
        .get_mut::<FoliageDynamics>(entity)
        .expect("plant")
        .t0_only = true;
    app.update();
    assert_eq!(app.world().resource::<FoliageDynamicsState>().counts.demoted, 1);
    let same_tick_err = palette_gap(&before, &palette(&app, entity));
    assert!(
        same_tick_err < 1e-5,
        "demotion in wind must preserve ringing without double-counting mean_q; error {same_tick_err}"
    );
    // Advance 10 s in T0 with the wind still on: the handed-off deviation decays to zero, leaving
    // the single stationary mean pose (not 2x mean_q).
    for tick in 16..=615 {
        app.world_mut().resource_mut::<FoliageClock>().tick = tick;
        app.update();
    }
    let settled_err = palette_gap(&palette(&app, entity), &stationary);
    assert!(
        settled_err < 1e-3,
        "after ring-down in constant wind, T0 must settle to the single mean pose; error {settled_err}"
    );
}

#[test]
fn review_t0_mode_setting_limits_partial_modes_and_promotion_seed() {
    let (mut app, entity) = plant_app(true);
    let mut model = chain_model();
    model.residual.fill([[0.0; 3]; 2]);
    let model = Arc::new(model);
    app.world_mut()
        .entity_mut(entity)
        .insert(FoliagePlantModel(Arc::clone(&model)));
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .t0_modes = 2;
    app.update();
    let sp = SpeciesTable::new(&model, 1.0 / 60.0, 4);
    let input = PlantInput::uniform([12.0, 0.0, 3.0], 0.0);
    let stats = t0_statistics(&sp, &input);
    let all_modes = t0_modes(&sp, &stats);
    let two_modes = &all_modes[..2];
    let q2: Vec<f32> = t0_modal(&sp, two_modes, &stats, [0.0; 3], &[], 1.0 / 60.0, 60.0)
        .iter()
        .take(2)
        .map(|v| *v as f32)
        .collect();
    let bones2 = bone_transforms(&sp, &q2, &[], &RootFrame::IDENTITY);
    let expected2 = interpolated_palette(&sp, &bones2, &bones2, 1.0);
    let err2 = palette_gap(&palette(&app, entity), &expected2);
    assert!(
        err2 < 1e-6,
        "t0_modes=2 must evaluate exactly two modes; palette error {err2}"
    );
    // Promotion with t0_modes=0 at unchanged tick (0 steps) must seed zero modal coordinates.
    app.world_mut()
        .resource_mut::<FoliageDynamicsState>()
        .config
        .t0_modes = 0;
    app.world_mut()
        .get_mut::<FoliageDynamics>(entity)
        .expect("plant")
        .t0_only = false;
    app.update();
    let seeded = app.world().resource::<FoliageDynamicsRuntime>().plant_q(entity);
    assert!(
        seeded.iter().all(|v| v.abs() < 1e-6),
        "promotion with t0_modes=0 must seed zero modal state, got {seeded:?}"
    );
}

#[test]
fn review_replacing_a_model_updates_the_existing_plant() {
    let (mut app, entity) = plant_app(false);
    app.update();
    let mut replacement = chain_model();
    replacement.modes.truncate(2);
    replacement.angle_shapes.truncate(2 * replacement.bones.len());
    replacement
        .displacement_shapes
        .truncate(2 * replacement.bones.len());
    replacement
        .wind_projections
        .truncate(2 * replacement.sample_points.len());
    app.world_mut()
        .entity_mut(entity)
        .insert(FoliagePlantModel(Arc::new(replacement)));
    app.world_mut().resource_mut::<FoliageClock>().tick += 1;
    app.update();
    assert_eq!(
        app.world()
            .resource::<FoliageDynamicsRuntime>()
            .plant_q(entity)
            .len(),
        2,
        "replacing FoliagePlantModel must replace the active model, not only the ranking metadata"
    );
}

#[test]
fn ff_broken_table_drops_t1_wind_drag() {
    let model = chain_model();
    let sp = SpeciesTable::new(&model, 1.0 / 60.0, 8);
    let crown = model.bones.len() - 1;
    assert!(
        sp.bone_drag[crown] > 0.0,
        "crown bone must carry wind drag before break"
    );
    let mut breaks = PlantBreaks::new(&model, 0.8);
    breaks.force_break(&model, crown, 1).expect("break crown bone");
    let broken_sp = breaks.broken_table(&model, &sp);
    assert_eq!(
        broken_sp.bone_drag[crown], 0.0,
        "broken crown bone must have zero bone_drag in T1 table"
    );
    let wind = PlantInput::uniform([12.0, 0.0, 0.0], 0.0);
    let mut intact_bank = ModalBank::new(vec![sp], vec![0]);
    let mut broken_bank = ModalBank::new(vec![broken_sp], vec![0]);
    intact_bank.step(&[wind], &[]);
    broken_bank.step(&[wind], &[]);
    let sum_force = |bank: &ModalBank| -> f32 {
        bank.forces(0, false)
            .iter()
            .map(|f| (f[0] * f[0] + f[1] * f[1] + f[2] * f[2]).sqrt())
            .sum()
    };
    let f_intact = sum_force(&intact_bank);
    let f_broken = sum_force(&broken_bank);
    assert!(
        f_broken < f_intact - 1e-4,
        "T1 wind force must drop after crown breaks: intact={f_intact}, broken={f_broken}"
    );
    let q_intact: f32 = intact_bank.q(0, false).iter().map(|v| v.abs()).sum();
    let q_broken: f32 = broken_bank.q(0, false).iter().map(|v| v.abs()).sum();
    assert!(
        q_broken < q_intact - 1e-6,
        "T1 modal bend must drop after crown breaks: intact={q_intact}, broken={q_broken}"
    );
}

#[derive(Component)]
struct CameraTag;

#[test]
fn ff_tier_eye_uses_primary_camera_order() {
    let mut app = regia_app::App::new();
    app.add_plugins(FoliageDynamicsPlugin);
    app.insert_resource(FoliageClock {
        auto_advance: false,
        tick: 1,
        ..FoliageClock::default()
    });
    // Spawn a high-order debug camera far away first so storage order visits it before the player camera.
    let debug_cam = app
        .world_mut()
        .spawn((
            Camera {
                order: 10,
                ..Camera::default()
            },
            GlobalTransform(Affine3A::from_translation(Vec3::new(200.0, 0.0, 0.0))),
        ))
        .id();
    app.world_mut().spawn((
        Camera {
            order: 0,
            ..Camera::default()
        },
        GlobalTransform(Affine3A::from_translation(Vec3::ZERO)),
    ));
    let bush = app
        .world_mut()
        .spawn((
            FoliageDynamics {
                plant: "plants/bush.plantdyn.bin".into(),
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(chain_model())),
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 0.0, -5.0))),
        ))
        .id();
    app.update();
    assert!(
        app.world().resource::<FoliageDynamicsRuntime>().is_t1(bush),
        "bush next to order-0 player camera must be T1 even when an order-10 camera is 200 m away"
    );
    // Moving the debug camera to another archetype must keep the bush on the order-0 eye.
    app.world_mut().entity_mut(debug_cam).insert(CameraTag);
    app.world_mut().resource_mut::<FoliageClock>().tick += 1;
    app.update();
    assert!(
        app.world().resource::<FoliageDynamicsRuntime>().is_t1(bush),
        "bush must stay T1 on the order-0 camera after debug camera changes archetype"
    );
}

#[test]
fn ff_foliage_clock_follows_fixed_update_and_fraction() {
    use std::time::Duration;

    assert!(
        !FoliageClock::default().auto_advance,
        "FoliageClock::default() must not auto-advance per render frame"
    );

    let step = Duration::from_nanos(16_666_667);
    let make_app = |delta: Duration| {
        let mut app = regia_app::App::new();
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(delta));
        app.insert_resource(SceneWind::manual([12.0, 3.0]));
        app.add_plugins(FoliageDynamicsPlugin);
        let entity = app
            .world_mut()
            .spawn((
                FoliageDynamics {
                    plant: "plants/fixed.plantdyn.bin".into(),
                    ..FoliageDynamics::default()
                },
                FoliagePlantModel(Arc::new(chain_model())),
                GlobalTransform::default(),
            ))
            .id();
        (app, entity)
    };

    // Same elapsed fixed ticks (2) across different frame deltas (30 fps vs 60 fps) must match.
    let (mut app_30, e_30) = make_app(step * 2);
    app_30.update();
    let (mut app_60, e_60) = make_app(step);
    app_60.update();
    app_60.update();
    assert_eq!(app_30.world().resource::<FoliageClock>().tick, 2);
    assert_eq!(app_60.world().resource::<FoliageClock>().tick, 2);
    let q_30 = app_30.world().resource::<FoliageDynamicsRuntime>().plant_q(e_30);
    let q_60 = app_60.world().resource::<FoliageDynamicsRuntime>().plant_q(e_60);
    let q_diff = q_30
        .iter()
        .zip(&q_60)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        q_diff < 1e-6,
        "two frame deltas with the same elapsed fixed ticks must match: diff={q_diff}, q_30={q_30:?}, q_60={q_60:?}"
    );
    let p_diff = palette_gap(&palette(&app_30, e_30), &palette(&app_60, e_60));
    assert!(
        p_diff < 1e-6,
        "palettes must match for equal elapsed fixed ticks: {p_diff}"
    );

    // Sub-step frames (no fixed tick elapsed) must not advance the plant by a full tick and must
    // expose a fractional interpolation position in (0, 1).
    let (mut app_fast, e_fast) = make_app(step / 3);
    app_fast.update();
    let clock_1 = *app_fast.world().resource::<FoliageClock>();
    assert_eq!(
        clock_1.tick, 0,
        "zero elapsed fixed steps must not advance FoliageClock.tick"
    );
    assert!(
        clock_1.fraction > 0.1 && clock_1.fraction < 0.9,
        "sub-step frame must expose fractional overstep, got {}",
        clock_1.fraction
    );
    assert_eq!(
        app_fast
            .world()
            .resource::<FoliageDynamicsRuntime>()
            .clock
            .integrated_ticks,
        0,
        "plant must not integrate a tick before a fixed tick elapses"
    );
    let q_fast_1 = app_fast
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .plant_q(e_fast);
    app_fast.update();
    let clock_2 = *app_fast.world().resource::<FoliageClock>();
    assert_eq!(clock_2.tick, 0);
    assert!(clock_2.fraction > clock_1.fraction && clock_2.fraction < 1.0);
    assert_eq!(
        app_fast
            .world()
            .resource::<FoliageDynamicsRuntime>()
            .clock
            .integrated_ticks,
        0,
        "second sub-step frame must still integrate zero ticks"
    );
    let q_fast_2 = app_fast
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .plant_q(e_fast);
    assert_eq!(
        q_fast_1, q_fast_2,
        "modal state must not advance across frames when zero fixed ticks elapsed"
    );
}

/// Palette from the live bank. `current_on_previous` puts this tick's sample forces on the
/// previous end; otherwise that end uses the bank's previous-tick slot.
fn ends_palette(
    app: &regia_app::App,
    entity: Entity,
    frac: f32,
    current_on_previous: bool,
) -> Vec<JointMatrix> {
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    let run = &rt.plants[&entity];
    let sp = &rt.species[run.species].1;
    let current = run.bank.forces(0, false);
    let prev = if current_on_previous {
        current
    } else {
        run.bank.forces(0, true)
    };
    let prev_bones = bone_transforms(sp, &run.bank.q(0, true), &prev, &RootFrame::IDENTITY);
    let cur_bones = bone_transforms(sp, &run.bank.q(0, false), &current, &RootFrame::IDENTITY);
    interpolated_palette(sp, &prev_bones, &cur_bones, frac)
}

/// A promotion that steps the new bank once, then a frame that integrates nothing, must keep
/// this tick's sample forces on both palette ends at `fraction` 0 and 0.5. `ModalBank::new`
/// leaves the previous force slot at zero, and one `step` fills only the other slot.
#[test]
fn ff_zero_tick_after_promotion_keeps_static_bend() {
    use std::time::Duration;

    let step = regia_app::FixedTime::default().step();
    let mut app = regia_app::App::new();
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(step));
    app.insert_resource(SceneWind::manual([12.0, 3.0]));
    app.add_plugins(FoliageDynamicsPlugin);
    app.world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .set_tier_fade_s(0.0);
    app.world_mut().spawn((
        Camera {
            order: 0,
            ..Camera::default()
        },
        GlobalTransform::default(),
    ));
    let entity = app
        .world_mut()
        .spawn((
            FoliageDynamics {
                plant: "plants/promote-once.plantdyn.bin".into(),
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(chain_model())),
            GlobalTransform::default(),
        ))
        .id();

    app.update();
    let clock = *app.world().resource::<FoliageClock>();
    assert_eq!(clock.tick, 1, "one fixed step promotes on tick 1");
    assert!(
        clock.fraction.abs() < 1e-6,
        "a frame that lands on the step boundary has fraction 0, got {}",
        clock.fraction
    );
    let rt = app.world().resource::<FoliageDynamicsRuntime>();
    assert!(rt.is_t1(entity), "the plant at the camera promotes to T1");
    assert_eq!(rt.plants[&entity].bank.ticks(), 1, "the new bank stepped once");
    let kept0 = ends_palette(&app, entity, 0.0, true);
    let dropped0 = ends_palette(&app, entity, 0.0, false);
    let residual = palette_gap(&kept0, &dropped0);
    assert!(
        residual > 1e-4,
        "the previous force slot is still zero, so dropping it removes the static bend; gap {residual}"
    );
    let promo_err = palette_gap(&palette(&app, entity), &kept0);
    assert!(
        promo_err < 1e-5,
        "the promotion frame already draws this tick's forces on the previous end; error {promo_err}"
    );

    // The next frame adds no fixed step. fraction stays 0, so the pose is the previous end alone.
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.update();
    let clock0 = *app.world().resource::<FoliageClock>();
    assert_eq!(clock0.tick, 1, "a zero delta must not advance the fixed tick");
    assert!(clock0.fraction.abs() < 1e-6, "fraction {}", clock0.fraction);
    assert_eq!(
        app.world().resource::<FoliageDynamicsRuntime>().plants[&entity]
            .bank
            .ticks(),
        1,
        "a zero-tick frame must not step the bank"
    );
    let gap0 = palette_gap(&palette(&app, entity), &ends_palette(&app, entity, 0.0, true));
    assert!(
        gap0 < 1e-5,
        "fraction 0 on the zero-tick frame must keep the static bend; gap {gap0} (empty previous slot moves it by {residual})"
    );

    // Same bank, halfway through the step. Editing only `fraction` yields fixed-clock ownership
    // and leaves the tick where it is, so this update still integrates nothing.
    app.world_mut().resource_mut::<FoliageClock>().fraction = 0.5;
    app.update();
    let clock_half = *app.world().resource::<FoliageClock>();
    assert_eq!(clock_half.tick, 1);
    assert!(
        (clock_half.fraction - 0.5).abs() < 1e-6,
        "fraction {}",
        clock_half.fraction
    );
    assert_eq!(
        app.world().resource::<FoliageDynamicsRuntime>().plants[&entity]
            .bank
            .ticks(),
        1
    );
    let kept_half = ends_palette(&app, entity, 0.5, true);
    let dropped_half = ends_palette(&app, entity, 0.5, false);
    let half_residual = palette_gap(&kept_half, &dropped_half);
    assert!(
        half_residual > 1e-4,
        "half a step still shows the empty previous slot; gap {half_residual}"
    );
    let gap_half = palette_gap(&palette(&app, entity), &kept_half);
    assert!(
        gap_half < 1e-5,
        "fraction 0.5 on the zero-tick frame must keep the static bend; gap {gap_half} (empty previous slot moves it by {half_residual})"
    );
}
