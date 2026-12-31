// SPDX-License-Identifier: MPL-2.0
//! The region-growing core: a graph of samples, the stopping rules and the breadth-first walk.
//!
//! Three rules compare the two ends of one link (label, height step, normal angle) and the
//! fourth compares a sample with the seed (distance cap). None of them looks at the order in
//! which samples were reached, so the grown set is the connected component of the seed in the
//! filtered graph: the same input always gives the same set, whatever order a graph lists its
//! neighbors in.

use std::collections::{HashMap, VecDeque};

use regia_core::math::{Quat, Vec3};

/// Most members one grown group may hold.
pub const MAX_GROW_MEMBERS: usize = 1 << 22;
/// Most links one grow may test. A point set whose link distance spans thousands of points per
/// sample stops here instead of holding the editor.
pub const MAX_GROW_LINKS: u64 = 1 << 28;

/// Why a grow or a group gesture was refused. [`GrowError::code`] is the agent's error code.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GrowError {
    /// The seed names nothing that can grow.
    #[error("{0}")]
    Seed(String),
    /// A rule is out of range.
    #[error("{0}")]
    Rules(String),
    /// The region holds more than [`MAX_GROW_MEMBERS`] members.
    #[error("the region holds more than {MAX_GROW_MEMBERS} members")]
    TooLarge,
    /// The walk tested more than [`MAX_GROW_LINKS`] links.
    #[error("the region needs more than {MAX_GROW_LINKS} neighbor tests")]
    TooDense,
    /// No splat points are loaded.
    #[error("no splat points are loaded")]
    NoSplats,
    /// A gesture needs a grown group.
    #[error("nothing is grown")]
    NoGroup,
    /// The group's members are gone (deleted, or their terrain was replaced).
    #[error("the grown group's members no longer exist")]
    Stale,
    /// A transform is not finite, or its scale is out of range.
    #[error("{0}")]
    Transform(String),
    /// The gesture would put members outside the terrain.
    #[error("the gesture would put members outside the terrain")]
    OutsideTerrain,
    /// The copy does not fit the store or the block group.
    #[error("{0}")]
    Full(String),
    /// Another tool or the terrain's active edit layer holds the target.
    #[error("{0}")]
    Busy(String),
    /// The scene edit under the gesture failed.
    #[error("{0}")]
    Edit(String),
}

impl GrowError {
    /// The stable lowercase code of the agent surface.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Seed(_) => "grow_seed",
            Self::Rules(_) => "grow_rules",
            Self::TooLarge => "grow_too_large",
            Self::TooDense => "grow_too_dense",
            Self::NoSplats => "grow_no_splats",
            Self::NoGroup => "grow_no_group",
            Self::Stale => "grow_stale",
            Self::Transform(_) => "grow_transform",
            Self::OutsideTerrain => "grow_outside_terrain",
            Self::Full(_) => "grow_full",
            Self::Busy(_) => "grow_busy",
            Self::Edit(_) => "grow_edit",
        }
    }

    /// What to do about it.
    #[must_use]
    pub fn hint(&self) -> &'static str {
        match self {
            Self::Seed(_) => "name one existing member: see the seed table of agents/grow-region-select.md",
            Self::Rules(_) => "limits are finite and not negative; null turns a rule off",
            Self::TooLarge => "add a rule or lower max_distance",
            Self::TooDense => "lower link_distance or max_distance",
            Self::NoSplats => "load a splat scene first",
            Self::NoGroup | Self::Stale => "call editor.select_grow first",
            Self::Transform(_) => "translate is finite meters, degrees is finite, scale is 0.01 to 100",
            Self::OutsideTerrain => "use a shorter translation or a smaller scale",
            Self::Full(_) => "grow a smaller region, or move instead of copy",
            Self::Busy(_) => "finish the stroke, or unlock and show the active edit layer",
            Self::Edit(_) => "check that the members still exist and are not locked",
        }
    }
}

/// The stopping rules. `None` (or `false`) turns one off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrowRules {
    /// Stop where the material or semantic label changes.
    pub label: bool,
    /// Stop where the height differs by more than this between neighbors, meters.
    pub height_step: Option<f32>,
    /// Stop where the normals of neighbors differ by more than this, degrees.
    pub normal_angle: Option<f32>,
    /// Stop farther than this from the seed, meters.
    pub max_distance: Option<f32>,
    /// How far apart two free-standing points (scatter, splats) may be and still be neighbors,
    /// meters. Terrain cells and voxels touch their grid neighbors instead.
    pub link_distance: f32,
}

