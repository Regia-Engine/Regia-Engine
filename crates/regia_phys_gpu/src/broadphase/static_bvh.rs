// SPDX-License-Identifier: MPL-2.0
//! Static BVH extraction from `regia_phys_core::World` and 16-byte-aligned GPU node/proxy/triangle
//! records (spec 146 § 3, § 4 item 2; ADR-15690).
//!
//! Static meshes (`Shape::Mesh`) preserve the core `MeshData::nodes` DFS BVH topology verbatim with
//! world-transformed node bounds; static heightfields (`Shape::HeightField`) and multi-body static
//! worlds are joined into the same 32-byte DFS `GpuStaticBvhNode` layout on the CPU on edit only.
//! Static trees are never rebuilt on the GPU.

use regia_phys_core::geom::mesh::Mesh;
use regia_phys_core::geom::tri_source::TriangleSource;
use regia_phys_core::linalg::{Aabb, Transform, Vec3};
use regia_phys_core::narrow::hull::transform_aabb;
use regia_phys_core::{BodyType, Shape, World};

use crate::broadphase::oracle::BroadphaseAabb;
use crate::broadphase::{
    STATIC_NODE_STRIDE, STATIC_PROXY_BODY, STATIC_PROXY_STRIDE, STATIC_PROXY_TRIANGLE, STATIC_TRIANGLE_STRIDE,
};

/// Maximum static proxies packed into one leaf node when building heightfield or top-level subtrees.
const MAX_LEAF_PROXIES: usize = 4;

/// 32-byte DFS-ordered static BVH node matching `regia_phys_core::geom::mesh::MeshNode`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuStaticBvhNode {
    /// World-space lower AABB corner `[min_x, min_y, min_z]`.
    pub min: [f32; 3],
    /// Low 2 bits: `0`/`1`/`2` internal split axis, `3` leaf. High 30 bits: relative right-child
    /// offset (internal; left child is always `index + 1`) or proxy count (leaf).
    pub packed: u32,
    /// World-space upper AABB corner `[max_x, max_y, max_z]`.
    pub max: [f32; 3],
    /// First index into [`StaticBvhHostData::proxies`] for a leaf, `0` for an internal node.
    pub proxy_offset: u32,
}

impl GpuStaticBvhNode {
    /// Construct an internal static BVH node whose left child is `index + 1` and right child is
    /// `index + right_offset`.
    #[must_use]
    pub const fn internal(min: [f32; 3], max: [f32; 3], axis: u32, right_offset: u32) -> Self {
        Self {
            min,
            packed: (axis & 3) | (right_offset << 2),
            max,
            proxy_offset: 0,
        }
    }

    /// Construct a leaf static BVH node referencing `proxy_count` contiguous proxies starting at
    /// `proxy_offset`.
    #[must_use]
    pub const fn leaf(min: [f32; 3], max: [f32; 3], proxy_count: u32, proxy_offset: u32) -> Self {
        Self {
            min,
            packed: 3 | (proxy_count << 2),
            max,
            proxy_offset,
        }
    }

    /// True if this node is a leaf (`(packed & 3) == 3`).
    #[must_use]
    pub const fn is_leaf(self) -> bool {
        (self.packed & 3) == 3
    }

    /// Relative right-child index offset for an internal node.
    #[must_use]
    pub const fn right_child_offset(self) -> u32 {
        self.packed >> 2
    }

    /// Number of proxies in a leaf node.
    #[must_use]
    pub const fn proxy_count(self) -> u32 {
        self.packed >> 2
    }
}

/// 48-byte world-space static proxy record (triangle or static solid body).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuStaticProxy {
    /// World-space lower AABB corner.
    pub min: [f32; 3],
    /// Owning `regia_phys_core::BodyId` slot index.
    pub body_id: u32,
    /// World-space upper AABB corner.
    pub max: [f32; 3],
    /// Triangle id within a static mesh/heightfield, or `0` for a solid static body.
    pub primitive_id: u32,
    /// Owning static body generation counter.
    pub body_generation: u32,
    /// Proxy kind ([`STATIC_PROXY_TRIANGLE`] or [`STATIC_PROXY_BODY`]).
    pub proxy_kind: u32,
    /// Material index.
    pub material_index: u32,
    /// Edge convexity flags for mesh/heightfield triangles.
    pub edge_flags: u32,
}

