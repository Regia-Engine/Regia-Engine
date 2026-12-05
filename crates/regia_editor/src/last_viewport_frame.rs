// SPDX-License-Identifier: MPL-2.0
//! The main viewport's last presented perspective frame, kept as a GPU texture handle for the
//! project thumbnail (ADR-8886, amending ADR-8190 (4)).
//!
//! ADR-8190 rendered the thumbnail at every exit through the screenshot renderer slot, a renderer
//! of its own that built every pipeline again: on a Windows RTX 3080 Ti that held the exit for
//! 3.6-16.5 s. The main viewport's GPU pane path
//! (ADR-1555) already leaves its finished picture in the renderer's LDR target each frame, so the
//! viewport notes the handle here ([`note`]: no copy, no GPU work) and the thumbnail reads that
//! one texture back ([`read`]: one copy and one wait, no pipeline). The picture is what the pane
//! last showed under its game look, without the egui overlays (grid lines, icons, gizmo and labels
//! are painted by egui on top; a chip's backdrop blur, ADR-7593, is in the texture).
//!
//! Only a Lit perspective pane of the main viewport is noted: a debug view (wireframe, buffers) or
//! an orthographic pane is not a picture of the project. The CPU pane path
//! (`REGIA_EDITOR_PANE_PATH=cpu`) notes no thumbnail, so its thumbnail falls back to the render.
//! Generic window presentation is tracked separately by [`begin_presentation`] and [`take_presentation`].

use regia_ecs::prelude::*;
use regia_render::{OffscreenTarget, RenderDevice};

/// The last noted frame: the target and the device it lives on.
#[derive(Resource, Clone)]
pub struct LastViewportFrame {
    /// The renderer's LDR target (sRGB-encoded RGBA8) holding the last presented picture.
    pub target: OffscreenTarget,
    /// [`RenderDevice::device_id`] of the device the target was made on.
    pub device_id: u64,
}

/// Notes `target` as the main viewport's last presented perspective frame on `device`.
pub fn note(world: &mut World, device: &RenderDevice, target: &OffscreenTarget) {
    world.insert_resource(LastViewportFrame {
        target: target.clone(),
        device_id: device.device_id(),
    });
}

/// Whether a viewport frame was presented since the last [`clear`].
#[must_use]
pub fn presented(world: &World) -> bool {
    world.contains_resource::<LastViewportFrame>()
}

/// Forgets the last frame (its texture is freed with the handle). The exit calls it before the
/// device goes.
pub fn clear(world: &mut World) {
    world.remove_resource::<LastViewportFrame>();
}

/// The last presented frame read back as `(width, height, rgba)`, when one was noted on `device`.
///
/// # Errors
///
/// The readback failed (the device was lost, or mapping failed).
pub fn read(world: &World, device: &RenderDevice) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
    let Some(frame) = world
        .get_resource::<LastViewportFrame>()
        .filter(|frame| frame.device_id == device.device_id())
    else {
        return Ok(None);
    };
    let _span = tracing::info_span!(
        target: "regia_editor",
        "last_viewport_frame_read",
        width = frame.target.width,
        height = frame.target.height
    )
    .entered();
    let (width, height) = (frame.target.width, frame.target.height);
    let rgba = regia_render::read_rgba8(
        &device.device,
        &device.queue,
        &frame.target.texture,
        width,
        height,
    )
    .map_err(|err| format!("viewport frame readback: {err}"))?;
    Ok(Some((width, height, rgba)))
}

/// Starts an editor-window UI pass, discarding any picture from an unpresented prior pass.
///
/// The flag belongs to the UI context, so panes drawing edit, play or client worlds
/// all contribute to the same window pass (ADR-10971). Reset at each egui pass.
pub fn begin_presentation(ctx: &egui::Context) {
    ctx.data_mut(|data| *data.get_temp_mut_or_default::<bool>(presentation_id()) = false);
}

/// Notes an actual pane image painted into the current UI pass (not a placeholder).
pub(crate) fn note_presentation(ctx: &egui::Context) {
    ctx.data_mut(|data| *data.get_temp_mut_or_default::<bool>(presentation_id()) = true);
}

/// Consumes the window pass's picture flag, independently of thumbnail eligibility.
///
/// Snapshot before another window runs its pass. Record the boot mark from this
/// snapshot only after the corresponding surface was actually presented.
#[must_use]
pub fn take_presentation(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| std::mem::take(data.get_temp_mut_or_default::<bool>(presentation_id())))
}

fn presentation_id() -> egui::Id {
    egui::Id::new("regia_editor_viewport_presentation")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_presentation_needs_a_picture_in_the_presented_pass() {
        let ctx = egui::Context::default();
        assert!(
            !take_presentation(&ctx),
            "chrome or a placeholder is not a viewport picture"
        );
        note_presentation(&ctx);
        begin_presentation(&ctx);
        assert!(
            !take_presentation(&ctx),
            "an unpresented pass cannot leak into the next pass"
        );
        note_presentation(&ctx);
        note_presentation(&ctx);
        assert!(
            take_presentation(&ctx),
            "multiple panes still produce one presentation edge"
        );
        assert!(!take_presentation(&ctx), "the presentation edge is consumed once");
    }

    #[test]
    fn each_window_keeps_its_own_presentation_snapshot() {
        let ctx = egui::Context::default();
        begin_presentation(&ctx);
        let root = take_presentation(&ctx);
        begin_presentation(&ctx);
        note_presentation(&ctx);
        let floated = take_presentation(&ctx);
        begin_presentation(&ctx);
        let other_window = take_presentation(&ctx);
        assert!(!root, "a floated pane cannot supply the root's snapshot");
        assert!(floated, "a floated pane supplies its own snapshot");
        assert!(
            !other_window,
            "a prior window cannot supply the next one's snapshot"
        );
    }

    #[test]
    fn viewport_presentation_does_not_require_a_thumbnail_or_a_particular_world() {
        let ctx = egui::Context::default();
        let edit_world = World::new();
        let play_world = World::new();
        begin_presentation(&ctx);
        // A pane in either world notes the UI context, not a world resource.
        note_presentation(&ctx);
        assert!(take_presentation(&ctx));
        assert!(!presented(&edit_world));
        assert!(!presented(&play_world));
        let other_ctx = egui::Context::default();
        note_presentation(&other_ctx);
        assert!(
            !take_presentation(&ctx),
            "another UI context cannot supply this pass's picture"
        );
        assert!(take_presentation(&other_ctx));
    }
}
