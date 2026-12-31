// SPDX-License-Identifier: MPL-2.0
//! Gaussian splat rendering on the engine's wgpu device (ADR-15477).
mod math;
pub use math::{ProjectedSplat, SplatView, project, render_reference, sh_color};
pub(crate) mod gpu;
pub use gpu::{GpuSplatRenderer, SplatGpuStats};

use regia_app::prelude::{Resource, bevy_ecs};
use regia_asset::gaussian_splats::SplatAsset;
use std::sync::Arc;

/// Runtime-only splat quality, separate from saved render profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplatSettings {
    /// Explicit override; `None` enables desktop profiles and disables Mobile profiles.
    pub enabled: Option<bool>,
    /// Maximum admitted records, selected in stable asset order; zero disables rendering.
    pub max_splats: u32,
}
impl Default for SplatSettings {
    fn default() -> Self {
        Self {
            enabled: None,
            max_splats: 100_000,
        }
    }
}
impl SplatSettings {
    /// Resolves the default against the selected profile's mobile shader tier.
    #[must_use]
    pub fn enabled_for_mobile(self, mobile: bool) -> bool {
        self.enabled.unwrap_or(!mobile) && self.max_splats > 0
    }
}
/// A resident world-space capture and its runtime quality settings.
#[derive(Resource, Debug, Clone, Default)]
pub struct SplatScene {
    /// Immutable capture; `None` clears the render path.
    pub asset: Option<Arc<SplatAsset>>,
    /// Count budget and profile override.
    pub settings: SplatSettings,
}
impl crate::FrameRenderer {
    /// Installs world-space splats and invalidates held-frame history when they change.
    pub fn set_gaussian_splats(&mut self, scene: SplatScene) {
        let same_asset = match (&self.splat_scene.asset, &scene.asset) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_asset || self.splat_scene.settings != scene.settings {
            self.camera_cut();
        }
        self.splat_scene = scene;
    }
    /// Last completed sort/raster GPU timings and the admitted record count.
    #[must_use]
    pub fn gaussian_splat_stats(&self) -> SplatGpuStats {
        self.gaussian_splats.stats()
    }
}