/// 48-byte world-space static triangle geometry record for downstream narrowphase.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuStaticTriangle {
    /// Vertex 0 `[x, y, z, f32::from_bits(proxy_index)]`.
    pub v0: [f32; 4],
    /// Vertex 1 `[x, y, z, 0.0]`.
    pub v1: [f32; 4],
    /// Vertex 2 `[x, y, z, 0.0]`.
    pub v2: [f32; 4],
}

const _: () = {
    assert!(core::mem::size_of::<GpuStaticBvhNode>() == STATIC_NODE_STRIDE);
    assert!(core::mem::size_of::<GpuStaticProxy>() == STATIC_PROXY_STRIDE);
    assert!(core::mem::size_of::<GpuStaticTriangle>() == STATIC_TRIANGLE_STRIDE);
};

/// Summary returned after uploading static BVH buffers to the GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StaticUploadReport {
    /// Number of uploaded static BVH nodes.
    pub node_count: u32,
    /// Number of uploaded static proxies.
    pub proxy_count: u32,
    /// Number of uploaded static world-space triangles.
    pub triangle_count: u32,
    /// Total GPU buffer bytes written during this upload.
    pub bytes_copied: u64,
    /// Cumulative static uploads performed on the target buffer set.
    pub upload_count: u64,
}

/// CPU-extracted world-space static BVH ready for GPU upload on edit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StaticBvhHostData {
    /// Flat DFS-ordered BVH nodes (index `0` is root when non-empty).
    pub nodes: Vec<GpuStaticBvhNode>,
    /// World-space static proxies referenced by leaf nodes.
    pub proxies: Vec<GpuStaticProxy>,
    /// World-space triangles for downstream narrowphase.
    pub triangles: Vec<GpuStaticTriangle>,
}

struct Subtree {
    nodes: Vec<GpuStaticBvhNode>,
    bounds: BroadphaseAabb,
}

impl StaticBvhHostData {
    /// Extract all live, enabled, non-sensor static bodies from `world` into a unified GPU static BVH.
    ///
    /// A single static `Shape::Mesh` preserves its core `MeshData::nodes` DFS BVH directly with
    /// world-transformed bounds; heightfields and multi-body static worlds are combined into the
    /// same 32-byte DFS node array.
    #[must_use]
    pub fn extract_from_world(world: &World) -> Self {
        let mut proxies = Vec::new();
        let mut triangles = Vec::new();
        let mut subtrees = Vec::new();

        for idx in 0..world.body_count() {
            let Some(id) = world.body_at(idx as u64) else {
                continue;
            };
            if !world.is_body_enabled(id) || world.is_sensor(id) || world.body_type(id) != BodyType::Static {
                continue;
            }
            let generation = world.body_generation(id).unwrap_or(0);
            let xf = world.transform(id);
            extract_shape(
                world.body_shape(id),
                xf,
                id.index() as u32,
                generation,
                &mut proxies,
                &mut triangles,
                &mut subtrees,
            );
        }

        let nodes = combine_subtrees(subtrees);
        Self {
            nodes,
            proxies,
            triangles,
        }
    }

    /// Construct directly from prebuilt nodes, proxies, and triangles.
    #[must_use]
    pub fn from_raw(
        nodes: Vec<GpuStaticBvhNode>,
        proxies: Vec<GpuStaticProxy>,
        triangles: Vec<GpuStaticTriangle>,
    ) -> Self {
        Self {
            nodes,
            proxies,
            triangles,
        }
    }

