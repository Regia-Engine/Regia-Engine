// SPDX-License-Identifier: MPL-2.0
//! The garment generator: closed-form shapes around the generated body, nothing scanned or imported.
//!
//! Each layer lies at its own distance around the body, so layers start without touching. Openings are
//! cut for neck, hands, feet, hems and jacket fronts; a jacket front is held together by button stitches.

use regia_core::glam::DVec3;
use regia_physics::cloth::learned::contact::count_triangle_intersections;
use regia_physics::cloth::learned::{
    DEFAULT_STITCH_STIFFNESS, LearnedEnergyMesh, LearnedHinge, LearnedStitch, LearnedTriangle, LearnedVertex,
};

use super::body::{Body, PosedBody, part};
use super::error::ClothTrainError;
use super::rng::SeededRng;
use super::surface::{Surface, cut, edges, extract, relax, smooth_min};

/// The garments of the generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GarmentKind {
    /// Long-sleeved shirt.
    Shirt,
    /// Open jacket with buttons over a shirt: two layers.
    JacketOverShirt,
    /// Trousers.
    Trousers,
    /// Long tunic under a sleeveless vest: two layers.
    TunicAndVest,
    /// Cape held at the shoulders.
    Cape,
    /// Skirt.
    Skirt,
    /// Open coat with buttons over a long shirt: two layers. Kept for the acceptance run; a manifest
    /// cannot name it.
    CrewUniform,
}

impl GarmentKind {
    /// Every garment that training may use.
    pub const ALL: [Self; 6] = [
        Self::Shirt,
        Self::JacketOverShirt,
        Self::Trousers,
        Self::TunicAndVest,
        Self::Cape,
        Self::Skirt,
    ];

    /// Name of the garment in a dataset manifest.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Shirt => "shirt",
            Self::JacketOverShirt => "jacket_over_shirt",
            Self::Trousers => "trousers",
            Self::TunicAndVest => "tunic_and_vest",
            Self::Cape => "cape",
            Self::Skirt => "skirt",
            Self::CrewUniform => "crew_uniform",
        }
    }

    /// The training garment called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.name() == name)
    }

    fn layers(self) -> Vec<LayerShape> {
        let top = LayerShape {
            parts: TRUNK_AND_ARMS,
            flare: None,
            opening: Opening::Neck,
            hem: 0.93,
            limb_end: 1.85,
            open_front: false,
            blend: 0.05,
            ease: 1.0,
        };
        match self {
            Self::Shirt => vec![top],
            Self::JacketOverShirt => vec![
                top.clone(),
                LayerShape {
                    hem: 0.90,
                    limb_end: 1.75,
                    open_front: true,
                    ..top
                },
            ],
            Self::CrewUniform => vec![
                LayerShape {
                    hem: 0.88,
                    limb_end: 1.88,
                    ..top.clone()
                },
                LayerShape {
                    flare: Some([0.95, 0.66, 0.15, 0.22]),
                    hem: 0.74,
                    limb_end: 1.8,
                    open_front: true,
                    ..top
                },
            ],
            Self::Trousers => vec![LayerShape {
                parts: &[
                    part::PELVIS,
                    part::THIGHS[0],
                    part::SHINS[0],
                    part::THIGHS[1],
                    part::SHINS[1],
                ],
                flare: None,
                opening: Opening::Waist(1.02),
                hem: 0.0,
                limb_end: 1.88,
                open_front: false,
                // Both keep the legs apart below the crotch.
                blend: 0.03,
                ease: 0.6,
            }],
            Self::TunicAndVest => {
                let tunic = LayerShape {
                    flare: Some([0.95, 0.60, 0.15, 0.24]),
                    hem: 0.66,
                    limb_end: 1.3,
                    ..top
                };
                // The blend widens the tunic above the top of its flare. The vest needs the same flare
                // to stay outside it there.
                let vest = LayerShape {
                    hem: 0.98,
                    limb_end: 0.3,
                    ..tunic.clone()
                };
                vec![tunic, vest]
            }
            Self::Cape => Vec::new(),
            Self::Skirt => vec![LayerShape {
                parts: &[part::PELVIS, part::BELLY],
                flare: Some([0.98, 0.42, 0.13, 0.30]),
                opening: Opening::Waist(1.04),
                hem: 0.50,
                limb_end: 2.0,
                open_front: false,
                blend: 0.05,
                ease: 1.0,
            }],
        }
    }
}

