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
    Aabb2, CasterPose, KeyMap, PageId, ShadowCaster, SunPageCache, cover_range, matrices_match, same_bits,
};

/// Updates a caster in the overlay must hold still (bit for bit) before it rejoins the static
/// layer: one second at 60 Hz. A unit that pauses for less keeps costing only its own draws.
pub(crate) const OVERLAY_REST_FRAMES: u32 = 60;

/// Cascades the overlay tracks (the frame's `CASCADE_COUNT`).
const CASCADES: usize = 4;

/// One caster in the overlay. What its last draws used is kept apart, per cascade
/// ([`CascadeDraws`]), so a cascade's pass reads only its own references.
#[derive(Clone, Copy, Debug)]
struct Member {
    /// The caster's id.
    id: u64,
    /// Consecutive updates it held still.
    rest: u32,
    /// Its position in this update's list.
    index: u32,
    /// Seen in this update's list.
    seen: bool,
    /// No cascade rebuilt its pages for it in the last [`CasterOverlay::cascades_pages`] round: it
    /// held still within the keep tolerance, which counts as rest like a bit-for-bit still update.
    settled: bool,
}

/// What the overlay's members were last drawn with in one cascade, by member position. A member
/// whose footprint and pose are within the static pages' keep tolerance of what its last draw
/// used already stands in the live pages (the same staleness the static cache keeps), so its
/// pages are not rebuilt for it (ADR-11460).
#[derive(Clone, Debug, Default)]
struct CascadeDraws {
    /// The footprint its overlay draw last went into the live map with.
    uv: Vec<Option<Aabb2>>,
    /// The pose that draw used. Read only for a member whose footprint held.
    pose: Vec<Option<CasterPose>>,
}

/// No member: the cached position of a caster that was not in the overlay.
const NO_MEMBER: u32 = u32::MAX;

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
    members: Vec<Member>,
    /// Per cascade, by member position: what the member was last drawn with.
    drawn: [CascadeDraws; CASCADES],
    /// Member position by caster id.
    by_id: KeyMap<u64, u32>,
    /// Per caster position of the last [`Self::classify`]: its member position then
    /// ([`NO_MEMBER`] for none). A hint that saves the lookup by id; checked against the id.
    slots: Vec<u32>,
    /// Last update's caster list, by position (motion is a bit change against it).
    prev: Vec<ShadowCaster>,
    /// Per cascade: footprints of casters that left the overlay since that cascade's pages were
    /// last rebuilt. Their pages hold overlay depth the static layer must replace.
    released: [Vec<Aabb2>; CASCADES],
    /// Per caster position of the last [`Self::classify`]: in the overlay.
    flags: Vec<bool>,
    /// Per cascade: this update's light matrix ([`Self::set_light_vps`]), which sets the keep
    /// tolerance [`Self::cascades_pages`] holds a resting member to (`None`: no tolerance).
    light_vps: [Option<[[f32; 4]; 4]>; CASCADES],
    /// Per cascade: [`Self::cascades_pages`]'s page marks, column by column; all clear between
    /// calls. One grid per cascade, so cascades can run side by side.
    marks: [Vec<bool>; CASCADES],
    /// Per cascade: [`Self::cascades_pages`]'s list of members that moved past tolerance; empty
    /// between calls. Kept here so a steady crowd reuses the lists instead of growing new ones.
    unsettled: [Vec<u32>; CASCADES],
}

/// One cascade's request to [`CasterOverlay::cascades_pages`] and its answer.
#[derive(Clone, Debug, Default)]
pub(crate) struct CascadeRound {
    /// The cascade.
    pub(crate) cascade: usize,
    /// The static layer was redrawn whole, or the cascade matrix moved.
    pub(crate) full: bool,
    /// The live-map pages to rebuild, sorted by `(x, y)` (empty when `whole`).
    pub(crate) pages: Vec<(u32, u32)>,
    /// The whole cascade is rebuilt.
    pub(crate) whole: bool,
}

/// What one cascade's page round reads of the overlay, shared by every cascade.
#[derive(Clone, Copy)]
struct RoundInputs<'a> {
    members: &'a [Member],
    /// The list [`CasterOverlay::classify`] saw last: each member's pose this update.
    prev: &'a [ShadowCaster],
    static_dirty: &'a [PageId],
    pages_per_axis: u32,
}

/// What one cascade's page round changes: that cascade's own state only.
struct RoundState<'a> {
    released: &'a mut Vec<Aabb2>,
    draws: &'a mut CascadeDraws,
    marks: &'a mut Vec<bool>,
    /// Member positions that rebuilt a page here (they did not hold still within tolerance).
    unsettled: &'a mut Vec<u32>,
}

