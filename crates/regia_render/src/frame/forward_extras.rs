// SPDX-License-Identifier: MPL-2.0
//! The frame renderer's per-frame forward variants (ADR-10767, [`crate::forward_variants`]).
//!
//! Each frame picks the forward blocks its features use from the same values the frame uniform
//! carries (the lights-and-views row, the packed mesh-occluder block, the baked volume), so a block
//! left out is one whose uniform test is false in that frame. The per-object forward sets and the
//! GPU-driven colour pipelines are keyed by the pick, and so is every other forward family
//! ([`PipelineKey::for_family`], ADR-10861).

use super::*;
use crate::forward_variants::AdrenoEntries;
use crate::{ForwardExtras, ForwardFamily, ForwardVariantMode, ForwardVariantsReport, FrameExtrasInputs};

/// Whether a packed mesh-occluder block reaches the far band (`header.z` blobs, or a near
/// occluder fading into one): the shader's far-band terms are exact zeros otherwise.
pub(super) fn far_band_of(block: &crate::MeshOccluderBlock) -> bool {
    block.header[2] > 0.5 || block.near_fade.iter().flatten().any(|fade| *fade != 0.0)
}

/// The blocks a keyed set's `lab transmit add (depth)` pipeline composes, and those it drops on top
/// of the set's own (`fs_transmit_add` is the largest entry): on Adreno, for a per-frame set
/// (`composed` not [`ForwardExtras::ALL`]), the fit of that entry; elsewhere the set itself.
pub(super) fn transmit_extras(composed: ForwardExtras) -> (ForwardExtras, ForwardExtras) {
    if crate::shader_workarounds::sun_shadow_pcf_only() && composed != ForwardExtras::ALL {
        crate::forward_variants::fit_adreno(composed, AdrenoEntries::TransmitAdd)
    } else {
        (composed, ForwardExtras::NONE)
    }
}

impl PipelineKey {
    /// This key for `family`'s pipelines: the full studio module (the families are not on that
    /// axis, ADR-2308) and the frame's per-frame blocks as `family` composes them
    /// ([`crate::family_extras`]: the same set, fitted under the Adreno ceiling of the family's
    /// own entries; ADR-10861).
    pub(super) fn for_family(self, family: ForwardFamily) -> Self {
        Self {
            extras: crate::family_extras(self.extras, family).0,
            ..self.full_studio()
        }
    }
}

impl FrameRenderer {
    /// How this renderer composes the forward shader's per-frame blocks: the process's mode
    /// ([`crate::forward_variants::forward_variant_mode`]: per frame, full with
    /// `REGIA_FORWARD_VARIANTS=0`) unless [`Self::set_forward_variant_mode`] set one.
    #[must_use]
    pub fn forward_variant_mode(&self) -> ForwardVariantMode {
        self.forward_variant_override
            .unwrap_or_else(crate::forward_variants::forward_variant_mode)
    }

    /// Sets this renderer's forward variant mode (`None`: follow the process). The pixels are the
    /// same either way (`tests/forward_variants.rs`); [`ForwardVariantMode::PerFrame`] builds
    /// smaller forward pipelines, one set per combination of blocks the frames use.
    pub fn set_forward_variant_mode(&mut self, mode: Option<ForwardVariantMode>) {
        self.forward_variant_override = mode;
    }

    /// The `view_mode` row the frame uniform uploads: a reflection-probe face shows the lit scene,
    /// so its debug view (`.x`) and `.w` are 0 while `.y` and `.z` stay. The forward pick reads the
    /// same row, so a face never keeps a block its uniform turns off (ADR-10767 point 2).
    pub(super) fn uploaded_view_mode(&self) -> [f32; 4] {
        let stored = self.lights_views.view_mode;
        if self.capturing_probe {
            [0.0, stored[1], stored[2], 0.0]
        } else {
            stored
        }
    }

    /// The blocks the renderer's current state uses (`baked_lit`: the baked volume lights the
    /// frame; `pane_trace`: reflection occlusion is on).
    fn forward_extras_used_with(&self, baked_lit: bool, pane_trace: bool) -> ForwardExtras {
        crate::frame_extras(&FrameExtrasInputs {
            view_mode: self.uploaded_view_mode(),
            far_band: far_band_of(&self.mesh_occluder_block),
            mesh_occluders: self.mesh_occluder_block.header[0] > 0.5,
            baked_volume: baked_lit && self.baked_gi.shading_buffers().is_some(),
            pane_trace,
        })
        .with(ForwardExtras::CARD_MAPS, self.forward_card_maps)
    }

