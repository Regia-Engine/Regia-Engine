// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from storytold/texturecraft @ 8d5f47c709968382cc99a07f168f26ec5fb6a6a9 (MIT OR Apache-2.0),
// crates/render/src/shaders/export_orm.wgsl (https://github.com/storytold/texturecraft); used here
// under the MIT licence.
//
// Copyright (c) 2026 ArtCraft Team and the TextureCraft contributors
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//
// Regia Engine changes: the sources are whole images of four unorm16 channels, not a tile table;
// any output channel reads any channel of up to four images; the rounding is integer, so the CPU
// path gives the same bytes; the output is one RGBA8 word per texel, optionally sRGB encoded.

struct PackParams {
    width: u32,
    height: u32,
    // 1: encode R, G and B with the sRGB curve.
    srgb: u32,
    pad: u32,
    // Per output channel: source image 0..3, or 4 for a constant.
    image: vec4<u32>,
    // Per output channel: the source's channel 0..3, or the constant's byte.
    channel: vec4<u32>,
    // Per output channel: 1 stores 255 - v.
    invert: vec4<u32>,
    // Element i: the smallest linear unorm16 value whose sRGB byte is at least i.
    thresholds: array<vec4<u32>, 64>,
}

@group(0) @binding(0) var<uniform> params: PackParams;
// Two words per texel: R | G << 16, B | A << 16.
@group(0) @binding(1) var<storage, read> image_0: array<vec2<u32>>;
@group(0) @binding(2) var<storage, read> image_1: array<vec2<u32>>;
@group(0) @binding(3) var<storage, read> image_2: array<vec2<u32>>;
@group(0) @binding(4) var<storage, read> image_3: array<vec2<u32>>;
@group(0) @binding(5) var<storage, read_write> rgba8: array<u32>;

const WORKGROUP_THREADS: u32 = 64u;
const CONSTANT: u32 = 4u;

fn texel(image: u32, index: u32) -> vec2<u32> {
    switch image {
        case 0u: { return image_0[index]; }
        case 1u: { return image_1[index]; }
        case 2u: { return image_2[index]; }
        default: { return image_3[index]; }
    }
}

// Equal to `(value + 128) / 257` for every unorm16 value, without a division: an Intel Vulkan
// driver returns wrong quotients for that constant divisor here.
fn linear_byte(value: u32) -> u32 {
    return (value * 255u + 32895u) >> 16u;
}

// The last threshold at or below the value, by bisection.
fn srgb_byte(value: u32) -> u32 {
    var low = 0u;
    var high = 255u;
    while low < high {
        let middle = (low + high + 1u) / 2u;
        if params.thresholds[middle / 4u][middle % 4u] <= value {
            low = middle;
        } else {
            high = middle - 1u;
        }
    }
    return low;
}

fn output_byte(index: u32, out_channel: u32) -> u32 {
    let image = params.image[out_channel];
    let channel = params.channel[out_channel];
    if image == CONSTANT {
        return channel;
    }
    let words = texel(image, index);
    let value = (words[channel / 2u] >> ((channel % 2u) * 16u)) & 65535u;
    var byte = 0u;
    if params.srgb == 1u && out_channel < 3u {
        byte = srgb_byte(value);
    } else {
        byte = linear_byte(value);
    }
    return select(byte, 255u - byte, params.invert[out_channel] == 1u);
}

@compute @workgroup_size(WORKGROUP_THREADS)
fn pack(@builtin(global_invocation_id) id: vec3<u32>, @builtin(num_workgroups) groups: vec3<u32>) {
    let index = id.x + id.y * groups.x * WORKGROUP_THREADS;
    if index >= params.width * params.height {
        return;
    }
    rgba8[index] = output_byte(index, 0u) | (output_byte(index, 1u) << 8u) | (output_byte(index, 2u) << 16u)
        | (output_byte(index, 3u) << 24u);
}
