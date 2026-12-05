// SPDX-License-Identifier: MPL-2.0
//! [`FrameRenderer::set_lights_views`]: the extra directional lights, ambient volumes and shader
//! debug view a frame draws (ADR-7211, [`crate::lights_views`]).

use super::FrameRenderer;

impl FrameRenderer {
    /// The extra directional lights, ambient volumes and forward-shader debug view of the following
    /// frames. Lights past [`crate::MAX_EXTRA_DIRECTIONAL`] and volumes past
    /// [`crate::MAX_AMBIENT_VOLUMES`] are dropped. The runtime calls it every frame with
    /// [`crate::ExtractedFrame::lights_views`]; only a change drops the static-screen composite.
    pub fn set_lights_views(&mut self, views: &crate::LightsViews) {
        let packed = views.uniform();
        if packed != self.lights_views {
            self.lights_views = packed;
            self.screen_cache_key = None;
        }
    }

    /// Per extra directional light slot, its travel direction when it gets a shadow cascade set
    /// under a tier cap of `cap` lights (ADR-10214): the first `cap` drawn extra lights that cast.
    pub(super) fn extra_shadow_suns(&self, cap: u32) -> [Option<[f32; 3]>; crate::MAX_EXTRA_DIRECTIONAL] {
        let rows = &self.lights_views.extra_dir;
        let count = (self.lights_views.view_mode[1].max(0.0) as usize).min(crate::MAX_EXTRA_DIRECTIONAL);
        let casts: [bool; crate::MAX_EXTRA_DIRECTIONAL] =
            std::array::from_fn(|slot| rows[2 * slot + 1][3] > 0.5);
        let shadowed = crate::extra_dir_shadows::shadowed_extra_slots(&casts, count, cap);
        std::array::from_fn(|slot| {
            let [x, y, z, _] = rows[2 * slot];
            shadowed[slot].then_some([x, y, z])
        })
    }

    /// The packed lights-and-views rows the next frame uploads.
    #[must_use]
    pub fn lights_views_uniform(&self) -> crate::LightsViewsUniform {
        self.lights_views
    }
}
