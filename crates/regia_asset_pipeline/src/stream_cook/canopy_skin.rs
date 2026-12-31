// SPDX-License-Identifier: MPL-2.0
//! Cook-time canopy skin for an HLOD scatter voxel proxy (ADR-16415, Addendum A).
//!
//! The field is the cooked voxel coverage, smoothed by one 3×3×3 box (missing neighbors count as
//! empty, so the kernel stays normalized), faded to zero across one voxel at a clearing, then
//! smooth-unioned with one ellipsoid for the crown and one for the trunk of each placed instance.
//! Trunk radii are the AABB half-extents. The iso-surface at coverage 0.5 is extracted
//! with naive surface nets. Vertex colors and normals are the nearest voxel sample's, not the
//! field gradient.

use regia_asset::{AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file};
use regia_render::visbuffer::{VoxelBrick, VoxelFarProxy, VoxelSample};

use super::scatter::CrownEllipsoid;

/// A skin whose triangle count is at most this many times the node's exposed box faces.
pub(crate) const SKIN_TRIANGLE_FACTOR: u32 = 2;

/// One extracted skin, in the voxel proxy's object space (the same space `surface_drawn` uses).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SkinMesh {
    /// Vertex positions, meters.
    pub positions: Vec<[f32; 3]>,
    /// Unit normals from the nearest occupied voxel.
    pub normals: Vec<[f32; 3]>,
    /// Linear RGBA from that voxel. Alpha is 1.
    pub colors: Vec<[f32; 4]>,
    /// Triangle list.
    pub indices: Vec<u32>,
    /// Exposed faces of the occupied voxels the triangle budget is measured against.
    pub exposed_faces: u32,
}

impl SkinMesh {
    /// Triangles in the skin.
    #[must_use]
    pub(crate) fn triangles(&self) -> u32 {
        (self.indices.len() / 3) as u32
    }

    /// The cook keeps this skin: it has triangles, and not more than [`SKIN_TRIANGLE_FACTOR`]
    /// times the exposed box faces.
    #[must_use]
    pub(crate) fn within_budget(&self) -> bool {
        let triangles = self.triangles();
        triangles > 0 && triangles <= self.exposed_faces.saturating_mul(SKIN_TRIANGLE_FACTOR)
    }
}

/// The skin of `proxy`'s finest level.
///
/// `crowns` and `grounds_xz` are in world meters. `offset` is the world position subtracted when
/// the proxy was voxelized, so a crown at world `p` sits at `p - offset` in the proxy.
pub(crate) fn extract(
    proxy: &VoxelFarProxy,
    crowns: &[CrownEllipsoid],
    grounds_xz: &[[f64; 2]],
    offset: [f64; 3],
) -> SkinMesh {
    let _span = tracing::info_span!(
        "hlod_canopy_skin",
        crowns = crowns.len(),
        grounds = grounds_xz.len()
    )
    .entered();
    let Some(level) = proxy.levels.first() else {
        return SkinMesh {
            positions: Vec::new(),
            normals: Vec::new(),
            colors: Vec::new(),
            indices: Vec::new(),
            exposed_faces: 0,
        };
    };
    let res = level.resolution as usize;
    let voxel = level.voxel_size;
    if res == 0 || !(voxel.is_finite() && voxel > 0.0) {
        return SkinMesh {
            positions: Vec::new(),
            normals: Vec::new(),
            colors: Vec::new(),
            indices: Vec::new(),
            exposed_faces: 0,
        };
    }
    let (coverage, attrs) = coverage_and_samples(proxy, res);
    let exposed_faces = exposed_face_count(&coverage, res);
    let smoothed = smooth3(&coverage, res);
    let weights = column_weights(res, voxel, proxy.origin, grounds_xz, offset);
    // Coverage at voxel centers. Corners sample it and convert once: distance is linear in coverage,
    // and an out-of-range tap is empty (coverage 0), so the boundary stays outside the grid.
    let field = weighted_coverage(&smoothed, &weights, res);
    let corners = corner_values(&field, res, voxel, proxy.origin, crowns, offset);
    surface_nets(&corners, res, voxel, proxy.origin, &attrs, exposed_faces)
}