impl GrowRules {
    /// Refuses limits that are negative or not finite.
    ///
    /// # Errors
    /// [`GrowError::Rules`] naming the limit.
    pub fn validate(&self) -> Result<(), GrowError> {
        for (name, limit) in [
            ("height_step", self.height_step),
            ("normal_angle", self.normal_angle),
            ("max_distance", self.max_distance),
        ] {
            if limit.is_some_and(|v| !v.is_finite() || v < 0.0) {
                return Err(GrowError::Rules(format!(
                    "`{name}` must be finite and at least 0, or null"
                )));
            }
        }
        if !self.link_distance.is_finite() || !(0.001..=10_000.0).contains(&self.link_distance) {
            return Err(GrowError::Rules(
                "`link_distance` must be between 0.001 and 10000".into(),
            ));
        }
        Ok(())
    }

    /// Whether the region may cross from `from` to its neighbor `to`.
    fn crosses(&self, from: &GrowSample, to: &GrowSample, signed_normals: bool) -> bool {
        if self.label && from.label != to.label {
            return false;
        }
        if self
            .height_step
            .is_some_and(|limit| (to.position.y - from.position.y).abs() > limit)
        {
            return false;
        }
        if let (Some(limit), Some(a), Some(b)) = (self.normal_angle, from.normal, to.normal) {
            // atan2 of the cross and dot products: exactly 0 for equal normals, so a limit of 0
            // keeps a flat surface together (acos of a rounded dot product would not).
            let dot = a.dot(b);
            let dot = if signed_normals { dot } else { dot.abs() };
            if a.cross(b).length().atan2(dot).to_degrees() > limit {
                return false;
            }
        }
        true
    }
}

/// What the rules read of one sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrowSample {
    /// World position.
    pub position: Vec3,
    /// Material or semantic label. Two unlabeled samples match.
    pub label: Option<u32>,
    /// Unit normal; without one the normal rule does not stop at this sample.
    pub normal: Option<Vec3>,
}

/// Samples and their neighbors.
pub trait GrowGraph {
    /// Samples in the graph; indices run from 0.
    fn len(&self) -> usize;
    /// Whether there are none.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Sample `index`.
    fn sample(&self, index: usize) -> GrowSample;
    /// Appends the neighbors of `index` to `out`, in any order. Reached samples may be left out.
    fn neighbors(&self, index: usize, out: &mut Vec<usize>);
    /// Told once for every sample that joined the region.
    fn reached(&mut self, _index: usize) {}
    /// Whether a normal and its opposite differ (a surface) or name one axis (a flat splat).
    fn signed_normals(&self) -> bool {
        true
    }
}

/// Grows from `seed` until the rules stop it. The result is sorted and holds the seed.
///
/// # Errors
/// [`GrowError::Seed`], [`GrowError::Rules`], [`GrowError::TooLarge`] or [`GrowError::TooDense`].
pub fn grow<G: GrowGraph>(graph: &mut G, rules: &GrowRules, seed: usize) -> Result<Vec<usize>, GrowError> {
    let _span = tracing::info_span!(target: "regia_editor", "grow_region").entered();
    rules.validate()?;
    if seed >= graph.len() {
        return Err(GrowError::Seed(format!("the seed {seed} does not exist")));
    }
    let signed = graph.signed_normals();
    let origin = graph.sample(seed).position;
    let mut reached = vec![0u64; graph.len().div_ceil(64)];
    let mut members = vec![seed];
    let mut queue = VecDeque::from([seed]);
    reached[seed / 64] |= 1 << (seed % 64);
    graph.reached(seed);
    let mut near = Vec::new();
    let mut links = 0u64;
    while let Some(index) = queue.pop_front() {
        let from = graph.sample(index);
        near.clear();
        graph.neighbors(index, &mut near);
        links += near.len() as u64;
        if links > MAX_GROW_LINKS {
            return Err(GrowError::TooDense);
        }
        for &next in &near {
            if reached[next / 64] & (1 << (next % 64)) != 0 {
                continue;
            }
            let to = graph.sample(next);
            if rules
                .max_distance
                .is_some_and(|limit| to.position.distance(origin) > limit)
                || !rules.crosses(&from, &to, signed)
            {
                continue;
            }
            if members.len() == MAX_GROW_MEMBERS {
                return Err(GrowError::TooLarge);
            }
            reached[next / 64] |= 1 << (next % 64);
            graph.reached(next);
            members.push(next);
            queue.push_back(next);
        }
    }
    members.sort_unstable();
    Ok(members)
}

