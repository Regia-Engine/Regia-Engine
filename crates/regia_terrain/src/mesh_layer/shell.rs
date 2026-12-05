// SPDX-License-Identifier: MPL-2.0
// Portions copied from Direct Order 27 (shell-regia/game/src/world/map_shells.rs, commit c9513623f, tag regia-absorb-4; byte-identical at regia-absorb-2 e6c84ba6d), ADR-8012.
// Lines 1-62, 63-129, 227-342, 343-420, mark: adapt (Stage A: unchanged).
// Edits: module path and docs rewritten (DO27 map, file and tool names dropped); env toggles became `ShellSettings`; the per-map
// `Profile` became `ShellLook` with no built-in values (the values stay test fixtures); the cover raster holds bytes and a
// placement; coverage-raster hole shapes became lattice cover cells outside the hole budget; missing docs added.

//! Cliff shells as mesh layers (ADR-8597, spec 26 § 2a.14).
//!
//! A cliff shell is a render-only mesh layer drawn over a steep heightfield face. Its cover mask
//! ([`ShellCover`]: 8-bit coverage, row 0 at the minimum Z, column 0 at the minimum X, one node every
//! `cell_m` metres from `origin`) hides the drawn heightfield wherever the coverage is over the
//! shell's `hide` threshold, so the smeared ground face does not poke through the shell and casts
//! no shadow.
//!
//! The cover is not a hole shape. [`TerrainMeshLayers::lattice_hole_cut`] turns every shell's
//! cover into lattice cover cells ([`crate::holes::LatticeHoleCut::cover`]): one merged set of
//! windows with its own budget ([`crate::holes::MAX_COVER_WINDOWS`]), so a map may hold many shells
//! without spending the 64 hole windows. A lattice triangle is hidden when the cover at its
//! centroid is over `hide`.
//!
//! Shells are visual only: they add no canonical triangle, picks and colliders keep the ground
//! under them, and the sim never sees them.
//!
//! The relief and coat functions ([`shell_relief`], [`shell_exposure`], [`shell_frost`]) are pure
//! functions of position: every LOD of a shell gets the same displacement and coat.

use regia_app::prelude::*;

use super::TerrainMeshLayers;
use crate::holes::LatticeHoleCut;
use crate::sampler::TerrainMap;

/// Why a shell cover was refused. Codes are part of the agent protocol.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ShellCoverError {
    /// (`shell_cover_size`) the coverage bytes are not `width × height`, or a side is under 2.
    #[error("shell cover {width}×{height} needs {width}×{height} bytes (sides of 2 or more), got {len}")]
    Size {
        /// Nodes along X.
        width: u32,
        /// Nodes along Z.
        height: u32,
        /// Bytes given.
        len: usize,
    },
    /// (`shell_cover_placement`) the node pitch is not finite and positive, or the origin is not
    /// finite.
    #[error("shell cover placement is invalid: cell {cell_m} m, origin {origin:?}")]
    Placement {
        /// Node pitch, metres.
        cell_m: f32,
        /// The minimum-corner node, world XZ.
        origin: [f32; 2],
    },
    /// (`shell_cover_hide`) the hide threshold is not in `0..1`.
    #[error("shell cover hide threshold {0} is not in 0..1")]
    Hide(f32),
    /// (`shell_cover_id`) the shell id breaks the named-hole id rule.
    #[error("shell id {0:?} must be 1..=64 ASCII letters, digits, `_`, `-` or `.`")]
    Id(String),
}

impl ShellCoverError {
    /// The agent error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Size { .. } => "shell_cover_size",
            Self::Placement { .. } => "shell_cover_placement",
            Self::Hide(_) => "shell_cover_hide",
            Self::Id(_) => "shell_cover_id",
        }
    }
}

/// One shell's cover mask: the shell weight as 8-bit coverage on a node grid.
#[derive(Clone, Debug, PartialEq)]
pub struct ShellCover {
    /// Nodes along X and Z.
    pub size: [u32; 2],
    /// Node pitch, metres.
    pub cell_m: f32,
    /// World XZ of node `(0, 0)` (the minimum-X, minimum-Z corner).
    pub origin: [f32; 2],
    /// Weight bytes (`0` none, `255` full), row-major: row 0 at the minimum Z, column 0 at the
    /// minimum X.
    pub weights: Vec<u8>,
    /// The ground is hidden where the bilinear weight is over this (`0..1`).
    pub hide: f32,
}

