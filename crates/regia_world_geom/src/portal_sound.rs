// SPDX-License-Identifier: MPL-2.0
//! Sound over the cooked portal graph (plan row W-25, ADR-8416): a source inside a passage is heard
//! from the mouth it leaves by, at the length of the path through the portals; rock on a straight
//! line with no portal path occludes it by its thickness; the section the listener stands in arms
//! that section's baked reverb preset.
//!
//! Everything reads the cooked canonical section ([`crate::cooked::WorldGeomCooked`]: sections,
//! portals, zones, blocker plugs) and the core's segment test ([`WorldGeom::segment`],
//! [`WorldGeom::rock_between`]). There is no wall clock, no hashing container and no std
//! transcendental: the same cooked file and the same points give the same bits on every host.
//!
//! **Cells.** A point is in a [`SoundCell::Section`] when a section zone contains it (the smallest
//! zone wins, then the lowest section id), in [`SoundCell::Rock`] when uncut lattice ground lies
//! above it, and [`SoundCell::Outdoor`] otherwise. Portals join two cells; a mouth or an open end
//! joins a section to the outdoors. A portal whose blocker plug starts active is closed.
//!
//! **Paths** ([`PortalSoundMap::path`]). The source and the listener are joined by:
//! 1. a [`SoundPathKind::Direct`] path when no rock lies on the straight segment, or when both stand
//!    in the same section (a cooked section is cut so its chord stays inside it);
//! 2. else the shortest [`SoundPathKind::Portal`] path through portal centres (Dijkstra over the
//!    portal graph, Euclidean leg lengths, ties to the lower portal id), when one exists within
//!    [`PortalSoundSettings::max_path_m`];
//! 3. else an [`SoundPathKind::Occluded`] straight path, with the rock thickness on it.
//!
//! The sound arrives from the last portal before the listener ([`SoundPath::arrival`]); the apparent
//! source stands that way at the path length ([`SoundPath::apparent`]), so a distance curve evaluated
//! at the apparent source attenuates by the path length. This is the shortest-path portal
//! propagation of Tsingos et al., "Modeling acoustics in virtual environments using the uniform
//! theory of diffraction" (SIGGRAPH 2001) and Funkhouser et al., "A beam tracing approach to
//! acoustic modeling for interactive virtual environments" (SIGGRAPH 1998), reduced to one path per
//! source through portal centres: the original code here keeps no beams and no diffraction terms.
//!
//! **Diffraction** (KI-AU-025, ADR-10256). Each bend of a portal path loses level at the portal's
//! rim, more at high frequencies: the rim is a disc of the portal's area around its centre, the
//! path difference over the nearest rim point gives the Fresnel number `N = 2δf/c`, and the loss
//! is the Kurze–Anderson closed form of Maekawa's barrier chart (Z. Maekawa, "Noise reduction by
//! screens", Applied Acoustics 1, 1968; U. J. Kurze and G. S. Anderson, "Sound attenuation by
//! barriers", Applied Acoustics 4, 1971): `5 + 20·log10(√(2πN) / tanh √(2πN))` dB in the shadow,
//! the `tan` form for `−0.2 < N ≤ 0` near the rim on the lit side, 0 further in. One rim loses at
//! most [`DIFFRACTION_EDGE_CAP_DB`] and a path at most [`DIFFRACTION_PATH_CAP_DB`] (the single and
//! multiple diffraction caps of ISO 9613-2 § 7.4), per band of [`DIFFRACTION_BANDS_HZ`]. Only the
//! [`PortalSoundSettings::max_diffraction_edges`] bends with the largest path difference count (the
//! per-tier cost cap; 0 turns diffraction off). The losses are [`SoundPath::diffraction_db`].
//!
//! **Blockers and shells** (KI-AU-025). A portal is open while [`WorldGeom::portal_open`] says so in
//! the caller's [`GeomState`], so a plug set at run time closes its portals for sound in the same
//! generation as for the queries. On an occluded straight segment, the stretches between the outer
//! rock faces that lie inside another section's zone (the air of another covered passage, the
//! cells [`PortalSoundMap::cell_at`] reads as [`SoundCell::Section`]) are not counted as rock: the
//! segment is clipped against each zone shape exactly (a slab test for a box; for a capsule, whose
//! distance to the segment is convex along it, a bisection to [`ZONE_CLIP_ITERATIONS`] steps).
//!
//! **Hearing range.** A listener in a covered section hears further: the range scale is
//! [`PortalSoundSettings::underground_hear_mult`] (a partner game's underground multiplier,
//! [`crate::compat::sense::hear_range_m`], as a setting).

use regia_detsim::float::{det_max, det_min};
use regia_detsim::math;

use crate::WorldGeom;
use crate::cooked::CookedZoneShape;
use crate::query::GeomState;
use crate::query_segment::FaceMask;

/// Band centres of [`SoundPath::diffraction_db`], Hz (octave bands 250 Hz, 1 kHz and 4 kHz).
pub const DIFFRACTION_BANDS_HZ: [f32; 3] = [250.0, 1000.0, 4000.0];

/// The speed of sound the Fresnel number uses, m/s (dry air at 20 °C).
pub const SPEED_OF_SOUND_M_S: f32 = 343.0;