    /// The blocks the renderer's current state uses (`baked_lit`: the baked volume lights the
    /// frame), using the last frame's reflection-occlusion bit (`false` before any frame).
    fn forward_extras_used(&self, baked_lit: bool) -> ForwardExtras {
        self.forward_extras_used_with(baked_lit, self.forward_pane_trace.unwrap_or(false))
    }

    /// The blocks a keyed forward pipeline composes for a frame using `used`. On Adreno a set
    /// past the measured link ceiling drops blocks, reported (`forward_variants::fit_adreno`).
    fn keyed_forward_extras(&self, used: ForwardExtras) -> ForwardExtras {
        match self.forward_variant_mode() {
            ForwardVariantMode::PerFrame if crate::shader_workarounds::sun_shadow_pcf_only() => {
                crate::forward_variants::fit_adreno(used, AdrenoEntries::Main).0
            }
            ForwardVariantMode::PerFrame => used,
            ForwardVariantMode::Full => ForwardExtras::ALL,
        }
    }

    /// The frame's pick (recorded for [`Self::forward_variants_report`]), including mapped cards
    /// and either temporal resolve's stochastic hair coverage.
    #[tracing::instrument(skip_all)]
    pub(super) fn select_forward_extras(
        &mut self,
        baked_lit: bool,
        scene: &FrameScene<'_>,
        taau: bool,
    ) -> ForwardExtras {
        let card_temporal = crate::hair::cards::temporal_frame(taau, scene.post, scene.quality.shadow_debug);
        self.forward_card_maps = scene.meshes.iter().any(|mesh| {
            mesh.material.hair.enabled && (mesh.material.card_maps.flags() != 0 || card_temporal)
        });
        self.select_forward_extras_with(baked_lit, scene.quality.reflection_occlusion)
    }

    /// The pick from the current card-map state; `pane_trace`: the frame has reflection occlusion
    /// on (its panes trace their reflection).
    fn select_forward_extras_with(&mut self, baked_lit: bool, pane_trace: bool) -> ForwardExtras {
        self.forward_pane_trace = Some(pane_trace);
        let used = self.forward_extras_used_with(baked_lit, pane_trace);
        let composed = self.keyed_forward_extras(used);
        self.forward_extras_last = (used, composed);
        composed
    }

    /// What the next frame would compose from the current state, for warms that build its
    /// pipelines ahead of it.
    pub(super) fn forward_extras_next(&self) -> ForwardExtras {
        self.keyed_forward_extras(self.forward_extras_used(self.baked_gi.shading_buffers().is_some()))
    }

    /// Every per-frame block set the next frame may compose from the current state, for prewarms
    /// that may run before the first frame has reported `scene.quality.reflection_occlusion`.
    /// Once a frame has rendered (`forward_pane_trace` is `Some`), returns only that frame's
    /// reflection-occlusion state; before any frame, derives both `false` and `true` through the
    /// same selection path as [`Self::select_forward_extras`] and deduplicates them.
    pub(super) fn prewarm_forward_extras(&self) -> Vec<ForwardExtras> {
        let baked_lit = self.baked_gi.shading_buffers().is_some();
        let pane_values: &[bool] = match self.forward_pane_trace {
            Some(true) => &[true],
            Some(false) => &[false],
            None => &[false, true],
        };
        let mut out = Vec::with_capacity(pane_values.len());
        for &pane_trace in pane_values {
            let composed = self.keyed_forward_extras(self.forward_extras_used_with(baked_lit, pane_trace));
            if !out.contains(&composed) {
                out.push(composed);
            }
        }
        out
    }