impl ShellCover {
    /// A validated cover.
    ///
    /// # Errors
    ///
    /// [`ShellCoverError`] on a size, placement or threshold out of range.
    pub fn new(
        size: [u32; 2],
        cell_m: f32,
        origin: [f32; 2],
        weights: Vec<u8>,
        hide: f32,
    ) -> Result<Self, ShellCoverError> {
        let cover = Self {
            size,
            cell_m,
            origin,
            weights,
            hide,
        };
        cover.validate()?;
        Ok(cover)
    }

    /// Checks the size, the placement and the threshold.
    ///
    /// # Errors
    ///
    /// [`ShellCoverError`].
    pub fn validate(&self) -> Result<(), ShellCoverError> {
        let [w, h] = self.size;
        if w < 2 || h < 2 || self.weights.len() as u64 != u64::from(w) * u64::from(h) {
            return Err(ShellCoverError::Size {
                width: w,
                height: h,
                len: self.weights.len(),
            });
        }
        if !(self.cell_m.is_finite() && self.cell_m > 0.0) || !self.origin.iter().all(|v| v.is_finite()) {
            return Err(ShellCoverError::Placement {
                cell_m: self.cell_m,
                origin: self.origin,
            });
        }
        if !(0.0..1.0).contains(&self.hide) {
            return Err(ShellCoverError::Hide(self.hide));
        }
        Ok(())
    }

    /// World XZ `(min, max)` of the node grid.
    #[must_use]
    pub fn bounds(&self) -> ([f32; 2], [f32; 2]) {
        let max = [
            self.origin[0] + self.cell_m * (self.size[0].saturating_sub(1)) as f32,
            self.origin[1] + self.cell_m * (self.size[1].saturating_sub(1)) as f32,
        ];
        (self.origin, max)
    }

    /// Bilinear weight `0..=1` at world `(x, z)`; `0` outside the node grid.
    #[must_use]
    pub fn weight_at(&self, x: f32, z: f32) -> f32 {
        let [w, h] = self.size;
        if w < 2 || h < 2 || self.weights.len() as u64 != u64::from(w) * u64::from(h) {
            return 0.0;
        }
        let fx = (x - self.origin[0]) / self.cell_m;
        let fz = (z - self.origin[1]) / self.cell_m;
        if !(fx >= 0.0 && fz >= 0.0 && fx <= (w - 1) as f32 && fz <= (h - 1) as f32) {
            return 0.0;
        }
        let (x0, z0) = (fx.floor() as usize, fz.floor() as usize);
        let (x1, z1) = ((x0 + 1).min(w as usize - 1), (z0 + 1).min(h as usize - 1));
        let (tx, tz) = (fx - x0 as f32, fz - z0 as f32);
        let g = |x: usize, z: usize| f32::from(self.weights[z * w as usize + x]) / 255.0;
        let a = g(x0, z0) + (g(x1, z0) - g(x0, z0)) * tx;
        let b = g(x0, z1) + (g(x1, z1) - g(x0, z1)) * tx;
        a + (b - a) * tz
    }

    /// `true` where the shell hides the ground: the weight at `(x, z)` is over [`Self::hide`].
    #[must_use]
    pub fn hides(&self, x: f32, z: f32) -> bool {
        self.weight_at(x, z) > self.hide
    }
}

/// One cliff shell: a render-only mesh layer's cover.
#[derive(Clone, Debug, PartialEq)]
pub struct ShellLayer {
    /// The layer id (the named-hole id rule).
    pub id: String,
    /// The cover mask.
    pub cover: ShellCover,
}

impl ShellLayer {
    /// A validated shell.
    ///
    /// # Errors
    ///
    /// [`ShellCoverError::Id`] on a bad id, or the cover's own error.
    pub fn new(id: impl Into<String>, cover: ShellCover) -> Result<Self, ShellCoverError> {
        let id = id.into();
        if !crate::holes::valid_hole_id(&id) {
            return Err(ShellCoverError::Id(id));
        }
        cover.validate()?;
        Ok(Self { id, cover })
    }
}

/// Cliff-shell switches (A/B and debugging). Insert as a resource; without one every switch is on.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellSettings {
    /// Shells and their covers take part at all. Off also hides the shell meshes (ADR-10408).
    pub enabled: bool,
    /// The covers hide the ground under the shells (off: the ground draws under the shells too).
    pub hide_ground: bool,
    /// Draw the render-only shell meshes (ADR-10408). Off hides those chunk entities and issues
    /// no load. The cover still follows [`Self::enabled`] and [`Self::hide_ground`].
    pub draw_meshes: bool,
}

