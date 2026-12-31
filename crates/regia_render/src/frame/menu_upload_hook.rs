// SPDX-License-Identifier: MPL-2.0
//! Live-menu admission at the common borrowed-scene prepare boundary (ADR-11293).
use super::{FrameRenderer, FrameScene};
use crate::menu_upload::{MenuUploadBudget, MenuUploadRamp, MenuUploadReport};

pub(super) struct MenuUploadState {
    ramp: MenuUploadRamp,
    last_frame_ms: f32,
    warm_ready: bool,
    evictions: (u64, u64),
}
impl FrameRenderer {
    /// Enables/updates the live-menu upload ramp before the next frame's prepare; `None`
    /// disables it. Existing admitted identities survive budget updates. Call once per menu
    /// frame with its previous wall duration and the queue's Menu-tier readiness. Match and
    /// loading frames should disable it. The first new payload may exceed the byte cap alone.
    pub fn configure_menu_uploads(
        &mut self,
        budget: Option<MenuUploadBudget>,
        last_frame_ms: f32,
        warm_ready: bool,
    ) {
        self.menu_upload_set = true;
        let Some(budget) = budget else {
            self.menu_upload = None;
            return;
        };
        let state = self.menu_upload.get_or_insert_with(|| MenuUploadState {
            ramp: MenuUploadRamp::default(),
            last_frame_ms,
            warm_ready,
            evictions: (u64::MAX, u64::MAX),
        });
        state.ramp.budget = budget;
        state.last_frame_ms = last_frame_ms;
        state.warm_ready = warm_ready;
    }
    /// Carries explicit host configuration, including a disable, across a warm handoff.
    pub(super) fn inherit_menu_upload_config(&mut self, other: &Self) {
        if !other.menu_upload_set {
            return;
        }
        match &other.menu_upload {
            Some(state) => {
                self.configure_menu_uploads(Some(state.ramp.budget), state.last_frame_ms, state.warm_ready)
            }
            None => self.configure_menu_uploads(None, 0.0, true),
        }
    }
    /// Last menu prepare counters, or `None` with the ramp disabled.
    #[must_use]
    pub fn menu_upload_report(&self) -> Option<MenuUploadReport> {
        self.menu_upload.as_ref().map(|s| s.ramp.report())
    }
    /// Forgets the menu's admitted keys after a map replacement, device loss, or cache eviction.
    pub fn reset_menu_uploads(&mut self) {
        if let Some(state) = &mut self.menu_upload {
            state.ramp.reset();
        }
    }
    #[tracing::instrument(skip_all)]
    pub(super) fn prepare_menu_uploads<'a>(&mut self, scene: &FrameScene<'a>) -> Option<FrameScene<'a>> {
        if crate::pipeline_warm::in_warm_or_blocking_scope() {
            return None;
        }
        let mut state = self.menu_upload.take()?;
        // Keep admission reservations even if a draw was culled or another budget deferred
        // its upload: repeatedly charging that first candidate would starve the rest. Eviction
        // invalidates reservations; cache-resident payloads then seed the new plan for free.
        let evictions = (
            self.cache_stats.meshes_evicted,
            self.cache_stats.materials_evicted,
        );
        if state.evictions != evictions {
            state.ramp.clear_residency();
            state.evictions = evictions;
        }
        for draw in &scene.meshes {
            let mesh_resident = !self.mesh_needs_upload(draw)
                || self.is_resident_draw(draw)
                || (Self::is_asset_draw(draw) && self.has_geometry(draw));
            state.ramp.mark_resident(
                if mesh_resident { draw.mesh_key } else { 0 },
                if self.materials.contains_key(&draw.material_key) {
                    draw.material_key
                } else {
                    0
                },
            );
        }
        let mut admitted = scene.clone();
        state
            .ramp
            .prepare_ready(&mut admitted, state.last_frame_ms, state.warm_ready);
        self.menu_upload = Some(state);
        Some(admitted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scene_test(mut check: impl FnMut(&FrameScene<'_>)) {
        let frame = crate::pipeline_warm::canonical_frame();
        let scene = frame.frame_scene(0, 32, 32);
        assert!(!scene.meshes.is_empty());
        check(&scene);
    }
    #[test]
    fn prepare_waits_for_warm_backs_off_four_times_then_progresses_and_resets() {
        scene_test(|scene| {
            let mut renderer = FrameRenderer::new();
            let budget = MenuUploadBudget {
                meshes: 1,
                materials: 1,
                ..MenuUploadBudget::default()
            };
            renderer.configure_menu_uploads(Some(budget), 10.0, false);
            let held = renderer.prepare_menu_uploads(scene).expect("enabled");
            assert!(held.meshes.is_empty());
            assert!(renderer.menu_upload_report().expect("report").waiting_for_warm);
            for _ in 0..4 {
                renderer.configure_menu_uploads(Some(budget), 100.0, true);
                assert!(
                    renderer
                        .prepare_menu_uploads(scene)
                        .expect("enabled")
                        .meshes
                        .is_empty()
                );
            }
            renderer.configure_menu_uploads(Some(budget), 100.0, true);
            assert!(
                !renderer
                    .prepare_menu_uploads(scene)
                    .expect("enabled")
                    .meshes
                    .is_empty()
            );
            renderer.configure_menu_uploads(Some(budget), 100.0, true);
            assert!(
                !renderer
                    .prepare_menu_uploads(scene)
                    .expect("enabled")
                    .meshes
                    .is_empty(),
                "an admitted reservation remains valid during backoff"
            );
            renderer.reset_menu_uploads();
            renderer.configure_menu_uploads(Some(budget), 10.0, false);
            assert!(
                renderer
                    .prepare_menu_uploads(scene)
                    .expect("enabled")
                    .meshes
                    .is_empty()
            );
            renderer.configure_menu_uploads(None, 10.0, true);
            assert!(renderer.prepare_menu_uploads(scene).is_none());
        });
    }
    #[test]
    fn a_reserved_but_not_uploaded_draw_does_not_starve_later_candidates() {
        scene_test(|scene| {
            let mut scene = scene.clone();
            let template = scene.meshes[0];
            scene.meshes = (1..=3)
                .map(|key| crate::FrameMesh {
                    mesh_key: key,
                    material_key: key,
                    ..template
                })
                .collect();
            let mut renderer = FrameRenderer::new();
            for held in (0..3).rev() {
                renderer.configure_menu_uploads(
                    Some(MenuUploadBudget {
                        meshes: 1,
                        materials: 1,
                        ..MenuUploadBudget::default()
                    }),
                    10.0,
                    true,
                );
                let admitted = renderer.prepare_menu_uploads(&scene).expect("enabled");
                assert_eq!(admitted.meshes.len(), 3 - held);
            }
        });
    }
    #[test]
    fn warm_handoff_carries_a_standins_explicit_enable_and_disable() {
        scene_test(|scene| {
            let mut worker = FrameRenderer::new();
            worker.configure_menu_uploads(
                Some(MenuUploadBudget {
                    bytes: 0,
                    ..MenuUploadBudget::default()
                }),
                10.0,
                true,
            );
            let mut stand_in = FrameRenderer::new();
            worker.share_installs_with(&mut stand_in);
            assert!(
                stand_in
                    .prepare_menu_uploads(scene)
                    .expect("inherited")
                    .meshes
                    .is_empty()
            );
            stand_in.configure_menu_uploads(None, 10.0, true);
            worker.absorb_stand_in(&mut stand_in);
            assert!(
                worker.menu_upload_report().is_none(),
                "an explicit disable wins on handoff"
            );
            stand_in.configure_menu_uploads(Some(MenuUploadBudget::default()), 10.0, true);
            worker.absorb_stand_in(&mut stand_in);
            assert!(
                !worker
                    .prepare_menu_uploads(scene)
                    .expect("re-enabled")
                    .meshes
                    .is_empty()
            );
        });
    }
    #[test]
    fn warm_scope_bypasses_the_filter_without_spending_the_live_budget() {
        scene_test(|scene| {
            let mut renderer = FrameRenderer::new();
            renderer.configure_menu_uploads(Some(MenuUploadBudget::default()), 100.0, false);
            {
                let _scope = crate::pipeline_warm::blocking_scope();
                assert!(renderer.prepare_menu_uploads(scene).is_none());
            }
            assert!(
                renderer
                    .prepare_menu_uploads(scene)
                    .expect("enabled")
                    .meshes
                    .is_empty()
            );
        });
    }
}

#[cfg(test)]
mod gpu_tests {
    use super::*;
    #[test]
    fn live_render_uploads_one_mesh_per_prepare_until_the_menu_is_resident() {
        let device = crate::device::test_device();
        let frame = crate::pipeline_warm::canonical_frame();
        let mut scene = frame.frame_scene(0, 32, 32);
        scene.directional_shadows = false;
        scene.ibl = false;
        scene.post = None;
        let template = scene.meshes[0];
        scene.meshes = (1..=3)
            .map(|key| crate::FrameMesh {
                mesh_key: 0x12340000 + key,
                material_key: 0x56780000 + key,
                object_key: key,
                ..template
            })
            .collect();
        let mut renderer = FrameRenderer::new();
        let budget = MenuUploadBudget {
            meshes: 1,
            materials: 1,
            ..MenuUploadBudget::default()
        };
        for expected in 1..=3 {
            renderer.configure_menu_uploads(Some(budget), 10.0, true);
            let target = renderer
                .begin_offscreen_live(&device, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("render menu");
            renderer.read_offscreen(&device, target).expect("read menu");
            let report = renderer.menu_upload_report().expect("menu report");
            assert_eq!(report.meshes, 1);
            assert_eq!(report.held_draws, (3 - expected) as usize);
            assert_eq!(renderer.cache_stats.mesh_uploads, expected);
            assert_eq!(renderer.cache_stats.material_uploads, expected);
        }
        renderer.reset_menu_uploads();
        renderer.configure_menu_uploads(
            Some(MenuUploadBudget {
                bytes: 0,
                meshes: 0,
                materials: 0,
                ..budget
            }),
            100.0,
            true,
        );
        let target = renderer
            .begin_offscreen_live(&device, &scene, wgpu::TextureFormat::Rgba8Unorm)
            .expect("resident menu");
        renderer
            .read_offscreen(&device, target)
            .expect("read resident menu");
        let report = renderer.menu_upload_report().expect("report");
        assert_eq!(
            (report.held_draws, report.meshes, report.materials),
            (0, 0, 0),
            "a warm cache bypasses even a zero budget during slow-frame backoff"
        );
        assert!(report.backed_off);
        assert_eq!(renderer.cache_stats.mesh_uploads, 3);
    }
}
