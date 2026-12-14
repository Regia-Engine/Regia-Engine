// SPDX-License-Identifier: MPL-2.0
//! The backdrop blur behind the editor's overlays (ADR-12879).
//!
//! With `appearance.overlay_blur` on and reduced motion off, every window, menu, popup and tooltip
//! of the main window shows the editor behind it blurred, through a translucent fill:
//!
//! 1. [`crate::brand_motion::fade_overlays`] makes the overlay's window fill translucent
//!    ([`frost_layer`], [`crate::theme::frosted_overlay_fill`]) and puts a marker first on its
//!    layer: a paint callback carrying a [`BackdropMarker`] over the overlay's area
//!    ([`insert_front`]). Fading overlays carry their opacity in the marker, so the blur fades with
//!    them; closing menus get a marker on their fading copy.
//! 2. After tessellation [`split_at_backdrops`] cuts the frame's paint list at the markers into
//!    [`Segment`]s and takes the markers out (no renderer sees them).
//! 3. The editor draws segment by segment ([`BackdropBlur::draw`]): before each segment that
//!    starts at markers it blurs the frame drawn so far under the markers' rects, then draws the
//!    segment over it.
//!
//! An overlay's blur therefore sees everything drawn before it, including the overlays under it.
//! The blur needs a GPU render device and a target texture that can be copied (`COPY_SRC`, single
//! sample): the editor reports that each frame with [`set_supported`], and without it no marker is
//! placed and fills stay opaque. At most [`MAX_BACKDROPS`] overlays blur in one frame (each costs a
//! copy, a downsampled two-pass blur and a submit); the rest keep an opaque fill. OS windows
//! (floated panels) draw no blur. Agent: `editor.overlay_motion` (`backdrop_blur`,
//! `backdrop_blur_drawn`).

use std::sync::Arc;

use egui::epaint::{ClippedPrimitive, ClippedShape, Primitive};
use regia_app::prelude::*;
use regia_render::RenderDevice;
use regia_ui::{TextureRef, UiColor, UiQuad, UiRenderer};

/// The preference that turns the backdrop blur on (bool, default off).
pub const OVERLAY_BLUR_PREF: &str = "appearance.overlay_blur";

/// The largest blur sigma drawn, physical pixels (the blur pass's limit).
pub const MAX_BLUR_PX: f32 = 64.0;

/// The most overlays that blur in one frame.
pub const MAX_BACKDROPS: usize = 8;

/// What a backdrop marker tells the renderer about the overlay that follows it. The marker's
/// paint-callback rect is the overlay's area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackdropMarker {
    /// The overlay's opacity this pass (0 to 1): the blur fades with it.
    pub opacity: f32,
    /// The blur's Gaussian sigma, points.
    pub blur_points: f32,
    /// Corner radii (top left, top right, bottom right, bottom left), points: the overlay frame's.
    pub corner_radius: [f32; 4],
}

/// A paint-callback shape over `rect` carrying `marker`. No renderer draws it: the editor takes it
/// out with [`split_at_backdrops`] before rendering.
pub fn marker_shape(rect: egui::Rect, marker: BackdropMarker) -> egui::Shape {
    egui::Shape::Callback(egui::PaintCallback {
        rect,
        callback: Arc::new(marker),
    })
}

/// The marker a paint callback carries, if it is a backdrop marker.
#[must_use]
pub fn marker_of(callback: &egui::PaintCallback) -> Option<BackdropMarker> {
    callback.callback.downcast_ref::<BackdropMarker>().copied()
}

/// Puts `shape` (clipped to `clip`) before every shape already on `list`, keeping their order.
/// egui's paint lists only append, so the shapes move up one slot each (moved, not cloned).
pub fn insert_front(list: &mut egui::layers::PaintList, clip: egui::Rect, shape: egui::Shape) {
    let count = list.next_idx().0;
    list.add(egui::Rect::NOTHING, egui::Shape::Noop);
    let mut carry = ClippedShape {
        clip_rect: clip,
        shape,
    };
    for index in 0..=count {
        list.mutate_shape(egui::layers::ShapeIdx(index), |slot| {
            std::mem::swap(slot, &mut carry);
        });
    }
}

/// Repaints every rectangle on `list` filled with `from` (the overlay frame's fill) with `to`.
/// Returns how many it changed.
pub fn frost_layer(list: &mut egui::layers::PaintList, from: egui::Color32, to: egui::Color32) -> usize {
    fn frost(shape: &mut egui::Shape, from: egui::Color32, to: egui::Color32) -> usize {
        match shape {
            egui::Shape::Rect(rect) if rect.fill == from => {
                rect.fill = to;
                1
            }
            egui::Shape::Vec(shapes) => shapes.iter_mut().map(|s| frost(s, from, to)).sum(),
            _ => 0,
        }
    }
    let mut changed = 0;
    for index in 0..list.next_idx().0 {
        list.mutate_shape(egui::layers::ShapeIdx(index), |clipped| {
            changed += frost(&mut clipped.shape, from, to);
        });
    }
    changed
}

fn supported_key() -> egui::Id {
    egui::Id::new("regia_editor::overlay_backdrop::supported")
}

fn drawn_key() -> egui::Id {
    egui::Id::new("regia_editor::overlay_backdrop::drawn")
}

/// Records whether the renderer can draw the backdrop blur this frame (call before the pass).
pub fn set_supported(ctx: &egui::Context, supported: bool) {
    ctx.data_mut(|d| *d.get_temp_mut_or_default::<bool>(supported_key()) = supported);
}

/// Whether the renderer said it can draw the backdrop blur ([`set_supported`]; false before).
#[must_use]
pub fn supported(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(supported_key())).unwrap_or(false)
}

