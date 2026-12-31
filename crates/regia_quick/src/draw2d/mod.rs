// SPDX-License-Identifier: MPL-2.0
//! `Draw2d`: an instanced, allocation-free 2D draw list for HUDs and menus that redraw every frame
//! (P-05).
//!
//! [`Draw2dList`] is a plain struct of instances: rounded boxes, box outlines, anti-aliased
//! segments, glyphs of shaped text runs and images. [`Draw2dLayer`] draws a list with one
//! instanced pipeline and one shader (`draw2d.wgsl`): every instance is one quad, coverage is
//! computed per pixel (signed distance for boxes and segments, the glyph atlas for text, the image
//! for images), so a frame of a few thousand instances is one buffer write and one draw call per
//! change of image slot ([`IMAGE_SLOTS`] slots, each its own texture).
//! Glyphs live in a paged atlas ([`regia_ui::atlas::GlyphAtlases`]): a glyph is rasterized once
//! and its page uploaded once; later frames only look it up.
//!
//! Coordinates are **physical pixels of the target, origin top-left, +Y down**. Colours are
//! [`Color`] (linear, straight alpha); the list stores them premultiplied and the layer blends
//! premultiplied-over in the target's space (linear on sRGB and float targets; an 8-bit unorm
//! target receives sRGB-encoded values).
//!
//! Filled triangles ([`Draw2dList::push_triangle`]: markers, cones, diamonds) and radial gradients
//! ([`Draw2dList::push_radial_gradient_box`]: halos with a coloured core) are instance kinds too
//! (ADR-10238).
//!
//! Two ways to use it:
//! - a shell that owns its loop keeps a [`Draw2dList`] and a [`Draw2dLayer`]:
//!   `list.begin_frame()`, push, `list.end_frame()`, then
//!   [`Draw2dLayer::draw_list`] into the frame (after [`Draw2dLayer::warm`] at load);
//! - an ECS app adds [`Draw2dPlugin`] (after `RenderPlugin`) and draws through
//!   `ResMut<Draw2d>`: the list is cleared in `PreUpdate` and drawn as a window overlay layer
//!   above the quick layer and under the runtime UI.
//!
//! This is not a replacement for [`crate::Draw`] (lyon-tessellated paths, meshes, transforms):
//! it is the fast path for flat HUD shapes. Agents read [`Draw2dStats`] through
//! `quick.draw2d_stats` (`book/agents/quick-draw2d.md`).
//!
//! A push through [`Draw2d`] that does not name a window stays on the unscoped list. It is not
//! copied onto other windows. [`Draw2d::draw_for_window`] returns that window's own list
//! (ADR-10470, `book/agents/draw2d-windows.md`).

mod gpu;
pub mod hud;
pub mod reference;
pub mod tiles;

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use regia_app::prelude::*;
use regia_core::math::{Color, Vec2};
use regia_render::draw2d_windows::Draw2dWindowId;
use regia_render::{ImmediateImage, WindowOverlay};
use regia_ui::atlas::{GlyphAtlases, MAX_PAGES, PAGE_SIZE};
use regia_ui::text::{ShapedText, TextSystem};

pub use gpu::{Draw2dGpuStats, Draw2dLayer, UI_DISPLAY_FORMAT, UI_FORMAT};
pub use hud::{HudAnchor, HudLayer, TextAlign};
pub use tiles::{DirtyRun, Draw2dTileStats, Draw2dTiles};

/// The WGSL source of the draw list's pipeline (`shaders/draw2d.wgsl`).
pub const SHADER: &str = include_str!("../../shaders/draw2d.wgsl");

/// Image slots a list can draw from in one frame ([`Draw2dImage`]). Each slot is its own
/// texture of its own size, bound as its own bind group (group 1 of `draw2d.wgsl`), so the count is
/// not limited by the per-stage sampled-texture limit (16 on WebGL2 and many mobile GPUs) and a
/// small icon does not take the size of the largest image (ADR-16490).
pub const IMAGE_SLOTS: usize = 16;

/// A clip rectangle that clips nothing.
const NO_CLIP: [f32; 4] = [-1.0e9, -1.0e9, 1.0e9, 1.0e9];

/// Instance kinds (`params[0]` of a [`Draw2dInstance`]).
pub mod kind {
    /// A box with rounded corners: `params[1]` radius, `params[2]` edge feather in pixels (0 or
    /// 1: a one-pixel anti-aliased edge), `params[3]` gradient (0 none, 1 vertical, 2
    /// horizontal: `color` at the top or left edge, `uv` at the bottom or right edge; 3 radial:
    /// `color` at the centre, `uv` on the ellipse inscribed in the box and beyond).
    pub const BOX: f32 = 0.0;
    /// A segment: `geo` is `a.x a.y b.x b.y`, `params[1]` half width, `params[2]` 1 for round caps.
    pub const SEGMENT: f32 = 1.0;
    /// A monochrome glyph: `uv` in its atlas page, `params[2]` the page.
    pub const GLYPH: f32 = 2.0;
    /// A colour (emoji) glyph: `uv` in its colour atlas page, `params[2]` the page.
    pub const COLOR_GLYPH: f32 = 3.0;
    /// An image: `uv` in the image, `params[3]` the slot.
    pub const IMAGE: f32 = 4.0;
    /// A box outline: `params[1]` radius, `params[2]` thickness.
    pub const OUTLINE: f32 = 5.0;
    /// A filled triangle: `geo` is `a.x a.y b.x b.y`, `uv` is `c.x c.y 0 0` (either winding),
    /// with a one-pixel anti-aliased edge.
    pub const TRIANGLE: f32 = 6.0;
}

/// A rectangle in physical pixels: top-left corner and size.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PxRect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl PxRect {
    /// A rectangle from its top-left corner and size.
    #[must_use]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// `[x0, y0, x1, y1]`.
    #[must_use]
    pub fn corners(&self) -> [f32; 4] {
        [self.x, self.y, self.x + self.w, self.y + self.h]
    }
}

/// An image slot of the layer (`0..IMAGE_SLOTS`), filled with [`Draw2dList::set_image`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Draw2dImage(pub u8);

