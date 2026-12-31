// SPDX-License-Identifier: MPL-2.0
// One texture effect pass over an image of four unorm16 channels (ADR-16020). Every step is integer
// arithmetic, so `cpu.rs` computes the same values.

struct EffectParams {
    width: u32,
    height: u32,
    // 0 invert, 1 levels, 2 channels, 3 blur along x, 4 blur along y.
    kind: u32,
    // Blur: taps on each side of the texel.
    radius: u32,
    // Invert and levels: 1 for each channel the effect changes. Channels: per output channel the
    // input channel 0..3, 4 for luma, 5 for a constant. Blur: x is 1 to wrap at the edges.
    select: vec4<u32>,
    // Levels: in black, in white, out black, out white. Channels: the constants.
    values: vec4<u32>,
}

@group(0) @binding(0) var<uniform> params: EffectParams;
// Two words per texel: R | G << 16, B | A << 16.
@group(0) @binding(1) var<storage, read> source: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read_write> result: array<vec2<u32>>;

const WORKGROUP_THREADS: u32 = 64u;

fn load(index: u32) -> vec4<u32> {
    let words = source[index];
    return vec4<u32>(words.x & 65535u, words.x >> 16u, words.y & 65535u, words.y >> 16u);
}

fn level(value: u32) -> u32 {
    let in_black = params.values.x;
    let in_white = params.values.y;
    let out_black = params.values.z;
    let out_white = params.values.w;
    let range = in_white - in_black;
    let offset = clamp(value, in_black, in_white) - in_black;
    // At most 65535 * 65535 + 32767, which fits in 32 bits.
    if out_white >= out_black {
        return out_black + (offset * (out_white - out_black) + range / 2u) / range;
    }
    return out_black - (offset * (out_black - out_white) + range / 2u) / range;
}

fn pick(texel: vec4<u32>, channel: u32) -> u32 {
    let source_channel = params.select[channel];
    if source_channel < 4u {
        return texel[source_channel];
    }
    if source_channel == 4u {
        // Rec. 709 luma in ten-thousandths.
        return (2126u * texel.r + 7152u * texel.g + 722u * texel.b + 5000u) / 10000u;
    }
    return params.values[channel];
}

// The coordinate of blur tap `tap` around `position`, with the edge rule applied.
fn neighbor(position: u32, length: u32, tap: u32) -> u32 {
    let moved = i32(position + tap) - i32(params.radius);
    if params.select.x == 1u {
        let size = i32(length);
        return u32(((moved % size) + size) % size);
    }
    return u32(clamp(moved, 0, i32(length) - 1));
}

fn blur(index: u32) -> vec4<u32> {
    let x = index % params.width;
    let y = index / params.width;
    let taps = 2u * params.radius + 1u;
    var sum = vec4<u32>(0u);
    for (var tap = 0u; tap < taps; tap += 1u) {
        if params.kind == 3u {
            sum += load(y * params.width + neighbor(x, params.width, tap));
        } else {
            sum += load(neighbor(y, params.height, tap) * params.width + x);
        }
    }
    return (sum + taps / 2u) / taps;
}

@compute @workgroup_size(WORKGROUP_THREADS)
fn run_effect(@builtin(global_invocation_id) id: vec3<u32>, @builtin(num_workgroups) groups: vec3<u32>) {
    let index = id.x + id.y * groups.x * WORKGROUP_THREADS;
    if index >= params.width * params.height {
        return;
    }
    var texel = load(index);
    switch params.kind {
        case 0u: {
            texel = select(texel, 65535u - texel, params.select == vec4<u32>(1u));
        }
        case 1u: {
            let mapped = vec4<u32>(level(texel.r), level(texel.g), level(texel.b), level(texel.a));
            texel = select(texel, mapped, params.select == vec4<u32>(1u));
        }
        case 2u: {
            texel = vec4<u32>(pick(texel, 0u), pick(texel, 1u), pick(texel, 2u), pick(texel, 3u));
        }
        default: {
            texel = blur(index);
        }
    }
    result[index] = vec2<u32>(texel.r | (texel.g << 16u), texel.b | (texel.a << 16u));
}