const TRUNK_AND_ARMS: &[usize] = &[
    part::PELVIS,
    part::BELLY,
    part::CHEST,
    part::SHOULDERS,
    part::UPPER_ARMS[0],
    part::FOREARMS[0],
    part::UPPER_ARMS[1],
    part::FOREARMS[1],
];

/// Where a layer is held.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Opening {
    /// A hole around the neck.
    Neck,
    /// Open above this height.
    Waist(f64),
}

/// One layer of a garment; heights are those of a figure of 1.75 m.
#[derive(Debug, Clone, PartialEq)]
struct LayerShape {
    parts: &'static [usize],
    /// Cone below the trunk: top height, bottom height, top radius, bottom radius.
    flare: Option<[f64; 4]>,
    opening: Opening,
    hem: f64,
    /// Where sleeves or legs end: 1 at the elbow or knee, 2 at the wrist or ankle.
    limb_end: f64,
    open_front: bool,
    /// Width of the blend between body parts.
    blend: f64,
    /// Part of the garment's ease that this layer takes.
    ease: f64,
}

/// Rest angles of the garment's folds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FoldShape {
    /// The cloth wants to be flat.
    Flat,
    /// The cloth wants to keep the generated shape.
    Shaped,
    /// Flat with vertical pleats and a folded edge at the opening, bent by up to this angle in radians.
    Creased(f64),
}

/// Everything that varies between two garments of a kind.
#[derive(Debug, Clone, PartialEq)]
pub struct GarmentSpec {
    /// Which garment.
    pub kind: GarmentKind,
    /// Size of the extraction cells in meters; the mean edge length is close to it.
    pub cell: f64,
    /// Distance of the inner layer from the body in meters.
    pub ease: f64,
    /// Added distance per layer in meters.
    pub layer_step: f64,
    /// Offset of the extraction grid in cells; the x part is ignored.
    pub grid_shift: DVec3,
    /// Bending stiffness.
    pub edge_ke: f64,
    /// Shear stiffness.
    pub tri_ke: f64,
    /// Area stiffness.
    pub tri_ka: f64,
    /// Mass per area in kg/m².
    pub density: f64,
    /// Friction coefficient of the cloth and the body.
    pub friction: f64,
    /// Soft hold around the opening, 0 to 1.
    pub attach: f64,
    /// Rest angles.
    pub folds: FoldShape,
}

impl GarmentSpec {
    /// The middle of every range of spec 55 § 11.10.
    #[must_use]
    pub fn new(kind: GarmentKind) -> Self {
        Self {
            kind,
            cell: 0.045,
            ease: 0.018,
            layer_step: 0.016,
            grid_shift: DVec3::splat(0.5),
            edge_ke: 1e-3,
            tri_ke: 10.0,
            tri_ka: 20.0,
            density: 0.2,
            friction: 0.6,
            attach: 0.2,
            folds: FoldShape::Flat,
        }
    }

    /// Draws a random garment of `kind` from the ranges of spec 55 § 11.10.
    #[must_use]
    pub fn sample(kind: GarmentKind, rng: &mut SeededRng) -> Self {
        let folds = match rng.index(3) {
            0 => FoldShape::Flat,
            1 => FoldShape::Shaped,
            _ => FoldShape::Creased(rng.range(0.2, 1.2)),
        };
        Self {
            kind,
            cell: rng.range(0.040, 0.055),
            ease: rng.range(0.012, 0.025),
            layer_step: rng.range(0.014, 0.020),
            grid_shift: DVec3::new(rng.unit(), rng.unit(), rng.unit()),
            edge_ke: rng.log_range(1e-5, 1e-1),
            tri_ke: rng.log_range(1.0, 100.0),
            tri_ka: rng.log_range(2.0, 200.0),
            density: rng.range(0.08, 0.8),
            friction: rng.range(0.1, 1.0),
            attach: if rng.chance(0.5) {
                rng.range(0.05, 0.5)
            } else {
                0.0
            },
            folds,
        }
    }
}

