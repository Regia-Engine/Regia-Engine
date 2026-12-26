// SPDX-License-Identifier: MPL-2.0
// Tier-1 GPU physics kinematic impulse record emitter (`docs/specs/146-gpu-physics.md` § 5;
// ADR-15690, ADR-15786). Appends one equal-and-opposite `GpuImpulseRecord` per colliding
// dynamic-against-kinematic manifold for one-frame-late CPU coupling.
// Uses 5 storage buffers, workgroup size 64.

struct NarrowSolveUniform {
    body_count: u32,
    max_manifolds: u32,
    max_impulses: u32,
    max_gs_colors: u32,
    h: f32,
    inv_h: f32,
    compliance: f32,
    friction: f32,
    post_integrate: u32,
    _reserved0: u32,
    frame_lo: u32,
    frame_hi: u32,
    max_dyn_pairs: u32,
    max_static_pairs: u32,
    static_node_count: u32,
    _pad0: u32,
}

struct GpuContactManifold {
    body_a: u32,
    body_b: u32,
    point_count: u32,
    flags: u32,
    normal_compliance: vec4<f32>,
    p0: vec4<f32>,
    p1: vec4<f32>,
    p2: vec4<f32>,
    p3: vec4<f32>,
    lambdas: vec4<f32>,
    biases: vec4<f32>,
}

struct GpuImpulseRecord {
    impulse: vec4<f32>,
    point: vec4<f32>,
    cpu_body: u32,
    generation: u32,
    frame_lo: u32,
    frame_hi: u32,
}

@group(0) @binding(0) var<uniform> params: NarrowSolveUniform;
@group(0) @binding(1) var<storage, read> manifolds: array<GpuContactManifold>;
@group(0) @binding(2) var<storage, read> slot_body_keys: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read_write> impulse_records: array<GpuImpulseRecord>;
@group(0) @binding(4) var<storage, read_write> impulse_meta: array<atomic<u32>>;
@group(0) @binding(5) var<storage, read> narrow_meta: array<u32>;

const MANIFOLD_FLAG_STATIC_B: u32 = 1u;
const MANIFOLD_FLAG_KINEMATIC_B: u32 = 2u;
const MANIFOLD_FLAG_KINEMATIC_A: u32 = 4u;

@compute @workgroup_size(64)
fn emit_kinematic_impulses(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(num_workgroups) nwg: vec3<u32>,
) {
    if narrow_meta[8] == 0u {
        return;
    }
    let active_count = narrow_meta[6];
    let stride = nwg.x * 64u;
    for (var idx = gid.x; idx < active_count; idx = idx + stride) {
        let flags = manifolds[idx].flags;
        if (flags & MANIFOLD_FLAG_STATIC_B) != 0u {
            continue;
        }
        let kin_a = (flags & MANIFOLD_FLAG_KINEMATIC_A) != 0u;
        let kin_b = (flags & MANIFOLD_FLAG_KINEMATIC_B) != 0u;
        if kin_a == kin_b {
            continue;
        }

        let mf = manifolds[idx];
        let lams = mf.lambdas;
        let total_lam = lams.x + lams.y + lams.z + lams.w;
        if total_lam <= 0.0 {
            continue;
        }

        let weighted_pt = (mf.p0.xyz * lams.x + mf.p1.xyz * lams.y + mf.p2.xyz * lams.z + mf.p3.xyz * lams.w)
            / total_lam;
        let n = mf.normal_compliance.xyz;
        // Equal-and-opposite impulse on the kinematic side:
        // +total_lam * n when B is kinematic (A received -total_lam * n), -total_lam * n when A is kinematic.
        let impulse_vec = select(-n * total_lam, n * total_lam, kin_b);
        let kin_slot = select(mf.body_a, mf.body_b, kin_b);
        if kin_slot >= arrayLength(&slot_body_keys) {
            continue;
        }
        let key = slot_body_keys[kin_slot];

        let out_idx = atomicAdd(&impulse_meta[0], 1u);
        if out_idx >= params.max_impulses {
            atomicOr(&impulse_meta[1], 1u);
            continue;
        }

        impulse_records[out_idx] = GpuImpulseRecord(
            vec4<f32>(impulse_vec, 0.0),
            vec4<f32>(weighted_pt, 0.0),
            key.x,
            key.y,
            params.frame_lo,
            params.frame_hi,
        );
    }
}