    /// The per-frame forward variants: the mode, the last frame's blocks and the forward
    /// pipelines built per block set (`render.forward_variants`).
    #[must_use]
    pub fn forward_variants_report(&self) -> ForwardVariantsReport {
        let sets_by_extras = self.pipes.as_ref().map_or_else(Vec::new, |pipes| {
            crate::forward_variants::count_by_extras(pipes.sets.keys().map(|key| key.extras))
        });
        ForwardVariantsReport {
            mode: self.forward_variant_mode(),
            used: self.forward_extras_last.0,
            composed: self.forward_extras_last.1,
            dropped: self.forward_extras_last.0.without(self.forward_extras_last.1),
            transmit_dropped: transmit_extras(self.forward_extras_last.1).1,
            sets_by_extras,
            gpu_color_by_extras: self.culler.color_pipelines_by_extras(),
            families: ForwardFamily::EVERY
                .iter()
                .map(|family| {
                    let (composed, dropped) = crate::family_extras(self.forward_extras_last.1, *family);
                    (*family, composed, dropped)
                })
                .collect(),
            trimmed_modules: crate::forward_variants::trimmed_modules(),
        }
    }
}

#[cfg(test)]
mod probe_capture_selection {
    use super::super::FrameRenderer;
    use crate::ForwardExtras;

    /// ADR-10767 point 2: a frame's blocks come from the `view_mode` the frame uniform uploads.
    /// A reflection-probe face uploads `view_mode.x = 0` (and `.w = 0`) so the face shows the lit
    /// world (`frame_uniforms`), while `.y` and `.z` stay. Selecting the stored debug-view code
    /// keeps a block the face does not run. On Adreno that unused block can push the set over
    /// `ADRENO_LINKED_MAIN`, and the fit then drops extra lights the face's uniform still uses
    /// (ADR-10767 deltas: occluders + extra lights sit under the main ceiling; adding the debug
    /// views puts them over it, and extra lights leave before debug views).
    #[test]
    fn a_probe_face_does_not_select_the_debug_view_the_uniform_turns_off() {
        let mut renderer = FrameRenderer::new();
        renderer.lights_views.view_mode = [4.0, 1.0, 0.0, 0.0];
        let host = renderer.forward_extras_used(false);
        assert_eq!(
            host,
            ForwardExtras::DEBUG_VIEWS.union(ForwardExtras::EXTRA_LIGHTS),
            "the host frame uploads the stored view mode"
        );
        renderer.capturing_probe = true;
        let face = renderer.forward_extras_used(false);
        assert_eq!(
            face,
            ForwardExtras::EXTRA_LIGHTS,
            "probe capture uploads view_mode.x = 0, so DEBUG_VIEWS is off and EXTRA_LIGHTS stays; \
             got {face:?}"
        );
    }

    #[test]
    fn prewarm_forward_extras_covers_both_pane_trace_states_before_first_frame() {
        let mut renderer = FrameRenderer::new();
        renderer.set_forward_variant_mode(Some(crate::ForwardVariantMode::PerFrame));
        assert_eq!(
            renderer.prewarm_forward_extras(),
            vec![ForwardExtras::NONE, ForwardExtras::PANE_TRACE],
            "before the first frame, prewarm covers both reflection_occlusion states"
        );

        let drawn = renderer.select_forward_extras_with(false, true);
        assert_eq!(drawn, ForwardExtras::PANE_TRACE);
        assert_eq!(
            renderer.prewarm_forward_extras(),
            vec![ForwardExtras::PANE_TRACE],
            "after a frame with reflection_occlusion on, prewarm narrows to its state"
        );

        let drawn = renderer.select_forward_extras_with(false, false);
        assert_eq!(drawn, ForwardExtras::NONE);
        assert_eq!(
            renderer.prewarm_forward_extras(),
            vec![ForwardExtras::NONE],
            "after a frame with reflection_occlusion off, prewarm narrows to its state"
        );

        let mut full = FrameRenderer::new();
        full.set_forward_variant_mode(Some(crate::ForwardVariantMode::Full));
        assert_eq!(
            full.prewarm_forward_extras(),
            vec![ForwardExtras::ALL],
            "full mode deduplicates both pane-trace states to ALL"
        );
    }
}

#[cfg(test)]
mod card_map_variants {
    use super::*;

    #[test]
    fn card_math_is_an_explicit_block_in_small_forward_variants() {
        let mut renderer = FrameRenderer::new();
        renderer.set_forward_variant_mode(Some(ForwardVariantMode::PerFrame));
        assert!(!renderer.forward_extras_next().contains(ForwardExtras::CARD_MAPS));
        renderer.forward_card_maps = true;
        assert!(renderer.forward_extras_next().contains(ForwardExtras::CARD_MAPS));
        renderer.forward_card_maps = false;
        assert!(!renderer.forward_extras_next().contains(ForwardExtras::CARD_MAPS));
    }
}
