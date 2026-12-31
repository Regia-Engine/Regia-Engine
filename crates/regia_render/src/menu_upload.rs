// SPDX-License-Identifier: MPL-2.0
//! Prepare-stage live-menu upload admission (ADR-11293). Call before warming/preparing/drawing
//! the borrowed scene, after extraction. Stable nonzero mesh/material keys must name immutable
//! payloads during a ramp; reset on map replacement, cache eviction or device loss.
use crate::{FrameMesh, FrameScene, PipelineWarmProgress, WarmTier};
use std::collections::HashSet;

/// Limits for new menu-scene payloads; already admitted draws remain visible.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuUploadBudget {
    /// New material plus geometry payload bytes per frame. One oversize draw may land alone.
    pub bytes: u64,
    /// Distinct new meshes per frame, including meshes using already admitted materials.
    pub meshes: u32,
    /// Distinct new materials per frame.
    pub materials: u32,
    /// Pause new admissions after a wall frame longer than this many milliseconds.
    pub backoff_ms: f32,
    /// At most this many consecutive slow frames pause admissions, preventing starvation.
    pub max_backoff_frames: u32,
}
impl Default for MenuUploadBudget {
    fn default() -> Self {
        Self {
            bytes: 48 << 20,
            meshes: 48,
            materials: 48,
            backoff_ms: 60.0,
            max_backoff_frames: 4,
        }
    }
}

/// Last prepare call's admission counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuUploadReport {
    /// Draws held for later frames.
    pub held_draws: usize,
    /// New mesh keys admitted.
    pub meshes: u32,
    /// New material keys admitted.
    pub materials: u32,
    /// Payload bytes admitted (may exceed the byte cap for one oversize draw).
    pub bytes: u64,
    /// A slow frame paused admission.
    pub backed_off: bool,
    /// The menu's pipeline warm has not completed.
    pub waiting_for_warm: bool,
}

/// Per-scene live upload ramp, with no global state and no uploads of its own.
#[derive(Clone, Debug, Default)]
pub struct MenuUploadRamp {
    /// Host-selected limits.
    pub budget: MenuUploadBudget,
    meshes: HashSet<u64>,
    materials: HashSet<u64>,
    backoffs: u32,
    report: MenuUploadReport,
}
impl MenuUploadRamp {
    /// Forgets resident identities on map replacement, cache eviction, or device loss.
    pub fn reset(&mut self) {
        self.meshes.clear();
        self.materials.clear();
        self.backoffs = 0;
        self.report = MenuUploadReport::default();
    }
    /// Marks immutable payload keys the host has independently confirmed resident. Zero keys
    /// are ephemeral and ignored. A warm handoff can seed these without spending live budget.
    pub fn mark_resident(&mut self, mesh_key: u64, material_key: u64) {
        if mesh_key != 0 {
            self.meshes.insert(mesh_key);
        }
        if material_key != 0 {
            self.materials.insert(material_key);
        }
    }
    pub(crate) fn clear_residency(&mut self) {
        self.meshes.clear();
        self.materials.clear();
    }
    /// Counters from the last prepare call. Feed `held_draws == 0` into the host's quality
    /// benchmark readiness only after this scene was actually drawn.
    #[must_use]
    pub fn report(&self) -> MenuUploadReport {
        self.report
    }
    /// Filters the borrowed scene before frame prepare. The caller rebuilds the complete list
    /// next frame. Waits for the queue's Menu tier, if supplied; warm workers and explicit
    /// blocking scopes bypass admission without marking payloads resident on the live renderer.
    /// Zero keys are ephemeral and always charged. Limits of zero pause all new payloads.
    #[tracing::instrument(skip_all, target = "regia_render")]
    pub fn prepare(
        &mut self,
        scene: &mut FrameScene<'_>,
        last_frame_ms: f32,
        warm: Option<&PipelineWarmProgress>,
    ) -> MenuUploadReport {
        self.prepare_ready(
            scene,
            last_frame_ms,
            warm.is_none_or(|p| p.is_tier_ready(WarmTier::Menu)),
        )
    }
    pub(crate) fn prepare_ready(
        &mut self,
        scene: &mut FrameScene<'_>,
        last_frame_ms: f32,
        ready: bool,
    ) -> MenuUploadReport {
        self.report = MenuUploadReport::default();
        if crate::pipeline_warm::in_warm_or_blocking_scope() {
            return self.report;
        }
        self.report.waiting_for_warm = !ready;
        let slow = last_frame_ms.is_finite()
            && last_frame_ms > self.budget.backoff_ms
            && self.backoffs < self.budget.max_backoff_frames;
        self.backoffs = if slow { self.backoffs.saturating_add(1) } else { 0 };
        self.report.backed_off = slow;
        scene.meshes.retain(|draw| self.admit(draw));
        self.report
    }
    fn admit(&mut self, draw: &FrameMesh<'_>) -> bool {
        let mesh_new = draw.mesh_key == 0 || !self.meshes.contains(&draw.mesh_key);
        let material_new = draw.material_key == 0 || !self.materials.contains(&draw.material_key);
        if !mesh_new && !material_new {
            return true;
        }
        let cost = if mesh_new {
            (std::mem::size_of_val(draw.vertices) as u64)
                .saturating_add(std::mem::size_of_val(draw.indices) as u64)
                .saturating_add(std::mem::size_of_val(draw.uv1) as u64)
        } else {
            0
        }
        .saturating_add(if material_new {
            material_bytes(draw.material)
        } else {
            0
        });
        let first = self.report.meshes == 0 && self.report.materials == 0;
        let fits =
            self.budget.bytes > 0 && (first || cost <= self.budget.bytes.saturating_sub(self.report.bytes));
        if self.report.backed_off
            || self.report.waiting_for_warm
            || !fits
            || (mesh_new && self.report.meshes >= self.budget.meshes)
            || (material_new && self.report.materials >= self.budget.materials)
        {
            self.report.held_draws += 1;
            return false;
        }
        if mesh_new {
            self.report.meshes += 1;
            if draw.mesh_key != 0 {
                self.meshes.insert(draw.mesh_key);
            }
        }
        if material_new {
            self.report.materials += 1;
            if draw.material_key != 0 {
                self.materials.insert(draw.material_key);
            }
        }
        self.report.bytes = self.report.bytes.saturating_add(cost);
        true
    }
}

