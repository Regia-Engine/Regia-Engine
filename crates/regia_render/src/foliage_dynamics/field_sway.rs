// SPDX-License-Identifier: MPL-2.0
//! The wind field driving the legacy `FoliageSway` (spec 141 § 11.1, ADR-14802) and the guard
//! that keeps adopted plants from swaying twice (§ 11.2).
//!
//! **Field-driven sway.** With `foliage.field_drives_sway` on, [`update_field_sway`] samples the
//! field's mean (layers 1-3: the free mean, the boundary-layer profile at the 10 m reference
//! height above the local ground, and the shelter's speed factor) at the view and stores it in
//! [`FoliageFieldSway`]. The frame extraction hands that value to the renderer as the scene wind,
//! so every `FoliageSway` material reads it from graph slot 0 `zw`. The slot is per material, not
//! per instance (ADR-14802), so the field is sampled once per frame at the eye; the sway's own
//! gust term supplies the motion, which is why the field's turbulence and gust fronts are left
//! out. With the setting off (the default) the resource holds `None` and the frame reads the
//! scene wind exactly as before.
//!
//! **No duplicate sway.** [`drop_legacy_sway`] replaces the material of a [`FoliageDynamics`]
//! plant that still carries a sway stage with [`FoliageSway::still`]: the bone palette moves the
//! plant, and a vertex sway on top would bend it a second time.
//!
//! Original code (spec 141 § 11; ADR-14802).

use std::sync::Arc;

use regia_ecs::prelude::*;
use regia_scene::GlobalTransform;
use regia_scene::wind_field::{WIND_REFERENCE_HEIGHT_M, WindField, mean_profile_factor};

use super::tiers::{FoliageDynamics, FoliageDynamicsState};
use crate::runtime::MeshRenderer;
use crate::{Camera, FoliageSway, sanitize_wind};

/// The wind the field hands the legacy sway this frame (`foliage.field_drives_sway`).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct FoliageFieldSway {
    /// The field's mean at [`Self::sampled_at`], m/s on world X and Z, sanitized as
    /// [`crate::FrameRenderer::set_foliage_wind`] does; `None` while the setting is off or the
    /// app has no [`WindField`] (the frame then reads the scene wind).
    pub wind_m_per_s: Option<[f32; 2]>,
    /// Where the field was sampled: the first camera's eye, else the field's focus.
    pub sampled_at: [f32; 3],
    /// The field tick the sample is from.
    pub tick: u64,
}

/// The field's mean wind on world X and Z at `position`'s column: the free mean scaled by the
/// boundary-layer profile at [`WIND_REFERENCE_HEIGHT_M`] above the local ground (1 over open
/// ground, less in a canopy or over rough cells) and by the shelter's speed factor. Zero when the
/// field is off or `position` is not finite.
#[must_use]
pub fn field_mean_wind(field: &WindField, position: [f32; 3]) -> [f32; 2] {
    if field.off || !position.iter().all(|v| v.is_finite()) {
        return [0.0, 0.0];
    }
    let [x, _, z] = position;
    let ground = field.ground_at(x, z);
    let z0 = field.roughness.z0_at(x, z);
    let (canopy_h, canopy_a) = field.canopy_at(x, z);
    let profile = mean_profile_factor(WIND_REFERENCE_HEIGHT_M, z0, canopy_h, canopy_a);
    let (shelter, _) = field.shelter_at([x, ground + WIND_REFERENCE_HEIGHT_M, z]);
    let k = profile * shelter;
    let k = if k.is_finite() { k } else { 0.0 };
    sanitize_wind([field.mean_m_per_s[0] * k, field.mean_m_per_s[1] * k])
}

/// Samples the field for the legacy sway when `foliage.field_drives_sway` is on (spec 141
/// § 11.1). Runs in `PostUpdate` after transform propagation, before the frame extraction.
pub fn update_field_sway(
    state: Option<Res<FoliageDynamicsState>>,
    field: Option<Res<WindField>>,
    cameras: Query<(Entity, &Camera, &GlobalTransform)>,
    mut out: ResMut<FoliageFieldSway>,
) {
    let on = state.as_deref().is_some_and(|s| s.config.field_drives_sway);
    let next = match (on, field.as_deref()) {
        (true, Some(field)) => {
            let at = cameras
                .iter()
                .min_by_key(|(entity, camera, _)| (camera.order, entity.index_u32()))
                .map_or(field.focus_m, |(_, _, gt)| gt.translation().to_array());
            FoliageFieldSway {
                wind_m_per_s: Some(field_mean_wind(field, at)),
                sampled_at: at,
                tick: field.tick,
            }
        }
        _ => FoliageFieldSway::default(),
    };
    if *out != next {
        *out = next;
    }
}

/// The dynamics plants whose material may carry a sway stage: newly adopted, or re-materialed.
type NewOrRematerialed = (
    With<FoliageDynamics>,
    Or<(Added<FoliageDynamics>, Changed<MeshRenderer>)>,
);

/// Removes the vertex sway from the material of every plant the dynamics run time drives (spec
/// 141 § 11.2): the bone palette bends it, so the legacy `FoliageSway` stage would bend it twice.
/// Only plants whose material still carries a sway stage are rewritten.
pub fn drop_legacy_sway(mut plants: Query<&mut MeshRenderer, NewOrRematerialed>) {
    for mut renderer in &mut plants {
        if FoliageSway::of_material(&renderer.material).is_some() {
            let still = FoliageSway::still(&renderer.material);
            renderer.material = Arc::new(still);
        }
    }
}