/// The cooked mesh file of a skin, vertex colors included.
///
/// # Errors
///
/// The mesh does not validate or the cooked file does not encode.
pub(crate) fn cooked_mesh_file(id: AssetId, mesh: &SkinMesh) -> Result<Vec<u8>, String> {
    let count = mesh.positions.len();
    let cpu = regia_asset::CpuMesh {
        positions: mesh.positions.clone(),
        normals: mesh.normals.clone(),
        uvs: vec![[0.0; 2]; count],
        indices: mesh.indices.clone(),
        colors: mesh.colors.clone(),
        ..regia_asset::CpuMesh::default()
    };
    let cooked = crate::mesh_cook::cook_mesh(cpu);
    let packed = crate::mesh_cook::pack_cooked_mesh(&cooked, None).map_err(|e| e.to_string())?;
    let payload = packed.to_postcard().map_err(|e| e.to_string())?;
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::mesh().0,
        asset_id: id,
        importer_version: regia_asset::pack_importer_version(1, 0, 0),
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    encode_cooked_file(&header, &payload).map_err(|e| e.to_string())
}

fn idx3(x: usize, y: usize, z: usize, res: usize) -> usize {
    x + res * (y + res * z)
}

/// Normal and color copied from one occupied voxel. Empty voxels stay `None`.
#[derive(Clone, Copy)]
struct SampleAttr {
    normal: [f32; 3],
    color: [f32; 4],
}

/// Opacity of each finest-level voxel (0 where empty) and the sample that owns it.
fn coverage_and_samples(proxy: &VoxelFarProxy, res: usize) -> (Vec<f32>, Vec<Option<SampleAttr>>) {
    let n = res * res * res;
    let mut coverage = vec![0.0f32; n];
    let mut attrs = vec![None; n];
    let Some(level) = proxy.levels.first() else {
        return (coverage, attrs);
    };
    let start = level.brick_offset as usize;
    let end = start
        .saturating_add(level.brick_count as usize)
        .min(proxy.bricks.len());
    for brick in &proxy.bricks[start..end] {
        splat_brick(brick, &proxy.voxels, res, &mut coverage, &mut attrs);
    }
    (coverage, attrs)
}

fn splat_brick(
    brick: &VoxelBrick,
    voxels: &[VoxelSample],
    res: usize,
    coverage: &mut [f32],
    attrs: &mut [Option<SampleAttr>],
) {
    let b = brick.brick_xyz();
    let mask = brick.mask();
    let mut local = 0usize;
    for bit in 0..64 {
        if mask & (1u64 << bit) == 0 {
            continue;
        }
        let sample_index = brick.voxel_offset as usize + local;
        local += 1;
        let lx = bit % 4;
        let ly = (bit / 4) % 4;
        let lz = bit / 16;
        let x = b[0] as usize * 4 + lx;
        let y = b[1] as usize * 4 + ly;
        let z = b[2] as usize * 4 + lz;
        if x >= res || y >= res || z >= res {
            continue;
        }
        let Some(sample) = voxels.get(sample_index) else {
            continue;
        };
        let i = idx3(x, y, z, res);
        let rgb = sample.rgb();
        coverage[i] = sample.opacity();
        attrs[i] = Some(SampleAttr {
            normal: sample.unit_normal(),
            color: [rgb[0], rgb[1], rgb[2], 1.0],
        });
    }
}

fn exposed_face_count(coverage: &[f32], res: usize) -> u32 {
    let occupied = |x: i32, y: i32, z: i32| {
        if x < 0 || y < 0 || z < 0 {
            return false;
        }
        let (x, y, z) = (x as usize, y as usize, z as usize);
        x < res && y < res && z < res && coverage[idx3(x, y, z, res)] > 0.0
    };
    let mut faces = 0u32;
    for z in 0..res {
        for y in 0..res {
            for x in 0..res {
                if coverage[idx3(x, y, z, res)] <= 0.0 {
                    continue;
                }
                let (x, y, z) = (x as i32, y as i32, z as i32);
                for (dx, dy, dz) in [
                    (1, 0, 0),
                    (-1, 0, 0),
                    (0, 1, 0),
                    (0, -1, 0),
                    (0, 0, 1),
                    (0, 0, -1),
                ] {
                    if !occupied(x + dx, y + dy, z + dz) {
                        faces += 1;
                    }
                }
            }
        }
    }
    faces
}

