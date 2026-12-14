// SPDX-License-Identifier: MPL-2.0
//! [`HullParams`], the three knobs a convex part's build takes, and the vertex cap the codec needs.

/// Most vertices one part may keep, whatever [`HullParams::max_vertices`] asks for. A hull of `V`
/// vertices has at most `2V - 4` faces and `3V - 6` edges, so at this cap every count and index the
/// codec writes fits its `u16` field.
pub const MAX_VERTEX_BUDGET: u32 = 16_384;

/// How a part's hull is built from its points.
///
/// The [`Default`] is engine-neutral, tuned for no particular game: a budget of 64 vertices, a zero
/// tolerance (the hull grows until it holds every point or the budget is spent) and a 5 cm slab for
/// flat point sets. A game that wants coarser, cheaper hulls lowers the budget or raises the
/// tolerance; a game that must reproduce another program's shapes copies that program's values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HullParams {
    /// Most vertices one part's hull keeps; values below 4 act as 4, values above
    /// [`MAX_VERTEX_BUDGET`] as that cap.
    pub max_vertices: u32,
    /// Building stops early once no point of the part lies farther than this (metres) outside the
    /// hull's faces. `0` keeps adding points until none is outside (beyond rounding).
    pub tolerance: f32,
    /// Total thickness (metres) given to a part whose points all lie in one plane (a fin, a sign, a
    /// decal): each point is pushed half of it to either side along the plane's normal.
    pub flat_thickness: f32,
}

impl Default for HullParams {
    fn default() -> Self {
        Self {
            max_vertices: 64,
            tolerance: 0.0,
            flat_thickness: 0.05,
        }
    }
}

impl HullParams {
    /// The budget [`super::greedy_hull`] receives: `max_vertices` capped at [`MAX_VERTEX_BUDGET`].
    pub fn vertex_budget(&self) -> usize {
        core::cmp::min(self.max_vertices, MAX_VERTEX_BUDGET) as usize
    }
}
