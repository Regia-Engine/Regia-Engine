// SPDX-License-Identifier: MPL-2.0
//! Hair guide dynamics in the game world (spec 55, ADR-16734): [`HairSim`] on an entity whose
//! material carries a groom moves the guides the renderer interpolates.
//!
//! [`HairSimPlugin`] runs [`regia_animation::hair_sim::HairGuideSim`] in `FixedUpdate`, after the
//! rigid step and the wind field, and hands the renderer a pose between the last two steps in
//! `PostUpdate`. A preview or a bake that needs no world uses `HairGuideSim` directly.
//!
//! The first bind gives the entity its own copy of the material and of the groom's pose, so that
//! instances sharing the original stay still. Platforms that draw cards instead of fibers
//! ([`STRANDS_DRAWN`] is false) skip the simulation.

use std::sync::Arc;

use regia_animation::hair_sim::{HairCollider, HairGuideSim, HairSimError, HairSimParams, HairStepInput};
use regia_animation::spring::ColliderShape;
use regia_app::prelude::*;
use regia_app::{PostUpdate, PostUpdateSet};
use regia_core::math::{Affine3A, Vec3};
use regia_render::MeshRenderer;
use regia_render::hair::strands::{STRANDS_DRAWN, StrandGroom};
use regia_scene::components::InheritedVisibility;
use regia_scene::weather::SceneWind;
use regia_scene::wind_field::{PoseNodeQuery, WindField, WindFieldAdvance, world_affine};
use tracing::{debug_span, warn};

use crate::cloth::cloth_scene_wind;

/// A shape that pushes the hair of one [`HairSim`] out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HairBodyCollider {
    /// The entity the shape rides, such as a head or shoulder joint. `None` rides the hair entity.
    /// The shape is skipped while the entity does not exist.
    pub entity: Option<Entity>,
    /// Origin of the shape in that entity's space.
    pub offset: Vec3,
    /// The shape, from `offset`. A capsule's tail is relative to `offset` too.
    pub shape: ColliderShape,
}

/// Simulates the guides of the groom in this entity's material. A runtime component: scene files
/// do not store it.
#[derive(Component, Clone, Debug, PartialEq)]
#[require(HairSimInstance)]
pub struct HairSim {
    /// Solver settings. An invalid value keeps the last valid settings ([`HairSimInstance::error`]).
    pub params: HairSimParams,
    /// `false` draws the authored shape and frees the solver.
    pub enabled: bool,
    /// Multiplies the wind at the groom, `0` or more.
    pub wind_scale: f32,
    /// Up to [`MAX_HAIR_COLLIDERS`](regia_animation::hair_sim::MAX_HAIR_COLLIDERS) shapes, tested
    /// in order. With more, the hair stops stepping ([`HairSimInstance::error`]).
    pub colliders: Vec<HairBodyCollider>,
}

impl Default for HairSim {
    fn default() -> Self {
        Self {
            params: HairSimParams::default(),
            enabled: true,
            wind_scale: 1.0,
            colliders: Vec::new(),
        }
    }
}

/// What [`HairSimPlugin`] keeps for a [`HairSim`]. Added with it.
#[derive(Component, Debug, Default)]
pub struct HairSimInstance {
    /// This entity's own groom, whose pose the solver drives.
    groom: Option<Arc<StrandGroom>>,
    solver: Option<HairGuideSim>,
    /// The settings last given to the solver, valid or not.
    tried: Option<HairSimParams>,
    settings_error: Option<HairSimError>,
    step_error: Option<HairSimError>,
    wind: Vec3,
    /// Mean of the rest points: where the wind is sampled, in groom space.
    center: Vec3,
    /// The step count and blend of the pose the renderer holds.
    drawn: Option<(u64, f32)>,
}

impl HairSimInstance {
    /// The running solver, for reading positions back. `None` without a groom or while disabled.
    #[must_use]
    pub fn solver(&self) -> Option<&HairGuideSim> {
        self.solver.as_ref()
    }

    /// Why the settings or the last step were refused.
    #[must_use]
    pub fn error(&self) -> Option<&HairSimError> {
        self.settings_error.as_ref().or(self.step_error.as_ref())
    }

    /// The air velocity of the last step, after [`HairSim::wind_scale`], m/s.
    #[must_use]
    pub fn wind(&self) -> Vec3 {
        self.wind
    }

    /// Returns the hair to its rest shape at the entity's next pose.
    pub fn reset(&mut self) {
        if let Some(solver) = &mut self.solver {
            solver.reset();
            self.drawn = None;
        }
    }

    /// Frees the solver and shows the authored shape. The groom stays bound for a later start.
    fn stop(&mut self) {
        if self.solver.take().is_some()
            && let Some(groom) = &self.groom
        {
            groom.clear_pose();
        }
        self.tried = None;
        self.settings_error = None;
        self.step_error = None;
        self.wind = Vec3::ZERO;
        self.drawn = None;
    }
}

/// Present while [`HairSimPlugin`] runs in this world.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HairSimInstalled;

/// Adds the hair systems. See the module page.
#[derive(Clone, Copy, Debug, Default)]
pub struct HairSimPlugin;

impl Plugin for HairSimPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<HairSimInstalled>()
            .add_systems(
                FixedUpdate,
                (bind_hair, simulate_hair)
                    .chain()
                    .after(regia_physics::PhysicsStep)
                    .after(WindFieldAdvance),
            )
            // Binding again here shows a change of settings while no fixed step runs.
            .add_systems(
                PostUpdate,
                (bind_hair, publish_hair)
                    .chain()
                    .after(PostUpdateSet::TransformPropagate),
            );
    }
}