/// One 3×3×3 box smooth. Out-of-range taps are 0 and the sum is still divided by 27.
fn smooth3(coverage: &[f32], res: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; coverage.len()];
    for z in 0..res {
        for y in 0..res {
            for x in 0..res {
                let mut sum = 0.0f32;
                for dz in -1..=1 {
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            let nx = x as i32 + dx;
                            let ny = y as i32 + dy;
                            let nz = z as i32 + dz;
                            if nx >= 0 && ny >= 0 && nz >= 0 {
                                let (nx, ny, nz) = (nx as usize, ny as usize, nz as usize);
                                if nx < res && ny < res && nz < res {
                                    sum += coverage[idx3(nx, ny, nz, res)];
                                }
                            }
                        }
                    }
                }
                out[idx3(x, y, z, res)] = sum / 27.0;
            }
        }
    }
    out
}

/// Column weight: 1 on a column that holds an instance, fading to 0 over one voxel.
fn column_weights(
    res: usize,
    voxel: f32,
    origin: [f32; 3],
    grounds_xz: &[[f64; 2]],
    offset: [f64; 3],
) -> Vec<f32> {
    let mut occupied = vec![false; res * res];
    let mut any = false;
    for ground in grounds_xz {
        let x = ((ground[0] - offset[0] - f64::from(origin[0])) / f64::from(voxel)).floor();
        let z = ((ground[1] - offset[2] - f64::from(origin[2])) / f64::from(voxel)).floor();
        if x >= 0.0 && z >= 0.0 {
            let (x, z) = (x as usize, z as usize);
            if x < res && z < res {
                occupied[x + res * z] = true;
                any = true;
            }
        }
    }
    // No recorded ground: do not erase a field the voxels already filled.
    if !any {
        return vec![1.0; res * res];
    }
    let mut columns = Vec::new();
    for z in 0..res {
        for x in 0..res {
            if occupied[x + res * z] {
                columns.push((x as i32, z as i32));
            }
        }
    }
    let mut weights = vec![0.0f32; res * res];
    for z in 0..res {
        for x in 0..res {
            let mut best = f32::MAX;
            for (ox, oz) in &columns {
                let dx = x as f32 - *ox as f32;
                let dz = z as f32 - *oz as f32;
                best = best.min((dx * dx + dz * dz).sqrt());
            }
            weights[x + res * z] = (1.0 - best).clamp(0.0, 1.0);
        }
    }
    weights
}

/// Smoothed coverage times the column weight, still in coverage units (0 empty, 1 solid).
fn weighted_coverage(smoothed: &[f32], weights: &[f32], res: usize) -> Vec<f32> {
    let mut field = Vec::with_capacity(smoothed.len());
    for z in 0..res {
        for y in 0..res {
            for x in 0..res {
                field.push(smoothed[idx3(x, y, z, res)] * weights[x + res * z]);
            }
        }
    }
    field
}

fn corner_values(
    field: &[f32],
    res: usize,
    voxel: f32,
    origin: [f32; 3],
    crowns: &[CrownEllipsoid],
    offset: [f64; 3],
) -> Vec<f32> {
    let n = res + 1;
    let mut corners = vec![0.0f32; n * n * n];
    let crowns = proxy_crowns(crowns, offset, voxel);
    let bins = crown_bins(&crowns, origin, voxel, res);
    for z in 0..=res {
        for y in 0..=res {
            for x in 0..=res {
                let p = [
                    origin[0] + x as f32 * voxel,
                    origin[1] + y as f32 * voxel,
                    origin[2] + z as f32 * voxel,
                ];
                // Corner (x, y, z) sits halfway between voxel centers. Out-of-range taps are 0.
                let coverage_d =
                    sample_trilinear(field, res, [x as f32 - 0.5, y as f32 - 0.5, z as f32 - 0.5]);
                let mut d = (0.5 - coverage_d) * voxel;
                let bin = bins.bin_of(p);
                for crown in bins.crowns_at(bin) {
                    let reach = crown.reach;
                    let delta = [
                        p[0] - crown.center[0],
                        p[1] - crown.center[1],
                        p[2] - crown.center[2],
                    ];
                    let dist2 = delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2];
                    if dist2 > reach * reach {
                        continue;
                    }
                    d = smin(d, crown.distance(delta), crown.blend);
                }
                corners[x + n * (y + n * z)] = d;
            }
        }
    }
    corners
}

