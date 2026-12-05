// SPDX-License-Identifier: MPL-2.0
//! Kept egui textures for viewport pane pictures and their grid/outline stamps (ADR-10809).
//!
//! A pane used to call `egui::Context::load_texture` every draw, which allocates a new texture id
//! and, for the GPU path's stamp, a new full-pane transparent `ColorImage` (8,294,400 bytes at
//! 1920 x 1080) that was uploaded again every frame. This module keeps one texture per name and
//! egui context, and for stamps it reuses the pixel buffer and skips the upload when the stamped
//! pixels equal the last upload, as they do in an idle editor. A changed texture is sent whole
//! (`TextureHandle::set`), as before, so a renderer that never saw it (an offscreen capture's own
//! renderer) can always take it.
//!
//! A texture not drawn for more than `KEEP_FRAMES` pane frames is dropped (a closed instance
//! panel's pane, a finished capture's context). The pane clock advances by the egui frame delta
//! while one context keeps drawing and by one when another context draws, so a capture's
//! short-lived context, whose frame counter never moves again, ages out on the window's frames
//! (ADR-10865).

use std::collections::HashMap;
use std::sync::Arc;

use regia_ecs::prelude::*;

/// Pane frames a kept texture survives without being drawn (a closed instance panel's pane).
const KEEP_FRAMES: u64 = 600;

/// One kept texture.
struct Kept {
    /// The egui context the texture lives in; another context gets its own texture.
    ctx: egui::Context,
    handle: egui::TextureHandle,
    /// The last uploaded stamp (stamps only), for the unchanged check.
    last: Option<Arc<egui::ColorImage>>,
    /// A pixel buffer of the right size to stamp into next time.
    spare: Option<egui::ColorImage>,
    /// The pane clock when this texture was last drawn.
    used: u64,
}

/// The kept pane textures, by texture name (one per egui context), and their counters.
#[derive(Resource, Default)]
pub struct PaneStamps {
    kept: HashMap<String, Vec<Kept>>,
    /// The pane clock (see the module docs).
    clock: u64,
    /// The context and egui frame of the last draw, which the clock advances from.
    last_draw: Option<(egui::Context, u64)>,
    uploads: u64,
    created: u64,
    unchanged: u64,
}

impl PaneStamps {
    /// Texture uploads (new or updated pixels) so far. An unchanged stamp adds none.
    #[must_use]
    pub fn uploads(&self) -> u64 {
        self.uploads
    }

    /// Textures created (rather than updated in place) so far.
    #[must_use]
    pub fn created(&self) -> u64 {
        self.created
    }

    /// Stamps shown without an upload because their pixels matched the last upload.
    #[must_use]
    pub fn unchanged(&self) -> u64 {
        self.unchanged
    }

    /// Textures kept now, over every name and egui context.
    #[must_use]
    pub fn live(&self) -> usize {
        self.kept.values().map(Vec::len).sum()
    }

    /// Advances the pane clock to a draw in `ctx` at egui frame `frame`; `true` when it moved.
    fn tick(&mut self, ctx: &egui::Context, frame: u64) -> bool {
        let step = match &self.last_draw {
            Some((last_ctx, last_frame)) if last_ctx == ctx => frame.saturating_sub(*last_frame),
            Some(_) => 1,
            None => 0,
        };
        if let Some((last_ctx, last_frame)) = &mut self.last_draw
            && last_ctx == ctx
        {
            *last_frame = frame;
        } else {
            self.last_draw = Some((ctx.clone(), frame));
        }
        self.clock = self.clock.saturating_add(step);
        step > 0
    }

    /// Drops the textures not drawn for `KEEP_FRAMES` pane frames. [`show`] runs it after the
    /// draw stamped its own texture, at most once per frame of a context.
    fn evict(&mut self) {
        let clock = self.clock;
        self.kept.retain(|_, kept| {
            kept.retain(|kept| kept.used.saturating_add(KEEP_FRAMES) >= clock);
            !kept.is_empty()
        });
    }
}