/// Joints and weights that carry one garment vertex.
type SkinRow = [(usize, f64); 4];

/// A generated garment on a body in the rest pose.
#[derive(Debug, Clone)]
pub struct Garment {
    /// The mesh the energy works on.
    pub mesh: LearnedEnergyMesh,
    /// Vertex positions in the rest pose of the body.
    pub rest: Vec<DVec3>,
    /// Area that belongs to each vertex in m².
    pub vertex_area: Vec<f64>,
    skin: Vec<SkinRow>,
}

impl Garment {
    /// Builds the garment around `body`.
    ///
    /// # Errors
    /// [`ClothTrainError::ConfigInvalid`] when the shape has no usable surface or its layers touch.
    pub fn generate(spec: &GarmentSpec, body: &Body) -> Result<Self, ClothTrainError> {
        let mut parts = Vec::new();
        if spec.kind == GarmentKind::Cape {
            parts.push(cape_surface(spec, body));
        }
        for (level, shape) in spec.kind.layers().iter().enumerate() {
            let distance = spec.ease * shape.ease + spec.layer_step * level as f64;
            parts.push(layer_surface(spec, shape, body, distance));
        }
        Self::assemble(spec, body, &parts)
    }

    fn assemble(spec: &GarmentSpec, body: &Body, parts: &[LayerPart]) -> Result<Self, ClothTrainError> {
        let mut rest = Vec::new();
        let mut mesh = LearnedEnergyMesh::default();
        for (layer, piece) in parts.iter().enumerate() {
            let base = rest.len() as u32;
            let layer = layer as u8;
            rest.extend_from_slice(&piece.surface.positions);
            for hold in &piece.hold {
                mesh.vertices.push(LearnedVertex {
                    attach: if *hold == Hold::Soft {
                        spec.attach as f32
                    } else {
                        0.0
                    },
                    friction: spec.friction as f32,
                    pin: *hold == Hold::Pinned,
                    layer,
                    ..LearnedVertex::default()
                });
            }
            let positions: Vec<_> = rest.iter().map(|p| p.as_vec3()).collect();
            for t in &piece.surface.triangles {
                let indices = t.map(|i| i + base);
                let triangle = LearnedTriangle::from_rest_3d(
                    indices,
                    layer,
                    &positions,
                    spec.tri_ke as f32,
                    spec.tri_ka as f32,
                );
                mesh.triangles.push(triangle.ok_or_else(|| unusable(spec))?);
            }
            for hinge in edges(&piece.surface.triangles).1 {
                let indices = hinge.map(|i| i + base);
                let Some(mut row) = LearnedHinge::from_rest_3d(indices, &positions, spec.edge_ke as f32)
                else {
                    return Err(unusable(spec));
                };
                row.rest_angle = match spec.folds {
                    FoldShape::Shaped => row.rest_angle,
                    FoldShape::Flat => 0.0,
                    FoldShape::Creased(angle) => {
                        let ends = [rest[indices[2] as usize], rest[indices[3] as usize]];
                        let at_opening = hinge[2..].iter().any(|i| piece.hold[*i as usize] == Hold::Soft);
                        (angle * crease(ends, at_opening)) as f32
                    }
                };
                mesh.hinges.push(row);
            }
            mesh.stitches.extend(piece.buttons.iter().map(|[u, v]| {
                let gap = rest[(u + base) as usize].distance(rest[(v + base) as usize]);
                LearnedStitch {
                    u: u + base,
                    v: v + base,
                    rest_length: gap as f32,
                    stiffness: DEFAULT_STITCH_STIFFNESS,
                }
            }));
        }
        if !mesh.vertices.iter().any(|v| v.pin) {
            return Err(unusable(spec));
        }
        let mut vertex_area = vec![0.0; rest.len()];
        for t in &mesh.triangles {
            for i in t.indices {
                vertex_area[i as usize] += f64::from(t.area) / 3.0;
            }
        }
        mesh.compute_vertex_masses(&vec![spec.density as f32; rest.len()]);
        mesh.validate()?;
        let triangles: Vec<[u32; 3]> = mesh.triangles.iter().map(|t| t.indices).collect();
        let positions: Vec<_> = rest.iter().map(|p| p.as_vec3()).collect();
        let crossings = count_triangle_intersections(&positions, &triangles, &[]);
        if crossings > 0 {
            return Err(ClothTrainError::ConfigInvalid(format!(
                "generated {} crosses itself in {crossings} places",
                spec.kind.name()
            )));
        }
        let skin = rest.iter().map(|p| skin_row(body, *p)).collect();
        Ok(Self {
            mesh,
            rest,
            vertex_area,
            skin,
        })
    }

