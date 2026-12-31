// SPDX-License-Identifier: MPL-2.0
//! Water-query adapter for unified air and water shell loads (`regia_physics::aero::fluid`,
//! ADR-17126).
//!
//! Lives in `regia_framework` beside `buoyancy.rs` so `regia_physics` stays independent of
//! `regia_terrain` (`docs/02-architecture.md` § 1). When the world has no [`WaterBody`] entities,
//! [`sample_shell_fluids`] clears only its own world-sourced entries and returns immediately so
//! shell evaluation takes the pure-air branch with zero per-patch cost.

use crate::buoyancy::{BuoyancyOwner, FloaterFlags, choose_buoyancy};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_core::math::det::quat_rotate;
use regia_physics::aero::AircraftController;
use regia_physics::aero::drive_aircraft;
use regia_physics::aero::fluid::{FRESH_WATER_DENSITY, FluidSample, FluidSampler, FluidStepInput};
use regia_physics::aero::shell::MAX_PATCHES;
use regia_physics::aero::shell_body::{AeroShellBody, AeroShellState, drive_shell_bodies};
use regia_physics::{BodyHandle, PhysicsStep, PhysicsWorld, sync_velocity_and_forces};
use regia_terrain::WaterSettings;
use regia_terrain::water_body::plugin::advance_water_clock;
use regia_terrain::water_body::query::WaterQuery;
use regia_terrain::water_body::wake::WakeField;
use regia_terrain::water_body::{
    MAX_MESH_VERTICES, SWASH_DRY, SwashSim, WaterBody, WaterBodyError, WaterLook, WaterMeshVertex,
    WaterSurface,
};

/// Copies a rectangular window of a CPU swash strip into a queryable water body.
/// `start` and `size` count cell centers along the two strip axes. The window is
/// clipped to the grid. Dry triangles are omitted and a dry window returns `None`.
///
/// Publish this body before the fixed step and replace it when the input changes.
/// For replay, record the resulting mesh with the other water inputs. The renderer's
/// wetness mask carries neither depth nor current and is never sampled by physics.
///
/// # Errors
/// Returns the mesh validation error for an oversized window or invalid water data.
pub fn swash_water_patch(
    sim: &SwashSim,
    start: [u32; 2],
    size: [u32; 2],
) -> Result<Option<WaterBody>, WaterBodyError> {
    let _span = tracing::debug_span!("swash_water_patch").entered();
    let [nx, nz] = sim.grid_size();
    let [x, z] = start;
    let width = size[0].min(nx.saturating_sub(x));
    let height = size[1].min(nz.saturating_sub(z));
    if width < 2 || height < 2 {
        return Ok(None);
    }
    let count = width as usize * height as usize;
    if count > MAX_MESH_VERTICES {
        return Err(WaterBodyError::MeshTooLarge {
            what: "vertices",
            got: count,
            max: MAX_MESH_VERTICES,
        });
    }
    let (ax, az) = sim.config().strip_axes();
    let cell = |i: u32, j: u32| sim.state()[(j * nx + i) as usize];
    let mut vertices = Vec::with_capacity(count);
    let mut indices = Vec::new();
    for j in z..z + height {
        for i in x..x + width {
            let [px, pz] = sim.config().cell_center(i, j);
            let [h, east, south, bed] = cell(i, j);
            // Staggered face speeds bracket the center. Rotate their averages into world XZ.
            let west = if i == 0 { 0.0 } else { cell(i - 1, j)[1] };
            let north = if j == 0 { 0.0 } else { cell(i, j - 1)[2] };
            let u = 0.5 * (west + east);
            let v = 0.5 * (north + south);
            let d = vertices.len() as u32;
            vertices.push(WaterMeshVertex {
                position: [px, bed + h, pz],
                flow: [u * ax[0] + v * az[0], u * ax[1] + v * az[1]],
                depth: Some(h),
            });
            if i > x && j > z {
                let [a, b, c] = [d - width - 1, d - width, d - 1];
                for triangle in [[a, c, d], [a, d, b]] {
                    if triangle
                        .iter()
                        .all(|&k| vertices[k as usize].depth.is_some_and(|depth| depth > SWASH_DRY))
                    {
                        indices.extend(triangle);
                    }
                }
            }
        }
    }
    if indices.is_empty() {
        return Ok(None);
    }
    WaterBody::mesh(
        vertices,
        indices,
        regia_core::glam::Mat4::IDENTITY,
        WaterLook::lake(),
    )
    .map(Some)
}

