// SPDX-License-Identifier: MPL-2.0
// Ray kernels of the mesh-map baker: the closest hit of the cage rays, the hemisphere rays of
// occlusion and bent normals, and the curvature and thickness probes.
//
// The hit test, the epsilons and the sample directions are those of the CPU tracer in `bvh.rs`
// and `engine.rs`. An equal distance keeps the lowest triangle id, so a hit does not depend on
// the traversal order.

struct Tri {
    p0: vec3<f32>,
    id: u32,
    p1: vec3<f32>,
    group: u32,
    p2: vec3<f32>,
    pad: u32,
}

struct Node {
    lo: vec3<f32>,
    // Leaf: first triangle. Inner node: left child, and the right child follows it.
    first: u32,
    hi: vec3<f32>,
    // Triangles in a leaf, 0 for an inner node.
    count: u32,
}

// A cage ray (origin, direction, length) or a surface point (position, normal, unused).
struct Item {
    a: vec3<f32>,
    group: u32,
    b: vec3<f32>,
    tmax: f32,
}

struct Params {
    items: u32,
    ray_from: u32,
    ray_to: u32,
    // Slot of the first ring direction in `dirs`.
    ring_first: u32,
    ring_count: u32,
    ao_distance: f32,
    curvature_radius: f32,
    curvature_lift: f32,
    thickness_distance: f32,
}

struct Hit {
    // Slot in `tris`, MISS when nothing was hit.
    slot: u32,
    id: u32,
    u: f32,
    v: f32,
    t: f32,
}

@group(0) @binding(0) var<storage, read> tris: array<Tri>;
@group(0) @binding(1) var<storage, read> normals: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read> nodes: array<Node>;
@group(0) @binding(3) var<storage, read> dirs: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> items: array<Item>;
@group(0) @binding(5) var<storage, read> params: Params;
@group(0) @binding(6) var<storage, read_write> result: array<vec4<u32>>;

const RAY_EPS: f32 = 1e-4;
const DET_EPS: f32 = 1e-8;
const BARY_EPS: f32 = 1e-3;
const AO_BIAS: f32 = 1e-3;
const THICKNESS_BIAS: f32 = 0.05;
const MISS: u32 = 0xFFFFFFFFu;
const STACK: u32 = 32u;

// Distance at which the ray enters the box, negative when it misses it.
fn enter(index: u32, origin: vec3<f32>, inv: vec3<f32>, limit: f32) -> f32 {
    let t0 = (nodes[index].lo - origin) * inv;
    let t1 = (nodes[index].hi - origin) * inv;
    let lo = min(t0, t1);
    let hi = max(t0, t1);
    let near = max(max(lo.x, lo.y), max(lo.z, 0.0));
    let far = min(min(hi.x, hi.y), min(hi.z, limit));
    return select(-1.0, near, near <= far);
}

fn trace(origin: vec3<f32>, dir: vec3<f32>, tmax: f32, group: u32, any_hit: bool) -> Hit {
    let tiny = select(vec3<f32>(1e-20), vec3<f32>(-1e-20), dir < vec3<f32>(0.0));
    let inv = 1.0 / select(dir, tiny, abs(dir) < vec3<f32>(1e-20));
    var best = Hit(MISS, MISS, 0.0, 0.0, 0.0);
    var limit = tmax + RAY_EPS;
    var stack: array<u32, STACK>;
    stack[0] = 0u;
    var depth = 1u;
    while (depth > 0u) {
        depth -= 1u;
        let node = stack[depth];
        if (enter(node, origin, inv, limit) < 0.0) {
            continue;
        }
        let first = nodes[node].first;
        let count = nodes[node].count;
        if (count == 0u) {
            let left = enter(first, origin, inv, limit);
            let right = enter(first + 1u, origin, inv, limit);
            let swap = left >= 0.0 && right >= 0.0 && right < left;
            // The nearer child is visited first, so it is pushed last.
            let far_hit = select(right, left, swap) >= 0.0;
            let near_hit = select(left, right, swap) >= 0.0;
            if (far_hit && depth < STACK) {
                stack[depth] = select(first + 1u, first, swap);
                depth += 1u;
            }
            if (near_hit && depth < STACK) {
                stack[depth] = select(first, first + 1u, swap);
                depth += 1u;
            }
            continue;
        }
        for (var slot = first; slot < first + count; slot += 1u) {
            let tri = tris[slot];
            if (group != 0u && tri.group != group) {
                continue;
            }
            let e1 = tri.p1 - tri.p0;
            let e2 = tri.p2 - tri.p0;
            let p = cross(dir, e2);
            let det = dot(e1, p);
            if (abs(det) < DET_EPS) {
                continue;
            }
            let inv_det = 1.0 / det;
            let tvec = origin - tri.p0;
            let u = dot(tvec, p) * inv_det;
            if (u < -BARY_EPS || u > 1.0 + BARY_EPS) {
                continue;
            }
            let q = cross(tvec, e1);
            let v = dot(dir, q) * inv_det;
            if (v < -BARY_EPS || u + v > 1.0 + BARY_EPS) {
                continue;
            }
            let t = dot(e2, q) * inv_det;
            if (t <= RAY_EPS || t > limit) {
                continue;
            }
            if (best.slot == MISS || t < best.t || (t == best.t && tri.id < best.id)) {
                best = Hit(slot, tri.id, u, v, t);
                limit = min(limit, t);
                if (any_hit) {
                    return best;
                }
            }
        }
    }
    return best;
}