    /// Vertex targets for a placed body: linear blend skinning of the rest shape.
    #[must_use]
    pub fn targets(&self, body: &Body, pose: &PosedBody) -> Vec<DVec3> {
        self.rest
            .iter()
            .zip(&self.skin)
            .map(|(p, row)| {
                row.iter()
                    .map(|(joint, w)| pose.carry(body, *joint, *p) * *w)
                    .sum()
            })
            .collect()
    }
}

fn unusable(spec: &GarmentSpec) -> ClothTrainError {
    ClothTrainError::ConfigInvalid(format!("generated {} has no usable surface", spec.kind.name()))
}

/// Sign and strength of the crease on an edge, from -1 to 1.
fn crease([a, b]: [DVec3; 2], at_opening: bool) -> f64 {
    if at_opening {
        return 1.0;
    }
    let along = (b - a).normalize_or_zero();
    if along.y.abs() < 0.8 {
        return 0.0;
    }
    // Sixteen pleats around the body, folded in turn to either side.
    let middle = 0.5 * (a + b);
    let wave = (8.0 * middle.x.atan2(middle.z)).cos();
    if wave.abs() > 0.8 { wave.signum() } else { 0.0 }
}

fn skin_row(body: &Body, p: DVec3) -> SkinRow {
    let mut near: Vec<(f64, usize)> = Vec::new();
    for c in &body.capsules {
        let d = c.distance(p).max(0.0);
        match near.iter_mut().find(|(_, joint)| *joint == c.joint) {
            Some(slot) => slot.0 = slot.0.min(d),
            None => near.push((d, c.joint)),
        }
    }
    near.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut row: SkinRow = std::array::from_fn(|k| (near[k].1, (near[k].0 + 0.01).powi(-4)));
    let total: f64 = row.iter().map(|(_, w)| w).sum();
    for (_, w) in &mut row {
        *w /= total;
    }
    row
}

/// How a vertex is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    Free,
    Soft,
    Pinned,
}

/// Surface of one layer with its holds and button stitches.
struct LayerPart {
    surface: Surface,
    hold: Vec<Hold>,
    buttons: Vec<[u32; 2]>,
}