/// Most loss one portal rim adds in one band, dB (ISO 9613-2 § 7.4 single-diffraction cap).
pub const DIFFRACTION_EDGE_CAP_DB: f32 = 20.0;

/// Most loss all the rims of one path add in one band, dB (ISO 9613-2 § 7.4 multiple-diffraction cap).
pub const DIFFRACTION_PATH_CAP_DB: f32 = 25.0;

/// Largest [`PortalSoundSettings::max_diffraction_edges`] honoured (the desktop tier's 4 fits).
pub const MAX_DIFFRACTION_EDGES: u32 = 8;

/// Bisection steps that clip an occluded segment against one capsule zone (each halves the
/// uncertainty of an end of the clipped stretch along the segment).
pub const ZONE_CLIP_ITERATIONS: u32 = 24;

/// What a [`PortalSoundMap`] path may do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PortalSoundSettings {
    /// Hearing-range multiplier for a listener in a covered section (a partner game's underground rule,
    /// default [`crate::compat::sense::UNDERGROUND_HEAR_MULT`]).
    pub underground_hear_mult: u32,
    /// Longest portal path searched, metres; a longer one counts as no path.
    pub max_path_m: f32,
    /// Least rock reported on a straight segment that hits rock at all, metres (a single crossing
    /// such as one wall has no measurable span).
    pub min_occlusion_m: f32,
    /// How far above a point the ground probe looks for uncut lattice ground, metres.
    pub ground_probe_m: f32,
    /// How many bends of a portal path add rim diffraction loss (the ones with the largest path
    /// difference; at most [`MAX_DIFFRACTION_EDGES`]); 0 turns diffraction off. The per-tier cost
    /// cap: `regia_audio` sets 0 on the low convolution tier, 2 on mobile and 4 on desktop.
    pub max_diffraction_edges: u32,
}

impl Default for PortalSoundSettings {
    fn default() -> Self {
        Self {
            underground_hear_mult: crate::compat::sense::UNDERGROUND_HEAR_MULT,
            max_path_m: 4000.0,
            min_occlusion_m: 0.5,
            ground_probe_m: 4096.0,
            max_diffraction_edges: 4,
        }
    }
}

/// Where a point is, as sound sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SoundCell {
    /// Open air above the ground.
    Outdoor,
    /// Inside the rock: under uncut ground and in no section zone. No portal reaches it.
    Rock,
    /// Inside the zone of this cooked section.
    Section(u16),
}

/// How a [`SoundPath`] reaches the listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundPathKind {
    /// The straight segment: no rock on it, or both ends in one section.
    Direct,
    /// Through one or more portals.
    Portal,
    /// The straight segment through rock: no portal path exists.
    Occluded,
}

impl SoundPathKind {
    /// The protocol name: `direct`, `portal` or `occluded`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Portal => "portal",
            Self::Occluded => "occluded",
        }
    }
}

/// One source heard by one listener.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundPath {
    /// How the sound travels.
    pub kind: SoundPathKind,
    /// The source's cell.
    pub source_cell: SoundCell,
    /// The listener's cell.
    pub listener_cell: SoundCell,
    /// Portal ids crossed, source side first (empty unless [`SoundPathKind::Portal`]).
    pub portals: Vec<u16>,
    /// The polyline: source, each portal centre, listener; world metres.
    pub points: Vec<[f32; 3]>,
    /// Length of the polyline, metres (the distance the attenuation curve sees).
    pub length_m: f32,
    /// Straight-line distance, metres.
    pub direct_m: f32,
    /// Unit vector from the listener toward where the sound arrives (zero when they coincide).
    pub arrival: [f32; 3],
    /// The apparent source: `listener + arrival * length_m`.
    pub apparent: [f32; 3],
    /// Metres of rock on the straight segment (0 unless [`SoundPathKind::Occluded`]).
    pub occlusion_m: f32,
    /// Hearing-range scale for this listener (the underground multiplier in a covered section).
    pub range_scale: f32,
    /// Rim diffraction loss of the path per band of [`DIFFRACTION_BANDS_HZ`], dB, never negative
    /// (all 0 unless [`SoundPathKind::Portal`] and diffraction is on; see the module docs).
    pub diffraction_db: [f32; 3],
}