/// Why an image call was refused ([`Draw2dList::try_set_image`], [`Draw2dList::try_push_image`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Draw2dImageError {
    /// The slot is not below [`IMAGE_SLOTS`].
    SlotOutOfRange {
        /// The slot asked for.
        slot: u8,
    },
}

impl std::fmt::Display for Draw2dImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SlotOutOfRange { slot } => {
                write!(f, "Draw2dImage({slot}) is outside the {IMAGE_SLOTS} image slots")
            }
        }
    }
}

impl std::error::Error for Draw2dImageError {}

impl Draw2dImage {
    /// The slot, or [`Draw2dImageError::SlotOutOfRange`] when it is not below [`IMAGE_SLOTS`].
    pub fn checked(self) -> Result<Self, Draw2dImageError> {
        if usize::from(self.0) < IMAGE_SLOTS {
            Ok(self)
        } else {
            Err(Draw2dImageError::SlotOutOfRange { slot: self.0 })
        }
    }
}

/// One instance: one quad of the instanced pipeline (80 bytes, the vertex layout of
/// `draw2d.wgsl`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Draw2dInstance {
    /// A rectangle `x0 y0 x1 y1`, or a segment `ax ay bx by`.
    pub geo: [f32; 4],
    /// Texture rectangle `u0 v0 u1 v1` (glyphs and images).
    pub uv: [f32; 4],
    /// Premultiplied linear colour.
    pub color: [f32; 4],
    /// Clip rectangle `x0 y0 x1 y1` (pixels outside are discarded).
    pub clip: [f32; 4],
    /// [`kind`] and its parameters.
    pub params: [f32; 4],
}

/// Instances per kind in the current list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Draw2dKinds {
    /// Boxes.
    pub boxes: u32,
    /// Box outlines.
    pub outlines: u32,
    /// Segments.
    pub segments: u32,
    /// Glyphs (monochrome and colour).
    pub glyphs: u32,
    /// Images.
    pub images: u32,
    /// Filled triangles.
    pub triangles: u32,
}

/// What a list holds and what its glyph atlas did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Draw2dListStats {
    /// Instances in the list.
    pub instances: u32,
    /// Boxes.
    pub boxes: u32,
    /// Box outlines.
    pub outlines: u32,
    /// Segments.
    pub segments: u32,
    /// Glyph instances.
    pub glyphs: u32,
    /// Image instances.
    pub images: u32,
    /// Filled triangles.
    pub triangles: u32,
    /// Live glyph atlas pages (monochrome plus colour).
    pub atlas_pages: u32,
    /// Glyphs cached in the atlas.
    pub glyphs_cached: u32,
    /// Glyphs rasterized so far (cache misses).
    pub glyphs_rasterized: u64,
    /// Glyphs not drawn because the atlas was full (every page pinned by the frame).
    pub glyphs_refused: u64,
    /// Atlas pages copied into a hand-over so far (each one is uploaded once).
    pub pages_staged: u64,
}

/// An atlas page or image the layer must upload.
#[derive(Debug, Clone, Default)]
pub struct StagedPage {
    /// `0` monochrome (R8), `1` colour (RGBA8, premultiplied sRGB).
    pub kind: u8,
    /// Page index (the texture-array layer).
    pub page: u32,
    /// The page's pixels (`PAGE_SIZE`² × bytes per pixel).
    pub data: Vec<u8>,
}

/// One frame of a list, handed from the thread that built it to the layer that draws it
/// ([`Draw2dList::hand_over`]). Its buffers are reused: a steady frame allocates nothing.
#[derive(Debug, Default)]
pub struct Draw2dFrame {
    instances: Vec<Draw2dInstance>,
    pages: Vec<StagedPage>,
    pages_len: usize,
    images: Vec<(Draw2dImage, ImmediateImage)>,
    /// Pixels behind unchanged instances may have changed (an atlas page was recycled or an
    /// image slot refilled): the retained target redraws everything once.
    invalidate: bool,
}

impl Draw2dFrame {
    /// The frame's instances.
    #[must_use]
    pub fn instances(&self) -> &[Draw2dInstance] {
        &self.instances
    }
}

/// The 2D draw list: instances in draw order plus the CPU glyph atlas their glyphs sample.
pub struct Draw2dList {
    instances: Vec<Draw2dInstance>,
    clip: [f32; 4],
    kinds: Draw2dKinds,
    atlas: GlyphAtlases,
    /// Glyphs with no ink (spaces): never rasterized again.
    blank: HashSet<cosmic_text::CacheKey>,
    pages_staged: u64,
    /// Atlas page recycles already reported to a hand-over.
    wipes_seen: u64,
    rasterized: u64,
    dirty: Vec<(u8, u32)>,
    images: Vec<(Draw2dImage, ImmediateImage)>,
    open: bool,
}

impl Default for Draw2dList {
    fn default() -> Self {
        Self {
            instances: Vec::new(),
            clip: NO_CLIP,
            kinds: Draw2dKinds::default(),
            atlas: GlyphAtlases::default(),
            blank: HashSet::new(),
            pages_staged: 0,
            wipes_seen: 0,
            rasterized: 0,
            dirty: Vec::new(),
            images: Vec::new(),
            open: false,
        }
    }
}

impl std::fmt::Debug for Draw2dList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Draw2dList")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// Premultiplies a linear straight-alpha colour.
fn premul(c: Color) -> [f32; 4] {
    let a = c.a.clamp(0.0, 1.0);
    [c.r * a, c.g * a, c.b * a, a]
}

impl Draw2dList {
    /// Bytes of one instance in the instance buffer.
    pub const INSTANCE_BYTES: u64 = std::mem::size_of::<Draw2dInstance>() as u64;

    /// An empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a frame: clears the instances and the clip, and opens the glyph atlas frame (a page
    /// that served this frame's glyphs is never recycled before [`Self::end_frame`]).
    pub fn begin_frame(&mut self) {
        self.instances.clear();
        self.clip = NO_CLIP;
        self.kinds = Draw2dKinds::default();
        self.atlas.begin_frame();
        self.open = true;
    }

    /// Ends the frame: closes the atlas frame and collects the pages its new glyphs changed.
    pub fn end_frame(&mut self) {
        if self.open {
            self.atlas.end_frame();
            self.open = false;
        }
        // `take_dirty_pages` hands back an empty, unallocated list when nothing changed.
        for page in self.atlas.take_dirty_pages() {
            if !self.dirty.contains(&page) {
                self.dirty.push(page);
            }
        }
    }

