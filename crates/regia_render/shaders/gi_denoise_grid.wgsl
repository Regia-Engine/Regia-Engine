// SPDX-License-Identifier: MPL-2.0
// The GI denoiser's debug grid (`src/gi_denoise/grid.rs` is the CPU reference): `tile` copies one
// stage's buffer into its rectangle of the grid, point-sampled, while the denoiser runs.
//
// `grid` holds one `vec4<f32>` per pixel: rgb, and 1 in w where the color is light that wants an
// exposure (0: a display value). The confidence tile reads the denoiser's cell buffer as its
// source, with 0 slots per pixel so the first read stays inside it.

struct TileParams {
    // The tile in the grid: x, y, width, height.
    rect: vec4<u32>,
    // Frame width and height, grid width, vec4 slots per pixel in `source`.
    frame: vec4<u32>,
    // x = what the tile shows (KIND_*). For KIND_CONFIDENCE: y = the side of a confidence cell in
    // pixels, z = columns of cells, w = the first slot of the cells' filtered section in `source`.
    kind: vec4<u32>,
    // x = the longest history, frames; y = how much relative difference empties the confidence
    // (0: the frame retraced nothing).
    scale: vec4<f32>,
}

@group(0) @binding(0) var<uniform> tile_params: TileParams;
@group(0) @binding(1) var<storage, read> source: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> grid_out: array<vec4<f32>>;

const KIND_LIGHT: u32 = 0u;
const KIND_DEMODULATED: u32 = 1u;
const KIND_HISTORY: u32 = 2u;
const KIND_VARIANCE: u32 = 3u;
const KIND_RAW: u32 = 4u;
const KIND_CONFIDENCE: u32 = 5u;
// `MAX_INPUT` and `REFLECTANCE_FLOOR` of `gi_denoise.wgsl`.
const LARGEST_INPUT: f32 = 65504.0;
const SMALLEST_REFLECTANCE: f32 = 1e-3;
const LARGEST_FINITE: f32 = 3.4e38;

fn clean(v: vec3<f32>) -> vec3<f32> {
    let ok = (v > vec3<f32>(0.0)) & (v <= vec3<f32>(LARGEST_FINITE));
    return select(vec3<f32>(0.0), min(v, vec3<f32>(LARGEST_INPUT)), ok);
}

@compute @workgroup_size(8, 8)
fn tile(@builtin(global_invocation_id) gid: vec3<u32>) {
    let t = gid.xy;
    let extent = tile_params.rect.zw;
    if t.x >= extent.x || t.y >= extent.y {
        return;
    }
    let frame = tile_params.frame.xy;
    // The frame pixel under the tile pixel's center.
    let p = min((2u * t + vec2<u32>(1u)) * frame / (2u * extent), frame - vec2<u32>(1u));
    let slots = tile_params.frame.w;
    let i = slots * (p.y * frame.x + p.x);
    let v = source[i];
    var pixel = vec4<f32>(v.xyz, 1.0);
    switch tile_params.kind.x {
        case KIND_RAW: {
            pixel = vec4<f32>(clean(v.xyz), 1.0);
        }
        case KIND_DEMODULATED: {
            let reflectance = max(clean(vec3<f32>(v.w, source[i + 2u].zw)), vec3<f32>(SMALLEST_REFLECTANCE));
            pixel = vec4<f32>(clean(v.xyz) / reflectance, 1.0);
        }
        case KIND_HISTORY: {
            let s = clamp((v.w - 1.0) / max(tile_params.scale.x - 1.0, 1.0), 0.0, 1.0);
            pixel = select(vec4<f32>(0.0), vec4<f32>(1.0 - s, s, 0.0, 0.0), v.w > 0.0);
        }
        case KIND_VARIANCE: {
            let l = 0.2126 * v.x + 0.7152 * v.y + 0.0722 * v.z;
            let deviation = clamp(sqrt(max(v.w, 0.0)) / max(l, 1e-6), 0.0, 1.0);
            pixel = vec4<f32>(vec3<f32>(deviation), 0.0);
        }
        case KIND_CONFIDENCE: {
            // `source` is the denoiser's cell buffer: the difference the cell's filter left, as
            // `confidence_at` of `gi_denoise.wgsl` reads it.
            let cell = p / max(tile_params.kind.y, 1u);
            let difference = source[tile_params.kind.w + cell.y * tile_params.kind.z + cell.x].x;
            let trust = 1.0 - clamp(tile_params.scale.y * difference, 0.0, 1.0);
            pixel = vec4<f32>(1.0 - trust, trust, 0.0, 0.0);
        }
        default: {}
    }
    let at = tile_params.rect.xy + t;
    grid_out[at.y * tile_params.frame.z + at.x] = pixel;
}