fn material_bytes(m: &crate::LabMaterial) -> u64 {
    let rgba = [
        &m.albedo,
        &m.normal_map,
        &m.occlusion_map,
        &m.emissive_map,
        &m.detail_albedo,
        &m.detail_normal,
        &m.detail_roughness,
        &m.detail_mask,
        &m.height_map,
        &m.curvature_map,
        &m.thin_film_map,
        &m.weathering_mask,
        &m.bent_normal_map,
    ]
    .into_iter()
    .flatten()
    .map(|t| t.rgba.len() as u64)
    .fold(0u64, u64::saturating_add);
    let compressed = m.compressed.as_ref().map_or(0, |maps| {
        [&maps.albedo, &maps.normal, &maps.occlusion, &maps.emissive]
            .into_iter()
            .flatten()
            .flat_map(|c| &c.levels)
            .map(|l| l.len() as u64)
            .fold(0u64, u64::saturating_add)
    });
    let graph = m.surface_graph.as_ref().map_or(0, |g| {
        g.textures
            .iter()
            .flatten()
            .map(|t| t.image.rgba.len() as u64)
            .fold(0u64, u64::saturating_add)
    });
    let height16 = m
        .height_map_16
        .as_ref()
        .map_or(0u64, |h| (h.samples.len() as u64).saturating_mul(2));
    rgba.saturating_add(height16)
        .saturating_add(compressed)
        .saturating_add(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn draw(material: &crate::LabMaterial, mesh: u64, mat: u64) -> FrameMesh<'_> {
        FrameMesh {
            mesh_key: mesh,
            material_key: mat,
            object_key: mesh,
            vertices: &[],
            indices: &[],
            material,
            model: regia_core::math::Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: crate::ShadowCast::All,
            uv1: &[],
            lod_dither: crate::LOD_DITHER_NONE,
            is_static: true,
        }
    }
    fn start(ramp: &mut MenuUploadRamp, slow: bool) {
        ramp.report = MenuUploadReport {
            backed_off: slow,
            ..MenuUploadReport::default()
        };
    }
    #[test]
    fn shared_material_meshes_obey_counts_bytes_and_backoff() {
        let m = crate::LabMaterial::default();
        let mut ramp = MenuUploadRamp {
            budget: MenuUploadBudget {
                meshes: 1,
                ..MenuUploadBudget::default()
            },
            ..MenuUploadRamp::default()
        };
        assert!(ramp.admit(&draw(&m, 1, 1)));
        assert!(!ramp.admit(&draw(&m, 2, 1)));
        start(&mut ramp, true);
        assert!(ramp.admit(&draw(&m, 1, 1)), "resident still draws");
        assert!(
            !ramp.admit(&draw(&m, 2, 1)),
            "new mesh with old material still waits"
        );
        start(&mut ramp, false);
        assert!(ramp.admit(&draw(&m, 2, 1)));
        assert_eq!((ramp.report.meshes, ramp.report.materials), (1, 0));
    }
    #[test]
    fn one_oversize_material_lands_alone_and_reset_forgets_it() {
        let m = crate::LabMaterial {
            albedo: Some(crate::LabTexture {
                width: 4,
                height: 4,
                rgba: vec![0; 64],
            }),
            ..crate::LabMaterial::default()
        };
        let mut ramp = MenuUploadRamp {
            budget: MenuUploadBudget {
                bytes: 8,
                ..MenuUploadBudget::default()
            },
            ..MenuUploadRamp::default()
        };
        assert!(ramp.admit(&draw(&m, 1, 1)));
        assert!(!ramp.admit(&draw(&m, 2, 2)));
        assert_eq!(ramp.report.bytes, 64);
        ramp.reset();
        ramp.budget.bytes = 0;
        assert!(!ramp.admit(&draw(&m, 1, 1)));
    }
    #[test]
    fn geometry_including_indices_spends_budget_even_with_a_shared_material() {
        let m = crate::LabMaterial::default();
        let indices = [0u32; 30];
        let mut ramp = MenuUploadRamp {
            budget: MenuUploadBudget {
                bytes: 128,
                ..MenuUploadBudget::default()
            },
            ..MenuUploadRamp::default()
        };
        let geometry = |key| FrameMesh {
            indices: &indices,
            ..draw(&m, key, 1)
        };
        assert!(ramp.admit(&geometry(1)));
        assert_eq!(ramp.report.bytes, 120);
        assert!(!ramp.admit(&geometry(2)));
        start(&mut ramp, false);
        assert!(ramp.admit(&geometry(2)));
        assert_eq!((ramp.report.bytes, ramp.report.materials), (120, 0));
    }
    #[test]
    fn thin_film_payloads_are_in_the_material_byte_budget() {
        let m = crate::LabMaterial {
            thin_film_map: Some(crate::LabTexture {
                width: 2,
                height: 2,
                rgba: vec![0; 16],
            }),
            ..crate::LabMaterial::default()
        };
        assert_eq!(material_bytes(&m), 16);
    }
}