/// The reverb a section arms (its cooked zone's preset).
#[derive(Clone, Debug, PartialEq)]
pub struct SectionReverb {
    /// The cooked section id.
    pub section: u16,
    /// The preset id from the cook: `tube`, `gallery` or `open`.
    pub preset: String,
    /// The cavity size, metres.
    pub size_m: f32,
    /// Whether the section is covered (underground).
    pub covered: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct PortalNode {
    id: u16,
    sides: [Option<u16>; 2],
    centre: [f32; 3],
    /// Radius of the disc with the portal polygon's area, metres (0 for a portal with no polygon).
    radius: f32,
}

#[derive(Clone, Debug, PartialEq)]
enum ZoneShapeM {
    Box {
        centre: [f32; 3],
        half: [f32; 3],
        cos: f32,
        sin: f32,
    },
    Capsule {
        a: [f32; 3],
        b: [f32; 3],
        radius: f32,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct ZoneCell {
    section: u16,
    shape: ZoneShapeM,
    volume: f32,
}

/// The cooked portal graph and section zones of one [`WorldGeom`], in metres, built once at load.
#[derive(Clone, Debug, PartialEq)]
pub struct PortalSoundMap {
    portals: Vec<PortalNode>,
    zones: Vec<ZoneCell>,
    reverbs: Vec<Option<SectionReverb>>,
}

fn m(mm: i32) -> f32 {
    crate::units::mm_to_m(0, mm)
}

fn v_m(p: [i32; 3]) -> [f32; 3] {
    p.map(m)
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub(a, b);
    math::sqrt(dot(d, d))
}

fn normalize_or_zero(v: [f32; 3]) -> [f32; 3] {
    let len = math::sqrt(dot(v, v));
    if len > 1e-6 && len.is_finite() {
        v.map(|c| c / len)
    } else {
        [0.0; 3]
    }
}

impl ZoneShapeM {
    fn of(shape: &CookedZoneShape) -> Self {
        match *shape {
            CookedZoneShape::OrientedBox {
                center_mm,
                half_mm,
                yaw,
            } => {
                // The cook builds the box in a frame turned by `-yaw` about +y (`sections::zone_box`):
                // local x = c·dx + s·dz, local z = −s·dx + c·dz.
                let yaw = if yaw == 0.0 { 0.0 } else { yaw };
                Self::Box {
                    centre: v_m(center_mm),
                    half: v_m(half_mm),
                    cos: math::cos(yaw),
                    sin: math::sin(yaw),
                }
            }
            CookedZoneShape::Capsule {
                a_mm,
                b_mm,
                radius_mm,
            } => Self::Capsule {
                a: v_m(a_mm),
                b: v_m(b_mm),
                radius: m(radius_mm),
            },
        }
    }

    fn contains(&self, p: [f32; 3]) -> bool {
        match self {
            Self::Box {
                centre,
                half,
                cos,
                sin,
            } => {
                let d = sub(p, *centre);
                let lx = cos * d[0] + sin * d[2];
                let lz = -sin * d[0] + cos * d[2];
                lx.abs() <= half[0] && d[1].abs() <= half[1] && lz.abs() <= half[2]
            }
            Self::Capsule { a, b, radius } => {
                let ab = sub(*b, *a);
                let len2 = dot(ab, ab);
                let t = if len2 > 0.0 {
                    det_min(det_max(dot(sub(p, *a), ab) / len2, 0.0), 1.0)
                } else {
                    0.0
                };
                let q = [a[0] + ab[0] * t, a[1] + ab[1] * t, a[2] + ab[2] * t];
                let d = sub(p, q);
                *radius > 0.0 && dot(d, d) <= radius * radius
            }
        }
    }

    /// The fractions `t0 ≤ t1` of `p0 → p1` (within 0..=1) inside the shape, or `None`.
    fn clip_segment(&self, p0: [f32; 3], p1: [f32; 3]) -> Option<(f32, f32)> {
        match self {
            Self::Box {
                centre,
                half,
                cos,
                sin,
            } => {
                let local = |p: [f32; 3]| {
                    let d = sub(p, *centre);
                    [cos * d[0] + sin * d[2], d[1], -sin * d[0] + cos * d[2]]
                };
                let (a, b) = (local(p0), local(p1));
                let (mut t0, mut t1) = (0.0f32, 1.0f32);
                for axis in 0..3 {
                    let d = b[axis] - a[axis];
                    if d == 0.0 {
                        if a[axis].abs() > half[axis] {
                            return None;
                        }
                        continue;
                    }
                    let (u, v) = ((-half[axis] - a[axis]) / d, (half[axis] - a[axis]) / d);
                    t0 = det_max(t0, det_min(u, v));
                    t1 = det_min(t1, det_max(u, v));
                }
                (t0 <= t1).then_some((t0, t1))
            }
            Self::Capsule { a, b, radius } => {
                if *radius <= 0.0 {
                    return None;
                }
                // Quick reject: the segment misses the capsule's bounding sphere.
                let c = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1]), 0.5 * (a[2] + b[2])];
                let reach = 0.5 * dist(*a, *b) + radius;
                let seg = sub(p1, p0);
                let len2 = dot(seg, seg);
                let t = if len2 > 0.0 {
                    det_min(det_max(dot(sub(c, p0), seg) / len2, 0.0), 1.0)
                } else {
                    0.0
                };
                let near = [p0[0] + seg[0] * t, p0[1] + seg[1] * t, p0[2] + seg[2] * t];
                if dist(c, near) > reach {
                    return None;
                }
                // The squared distance to the capsule's axis is convex along the segment: find its
                // smallest point by ternary search, then each end by bisection.
                let at = |t: f32| {
                    [
                        p0[0] + (p1[0] - p0[0]) * t,
                        p0[1] + (p1[1] - p0[1]) * t,
                        p0[2] + (p1[2] - p0[2]) * t,
                    ]
                };
                let inside = |t: f32| self.contains(at(t));
                let gap = |t: f32| self.axis_distance2(at(t));
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..2 * ZONE_CLIP_ITERATIONS {
                    let (m1, m2) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
                    if gap(m1) <= gap(m2) {
                        hi = m2;
                    } else {
                        lo = m1;
                    }
                }
                let mid = 0.5 * (lo + hi);
                if !inside(mid) {
                    return None;
                }
                let edge = |mut out: f32, mut inn: f32| {
                    if inside(out) {
                        return out;
                    }
                    for _ in 0..ZONE_CLIP_ITERATIONS {
                        let m = 0.5 * (out + inn);
                        if inside(m) {
                            inn = m;
                        } else {
                            out = m;
                        }
                    }
                    inn
                };
                Some((edge(0.0, mid), edge(1.0, mid)))
            }
        }
    }