fn layer_surface(spec: &GarmentSpec, shape: &LayerShape, body: &Body, distance: f64) -> LayerPart {
    let h = body.height;
    let neck_radius = body.capsules[part::NECK].radius + 0.035 * h;
    let blend = shape.blend * h;
    let field = |p: DVec3| {
        let mut d = f64::MAX;
        for i in shape.parts {
            let part_distance = body.capsules[*i].distance(p);
            d = if d == f64::MAX {
                part_distance
            } else {
                smooth_min(d, part_distance, blend)
            };
        }
        if let Some(flare) = shape.flare {
            d = smooth_min(d, flare_distance(flare.map(|v| v * h), p), blend);
        }
        d - distance
    };
    let keep_point = |p: DVec3| {
        let above_hem = p.y > shape.hem * h;
        let below_opening = match shape.opening {
            Opening::Neck => p.y < 1.40 * h || p.x.hypot(p.z) > neck_radius,
            Opening::Waist(top) => p.y < top * h,
        };
        above_hem && below_opening && limb_position(shape, body, p).is_none_or(|v| v < shape.limb_end)
    };
    let keep = |t: [DVec3; 3]| {
        // The open front is the strip of triangles that crosses the middle plane.
        let crosses = t.iter().any(|p| p.x < 0.0) && t.iter().any(|p| p.x > 0.0);
        let front = crosses && t.iter().all(|p| p.z > 0.0 && p.y < 1.40 * h);
        t.into_iter().all(keep_point) && !(shape.open_front && front)
    };

    let margin = distance + 2.5 * spec.cell;
    let (mut low, mut high) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
    for i in shape.parts {
        let c = &body.capsules[*i];
        low = low.min(c.a.min(c.b) - (c.radius + margin));
        high = high.max(c.a.max(c.b) + (c.radius + margin));
    }
    if let Some([_, bottom, _, radius]) = shape.flare {
        let reach = radius * h + margin;
        low = low.min(DVec3::new(-reach, bottom * h - reach, -reach));
        high = high.max(DVec3::new(reach, bottom * h, reach));
    }
    low -= spec.grid_shift * spec.cell;
    // One grid plane lies at x = 0: it separates the legs and centers the open front.
    low.x = (low.x / spec.cell).floor() * spec.cell;
    let mut closed = extract(&field, low, high, spec.cell);
    relax(&mut closed, &field, 12);
    let surface = cut(&closed, &keep);

    let boundary = edges(&surface.triangles).0;
    let mut hold = vec![Hold::Free; surface.positions.len()];
    let at_opening = |p: DVec3| match shape.opening {
        Opening::Neck => p.y > 1.38 * h && p.x.hypot(p.z) < neck_radius + 1.5 * spec.cell,
        Opening::Waist(top) => p.y > top * h - 1.5 * spec.cell,
    };
    for i in boundary.iter().flatten() {
        if at_opening(surface.positions[*i as usize]) {
            hold[*i as usize] = Hold::Pinned;
        }
    }
    soften_around_pins(&surface, &mut hold);
    let buttons = if shape.open_front {
        buttons(&surface, &boundary, &hold, h)
    } else {
        Vec::new()
    };
    LayerPart {
        surface,
        hold,
        buttons,
    }
}

/// Position along a sleeve or leg (1 at the middle joint, 2 at the end), or `None` on the trunk.
fn limb_position(shape: &LayerShape, body: &Body, p: DVec3) -> Option<f64> {
    let pairs = [part::UPPER_ARMS, part::THIGHS]
        .into_iter()
        .zip([part::FOREARMS, part::SHINS]);
    let is_limb = |i: usize| {
        [part::UPPER_ARMS, part::THIGHS, part::FOREARMS, part::SHINS]
            .iter()
            .any(|sides| sides.contains(&i))
    };
    let distance = |i: usize| body.capsules[i].distance(p);
    let nearest = shape
        .parts
        .iter()
        .copied()
        .min_by(|a, b| distance(*a).total_cmp(&distance(*b)))?;
    if !is_limb(nearest) {
        return None;
    }
    for (upper, lower) in pairs {
        for side in 0..2 {
            if nearest == upper[side] || nearest == lower[side] {
                let along = |i: usize| body.capsules[i].along(p);
                return Some(along(upper[side]) + along(lower[side]));
            }
        }
    }
    None
}

/// Approximate distance to a cone on the body axis; exact enough to lay cloth around it.
fn flare_distance([top, bottom, top_radius, bottom_radius]: [f64; 4], p: DVec3) -> f64 {
    let along = ((top - p.y) / (top - bottom)).clamp(0.0, 1.0);
    let axis = DVec3::new(0.0, top + (bottom - top) * along, 0.0);
    p.distance(axis) - (top_radius + (bottom_radius - top_radius) * along)
}

/// Marks the free neighbors of pinned vertices as softly held.
fn soften_around_pins(surface: &Surface, hold: &mut [Hold]) {
    let pinned: Vec<bool> = hold.iter().map(|h| *h == Hold::Pinned).collect();
    for t in &surface.triangles {
        if t.iter().any(|i| pinned[*i as usize]) {
            for i in t {
                if hold[*i as usize] == Hold::Free {
                    hold[*i as usize] = Hold::Soft;
                }
            }
        }
    }
}