fn sample_trilinear(field: &[f32], res: usize, p: [f32; 3]) -> f32 {
    let x0 = p[0].floor() as i32;
    let y0 = p[1].floor() as i32;
    let z0 = p[2].floor() as i32;
    let tx = p[0] - x0 as f32;
    let ty = p[1] - y0 as f32;
    let tz = p[2] - z0 as f32;
    let mut acc = 0.0f32;
    for dz in 0..2 {
        for dy in 0..2 {
            for dx in 0..2 {
                let w = (if dx == 0 { 1.0 - tx } else { tx })
                    * (if dy == 0 { 1.0 - ty } else { ty })
                    * (if dz == 0 { 1.0 - tz } else { tz });
                acc += w * field_at(field, res, x0 + dx, y0 + dy, z0 + dz);
            }
        }
    }
    acc
}

fn field_at(field: &[f32], res: usize, x: i32, y: i32, z: i32) -> f32 {
    if x < 0 || y < 0 || z < 0 {
        return 0.0;
    }
    let (x, y, z) = (x as usize, y as usize, z as usize);
    if x >= res || y >= res || z >= res {
        return 0.0;
    }
    field[idx3(x, y, z, res)]
}

#[derive(Clone, Copy)]
struct ProxyCrown {
    center: [f32; 3],
    radii: [f32; 3],
    axes: [[f32; 3]; 3],
    /// Smooth-min width in meters. Crowns and trunks both use one voxel.
    blend: f32,
    /// Meters subtracted from this ellipsoid's distance. Thin trunks use 1; crowns use 0.
    pad: f32,
    reach: f32,
}

impl ProxyCrown {
    fn distance(&self, world_delta: [f32; 3]) -> f32 {
        let local = [
            dot(world_delta, self.axes[0]),
            dot(world_delta, self.axes[1]),
            dot(world_delta, self.axes[2]),
        ];
        sd_ellipsoid(local, self.radii) - self.pad
    }
}

fn proxy_crowns(crowns: &[CrownEllipsoid], offset: [f64; 3], voxel: f32) -> Vec<ProxyCrown> {
    crowns
        .iter()
        .filter_map(|crown| {
            let radii = [
                crown.radii[0].max(1.0e-3),
                crown.radii[1].max(1.0e-3),
                crown.radii[2].max(1.0e-3),
            ];
            let center = [
                (crown.center[0] - offset[0]) as f32,
                (crown.center[1] - offset[1]) as f32,
                (crown.center[2] - offset[2]) as f32,
            ];
            if !center.iter().all(|c| c.is_finite()) {
                return None;
            }
            let mut cross = radii;
            cross.sort_by(f32::total_cmp);
            // A thin cross-section is a trunk. Offset its surface by 1 m past the inscribed
            // ellipsoid. Crowns stay flush so empty coverage around them is unchanged.
            let pad = if cross[0] < 1.0 && cross[1] < 1.0 {
                1.0
            } else {
                0.0
            };
            let reach = radii[0].max(radii[1]).max(radii[2]) + voxel + pad;
            Some(ProxyCrown {
                center,
                radii,
                axes: crown.axes,
                blend: voxel,
                pad,
                reach,
            })
        })
        .collect()
}

struct CrownBins {
    bins: usize,
    origin: [f32; 3],
    bin_size: f32,
    lists: Vec<Vec<usize>>,
    crowns: Vec<ProxyCrown>,
}

impl CrownBins {
    fn bin_of(&self, p: [f32; 3]) -> usize {
        let axis = |v: f32, o: f32| {
            let i = ((v - o) / self.bin_size).floor() as isize;
            i.clamp(0, self.bins as isize - 1) as usize
        };
        let x = axis(p[0], self.origin[0]);
        let y = axis(p[1], self.origin[1]);
        let z = axis(p[2], self.origin[2]);
        x + self.bins * (y + self.bins * z)
    }

    fn crowns_at(&self, bin: usize) -> impl Iterator<Item = &ProxyCrown> {
        self.lists
            .get(bin)
            .into_iter()
            .flatten()
            .filter_map(|&i| self.crowns.get(i))
    }
}