/// Matches each solver to the groom in its entity's material and to its settings.
fn bind_hair(
    mut sims: Query<(&HairSim, &mut HairSimInstance, Option<&mut MeshRenderer>)>,
    mut removed: Query<&mut HairSimInstance, Without<HairSim>>,
) {
    for mut state in &mut removed {
        if state.groom.is_some() {
            state.stop();
            state.groom = None;
        }
    }
    for (sim, mut state, mesh) in &mut sims {
        let attached = mesh.as_ref().and_then(|m| m.material.strands.as_ref());
        let running = attached.filter(|_| sim.enabled && STRANDS_DRAWN);
        let Some(running) = running else {
            if state.tried.is_some() {
                state.stop();
            }
            if attached.is_none() && state.groom.is_some() {
                state.groom = None;
            }
            continue;
        };
        let bound = state.groom.as_ref().is_some_and(|g| Arc::ptr_eq(g, running));
        if bound && state.tried == Some(sim.params) {
            continue;
        }
        let state = &mut *state;
        if !bound {
            let _span = debug_span!("hair_bind").entered();
            state.stop();
            let own = Arc::new(running.fork());
            let rest = own.rest_guides();
            state.center = rest.iter().sum::<Vec3>() / rest.len().max(1) as f32;
            if let Some(mut mesh) = mesh {
                Arc::make_mut(&mut mesh.material).strands = Some(own.clone());
            }
            state.groom = Some(own);
        }
        let Some(groom) = &state.groom else { continue };
        let applied = match &mut state.solver {
            Some(solver) => solver.set_params(sim.params),
            None => HairGuideSim::from_guides(groom.rest_guides(), groom.guide_offsets(), sim.params)
                .map(|solver| state.solver = Some(solver)),
        };
        let error = applied.err();
        if let Some(error) = &error
            && state.settings_error.as_ref() != Some(error)
        {
            warn!(%error, "hair settings refused");
        }
        state.settings_error = error;
        state.tried = Some(sim.params);
    }
}

/// Steps every bound groom. Wind is one sample at the middle of the rest shape: the
/// [`WindField`] when there is one, else the [`SceneWind`], as for cloth.
fn simulate_hair(
    fixed: Res<FixedTime>,
    scene: Option<Res<SceneWind>>,
    field: Option<Res<WindField>>,
    mut sims: Query<(Entity, &HairSim, &mut HairSimInstance)>,
    nodes: PoseNodeQuery,
    mut colliders: Local<Vec<HairCollider>>,
) {
    let dt = fixed.step().as_secs_f32();
    let scene_wind = scene.as_deref().and_then(cloth_scene_wind);
    let frame = field.as_deref().map(|f| f.frame(f.tick));
    for (entity, sim, mut state) in &mut sims {
        let state = &mut *state;
        let Some(solver) = &mut state.solver else {
            continue;
        };
        let _span = debug_span!("hair_sim", points = solver.guide_offsets().last()).entered();
        let root = world_affine(entity, &nodes);
        let wind = match &frame {
            Some(frame) if !frame.off => {
                let at = root.transform_point3(state.center);
                Some(frame.sample(at.to_array()).velocity_vec3()).filter(|v| v.is_finite())
            }
            Some(_) => None,
            None => scene_wind,
        };
        state.wind = match wind {
            Some(w) if sim.wind_scale > 0.0 && sim.wind_scale.is_finite() => w * sim.wind_scale,
            _ => Vec3::ZERO,
        };
        colliders.clear();
        for body in &sim.colliders {
            let ridden = body.entity.unwrap_or(entity);
            if nodes.contains(ridden) {
                colliders.push(HairCollider {
                    transform: world_affine(ridden, &nodes) * Affine3A::from_translation(body.offset),
                    shape: body.shape,
                });
            }
        }
        let input = HairStepInput {
            root,
            wind: state.wind,
            colliders: &colliders,
        };
        let error = solver.step(dt, &input).err();
        if let Some(error) = &error
            && state.step_error.as_ref() != Some(error)
        {
            warn!(%error, ?entity, "hair step refused");
        }
        state.step_error = error;
    }
}

/// Hands the renderer the pose at this frame's time, between the last two fixed steps.
fn publish_hair(
    fixed: Res<FixedTime>,
    mut sims: Query<(&mut HairSimInstance, Option<&InheritedVisibility>)>,
    mut points: Local<Vec<Vec3>>,
) {
    let extra = fixed.overstep_fraction() * fixed.step().as_secs_f32();
    for (mut state, visible) in &mut sims {
        if visible.is_some_and(|v| !v.0) {
            continue;
        }
        let state = &mut *state;
        let (Some(solver), Some(groom)) = (&state.solver, &state.groom) else {
            continue;
        };
        let pose = (solver.steps(), solver.fraction(extra));
        if state.drawn == Some(pose) {
            continue;
        }
        let _span = debug_span!("hair_publish").entered();
        solver.read_local(pose.1, &mut points);
        match groom.set_guides(&points) {
            Ok(()) => state.drawn = Some(pose),
            Err(error) => warn!(%error, "hair pose refused"),
        }
    }
}

#[cfg(all(
    test,
    not(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))
))]
mod tests;

#[cfg(all(test, any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
mod card_only_tests;