impl Default for ShellSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            hide_ground: true,
            draw_meshes: true,
        }
    }
}

/// The world XZ of the centroid of lattice triangle `t` (0 lower `[v00, v01, v10]`, 1 upper
/// `[v10, v01, v11]`) of cell `(i, j)`.
#[must_use]
pub fn lattice_triangle_centroid(origin: [f32; 2], step: f32, i: u32, j: u32, t: u8) -> [f32; 2] {
    let f = if t == 0 { 1.0 / 3.0 } else { 2.0 / 3.0 };
    [
        origin[0] + (i as f32 + f) * step,
        origin[1] + (j as f32 + f) * step,
    ]
}

/// The lattice `(origin, step, cells)` of `map`'s sample grid, or `None` for a grid under 2 × 2 or
/// not square in samples.
#[must_use]
pub fn map_lattice(map: &TerrainMap) -> Option<([f32; 2], f32, u32)> {
    let n = map.width();
    if n < 2 || map.height() != n {
        return None;
    }
    let origin = map.sample_to_world(0, 0);
    let far = map.sample_to_world(n - 1, n - 1);
    let cells = n - 1;
    Some((origin, (far[0] - origin[0]) / cells as f32, cells))
}

/// Adds `shells`' covers to `cut` ([`LatticeHoleCut::add_cover`]): each shell visits only the cells
/// under its node grid, and a triangle is cut where [`ShellCover::hides`] its centroid.
pub fn add_shell_cover(cut: &mut LatticeHoleCut, shells: &[ShellLayer]) {
    let (origin, step, cells) = (cut.origin, cut.step, cut.cells);
    if step.is_nan() || step <= 0.0 {
        return;
    }
    for shell in shells {
        let (lo, hi) = shell.cover.bounds();
        let cell = |v: f32, o: f32, n: u32| -> u32 { (((v - o) / step).floor().max(0.0) as u32).min(n) };
        let lo = [
            cell(lo[0], origin[0], cells[0]).saturating_sub(1),
            cell(lo[1], origin[1], cells[1]).saturating_sub(1),
        ];
        let hi = [
            (cell(hi[0], origin[0], cells[0]) + 2).min(cells[0]),
            (cell(hi[1], origin[1], cells[1]) + 2).min(cells[1]),
        ];
        cut.add_cover(lo, hi, |i, j, t| {
            let c = lattice_triangle_centroid(origin, step, i, j, t);
            shell.cover.hides(c[0], c[1])
        });
    }
}

impl TerrainMeshLayers {
    /// Adds (or replaces, by id) a cliff shell and bumps the generation.
    pub fn push_shell(&mut self, shell: ShellLayer) {
        match self.shells.binary_search_by(|s| s.id.cmp(&shell.id)) {
            Ok(k) => self.shells[k] = shell,
            Err(k) => self.shells.insert(k, shell),
        }
        self.generation = self.generation.saturating_add(1);
    }

    /// Drops the shell `id`. Returns whether it was there.
    pub fn remove_shell(&mut self, id: &str) -> bool {
        let before = self.shells.len();
        self.shells.retain(|s| s.id != id);
        let removed = self.shells.len() != before;
        if removed {
            self.generation = self.generation.saturating_add(1);
        }
        removed
    }

    /// The cliff shells, sorted by id.
    #[must_use]
    pub fn shells(&self) -> &[ShellLayer] {
        &self.shells
    }

    /// The shell `id`.
    #[must_use]
    pub fn shell(&self, id: &str) -> Option<&ShellLayer> {
        self.shells.iter().find(|s| s.id == id)
    }

    /// `true` where world `(x, z)`, read as a pre-morph grid position, lies on a lattice triangle a
    /// shell cover hides on `map` (the CPU mirror of the drawn cover). Builds the windows: for
    /// one-off queries.
    #[must_use]
    pub fn shell_hides(&self, map: &TerrainMap, x: f32, z: f32) -> bool {
        self.lattice_hole_cut(map).is_some_and(|c| c.covers(x, z))
    }
}