    /// True if no static BVH nodes are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Total GPU payload bytes across nodes, proxies, and triangles.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        (self.nodes.len() as u64) * (STATIC_NODE_STRIDE as u64)
            + (self.proxies.len() as u64) * (STATIC_PROXY_STRIDE as u64)
            + (self.triangles.len() as u64) * (STATIC_TRIANGLE_STRIDE as u64)
    }
}

fn mul_vec3(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x * b.x, a.y * b.y, a.z * b.z)
}

fn min_vec3(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z))
}

fn max_vec3(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z))
}

fn vec3_is_finite(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

fn scale_and_transform_aabb(xf: Transform, scale: Vec3, lower: Vec3, upper: Vec3) -> BroadphaseAabb {
    let s_lo = mul_vec3(scale, lower);
    let s_hi = mul_vec3(scale, upper);
    let local = Aabb {
        lower: min_vec3(s_lo, s_hi),
        upper: max_vec3(s_lo, s_hi),
    };
    let world = transform_aabb(xf, local);
    BroadphaseAabb {
        min: [world.lower.x, world.lower.y, world.lower.z],
        max: [world.upper.x, world.upper.y, world.upper.z],
    }
}

fn extract_mesh(
    mesh: &Mesh,
    xf: Transform,
    body_id: u32,
    body_generation: u32,
    proxies: &mut Vec<GpuStaticProxy>,
    triangles: &mut Vec<GpuStaticTriangle>,
    subtrees: &mut Vec<Subtree>,
) {
    if mesh.data.nodes.is_empty() || mesh.data.triangles.is_empty() {
        return;
    }
    let Ok(base_proxy) = u32::try_from(proxies.len()) else {
        return;
    };
    let ccw = mesh.scale.x * mesh.scale.y * mesh.scale.z > 0.0;
    let verts = &mesh.data.vertices;

    for (tri_idx, tri) in mesh.data.triangles.iter().enumerate() {
        let (Some(&a), Some(&b), Some(&c)) = (
            verts.get(tri.index1 as usize),
            verts.get(tri.index2 as usize),
            verts.get(tri.index3 as usize),
        ) else {
            return;
        };
        let v0 = xf.apply(mul_vec3(mesh.scale, a));
        let (v1, v2) = if ccw {
            (
                xf.apply(mul_vec3(mesh.scale, b)),
                xf.apply(mul_vec3(mesh.scale, c)),
            )
        } else {
            (
                xf.apply(mul_vec3(mesh.scale, c)),
                xf.apply(mul_vec3(mesh.scale, b)),
            )
        };
        let lo = min_vec3(v0, min_vec3(v1, v2));
        let hi = max_vec3(v0, max_vec3(v1, v2));
        let proxy_index = proxies.len() as u32;
        let material_index = u32::from(mesh.data.material_indices.get(tri_idx).copied().unwrap_or(0));
        let edge_flags = u32::from(mesh.data.flags.get(tri_idx).copied().unwrap_or(0));
        proxies.push(GpuStaticProxy {
            min: [lo.x, lo.y, lo.z],
            body_id,
            max: [hi.x, hi.y, hi.z],
            primitive_id: tri_idx as u32,
            body_generation,
            proxy_kind: STATIC_PROXY_TRIANGLE,
            material_index,
            edge_flags,
        });
        triangles.push(GpuStaticTriangle {
            v0: [v0.x, v0.y, v0.z, f32::from_bits(proxy_index)],
            v1: [v1.x, v1.y, v1.z, 0.0],
            v2: [v2.x, v2.y, v2.z, 0.0],
        });
    }

    let mut nodes = Vec::with_capacity(mesh.data.nodes.len());
    for node in &mesh.data.nodes {
        let world_box = scale_and_transform_aabb(xf, mesh.scale, node.lower, node.upper);
        let proxy_offset = if node.is_leaf() {
            base_proxy.saturating_add(node.triangle_offset)
        } else {
            0
        };
        nodes.push(GpuStaticBvhNode {
            min: world_box.min,
            packed: node.packed,
            max: world_box.max,
            proxy_offset,
        });
    }
    let bounds = BroadphaseAabb {
        min: nodes[0].min,
        max: nodes[0].max,
    };
    subtrees.push(Subtree { nodes, bounds });
}

fn extract_shape(
    shape: &Shape,
    xf: Transform,
    body_id: u32,
    body_generation: u32,
    proxies: &mut Vec<GpuStaticProxy>,
    triangles: &mut Vec<GpuStaticTriangle>,
    subtrees: &mut Vec<Subtree>,
) {
    match shape {
        Shape::Mesh(mesh) => {
            extract_mesh(mesh, xf, body_id, body_generation, proxies, triangles, subtrees);
        }
        Shape::HeightField(hf) => {
            let mut local_tris = Vec::new();
            hf.visit_overlaps(hf.bounds(), &mut |tri| {
                let v0 = xf.apply(tri.vertices[0]);
                let v1 = xf.apply(tri.vertices[1]);
                let v2 = xf.apply(tri.vertices[2]);
                if vec3_is_finite(v0) && vec3_is_finite(v1) && vec3_is_finite(v2) {
                    let lo = min_vec3(v0, min_vec3(v1, v2));
                    let hi = max_vec3(v0, max_vec3(v1, v2));
                    local_tris.push((
                        BroadphaseAabb {
                            min: [lo.x, lo.y, lo.z],
                            max: [hi.x, hi.y, hi.z],
                        },
                        tri.id,
                        u32::from(tri.material),
                        u32::from(tri.edge_flags),
                        v0,
                        v1,
                        v2,
                    ));
                }
                true
            });
            if local_tris.is_empty() {
                return;
            }
            let base_proxy = proxies.len();
            let mut nodes = Vec::with_capacity(local_tris.len() * 2);
            let bounds = build_triangle_bvh(
                &mut local_tris,
                body_id,
                body_generation,
                proxies,
                triangles,
                &mut nodes,
            );
            debug_assert!(proxies.len() > base_proxy);
            subtrees.push(Subtree { nodes, bounds });
        }
        Shape::Compound(compound) => {
            for child in compound.children() {
                let child_xf = Transform {
                    p: xf.apply(child.transform.p),
                    q: xf.q.mul_quat(child.transform.q),
                };
                extract_shape(
                    &child.shape,
                    child_xf,
                    body_id,
                    body_generation,
                    proxies,
                    triangles,
                    subtrees,
                );
            }
        }
        Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_) | Shape::HalfSpace(_) => {
            let aabb = shape.compute_aabb(xf);
            if !vec3_is_finite(aabb.lower) || !vec3_is_finite(aabb.upper) {
                return;
            }
            let Ok(proxy_idx) = u32::try_from(proxies.len()) else {
                return;
            };
            let bounds = BroadphaseAabb {
                min: [aabb.lower.x, aabb.lower.y, aabb.lower.z],
                max: [aabb.upper.x, aabb.upper.y, aabb.upper.z],
            };
            proxies.push(GpuStaticProxy {
                min: bounds.min,
                body_id,
                max: bounds.max,
                primitive_id: 0,
                body_generation,
                proxy_kind: STATIC_PROXY_BODY,
                material_index: 0,
                edge_flags: 0,
            });
            subtrees.push(Subtree {
                nodes: vec![GpuStaticBvhNode::leaf(bounds.min, bounds.max, 1, proxy_idx)],
                bounds,
            });
        }
    }
}