/// Configuration for the world water-query fluid adapter.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct FluidWaterConfig {
    /// Density of water bodies sampled by [`WaterQuerySampler`], kg/m³ (default 1000 fresh water).
    pub density: f32,
}

impl Default for FluidWaterConfig {
    fn default() -> Self {
        Self {
            density: FRESH_WATER_DENSITY,
        }
    }
}

/// Per-body water density (kg/m³) for a shell converted from a floater.
/// Without this component the sampler uses [`FluidWaterConfig`].
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct ShellWaterDensity(pub f32);

/// [`FluidSampler`] backed by [`WaterQuery`] (spec 87 § 4) and an optional [`WakeField`].
pub struct WaterQuerySampler<'a, 'w, 's> {
    water: &'a WaterQuery<'w, 's>,
    wake: Option<&'a WakeField>,
    density: f32,
    has_water: bool,
}

impl<'a, 'w, 's> WaterQuerySampler<'a, 'w, 's> {
    /// Creates a sampler reading `water` (and optional `wake`) with liquid `density` (kg/m³).
    /// Pass `has_water = false` when no [`WaterBody`] exists in the world to skip sampling.
    #[must_use]
    pub fn new(
        water: &'a WaterQuery<'w, 's>,
        wake: Option<&'a WakeField>,
        density: f32,
        has_water: bool,
    ) -> Self {
        Self {
            water,
            wake,
            density,
            has_water,
        }
    }

    /// One water sample with the original inverse residual and normal for hull clipping.
    pub(crate) fn surface(&self, x: f32, z: f32) -> Option<(WaterSurface, f32)> {
        if !self.has_fluid() {
            return None;
        }
        let (_, s) = self.water.surface(x, z, self.wake)?;
        (s.height.is_finite()
            && s.miss.is_finite()
            && s.normal.iter().all(|c| c.is_finite())
            && s.velocity.iter().all(|c| c.is_finite()))
        .then_some((s, self.density))
    }
}

impl FluidSampler for WaterQuerySampler<'_, '_, '_> {
    fn has_fluid(&self) -> bool {
        self.has_water && self.density.is_finite() && self.density > 0.0
    }

    fn sample_batch(&self, points: &[Vec3], out: &mut [FluidSample]) {
        if !self.has_fluid() {
            for slot in out.iter_mut().take(points.len()) {
                *slot = FluidSample::AIR;
            }
            return;
        }
        for (point, slot) in points.iter().zip(out.iter_mut()) {
            *slot = match self.surface(point.x, point.z) {
                Some((s, density)) => FluidSample {
                    density,
                    flow_velocity: Vec3::from_array(s.velocity),
                    surface_height: s.height,
                    surface_normal: Vec3::from_array(s.normal).normalize_or(Vec3::Y),
                },
                None => FluidSample::AIR,
            };
        }
    }
}