/// One cascade of [`CasterOverlay::cascades_pages`] (which see). Members that rebuilt a page are
/// listed in `state.unsettled` rather than marked, so cascades can run on separate threads and
/// the marks merge afterwards in any order.
fn cascade_round(
    inputs: RoundInputs<'_>,
    state: RoundState<'_>,
    light_vp: Option<[[f32; 4]; 4]>,
    cascade: usize,
    full: bool,
    footprint: impl Fn(usize) -> Option<([f32; 2], [f32; 2])>,
    out: &mut Vec<(u32, u32)>,
) -> bool {
    let RoundInputs {
        members,
        prev,
        static_dirty,
        pages_per_axis,
    } = inputs;
    let RoundState {
        released,
        draws,
        marks,
        unsettled,
    } = state;
    out.clear();
    let now_of = |member: &Member| footprint(member.index as usize).map(|(min, max)| Aabb2 { min, max });
    // The pose each member has this update (the list `classify` saw last).
    let pose_of = |member: &Member| prev.get(member.index as usize).map(|caster| caster.pose);
    let tolerance_m = light_vp.map_or(0.0, |vp| super::PAGE_MOVE_TOLERANCE_UV / super::uv_per_metre(&vp));
    if full {
        released.clear();
        for ((member, uv), drawn_pose) in members.iter().zip(&mut draws.uv).zip(&mut draws.pose) {
            *uv = now_of(member);
            *drawn_pose = pose_of(member);
        }
        return true;
    }
    // The covered pages as marks on the grid: many casters cover the same few pages.
    let n = pages_per_axis;
    marks.clear();
    marks.resize((n * n) as usize, false);
    for page in static_dirty
        .iter()
        .filter(|page| page.cascade as usize == cascade && page.x < n && page.y < n)
    {
        marks[(page.x * n + page.y) as usize] = true;
    }
    for old in released.drain(..) {
        mark_pages(marks, old, n);
    }
    for (at, ((member, uv), drawn_pose)) in members.iter().zip(&mut draws.uv).zip(&mut draws.pose).enumerate()
    {
        let now = now_of(member);
        // The poses are compared only for a footprint that held: a caster that crosses the
        // map is told by its footprint alone.
        let held = match (*uv, now) {
            (Some(old), Some(now)) => {
                old.nearly_same(now)
                    && drawn_pose
                        .zip(pose_of(member))
                        .is_some_and(|(drawn, pose)| drawn.displacement_bound(&pose) <= tolerance_m)
            }
            (None, None) => true,
            _ => false,
        };
        if held {
            // Keep the reference it was drawn with, as the static cache keeps its own.
            continue;
        }
        unsettled.push(at as u32);
        let covered = match (*uv, now) {
            (Some(old), Some(now)) => Some(old.union(now)),
            (old, now) => old.or(now),
        };
        if let Some(covered) = covered {
            mark_pages(marks, covered, n);
        }
        *uv = now;
        *drawn_pose = pose_of(member);
    }
    // Column by column: the pages come out sorted by `(x, y)`.
    out.extend(
        (0..n * n)
            .filter(|&at| marks[at as usize])
            .map(|at| (at / n, at % n)),
    );
    false
}

/// Marks the pages of an `n × n` grid that `uv` covers.
fn mark_pages(marks: &mut [bool], uv: Aabb2, n: u32) {
    let Some((columns, rows)) = cover_range(uv, n) else {
        return;
    };
    for x in columns {
        let column = (x * n) as usize;
        marks[column + *rows.start() as usize..=column + *rows.end() as usize].fill(true);
    }
}

impl CasterOverlay {
    /// Drops every member and footprint (the live and static maps were rebuilt or freed).
    pub(crate) fn clear(&mut self) {
        self.members.clear();
        self.by_id.clear();
        self.slots.clear();
        for draws in &mut self.drawn {
            draws.uv.clear();
            draws.pose.clear();
        }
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
    /// [`Self::cascades_pages`].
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
        for member in &mut self.members {
            member.seen = false;
        }
        self.flags.clear();
        self.flags.resize(casters.len(), false);
        self.slots.resize(casters.len(), NO_MEMBER);
        for (i, caster) in casters.iter().enumerate() {
            let still = self.prev.get(i).is_some_and(|prev| same_bits(prev, caster));
            let ok = eligible(i);
            let hint = self.slots[i];
            let slot = if self
                .members
                .get(hint as usize)
                .is_some_and(|member| member.id == caster.id)
            {
                Some(hint)
            } else {
                self.by_id.get(&caster.id).copied()
            };
            self.slots[i] = slot.unwrap_or(NO_MEMBER);
            if let Some(member) = slot.and_then(|slot| self.members.get_mut(slot as usize)) {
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
                let slot = self.members.len() as u32;
                self.by_id.insert(caster.id, slot);
                self.slots[i] = slot;
                self.members.push(Member {
                    id: caster.id,
                    rest: 0,
                    index: i as u32,
                    seen: true,
                    settled: true,
                });
                for draws in &mut self.drawn {
                    draws.uv.push(None);
                    draws.pose.push(None);
                }
                self.flags[i] = true;
                changes.demoted += 1;
            }
        }
        self.release_members(&mut changes);
        self.prev.clear();
        self.prev.extend_from_slice(casters);
        changes
    }