type WorldTriItem = (BroadphaseAabb, u32, u32, u32, Vec3, Vec3, Vec3);

fn build_triangle_bvh(
    items: &mut [WorldTriItem],
    body_id: u32,
    body_generation: u32,
    proxies: &mut Vec<GpuStaticProxy>,
    triangles: &mut Vec<GpuStaticTriangle>,
    nodes: &mut Vec<GpuStaticBvhNode>,
) -> BroadphaseAabb {
    let mut bounds = items[0].0;
    for item in items.iter().skip(1) {
        bounds = bounds.union(item.0);
    }

    if items.len() <= MAX_LEAF_PROXIES {
        let first_proxy = proxies.len() as u32;
        for &(aabb, prim_id, mat, edge_flags, v0, v1, v2) in items.iter() {
            let proxy_index = proxies.len() as u32;
            proxies.push(GpuStaticProxy {
                min: aabb.min,
                body_id,
                max: aabb.max,
                primitive_id: prim_id,
                body_generation,
                proxy_kind: STATIC_PROXY_TRIANGLE,
                material_index: mat,
                edge_flags,
            });
            triangles.push(GpuStaticTriangle {
                v0: [v0.x, v0.y, v0.z, f32::from_bits(proxy_index)],
                v1: [v1.x, v1.y, v1.z, 0.0],
                v2: [v2.x, v2.y, v2.z, 0.0],
            });
        }
        nodes.push(GpuStaticBvhNode::leaf(
            bounds.min,
            bounds.max,
            items.len() as u32,
            first_proxy,
        ));
        return bounds;
    }

    let axis = longest_axis(bounds);
    let mid = items.len() / 2;
    items.select_nth_unstable_by(mid, |a, b| {
        let ca = 0.5 * (a.0.min[axis] + a.0.max[axis]);
        let cb = 0.5 * (b.0.min[axis] + b.0.max[axis]);
        ca.total_cmp(&cb).then(a.1.cmp(&b.1))
    });
    let (left_items, right_items) = items.split_at_mut(mid);
    let parent_idx = nodes.len();
    nodes.push(GpuStaticBvhNode::default());
    let left_bounds = build_triangle_bvh(left_items, body_id, body_generation, proxies, triangles, nodes);
    let right_offset = (nodes.len() - parent_idx) as u32;
    let right_bounds = build_triangle_bvh(right_items, body_id, body_generation, proxies, triangles, nodes);
    let united = left_bounds.union(right_bounds);
    nodes[parent_idx] = GpuStaticBvhNode::internal(united.min, united.max, axis as u32, right_offset);
    united
}