/// A transparent image of `size` to stamp into: a buffer kept for `name` when one has that size,
/// else a new one.
pub fn blank(world: &mut World, name: &str, size: [usize; 2]) -> egui::ColorImage {
    let spare = world.get_resource_mut::<PaneStamps>().and_then(|mut stamps| {
        stamps.kept.get_mut(name).and_then(|kept| {
            kept.iter_mut()
                .find(|kept| kept.spare.as_ref().is_some_and(|spare| spare.size == size))
                .and_then(|kept| kept.spare.take())
        })
    });
    match spare {
        Some(mut image) => {
            image.pixels.fill(egui::Color32::TRANSPARENT);
            image
        }
        None => egui::ColorImage::filled(size, egui::Color32::TRANSPARENT),
    }
}

/// Shows `image` as texture `name` in `ctx` and returns its id. `stamp` keeps a copy of the
/// upload and skips the next upload while the pixels stay the same (the buffer is kept for
/// [`blank`]); a picture (`stamp` false) is uploaded every call into the same texture.
pub fn show(
    ctx: &egui::Context,
    world: &mut World,
    name: &str,
    image: egui::ColorImage,
    stamp: bool,
) -> egui::TextureId {
    let mut stamps = world.get_resource_or_insert_with(PaneStamps::default);
    let stamps = &mut *stamps;
    let moved = stamps.tick(ctx, ctx.cumulative_frame_nr());
    let id = show_kept(stamps, ctx, name, image, stamp);
    if moved {
        stamps.evict();
    }
    id
}