/// How a shell is shaded and displaced (spec 26 § 2a.14): the values a map authors per shell set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShellLook {
    /// Chute spacing, metres.
    pub chute_m: f32,
    /// Relief amplitude factor.
    pub relief: f32,
    /// Linear color of the dark lag coat.
    pub lag: [f32; 3],
    /// Linear color of bare bedrock.
    pub bedrock: [f32; 3],
    /// Linear color of frost.
    pub frost: [f32; 3],
    /// Gain on the bedrock exposure.
    pub exposure_gain: f32,
    /// Floor of the bedrock exposure.
    pub exposure_floor: f32,
    /// Multiplier on the frost weight.
    pub frost_gain: f32,
    /// Bright ice by default with the dark coat in the gullies (`false`: the reverse).
    pub ice_default: bool,
}

fn hash3(x: i32, y: i32, z: i32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x9E37_79B1)
        ^ (y as u32).wrapping_mul(0x85EB_CA6B)
        ^ (z as u32).wrapping_mul(0xC2B2_AE35)
        ^ 0x27D4_EB2F;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h & 0x00FF_FFFF) as f32 / 16_777_215.0
}

/// Smooth value noise in `0..1` (trilinear over hashed lattice values, smoothstep weights).
#[must_use]
pub fn shell_noise(x: f32, y: f32, z: f32) -> f32 {
    let (xi, yi, zi) = (x.floor(), y.floor(), z.floor());
    let (fx, fy, fz) = (x - xi, y - yi, z - zi);
    let (ux, uy, uz) = (
        fx * fx * (3.0 - 2.0 * fx),
        fy * fy * (3.0 - 2.0 * fy),
        fz * fz * (3.0 - 2.0 * fz),
    );
    let (xi, yi, zi) = (xi as i32, yi as i32, zi as i32);
    let l = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let c = |dx: i32, dy: i32, dz: i32| hash3(xi + dx, yi + dy, zi + dz);
    let a = l(l(c(0, 0, 0), c(1, 0, 0), ux), l(c(0, 1, 0), c(1, 1, 0), ux), uy);
    let b = l(l(c(0, 0, 1), c(1, 0, 1), ux), l(c(0, 1, 1), c(1, 1, 1), ux), uy);
    l(a, b, uz)
}

fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The chute term (gullies 18 m deep, spurs 6 m out, from vertically stretched noise: `chute_m`
/// across, six times that down the face) plus half the 18 m ribs. Metres along the normal.
fn chute(p: [f32; 3], look: &ShellLook) -> f32 {
    let c = look.chute_m;
    let g = shell_noise(p[0] / c, p[1] / (c * 6.0), p[2] / c) * 2.0 - 1.0;
    let g2 = shell_noise(p[0] / (c * 0.4) + 11.0, p[1] / (c * 2.5), p[2] / (c * 0.4)) * 2.0 - 1.0;
    let gully = smooth(-0.35, 0.45, g * 0.8 + g2 * 0.2);
    let base = -18.0 + (6.0 + 18.0) * gully;
    let ribs = 4.0 * (shell_noise(p[0] / 18.0, p[1] / 80.0, p[2] / 18.0) * 2.0 - 1.0);
    base + 0.5 * ribs
}

/// Strata band weight and the position inside the ~10 m ledge period (0 at the lip).
fn strata(p: [f32; 3]) -> (f32, f32) {
    let band = smooth(0.52, 0.68, shell_noise(p[1] / 60.0, 3.0, 5.0));
    let k = p[1] / 10.0 + 0.8 * shell_noise(p[0] / 40.0, p[1] / 50.0, p[2] / 40.0);
    (band, k - k.floor())
}

/// Displacement along the rest normal, metres: chutes, ribs, strata ledges and broad 14 m block
/// ramps, times the piece size factor `s`, the shell weight ramp (`w` the cover weight) and the
/// flat-fringe fade (none where the rest normal's Y passes 0.85).
#[must_use]
pub fn shell_relief(p: [f32; 3], rest_normal: [f32; 3], w: f32, s: f32, look: &ShellLook) -> f32 {
    let wgt = smooth(0.55, 0.95, w);
    let fringe = 1.0 - smooth(0.60, 0.85, rest_normal[1]);
    if wgt <= 0.0 || fringe <= 0.0 {
        return 0.0;
    }
    let ribs = 4.0 * (shell_noise(p[0] / 18.0, p[1] / 80.0, p[2] / 18.0) * 2.0 - 1.0);
    let chutes = chute(p, look) - 0.5 * ribs;
    let (band, frac) = strata(p);
    let ledge = 1.5 * band * (smooth(0.0, 0.1, frac) - 0.5);
    let block = 0.65 * (shell_noise(p[0] / 14.0 + 7.0, p[1] / 35.0, p[2] / 14.0 + 3.0) * 2.0 - 1.0);
    (chutes + ribs + ledge + block) * look.relief * s * wgt * fringe
}

/// Bedrock exposure `0..=1` at `p`: the horizontal slope of the chute relief (3 m either side along
/// the face) per 4 m × 13 m joint block, times a 90 m freshness noise. With
/// [`ShellLook::ice_default`]: bright ice with the dark coat in the gullies.
#[must_use]
pub fn shell_exposure(p: [f32; 3], rest_normal: [f32; 3], look: &ShellLook) -> f32 {
    if look.ice_default {
        let c = chute(p, look);
        let coat = smooth(-4.0, -12.0, c);
        let patch = 0.8 + 0.2 * shell_noise(p[0] / 9.0, p[1] / 14.0, p[2] / 9.0);
        return (0.95 * (1.0 - 0.85 * coat) * patch).clamp(0.0, 1.0);
    }
    let h = [rest_normal[0], rest_normal[2]];
    let hl = (h[0] * h[0] + h[1] * h[1]).sqrt().max(1e-4);
    let t = [-h[1] / hl, h[0] / hl];
    let q = [
        ((p[0] / 4.0).floor() + 0.5) * 4.0,
        ((p[1] / 13.0).floor() + 0.5) * 13.0,
        ((p[2] / 4.0).floor() + 0.5) * 4.0,
    ];
    let a = chute([q[0] - 3.0 * t[0], q[1], q[2] - 3.0 * t[1]], look);
    let b = chute([q[0] + 3.0 * t[0], q[1], q[2] + 3.0 * t[1]], look);
    let slope = ((b - a) / 6.0).abs();
    let fresh = 0.45 + 0.55 * shell_noise(q[0] / 90.0, q[1] / 90.0, q[2] / 90.0);
    let brk = shell_noise(q[0] / 4.0 + 1.3, q[1] / 4.0, q[2] / 4.0 + 5.1);
    let e = smooth(1.4, 3.0, slope) * fresh * (0.55 + 0.45 * brk);
    (look.exposure_floor + e * look.exposure_gain).clamp(0.0, 1.0)
}

/// Frost weight per vertex. With [`ShellLook::ice_default`]: from the rest normal alone (faces
/// toward +Z and up). Otherwise along the gully floors and the strata shelves, leaning on the
/// normal. Before [`ShellLook::frost_gain`].
#[must_use]
pub fn shell_frost(p: [f32; 3], rest_normal: [f32; 3], look: &ShellLook) -> f32 {
    let facing =
        smooth(0.30, 0.85, rest_normal[2]) * (0.35 + 0.65 * smooth(0.05, 0.6, rest_normal[1] + 0.25));
    if look.ice_default {
        return facing;
    }
    let gully = smooth(-5.0, -13.0, chute(p, look));
    let (band, frac) = strata(p);
    let shelf = band * (1.0 - smooth(0.02, 0.30, frac)) * smooth(0.0, 0.08, frac);
    let lean =
        0.35 + 0.65 * (0.5 * smooth(0.0, 0.8, rest_normal[2]) + 0.5 * smooth(-0.3, 0.5, rest_normal[1]));
    (0.9 * gully.max(0.55 * shelf) * lean).clamp(0.0, 1.0)
}

/// A shell vertex's coat as a vertex color: r bedrock exposure, g frost (times
/// [`ShellLook::frost_gain`], clamped), b `1`.
#[must_use]
pub fn shell_coat(p: [f32; 3], rest_normal: [f32; 3], look: &ShellLook) -> [f32; 3] {
    [
        shell_exposure(p, rest_normal, look),
        (shell_frost(p, rest_normal, look) * look.frost_gain).clamp(0.0, 1.0),
        1.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok<T, E: std::fmt::Debug>(r: Result<T, E>) -> T {
        match r {
            Ok(v) => v,
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }

    fn err<T: std::fmt::Debug, E>(r: Result<T, E>) -> E {
        match r {
            Ok(v) => panic!("unexpected success: {v:?}"),
            Err(e) => e,
        }
    }

    /// Test fixture: a dark coated wall look.
    pub(crate) const COATED: ShellLook = ShellLook {
        chute_m: 70.0,
        relief: 1.0,
        lag: [0.045, 0.034, 0.025],
        bedrock: [0.19, 0.145, 0.115],
        frost: [0.50, 0.52, 0.55],
        exposure_gain: 0.7,
        exposure_floor: 0.0,
        frost_gain: 0.55,
        ice_default: false,
    };

    /// Test fixture: a bright ice scarp look.
    pub(crate) const ICE: ShellLook = ShellLook {
        chute_m: 45.0,
        relief: 0.45,
        lag: [0.19, 0.176, 0.156],
        bedrock: [0.55, 0.57, 0.61],
        frost: [0.60, 0.63, 0.67],
        exposure_gain: 0.8,
        exposure_floor: 0.18,
        frost_gain: 1.0,
        ice_default: true,
    };

    #[test]
    fn weight_is_bilinear_and_zero_outside() {
        let cover = ok(ShellCover::new(
            [2, 2],
            10.0,
            [0.0, 0.0],
            vec![0, 255, 0, 255],
            0.5,
        ));
        assert_eq!(cover.weight_at(0.0, 0.0), 0.0);
        assert_eq!(cover.weight_at(10.0, 0.0), 1.0);
        assert!((cover.weight_at(5.0, 5.0) - 0.5).abs() < 1e-6);
        assert_eq!(cover.weight_at(-0.1, 5.0), 0.0);
        assert_eq!(cover.weight_at(5.0, 10.1), 0.0);
        assert!(cover.hides(9.0, 3.0));
        assert!(!cover.hides(5.0, 3.0), "exactly the threshold is not over it");
    }

    #[test]
    fn bad_covers_are_refused_with_codes() {
        let e = err(ShellCover::new([3, 2], 1.0, [0.0; 2], vec![0; 5], 0.5));
        assert_eq!(e.code(), "shell_cover_size");
        let e = err(ShellCover::new([2, 2], 0.0, [0.0; 2], vec![0; 4], 0.5));
        assert_eq!(e.code(), "shell_cover_placement");
        let e = err(ShellCover::new([2, 2], 1.0, [0.0; 2], vec![0; 4], 1.0));
        assert_eq!(e.code(), "shell_cover_hide");
        let fine = ok(ShellCover::new([2, 2], 1.0, [0.0; 2], vec![0; 4], 0.5));
        assert_eq!(err(ShellLayer::new("bad id", fine)).code(), "shell_cover_id");
    }

    #[test]
    fn relief_and_coat_are_functions_of_position() {
        // Every LOD calls the same function of position: equal inputs give equal bits.
        for look in [COATED, ICE] {
            for k in 0..64 {
                let p = [
                    k as f32 * 3.7 - 90.0,
                    40.0 + k as f32 * 1.3,
                    12.0 - k as f32 * 2.1,
                ];
                let n = [0.8, 0.2, 0.56];
                let a = shell_relief(p, n, 0.9, 1.0, &look);
                assert_eq!(a.to_bits(), shell_relief(p, n, 0.9, 1.0, &look).to_bits());
                assert!(a.is_finite() && a.abs() < 40.0, "relief {a} at {p:?}");
                let c = shell_coat(p, n, &look);
                assert!(c.iter().all(|v| (0.0..=1.0).contains(v)), "coat {c:?}");
            }
        }
    }

    #[test]
    fn relief_fades_on_flat_fringe_and_outside_the_cover() {
        let p = [10.0, 20.0, 30.0];
        assert_eq!(
            shell_relief(p, [0.0, 0.9, 0.43], 1.0, 1.0, &COATED),
            0.0,
            "flat fringe"
        );
        assert_eq!(
            shell_relief(p, [1.0, 0.0, 0.0], 0.5, 1.0, &COATED),
            0.0,
            "under the weight ramp"
        );
    }

    #[test]
    fn noise_is_in_range_and_matches_its_lattice() {
        for k in 0..200 {
            let v = shell_noise(k as f32 * 0.37, k as f32 * -0.11, k as f32 * 0.07);
            assert!((0.0..=1.0).contains(&v));
        }
        // At a lattice point the noise is the hash there.
        assert_eq!(shell_noise(3.0, -2.0, 5.0).to_bits(), hash3(3, -2, 5).to_bits());
    }
}
