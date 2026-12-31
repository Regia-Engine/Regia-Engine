// SPDX-License-Identifier: MPL-2.0
//! Seeded random bodies for the invariance suite: convex solids that can be cut, hollowed, moved and
//! mirrored, and bodies grown from 1 to 40 of them.

use regia_core::math::{Quat, Vec3};
use regia_physics::aero::shell::ShellSource;

use super::support::Random;

/// A closed convex solid. Every face lists its corners counter-clockwise seen from outside.
#[derive(Debug, Clone)]
pub struct Solid {
    pub points: Vec<Vec3>,
    pub faces: Vec<Vec<usize>>,
}

impl Solid {
    /// A box about the origin.
    pub fn cuboid(half: Vec3) -> Self {
        let corner = |x: f32, y: f32, z: f32| Vec3::new(x, y, z) * half;
        Self {
            points: vec![
                corner(-1.0, -1.0, -1.0),
                corner(1.0, -1.0, -1.0),
                corner(1.0, 1.0, -1.0),
                corner(-1.0, 1.0, -1.0),
                corner(-1.0, -1.0, 1.0),
                corner(1.0, -1.0, 1.0),
                corner(1.0, 1.0, 1.0),
                corner(-1.0, 1.0, 1.0),
            ],
            faces: vec![
                vec![0, 3, 2, 1],
                vec![4, 5, 6, 7],
                vec![0, 1, 5, 4],
                vec![3, 7, 6, 2],
                vec![0, 4, 7, 3],
                vec![1, 2, 6, 5],
            ],
        }
    }

    /// A ramp: a box about the origin without the half above the slope from its low front (−z) edge to its
    /// high back (+z) edge.
    pub fn wedge(half: Vec3) -> Self {
        let corner = |x: f32, y: f32, z: f32| Vec3::new(x, y, z) * half;
        Self {
            points: vec![
                corner(-1.0, -1.0, -1.0),
                corner(1.0, -1.0, -1.0),
                corner(-1.0, -1.0, 1.0),
                corner(1.0, -1.0, 1.0),
                corner(-1.0, 1.0, 1.0),
                corner(1.0, 1.0, 1.0),
            ],
            faces: vec![
                vec![0, 1, 3, 2],
                vec![2, 3, 5, 4],
                vec![0, 4, 5, 1],
                vec![0, 2, 4],
                vec![1, 5, 3],
            ],
        }
    }

    /// The same solid with every point moved. `mirrors` says that the move turns left into right.
    pub fn moved(&self, place: impl Fn(Vec3) -> Vec3, mirrors: bool) -> Self {
        let mut moved = Self {
            points: self.points.iter().map(|p| place(*p)).collect(),
            faces: self.faces.clone(),
        };
        if mirrors {
            moved.faces.iter_mut().for_each(|face| face.reverse());
        }
        moved
    }

    pub fn middle(&self) -> Vec3 {
        self.points.iter().sum::<Vec3>() / self.points.len() as f32
    }

