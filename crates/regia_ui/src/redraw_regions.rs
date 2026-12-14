// SPDX-License-Identifier: MPL-2.0
//! Redraw-region debug overlay (ADR-13273): flashes the screen rect of every UI subtree the
//! extract pass walked again this frame, so a UI that redraws more than it should shows up.
//!
//! Extract keeps one cached quad list per top-level subtree (a child of a [`crate::UiRoot`]) and
//! walks a subtree again only when something inside it changed, or rebuilds everything when the
//! window, the image set or the group-layer budget changed. Each walked subtree is one region: the
//! bounding rect of the quads it emitted, in physical window pixels. A region stays on screen for
//! [`UiRedrawRegions::hold_frames`] extracts and fades out; a subtree that keeps redrawing keeps
//! its region lit. A steady UI draws nothing.
//!
//! Turn it on with the [`UiRedrawRegions`] resource, `ui.debug_overlay { redraw_regions: true }`
//! (`book/agents/ui-debug-overlay.md`) or a launch with `--debug-overlays=redraw_regions`
//! (`regia_framework::launch_overlays`). It does not need [`crate::debug_overlay::UiDebugOverlay`].
//! Only window lists are tracked: camera-texture and world-space roots are not on the window.

use regia_app::prelude::*;

use crate::color::UiColor;
use crate::draw::UiQuad;

/// Draw depth of the regions: above the UI and the layout overlay.
const REGION_Z: f32 = 1.0e6 + 1.0;
/// Outline width in physical px.
const OUTLINE_PX: f32 = 2.0;
/// Region outline at full strength.
const OUTLINE: UiColor = UiColor([1.0, 0.2, 0.65, 0.95]);
/// Region fill at full strength.
const FILL: UiColor = UiColor([1.0, 0.2, 0.65, 0.18]);
/// Extracts a region stays visible by default.
pub const DEFAULT_HOLD_FRAMES: u32 = 12;
/// Most regions kept at once; the oldest go first.
pub const MAX_REGIONS: usize = 512;

/// One redrawn rect and how many extracts ago it was redrawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RedrawRegion {
    /// `[x, y, w, h]` in physical window px.
    pub rect: [f32; 4],
    /// Extracts since the redraw (0 on the frame it happened).
    pub age: u32,
}

/// The redraw-region overlay's switch and state.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct UiRedrawRegions {
    /// Draw the regions.
    pub enabled: bool,
    /// Extracts a region stays visible (at least 1).
    pub hold_frames: u32,
    regions: Vec<RedrawRegion>,
    marked: u64,
}

impl Default for UiRedrawRegions {
    fn default() -> Self {
        Self {
            enabled: false,
            hold_frames: DEFAULT_HOLD_FRAMES,
            regions: Vec::new(),
            marked: 0,
        }
    }
}

impl UiRedrawRegions {
    /// The overlay switched on, with the default hold.
    #[must_use]
    pub fn on() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// The regions shown now.
    #[must_use]
    pub fn regions(&self) -> &[RedrawRegion] {
        &self.regions
    }

    /// Regions recorded since the overlay was created (redrawn subtrees while enabled).
    #[must_use]
    pub fn marked(&self) -> u64 {
        self.marked
    }

    /// One extract: ages the shown regions, drops the expired ones and adds `fresh` at age 0.
    /// Disabled, it forgets every region and records nothing.
    pub fn advance(&mut self, fresh: &[[f32; 4]]) {
        if !self.enabled {
            self.regions.clear();
            return;
        }
        let hold = self.hold_frames.max(1);
        for region in &mut self.regions {
            region.age = region.age.saturating_add(1);
        }
        self.regions.retain(|r| r.age < hold);
        for rect in fresh {
            if !rect.iter().all(|v| v.is_finite()) || rect[2] <= 0.0 || rect[3] <= 0.0 {
                continue;
            }
            self.marked = self.marked.saturating_add(1);
            // The same rect redrawn again is one region, lit again.
            if let Some(same) = self.regions.iter_mut().find(|r| r.rect == *rect) {
                same.age = 0;
            } else {
                self.regions.push(RedrawRegion { rect: *rect, age: 0 });
            }
        }
        if self.regions.len() > MAX_REGIONS {
            // Oldest first out: sort by age, newest first, keep the cap.
            self.regions.sort_by_key(|r| r.age);
            self.regions.truncate(MAX_REGIONS);
        }
    }

    /// The overlay quads of the shown regions: a faint fill and an outline, fading with age.
    #[must_use]
    pub fn quads(&self) -> Vec<UiQuad> {
        if !self.enabled {
            return Vec::new();
        }
        let hold = self.hold_frames.max(1) as f32;
        let mut out = Vec::with_capacity(self.regions.len() * 2);
        for region in &self.regions {
            let fade = (1.0 - region.age as f32 / hold).clamp(0.0, 1.0);
            let scaled = |c: UiColor| UiColor([c.0[0], c.0[1], c.0[2], c.0[3] * fade]);
            let pos = [region.rect[0], region.rect[1]];
            let size = [region.rect[2], region.rect[3]];
            out.push(UiQuad {
                z: REGION_Z,
                ..UiQuad::fill(pos, size, scaled(FILL))
            });
            out.push(UiQuad {
                color: UiColor::TRANSPARENT,
                color2: scaled(OUTLINE),
                border_width: [OUTLINE_PX; 4],
                z: REGION_Z,
                ..UiQuad::fill(pos, size, UiColor::TRANSPARENT)
            });
        }
        out
    }
}

