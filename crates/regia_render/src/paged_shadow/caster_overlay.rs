// SPDX-License-Identifier: MPL-2.0
//! The dynamic caster overlay of the sun pages (ADR-10118, KI-RN-002).
//!
//! A caster that moves leaves the static pages: the cascade keeps a static depth layer holding
//! every caster that holds still, and the map the receivers sample is that layer with the moving
//! casters drawn on top. A page under a moving caster is rebuilt by copying its static depth into
//! the live map and drawing only the moving casters there; the static casters under it are not
//! drawn again. A caster that holds still for [`OVERLAY_REST_FRAMES`] updates rejoins the static
//! layer (one static redraw of its pages, as a move costs without the overlay).
//!
//! This module decides, on the CPU, which casters are in the overlay and which live-map pages
//! each cascade must rebuild. The frame does the GPU work (`frame/shadow_passes.rs`).
//!
//! ## Provenance
//!
//! Splitting a cached shadow map into a static layer and per-frame dynamic casters merged over
//! a copy of it is the scheme of the public "cached shadow maps" literature (for example
//! "Shadow Caching" in GPU Pro 360 Guide to Shadows, and Valient's "Practical Real-Time Shadows",
//! GDC 2013 talk notes on caching static geometry). The classification by motion, the page
//! bookkeeping and the code are Regia Engine's.

use super::{
    Aabb2, CasterPose, KeyMap, PageId, ShadowCaster, SunPageCache, cover_into, matrices_match, same_bits,
};

/// Updates a caster in the overlay must hold still (bit for bit) before it rejoins the static
/// layer: one second at 60 Hz. A unit that pauses for less keeps costing only its own draws.
pub(crate) const OVERLAY_REST_FRAMES: u32 = 60;

/// Cascades the overlay tracks (the frame's `CASCADE_COUNT`).
const CASCADES: usize = 4;

/// One caster in the overlay.
#[derive(Clone, Copy, Debug)]
struct Member {
    /// Consecutive updates it held still.
    rest: u32,
    /// Its position in this update's list.
    index: u32,
    /// Seen in this update's list.
    seen: bool,
    /// Per cascade: the footprint its overlay draw last went into the live map with.
    drawn: [Option<Aabb2>; CASCADES],
    /// Per cascade: the pose that draw used. A member whose footprint and pose are within the
    /// static pages' keep tolerance of what its last draw used already stands in the live pages
    /// (the same staleness the static cache keeps), so its pages are not rebuilt for it
    /// (ADR-11460).
    drawn_pose: [Option<CasterPose>; CASCADES],
    /// No cascade rebuilt its pages for it in the last [`CasterOverlay::cascade_pages`] round: it
    /// held still within the keep tolerance, which counts as rest like a bit-for-bit still update.
    settled: bool,
}

/// What one overlay update decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OverlayChanges {
    /// Casters that moved and left the static layer this update.
    pub(crate) demoted: u32,
    /// Casters that held still long enough, or left the list or the overlay's reach, and left
    /// the overlay this update.
    pub(crate) released: u32,
}

/// The overlay's casters and the live-map pages they drew into.
#[derive(Clone, Debug, Default)]
pub(crate) struct CasterOverlay {
    members: KeyMap<u64, Member>,
    /// Last update's caster list, by position (motion is a bit change against it).
    prev: Vec<ShadowCaster>,
    /// Per cascade: footprints of casters that left the overlay since that cascade's pages were
    /// last rebuilt. Their pages hold overlay depth the static layer must replace.
    released: [Vec<Aabb2>; CASCADES],
    /// Per caster position of the last [`Self::classify`]: in the overlay.
    flags: Vec<bool>,
    /// Per cascade: this update's light matrix ([`Self::set_light_vps`]), which sets the keep
    /// tolerance [`Self::cascade_pages`] holds a resting member to (`None`: no tolerance).
    light_vps: [Option<[[f32; 4]; 4]>; CASCADES],
}

impl CasterOverlay {
    /// Drops every member and footprint (the live and static maps were rebuilt or freed).
    pub(crate) fn clear(&mut self) {
        self.members.clear();
        self.prev.clear();
        self.flags.clear();
        for list in &mut self.released {
            list.clear();
        }
    }

    /// The live map differs from the static layer somewhere, or will after this update: the
    /// frame must draw the static casters into the static layer and rebuild the live pages.
    #[must_use]
    pub(crate) fn active(&self) -> bool {
        !self.members.is_empty() || self.released.iter().any(|list| !list.is_empty())
    }