    /// Sets the clip rectangle of the instances pushed after it (`None`: no clip).
    pub fn set_clip(&mut self, clip: Option<PxRect>) {
        self.clip = clip.map_or(NO_CLIP, |r| r.corners());
    }

    /// A filled box with corners rounded by `radius` pixels (clamped to half the shorter side; a
    /// radius of half a square's side draws a disc). Edges are anti-aliased.
    pub fn push_box(&mut self, rect: PxRect, color: Color, radius: f32) {
        self.kinds.boxes += 1;
        self.instances.push(Draw2dInstance {
            geo: rect.corners(),
            uv: [0.0; 4],
            color: premul(color),
            clip: self.clip,
            params: [kind::BOX, radius.max(0.0), 0.0, 0.0],
        });
    }

    /// The outline of a rounded box: a band `thickness` pixels wide inside `rect`'s edge (a ring
    /// when the box is a disc).
    pub fn push_outline(&mut self, rect: PxRect, color: Color, radius: f32, thickness: f32) {
        self.kinds.outlines += 1;
        self.instances.push(Draw2dInstance {
            geo: rect.corners(),
            uv: [0.0; 4],
            color: premul(color),
            clip: self.clip,
            params: [kind::OUTLINE, radius.max(0.0), thickness.max(0.0), 0.0],
        });
    }

    /// A box whose edge fades over `feather` pixels (centred on the edge): a scrim, a veil, or a
    /// halo when the box is a disc.
    pub fn push_soft_box(&mut self, rect: PxRect, color: Color, radius: f32, feather: f32) {
        self.kinds.boxes += 1;
        self.instances.push(Draw2dInstance {
            geo: rect.corners(),
            uv: [0.0; 4],
            color: premul(color),
            clip: self.clip,
            params: [kind::BOX, radius.max(0.0), feather.max(0.0), 0.0],
        });
    }

    /// A box filled with a linear gradient from `from` to `to`: top to bottom, or left to right
    /// when `horizontal` (a strip or a bar fill). Colours blend premultiplied.
    pub fn push_gradient_box(&mut self, rect: PxRect, from: Color, to: Color, radius: f32, horizontal: bool) {
        self.kinds.boxes += 1;
        self.instances.push(Draw2dInstance {
            geo: rect.corners(),
            uv: premul(to),
            color: premul(from),
            clip: self.clip,
            params: [
                kind::BOX,
                radius.max(0.0),
                0.0,
                if horizontal { 2.0 } else { 1.0 },
            ],
        });
    }

    /// A box filled with a radial gradient: `inner` at the centre, `outer` on the ellipse
    /// inscribed in `rect` (and in the corners outside it). A disc (`radius` half the side) with a
    /// transparent `outer` is a halo with a coloured core. Colours blend premultiplied.
    pub fn push_radial_gradient_box(&mut self, rect: PxRect, inner: Color, outer: Color, radius: f32) {
        self.kinds.boxes += 1;
        self.instances.push(Draw2dInstance {
            geo: rect.corners(),
            uv: premul(outer),
            color: premul(inner),
            clip: self.clip,
            params: [kind::BOX, radius.max(0.0), 0.0, 3.0],
        });
    }

    /// A filled triangle with corners `a`, `b` and `c` (either winding) and anti-aliased edges:
    /// markers, cones, arrow heads. A degenerate triangle (collinear corners) draws nothing.
    pub fn push_triangle(&mut self, a: Vec2, b: Vec2, c: Vec2, color: Color) {
        self.kinds.triangles += 1;
        self.instances.push(Draw2dInstance {
            geo: [a.x, a.y, b.x, b.y],
            uv: [c.x, c.y, 0.0, 0.0],
            color: premul(color),
            clip: self.clip,
            params: [kind::TRIANGLE, 0.0, 0.0, 0.0],
        });
    }

    /// An anti-aliased segment from `a` to `b`, `width` pixels wide, with butt caps.
    pub fn push_segment(&mut self, a: Vec2, b: Vec2, width: f32, color: Color) {
        self.segment(a, b, width, color, false);
    }

    /// [`Self::push_segment`] with round caps.
    pub fn push_round_segment(&mut self, a: Vec2, b: Vec2, width: f32, color: Color) {
        self.segment(a, b, width, color, true);
    }

    fn segment(&mut self, a: Vec2, b: Vec2, width: f32, color: Color, round: bool) {
        self.kinds.segments += 1;
        self.instances.push(Draw2dInstance {
            geo: [a.x, a.y, b.x, b.y],
            uv: [0.0; 4],
            color: premul(color),
            clip: self.clip,
            params: [
                kind::SEGMENT,
                width.max(0.5) * 0.5,
                if round { 1.0 } else { 0.0 },
                0.0,
            ],
        });
    }

    /// The part `uv` (`u0 v0 u1 v1`, 0-1) of image `image` stretched over `rect`, multiplied by
    /// `tint` (white keeps the image's colours). An empty slot draws nothing; a slot outside
    /// `0..IMAGE_SLOTS` draws nothing and logs one warning ([`Self::try_push_image`] returns the
    /// error instead).
    pub fn push_image(&mut self, image: Draw2dImage, rect: PxRect, uv: [f32; 4], tint: Color) {
        if let Err(err) = self.try_push_image(image, rect, uv, tint) {
            crate::warn_once!("{err}; not drawn");
        }
    }

    /// [`Self::push_image`], returning [`Draw2dImageError::SlotOutOfRange`] (and drawing nothing)
    /// for a slot outside `0..IMAGE_SLOTS`.
    pub fn try_push_image(
        &mut self,
        image: Draw2dImage,
        rect: PxRect,
        uv: [f32; 4],
        tint: Color,
    ) -> Result<(), Draw2dImageError> {
        let image = image.checked()?;
        self.kinds.images += 1;
        self.instances.push(Draw2dInstance {
            geo: rect.corners(),
            uv,
            color: premul(tint),
            clip: self.clip,
            params: [kind::IMAGE, 0.0, 0.0, f32::from(image.0)],
        });
        Ok(())
    }