    /// Cuts along the plane `normal · p = offset`: the piece below it and the piece above it. The pieces
    /// share the corners of the cut to the bit. `None` when the plane misses or grazes a corner.
    pub fn cut(&self, normal: Vec3, offset: f32) -> Option<[Self; 2]> {
        let size = self
            .points
            .iter()
            .map(|p| (*p - self.points[0]).length())
            .fold(0.0, f32::max);
        let heights: Vec<f32> = self.points.iter().map(|p| normal.dot(*p) - offset).collect();
        if heights.iter().any(|h| h.abs() < size * 1e-3)
            || heights.iter().all(|h| *h > 0.0)
            || heights.iter().all(|h| *h < 0.0)
        {
            return None;
        }
        // One point per crossed edge, whichever face asks for it.
        let mut edges: Vec<((usize, usize), Vec3)> = Vec::new();
        let mut crossing = |a: usize, b: usize| {
            let edge = (a.min(b), a.max(b));
            if let Some(found) = edges.iter().position(|(known, _)| *known == edge) {
                return found;
            }
            let (from, to) = (heights[edge.0], heights[edge.1]);
            let point = self.points[edge.0].lerp(self.points[edge.1], from / (from - to));
            edges.push((edge, point));
            edges.len() - 1
        };
        let mut pieces = [Vec::new(), Vec::new()];
        for face in &self.faces {
            // Corners of the solid keep their number; corners of the cut follow after them.
            let mut parts = [Vec::new(), Vec::new()];
            for (i, &a) in face.iter().enumerate() {
                let b = face[(i + 1) % face.len()];
                parts[usize::from(heights[a] > 0.0)].push(a);
                if (heights[a] > 0.0) != (heights[b] > 0.0) {
                    let point = self.points.len() + crossing(a, b);
                    parts.iter_mut().for_each(|part| part.push(point));
                }
            }
            for (piece, part) in pieces.iter_mut().zip(parts) {
                if part.len() >= 3 {
                    piece.push(part);
                }
            }
        }
        let rim: Vec<Vec3> = edges.iter().map(|(_, point)| *point).collect();
        let middle = rim.iter().sum::<Vec3>() / rim.len() as f32;
        let (u, v) = normal.any_orthonormal_pair();
        let turn = |i: &usize| (rim[*i] - middle).dot(v).atan2((rim[*i] - middle).dot(u));
        let mut lid: Vec<usize> = (0..rim.len()).collect();
        lid.sort_by(|a, b| turn(a).total_cmp(&turn(b)));
        let mut lid: Vec<usize> = lid.into_iter().map(|i| i + self.points.len()).collect();
        // Seen from above the plane the lid runs counter-clockwise when u × v is the normal.
        if u.cross(v).dot(normal) < 0.0 {
            lid.reverse();
        }
        pieces[0].push(lid.clone());
        lid.reverse();
        pieces[1].push(lid);
        let points: Vec<Vec3> = self.points.iter().copied().chain(rim).collect();
        Some(pieces.map(|faces| {
            let mut used: Vec<usize> = faces.iter().flatten().copied().collect();
            used.sort_unstable();
            used.dedup();
            let number = |i: &usize| used.binary_search(i).expect("a used corner");
            Self {
                points: used.iter().map(|&i| points[i]).collect(),
                faces: faces.iter().map(|f| f.iter().map(number).collect()).collect(),
            }
        }))
    }

    /// Triangles with outward winding.
    pub fn triangles(&self) -> Vec<u32> {
        self.faces
            .iter()
            .flat_map(|face| (1..face.len() - 1).flat_map(|i| [face[0], face[i], face[i + 1]]))
            .map(|i| i as u32)
            .collect()
    }

    pub fn add_to(&self, source: &mut ShellSource) {
        source
            .add_triangles(&self.points, &self.triangles())
            .expect("a closed solid");
    }

    /// Adds the solid with a sealed cavity: the solid itself shrunk to `share` about its middle.
    pub fn add_hollow_to(&self, share: f32, source: &mut ShellSource) {
        let middle = self.middle();
        let mut points = self.points.clone();
        points.extend(self.points.iter().map(|p| middle + (*p - middle) * share));
        let mut triangles = self.triangles();
        for corner in self.triangles().as_chunks::<3>().0 {
            let inner = [corner[0], corner[2], corner[1]];
            triangles.extend(inner.map(|i| i + self.points.len() as u32));
        }
        source
            .add_triangles(&points, &triangles)
            .expect("a closed solid with a cavity");
    }
}

/// One part of a body. `salt` seeds what a check does to the part, so that removing other parts leaves it
/// the same.
#[derive(Debug, Clone)]
pub struct Part {
    pub kind: &'static str,
    pub solid: Solid,
    pub salt: u64,
}

#[derive(Debug, Clone)]
pub struct Body {
    pub parts: Vec<Part>,
}

/// Uniform in `low..high`.
pub fn between(random: &mut Random, low: f32, high: f32) -> f32 {
    low + (high - low) * 0.5 * (random.signed() + 1.0)
}

/// Uniform in `0..count`.
pub fn pick(random: &mut Random, count: usize) -> usize {
    (random.next() % count as u64) as usize
}