/// Pairs of vertices left and right of the open front, one pair every 9 cm.
fn buttons(surface: &Surface, boundary: &[[u32; 2]], hold: &[Hold], h: f64) -> Vec<[u32; 2]> {
    let mut front: Vec<u32> = boundary.iter().flatten().copied().collect();
    front.sort_unstable();
    front.dedup();
    let p = |i: u32| surface.positions[i as usize];
    front.retain(|i| p(*i).z > 0.0 && p(*i).x.abs() < 0.08 * h && hold[*i as usize] != Hold::Pinned);
    let mut pairs: Vec<[u32; 2]> = Vec::new();
    for step in 0..5 {
        let height = (0.98 + 0.09 * f64::from(step)) * h;
        let nearest = |side: f64| {
            let mut best: Option<(f64, u32)> = None;
            for i in front.iter().copied().filter(|i| p(*i).x * side > 0.0) {
                let d = (p(i).y - height).abs();
                if d < 0.06 * h && best.is_none_or(|(b, _)| d < b) {
                    best = Some((d, i));
                }
            }
            best.map(|(_, i)| i)
        };
        if let (Some(left), Some(right)) = (nearest(1.0), nearest(-1.0))
            && !pairs.iter().any(|q| q[0] == left || q[1] == right)
        {
            pairs.push([left, right]);
        }
    }
    pairs
}

fn cape_surface(spec: &GarmentSpec, body: &Body) -> LayerPart {
    let h = body.height;
    let columns = (0.55 * h / spec.cell).round().max(4.0) as usize;
    let rows = (0.85 * h / spec.cell).round().max(4.0) as usize;
    let back = body.capsules[part::CHEST].radius + spec.ease + 0.015 * h;
    let mut surface = Surface::default();
    for r in 0..=rows {
        let v = r as f64 / rows as f64;
        for c in 0..=columns {
            let u = 2.0 * c as f64 / columns as f64 - 1.0;
            let half_width = (0.21 + 0.17 * v) * h;
            // The cloth leaves the shoulders and passes behind the shoulder blades.
            let fall = (v / 0.18).min(1.0);
            let depth = (0.080 * h + spec.ease) * (1.0 - fall) + (back + 0.10 * h * v) * fall;
            let bow = 0.02 * h * (1.0 - u * u) * v;
            surface
                .positions
                .push(DVec3::new(u * half_width, (1.44 - 0.85 * v) * h, -(depth + bow)));
        }
    }
    let at = |r: usize, c: usize| (r * (columns + 1) + c) as u32;
    for r in 0..rows {
        for c in 0..columns {
            let (a, b, d, e) = (at(r, c), at(r, c + 1), at(r + 1, c), at(r + 1, c + 1));
            // Alternating diagonals keep the sheet from preferring one shear direction.
            if (r + c).is_multiple_of(2) {
                surface.triangles.extend([[a, b, e], [a, e, d]]);
            } else {
                surface.triangles.extend([[a, b, d], [b, e, d]]);
            }
        }
    }
    let mut hold = vec![Hold::Free; surface.positions.len()];
    hold[..=columns].fill(Hold::Pinned);
    soften_around_pins(&surface, &mut hold);
    LayerPart {
        surface,
        hold,
        buttons: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::body::Pose;
    use super::*;

    #[test]
    fn every_kind_generates_clean_layers() {
        let mut rng = SeededRng::new(11);
        for kind in GarmentKind::ALL.into_iter().chain([GarmentKind::CrewUniform]) {
            let mut good = 0;
            for _ in 0..12 {
                let body = Body::sample(&mut rng);
                let Ok(garment) = Garment::generate(&GarmentSpec::sample(kind, &mut rng), &body) else {
                    continue;
                };
                good += 1;
                let n = garment.rest.len();
                assert!((150..3000).contains(&n), "{kind:?} has {n} vertices");
                let deepest = garment
                    .rest
                    .iter()
                    .flat_map(|p| body.capsules.iter().map(|c| c.distance(*p)))
                    .fold(f64::MAX, f64::min);
                assert!(deepest > 0.002, "{kind:?} starts {deepest} m from the body");
                let targets = garment.targets(&body, &body.place(&Pose::default()));
                for (a, b) in targets.iter().zip(&garment.rest) {
                    assert!(a.distance(*b) < 1e-9);
                }
                let layers = garment.mesh.vertices.iter().map(|v| v.layer).max();
                let two = kind.layers().len() == 2;
                assert_eq!(layers, Some(u8::from(two)));
                if kind == GarmentKind::JacketOverShirt {
                    assert!(garment.mesh.stitches.len() >= 3);
                }
            }
            assert!(good >= 9, "{kind:?}: {good} of 12 garments are usable");
        }
    }
}