    /// The glyphs of a shaped run (from [`TextSystem::shape`], physical pixels) with the block's
    /// top-left at `origin` (rounded to whole pixels so glyphs stay sharp). Monochrome glyphs take
    /// `color`; colour glyphs keep theirs (times `color`'s alpha). A glyph seen before is looked
    /// up in the atlas; a new one is rasterized with `fonts` and its page uploaded once.
    pub fn push_text(&mut self, fonts: &mut TextSystem, run: &ShapedText, origin: Vec2, color: Color) {
        let ox = origin.x.round();
        let oy = origin.y.round();
        let page = PAGE_SIZE as f32;
        let tint = premul(color);
        for glyph in &run.glyphs {
            let key = glyph.cache_key;
            if self.blank.contains(&key) {
                continue;
            }
            let mut missed = false;
            let mut blank = false;
            let placed = self.atlas.get_or_insert(key, || {
                missed = true;
                let image = fonts.glyph_image(key);
                blank = image
                    .as_ref()
                    .is_none_or(|i| i.placement.width == 0 || i.placement.height == 0);
                image
            });
            if missed {
                self.rasterized += 1;
            }
            let Some((place, offset)) = placed else {
                if blank {
                    self.blank.insert(key);
                }
                continue;
            };
            let x0 = ox + (glyph.pen[0] + offset[0]) as f32;
            let y0 = oy + (glyph.pen[1] + offset[1]) as f32;
            let [px, py, pw, ph] = place.rect.map(|v| v as f32);
            let (k, c) = if place.kind == 1 {
                (kind::COLOR_GLYPH, [tint[3]; 4])
            } else {
                (kind::GLYPH, tint)
            };
            self.kinds.glyphs += 1;
            self.instances.push(Draw2dInstance {
                geo: [x0, y0, x0 + pw, y0 + ph],
                uv: [px / page, py / page, (px + pw) / page, (py + ph) / page],
                color: c,
                clip: self.clip,
                params: [k, 0.0, place.page as f32, 0.0],
            });
        }
    }

    /// Fills image slot `slot` (premultiplied sRGB RGBA8; an R8 image becomes a white mask). The
    /// layer uploads it before its next draw; the other slots keep their images. A slot outside
    /// `0..IMAGE_SLOTS` is ignored with one warning ([`Self::try_set_image`] returns the error
    /// instead).
    pub fn set_image(&mut self, slot: Draw2dImage, image: ImmediateImage) {
        if let Err(err) = self.try_set_image(slot, image) {
            crate::warn_once!("{err}");
        }
    }

    /// [`Self::set_image`], returning [`Draw2dImageError::SlotOutOfRange`] (and staging nothing)
    /// for a slot outside `0..IMAGE_SLOTS`.
    pub fn try_set_image(
        &mut self,
        slot: Draw2dImage,
        image: ImmediateImage,
    ) -> Result<(), Draw2dImageError> {
        let slot = slot.checked()?;
        self.images.retain(|(s, _)| *s != slot);
        self.images.push((slot, image));
        Ok(())
    }

    /// The instances, in draw order.
    #[must_use]
    pub fn instances(&self) -> &[Draw2dInstance] {
        &self.instances
    }

    /// The glyph atlas the list's glyph instances sample.
    #[must_use]
    pub fn atlas(&self) -> &GlyphAtlases {
        &self.atlas
    }

    /// What the list holds.
    #[must_use]
    pub fn stats(&self) -> Draw2dListStats {
        Draw2dListStats {
            instances: u32::try_from(self.instances.len()).unwrap_or(u32::MAX),
            boxes: self.kinds.boxes,
            outlines: self.kinds.outlines,
            segments: self.kinds.segments,
            glyphs: self.kinds.glyphs,
            images: self.kinds.images,
            triangles: self.kinds.triangles,
            atlas_pages: self.atlas.page_count(0) + self.atlas.page_count(1),
            glyphs_cached: u32::try_from(self.atlas.len()).unwrap_or(u32::MAX),
            glyphs_rasterized: self.rasterized,
            glyphs_refused: self.atlas.thrash(),
            pages_staged: self.pages_staged,
        }
    }

    /// Copies the frame into `frame` for the layer: the instances, the atlas pages changed since
    /// the last hand-over and the images set since then (pages and images stay staged until the
    /// layer uploads them, so a frame the layer skips loses nothing). The buffers of `frame` are reused, so a
    /// steady frame (no new glyph, no new image) allocates nothing.
    pub fn hand_over(&mut self, frame: &mut Draw2dFrame) {
        frame.instances.clear();
        frame.instances.extend_from_slice(&self.instances);
        for &(kind, page) in &self.dirty {
            let Some((data, _)) = self.atlas.page_data(kind, page) else {
                continue;
            };
            // A page staged earlier and not drawn yet is replaced, not staged twice.
            let slot = frame.pages[..frame.pages_len]
                .iter()
                .position(|p| p.kind == kind && p.page == page)
                .unwrap_or(frame.pages_len);
            if slot == frame.pages_len {
                if frame.pages.len() == frame.pages_len {
                    frame.pages.push(StagedPage::default());
                }
                frame.pages_len += 1;
            }
            let staged = &mut frame.pages[slot];
            staged.kind = kind;
            staged.page = page;
            staged.data.clear();
            staged.data.extend_from_slice(data);
            self.pages_staged += 1;
        }
        self.dirty.clear();
        let wipes = self.atlas.wipes();
        if wipes != self.wipes_seen || !self.images.is_empty() {
            self.wipes_seen = wipes;
            frame.invalidate = true;
        }
        frame.images.append(&mut self.images);
    }
}

/// Atlas page count of each kind the layer allocates (`MAX_PAGES`).
pub const ATLAS_PAGES: u32 = MAX_PAGES;

// ---------------------------------------------------------------------------------------------
// ECS convenience.

/// The primary window's 2D draw list (an ECS resource). Systems in `Update` push into it through
/// `ResMut<Draw2d>` (it derefs to [`Draw2dList`]); [`Draw2dPlugin`] clears it in `PreUpdate`
/// and draws it as a window overlay layer.
///
/// Pushes through the deref stay on the unscoped list. They are not copied onto the lists from
/// [`Self::draw_for_window`]. `quick.draw2d_stats` reports the unscoped list.
#[derive(Resource, Default)]
pub struct Draw2d {
    list: Draw2dList,
    windows: Vec<(Draw2dWindowId, Draw2dList)>,
}