fn combine_subtrees(mut subtrees: Vec<Subtree>) -> Vec<GpuStaticBvhNode> {
    if subtrees.is_empty() {
        return Vec::new();
    }
    if subtrees.len() == 1 {
        return subtrees.pop().map_or_else(Vec::new, |s| s.nodes);
    }
    let total_nodes: usize = subtrees.iter().map(|s| s.nodes.len()).sum::<usize>() + subtrees.len() - 1;
    let mut out = Vec::with_capacity(total_nodes);
    emit_combined(&mut subtrees, &mut out);
    out
}

fn emit_combined(subtrees: &mut [Subtree], out: &mut Vec<GpuStaticBvhNode>) -> BroadphaseAabb {
    if subtrees.len() == 1 {
        let bounds = subtrees[0].bounds;
        out.extend_from_slice(&subtrees[0].nodes);
        return bounds;
    }
    let mut bounds = subtrees[0].bounds;
    for s in subtrees.iter().skip(1) {
        bounds = bounds.union(s.bounds);
    }
    let axis = longest_axis(bounds);
    let mid = subtrees.len() / 2;
    subtrees.select_nth_unstable_by(mid, |a, b| {
        let ca = 0.5 * (a.bounds.min[axis] + a.bounds.max[axis]);
        let cb = 0.5 * (b.bounds.min[axis] + b.bounds.max[axis]);
        ca.total_cmp(&cb)
    });
    let (left, right) = subtrees.split_at_mut(mid);
    let parent_idx = out.len();
    out.push(GpuStaticBvhNode::default());
    let left_bounds = emit_combined(left, out);
    let right_offset = (out.len() - parent_idx) as u32;
    let right_bounds = emit_combined(right, out);
    let united = left_bounds.union(right_bounds);
    out[parent_idx] = GpuStaticBvhNode::internal(united.min, united.max, axis as u32, right_offset);
    united
}

