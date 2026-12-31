// SPDX-License-Identifier: MPL-2.0
//! The coast's ground, sea and grass as textured meshes. The editor's edit viewport draws terrain
//! with one flat color per layer and draws no water, so the editor still shows these meshes over
//! the terrain: the layer textures are blended with the terrain's own layer rules and baked.

use anyhow::Result;
use regia_core::glam::{Vec2, Vec3};
use regia_render::LabVertex;
use regia_terrain::noise::hash2;
use regia_terrain::{Rgba8Image, TerrainLayers, TerrainMap};

use crate::land::{self, PAD, PAD_FLAT_M, fbm, smooth};
use crate::rocks::{Dice, Mesh};

/// Edge of the baked maps of a ground patch, texels.
const TEXELS: u32 = 4096;
/// Edge of the tiling wave map, texels, and the ground it covers, metres.
const WAVE_TEXELS: u32 = 1024;
const WAVE_M: f32 = 48.0;
/// How far the ground patches lie above the heightfield, metres.
const LIFT_M: f32 = 0.02;
/// The turf layer and the factor that takes its texture from emerald to the olive of coastal turf.
const TURF: usize = 1;
const TURF_TONE: [f32; 3] = [1.18, 0.95, 1.75];
/// Most threads a bake uses.
const THREADS: usize = 16;

/// Three RGBA8 maps: sRGB albedo, tangent-space normal (green toward −V), occlusion/roughness/metal.
pub struct Maps {
    /// The images in the order above.
    pub images: [Rgba8Image; 3],
}

/// A square of ground with its own baked maps.
#[derive(Clone, Copy)]
pub struct Patch {
    /// Mesh and file name.
    pub name: &'static str,
    /// Center, world XZ.
    center: Vec2,
    /// Edge, metres.
    edge: f32,
    /// Vertex spacing, metres.
    cell: f32,
}

/// The ground patches, finest first; each leaves out what the one before it covers.
pub const PATCHES: [Patch; 3] = [
    Patch {
        name: "ground_near",
        center: Vec2::new(54.0, 96.0),
        edge: 30.0,
        cell: 0.375,
    },
    Patch {
        name: "ground_mid",
        center: Vec2::new(48.0, 78.0),
        edge: 132.0,
        cell: 0.75,
    },
    Patch {
        name: "ground_far",
        center: Vec2::new(-24.0, 72.0),
        edge: 576.0,
        cell: 0.75,
    },
];

impl Patch {
    fn low(self) -> Vec2 {
        self.center - Vec2::splat(self.edge * 0.5)
    }

    /// Distance of `p` inside the patch's nearest edge, negative outside.
    fn inside(self, p: Vec2) -> f32 {
        let d = (p - self.center).abs();
        self.edge * 0.5 - d.x.max(d.y)
    }
}

/// How far the terrain is lowered at `(x, z)` so its coarser detail levels stay under the patches,
/// metres. The level pad needs none: every detail level is exact there.
pub fn terrain_drop(x: f32, z: f32) -> f32 {
    let inside = PATCHES[2].inside(Vec2::new(x, z));
    let off_pad = (x - PAD[0]).hypot(z - PAD[1]);
    0.6 * smooth(0.0, 12.0, inside) * smooth(PAD_FLAT_M - 1.0, PAD_FLAT_M + 6.0, off_pad)
}

fn to_linear(v: u8) -> f32 {
    let v = f32::from(v) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let v = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (v * 255.0).round() as u8
}