/// The bounding rect `[x, y, w, h]` of `quads` (the ones with a finite, non-empty size), `None`
/// when there is none.
#[must_use]
pub fn bounds(quads: &[UiQuad]) -> Option<[f32; 4]> {
    let mut lo = [f32::INFINITY; 2];
    let mut hi = [f32::NEG_INFINITY; 2];
    for quad in quads {
        let ok = quad.pos.iter().chain(quad.size.iter()).all(|v| v.is_finite())
            && quad.size[0] > 0.0
            && quad.size[1] > 0.0;
        if !ok {
            continue;
        }
        for axis in 0..2 {
            lo[axis] = lo[axis].min(quad.pos[axis]);
            hi[axis] = hi[axis].max(quad.pos[axis] + quad.size[axis]);
        }
    }
    (lo[0] < hi[0] && lo[1] < hi[1]).then(|| [lo[0], lo[1], hi[0] - lo[0], hi[1] - lo[1]])
}

/// Extract's per-frame step: advances the overlay with the subtrees redrawn this extract
/// (`fresh`, empty on a clean frame) and returns its quads. Empty without the resource.
pub(crate) fn advance(world: &mut World, fresh: &[[f32; 4]]) -> Vec<UiQuad> {
    let Some(mut regions) = world.get_resource_mut::<UiRedrawRegions>() else {
        return Vec::new();
    };
    if !regions.enabled && regions.regions.is_empty() {
        return Vec::new();
    }
    let _span = tracing::trace_span!("ui_redraw_regions").entered();
    regions.advance(fresh);
    regions.quads()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_cover_every_drawn_quad_and_skip_empty_ones() {
        let quads = [
            UiQuad::fill([10.0, 20.0], [30.0, 5.0], UiColor::WHITE),
            UiQuad::fill([5.0, 40.0], [10.0, 10.0], UiColor::WHITE),
            UiQuad::fill([500.0, 500.0], [0.0, 10.0], UiColor::WHITE),
            UiQuad::fill([f32::NAN, 0.0], [10.0, 10.0], UiColor::WHITE),
        ];
        assert_eq!(bounds(&quads), Some([5.0, 20.0, 35.0, 30.0]));
        assert_eq!(bounds(&quads[2..]), None);
        assert_eq!(bounds(&[]), None);
    }

    #[test]
    fn regions_fade_and_expire_after_the_hold() {
        let mut overlay = UiRedrawRegions {
            hold_frames: 3,
            ..UiRedrawRegions::on()
        };
        overlay.advance(&[[0.0, 0.0, 10.0, 10.0], [0.0, 0.0, -1.0, 4.0]]);
        assert_eq!(overlay.regions().len(), 1, "the empty rect is skipped");
        assert_eq!(overlay.marked(), 1);
        let first = overlay.quads();
        assert_eq!(first.len(), 2, "fill and outline");
        overlay.advance(&[]);
        let second = overlay.quads();
        assert!(second[1].color2.0[3] < first[1].color2.0[3], "fades");
        overlay.advance(&[]);
        assert_eq!(overlay.regions().len(), 1);
        overlay.advance(&[]);
        assert!(overlay.regions().is_empty(), "gone after 3 extracts");
        assert!(overlay.quads().is_empty());
    }

    #[test]
    fn a_rect_redrawn_again_is_one_region_lit_again_and_the_cap_holds() {
        let mut overlay = UiRedrawRegions::on();
        let rect = [1.0, 2.0, 3.0, 4.0];
        overlay.advance(&[rect]);
        overlay.advance(&[]);
        overlay.advance(&[rect]);
        assert_eq!(overlay.regions(), &[RedrawRegion { rect, age: 0 }]);
        assert_eq!(overlay.marked(), 2);
        let many: Vec<[f32; 4]> = (0..MAX_REGIONS + 40).map(|i| [i as f32, 0.0, 1.0, 1.0]).collect();
        overlay.advance(&many);
        assert_eq!(overlay.regions().len(), MAX_REGIONS);
    }

    #[test]
    fn disabled_draws_nothing_and_forgets() {
        let mut overlay = UiRedrawRegions::on();
        overlay.advance(&[[0.0, 0.0, 5.0, 5.0]]);
        overlay.enabled = false;
        assert!(overlay.quads().is_empty());
        overlay.advance(&[[0.0, 0.0, 5.0, 5.0]]);
        assert!(overlay.regions().is_empty());
        assert_eq!(overlay.marked(), 1, "nothing recorded while off");
        let mut world = World::new();
        assert!(
            advance(&mut world, &[[0.0, 0.0, 5.0, 5.0]]).is_empty(),
            "no resource"
        );
    }
}