/// Samples world water bodies into [`FluidStepInput`] for every shell body and shell aircraft
/// before [`drive_aircraft`] and [`drive_shell_bodies`].
///
/// Worlds without any [`WaterBody`] clear only prior world-sourced samples and return without
/// touching any shell patches, leaving explicit (server/replay) entries intact.
#[expect(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "bridges regia_terrain WaterQuery into regia_physics FluidStepInput in one fixed-step system"
)]
pub fn sample_shell_fluids(
    physics: Option<Res<PhysicsWorld>>,
    water_bodies: Query<(), With<WaterBody>>,
    water: WaterQuery,
    wake_field: Option<Res<WakeField>>,
    settings: Option<Res<WaterSettings>>,
    config: Option<Res<FluidWaterConfig>>,
    mut step_input: ResMut<FluidStepInput>,
    shell_bodies: Query<
        (
            Entity,
            &BodyHandle,
            &AeroShellBody,
            &AeroShellState,
            FloaterFlags,
            Option<&ShellWaterDensity>,
        ),
        Without<AircraftController>,
    >,
    aircraft: Query<(
        Entity,
        &AircraftController,
        FloaterFlags,
        Option<&ShellWaterDensity>,
    )>,
) {
    step_input.clear_world_samples();
    let has_water = !water_bodies.is_empty();
    if !has_water && !step_input.is_active() {
        return;
    }
    let Some(physics) = physics else {
        return;
    };
    let _span = tracing::debug_span!("sample_shell_fluids").entered();
    let wake_on = settings.as_deref().is_none_or(|s| s.wake);
    let wake = wake_on.then_some(wake_field.as_deref()).flatten();
    let density = config.as_deref().map_or(FRESH_WATER_DENSITY, |c| c.density);
    let sampler = |target: Option<&ShellWaterDensity>| {
        WaterQuerySampler::new(&water, wake, target.map_or(density, |d| d.0), has_water)
    };

    let mut points = [Vec3::ZERO; MAX_PATCHES];
    let mut samples = [FluidSample::AIR; MAX_PATCHES];

    for (entity, handle, body_cfg, state, flags, target) in &shell_bodies {
        if choose_buoyancy(flags, body_cfg.enabled).owner != Some(BuoyancyOwner::Shell) {
            step_input.suppress_entity(entity);
            continue;
        }
        let sampler = sampler(target);
        if !sampler.has_fluid() {
            continue;
        }
        let Some(model) = state.model() else {
            continue;
        };
        let Some((translation, rotation)) = physics.body_pose(*handle) else {
            continue;
        };
        let patches = model.shell().patches();
        let count = patches.len().min(MAX_PATCHES);
        for (slot, patch) in points[..count].iter_mut().zip(&patches[..count]) {
            *slot = translation + quat_rotate(rotation, patch.center);
        }
        sampler.sample_batch(&points[..count], &mut samples[..count]);
        step_input.set_world_entity_samples(entity, &samples[..count]);
    }

    for (entity, controller, flags, target) in &aircraft {
        if choose_buoyancy(flags, controller.aircraft.shell().is_some()).owner != Some(BuoyancyOwner::Shell) {
            step_input.suppress_entity(entity);
            continue;
        }
        let sampler = sampler(target);
        if !sampler.has_fluid() {
            continue;
        }
        let Some(model) = controller.aircraft.shell() else {
            continue;
        };
        let Some((translation, rotation)) = physics.body_pose(controller.aircraft.chassis()) else {
            continue;
        };
        let patches = model.shell().patches();
        let count = patches.len().min(MAX_PATCHES);
        for (slot, patch) in points[..count].iter_mut().zip(&patches[..count]) {
            *slot = translation + quat_rotate(rotation, patch.center);
        }
        sampler.sample_batch(&points[..count], &mut samples[..count]);
        step_input.set_world_entity_samples(entity, &samples[..count]);
    }
}

/// Schedules [`sample_shell_fluids`] in `FixedUpdate` after [`advance_water_clock`] and before
/// [`drive_aircraft`] and [`drive_shell_bodies`]. Added automatically by
/// [`AeroShellPlugin`](crate::aircraft::AeroShellPlugin) under feature `client`.
#[derive(Default)]
pub struct FluidWaterPlugin;