/// [`show`] after the clock moved: updates or creates the texture of `name` in `ctx`.
fn show_kept(
    stamps: &mut PaneStamps,
    ctx: &egui::Context,
    name: &str,
    image: egui::ColorImage,
    stamp: bool,
) -> egui::TextureId {
    let clock = stamps.clock;
    if let Some(kept) = stamps
        .kept
        .get_mut(name)
        .and_then(|kept| kept.iter_mut().find(|kept| kept.ctx == *ctx))
    {
        kept.used = clock;
        let unchanged = stamp
            && kept
                .last
                .as_ref()
                .is_some_and(|last| last.size == image.size && last.pixels == image.pixels);
        if unchanged {
            kept.spare = Some(image);
            stamps.unchanged += 1;
            return kept.handle.id();
        }
        stamps.uploads += 1;
        if stamp {
            let image = Arc::new(image);
            kept.handle.set(Arc::clone(&image), egui::TextureOptions::LINEAR);
            kept.last = Some(image);
        } else {
            kept.handle.set(image, egui::TextureOptions::LINEAR);
            kept.last = None;
        }
        return kept.handle.id();
    }
    stamps.uploads += 1;
    stamps.created += 1;
    let (handle, last) = if stamp {
        let image = Arc::new(image);
        (
            ctx.load_texture(name, Arc::clone(&image), egui::TextureOptions::LINEAR),
            Some(image),
        )
    } else {
        (ctx.load_texture(name, image, egui::TextureOptions::LINEAR), None)
    };
    let id = handle.id();
    stamps.kept.entry(name.to_owned()).or_default().push(Kept {
        ctx: ctx.clone(),
        handle,
        last,
        spare: None,
        used: clock,
    });
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamped(world: &mut World, name: &str, size: [usize; 2], mark: usize) -> egui::ColorImage {
        let mut image = blank(world, name, size);
        image.pixels[mark] = egui::Color32::WHITE;
        image
    }

    /// An unchanged stamp is neither allocated nor uploaded again; a changed one updates the same
    /// texture; a resize makes a new buffer, not a new texture.
    #[test]
    fn unchanged_stamps_skip_the_upload_and_reuse_the_texture() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let counts = |world: &World| {
            let stamps = world.resource::<PaneStamps>();
            (stamps.uploads(), stamps.created(), stamps.unchanged())
        };
        let first = stamped(&mut world, "pane-overlay", [64, 32], 5);
        let id = show(&ctx, &mut world, "pane-overlay", first, true);
        assert_eq!(counts(&world), (1, 1, 0));
        for _ in 0..3 {
            let again = stamped(&mut world, "pane-overlay", [64, 32], 5);
            assert_eq!(show(&ctx, &mut world, "pane-overlay", again, true), id);
        }
        assert_eq!(counts(&world), (1, 1, 3), "unchanged stamps upload nothing");
        let moved = stamped(&mut world, "pane-overlay", [64, 32], 6);
        assert_eq!(show(&ctx, &mut world, "pane-overlay", moved, true), id);
        assert_eq!(counts(&world), (2, 1, 3), "a changed stamp uploads once");
        let resized = stamped(&mut world, "pane-overlay", [32, 32], 6);
        assert_eq!(resized.size, [32, 32], "a resize gets a buffer of the new size");
        assert_eq!(show(&ctx, &mut world, "pane-overlay", resized, true), id);
        assert_eq!(counts(&world), (3, 1, 3), "one texture for the pane");
        assert_eq!(world.resource::<PaneStamps>().live(), 1);
    }

    /// A reused stamp buffer comes back transparent.
    #[test]
    fn a_reused_buffer_is_cleared() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let image = stamped(&mut world, "clear-overlay", [8, 8], 3);
        show(&ctx, &mut world, "clear-overlay", image, true);
        let image = stamped(&mut world, "clear-overlay", [8, 8], 3);
        show(&ctx, &mut world, "clear-overlay", image, true);
        let reused = blank(&mut world, "clear-overlay", [8, 8]);
        assert!(reused.pixels.iter().all(|p| *p == egui::Color32::TRANSPARENT));
    }

    /// Pictures update one texture in place every call.
    #[test]
    fn pictures_upload_every_call_into_one_texture() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let picture = egui::ColorImage::filled([4, 4], egui::Color32::RED);
        let id = show(&ctx, &mut world, "pane-picture", picture.clone(), false);
        assert_eq!(show(&ctx, &mut world, "pane-picture", picture, false), id);
        let stamps = world.resource::<PaneStamps>();
        assert_eq!(
            (stamps.uploads(), stamps.created(), stamps.unchanged()),
            (2, 1, 0)
        );
    }

    /// A capture's own egui context gets its own texture (an id from the window's context would be
    /// missing from the capture's renderer).
    #[test]
    fn another_context_gets_its_own_texture() {
        let window = egui::Context::default();
        let capture = egui::Context::default();
        let mut world = World::new();
        let image = stamped(&mut world, "ctx-overlay", [8, 8], 1);
        show(&window, &mut world, "ctx-overlay", image, true);
        let image = stamped(&mut world, "ctx-overlay", [8, 8], 1);
        show(&capture, &mut world, "ctx-overlay", image, true);
        let stamps = world.resource::<PaneStamps>();
        assert_eq!(
            (stamps.created(), stamps.uploads(), stamps.unchanged()),
            (2, 2, 0),
            "the same pixels in another context are uploaded there"
        );
    }

    /// ADR-10809: one kept texture per egui context. A capture that draws the same pane name must
    /// not drop the window's texture; the next window draw reuses that id. Review ADR-10854.
    #[test]
    fn review10854_each_context_keeps_its_own_texture() {
        let window = egui::Context::default();
        let capture = egui::Context::default();
        let mut world = World::new();
        let image = stamped(&mut world, "ctx-keep", [8, 8], 1);
        let window_id = show(&window, &mut world, "ctx-keep", image, true);
        let image = stamped(&mut world, "ctx-keep", [8, 8], 1);
        show(&capture, &mut world, "ctx-keep", image, true);
        // Texture ids start at zero in every context, so the two ids can compare equal.
        // What must hold is that both stay allocated.
        assert_eq!(
            world.resource::<PaneStamps>().live(),
            2,
            "both textures stay kept"
        );
        let image = stamped(&mut world, "ctx-keep", [8, 8], 1);
        assert_eq!(
            show(&window, &mut world, "ctx-keep", image, true),
            window_id,
            "the window draw after a capture reuses the window texture"
        );
        let stamps = world.resource::<PaneStamps>();
        assert_eq!(
            (stamps.created(), stamps.live()),
            (2, 2),
            "a capture must not allocate a replacement for the window"
        );
    }

    /// A pane that has not been drawn for `KEEP_FRAMES` is dropped even when every later draw
    /// uses a name the map already holds. The scan currently runs only when a name is new, so a
    /// closed pane's full-size image stays for the rest of the session. Review ADR-10854.
    #[test]
    fn review10854_closed_pane_texture_is_dropped_after_keep_frames() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let image = stamped(&mut world, "stale-overlay", [4, 4], 0);
        show(&ctx, &mut world, "stale-overlay", image, true);
        let image = stamped(&mut world, "keeper-overlay", [4, 4], 0);
        show(&ctx, &mut world, "keeper-overlay", image, true);
        assert_eq!(world.resource::<PaneStamps>().live(), 2);
        // `show` stamped both at frame 0. KEEP_FRAMES is 600: one frame past that must drop
        // the pane that was not drawn again.
        for _ in 0..=KEEP_FRAMES {
            // A frame that never paints still allocates the font atlas. Dropping that delta
            // panics; a real frame handler applies it. Clear it here so the keep window can pass.
            let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
            output.textures_delta.clear();
        }
        assert!(
            ctx.cumulative_frame_nr() > KEEP_FRAMES,
            "the frames advanced past the keep window"
        );
        let image = stamped(&mut world, "keeper-overlay", [4, 4], 0);
        show(&ctx, &mut world, "keeper-overlay", image, true);
        assert_eq!(
            world.resource::<PaneStamps>().live(),
            1,
            "the closed pane's texture is dropped once it has been unused for KEEP_FRAMES"
        );
    }

    /// Runs `frames` empty egui frames in `ctx` (their font-atlas delta cleared, as a frame
    /// handler would apply it).
    fn advance(ctx: &egui::Context, frames: u64) {
        for _ in 0..frames {
            let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
            output.textures_delta.clear();
        }
    }

    /// ADR-10865: a pane drawn again after a pause longer than `KEEP_FRAMES` keeps its texture:
    /// the draw stamps its own texture before the scan, so only the textures not drawn go.
    #[test]
    fn a_pane_drawn_after_a_long_pause_keeps_its_texture() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let image = stamped(&mut world, "paused-overlay", [4, 4], 0);
        let id = show(&ctx, &mut world, "paused-overlay", image, true);
        advance(&ctx, KEEP_FRAMES + 5);
        let image = stamped(&mut world, "paused-overlay", [4, 4], 0);
        assert_eq!(show(&ctx, &mut world, "paused-overlay", image, true), id);
        let stamps = world.resource::<PaneStamps>();
        assert_eq!(
            (
                stamps.created(),
                stamps.uploads(),
                stamps.unchanged(),
                stamps.live()
            ),
            (1, 1, 1, 1),
            "no new texture and no upload for the same pixels"
        );
    }

    /// ADR-10865: an offscreen capture makes its own egui context, draws once and is gone; its
    /// frame counter never moves again. Its texture (and the context it holds) ages out on the
    /// window's frames, exactly one frame past the keep window, and the window's texture stays.
    #[test]
    fn a_finished_capture_context_ages_out_on_window_frames() {
        let window = egui::Context::default();
        let mut world = World::new();
        let image = stamped(&mut world, "cap-overlay", [4, 4], 0);
        let window_id = show(&window, &mut world, "cap-overlay", image, true);
        {
            let capture = egui::Context::default();
            let image = stamped(&mut world, "cap-overlay", [4, 4], 0);
            show(&capture, &mut world, "cap-overlay", image, true);
        }
        assert_eq!(
            world.resource::<PaneStamps>().live(),
            2,
            "the capture keeps its own"
        );
        let window_frame = |world: &mut World| {
            advance(&window, 1);
            let image = stamped(world, "cap-overlay", [4, 4], 0);
            assert_eq!(show(&window, world, "cap-overlay", image, true), window_id);
        };
        // The capture drew one pane frame after the window; it stays for KEEP_FRAMES more.
        for _ in 0..KEEP_FRAMES {
            window_frame(&mut world);
        }
        assert_eq!(
            world.resource::<PaneStamps>().live(),
            2,
            "kept while it was drawn within KEEP_FRAMES pane frames"
        );
        window_frame(&mut world);
        assert_eq!(
            world.resource::<PaneStamps>().live(),
            1,
            "the capture's texture is dropped once it was not drawn for more than KEEP_FRAMES"
        );
        assert_eq!(
            world.resource::<PaneStamps>().created(),
            2,
            "the window's texture was never replaced"
        );
    }
}