fn to_unorm(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Linear albedo, height, normal XY, occlusion and roughness of one texel.
type Texel = [f32; 8];

/// One layer's textures at the resolution a bake needs.
struct Surface {
    edge: usize,
    texels: Vec<Texel>,
}

impl Surface {
    /// Layer `index` box-filtered down by `level` halvings.
    fn load(index: usize, level: u32) -> Result<Self> {
        let set = land::layer_set(index)?;
        let mut edge = set.albedo.width as usize;
        let mut texels: Vec<Texel> = (0..edge * edge)
            .map(|i| {
                let at = |image: &Rgba8Image, c: usize| image.data[i * 4 + c];
                let unit = |image: &Rgba8Image, c: usize| f32::from(at(image, c)) / 255.0;
                [
                    to_linear(at(&set.albedo, 0)),
                    to_linear(at(&set.albedo, 1)),
                    to_linear(at(&set.albedo, 2)),
                    unit(&set.height, 0),
                    unit(&set.normal, 0) * 2.0 - 1.0,
                    unit(&set.normal, 1) * 2.0 - 1.0,
                    unit(&set.orm, 0),
                    unit(&set.orm, 1),
                ]
            })
            .collect();
        for _ in 0..level {
            let half = edge / 2;
            texels = (0..half * half)
                .map(|i| {
                    let (x, y) = (i % half * 2, i / half * 2);
                    let corners =
                        [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(a, b)| texels[(y + b) * edge + x + a]);
                    std::array::from_fn(|c| corners.iter().map(|t| t[c]).sum::<f32>() * 0.25)
                })
                .collect();
            edge = half;
        }
        Ok(Self { edge, texels })
    }

    /// Bilinear sample with wrapping.
    fn sample(&self, u: f32, v: f32) -> Texel {
        let size = self.edge as f32;
        let (x, y) = (u * size - 0.5, v * size - 0.5);
        let (fx, fy) = (x - x.floor(), y - y.floor());
        let wrap = |i: i32| i.rem_euclid(self.edge as i32) as usize;
        let (x0, y0) = (x.floor() as i32, y.floor() as i32);
        let at = |i: i32, j: i32| &self.texels[wrap(y0 + j) * self.edge + wrap(x0 + i)];
        let (a, b, c, d) = (at(0, 0), at(1, 0), at(0, 1), at(1, 1));
        std::array::from_fn(|k| {
            let top = a[k] + (b[k] - a[k]) * fx;
            let bottom = c[k] + (d[k] - c[k]) * fx;
            top + (bottom - top) * fy
        })
    }

    /// The layer at world `p`, two turned copies mixed by noise so the tile never shows.
    fn at(&self, p: Vec2, tiling: f32, mix: f32) -> Texel {
        let first = self.sample(p.x * tiling, p.y * tiling);
        let (s, c) = 0.65_f32.sin_cos();
        let scale = tiling * 0.73;
        let turned = self.sample(
            (p.x * c - p.y * s) * scale + 0.37,
            (p.x * s + p.y * c) * scale + 0.11,
        );
        let mut second = turned;
        second[4] = turned[4] * c - turned[5] * s;
        second[5] = turned[4] * s + turned[5] * c;
        std::array::from_fn(|k| first[k] + (second[k] - first[k]) * mix)
    }
}

/// Factor on the albedo of layer `index` over its texture.
fn layer_tone(layers: &TerrainLayers, index: usize) -> [f32; 3] {
    let tone = if index == TURF { TURF_TONE } else { [1.0; 3] };
    std::array::from_fn(|c| layers.layers[index].albedo[c] * tone[c])
}

/// Linear mean color of each layer's texture times its tint: what the flat terrain draw needs to
/// match the textured patches.
///
/// # Errors
///
/// A missing starter-content texture.
pub fn mean_colors(layers: &TerrainLayers) -> Result<Vec<[f32; 3]>> {
    let mut colors = Vec::new();
    for index in 0..layers.layers.len() {
        let mean = Surface::load(index, land::LAYER_TEXELS.ilog2())?.texels[0];
        let tone = layer_tone(layers, index);
        colors.push(std::array::from_fn(|c| mean[c] * tone[c]));
    }
    Ok(colors)
}

/// Layer weights and height over a patch on a coarse grid.
struct Cover {
    low: Vec2,
    cell: f32,
    side: usize,
    /// Four layer weights and the height.
    rows: Vec<[f32; 5]>,
}

impl Cover {
    fn new(map: &TerrainMap, layers: &TerrainLayers, patch: Patch) -> Self {
        let side = 1025;
        let cell = patch.edge / (side - 1) as f32;
        let low = patch.low();
        let rows = (0..side * side)
            .map(|i| {
                let p = low + Vec2::new((i % side) as f32, (i / side) as f32) * cell;
                let height = map.sample_bilinear(p.x, p.y);
                let slope = map.normal_at(p.x, p.y)[1].clamp(-1.0, 1.0).acos();
                let weights = layers.blend_painted(slope, height, &[]);
                [weights[0], weights[1], weights[2], weights[3], height]
            })
            .collect();
        Self {
            low,
            cell,
            side,
            rows,
        }
    }

    fn at(&self, p: Vec2) -> [f32; 5] {
        let g = ((p - self.low) / self.cell).clamp(Vec2::ZERO, Vec2::splat((self.side - 1) as f32 - 1e-3));
        let (x, y) = (g.x as usize, g.y as usize);
        let f = g - g.floor();
        let at = |i: usize, j: usize| &self.rows[(y + j) * self.side + x + i];
        let (a, b, c, d) = (at(0, 0), at(1, 0), at(0, 1), at(1, 1));
        std::array::from_fn(|k| {
            let top = a[k] + (b[k] - a[k]) * f.x;
            let bottom = c[k] + (d[k] - c[k]) * f.x;
            top + (bottom - top) * f.y
        })
    }
}

/// Runs `texel` for every texel of a square image, rows shared out over threads.
fn bake(edge: u32, texel: impl Fn(u32, u32) -> [[u8; 4]; 3] + Sync) -> Maps {
    let count = (edge * edge * 4) as usize;
    let mut data = [vec![0_u8; count], vec![0_u8; count], vec![0_u8; count]];
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(THREADS);
    let rows = edge.div_ceil(threads as u32);
    let chunk = (rows * edge * 4) as usize;
    let [albedo, normal, orm] = &mut data;
    std::thread::scope(|scope| {
        let parts = albedo
            .chunks_mut(chunk)
            .zip(normal.chunks_mut(chunk))
            .zip(orm.chunks_mut(chunk));
        for (part, ((albedo, normal), orm)) in parts.enumerate() {
            let texel = &texel;
            scope.spawn(move || {
                let first = part as u32 * rows;
                for i in 0..albedo.len() / 4 {
                    let (x, y) = (i as u32 % edge, first + i as u32 / edge);
                    let [a, n, o] = texel(x, y);
                    albedo[i * 4..i * 4 + 4].copy_from_slice(&a);
                    normal[i * 4..i * 4 + 4].copy_from_slice(&n);
                    orm[i * 4..i * 4 + 4].copy_from_slice(&o);
                }
            });
        }
    });
    Maps {
        images: data.map(|data| Rgba8Image {
            width: edge,
            height: edge,
            data,
        }),
    }
}

fn encode_normal(x: f32, y: f32) -> [u8; 4] {
    let n = Vec3::new(x, y, 1.0).normalize();
    [
        to_unorm(n.x * 0.5 + 0.5),
        to_unorm(n.y * 0.5 + 0.5),
        to_unorm(n.z * 0.5 + 0.5),
        255,
    ]
}

/// Bakes the maps of `patch`.
///
/// # Errors
///
/// A missing starter-content texture.
pub fn patch_maps(map: &TerrainMap, layers: &TerrainLayers, patch: Patch) -> Result<Maps> {
    let texel_m = patch.edge / TEXELS as f32;
    let surfaces = layers
        .layers
        .iter()
        .enumerate()
        .map(|(index, layer)| {
            let covered = texel_m * layer.tiling * land::LAYER_TEXELS as f32;
            Surface::load(index, covered.max(1.0).log2().round() as u32)
        })
        .collect::<Result<Vec<_>>>()?;
    let cover = Cover::new(map, layers, patch);
    let low = patch.low();
    Ok(bake(TEXELS, |tx, ty| {
        let p = low + Vec2::new(tx as f32 + 0.5, ty as f32 + 0.5) * texel_m;
        let [w0, w1, w2, w3, height] = cover.at(p);
        let mix = smooth(-0.22, 0.22, fbm(p.x, p.y, 2.7, 3, 301));
        let mut samples = [[0.0_f32; 8]; 4];
        let mut scores = [f32::MIN; 4];
        for (i, weight) in [w0, w1, w2, w3].into_iter().enumerate() {
            if weight > 0.004 {
                samples[i] = surfaces[i].at(p, layers.layers[i].tiling, mix);
                scores[i] = weight + samples[i][3] * 0.45;
            }
        }
        // The layer standing highest shows; layers within this depth of it blend.
        let floor = scores.into_iter().fold(f32::MIN, f32::max) - 0.18;
        let (mut sum, mut total) = ([0.0_f32; 8], 0.0);
        for (i, sample) in samples.iter().enumerate() {
            let share = (scores[i] - floor).max(0.0);
            if share > 0.0 {
                let tint = layer_tone(layers, i);
                for (c, value) in sum.iter_mut().enumerate() {
                    *value += share * sample[c] * tint.get(c).copied().unwrap_or(1.0);
                }
                total += share;
            }
        }
        let mut s = sum.map(|v| v / total.max(1e-6));
        let macro_tone = 1.0 + 0.16 * fbm(p.x, p.y, 21.0, 4, 302);
        // Dry patches lean the turf toward straw.
        let dry = w1 * smooth(-0.1, 0.5, fbm(p.x, p.y, 9.0, 4, 303)) * 0.4;
        for (c, straw) in [1.20, 1.05, 0.95].into_iter().enumerate() {
            s[c] *= macro_tone * (1.0 + (straw - 1.0) * dry);
        }
        // Wet sand under the swash is darker and smoother, and foam lies along the water's edge.
        let swash = height + 0.10 * fbm(p.x, p.y, 11.0, 3, 304);
        let wet = 1.0 - smooth(0.35, 0.95, swash);
        for value in &mut s[..3] {
            *value *= 1.0 - 0.52 * wet;
        }
        s[7] += (0.22 - s[7]) * wet * 0.85;
        let lace = 1.0 - fbm(p.x, p.y, 1.3, 4, 305).abs() * 3.2;
        let band = smooth(-0.30, 0.02, swash) * (1.0 - smooth(0.10, 0.34, swash));
        let foam = band * smooth(0.05, 0.55, lace + band * 0.5);
        for value in &mut s[..3] {
            *value += (0.78 - *value) * foam;
        }
        s[7] += (0.6 - s[7]) * foam;
        [
            [to_srgb(s[0]), to_srgb(s[1]), to_srgb(s[2]), 255],
            encode_normal(s[4] * (1.0 - foam), s[5] * (1.0 - foam)),
            [to_unorm(s[6]), to_unorm(s[7]), 0, 255],
        ]
    }))
}

/// A grid of quads over `low..low + edge`, leaving out cells for which `skip` holds.
fn grid(
    low: Vec2,
    edge: f32,
    cell: f32,
    skip: impl Fn(Vec2) -> bool,
    vertex: impl Fn(Vec2) -> LabVertex,
) -> Mesh {
    let side = (edge / cell).round() as u32;
    let mut mesh = Mesh::default();
    for i in 0..(side + 1) * (side + 1) {
        let p = low + Vec2::new((i % (side + 1)) as f32, (i / (side + 1)) as f32) * cell;
        mesh.vertices.push(vertex(p));
    }
    for i in 0..side * side {
        let (x, y) = (i % side, i / side);
        if skip(low + Vec2::new(x as f32 + 0.5, y as f32 + 0.5) * cell) {
            continue;
        }
        let a = y * (side + 1) + x;
        let (b, c, d) = (a + 1, a + side + 1, a + side + 2);
        mesh.indices.extend([a, c, b, b, c, d]);
    }
    mesh
}

/// Flat-mapped vertex: U along +X, V along +Z, green of the normal map toward −Z.
fn ground_vertex(position: Vec3, normal: Vec3, uv: Vec2) -> LabVertex {
    let mut v = LabVertex::from_pos_normal_uv(position.to_array(), normal.to_array(), uv.to_array());
    let along = (Vec3::X - normal * normal.x).normalize_or(Vec3::X);
    v.tangent = [along.x, along.y, along.z, 1.0];
    v
}

/// The surface of `PATCHES[index]` without the ground the finer patches cover.
pub fn patch_mesh(map: &TerrainMap, index: usize) -> Mesh {
    let patch = PATCHES[index];
    let low = patch.low();
    let covered = |p: Vec2| PATCHES[..index].iter().any(|finer| finer.inside(p) > patch.cell);
    // Coarser patches lie a little lower, so the finer one wins where two overlap.
    let lift = LIFT_M - 0.012 * index as f32;
    grid(low, patch.edge, patch.cell, covered, |p| {
        let normal = Vec3::from_array(map.normal_at(p.x, p.y));
        ground_vertex(
            Vec3::new(p.x, map.sample_bilinear(p.x, p.y) + lift, p.y),
            normal,
            (p - low) / patch.edge,
        )
    })
}

/// The tiling wave maps: crossed wave trains running toward the shore, their lengths whole
/// fractions of the tile.
pub fn wave_maps() -> Maps {
    let mut dice = Dice::new(91);
    let waves: Vec<(Vec2, f32, f32)> = (0..72)
        .map(|_| {
            let length = 0.35 * (26.0_f32 / 0.35).powf(dice.roll());
            let heading =
                std::f32::consts::FRAC_PI_2 + dice.range(-1.0, 1.0) * (0.35 + 0.5 / length.max(0.5));
            let turns = (Vec2::from_angle(heading) * WAVE_M / length).round();
            let turns = if turns == Vec2::ZERO { Vec2::Y } else { turns };
            // Short waves are steeper, as wind chop on a swell is.
            let slope = 0.020 + 0.012 * smooth(4.0, 0.6, length);
            (turns, slope, dice.range(0.0, std::f32::consts::TAU))
        })
        .collect();
    bake(WAVE_TEXELS, |tx, ty| {
        let uv = Vec2::new(tx as f32 + 0.5, ty as f32 + 0.5) / WAVE_TEXELS as f32;
        let mut gradient = Vec2::ZERO;
        for (turns, slope, phase) in &waves {
            let angle = uv.dot(*turns) * std::f32::consts::TAU + phase;
            gradient += turns.normalize() * angle.cos() * *slope;
        }
        [
            [255; 4],
            encode_normal(-gradient.x, gradient.y),
            [255, to_unorm(0.16 + gradient.length() * 0.5), 0, 255],
        ]
    })
}

/// The sea: a fine sheet over the bay with its color following the depth, and a wide one beyond.
pub fn sea_mesh(map: &TerrainMap) -> Mesh {
    let half = land::WORLD_M * 0.5;
    let color = |p: Vec2| {
        let bed = if p.abs().max_element() < half - 1.0 {
            map.sample_bilinear(p.x, p.y)
        } else {
            -24.0
        };
        let deep = 1.0 - (bed.min(0.0) * 0.38).exp();
        let drift = 1.0 + 0.18 * fbm(p.x, p.y, 90.0, 3, 401);
        let shallow = Vec3::new(0.105, 0.215, 0.195);
        let open = Vec3::new(0.010, 0.040, 0.054);
        let mut color = shallow.lerp(open, deep) * drift;
        // Two lines of small breakers over the bar.
        let line = |at: f32, width: f32| {
            let off = (bed + at + 0.10 * fbm(p.x, p.y, 24.0, 3, 402)) / width;
            (-off * off).exp() * smooth(-0.15, 0.35, fbm(p.x, p.y, 16.0, 3, 403))
        };
        let foam = (line(0.42, 0.05) + 0.7 * line(0.95, 0.05)).min(1.0);
        color = color.lerp(Vec3::splat(0.62), foam);
        [color.x, color.y, color.z, 1.0]
    };
    let vertex = |p: Vec2| {
        let mut v = ground_vertex(Vec3::new(p.x, 0.0, p.y), Vec3::Y, p / WAVE_M);
        v.color = color(p);
        v
    };
    let near = Patch {
        name: "",
        center: Vec2::new(-24.0, -150.0),
        edge: 480.0,
        cell: 0.75,
    };
    let mut mesh = grid(
        near.low(),
        near.edge,
        near.cell,
        |p| map.sample_bilinear(p.x, p.y) > 0.6,
        vertex,
    );
    let outer = grid(
        Vec2::new(-6024.0, -11_910.0),
        12_000.0,
        120.0,
        |p| near.inside(p) > 0.0,
        vertex,
    );
    let base = mesh.vertices.len() as u32;
    mesh.vertices.extend(outer.vertices);
    mesh.indices.extend(outer.indices.iter().map(|i| i + base));
    mesh
}

/// One curved blade; both windings share the vertices, so it is seen from either side with the
/// same upward normal.
fn blade(mesh: &mut Mesh, foot: Vec3, heading: f32, [height, width]: [f32; 2], lean: f32, tip: Vec3) {
    let (s, c) = heading.sin_cos();
    let (out, side) = (Vec3::new(c, 0.0, s), Vec3::new(-s, 0.0, c));
    let normal = (Vec3::Y + out * 0.35).normalize();
    let first = mesh.vertices.len() as u32;
    let root = tip * Vec3::new(0.30, 0.36, 0.30);
    const RINGS: u32 = 3;
    for ring in 0..=RINGS {
        let t = ring as f32 / RINGS as f32;
        let middle = foot + Vec3::Y * height * (t - 0.28 * lean * t * t) + out * height * lean * t * t;
        let half = side * width * 0.5 * (1.0 - t).powf(0.7);
        let color = root.lerp(tip, t.powf(0.8));
        let ends: &[Vec3] = if ring == RINGS {
            &[Vec3::ZERO]
        } else {
            &[-half, half]
        };
        for offset in ends {
            let mut v =
                LabVertex::from_pos_normal_uv((middle + *offset).to_array(), normal.to_array(), [0.5, t]);
            v.tangent = [side.x, side.y, side.z, 1.0];
            v.color = [color.x, color.y, color.z, 1.0];
            mesh.vertices.push(v);
        }
    }
    for ring in 0..RINGS {
        let a = first + ring * 2;
        let corners: &[[u32; 3]] = if ring + 1 == RINGS {
            &[[0, 1, 2]]
        } else {
            &[[0, 1, 2], [1, 3, 2]]
        };
        for [i, j, k] in corners {
            mesh.indices.extend([a + i, a + j, a + k, a + i, a + k, a + j]);
        }
    }
}

/// Grass around the pad: short turf near it and taller tussocks further out, where the turf layer
/// lies.
pub fn grass_mesh(map: &TerrainMap, layers: &TerrainLayers) -> Mesh {
    let mut mesh = Mesh::default();
    let mut dice = Dice::new(733);
    let pad = Vec2::from_array(PAD);
    // Spacing of the tufts, the ring they fill, blades per tuft, blade height and width,
    // the tuft's radius and the color of the tips.
    for (cell, ring, blades, height, width, spread, tip) in [
        (
            0.19,
            [0.0, 24.0],
            8,
            [0.08, 0.22],
            0.013,
            0.13,
            Vec3::new(0.155, 0.170, 0.060),
        ),
        (
            0.50,
            [7.0, 62.0],
            24,
            [0.28, 0.66],
            0.014,
            0.15,
            Vec3::new(0.270, 0.245, 0.115),
        ),
    ] {
        let side = (ring[1] * 2.0 / cell) as i32;
        for i in 0..side * side {
            let (col, row) = (i % side, i / side);
            let jitter = Vec2::new(hash2(col, row, 71), hash2(col, row, 72));
            let p = pad - Vec2::splat(ring[1]) + (Vec2::new(col as f32, row as f32) + jitter) * cell;
            let away = p.distance(pad);
            // Tussocks gather in drifts; the turf thins out where the ground shows through.
            let cover = if ring[0] > 0.0 {
                smooth(0.02, 0.42, fbm(p.x, p.y, 13.0, 3, 501)) * smooth(ring[0], ring[0] + 5.0, away)
            } else {
                0.35 + 0.65 * smooth(-0.35, 0.25, fbm(p.x, p.y, 3.4, 3, 502))
            };
            let cover = cover * (1.0 - smooth(ring[1] * 0.72, ring[1], away));
            if hash2(col, row, 73) > cover {
                continue;
            }
            let ground = map.sample_bilinear(p.x, p.y);
            let slope = map.normal_at(p.x, p.y)[1].clamp(-1.0, 1.0).acos();
            if ground < 3.4 || layers.blend_painted(slope, ground, &[])[1] < 0.5 {
                continue;
            }
            let size = dice.range(0.65, 1.0);
            let tone = dice.range(0.75, 1.2);
            for _ in 0..blades {
                let heading = dice.range(0.0, std::f32::consts::TAU);
                let away = spread * size * dice.roll();
                let foot = Vec3::new(p.x + heading.cos() * away, ground, p.y + heading.sin() * away);
                blade(
                    &mut mesh,
                    foot,
                    heading + dice.range(-0.7, 0.7),
                    [dice.range(height[0], height[1]) * size, width],
                    dice.range(0.2, 0.85),
                    tip * tone * dice.range(0.8, 1.2),
                );
            }
        }
    }
    mesh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terrain_keeps_its_height_on_the_pad_and_outside_the_patches() {
        assert_eq!(terrain_drop(PAD[0], PAD[1]), 0.0);
        assert_eq!(terrain_drop(700.0, 0.0), 0.0);
        assert!(terrain_drop(PAD[0] - 60.0, PAD[1]) > 0.5);
    }

    #[test]
    fn grid_quads_face_up_and_skipped_cells_leave_a_hole() {
        let flat = |p: Vec2| ground_vertex(Vec3::new(p.x, 0.0, p.y), Vec3::Y, p);
        let mesh = grid(Vec2::ZERO, 3.0, 1.0, |p| p == Vec2::splat(1.5), flat);
        assert_eq!(mesh.indices.len(), 8 * 6);
        for face in mesh.indices.chunks_exact(3) {
            let [a, b, c] =
                [face[0], face[1], face[2]].map(|i| Vec3::from_array(mesh.vertices[i as usize].position));
            assert!((b - a).cross(c - a).y > 0.0);
        }
    }
}