impl Plugin for FluidWaterPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<FluidWaterConfig>()
            .init_resource::<FluidStepInput>()
            .add_systems(
                FixedUpdate,
                sample_shell_fluids
                    .after(advance_water_clock)
                    .after(sync_velocity_and_forces)
                    .before(drive_aircraft)
                    .before(drive_shell_bodies)
                    .in_set(PhysicsStep),
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aircraft::AeroShellPlugin;
    use regia_physics::{Collider, ColliderShape, RigidBody, Velocity};
    use regia_scene::Transform;
    use regia_terrain::water_body::WaterLook;

    fn test_app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin, AeroShellPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_secs_f64(1.0 / 60.0),
            ));
        app
    }

    fn spawn_box(app: &mut App, y: f32, half: Vec3, density: f32) -> Entity {
        app.world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, y, 0.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Box { half_extents: half },
                    density,
                    ..Collider::default()
                },
                Velocity::default(),
                AeroShellBody::default(),
            ))
            .id()
    }

    #[test]
    fn world_without_water_stays_inactive() {
        let mut app = test_app();
        let body = spawn_box(&mut app, 100.0, Vec3::splat(0.5), 500.0);
        for _ in 0..30 {
            app.update();
        }
        assert!(!app.world().resource::<FluidStepInput>().is_active());
        let state = app.world().get::<AeroShellState>(body).expect("state");
        let report = state.report().expect("report");
        assert_eq!(report.submerged_share, 0.0);
        assert_eq!(report.hydrostatic.force, Vec3::ZERO);
    }

    #[test]
    fn water_body_floats_shell_box_at_archimedes_draft() {
        let mut app = test_app();
        app.world_mut().spawn(WaterBody::plane(
            [0.0, 0.0, 0.0],
            [200.0, 200.0],
            WaterLook::lake(),
        ));
        // 1 m³ cube of density 500 kg/m³ floats half-submerged (center at y = 0.0 m).
        let cube = spawn_box(&mut app, 0.15, Vec3::splat(0.5), 500.0);
        for _ in 0..360 {
            app.update();
        }
        assert!(app.world().resource::<FluidStepInput>().is_active());
        let y = app
            .world()
            .get::<Transform>(cube)
            .expect("transform")
            .translation
            .y;
        assert!(
            y.abs() < 0.04,
            "expected half-submerged equilibrium near y=0, got {y}"
        );
        let state = app.world().get::<AeroShellState>(cube).expect("state");
        let report = state.report().expect("report");
        assert!(
            (report.submerged_share - 0.5).abs() < 0.12,
            "submerged_share {}",
            report.submerged_share
        );
        assert!(
            report.hydrostatic.force.y > 4000.0,
            "buoyancy {:?}",
            report.hydrostatic.force
        );
    }

    #[test]
    fn recorded_step_input_replays_bit_identical() {
        let mut live = test_app();
        live.world_mut().spawn(WaterBody::plane(
            [0.0, 0.0, 0.0],
            [200.0, 200.0],
            WaterLook::lake(),
        ));
        let live_cube = spawn_box(&mut live, 0.25, Vec3::splat(0.5), 400.0);
        // Step once to create the collider body and scan the shell.
        live.update();

        let mut replay = test_app();
        let replay_cube = spawn_box(&mut replay, 0.25, Vec3::splat(0.5), 400.0);
        replay.update();

        for _ in 0..90 {
            live.update();
            let samples = live
                .world()
                .resource::<FluidStepInput>()
                .entity_samples(live_cube)
                .map(<[FluidSample]>::to_vec);
            if let Some(batch) = samples {
                replay
                    .world_mut()
                    .resource_mut::<FluidStepInput>()
                    .set_entity_samples(replay_cube, &batch);
            } else {
                replay.world_mut().resource_mut::<FluidStepInput>().clear();
            }
            replay.update();
        }

        let live_tf = *live.world().get::<Transform>(live_cube).expect("live tf");
        let replay_tf = *replay.world().get::<Transform>(replay_cube).expect("replay tf");
        let live_vel = live.world().get::<Velocity>(live_cube).expect("live vel");
        let replay_vel = replay.world().get::<Velocity>(replay_cube).expect("replay vel");
        for i in 0..3 {
            assert_eq!(
                live_tf.translation[i].to_bits(),
                replay_tf.translation[i].to_bits(),
                "translation[{i}] diverged: {:?} vs {:?}",
                live_tf.translation,
                replay_tf.translation
            );
            assert_eq!(
                live_vel.linear[i].to_bits(),
                replay_vel.linear[i].to_bits(),
                "linear velocity[{i}] diverged: {:?} vs {:?}",
                live_vel.linear,
                replay_vel.linear
            );
        }
    }
}