fn longest_axis(bounds: BroadphaseAabb) -> usize {
    let dx = bounds.max[0] - bounds.min[0];
    let dy = bounds.max[1] - bounds.min[1];
    let dz = bounds.max[2] - bounds.min[2];
    if dy > dx && dy >= dz {
        1
    } else if dz > dx && dz > dy {
        2
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
    use regia_phys_core::geom::mesh::{Mesh, MeshDef};
    use regia_phys_core::geom::tri_source::HeightField;
    use regia_phys_core::linalg::{Quaternion, Vec3};
    use regia_phys_core::{BodyDef, BodyType, Mode, PinnedLibm, Shape, ShapeDef, World, WorldDef};

    use super::*;
    use crate::broadphase::BroadphaseConfig;
    use crate::broadphase::oracle::{brute_static_pairs, cpu_static_broadphase};

    #[test]
    fn static_bvh_extracts_mesh_heightfield_and_solid_matching_brute_force() {
        let mut world = World::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        let verts = [
            Vec3::new(-2.0, 0.0, -2.0),
            Vec3::new(2.0, 0.0, -2.0),
            Vec3::new(0.0, 0.0, 2.0),
            Vec3::new(5.0, 0.0, -1.0),
            Vec3::new(7.0, 0.0, -1.0),
            Vec3::new(6.0, 0.0, 1.0),
        ];
        let indices = [0u32, 1, 2, 3, 4, 5];
        let Some(mesh) = Mesh::build(&MeshDef::new(&verts, &indices)) else {
            panic!("mesh build failed");
        };
        let mut mesh_def = BodyDef::new(
            BodyType::Static,
            Vec3::new(1.0, 0.5, 0.0),
            ShapeDef::new(Shape::mesh(mesh)),
        );
        mesh_def.rotation = Quaternion::from_axis_angle(Vec3::Y, 0.4, &PinnedLibm);
        assert!(world.create_body(&mesh_def).is_ok());

        let frame = GridFrame {
            origin: [-4.0, -4.0],
            spacing: 2.0,
            ..GridFrame::default()
        };
        let grid = match HeightGrid::new(frame, HeightInterp::default(), 3, 3, vec![-1.0_f32; 9]) {
            Ok(g) => g,
            Err(err) => panic!("HeightGrid: {err:?}"),
        };
        let Some(hf) = HeightField::from_grid(grid) else {
            panic!("HeightField::from_grid failed");
        };
        assert!(
            world
                .create_body(&BodyDef::new(
                    BodyType::Static,
                    Vec3::ZERO,
                    ShapeDef::new(Shape::height_field(hf)),
                ))
                .is_ok()
        );
        assert!(
            world
                .create_body(&BodyDef::new(
                    BodyType::Static,
                    Vec3::new(10.0, 0.0, 0.0),
                    ShapeDef::new(Shape::cuboid(1.0, 1.0, 1.0)),
                ))
                .is_ok()
        );

        let extracted = StaticBvhHostData::extract_from_world(&world);
        assert!(!extracted.is_empty());
        assert_eq!(extracted.triangles.len(), 10);
        assert_eq!(extracted.proxies.len(), 11);

        let queries = [
            BroadphaseAabb::from_box([1.0, 0.5, 0.0], [1.0, 1.0, 1.0]),
            BroadphaseAabb::from_box([-1.0, -1.0, -1.0], [1.5, 0.5, 1.5]),
            BroadphaseAabb::from_box([10.0, 0.0, 0.0], [0.5, 0.5, 0.5]),
            BroadphaseAabb::from_box([50.0, 50.0, 50.0], [0.5, 0.5, 0.5]),
        ];
        let brute = brute_static_pairs(&queries, &extracted);
        let (bvh_pairs, flags) = cpu_static_broadphase(&queries, &extracted, BroadphaseConfig::default());
        assert!(flags.is_trusted());
        assert_eq!(bvh_pairs, brute);
        assert!(!brute.is_empty());
    }
}