fn crown_bins(crowns: &[ProxyCrown], origin: [f32; 3], voxel: f32, res: usize) -> CrownBins {
    let bins = 8usize;
    let extent = (res as f32 * voxel).max(voxel);
    let bin_size = (extent / bins as f32).max(voxel);
    let mut lists = vec![Vec::new(); bins * bins * bins];
    for (index, crown) in crowns.iter().enumerate() {
        let lo = [
            crown.center[0] - crown.reach,
            crown.center[1] - crown.reach,
            crown.center[2] - crown.reach,
        ];
        let hi = [
            crown.center[0] + crown.reach,
            crown.center[1] + crown.reach,
            crown.center[2] + crown.reach,
        ];
        let axis = |v: f32, o: f32| {
            let i = ((v - o) / bin_size).floor() as isize;
            i.clamp(0, bins as isize - 1) as usize
        };
        let x0 = axis(lo[0], origin[0]);
        let y0 = axis(lo[1], origin[1]);
        let z0 = axis(lo[2], origin[2]);
        let x1 = axis(hi[0], origin[0]);
        let y1 = axis(hi[1], origin[1]);
        let z1 = axis(hi[2], origin[2]);
        for z in z0..=z1 {
            for y in y0..=y1 {
                for x in x0..=x1 {
                    lists[x + bins * (y + bins * z)].push(index);
                }
            }
        }
    }
    CrownBins {
        bins,
        origin,
        bin_size,
        lists,
        crowns: crowns.to_vec(),
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Ellipsoid signed distance (Quilez): `k0 (k0 - 1) / k1`, negative inside.
fn sd_ellipsoid(p: [f32; 3], r: [f32; 3]) -> f32 {
    let k0 = (sqr(p[0] / r[0]) + sqr(p[1] / r[1]) + sqr(p[2] / r[2])).sqrt();
    let k1 = (sqr(p[0] / (r[0] * r[0])) + sqr(p[1] / (r[1] * r[1])) + sqr(p[2] / (r[2] * r[2]))).sqrt();
    if k1 <= 1.0e-8 {
        return -r[0].min(r[1]).min(r[2]);
    }
    k0 * (k0 - 1.0) / k1
}

fn sqr(v: f32) -> f32 {
    v * v
}

/// Quadratic polynomial smooth minimum (Quilez). `k` is the blend width in the same units as `a`
/// and `b`. When `|a − b| ≥ k` the blend weight saturates and the result is `min(a, b)`.
fn smin(a: f32, b: f32, k: f32) -> f32 {
    if k <= 1.0e-8 {
        return a.min(b);
    }
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    b * (1.0 - h) + a * h - k * h * (1.0 - h)
}

fn surface_nets(
    corners: &[f32],
    res: usize,
    voxel: f32,
    origin: [f32; 3],
    attrs: &[Option<SampleAttr>],
    exposed_faces: u32,
) -> SkinMesh {
    let n = res + 1;
    let at = |x: usize, y: usize, z: usize| corners[x + n * (y + n * z)];
    let mut cell_vertex = vec![u32::MAX; res * res * res];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut colors = Vec::new();
    let mut indices = Vec::new();
    for z in 0..res {
        for y in 0..res {
            for x in 0..res {
                let crossings = cell_crossings(x, y, z, voxel, origin, &at);
                if crossings.is_empty() {
                    continue;
                }
                let id = positions.len() as u32;
                cell_vertex[idx3(x, y, z, res)] = id;
                let position = mean_point(&crossings);
                let (normal, color) = nearest_sample(
                    position,
                    [x, y, z],
                    &SampleGrid {
                        res,
                        voxel,
                        origin,
                        attrs,
                    },
                );
                positions.push(position);
                normals.push(normal);
                colors.push(color);
            }
        }
    }
    emit_edges(res, &at, &cell_vertex, &positions, &mut indices);
    let mut mesh = SkinMesh {
        positions,
        normals,
        colors,
        indices,
        exposed_faces,
    };
    // The one-voxel trunk skirt is about a tenth over twice the exposed faces. The smallest
    // triangles are slivers along that skirt; dropping them keeps the surface that covers the trees.
    drop_smallest_triangles(&mut mesh);
    mesh
}

/// Drop the smallest triangles until the skin is within twice the exposed box faces.
fn drop_smallest_triangles(mesh: &mut SkinMesh) {
    let cap = mesh.exposed_faces.saturating_mul(SKIN_TRIANGLE_FACTOR);
    let count = mesh.triangles();
    if cap == 0 || count <= cap {
        return;
    }
    let mut ranked = Vec::with_capacity(count as usize);
    for (n, tri) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
        ranked.push((tri_area(&mesh.positions, tri), n));
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.truncate(cap as usize);
    ranked.sort_by_key(|(_, n)| *n);
    let mut indices = Vec::with_capacity(cap as usize * 3);
    for (_, n) in ranked {
        let tri = &mesh.indices[n * 3..n * 3 + 3];
        indices.extend_from_slice(tri);
    }
    mesh.indices = indices;
}

fn tri_area(positions: &[[f32; 3]], tri: &[u32; 3]) -> f32 {
    let at = |i: u32| positions.get(i as usize).copied().unwrap_or([0.0; 3]);
    let (a, b, c) = (at(tri[0]), at(tri[1]), at(tri[2]));
    let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let ac = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    let cr = cross(ab, ac);
    0.5 * (cr[0] * cr[0] + cr[1] * cr[1] + cr[2] * cr[2]).sqrt()
}

fn edge_point(x: usize, y: usize, z: usize, voxel: f32, origin: [f32; 3]) -> [f32; 3] {
    [
        origin[0] + x as f32 * voxel,
        origin[1] + y as f32 * voxel,
        origin[2] + z as f32 * voxel,
    ]
}

fn cell_crossings(
    x: usize,
    y: usize,
    z: usize,
    voxel: f32,
    origin: [f32; 3],
    at: &impl Fn(usize, usize, usize) -> f32,
) -> Vec<[f32; 3]> {
    const EDGES: [[usize; 2]; 12] = [
        [0, 1],
        [2, 3],
        [4, 5],
        [6, 7],
        [0, 2],
        [1, 3],
        [4, 6],
        [5, 7],
        [0, 4],
        [1, 5],
        [2, 6],
        [3, 7],
    ];
    let mut out = Vec::new();
    for edge in EDGES {
        let (a, b) = (corner_of(x, y, z, edge[0]), corner_of(x, y, z, edge[1]));
        let va = at(a[0], a[1], a[2]);
        let vb = at(b[0], b[1], b[2]);
        if (va < 0.0) == (vb < 0.0) {
            continue;
        }
        let denom = va - vb;
        let t = if denom.abs() <= 1.0e-12 { 0.5 } else { va / denom };
        let pa = edge_point(a[0], a[1], a[2], voxel, origin);
        let pb = edge_point(b[0], b[1], b[2], voxel, origin);
        out.push([
            pa[0] + (pb[0] - pa[0]) * t,
            pa[1] + (pb[1] - pa[1]) * t,
            pa[2] + (pb[2] - pa[2]) * t,
        ]);
    }
    out
}

fn corner_of(x: usize, y: usize, z: usize, corner: usize) -> [usize; 3] {
    [x + (corner & 1), y + ((corner >> 1) & 1), z + ((corner >> 2) & 1)]
}

fn mean_point(points: &[[f32; 3]]) -> [f32; 3] {
    let n = points.len() as f32;
    let mut p = [0.0f32; 3];
    for point in points {
        p[0] += point[0];
        p[1] += point[1];
        p[2] += point[2];
    }
    [p[0] / n, p[1] / n, p[2] / n]
}

/// Voxel samples the skin reads when it copies a normal and a color onto a vertex.
#[derive(Clone, Copy)]
struct SampleGrid<'a> {
    res: usize,
    voxel: f32,
    origin: [f32; 3],
    attrs: &'a [Option<SampleAttr>],
}

/// Nearest occupied voxel in the cell's 3×3×3, by distance to the voxel center. The skin copies
/// that sample's normal and color. A cell with none keeps +Y and a flat green.
fn nearest_sample(position: [f32; 3], cell: [usize; 3], grid: &SampleGrid<'_>) -> ([f32; 3], [f32; 4]) {
    let [x, y, z] = cell;
    let SampleGrid {
        res,
        voxel,
        origin,
        attrs,
    } = *grid;
    let mut best = f32::MAX;
    let mut found = None;
    for dz in -1..=1 {
        for dy in -1..=1 {
            for dx in -1..=1 {
                let vx = x as i32 + dx;
                let vy = y as i32 + dy;
                let vz = z as i32 + dz;
                if vx < 0 || vy < 0 || vz < 0 {
                    continue;
                }
                let (vx, vy, vz) = (vx as usize, vy as usize, vz as usize);
                if vx >= res || vy >= res || vz >= res {
                    continue;
                }
                let Some(attr) = attrs.get(idx3(vx, vy, vz, res)).copied().flatten() else {
                    continue;
                };
                let center = [
                    origin[0] + (vx as f32 + 0.5) * voxel,
                    origin[1] + (vy as f32 + 0.5) * voxel,
                    origin[2] + (vz as f32 + 0.5) * voxel,
                ];
                let d = [
                    position[0] - center[0],
                    position[1] - center[1],
                    position[2] - center[2],
                ];
                let dist2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
                if dist2 < best {
                    best = dist2;
                    found = Some(attr);
                }
            }
        }
    }
    found.map_or(([0.0, 1.0, 0.0], [0.15, 0.28, 0.08, 1.0]), |attr| {
        (attr.normal, attr.color)
    })
}

fn emit_edges(
    res: usize,
    at: &impl Fn(usize, usize, usize) -> f32,
    cell_vertex: &[u32],
    positions: &[[f32; 3]],
    indices: &mut Vec<u32>,
) {
    for z in 0..=res {
        for y in 0..=res {
            for x in 0..res {
                emit_one(res, at, cell_vertex, positions, indices, [x, y, z], 0);
            }
        }
    }
    for z in 0..=res {
        for y in 0..res {
            for x in 0..=res {
                emit_one(res, at, cell_vertex, positions, indices, [x, y, z], 1);
            }
        }
    }
    for z in 0..res {
        for y in 0..=res {
            for x in 0..=res {
                emit_one(res, at, cell_vertex, positions, indices, [x, y, z], 2);
            }
        }
    }
}

fn emit_one(
    res: usize,
    at: &impl Fn(usize, usize, usize) -> f32,
    cell_vertex: &[u32],
    positions: &[[f32; 3]],
    indices: &mut Vec<u32>,
    corner: [usize; 3],
    axis: usize,
) {
    let mut next = corner;
    next[axis] += 1;
    let a = at(corner[0], corner[1], corner[2]);
    let b = at(next[0], next[1], next[2]);
    if (a < 0.0) == (b < 0.0) {
        return;
    }
    let cells = cells_around(corner, axis);
    let mut ids = [0u32; 4];
    for (i, cell) in cells.iter().enumerate() {
        if cell[0] >= res || cell[1] >= res || cell[2] >= res {
            return;
        }
        let id = cell_vertex[idx3(cell[0], cell[1], cell[2], res)];
        if id == u32::MAX {
            return;
        }
        ids[i] = id;
    }
    let ordered = order_around(ids, positions, axis);
    let positive_outside = a < 0.0;
    let quad = if positive_outside {
        ordered
    } else {
        [ordered[0], ordered[3], ordered[2], ordered[1]]
    };
    indices.extend_from_slice(&[quad[0], quad[1], quad[2], quad[0], quad[2], quad[3]]);
}

/// The four cells that share the grid edge leaving `corner` along `axis`, in insertion order.
fn cells_around(corner: [usize; 3], axis: usize) -> [[usize; 3]; 4] {
    let (u, v) = match axis {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    let mut cells = [[0usize; 3]; 4];
    for (i, (du, dv)) in [(0i32, 0i32), (1, 0), (1, 1), (0, 1)].iter().enumerate() {
        let mut cell = corner;
        // The edge is the high side of the cells on the negative u/v side, so cell index is
        // corner - 1 on those axes when the offset is 0.
        let shift = |axis_i: usize, delta: i32| -> Option<usize> {
            let value = corner[axis_i] as i32 - 1 + delta;
            (value >= 0).then_some(value as usize)
        };
        let Some(cu) = shift(u, *du) else {
            cells[i] = [usize::MAX, usize::MAX, usize::MAX];
            continue;
        };
        let Some(cv) = shift(v, *dv) else {
            cells[i] = [usize::MAX, usize::MAX, usize::MAX];
            continue;
        };
        cell[u] = cu;
        cell[v] = cv;
        // Along the edge axis the cell index is the lower corner (the edge starts at `corner`
        // and the cell's min on that axis is `corner[axis]` only when the edge is the cell's
        // min edge). An X-edge at x belongs to cells whose x index is x (the edge runs from
        // corner x to x+1, which is cell x).
        cells[i] = cell;
    }
    cells
}

fn order_around(ids: [u32; 4], positions: &[[f32; 3]], axis: usize) -> [u32; 4] {
    let axis_v = match axis {
        0 => [1.0, 0.0, 0.0],
        1 => [0.0, 1.0, 0.0],
        _ => [0.0, 0.0, 1.0],
    };
    let helper = if axis == 0 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let u = normalize(cross(axis_v, helper));
    let v = cross(axis_v, u);
    let mut center = [0.0f32; 3];
    for id in ids {
        let p = positions.get(id as usize).copied().unwrap_or([0.0; 3]);
        center[0] += p[0];
        center[1] += p[1];
        center[2] += p[2];
    }
    center = [center[0] * 0.25, center[1] * 0.25, center[2] * 0.25];
    let mut keyed = ids.map(|id| {
        let p = positions.get(id as usize).copied().unwrap_or(center);
        let d = [p[0] - center[0], p[1] - center[1], p[2] - center[2]];
        (dot(d, v).atan2(dot(d, u)), id)
    });
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    [keyed[0].1, keyed[1].1, keyed[2].1, keyed[3].1]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len <= 1.0e-12 {
        return [0.0, 1.0, 0.0];
    }
    [v[0] / len, v[1] / len, v[2] / len]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sphere_crown(center: [f64; 3], radius: f32) -> CrownEllipsoid {
        CrownEllipsoid {
            center,
            radii: [radius, radius, radius],
            axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        }
    }

    #[test]
    fn an_empty_proxy_extracts_no_triangles() {
        let mesh = extract(&VoxelFarProxy::default(), &[], &[], [0.0; 3]);
        assert_eq!(mesh.triangles(), 0);
        assert!(!mesh.within_budget());
    }

    #[test]
    fn a_crown_ellipsoid_extracts_a_deterministic_closed_skin() {
        let mut proxy = VoxelFarProxy {
            origin: [-8.0, -8.0, -8.0],
            extent: 16.0,
            ..VoxelFarProxy::default()
        };
        proxy.levels.push(regia_render::visbuffer::VoxelLevel {
            resolution: 16,
            voxel_size: 1.0,
            error: 1.0,
            brick_offset: 0,
            brick_count: 0,
        });
        let crown = sphere_crown([0.0, 2.0, 0.0], 3.0);
        let a = extract(&proxy, &[crown], &[[0.0, 0.0]], [0.0; 3]);
        let b = extract(&proxy, &[crown], &[[0.0, 0.0]], [0.0; 3]);
        assert_eq!(a, b);
        assert!(
            a.triangles() > 20,
            "a 3 m crown on a 1 m grid has a surface ({})",
            a.triangles()
        );
        // No voxels: the triangle budget is the cook's, and this extract is the field alone.
        assert_eq!(a.exposed_faces, 0);
        // A crown inside the grid is a closed surface: every edge is shared by two triangles.
        assert_eq!(
            boundary_edges(&a.indices),
            0,
            "open edges {}",
            boundary_edges(&a.indices)
        );
    }

    fn boundary_edges(indices: &[u32]) -> usize {
        use std::collections::BTreeMap;
        let mut edges: BTreeMap<(u32, u32), u8> = BTreeMap::new();
        for tri in indices.as_chunks::<3>().0 {
            for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
                let key = if a < b { (a, b) } else { (b, a) };
                *edges.entry(key).or_insert(0) += 1;
            }
        }
        edges.values().filter(|count| **count != 2).count()
    }

    #[test]
    fn smooth_min_and_ellipsoid_are_inside_negative() {
        assert!(sd_ellipsoid([0.0, 0.0, 0.0], [2.0, 3.0, 4.0]) < 0.0);
        assert!(sd_ellipsoid([6.0, 0.0, 0.0], [2.0, 3.0, 4.0]) > 0.0);
        // Farther apart than the blend width: the polynomial is the exact minimum, still inside.
        let exact = smin(-1.0, 1.0, 1.0);
        assert!((exact + 1.0).abs() < 1.0e-5, "{exact}");
        // Inside the blend width the union dips below the lesser distance.
        let blended = smin(-0.2, 0.2, 1.0);
        assert!(blended < -0.2, "{blended}");
    }
}