impl Draw2d {
    /// The list for `window` only.
    ///
    /// Pushes into the returned list do not appear on any other window's list and do not appear
    /// on the unscoped list (the deref target). A list created here is opened with
    /// [`Draw2dList::begin_frame`]. A list that already exists is not cleared.
    pub fn draw_for_window(&mut self, window: Draw2dWindowId) -> &mut Draw2dList {
        if let Some(index) = self.windows.iter().position(|(id, _)| *id == window) {
            return &mut self.windows[index].1;
        }
        let mut list = Draw2dList::new();
        list.begin_frame();
        self.windows.push((window, list));
        let index = self.windows.len() - 1;
        &mut self.windows[index].1
    }

    /// Opens a new frame on every window list from [`Self::draw_for_window`].
    ///
    /// The unscoped list is left as it is. [`Draw2dPlugin`] clears that list with
    /// [`Draw2dList::begin_frame`] in the same system.
    pub(crate) fn begin_windows(&mut self) {
        for (_, list) in &mut self.windows {
            list.begin_frame();
        }
    }

    /// Drops the list of a window that is gone. The next hand-over drops its staged frame, and the
    /// overlay then drops its GPU layer.
    pub(crate) fn close_window(&mut self, window: Draw2dWindowId) {
        self.windows.retain(|(id, _)| *id != window);
    }

    /// Ends each window list and copies it into `staged`, reusing a frame the same window
    /// already has. Windows that are no longer in this resource are dropped from `staged`.
    pub(crate) fn hand_over_windows(&mut self, staged: &mut Vec<Draw2dWindowFrame>) {
        for (id, list) in &mut self.windows {
            list.end_frame();
            if let Some(slot) = staged.iter_mut().find(|slot| slot.window == *id) {
                list.hand_over(&mut slot.frame);
            } else {
                let mut frame = Draw2dFrame::default();
                list.hand_over(&mut frame);
                staged.push(Draw2dWindowFrame { window: *id, frame });
            }
        }
        staged.retain(|slot| self.windows.iter().any(|(id, _)| *id == slot.window));
    }
}

/// One window's handed-over list (ADR-10470).
#[derive(Debug)]
pub struct Draw2dWindowFrame {
    /// Which window this list is for.
    pub window: Draw2dWindowId,
    /// The instances handed over for that window.
    pub frame: Draw2dFrame,
}

impl Deref for Draw2d {
    type Target = Draw2dList;
    fn deref(&self) -> &Draw2dList {
        &self.list
    }
}

impl DerefMut for Draw2d {
    fn deref_mut(&mut self) -> &mut Draw2dList {
        &mut self.list
    }
}

/// What the draw list drew: the `quick.draw2d_stats` agent method and predicate resource.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct Draw2dStats {
    /// Frames extracted so far.
    pub frame: u64,
    /// The last extracted list.
    pub list: Draw2dListStats,
    /// The layer's GPU counters after its last draw (one frame behind the list).
    pub gpu: Draw2dGpuStats,
}

/// State shared by the extraction (main thread) and the overlay pass (render thread).
#[derive(Default)]
pub struct Draw2dShared {
    /// The staged frame of the unscoped list.
    pub frame: Draw2dFrame,
    /// The GPU layer.
    pub layer: Draw2dLayer,
    /// One handed-over list per window that [`Draw2d::draw_for_window`] has seen.
    /// Empty when every push went to the unscoped list.
    pub windows: Vec<Draw2dWindowFrame>,
}

/// Shared handle to the overlay state (a resource; the overlay pass holds a clone).
#[derive(Resource, Clone, Default)]
pub struct Draw2dOverlay(pub Arc<Mutex<Draw2dShared>>);