/// Free-standing points linked by distance: scatter instances and splats. A hash grid with one
/// link distance per cell finds the neighbors in the 27 cells around a point.
pub struct PointGraph {
    samples: Vec<GrowSample>,
    signed: bool,
    link: f32,
    cells: HashMap<[i64; 3], Vec<usize>>,
}

impl PointGraph {
    /// Links every pair of `samples` at most `link` apart.
    #[must_use]
    pub fn new(samples: Vec<GrowSample>, link: f32, signed: bool) -> Self {
        let mut cells: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
        for (index, sample) in samples.iter().enumerate() {
            cells
                .entry(Self::cell(sample.position, link))
                .or_default()
                .push(index);
        }
        Self {
            samples,
            signed,
            link,
            cells,
        }
    }

    fn cell(position: Vec3, link: f32) -> [i64; 3] {
        position.to_array().map(|v| (v / link).floor() as i64)
    }
}

impl GrowGraph for PointGraph {
    fn len(&self) -> usize {
        self.samples.len()
    }

    fn sample(&self, index: usize) -> GrowSample {
        self.samples[index]
    }

    fn neighbors(&self, index: usize, out: &mut Vec<usize>) {
        let position = self.samples[index].position;
        let [x, y, z] = Self::cell(position, self.link);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let key = [x.saturating_add(dx), y.saturating_add(dy), z.saturating_add(dz)];
                    if let Some(cell) = self.cells.get(&key) {
                        out.extend(cell.iter().copied().filter(|other| {
                            *other != index && self.samples[*other].position.distance(position) <= self.link
                        }));
                    }
                }
            }
        }
    }

    /// A reached point leaves its cell, so a dense region does not list it again.
    fn reached(&mut self, index: usize) {
        let key = Self::cell(self.samples[index].position, self.link);
        if let Some(cell) = self.cells.get_mut(&key)
            && let Some(at) = cell.iter().position(|other| *other == index)
        {
            cell.swap_remove(at);
        }
    }

    fn signed_normals(&self) -> bool {
        self.signed
    }
}

/// The axis a group turns about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GrowAxis {
    /// World X.
    X,
    /// World Y (up).
    #[default]
    Y,
    /// World Z.
    Z,
}

impl GrowAxis {
    /// Unit vector.
    #[must_use]
    pub fn vector(self) -> Vec3 {
        match self {
            Self::X => Vec3::X,
            Self::Y => Vec3::Y,
            Self::Z => Vec3::Z,
        }
    }

    /// The protocol name (`x`, `y`, `z`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::X => "x",
            Self::Y => "y",
            Self::Z => "z",
        }
    }
}

/// One gesture: scale, then turn, about the pivot, then translate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupTransform {
    /// Meters, world space.
    pub translate: Vec3,
    /// The axis of the turn.
    pub axis: GrowAxis,
    /// The turn, degrees, right-handed about [`GroupTransform::axis`].
    pub degrees: f32,
    /// Uniform scale.
    pub scale: f32,
}

impl Default for GroupTransform {
    fn default() -> Self {
        Self {
            translate: Vec3::ZERO,
            axis: GrowAxis::Y,
            degrees: 0.0,
            scale: 1.0,
        }
    }
}

impl GroupTransform {
    /// Refuses values that are not finite and scales outside 0.01 to 100.
    ///
    /// # Errors
    /// [`GrowError::Transform`].
    pub fn validate(&self) -> Result<(), GrowError> {
        if !self.translate.is_finite() || !self.degrees.is_finite() {
            return Err(GrowError::Transform(
                "translate and degrees must be finite".into(),
            ));
        }
        if !(0.01..=100.0).contains(&self.scale) {
            return Err(GrowError::Transform("scale must be between 0.01 and 100".into()));
        }
        Ok(())
    }