    /// Squared distance from `p` to a capsule's axis segment (0 for a box).
    fn axis_distance2(&self, p: [f32; 3]) -> f32 {
        match self {
            Self::Box { .. } => 0.0,
            Self::Capsule { a, b, .. } => {
                let ab = sub(*b, *a);
                let len2 = dot(ab, ab);
                let t = if len2 > 0.0 {
                    det_min(det_max(dot(sub(p, *a), ab) / len2, 0.0), 1.0)
                } else {
                    0.0
                };
                let d = sub(p, [a[0] + ab[0] * t, a[1] + ab[1] * t, a[2] + ab[2] * t]);
                dot(d, d)
            }
        }
    }

    fn volume(&self) -> f32 {
        match self {
            Self::Box { half, .. } => 8.0 * half[0] * half[1] * half[2],
            Self::Capsule { a, b, radius } => {
                let r2 = radius * radius;
                std::f32::consts::PI * r2 * (dist(*a, *b) + radius * (4.0 / 3.0))
            }
        }
    }
}

impl PortalSoundMap {
    /// Builds the map from the cooked sections, portals, zones and blocker plugs of `geom`.
    #[must_use]
    pub fn new(geom: &WorldGeom) -> Self {
        let portals = geom
            .portals()
            .iter()
            .map(|p| {
                let count = p.polygon_mm.len();
                let n = if count == 0 { 1.0 } else { count as f32 };
                let mut c = [0.0f32; 3];
                for v in &p.polygon_mm {
                    let v = v_m(*v);
                    c = [c[0] + v[0], c[1] + v[1], c[2] + v[2]];
                }
                let centre = if p.polygon_mm.is_empty() {
                    v_m(p.nav_mm)
                } else {
                    c.map(|x| x / n)
                };
                // Newell's area vector of the polygon about its centre: half its length is the area.
                let mut area = [0.0f32; 3];
                for (i, a) in p.polygon_mm.iter().enumerate() {
                    let b = p.polygon_mm[(i + 1) % p.polygon_mm.len()];
                    let (a, b) = (sub(v_m(*a), centre), sub(v_m(b), centre));
                    area[0] += a[1] * b[2] - a[2] * b[1];
                    area[1] += a[2] * b[0] - a[0] * b[2];
                    area[2] += a[0] * b[1] - a[1] * b[0];
                }
                let area_m2 = 0.5 * math::sqrt(dot(area, area));
                PortalNode {
                    id: p.id,
                    sides: p.sides,
                    centre,
                    radius: math::sqrt(area_m2 / std::f32::consts::PI),
                }
            })
            .collect();
        let zones = geom
            .zones()
            .iter()
            .map(|z| {
                let shape = ZoneShapeM::of(&z.shape);
                ZoneCell {
                    section: z.section,
                    volume: shape.volume(),
                    shape,
                }
            })
            .collect();
        let sections = geom.sections();
        let mut reverbs: Vec<Option<SectionReverb>> = vec![None; sections.len()];
        for z in geom.zones() {
            let Some(slot) = reverbs.get_mut(usize::from(z.section)) else {
                continue;
            };
            if slot.is_none() {
                *slot = Some(SectionReverb {
                    section: z.section,
                    preset: z.reverb_preset.clone(),
                    size_m: z.reverb_size_m,
                    covered: sections[usize::from(z.section)].covered,
                });
            }
        }
        Self {
            portals,
            zones,
            reverbs,
        }
    }

    /// Number of portals in the graph.
    #[must_use]
    pub fn portal_count(&self) -> usize {
        self.portals.len()
    }

    /// The centre of portal `id` (the mean of its polygon), world metres.
    #[must_use]
    pub fn portal_centre(&self, id: u16) -> Option<[f32; 3]> {
        self.portals.get(usize::from(id)).map(|p| p.centre)
    }

    /// Whether portal `id` joins a section to the outdoors (a mouth or an open end).
    #[must_use]
    pub fn portal_is_mouth(&self, id: u16) -> bool {
        self.portals
            .get(usize::from(id))
            .is_some_and(|p| p.sides.iter().any(Option::is_none))
    }

    /// The baked reverb of `section`.
    #[must_use]
    pub fn section_reverb(&self, section: u16) -> Option<&SectionReverb> {
        self.reverbs.get(usize::from(section)).and_then(Option::as_ref)
    }