impl Draw2dOverlay {
    /// Locks the state (a poisoned lock is recovered: it holds plain data and GPU handles).
    pub fn lock(&self) -> MutexGuard<'_, Draw2dShared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The [`regia_render::OverlayDraw`] of [`Draw2dPlugin`].
///
/// Each per-window draw list uses its own [`Draw2dLayer`] so per-window GPU buffers, retained
/// dirty-tile targets and glyph atlases never collide with the unscoped layer or another window
/// when rendered in the same frame (ADR-13679).
struct Draw2dPass {
    overlay: Draw2dOverlay,
    window_layers: Vec<(Draw2dWindowId, Draw2dLayer)>,
    tile_size: (u32, u32),
}

impl regia_render::OverlayDraw for Draw2dPass {
    fn draw(
        &mut self,
        device: &regia_render::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        self.draw_unscoped(device, encoder, view, None, format, width, height);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_for_window(
        &mut self,
        window: Draw2dWindowId,
        device: &regia_render::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        self.draw_window(window, device, encoder, view, None, format, width, height);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_for_window_with_target(
        &mut self,
        window: Draw2dWindowId,
        is_primary: bool,
        device: &regia_render::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: Option<&wgpu::Texture>,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        if is_primary {
            self.draw_unscoped(device, encoder, view, target, format, width, height);
        }
        self.draw_window(window, device, encoder, view, target, format, width, height);
    }

    fn warm(&mut self, device: &regia_render::RenderDevice, format: wgpu::TextureFormat) {
        self.overlay.lock().layer.warm(device, format);
    }
}

impl Draw2dPass {
    /// Draws the unscoped list over `view`.
    #[allow(clippy::too_many_arguments)]
    fn draw_unscoped(
        &mut self,
        device: &regia_render::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: Option<&wgpu::Texture>,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        let _span = tracing::info_span!(target: "regia_quick", "draw2d_overlay_record").entered();
        let mut shared = self.overlay.lock();
        let Draw2dShared { frame, layer, .. } = &mut *shared;
        layer.draw_frame_with_target(device, encoder, view, target, format, width, height, frame);
    }

    /// Draws `window`'s list (if it has one) with that window's own layer.
    #[allow(clippy::too_many_arguments)]
    fn draw_window(
        &mut self,
        window: Draw2dWindowId,
        device: &regia_render::RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: Option<&wgpu::Texture>,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        let _span = tracing::info_span!(target: "regia_quick", "draw2d_overlay_window").entered();
        let mut shared = self.overlay.lock();
        self.window_layers
            .retain(|(id, _)| shared.windows.iter().any(|slot| slot.window == *id));
        let Some(index) = shared.windows.iter().position(|slot| slot.window == window) else {
            // This window has no list. Do not draw the unscoped list, and do not draw
            // another window's list.
            return;
        };
        let dirty = shared.layer.dirty_regions();
        let blend_space = shared.layer.blend_space();
        let (tile_w, tile_h) = self.tile_size;
        let layer = if let Some(pos) = self.window_layers.iter().position(|(id, _)| *id == window) {
            &mut self.window_layers[pos].1
        } else {
            let mut new_layer = Draw2dLayer::new();
            new_layer.set_tile_size(tile_w, tile_h);
            new_layer.set_dirty_regions(dirty);
            self.window_layers.push((window, new_layer));
            let last = self.window_layers.len() - 1;
            &mut self.window_layers[last].1
        };
        layer.set_dirty_regions(dirty);
        layer.set_blend_space(blend_space);
        let mut frame = std::mem::take(&mut shared.windows[index].frame);
        layer.draw_frame_with_target(device, encoder, view, target, format, width, height, &mut frame);
        if let Some(slot) = shared.windows.get_mut(index) {
            slot.frame = frame;
        }
    }
}

/// Order of the draw list among window overlays: above the quick layer, under the UI.
pub const DRAW2D_OVERLAY_ORDER: i32 = WindowOverlay::UI_ORDER - 5;

/// Where a [`Draw2dLayer`] blends its colors with each other and with what is under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Draw2dBlendSpace {
    /// Blend premultiplied linear light (the default). On an sRGB target the hardware decodes
    /// the frame, blends and encodes again.
    #[default]
    Linear,
    /// Blend display (sRGB-encoded) values: every primitive and the finished overlay give
    /// `shown = src * a + under * (1 - a)` on the 0..1 display values, then the result is encoded
    /// for the target. Images ([`Draw2dList::set_image`]) hold display values premultiplied in
    /// display space and are used as stored; tints and solid colors are converted to display
    /// values first. On an sRGB or float target the layer copies the frame under its painted
    /// tiles, so that target needs `COPY_SRC` (without it the frame blends in linear light and
    /// [`Draw2dGpuStats::display_fallback`] is set). The world under the overlay is read as
    /// display values in 0..1, so HDR values above 1 clip under the painted tiles.
    DisplaySrgb,
}

impl Draw2dBlendSpace {
    /// The name agents see (`"linear"`, `"display_srgb"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::DisplaySrgb => "display_srgb",
        }
    }
}

/// How [`Draw2dPlugin`]'s layer draws (a resource; insert your own before the plugin to change
/// it, it is read when the plugin finishes).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Draw2dSettings {
    /// Dirty regions: keep a retained UI target and redraw only the tiles whose instances
    /// changed ([`Draw2dTiles`]). On by default.
    pub dirty_regions: bool,
    /// Tile width in pixels ([`tiles::TILE_W`] by default).
    pub tile_w: u32,
    /// Tile height in pixels ([`tiles::TILE_H`] by default).
    pub tile_h: u32,
    /// Where the layer blends ([`Draw2dBlendSpace::Linear`] by default).
    pub blend_space: Draw2dBlendSpace,
}

impl Default for Draw2dSettings {
    fn default() -> Self {
        Self {
            dirty_regions: true,
            tile_w: tiles::TILE_W,
            tile_h: tiles::TILE_H,
            blend_space: Draw2dBlendSpace::Linear,
        }
    }
}

/// Installs [`Draw2d`], [`Draw2dStats`], [`Draw2dSettings`] and the overlay layer. Add after
/// `RenderPlugin` (without it the list is still built and counted, but nothing draws).
#[derive(Default)]
pub struct Draw2dPlugin;

impl Plugin for Draw2dPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Draw2d>()
            .init_resource::<Draw2dStats>()
            .init_resource::<Draw2dOverlay>()
            .init_resource::<Draw2dSettings>()
            .add_systems(PreUpdate, begin_draw2d)
            .add_systems(PostUpdate, extract_draw2d);
    }

    fn finish(&self, app: &mut App) {
        let handle = app.world().resource::<Draw2dOverlay>().clone();
        let settings = *app.world().resource::<Draw2dSettings>();
        {
            let mut shared = handle.lock();
            shared.layer.set_tile_size(settings.tile_w, settings.tile_h);
            shared.layer.set_dirty_regions(settings.dirty_regions);
            shared.layer.set_blend_space(settings.blend_space);
        }
        if let Some(mut overlay) = app.world_mut().get_resource_mut::<WindowOverlay>() {
            overlay.insert(
                DRAW2D_OVERLAY_ORDER,
                "draw2d",
                Box::new(Draw2dPass {
                    overlay: handle,
                    window_layers: Vec::new(),
                    tile_size: (settings.tile_w, settings.tile_h),
                }),
            );
        }
    }
}

fn begin_draw2d(mut draw: ResMut<Draw2d>, mut closed: RemovedComponents<regia_platform::Window>) {
    for window in closed.read() {
        draw.close_window(Draw2dWindowId::from_entity(window));
    }
    draw.begin_frame();
    draw.begin_windows();
}