    /// This update's light matrix per cascade (missing cascades get no keep tolerance), read by
    /// [`Self::cascade_pages`].
    pub(crate) fn set_light_vps(&mut self, light_vps: &[[[f32; 4]; 4]]) {
        for (k, slot) in self.light_vps.iter_mut().enumerate() {
            *slot = light_vps.get(k).copied();
        }
    }

    /// Casters in the overlay.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.members.len()
    }

    /// Per position of the last [`Self::classify`]'s list: the caster is in the overlay.
    #[must_use]
    pub(crate) fn flags(&self) -> &[bool] {
        &self.flags
    }

    /// Sorts `casters` into the overlay and the static layer for this update.
    ///
    /// `eligible(i)`: caster `i` may join the overlay (a mesh draw the frame draws itself, not a
    /// cluster set or a shared draw). `moved(i)`: caster `i` changed against the static pages'
    /// reference by more than their tolerance (the move that would dirty its pages); asked only
    /// for eligible casters whose bits changed since the last update.
    pub(crate) fn classify(
        &mut self,
        casters: &[ShadowCaster],
        eligible: impl Fn(usize) -> bool,
        moved: impl Fn(usize) -> bool,
    ) -> OverlayChanges {
        let mut changes = OverlayChanges::default();
        for member in self.members.values_mut() {
            member.seen = false;
        }
        self.flags.clear();
        self.flags.resize(casters.len(), false);
        for (i, caster) in casters.iter().enumerate() {
            let still = self.prev.get(i).is_some_and(|prev| same_bits(prev, caster));
            let ok = eligible(i);
            if let Some(member) = self.members.get_mut(&caster.id) {
                member.seen = true;
                member.index = i as u32;
                // Still bit for bit, or within the keep tolerance of its last overlay draw in every
                // cascade (a sub-tolerance creep the static cache would keep too, ADR-11460).
                member.rest = if still || member.settled {
                    member.rest.saturating_add(1)
                } else {
                    0
                };
                member.settled = true;
                if ok && member.rest < OVERLAY_REST_FRAMES {
                    self.flags[i] = true;
                }
                continue;
            }
            if ok && !still && moved(i) {
                self.members.insert(
                    caster.id,
                    Member {
                        rest: 0,
                        index: i as u32,
                        seen: true,
                        drawn: [None; CASCADES],
                        drawn_pose: [None; CASCADES],
                        settled: true,
                    },
                );
                self.flags[i] = true;
                changes.demoted += 1;
            }
        }
        // Members that held still, left the list or lost eligibility rejoin the static layer;
        // the live pages their overlay draws went into are rebuilt from it.
        let flags = &self.flags;
        let released = &mut self.released;
        self.members.retain(|_, member| {
            let keep = member.seen && flags.get(member.index as usize).copied().unwrap_or(false);
            if !keep {
                for (list, drawn) in released.iter_mut().zip(member.drawn) {
                    list.extend(drawn);
                }
                changes.released += 1;
            }
            keep
        });
        self.prev.clear();
        self.prev.extend_from_slice(casters);
        changes
    }

    /// The live-map pages cascade `cascade` rebuilds this update: the pages its static layer
    /// redraws (`static_dirty`, which the live map must take over), the pages each overlay
    /// caster that moved since its last draw in this cascade covers now and covered then, and
    /// the pages of casters that left the overlay. `footprint(i)` is caster `i`'s footprint in
    /// this cascade (`None` outside it); the cascade's matrix comes from [`Self::set_light_vps`].
    /// A member within the static pages' keep tolerance of its last draw here (the
    /// footprint nearly the same and the pose within `PAGE_MOVE_TOLERANCE_UV`, the static
    /// cache's own test) costs no page: its depth is already in the live map, and a page rebuilt
    /// for another reason draws it again with every overlay caster over the page (ADR-11460).
    ///
    /// With `full` (the static layer was redrawn whole, or the cascade matrix moved) the whole
    /// cascade is rebuilt: `out` is left empty and `true` is returned.
    pub(crate) fn cascade_pages(
        &mut self,
        cascade: usize,
        full: bool,
        static_dirty: &[PageId],
        pages_per_axis: u32,
        footprint: impl Fn(usize) -> Option<([f32; 2], [f32; 2])>,
        out: &mut Vec<(u32, u32)>,
    ) -> bool {
        out.clear();
        let Some(released) = self.released.get_mut(cascade) else {
            return false;
        };
        let now_of = |member: &Member| footprint(member.index as usize).map(|(min, max)| Aabb2 { min, max });
        // The pose each member has this update (the list `classify` saw last).
        let prev = &self.prev;
        let pose_of = |member: &Member| prev.get(member.index as usize).map(|caster| caster.pose);
        let tolerance_m = self
            .light_vps
            .get(cascade)
            .copied()
            .flatten()
            .map_or(0.0, |vp| super::PAGE_MOVE_TOLERANCE_UV / super::uv_per_metre(&vp));
        if full {
            released.clear();
            for member in self.members.values_mut() {
                member.drawn[cascade] = now_of(member);
                member.drawn_pose[cascade] = pose_of(member);
            }
            return true;
        }
        for page in static_dirty
            .iter()
            .filter(|page| page.cascade as usize == cascade)
        {
            out.push((page.x, page.y));
        }
        for old in released.drain(..) {
            cover_into(out, old, pages_per_axis);
        }
        for member in self.members.values_mut() {
            let now = now_of(member);
            let pose = pose_of(member);
            let held = match (member.drawn[cascade], now, member.drawn_pose[cascade], pose) {
                (Some(old), Some(now), Some(drawn), Some(pose)) => {
                    old.nearly_same(now) && drawn.displacement_bound(&pose) <= tolerance_m
                }
                (None, None, _, _) => true,
                _ => false,
            };
            if held {
                // Keep the reference it was drawn with, as the static cache keeps its own.
                continue;
            }
            member.settled = false;
            let covered = match (member.drawn[cascade], now) {
                (Some(old), Some(now)) => Some(old.union(now)),
                (old, now) => old.or(now),
            };
            if let Some(covered) = covered {
                cover_into(out, covered, pages_per_axis);
            }
            member.drawn[cascade] = now;
            member.drawn_pose[cascade] = pose;
        }
        out.sort_unstable();
        out.dedup();
        false
    }
}