/// Records how many overlays the last present blurred, for `ctx`'s next status and, at once, in
/// the world's [`crate::brand_motion::OverlayMotionStatus`].
pub fn record_drawn(ctx: &egui::Context, world: &mut World, drawn: usize) {
    ctx.data_mut(|d| *d.get_temp_mut_or_default::<usize>(drawn_key()) = drawn);
    if let Some(mut status) = world.get_resource_mut::<crate::brand_motion::OverlayMotionStatus>()
        && status.backdrops_drawn != drawn
    {
        status.backdrops_drawn = drawn;
    }
}

/// How many overlays the last present blurred ([`record_drawn`]; 0 before).
#[must_use]
pub fn drawn(ctx: &egui::Context) -> usize {
    ctx.data(|d| d.get_temp::<usize>(drawn_key())).unwrap_or(0)
}

/// One overlay to blur under: its marker and its area, points, in global coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backdrop {
    /// The overlay's area, clipped to the marker's clip rect.
    pub rect: egui::Rect,
    /// What the marker carried.
    pub marker: BackdropMarker,
}

/// A run of the frame's paint list, with the overlays to blur before it draws.
#[derive(Debug, Default)]
pub struct Segment {
    /// Blurred under, in order, before `jobs` draw (empty for the first segment).
    pub backdrops: Vec<Backdrop>,
    /// The paint jobs, in the frame's order.
    pub jobs: Vec<ClippedPrimitive>,
}

/// Cuts `jobs` at the backdrop markers: the first segment holds what draws before any marker,
/// each later one starts at one or more markers (adjacent markers share a segment) and holds what
/// draws up to the next. The markers are taken out; every other job keeps its order. A frame
/// without markers is one segment holding `jobs` unchanged.
#[must_use]
pub fn split_at_backdrops(jobs: Vec<ClippedPrimitive>) -> Vec<Segment> {
    let has_marker = jobs.iter().any(|job| match &job.primitive {
        Primitive::Callback(callback) => marker_of(callback).is_some(),
        Primitive::Mesh(_) => false,
    });
    if !has_marker {
        return vec![Segment {
            backdrops: Vec::new(),
            jobs,
        }];
    }
    let mut segments = vec![Segment::default()];
    for job in jobs {
        let marker = match &job.primitive {
            Primitive::Callback(callback) => marker_of(callback).map(|m| (callback.rect, m)),
            Primitive::Mesh(_) => None,
        };
        match marker {
            Some((rect, marker)) => {
                let rect = rect.intersect(job.clip_rect);
                let backdrop = Backdrop { rect, marker };
                let open_run = segments.len() > 1 && segments.last().is_some_and(|s| s.jobs.is_empty());
                match segments.last_mut() {
                    Some(last) if open_run => last.backdrops.push(backdrop),
                    _ => segments.push(Segment {
                        backdrops: vec![backdrop],
                        jobs: Vec::new(),
                    }),
                }
            }
            None => {
                if let Some(last) = segments.last_mut() {
                    last.jobs.push(job);
                }
            }
        }
    }
    segments
}

/// The blur quads for `backdrops` on a target of `pixels_per_point`: physical pixels, sigma
/// capped at [`MAX_BLUR_PX`], faded by each marker's opacity. Invisible, empty and unblurred
/// backdrops give no quad.
#[must_use]
pub fn backdrop_quads(backdrops: &[Backdrop], pixels_per_point: f32) -> Vec<UiQuad> {
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    backdrops
        .iter()
        .filter_map(|b| {
            let opacity = b.marker.opacity.clamp(0.0, 1.0);
            let sigma = (b.marker.blur_points * ppp).clamp(0.0, MAX_BLUR_PX);
            let (w, h) = (b.rect.width() * ppp, b.rect.height() * ppp);
            if !(opacity > 0.0 && sigma > 0.0 && w > 0.0 && h > 0.0) {
                return None;
            }
            Some(UiQuad {
                texture: TextureRef::Backdrop,
                blur: sigma,
                corner_radius: b.marker.corner_radius.map(|r| (r * ppp).max(0.0)),
                ..UiQuad::fill(
                    [b.rect.min.x * ppp, b.rect.min.y * ppp],
                    [w, h],
                    UiColor([1.0, 1.0, 1.0, opacity]),
                )
            })
        })
        .collect()
}

/// The GPU side: blurs the finished part of a frame under backdrop quads.
#[derive(Default)]
pub struct BackdropBlur {
    renderer: UiRenderer,
    idle_frames: u32,
}

impl BackdropBlur {
    /// Blurs `target` (behind `view`, `COPY_SRC`, single sample) under `quads`, encoding into
    /// `encoder`; returns how many quads blurred. The commands read what earlier submissions drew,
    /// so submit the frame drawn so far before this encoder.
    pub fn draw(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::Texture,
        view: &wgpu::TextureView,
        quads: Vec<UiQuad>,
    ) -> usize {
        if quads.is_empty() {
            return 0;
        }
        let _span = tracing::trace_span!("overlay_backdrop::draw").entered();
        self.renderer.set_quads(quads);
        self.renderer.draw_with_target(
            device,
            encoder,
            view,
            Some(target),
            target.format(),
            target.width(),
            target.height(),
        );
        self.renderer.backdrop_stats().blurred as usize
    }

    /// Completes one presented frame: resets the idle counter after a blur and trims the
    /// pooled scratch targets after [`UiRenderer::BACKDROP_IDLE_FRAMES`] frames without one.
    pub fn end_frame(&mut self, drew: bool) {
        if drew {
            self.idle_frames = 0;
        } else {
            self.idle_frames = self.idle_frames.saturating_add(1);
            if self.idle_frames >= UiRenderer::BACKDROP_IDLE_FRAMES {
                self.renderer.trim_backdrop();
                self.idle_frames = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests;