    /// The cell `p` is in.
    #[must_use]
    pub fn cell_at(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        settings: &PortalSoundSettings,
        p: [f32; 3],
    ) -> SoundCell {
        let mut best: Option<(f32, u16)> = None;
        for z in &self.zones {
            if z.shape.contains(p) {
                let better = match best {
                    None => true,
                    Some((v, s)) => z.volume.total_cmp(&v).then(z.section.cmp(&s)).is_lt(),
                };
                if better {
                    best = Some((z.volume, z.section));
                }
            }
        }
        if let Some((_, section)) = best {
            return SoundCell::Section(section);
        }
        let up = [p[0], p[1] + settings.ground_probe_m, p[2]];
        if geom.segment(state, p, up, FaceMask::GROUND).is_some() {
            SoundCell::Rock
        } else {
            SoundCell::Outdoor
        }
    }

    fn touches(node: &PortalNode, cell: SoundCell) -> bool {
        match cell {
            SoundCell::Outdoor => node.sides.iter().any(Option::is_none),
            SoundCell::Rock => false,
            SoundCell::Section(s) => node.sides.contains(&Some(s)),
        }
    }

    fn share_cell(a: &PortalNode, b: &PortalNode) -> bool {
        a.sides.iter().any(|s| b.sides.contains(s))
    }

    /// Metres of rock on the straight segment `from → to`: the span between the first rock face
    /// seen from each end (roofs and covered walls through [`WorldGeom::rock_between`], uncut ground
    /// and open-cut walls through [`WorldGeom::segment`]); an end in [`SoundCell::Rock`] is itself in rock, so its side
    /// of the span starts at that end. At least [`PortalSoundSettings::min_occlusion_m`] when any
    /// rock is hit; 0 when the segment is clear.
    #[must_use]
    pub fn occlusion_m(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        settings: &PortalSoundSettings,
        from: [f32; 3],
        to: [f32; 3],
    ) -> f32 {
        let from_rock = self.cell_at(geom, state, settings, from) == SoundCell::Rock;
        let to_rock = self.cell_at(geom, state, settings, to) == SoundCell::Rock;
        self.rock_span(geom, state, settings, (from, from_rock), (to, to_rock))
    }

    fn rock_span(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        settings: &PortalSoundSettings,
        (from, from_rock): ([f32; 3], bool),
        (to, to_rock): ([f32; 3], bool),
    ) -> f32 {
        let first = |a: [f32; 3], b: [f32; 3]| -> Option<f32> {
            let shell = geom.rock_between(state, a, b);
            // `rock_between` counts covered walls only (what hides a unit from above); for sound an
            // open cut's wall is rock too, as is uncut ground.
            let ground = geom
                .segment(state, a, b, FaceMask(FaceMask::GROUND.0 | FaceMask::WALL.0))
                .map(|h| h.t);
            match (shell, ground) {
                (Some(x), Some(y)) => Some(det_min(x, y)),
                (x, y) => x.or(y),
            }
        };
        let t_in = if from_rock { Some(0.0) } else { first(from, to) };
        let t_out = if to_rock { Some(0.0) } else { first(to, from) };
        let (t_in, t_out) = match (t_in, t_out) {
            (None, None) => return 0.0,
            (Some(a), Some(b)) => (a, b),
            (Some(a), None) => (a, 1.0 - a),
            (None, Some(b)) => (1.0 - b, b),
        };
        let len = dist(from, to);
        let span = (1.0 - t_in - t_out) * len;
        let air = self.air_between_shells((from, to), (t_in, 1.0 - t_out));
        det_max(span - air, settings.min_occlusion_m)
    }

    /// Metres of `from → to` between the outer rock faces at fractions `lo..hi` that lie inside a
    /// section zone (KI-AU-025): the union of the segment's clips against every zone shape, within
    /// `lo..hi`. 0 when no zone is crossed, so a single shell measures as before.
    fn air_between_shells(&self, (from, to): ([f32; 3], [f32; 3]), (lo, hi): (f32, f32)) -> f32 {
        if !lo.is_finite() || !hi.is_finite() || hi <= lo {
            return 0.0;
        }
        let mut spans: Vec<(f32, f32)> = self
            .zones
            .iter()
            .filter_map(|z| z.shape.clip_segment(from, to))
            .filter_map(|(a, b)| {
                let (a, b) = (det_max(a, lo), det_min(b, hi));
                (b > a).then_some((a, b))
            })
            .collect();
        if spans.is_empty() {
            return 0.0;
        }
        spans.sort_unstable_by(|x, y| x.0.total_cmp(&y.0).then(x.1.total_cmp(&y.1)));
        let mut air = 0.0f32;
        let (mut start, mut end) = spans[0];
        for &(a, b) in &spans[1..] {
            if a > end {
                air += end - start;
                (start, end) = (a, b);
            } else {
                end = det_max(end, b);
            }
        }
        air += end - start;
        air * dist(from, to)
    }