impl SunPageCache {
    /// Whether `caster`, at footprint `footprint(cascade)` in each cascade of its mask, is
    /// farther from the reference its static pages hold than their keep tolerance: the move
    /// that [`Self::update_with_footprints`] would answer by redrawing its pages. A cascade with
    /// no reference for it (new, or rebuilt and not yet compared) or whose matrix moved since
    /// its pages were drawn has no say.
    pub(crate) fn reference_moved(
        &self,
        caster: &ShadowCaster,
        light_vps: &[[[f32; 4]; 4]],
        footprint: impl Fn(usize) -> Option<([f32; 2], [f32; 2])>,
    ) -> bool {
        self.cascades
            .iter()
            .zip(light_vps)
            .enumerate()
            .any(|(k, (cascade, vp))| {
                let bit = 1u8 << k.min(7);
                if caster.cascades & bit == 0
                    || !cascade.has_vp
                    || cascade.deferred
                    || !matrices_match(cascade.light_vp, *vp)
                {
                    return false;
                }
                let (Some(&(old, old_pose)), Some((min, max))) =
                    (cascade.casters.get(&caster.id), footprint(k))
                else {
                    return false;
                };
                let tolerance_m = super::PAGE_MOVE_TOLERANCE_UV / super::uv_per_metre(vp);
                !(old.nearly_same(Aabb2 { min, max })
                    && old_pose.displacement_bound(&caster.pose) <= tolerance_m)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Aabb3, CasterPose, project_aabb_to_shadow_uv};
    use super::*;

    fn ortho() -> [[f32; 4]; 4] {
        // Light looking down -Y over a 20 m square: x -> clip x, z -> clip y.
        let s = 0.1;
        [
            [s, 0.0, 0.0, 0.0],
            [0.0, 0.0, -0.05, 0.0],
            [0.0, s, 0.0, 0.0],
            [0.0, 0.0, 0.5, 1.0],
        ]
    }

    fn caster(id: u64, x: f32) -> ShadowCaster {
        let mut model = [[0.0; 4]; 4];
        model[0][0] = 1.0;
        model[1][1] = 1.0;
        model[2][2] = 1.0;
        model[3] = [x, 0.5, 0.0, 1.0];
        ShadowCaster {
            id,
            aabb: Aabb3::from_center_half([x, 0.5, 0.0], [0.5, 0.5, 0.5]),
            cascades: 1,
            pose: CasterPose {
                model,
                center: [0.0; 3],
                radius: 0.87,
            },
            dynamic: false,
            is_static: false,
        }
    }

    /// One frame of the frame's flow: classify against the static cache, update the static
    /// cache with the static casters only, then the cascade's live pages.
    fn step(
        overlay: &mut CasterOverlay,
        cache: &mut SunPageCache,
        casters: &[ShadowCaster],
    ) -> (OverlayChanges, Vec<PageId>, Vec<(u32, u32)>, bool) {
        let vps = [ortho()];
        let fp = |c: &ShadowCaster| Some(project_aabb_to_shadow_uv(c.aabb, vps[0]));
        let changes = overlay.classify(
            casters,
            |_| true,
            |i| cache.reference_moved(&casters[i], &vps, |_| fp(&casters[i])),
        );
        let statics: Vec<ShadowCaster> = casters
            .iter()
            .zip(overlay.flags())
            .filter(|(_, in_overlay)| !**in_overlay)
            .map(|(c, _)| *c)
            .collect();
        let update = cache.update(&statics, &vps);
        overlay.set_light_vps(&vps);
        let mut pages = Vec::new();
        let full = overlay.cascade_pages(
            0,
            update.cascade_full_redraw[0],
            &update.dirty,
            8,
            |i| fp(&casters[i]),
            &mut pages,
        );
        (changes, update.dirty, pages, full)
    }

    #[test]
    fn a_mover_leaves_the_static_pages_after_one_redraw() {
        let mut overlay = CasterOverlay::default();
        let mut cache = SunPageCache::new(1, 8);
        let world = [caster(1, -6.0), caster(2, 4.0), caster(3, 7.0)];
        let mover = |x: f32| {
            let mut list = world.to_vec();
            list.insert(1, caster(9, x));
            list
        };
        let (_, _, _, full) = step(&mut overlay, &mut cache, &mover(0.0));
        assert!(full, "the first update rebuilds the cascade");
        let (changes, dirty, pages, _) = step(&mut overlay, &mut cache, &mover(0.0));
        assert_eq!(
            (changes, dirty.len(), pages.len()),
            (OverlayChanges::default(), 0, 0)
        );
        assert!(!overlay.active());
        // The move: the mover leaves the static layer (its old pages redraw without it there).
        let (changes, dirty, pages, _) = step(&mut overlay, &mut cache, &mover(0.4));
        assert_eq!(changes.demoted, 1);
        assert!(
            !dirty.is_empty(),
            "the static layer drops the mover's old pages once"
        );
        assert!(pages.len() >= dirty.len());
        // Every later move redraws no static page; the live pages follow the mover.
        for step_index in 0..20 {
            let x = 0.4 + 0.3 * (step_index + 1) as f32;
            let (changes, dirty, pages, full) = step(&mut overlay, &mut cache, &mover(x));
            assert_eq!(changes, OverlayChanges::default(), "step {step_index}");
            assert!(dirty.is_empty(), "step {step_index}: static pages {dirty:?}");
            assert!(!pages.is_empty() && !full, "step {step_index}");
            assert_eq!(overlay.len(), 1);
        }
        // It holds still: after the rest its pages rebuild once, it rejoins the static layer.
        let rest_x = 0.4 + 0.3 * 21.0;
        let mut rejoined = None;
        for frame in 0..OVERLAY_REST_FRAMES + 2 {
            let (changes, dirty, pages, _) = step(&mut overlay, &mut cache, &mover(rest_x));
            if changes.released == 1 {
                assert!(
                    !dirty.is_empty() && !pages.is_empty(),
                    "the static layer takes it back"
                );
                rejoined = Some(frame);
            }
        }
        assert_eq!(rejoined, Some(OVERLAY_REST_FRAMES));
        assert!(!overlay.active());
        let (_, dirty, pages, _) = step(&mut overlay, &mut cache, &mover(rest_x));
        assert!(dirty.is_empty() && pages.is_empty());
    }

    #[test]
    fn a_sub_tolerance_creep_stays_static_and_a_gone_member_is_rebuilt() {
        let mut overlay = CasterOverlay::default();
        let mut cache = SunPageCache::new(1, 8);
        let list = |x: f32| vec![caster(1, -6.0), caster(9, x)];
        step(&mut overlay, &mut cache, &list(0.0));
        step(&mut overlay, &mut cache, &list(0.0));
        // A move far below a texel keeps the pages (the static cache's own tolerance).
        let (changes, dirty, _, _) = step(&mut overlay, &mut cache, &list(1.0e-6));
        assert_eq!((changes.demoted, dirty.len()), (0, 0));
        step(&mut overlay, &mut cache, &list(1.0));
        assert_eq!(overlay.len(), 1);
        // The member leaves the list: its live pages are rebuilt from the static layer.
        let (changes, dirty, pages, _) = step(&mut overlay, &mut cache, &list(1.0)[..1]);
        assert_eq!(changes.released, 1);
        assert!(dirty.is_empty(), "it was not in the static layer: {dirty:?}");
        assert!(!pages.is_empty(), "its overlay pages are rebuilt");
        assert!(!overlay.active());
    }

    /// ADR-11460 (gate v080rc2 `scatter_frame::rock_shadow_pages_stay_clean_while_rocks_fade`): a
    /// member that holds still, or creeps far below the static pages' keep tolerance (a fading
    /// scatter rock), rebuilds no live page while it rests and rejoins the static layer on time;
    /// only its moves and its return cost pages.
    #[test]
    fn a_resting_or_creeping_member_rebuilds_no_page_until_it_rejoins() {
        for creep in [0.0, 1.0e-6] {
            let mut overlay = CasterOverlay::default();
            let mut cache = SunPageCache::new(1, 8);
            let list = |x: f32| vec![caster(1, -6.0), caster(9, x), caster(2, 4.0)];
            step(&mut overlay, &mut cache, &list(0.0));
            step(&mut overlay, &mut cache, &list(0.0));
            let (changes, _, pages, _) = step(&mut overlay, &mut cache, &list(0.6));
            assert_eq!(changes.demoted, 1);
            assert!(!pages.is_empty(), "the move rebuilds its old and new pages");
            // A second move: the live pages follow it.
            let (_, _, pages, _) = step(&mut overlay, &mut cache, &list(1.2));
            assert!(!pages.is_empty());
            let mut rebuilt = Vec::new();
            let mut rejoined = None;
            for frame in 0..OVERLAY_REST_FRAMES + 2 {
                let x = 1.2 + creep * (frame % 2) as f32;
                let (changes, dirty, pages, full) = step(&mut overlay, &mut cache, &list(x));
                assert!(!full);
                if changes.released == 1 {
                    assert!(
                        !dirty.is_empty() && !pages.is_empty(),
                        "the static layer takes it back"
                    );
                    rejoined = Some(frame);
                } else if !pages.is_empty() || !dirty.is_empty() {
                    rebuilt.push((frame, dirty.len(), pages.len()));
                }
            }
            assert!(
                rebuilt.is_empty(),
                "creep {creep}: frames that rebuilt pages for a member at rest: {rebuilt:?}"
            );
            // Frame 0 is already its first update at rest (the move was the step before).
            assert_eq!(rejoined, Some(OVERLAY_REST_FRAMES - 1), "creep {creep}");
            assert!(!overlay.active());
        }
    }

    #[test]
    fn a_matrix_change_rebuilds_the_whole_cascade_and_demotes_nothing() {
        let mut overlay = CasterOverlay::default();
        let mut cache = SunPageCache::new(1, 8);
        let casters = [caster(1, 0.0), caster(2, 3.0)];
        step(&mut overlay, &mut cache, &casters);
        step(&mut overlay, &mut cache, &casters);
        let mut moved_vp = ortho();
        moved_vp[3][0] += 0.25;
        let fp = |c: &ShadowCaster| Some(project_aabb_to_shadow_uv(c.aabb, moved_vp));
        // The caster moved too, but against a matrix that moved: no reference to judge by.
        let mut list = casters;
        list[0] = caster(1, 0.5);
        let changes = overlay.classify(
            &list,
            |_| true,
            |i| cache.reference_moved(&list[i], &[moved_vp], |_| fp(&list[i])),
        );
        assert_eq!(changes.demoted, 0);
        let update = cache.update(&list, &[moved_vp]);
        overlay.set_light_vps(&[moved_vp]);
        let mut pages = Vec::new();
        assert!(overlay.cascade_pages(
            0,
            update.cascade_full_redraw[0],
            &update.dirty,
            8,
            |i| fp(&list[i]),
            &mut pages
        ));
        assert!(pages.is_empty());
    }
}