fn random_solid(random: &mut Random) -> (&'static str, Solid) {
    let half = Vec3::new(
        between(random, 0.15, 1.2),
        between(random, 0.15, 1.2),
        between(random, 0.15, 1.2),
    );
    match pick(random, 4) {
        0 => ("box", Solid::cuboid(half)),
        1 => ("wedge", Solid::wedge(half)),
        2 => {
            // A wing or a fin: long, thin, with its short side across any axis.
            let mut half = Vec3::new(between(random, 1.0, 3.0), 0.0, between(random, 0.3, 0.7));
            half.y = between(random, 0.01, 0.04);
            let turned = match pick(random, 3) {
                0 => half,
                1 => Vec3::new(half.y, half.x, half.z),
                _ => Vec3::new(half.z, half.x, half.y),
            };
            ("plate", Solid::cuboid(turned))
        }
        _ => {
            let mut solid = Solid::cuboid(half);
            for _ in 0..3 {
                let normal = random.vector().normalize_or(Vec3::X);
                let reach = solid.points.iter().map(|p| normal.dot(*p)).fold(0.0, f32::max);
                if let Some([kept, _]) = solid.cut(normal, reach * between(random, 0.4, 0.8)) {
                    solid = kept;
                }
            }
            ("convex", solid)
        }
    }
}

impl Body {
    /// A connected body of `count` parts. Each part starts inside an earlier one.
    pub fn random(random: &mut Random, count: usize) -> Self {
        let mut parts: Vec<Part> = Vec::with_capacity(count);
        for _ in 0..count {
            let (kind, solid) = random_solid(random);
            let rotation = if pick(random, 3) > 0 {
                Quat::IDENTITY
            } else {
                random.rotation()
            };
            let at = if parts.is_empty() {
                Vec3::ZERO
            } else {
                let host = &parts[pick(random, parts.len())].solid;
                let corner = host.points[pick(random, host.points.len())];
                host.middle().lerp(corner, between(random, 0.2, 0.9))
            };
            parts.push(Part {
                kind,
                solid: solid.moved(|p| at + rotation * p, false),
                salt: random.next(),
            });
        }
        Self { parts }
    }

    pub fn moved(&self, place: impl Fn(Vec3) -> Vec3, mirrors: bool) -> Self {
        let parts = self.parts.iter().map(|part| Part {
            solid: part.solid.moved(&place, mirrors),
            ..part.clone()
        });
        Self {
            parts: parts.collect(),
        }
    }

    pub fn source(&self) -> ShellSource {
        let mut source = ShellSource::new();
        self.parts.iter().for_each(|part| part.solid.add_to(&mut source));
        source
    }

    /// The smallest and the largest corner of the body's box.
    pub fn bounds(&self) -> (Vec3, Vec3) {
        self.parts
            .iter()
            .flat_map(|part| &part.solid.points)
            .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(low, high), p| {
                (low.min(*p), high.max(*p))
            })
    }

    /// One line per part, for a failure report.
    pub fn describe(&self) -> String {
        self.parts
            .iter()
            .map(|part| format!("  {}: {:?}\n", part.kind, part.solid.points))
            .collect()
    }
}

/// Cuts a solid into up to `cuts + 1` touching pieces, each time the largest piece so far. Half of the cuts
/// are square to an axis of the body.
pub fn split(solid: &Solid, random: &mut Random, cuts: usize) -> Vec<Solid> {
    let size = |solid: &Solid| {
        let (low, high) = solid
            .points
            .iter()
            .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(low, high), p| {
                (low.min(*p), high.max(*p))
            });
        (high - low).length()
    };
    let mut pieces = vec![solid.clone()];
    for _ in 0..cuts {
        let largest = (0..pieces.len())
            .max_by(|&a, &b| size(&pieces[a]).total_cmp(&size(&pieces[b])))
            .expect("a piece");
        let normal = if pick(random, 2) == 0 {
            Vec3::AXES[pick(random, 3)]
        } else {
            random.vector().normalize_or(Vec3::Y)
        };
        let heights = pieces[largest].points.iter().map(|p| normal.dot(*p));
        let (low, high) = heights.fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), h| {
            (low.min(h), high.max(h))
        });
        if let Some(halves) = pieces[largest].cut(normal, between(random, low, high)) {
            pieces.swap_remove(largest);
            pieces.extend(halves);
        }
    }
    pieces
}