    /// The path from `source` to `listener` (see the module docs for the rules).
    #[must_use]
    pub fn path(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        settings: &PortalSoundSettings,
        source: [f32; 3],
        listener: [f32; 3],
    ) -> SoundPath {
        let source_cell = self.cell_at(geom, state, settings, source);
        let listener_cell = self.cell_at(geom, state, settings, listener);
        let direct_m = dist(source, listener);
        let range_scale = match listener_cell {
            SoundCell::Section(s) if self.section_reverb(s).is_some_and(|r| r.covered) => {
                settings.underground_hear_mult as f32
            }
            _ => 1.0,
        };
        let straight = |kind: SoundPathKind, occlusion_m: f32| {
            let arrival = normalize_or_zero(sub(source, listener));
            SoundPath {
                kind,
                source_cell,
                listener_cell,
                portals: Vec::new(),
                points: vec![source, listener],
                length_m: direct_m,
                direct_m,
                arrival,
                apparent: source,
                occlusion_m,
                range_scale,
                diffraction_db: [0.0; 3],
            }
        };
        let same_section =
            matches!((source_cell, listener_cell), (SoundCell::Section(a), SoundCell::Section(b)) if a == b);
        let occlusion = self.rock_span(
            geom,
            state,
            settings,
            (listener, listener_cell == SoundCell::Rock),
            (source, source_cell == SoundCell::Rock),
        );
        if occlusion == 0.0 || same_section {
            return straight(SoundPathKind::Direct, 0.0);
        }
        match self.portal_route(
            geom,
            state,
            (source_cell, listener_cell),
            source,
            listener,
            settings.max_path_m,
        ) {
            Some((portals, length_m)) => {
                let mut points = Vec::with_capacity(portals.len() + 2);
                points.push(source);
                points.extend(portals.iter().map(|&p| self.portals[usize::from(p)].centre));
                points.push(listener);
                // The sound arrives from the last point before the listener that is not on it.
                let arrival = points
                    .iter()
                    .rev()
                    .skip(1)
                    .map(|p| sub(*p, listener))
                    .find(|d| dot(*d, *d) > 0.0625)
                    .map_or([0.0; 3], normalize_or_zero);
                let apparent = [
                    listener[0] + arrival[0] * length_m,
                    listener[1] + arrival[1] * length_m,
                    listener[2] + arrival[2] * length_m,
                ];
                let diffraction_db = self.diffraction_db(&points, &portals, settings);
                SoundPath {
                    kind: SoundPathKind::Portal,
                    source_cell,
                    listener_cell,
                    portals,
                    points,
                    length_m,
                    direct_m,
                    arrival,
                    apparent,
                    occlusion_m: 0.0,
                    range_scale,
                    diffraction_db,
                }
            }
            None => straight(SoundPathKind::Occluded, occlusion),
        }
    }

    /// Rim diffraction loss of a portal path, per band (see the module docs). `points` is source,
    /// each portal centre of `portals`, listener.
    fn diffraction_db(
        &self,
        points: &[[f32; 3]],
        portals: &[u16],
        settings: &PortalSoundSettings,
    ) -> [f32; 3] {
        let cap = settings.max_diffraction_edges.min(MAX_DIFFRACTION_EDGES) as usize;
        if cap == 0 {
            return [0.0; 3];
        }
        // The `cap` bends with the largest signed path difference, ties to the earlier bend.
        let mut top = [(f32::NEG_INFINITY, 0usize); MAX_DIFFRACTION_EDGES as usize];
        let mut kept = 0;
        for (k, &id) in portals.iter().enumerate() {
            let Some(node) = self.portals.get(usize::from(id)) else {
                continue;
            };
            let delta = rim_path_difference(points[k], points[k + 1], points[k + 2], node.radius);
            let mut slot = kept.min(cap);
            while slot > 0 && top[slot - 1].0 < delta {
                if slot < cap {
                    top[slot] = top[slot - 1];
                }
                slot -= 1;
            }
            if slot < cap {
                top[slot] = (delta, k);
                kept = (kept + 1).min(cap);
            }
        }
        let mut out = [0.0f32; 3];
        for &(delta, _) in &top[..kept] {
            for (band, hz) in out.iter_mut().zip(DIFFRACTION_BANDS_HZ) {
                *band += edge_loss_db(2.0 * delta * hz / SPEED_OF_SOUND_M_S);
            }
        }
        out.map(|db| det_min(db, DIFFRACTION_PATH_CAP_DB))
    }

    /// Shortest portal sequence from a point in `from` to a point in `to` (Dijkstra, Euclidean legs,
    /// ties to the lower portal id).
    fn portal_route(
        &self,
        geom: &WorldGeom,
        state: &GeomState,
        (from, to): (SoundCell, SoundCell),
        source: [f32; 3],
        listener: [f32; 3],
        max_m: f32,
    ) -> Option<(Vec<u16>, f32)> {
        if from == SoundCell::Rock || to == SoundCell::Rock || from == to {
            return None;
        }
        let n = self.portals.len();
        let mut best = vec![f32::INFINITY; n];
        let mut prev: Vec<Option<usize>> = vec![None; n];
        let mut done = vec![false; n];
        // Open in the caller's state: a plug set at run time closes its portals (KI-AU-025).
        let open: Vec<bool> = self
            .portals
            .iter()
            .map(|p| geom.portal_open(state, crate::blockers::PortalId(p.id)))
            .collect();
        for (i, p) in self.portals.iter().enumerate() {
            if open[i] && Self::touches(p, from) {
                best[i] = dist(source, p.centre);
            }
        }
        loop {
            let mut pick: Option<(usize, f32)> = None;
            for (i, (&b, &d)) in best.iter().zip(&done).enumerate() {
                if !d && b.is_finite() && pick.is_none_or(|(_, p)| b < p) {
                    pick = Some((i, b));
                }
            }
            let Some((i, reached)) = pick else { break };
            if reached > max_m {
                break;
            }
            done[i] = true;
            let a = &self.portals[i];
            for (j, b) in self.portals.iter().enumerate() {
                if done[j] || !open[j] || !Self::share_cell(a, b) {
                    continue;
                }
                let d = reached + dist(a.centre, b.centre);
                if d < best[j] {
                    best[j] = d;
                    prev[j] = Some(i);
                }
            }
        }
        let mut end: Option<(usize, f32)> = None;
        for (i, p) in self.portals.iter().enumerate() {
            if !done[i] || !Self::touches(p, to) {
                continue;
            }
            let total = best[i] + dist(p.centre, listener);
            if total <= max_m && end.is_none_or(|(_, t)| total < t) {
                end = Some((i, total));
            }
        }
        let (mut i, total) = end?;
        let mut ids = vec![self.portals[i].id];
        while let Some(j) = prev[i] {
            ids.push(self.portals[j].id);
            i = j;
        }
        ids.reverse();
        Some((ids, total))
    }
}