fn extract_draw2d(mut draw: ResMut<Draw2d>, overlay: Res<Draw2dOverlay>, mut stats: ResMut<Draw2dStats>) {
    let _span = tracing::info_span!(target: "regia_quick", "draw2d_extract").entered();
    draw.end_frame();
    let mut shared = overlay.lock();
    draw.hand_over(&mut shared.frame);
    draw.hand_over_windows(&mut shared.windows);
    stats.frame += 1;
    stats.list = draw.stats();
    stats.gpu = shared.layer.gpu_stats();
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ui::Localization;
    use regia_ui::text::{Text, TextSpan, TextStyle};

    fn shaped(fonts: &mut TextSystem, s: &str, px: f32) -> ShapedText {
        let text = Text {
            spans: vec![TextSpan::lit(s).with_style(TextStyle {
                font_px: px,
                ..Default::default()
            })],
            ..Default::default()
        };
        fonts.shape(&text, 1.0, None, &Localization::default())
    }

    #[test]
    fn the_glyph_atlas_reuses_cached_glyphs() {
        let mut fonts = TextSystem::embedded_only();
        let run = shaped(&mut fonts, "FUEL 75", 18.0);
        let mut list = Draw2dList::new();
        let mut frame = Draw2dFrame::default();
        list.begin_frame();
        list.push_text(&mut fonts, &run, Vec2::new(10.0, 10.0), Color::WHITE);
        let n = list.instances().len();
        // The same run again, at another whole-pixel origin: the same cache keys (glyph, size,
        // sub-pixel bin), so the same atlas rects and no new rasterization.
        let after_first = list.stats();
        list.push_text(&mut fonts, &run, Vec2::new(10.0, 40.0), Color::WHITE);
        list.end_frame();
        list.hand_over(&mut frame);
        let first = list.stats();
        assert_eq!(n, 6, "six inked glyphs: {first:?}");
        assert_eq!(first.glyphs, 12, "{first:?}");
        assert_eq!(first.glyphs_cached, after_first.glyphs_cached, "{first:?}");
        assert_eq!(
            first.glyphs_rasterized, after_first.glyphs_rasterized,
            "{first:?}"
        );
        // Six inked glyphs (one atlas entry each, unless two share a key), plus the space when
        // the shaper emits one (rasterized once, then remembered as blank).
        assert!(first.glyphs_cached <= 6, "{first:?}");
        assert!(first.glyphs_rasterized <= 7, "{first:?}");
        let inst = list.instances();
        for (k, (a, b)) in inst[..n].iter().zip(&inst[n..]).enumerate() {
            assert_eq!(a.uv, b.uv, "glyph {k} samples the same atlas rect");
            assert_eq!(b.geo[1] - a.geo[1], 30.0);
        }
        assert_eq!(first.pages_staged, 1, "one page changed");
        assert_eq!(frame.pages_len, 1);

        for x in 0..3 {
            list.begin_frame();
            list.push_text(&mut fonts, &run, Vec2::new(20.0 + x as f32, 70.0), Color::WHITE);
            list.end_frame();
            list.hand_over(&mut frame);
            let again = list.stats();
            assert_eq!(again.glyphs, 6);
            assert_eq!(again.glyphs_cached, first.glyphs_cached, "frame {x}");
            assert_eq!(
                again.glyphs_rasterized, first.glyphs_rasterized,
                "nothing re-rasterized"
            );
            assert_eq!(again.pages_staged, 1, "no page is staged again");
            assert_eq!(frame.pages_len, 1, "the staged page waits for the layer");
        }
    }

    #[test]
    fn instances_carry_kind_clip_and_premultiplied_colour() {
        let mut list = Draw2dList::new();
        list.begin_frame();
        list.set_clip(Some(PxRect::new(1.0, 2.0, 3.0, 4.0)));
        list.push_box(
            PxRect::new(0.0, 0.0, 10.0, 10.0),
            Color::new(1.0, 0.5, 0.0, 0.5),
            2.0,
        );
        list.set_clip(None);
        list.push_round_segment(Vec2::ZERO, Vec2::new(5.0, 0.0), 3.0, Color::WHITE);
        let past_last = Draw2dImage(u8::try_from(IMAGE_SLOTS).expect("slot count fits a u8"));
        list.push_image(past_last, PxRect::default(), [0.0; 4], Color::WHITE);
        list.end_frame();
        let i = list.instances();
        assert_eq!(i.len(), 2, "an out-of-range image slot draws nothing");
        assert_eq!(i[0].color, [0.5, 0.25, 0.0, 0.5]);
        assert_eq!(i[0].clip, [1.0, 2.0, 4.0, 6.0]);
        assert_eq!(i[0].params, [kind::BOX, 2.0, 0.0, 0.0]);
        assert_eq!(i[1].clip, NO_CLIP);
        assert_eq!(i[1].params, [kind::SEGMENT, 1.5, 1.0, 0.0]);
        assert_eq!(
            std::mem::size_of::<Draw2dInstance>() as u64,
            Draw2dList::INSTANCE_BYTES
        );
        assert_eq!(Draw2dList::INSTANCE_BYTES, 80);
    }

    #[test]
    fn draw2d_lists_for_two_windows_do_not_share_a_primitive() {
        let mut draw = Draw2d::default();
        let a = Draw2dWindowId::from_raw(11);
        let b = Draw2dWindowId::from_raw(22);
        draw.draw_for_window(a)
            .push_box(PxRect::new(1.0, 2.0, 3.0, 4.0), Color::WHITE, 0.0);
        draw.draw_for_window(b)
            .push_box(PxRect::new(8.0, 9.0, 1.0, 1.0), Color::BLACK, 1.0);
        draw.push_box(PxRect::new(0.0, 0.0, 2.0, 2.0), Color::WHITE, 0.0);

        let a_geo = draw.draw_for_window(a).instances()[0].geo;
        let b_geo = draw.draw_for_window(b).instances()[0].geo;
        let unscoped_geo = draw.instances()[0].geo;
        assert_ne!(a_geo, b_geo);
        assert_eq!(draw.draw_for_window(a).instances().len(), 1);
        assert_eq!(draw.draw_for_window(b).instances().len(), 1);
        assert_eq!(draw.instances().len(), 1);
        assert_ne!(a_geo, unscoped_geo);
        assert!(!draw.draw_for_window(a).instances().iter().any(|i| i.geo == b_geo));
        assert!(!draw.draw_for_window(b).instances().iter().any(|i| i.geo == a_geo));
        assert!(!draw.instances().iter().any(|i| i.geo == a_geo || i.geo == b_geo));

        let mut staged = Vec::new();
        draw.hand_over_windows(&mut staged);
        assert_eq!(staged.len(), 2);
        assert_eq!(staged[0].window, a);
        assert_eq!(staged[0].frame.instances()[0].geo, a_geo);
        assert_eq!(staged[1].window, b);
        assert_eq!(staged[1].frame.instances()[0].geo, b_geo);

        draw.begin_windows();
        assert!(draw.draw_for_window(a).instances().is_empty());
        assert!(draw.draw_for_window(b).instances().is_empty());
        assert_eq!(
            draw.instances().len(),
            1,
            "clearing window lists does not touch the unscoped list"
        );
    }

    /// The colour page array grows when a later page first arrives; the pages uploaded before it
    /// must still be there.
    #[test]
    fn colour_pages_survive_the_growth_of_their_array() {
        let device = regia_render::RenderDevice::shared_headless().expect("headless GPU (lavapipe)");
        let shared = Draw2dOverlay::default();
        // Every frame draws all its glyphs again.
        shared.lock().layer.set_dirty_regions(false);
        let mut overlay = WindowOverlay::default();
        let pass = Draw2dPass {
            overlay: shared.clone(),
            window_layers: Vec::new(),
            tile_size: (256, 64),
        };
        overlay.insert(DRAW2D_OVERLAY_ORDER, "draw2d", Box::new(pass));
        const SIZE: u32 = 64;
        let shot = |page: u32, rgba: [u8; 4]| {
            // One colour glyph per page so far, each 16 px wide, sampling the middle of its page.
            let glyph = |slot: u32| Draw2dInstance {
                geo: [slot as f32 * 16.0, 0.0, slot as f32 * 16.0 + 16.0, 16.0],
                uv: [0.25, 0.25, 0.75, 0.75],
                color: [1.0; 4],
                clip: [0.0, 0.0, SIZE as f32, SIZE as f32],
                params: [kind::COLOR_GLYPH, 0.0, slot as f32, 0.0],
            };
            shared.lock().frame = Draw2dFrame {
                instances: (0..=page).map(glyph).collect(),
                pages: vec![StagedPage {
                    kind: 1,
                    page,
                    data: rgba.repeat((PAGE_SIZE * PAGE_SIZE) as usize),
                }],
                pages_len: 1,
                ..Draw2dFrame::default()
            };
            let format = wgpu::TextureFormat::Rgba8UnormSrgb;
            regia_render::clear_to_pixels_format(&device, [0.0; 4], SIZE, SIZE, format, Some(&overlay))
                .expect("readback")
                .as_chunks::<4>()
                .0
                .to_vec()
        };
        let first = shot(0, [255, 0, 0, 255]);
        assert_eq!(first[8 * 64 + 8], [255, 0, 0, 255]);
        let second = shot(1, [0, 255, 0, 255]);
        assert_eq!(second[8 * 64 + 24], [0, 255, 0, 255], "the new page");
        assert_eq!(
            second[8 * 64 + 8],
            [255, 0, 0, 255],
            "the page from before the growth"
        );
        let third = shot(2, [0, 0, 255, 255]);
        assert_eq!(
            [8, 24, 40].map(|x| third[8 * 64 + x]),
            [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
        );
    }

    #[test]
    fn a_closed_window_gives_its_list_back() {
        let mut app = App::new();
        app.add_plugins(Draw2dPlugin);
        // Not a window entity: such a list has no close to follow.
        let raw = Draw2dWindowId::from_raw(u64::MAX);
        app.world_mut().resource_mut::<Draw2d>().draw_for_window(raw);
        for _ in 0..3 {
            let window = app.world_mut().spawn(regia_platform::Window::default()).id();
            let id = Draw2dWindowId::from_entity(window);
            let mut draw = app.world_mut().resource_mut::<Draw2d>();
            draw.draw_for_window(id)
                .push_box(PxRect::new(0.0, 0.0, 8.0, 8.0), Color::WHITE, 0.0);
            app.update();
            let staged = |app: &App| -> Vec<Draw2dWindowId> {
                let shared = app.world().resource::<Draw2dOverlay>().lock();
                shared.windows.iter().map(|slot| slot.window).collect()
            };
            assert_eq!(staged(&app), [raw, id]);
            app.world_mut().despawn(window);
            app.update();
            assert_eq!(app.world().resource::<Draw2d>().windows.len(), 1);
            assert_eq!(staged(&app), [raw]);
        }
    }

    #[test]
    fn a_slot_past_the_last_is_an_error_not_a_panic() {
        const { assert!(IMAGE_SLOTS >= 16) };
        let image = || ImmediateImage {
            width: 1,
            height: 1,
            format: regia_render::ImmediateImageFormat::Rgba8SrgbPremultiplied,
            data: Arc::from(vec![255u8; 4]),
        };
        let mut list = Draw2dList::new();
        list.begin_frame();
        for slot in 0..16u8 {
            assert_eq!(
                list.try_set_image(Draw2dImage(slot), image()),
                Ok(()),
                "slot {slot}"
            );
            assert_eq!(
                list.try_push_image(Draw2dImage(slot), PxRect::default(), [0.0; 4], Color::WHITE),
                Ok(()),
                "slot {slot}"
            );
        }
        assert_eq!(list.instances().len(), 16);
        assert_eq!(list.instances()[15].params, [kind::IMAGE, 0.0, 0.0, 15.0]);

        let last = u8::try_from(IMAGE_SLOTS).expect("slot count fits a u8");
        for slot in [last, 16, 200, u8::MAX] {
            let err = Draw2dImageError::SlotOutOfRange { slot };
            assert_eq!(list.try_set_image(Draw2dImage(slot), image()), Err(err));
            assert_eq!(
                list.try_push_image(Draw2dImage(slot), PxRect::default(), [0.0; 4], Color::WHITE),
                Err(err)
            );
            list.set_image(Draw2dImage(slot), image());
            list.push_image(Draw2dImage(slot), PxRect::default(), [0.0; 4], Color::WHITE);
            assert!(err.to_string().contains(&slot.to_string()), "{err}");
        }
        assert_eq!(
            list.instances().len(),
            16,
            "an out-of-range slot adds no instance"
        );
        assert_eq!(list.stats().images, 16);
        list.end_frame();
        let mut frame = Draw2dFrame::default();
        list.hand_over(&mut frame);
        assert_eq!(frame.images.len(), 16, "an out-of-range slot stages no image");
    }

    #[test]
    fn draw2d_shader_validates() {
        regia_render::validate_wgsl_modules(&[("draw2d.wgsl", SHADER)]).expect("draw2d.wgsl validates");
    }
}