    /// Takes the members that held still, left the list or lost eligibility out of the overlay:
    /// they rejoin the static layer, and the live pages their overlay draws went into are rebuilt
    /// from it. The members that stay keep their order.
    fn release_members(&mut self, changes: &mut OverlayChanges) {
        let mut kept = 0usize;
        for at in 0..self.members.len() {
            let member = self.members[at];
            let keep = member.seen && self.flags.get(member.index as usize).copied().unwrap_or(false);
            if !keep {
                for (list, draws) in self.released.iter_mut().zip(&self.drawn) {
                    list.extend(draws.uv[at]);
                }
                self.by_id.remove(&member.id);
                changes.released += 1;
                continue;
            }
            if kept != at {
                self.members[kept] = member;
                for draws in &mut self.drawn {
                    draws.uv[kept] = draws.uv[at];
                    draws.pose[kept] = draws.pose[at];
                }
                self.by_id.insert(member.id, kept as u32);
            }
            kept += 1;
        }
        self.members.truncate(kept);
        for draws in &mut self.drawn {
            draws.uv.truncate(kept);
            draws.pose.truncate(kept);
        }
    }

    /// One cascade of [`Self::cascades_pages`], alone: the pages go into `out`, and `true` means
    /// the whole cascade is rebuilt. The reference the side-by-side rounds are tested against.
    #[cfg(test)]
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
        if cascade >= CASCADES {
            return false;
        }
        let inputs = RoundInputs {
            members: &self.members,
            prev: &self.prev,
            static_dirty,
            pages_per_axis,
        };
        let mut unsettled = Vec::new();
        let state = RoundState {
            released: &mut self.released[cascade],
            draws: &mut self.drawn[cascade],
            marks: &mut self.marks[cascade],
            unsettled: &mut unsettled,
        };
        let whole = cascade_round(
            inputs,
            state,
            self.light_vps[cascade],
            cascade,
            full,
            footprint,
            out,
        );
        for at in unsettled {
            self.members[at as usize].settled = false;
        }
        whole
    }

    /// The live-map pages each cascade of `rounds` rebuilds this update: the pages its static layer
    /// redraws (`static_dirty`, which the live map must take over), the pages each overlay
    /// caster that moved since its last draw in this cascade covers now and covered then, and
    /// the pages of casters that left the overlay. `footprint(cascade, i)` is caster `i`'s
    /// footprint in `cascade` (`None` outside it); the cascade's matrix comes from
    /// [`Self::set_light_vps`]. A member within the static pages' keep tolerance of its last
    /// draw here (the footprint nearly the same and the pose within `PAGE_MOVE_TOLERANCE_UV`, the
    /// static cache's own test) costs no page: its depth is already in the live map, and a page rebuilt
    /// for another reason draws it again with every overlay caster over the page (ADR-11460).
    ///
    /// A round with `full` (the static layer was redrawn whole, or the cascade matrix moved)
    /// rebuilds the whole cascade: its `pages` are left empty and its `whole` is set. A cascade
    /// past the overlay's, or one asked for a second time, gets no pages.
    ///
    /// With `parallel` the cascades run one task each on the compute pool. The answers and the
    /// overlay's state afterwards are the serial ones in any order: a cascade reads only the
    /// members and writes only its own state, and a member that rebuilt a page in any cascade is
    /// marked unsettled after all of them.
    pub(crate) fn cascades_pages(
        &mut self,
        rounds: &mut [CascadeRound],
        static_dirty: &[PageId],
        pages_per_axis: u32,
        parallel: bool,
        footprint: impl Fn(usize, usize) -> Option<([f32; 2], [f32; 2])> + Sync,
    ) {
        let inputs = RoundInputs {
            members: &self.members,
            prev: &self.prev,
            static_dirty,
            pages_per_axis,
        };
        let mut states: [Option<RoundState<'_>>; CASCADES] = Default::default();
        for (slot, (((released, draws), marks), unsettled)) in states.iter_mut().zip(
            self.released
                .iter_mut()
                .zip(&mut self.drawn)
                .zip(&mut self.marks)
                .zip(&mut self.unsettled),
        ) {
            unsettled.clear();
            *slot = Some(RoundState {
                released,
                draws,
                marks,
                unsettled,
            });
        }
        // At most one round per cascade does work: a fixed array, nothing allocated per update.
        let mut work: [Option<(RoundState<'_>, _, &mut CascadeRound)>; CASCADES] = Default::default();
        let mut queued = 0;
        for round in rounds.iter_mut() {
            // A cascade past the overlay's gets no pages, and neither does one asked for twice:
            // its first round already rebuilt everything there was to rebuild.
            match (
                states.get_mut(round.cascade).and_then(Option::take),
                work.get_mut(queued),
            ) {
                (Some(state), Some(slot)) => {
                    *slot = Some((state, self.light_vps[round.cascade], round));
                    queued += 1;
                }
                _ => {
                    round.pages.clear();
                    round.whole = false;
                }
            }
        }
        let footprint = &footprint;
        let run = move |(state, light_vp, round): (RoundState<'_>, _, &mut CascadeRound)| {
            let _span = tracing::info_span!("overlay_pages_cascade", cascade = round.cascade).entered();
            let cascade = round.cascade;
            round.whole = cascade_round(
                inputs,
                state,
                light_vp,
                cascade,
                round.full,
                |i| footprint(cascade, i),
                &mut round.pages,
            );
        };
        if parallel && queued > 1 {
            regia_core::tasks::scope::<_, ()>(|scope| {
                for item in work.into_iter().flatten() {
                    scope.spawn(async move { run(item) });
                }
            });
        } else {
            work.into_iter().flatten().for_each(run);
        }
        for unsettled in &mut self.unsettled {
            for at in unsettled.drain(..) {
                if let Some(member) = self.members.get_mut(at as usize) {
                    member.settled = false;
                }
            }
        }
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

    /// Members do not influence each other: an overlay of many casters that move, rest, leave
    /// and come back on their own schedules decides for each what an overlay of that caster
    /// alone decides, in a list whose positions shift as casters leave it.
    #[test]
    fn a_crowd_rebuilds_the_pages_its_members_rebuild_alone() {
        const CROWD: u64 = 24;
        let vps = [ortho(); 2];
        let fp = |c: &ShadowCaster| Some(project_aabb_to_shadow_uv(c.aabb, vps[0]));
        let present =
            |id: u64, frame: u32| !(id.is_multiple_of(5) && (frame / 17 + id as u32).is_multiple_of(4));
        let place = |id: u64, frame: u32| {
            // Moves for a while, then stands for longer than the rest time.
            let moving = frame.min(10 + id as u32 * 2) as f32 + frame.saturating_sub(120) as f32;
            caster(id, -8.0 + id as f32 * 0.6 + (moving * 0.21).sin())
        };
        let run = |overlay: &mut CasterOverlay, list: &[ShadowCaster]| {
            let changes = overlay.classify(list, |_| true, |_| true);
            overlay.set_light_vps(&vps);
            let pages = [0usize, 1].map(|cascade| {
                let mut pages = Vec::new();
                // The second cascade does not see every caster.
                let footprint =
                    |i: usize| fp(&list[i]).filter(|_| cascade == 0 || !list[i].id.is_multiple_of(3));
                assert!(!overlay.cascade_pages(cascade, false, &[], 8, footprint, &mut pages));
                pages
            });
            (changes, pages)
        };
        let mut crowd = CasterOverlay::default();
        let mut alone: Vec<CasterOverlay> = (0..CROWD).map(|_| CasterOverlay::default()).collect();
        let (mut demoted, mut released) = (0, 0);
        for frame in 0..200u32 {
            let list: Vec<ShadowCaster> = (0..CROWD)
                .filter(|&id| present(id, frame))
                .map(|id| place(id, frame))
                .collect();
            // The single overlays see the same list (stillness is judged by position) with one
            // caster eligible.
            let (changes, pages) = run(&mut crowd, &list);
            let mut want = [Vec::new(), Vec::new()];
            let mut want_changes = OverlayChanges::default();
            for (id, overlay) in alone.iter_mut().enumerate() {
                let only = |i: usize| list[i].id == id as u64;
                let single = overlay.classify(&list, only, |_| true);
                overlay.set_light_vps(&vps);
                want_changes.demoted += single.demoted;
                want_changes.released += single.released;
                for (cascade, want) in want.iter_mut().enumerate() {
                    let mut pages = Vec::new();
                    let footprint =
                        |i: usize| fp(&list[i]).filter(|_| cascade == 0 || !list[i].id.is_multiple_of(3));
                    overlay.cascade_pages(cascade, false, &[], 8, footprint, &mut pages);
                    want.extend(pages);
                }
            }
            for want in &mut want {
                want.sort_unstable();
                want.dedup();
            }
            assert_eq!(pages, want, "frame {frame}");
            assert_eq!(changes, want_changes, "frame {frame}");
            assert_eq!(crowd.len(), alone.iter().map(CasterOverlay::len).sum::<usize>());
            demoted += changes.demoted;
            released += changes.released;
        }
        assert!(demoted > CROWD as u32 && released > 0, "{demoted} {released}");
    }

    /// The cascades' rounds side by side (on the pool, serially, or in reverse order) give the
    /// pages, and leave the overlay's members, that the cascade-by-cascade calls do.
    #[test]
    fn cascades_side_by_side_match_cascade_by_cascade() {
        const CROWD: u64 = 300;
        let vps = [ortho(); 4];
        let fp = |c: &ShadowCaster| Some(project_aabb_to_shadow_uv(c.aabb, vps[0]));
        let place = |id: u64, frame: u32| {
            let moving = frame.min(10 + (id % 40) as u32 * 2) as f32 + frame.saturating_sub(120) as f32;
            caster(
                id,
                -9.0 + (id % 30) as f32 * 0.6 + (moving * 0.21 + id as f32).sin(),
            )
        };
        // Each cascade sees its own share of the casters.
        let footprint = |list: &[ShadowCaster], cascade: usize, i: usize| {
            fp(&list[i]).filter(|_| cascade == 0 || !list[i].id.is_multiple_of(cascade as u64 + 2))
        };
        let mut serial = CasterOverlay::default();
        let mut sides: [CasterOverlay; 3] = Default::default();
        let (mut pages_seen, mut most_members) = (0usize, 0usize);
        for frame in 0..160u32 {
            let list: Vec<ShadowCaster> = (0..CROWD)
                .filter(|&id| !(id.is_multiple_of(7) && (frame / 13 + id as u32).is_multiple_of(3)))
                .map(|id| place(id, frame))
                .collect();
            let full = |cascade: usize| frame == 0 || (cascade == 2 && frame.is_multiple_of(50));
            let dirty = [PageId {
                cascade: 1,
                x: frame % 8,
                y: 3,
            }];
            serial.classify(&list, |_| true, |_| true);
            serial.set_light_vps(&vps);
            let want: Vec<(bool, Vec<(u32, u32)>)> = (0..4)
                .map(|cascade| {
                    let mut pages = Vec::new();
                    let whole = serial.cascade_pages(
                        cascade,
                        full(cascade),
                        &dirty,
                        8,
                        |i| footprint(&list, cascade, i),
                        &mut pages,
                    );
                    (whole, pages)
                })
                .collect();
            pages_seen += want.iter().map(|(_, pages)| pages.len()).sum::<usize>();
            most_members = most_members.max(serial.len());
            for (side, overlay) in sides.iter_mut().enumerate() {
                overlay.classify(&list, |_| true, |_| true);
                overlay.set_light_vps(&vps);
                let mut order = [0usize, 1, 2, 3];
                if side == 2 {
                    order.reverse();
                }
                let mut rounds: Vec<CascadeRound> = order
                    .iter()
                    .map(|&cascade| CascadeRound {
                        cascade,
                        full: full(cascade),
                        ..CascadeRound::default()
                    })
                    .collect();
                overlay.cascades_pages(&mut rounds, &dirty, 8, side != 0, |cascade, i| {
                    footprint(&list, cascade, i)
                });
                for round in &rounds {
                    let (whole, pages) = &want[round.cascade];
                    assert_eq!(
                        (round.whole, &round.pages),
                        (*whole, pages),
                        "frame {frame} side {side} cascade {}",
                        round.cascade
                    );
                }
                let state = |overlay: &CasterOverlay| -> Vec<(u64, u32, u32, bool)> {
                    overlay
                        .members
                        .iter()
                        .map(|m| (m.id, m.rest, m.index, m.settled))
                        .collect()
                };
                assert_eq!(state(overlay), state(&serial), "frame {frame} side {side}");
            }
        }
        assert!(
            pages_seen > 0 && most_members >= 256,
            "{pages_seen} {most_members}"
        );
    }
}