/// Signed path difference over the rim of a portal of `radius` centred at `p`, for sound going
/// `a → p → b`, metres: positive when the straight line `a → b` passes outside the rim (the shadow
/// side), negative when it passes inside it (the lit side), from the rim point nearest that line.
#[must_use]
pub fn rim_path_difference(a: [f32; 3], p: [f32; 3], b: [f32; 3], radius: f32) -> f32 {
    let ab = sub(b, a);
    let len2 = dot(ab, ab);
    let t = if len2 > 0.0 {
        det_min(det_max(dot(sub(p, a), ab) / len2, 0.0), 1.0)
    } else {
        0.0
    };
    let q = [a[0] + ab[0] * t, a[1] + ab[1] * t, a[2] + ab[2] * t];
    let d = dist(p, q);
    let (la, lb) = (dist(a, q), dist(q, b));
    let h = (d - radius).abs();
    let delta = math::sqrt(la * la + h * h) + math::sqrt(lb * lb + h * h) - (la + lb);
    let delta = det_max(delta, 0.0);
    if d > radius { delta } else { -delta }
}

/// Loss of one diffracting edge at Fresnel number `n` (signed: negative on the lit side), dB: the
/// Kurze–Anderson form of Maekawa's chart (see the module docs), capped at
/// [`DIFFRACTION_EDGE_CAP_DB`]. 5 dB at grazing (`n = 0`), 0 for `n ≤ −0.2`.
#[must_use]
pub fn edge_loss_db(n: f32) -> f32 {
    if n.is_nan() || n <= -0.2 {
        return 0.0;
    }
    if n == f32::INFINITY {
        return DIFFRACTION_EDGE_CAP_DB;
    }
    let x = math::sqrt(2.0 * std::f32::consts::PI * n.abs());
    let ratio = if x < 1e-4 {
        1.0
    } else if n > 0.0 {
        x / math::tanh(x)
    } else {
        x / math::tan(x)
    };
    det_min(
        det_max(5.0 + 20.0 * math::log10(ratio), 0.0),
        DIFFRACTION_EDGE_CAP_DB,
    )
}

/// Arms the reverb of the section the listener is in: [`ReverbArm::update`] reports each change of
/// section, with the cooked preset of the section entered (`None` when the listener leaves every
/// section).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReverbArm {
    active: Option<SectionReverb>,
    changes: u32,
}

impl ReverbArm {
    /// The armed section reverb.
    #[must_use]
    pub fn active(&self) -> Option<&SectionReverb> {
        self.active.as_ref()
    }

    /// How many times the armed reverb changed.
    #[must_use]
    pub fn changes(&self) -> u32 {
        self.changes
    }

