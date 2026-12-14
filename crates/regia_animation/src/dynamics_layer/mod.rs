// SPDX-License-Identifier: MPL-2.0
//! Animation dynamics layer for secondary motion (tails, antennas, ropes, chains, hinged flaps,
//! doors, and falling props) built directly on `regia_phys_core` (ADR-14316).
//!
//! Specification: `docs/specs/17-animation.md` § 5.12.
//!
//! Each enabled dynamics layer in an [`AnimLayerStack`] (or on a rig's [`DynamicsLayers`]
//! component) owns one independent `regia_phys_core::World` stepped deterministically in
//! `Mode::Strict` at its own fixed `1 / step_hz` rate. Disabled layers own no physics world and
//! incur zero evaluation cost.
//!
//! In the runtime pose pipeline (`systems::apply_animation`), [`DynamicsLayers`] runs right after
//! the ragdoll blend ([`crate::PhysicsPoseBlend`]) and before foot placement, gait rig, eye gaze,
//! rig drivers, and [`crate::SpringBones`] (which remain intact).

pub mod bake;
pub mod shape_guess;
pub mod sim;
pub mod types;

use regia_ecs::prelude::*;

use crate::pose::Pose;
use crate::skeleton::Skeleton;

pub use bake::{
    AnimLayer, AnimLayerKind, AnimLayerStack, BakeResult, DynamicsLayer, KeyframeLayer,
    clip_canonical_key_bytes, clip_canonical_key_hash,
};
pub use shape_guess::{
    build_articulation_from_chain, extend_articulation_chain, guess_link_shape, strict_rig_transforms,
    strict_sample_clip, validate_fk_chain,
};
pub use sim::{DynamicsWorldState, preview_gizmos};
pub use types::{
    ArticulationLinkSpec, ArticulationSpec, AxisMotion, BakeOptions, DYNAMICS_LAYER_ERROR_CODES,
    DynamicsBodyKind, DynamicsBodyProps, DynamicsBodyRef, DynamicsBodySpec, DynamicsGizmo, DynamicsJointSpec,
    DynamicsLayerError, DynamicsLayerSettings, DynamicsLayerSpec, DynamicsShape, DynamicsSwingType,
    DynamicsWindSpec, FlattenMode, JointAxisLimits, JointDriveConfig, LayerBlendMode, LocalFrame,
};

/// Runtime ECS component attaching one or more independent dynamics layers to an animated rig.
///
/// Evaluated in `PostUpdateSet::AnimationApply` immediately after [`crate::PhysicsPoseBlend`]
/// (ragdoll blend) and before foot placement, gait rig, eye gaze, rig drivers, and
/// [`crate::SpringBones`]. Disabled layers own no physics world and cost nothing.
#[derive(Component, Clone, Debug, Default)]
pub struct DynamicsLayers {
    /// Ordered dynamics layers applied bottom to top over the animated/ragdoll pose.
    pub layers: Vec<AnimLayer>,
}

impl DynamicsLayers {
    /// Create an empty component with no layers.
    #[must_use]
    pub fn new() -> Self {
        Self { layers: Vec::new() }
    }

    /// Add a dynamics layer to this rig and return its index.
    pub fn push_dynamics(&mut self, name: impl Into<String>, spec: DynamicsLayerSpec) -> usize {
        let idx = self.layers.len();
        self.layers.push(AnimLayer::dynamics(name, spec));
        idx
    }

    /// True if at least one dynamics layer in this component is currently enabled.
    #[must_use]
    pub fn has_enabled(&self) -> bool {
        self.layers.iter().any(|l| l.enabled && l.is_dynamics())
    }

    /// Enable or disable layer `index`. Disabling drops the layer's physics world immediately.
    pub fn set_enabled(&mut self, index: usize, enabled: bool) -> Result<(), DynamicsLayerError> {
        let Some(layer) = self.layers.get_mut(index) else {
            return Err(DynamicsLayerError::new(
                "unknown_layer",
                format!("no dynamics layer at index {index}"),
            ));
        };
        layer.set_enabled(enabled);
        Ok(())
    }

    /// Reset all active physics worlds on this rig.
    pub fn reset_worlds(&mut self) {
        for layer in &mut self.layers {
            if let AnimLayerKind::Dynamics(d) = &mut layer.kind {
                d.reset_world();
            }
        }
    }

    /// Step every enabled dynamics layer in order over `delta_secs`, updating `pose` in place.
    ///
    /// Disabled layers drop any existing world and perform no work.
    pub fn apply(&mut self, skeleton: &Skeleton, pose: &mut Pose, delta_secs: f32) {
        let _span = tracing::debug_span!("dynamics_layers_apply").entered();
        for layer in &mut self.layers {
            let enabled = layer.enabled;
            let weight = layer.weight;
            let mode = layer.blend_mode;
            if let AnimLayerKind::Dynamics(dyn_layer) = &mut layer.kind
                && let Err(err) = dyn_layer.step_runtime(enabled, weight, mode, skeleton, pose, delta_secs)
            {
                tracing::warn!(
                    target: "regia_animation",
                    layer = %layer.name,
                    error = %err,
                    "dynamics layer step skipped"
                );
            }
        }
    }
}