    /// Whether it leaves everything in place.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.translate == Vec3::ZERO && self.degrees % 360.0 == 0.0 && self.scale == 1.0
    }

    /// The turn in quarter turns (0 to 3) when it is a whole number of them.
    #[must_use]
    pub fn quarter_turns(&self) -> Option<u32> {
        let turns = self.degrees / 90.0;
        (turns.fract() == 0.0).then(|| (f64::from(turns).rem_euclid(4.0)) as u32)
    }

    /// Sine and cosine of the turn, exact for quarter turns.
    #[must_use]
    pub fn sin_cos(&self) -> (f64, f64) {
        match self.quarter_turns() {
            Some(0) => (0.0, 1.0),
            Some(1) => (1.0, 0.0),
            Some(2) => (0.0, -1.0),
            Some(_) => (-1.0, 0.0),
            None => f64::from(self.degrees).to_radians().sin_cos(),
        }
    }

    /// The turn as a quaternion.
    #[must_use]
    pub fn rotation(&self) -> Quat {
        if self.quarter_turns() == Some(0) {
            Quat::IDENTITY
        } else {
            Quat::from_axis_angle(self.axis.vector(), self.degrees.to_radians())
        }
    }

    /// Where the gesture about `pivot` puts `point`.
    #[must_use]
    pub fn apply(&self, pivot: Vec3, point: Vec3) -> Vec3 {
        if self.scale == 1.0 && self.quarter_turns() == Some(0) {
            // No pivot round trip, so a pure translation adds exactly.
            return point + self.translate;
        }
        let (sin, cos) = self.sin_cos();
        let (sin, cos) = (sin as f32, cos as f32);
        let d = (point - pivot) * self.scale;
        let turned = match self.axis {
            GrowAxis::X => Vec3::new(d.x, d.y * cos - d.z * sin, d.y * sin + d.z * cos),
            GrowAxis::Y => Vec3::new(d.x * cos + d.z * sin, d.y, d.z * cos - d.x * sin),
            GrowAxis::Z => Vec3::new(d.x * cos - d.y * sin, d.x * sin + d.y * cos, d.z),
        };
        pivot + turned + self.translate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: GrowRules = GrowRules {
        label: false,
        height_step: None,
        normal_angle: None,
        max_distance: None,
        link_distance: 1.0,
    };

    fn row(n: usize, sample: impl Fn(usize) -> GrowSample) -> PointGraph {
        PointGraph::new((0..n).map(sample).collect(), 1.0, true)
    }

    fn flat(x: usize) -> GrowSample {
        GrowSample {
            position: Vec3::new(x as f32, 0.0, 0.0),
            label: None,
            normal: Some(Vec3::Y),
        }
    }

    #[test]
    fn each_rule_stops_a_row_of_points() {
        let label = |x: usize| GrowSample {
            label: Some(u32::from(x > 3)),
            ..flat(x)
        };
        let rules = GrowRules { label: true, ..OPEN };
        assert_eq!(grow(&mut row(8, label), &rules, 1), Ok(vec![0, 1, 2, 3]));
        assert_eq!(grow(&mut row(8, label), &OPEN, 1).map(|m| m.len()), Ok(8));

        let normal = |x: usize| GrowSample {
            normal: Some(if x > 4 { Vec3::X } else { Vec3::Y }),
            ..flat(x)
        };
        let rules = GrowRules {
            normal_angle: Some(45.0),
            ..OPEN
        };
        assert_eq!(grow(&mut row(8, normal), &rules, 0), Ok(vec![0, 1, 2, 3, 4]));
        let rules = GrowRules {
            normal_angle: Some(90.5),
            ..OPEN
        };
        assert_eq!(grow(&mut row(8, normal), &rules, 0).map(|m| m.len()), Ok(8));

        let rules = GrowRules {
            max_distance: Some(2.0),
            ..OPEN
        };
        assert_eq!(grow(&mut row(8, flat), &rules, 4), Ok(vec![2, 3, 4, 5, 6]));

        // The step is measured between neighbors: a ramp passes, a jump of the same height stops.
        let step = |x: usize| GrowSample {
            position: Vec3::new(x as f32 * 0.5, if x > 3 { 0.8 } else { 0.1 * x as f32 }, 0.0),
            ..flat(x)
        };
        let rules = GrowRules {
            height_step: Some(0.2),
            ..OPEN
        };
        assert_eq!(grow(&mut row(8, step), &rules, 0), Ok(vec![0, 1, 2, 3]));
    }

    #[test]
    fn equal_normals_pass_a_zero_angle() {
        let n = Vec3::new(0.3, 0.9, -0.2).normalize();
        let rules = GrowRules {
            normal_angle: Some(0.0),
            ..OPEN
        };
        let mut graph = row(5, |x| GrowSample {
            normal: Some(n),
            ..flat(x)
        });
        assert_eq!(grow(&mut graph, &rules, 2).map(|m| m.len()), Ok(5));
    }

    #[test]
    fn a_gap_wider_than_the_link_stops_and_the_seed_range_is_checked() {
        let mut graph = PointGraph::new([0.0, 1.0, 2.5].map(flat_at).to_vec(), 1.0, true);
        assert_eq!(grow(&mut graph, &OPEN, 0), Ok(vec![0, 1]));
        assert_eq!(
            grow(&mut graph, &OPEN, 3).expect_err("no such seed").code(),
            "grow_seed"
        );
        let bad = GrowRules {
            height_step: Some(f32::NAN),
            ..OPEN
        };
        assert_eq!(grow(&mut graph, &bad, 0).expect_err("nan").code(), "grow_rules");
    }

    fn flat_at(x: f32) -> GrowSample {
        GrowSample {
            position: Vec3::new(x, 0.0, 0.0),
            label: None,
            normal: None,
        }
    }

    /// The set does not depend on how the points are listed: reversed input gives the mirrored set.
    #[test]
    fn the_set_does_not_depend_on_the_listing_order() {
        let points: Vec<GrowSample> = (0..200)
            .map(|i| {
                let (x, z) = (i % 20, i / 20);
                GrowSample {
                    position: Vec3::new(x as f32, ((x * 7 + z * 3) % 5) as f32 * 0.3, z as f32),
                    label: Some(u32::from((x + z) % 6 == 0)),
                    normal: None,
                }
            })
            .collect();
        let rules = GrowRules {
            label: true,
            height_step: Some(0.7),
            max_distance: Some(9.0),
            link_distance: 1.6,
            ..OPEN
        };
        let forward = grow(&mut PointGraph::new(points.clone(), 1.6, true), &rules, 105).expect("grow");
        let again = grow(&mut PointGraph::new(points.clone(), 1.6, true), &rules, 105).expect("grow");
        assert_eq!(forward, again);
        assert!(forward.len() > 20 && forward.len() < 200, "{}", forward.len());
        let reversed: Vec<GrowSample> = points.into_iter().rev().collect();
        let mut mirrored: Vec<usize> = grow(&mut PointGraph::new(reversed, 1.6, true), &rules, 199 - 105)
            .expect("grow")
            .into_iter()
            .map(|i| 199 - i)
            .collect();
        mirrored.sort_unstable();
        assert_eq!(forward, mirrored);
    }

    #[test]
    fn four_quarter_turns_come_back_and_the_matrix_matches_the_quaternion() {
        let pivot = Vec3::new(3.0, 1.0, -2.0);
        for axis in [GrowAxis::X, GrowAxis::Y, GrowAxis::Z] {
            let quarter = GroupTransform {
                axis,
                degrees: 90.0,
                ..GroupTransform::default()
            };
            let start = Vec3::new(5.0, 4.0, 1.0);
            let mut point = start;
            for _ in 0..4 {
                point = quarter.apply(pivot, point);
            }
            assert_eq!(point, start);
            let free = GroupTransform {
                translate: Vec3::new(1.0, 2.0, 3.0),
                axis,
                degrees: 33.0,
                scale: 1.5,
            };
            let expected = pivot + free.rotation() * ((start - pivot) * 1.5) + free.translate;
            assert!(free.apply(pivot, start).distance(expected) < 1e-4);
        }
    }

    #[test]
    fn transforms_are_checked() {
        let bad = GroupTransform {
            scale: 0.0,
            ..GroupTransform::default()
        };
        assert_eq!(bad.validate().expect_err("scale").code(), "grow_transform");
        let turns = GroupTransform {
            degrees: -90.0,
            ..GroupTransform::default()
        };
        assert_eq!(turns.quarter_turns(), Some(3));
        assert!(
            GroupTransform {
                degrees: 720.0,
                ..GroupTransform::default()
            }
            .is_identity()
        );
    }
}