    /// Re-arms for a listener at `cell`; returns `true` when the armed section changed.
    pub fn update(&mut self, map: &PortalSoundMap, cell: SoundCell) -> bool {
        let next = match cell {
            SoundCell::Section(s) => map.section_reverb(s).cloned(),
            SoundCell::Outdoor | SoundCell::Rock => None,
        };
        let changed = next.as_ref().map(|r| r.section) != self.active.as_ref().map(|r| r.section);
        if changed {
            self.active = next;
            self.changes += 1;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hear_mult_is_the_sense_rule() {
        let s = PortalSoundSettings::default();
        assert_eq!(
            crate::compat::sense::hear_range_m(1000, true),
            1000 * s.underground_hear_mult
        );
    }

    #[test]
    fn box_zone_uses_the_cook_frame() {
        // A 10 m × 2 m box along +x+z (yaw = atan2(dz, dx) = 45°): a point 4 m along the chord is in,
        // the mirrored point (4 m along +x−z) is out.
        let yaw = math::atan2(1.0, 1.0);
        let shape = ZoneShapeM::of(&CookedZoneShape::OrientedBox {
            center_mm: [0, 0, 0],
            half_mm: [5000, 1000, 1000],
            yaw,
        });
        let r = 4.0 / math::sqrt(2.0);
        assert!(shape.contains([r, 0.0, r]));
        assert!(!shape.contains([r, 0.0, -r]));
    }

    /// Maekawa's chart as Kurze and Anderson fit it: 5 dB at grazing, about 13 dB at N = 1, about
    /// 18 dB at N = 3 (the published chart's 13 and 18 dB), the 20 dB single-edge cap from N ≈ 5,
    /// 0 on the lit side from N = −0.2, and a smooth rise between.
    #[test]
    fn edge_loss_follows_the_published_chart() {
        assert!((edge_loss_db(0.0) - 5.0).abs() < 1e-3, "{}", edge_loss_db(0.0));
        assert!((edge_loss_db(1.0) - 13.1).abs() < 0.1, "{}", edge_loss_db(1.0));
        assert!((edge_loss_db(3.0) - 17.8).abs() < 0.2, "{}", edge_loss_db(3.0));
        assert_eq!(edge_loss_db(10.0), DIFFRACTION_EDGE_CAP_DB);
        assert_eq!(edge_loss_db(f32::INFINITY), DIFFRACTION_EDGE_CAP_DB);
        assert_eq!(edge_loss_db(-0.2), 0.0);
        assert_eq!(edge_loss_db(-3.0), 0.0);
        assert_eq!(edge_loss_db(f32::NAN), 0.0);
        let lit = edge_loss_db(-0.1);
        assert!(lit > 0.0 && lit < 5.0, "{lit}");
        let mut last = 0.0;
        for k in -20..=100 {
            let n = k as f32 / 10.0;
            let db = edge_loss_db(n);
            assert!(db + 1e-4 >= last, "monotonic at N = {n}: {db} < {last}");
            last = db;
        }
    }

    #[test]
    fn rim_path_difference_is_signed_by_the_side_of_the_rim() {
        // a and b 10 m either side of a 1 m portal; the straight line passes 3 m from its centre:
        // 2 m outside the rim (shadow, δ > 0).
        let (a, b) = ([-10.0, 0.0, 0.0], [10.0, 0.0, 0.0]);
        let shadow = rim_path_difference(a, [0.0, 3.0, 0.0], b, 1.0);
        let want = 2.0 * math::sqrt(100.0f32 + 4.0) - 20.0;
        assert!((shadow - want).abs() < 1e-4, "{shadow} vs {want}");
        // Through the middle of a 4 m portal: 4 m inside the rim (lit, δ < 0).
        let lit = rim_path_difference(a, [0.0, 0.0, 0.0], b, 4.0);
        assert!(lit < 0.0, "{lit}");
        // A bend with no portal area: the centre is the edge.
        assert!(rim_path_difference(a, [0.0, 0.0, 0.0], b, 0.0).abs() < 1e-6);
    }

    fn node(id: u16, centre: [f32; 3], radius: f32) -> PortalNode {
        PortalNode {
            id,
            sides: [Some(0), Some(1)],
            centre,
            radius,
        }
    }

    #[test]
    fn diffraction_counts_the_largest_bends_up_to_the_cap() {
        // Four bends of a zig-zag path, each 2 m off the straight line between its neighbours.
        let map = PortalSoundMap {
            portals: (0..4)
                .map(|i| {
                    node(
                        i,
                        [10.0 * f32::from(i + 1), if i % 2 == 0 { 2.5 } else { -2.5 }, 0.0],
                        0.5,
                    )
                })
                .collect(),
            zones: Vec::new(),
            reverbs: Vec::new(),
        };
        let mut points = vec![[0.0, 0.0, 0.0]];
        points.extend(map.portals.iter().map(|p| p.centre));
        points.push([50.0, 0.0, 0.0]);
        let ids = [0u16, 1, 2, 3];
        let at = |edges: u32| {
            let settings = PortalSoundSettings {
                max_diffraction_edges: edges,
                ..PortalSoundSettings::default()
            };
            map.diffraction_db(&points, &ids, &settings)
        };
        assert_eq!(at(0), [0.0; 3], "0 edges turns diffraction off");
        let (one, two, four, many) = (at(1), at(2), at(4), at(50));
        for band in 0..3 {
            assert!(one[band] > 0.0);
            assert!(
                two[band] >= one[band] && four[band] >= two[band],
                "{one:?} {two:?} {four:?}"
            );
            assert!(four[band] <= DIFFRACTION_PATH_CAP_DB);
        }
        assert_eq!(
            many,
            at(MAX_DIFFRACTION_EDGES),
            "the cap is MAX_DIFFRACTION_EDGES"
        );
        assert!(one[2] > one[0], "highs lose more than lows: {one:?}");
        assert_eq!(
            four[2], DIFFRACTION_PATH_CAP_DB,
            "four shadowed rims reach the path cap"
        );
    }

    #[test]
    fn capsule_zone_contains_its_axis() {
        let shape = ZoneShapeM::of(&CookedZoneShape::Capsule {
            a_mm: [0, 0, 0],
            b_mm: [10_000, 0, 0],
            radius_mm: 2000,
        });
        assert!(shape.contains([5.0, 1.5, 0.0]));
        assert!(!shape.contains([5.0, 2.5, 0.0]));
        assert!(shape.contains([-1.5, 0.0, 0.0]));
    }
}