struct Basis {
    t: vec3<f32>,
    b: vec3<f32>,
}

fn basis(n: vec3<f32>) -> Basis {
    let up = select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(n.y) < 0.9);
    let t = normalize(cross(up, n));
    return Basis(t, cross(n, t));
}

fn hit_normal(hit: Hit) -> vec3<f32> {
    let base = hit.slot * 3u;
    let w = 1.0 - hit.u - hit.v;
    let n = w * normals[base].xyz + hit.u * normals[base + 1u].xyz + hit.v * normals[base + 2u].xyz;
    let len = length(n);
    if (len > 1e-8) {
        return n / len;
    }
    let tri = tris[hit.slot];
    let face = cross(tri.p1 - tri.p0, tri.p2 - tri.p0);
    let face_len = length(face);
    if (face_len > 1e-20) {
        return face / face_len;
    }
    return vec3<f32>(0.0, 1.0, 0.0);
}

// Closest hit per cage ray: triangle id, then the bits of u, v and t.
@compute @workgroup_size(64)
fn primary(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.items) {
        return;
    }
    let ray = items[id.x];
    let hit = trace(ray.a, ray.b, ray.tmax, ray.group, false);
    result[id.x] = vec4<u32>(hit.id, bitcast<u32>(hit.u), bitcast<u32>(hit.v), bitcast<u32>(hit.t));
}

// Adds hemisphere rays `ray_from..ray_to` to the first result of each point: the open count, then
// the bits of the summed open directions.
@compute @workgroup_size(64)
fn hemisphere(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.items) {
        return;
    }
    let point = items[id.x];
    let n = point.b;
    let origin = point.a + n * AO_BIAS;
    let f = basis(n);
    let slot = id.x * 2u;
    var open = result[slot].x;
    var bent = bitcast<vec3<f32>>(result[slot].yzw);
    for (var i = params.ray_from; i < params.ray_to; i += 1u) {
        let d = dirs[i].xyz;
        let dir = normalize(f.t * d.x + f.b * d.y + n * d.z);
        if (trace(origin, dir, params.ao_distance, point.group, true).slot == MISS) {
            open += 1u;
            bent += dir;
        }
    }
    result[slot] = vec4<u32>(open, bitcast<vec3<u32>>(bent));
}

// Second result of each point: the bits of the curvature and of the thickness.
@compute @workgroup_size(64)
fn probes(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.items) {
        return;
    }
    let point = items[id.x];
    let n = point.b;
    var curvature = 0.0;
    let radius = params.curvature_radius;
    if (radius > 0.0) {
        let f = basis(n);
        let lift = params.curvature_lift;
        var sum = 0.0;
        var hits = 0.0;
        for (var k = 0u; k < params.ring_count; k += 1u) {
            let d = dirs[params.ring_first + k].xy;
            let dir = f.t * d.x + f.b * d.y;
            let hit = trace(point.a + dir * radius + n * lift, -n, lift + radius, point.group, false);
            if (hit.slot != MISS) {
                sum += dot(hit_normal(hit) - n, dir) / radius;
                hits += 1.0;
            }
        }
        if (hits > 0.0) {
            curvature = sum / hits;
        }
    }
    var thickness = 1.0;
    let reach = params.thickness_distance;
    if (reach > 0.0) {
        let hit = trace(point.a - n * THICKNESS_BIAS, -n, reach, point.group, false);
        if (hit.slot != MISS) {
            thickness = clamp(hit.t / reach, 0.0, 1.0);
        }
    }
    result[id.x * 2u + 1u] = vec4<u32>(bitcast<u32>(curvature), bitcast<u32>(thickness), 0u, 0u);
}
