// SPDX-License-Identifier: MPL-2.0
// GPU RGBA8/BGRA8 to BT.709 limited-range planar I420 (4:2:0) compute packer for live capture (ADR-15934).
//
// Each invocation processes one 8x2 pixel tile and writes four aligned u32 luma words (two per row),
// one aligned u32 Cb word and one aligned u32 Cr word into a tightly packed Y | U | V storage buffer.
// Integer 16.16 fixed-point coefficients match ITU-R BT.709-6 § 3 studio range (Y 16..=235, C 16..=240)
// bit-for-bit with the CPU reference `regia_media::encode::rgba_to_i420`.

struct Params {
    width: u32,
    height: u32,
    padded_row_words: u32,
    bgra: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

const YR: i32 = 11966;
const YG: i32 = 40254;
const YB: i32 = 4064;
const UR: i32 = -6596;
const UG: i32 = -22189;
const UB: i32 = 28784;
const VR: i32 = 28784;
const VG: i32 = -26145;
const VB: i32 = -2639;
const HALF_Y: i32 = 32768;
const HALF_C: i32 = 131072;

fn unpack_rgb(word: u32, bgra: u32) -> vec3<i32> {
    let c0 = i32(word & 0xffu);
    let c1 = i32((word >> 8u) & 0xffu);
    let c2 = i32((word >> 16u) & 0xffu);
    if bgra != 0u {
        return vec3<i32>(c2, c1, c0);
    }
    return vec3<i32>(c0, c1, c2);
}

fn rgb_to_y(rgb: vec3<i32>) -> u32 {
    let y = 16 + ((YR * rgb.x + YG * rgb.y + YB * rgb.z + HALF_Y) >> 16);
    return u32(clamp(y, 16, 235));
}

fn sum_to_u(sum: vec3<i32>) -> u32 {
    let u = 128 + ((UR * sum.x + UG * sum.y + UB * sum.z + HALF_C) >> 18);
    return u32(clamp(u, 16, 240));
}

fn sum_to_v(sum: vec3<i32>) -> u32 {
    let v = 128 + ((VR * sum.x + VG * sum.y + VB * sum.z + HALF_C) >> 18);
    return u32(clamp(v, 16, 240));
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let tiles_x = params.width >> 3u;
    let tiles_y = params.height >> 1u;
    if gid.x >= tiles_x || gid.y >= tiles_y {
        return;
    }

    let x0 = gid.x << 3u;
    let y0 = gid.y << 1u;
    let row0 = y0 * params.padded_row_words + x0;
    let row1 = (y0 + 1u) * params.padded_row_words + x0;
    let bgra = params.bgra;

    var y_top_lo: u32 = 0u;
    var y_top_hi: u32 = 0u;
    var y_bot_lo: u32 = 0u;
    var y_bot_hi: u32 = 0u;
    var u_word: u32 = 0u;
    var v_word: u32 = 0u;

    for (var b: u32 = 0u; b < 4u; b = b + 1u) {
        let bx = b << 1u;
        let p00 = unpack_rgb(src[row0 + bx], bgra);
        let p10 = unpack_rgb(src[row0 + bx + 1u], bgra);
        let p01 = unpack_rgb(src[row1 + bx], bgra);
        let p11 = unpack_rgb(src[row1 + bx + 1u], bgra);

        let y00 = rgb_to_y(p00);
        let y10 = rgb_to_y(p10);
        let y01 = rgb_to_y(p01);
        let y11 = rgb_to_y(p11);

        if b < 2u {
            let shift = b << 4u;
            y_top_lo = y_top_lo | (y00 << shift) | (y10 << (shift + 8u));
            y_bot_lo = y_bot_lo | (y01 << shift) | (y11 << (shift + 8u));
        } else {
            let shift = (b - 2u) << 4u;
            y_top_hi = y_top_hi | (y00 << shift) | (y10 << (shift + 8u));
            y_bot_hi = y_bot_hi | (y01 << shift) | (y11 << (shift + 8u));
        }

        let sum = p00 + p10 + p01 + p11;
        let cshift = b << 3u;
        u_word = u_word | (sum_to_u(sum) << cshift);
        v_word = v_word | (sum_to_v(sum) << cshift);
    }

    let y_stride_words = params.width >> 2u;
    let y_base0 = y0 * y_stride_words + (gid.x << 1u);
    let y_base1 = (y0 + 1u) * y_stride_words + (gid.x << 1u);
    dst[y_base0] = y_top_lo;
    dst[y_base0 + 1u] = y_top_hi;
    dst[y_base1] = y_bot_lo;
    dst[y_base1 + 1u] = y_bot_hi;

    let y_plane_words = (params.width * params.height) >> 2u;
    let c_plane_words = y_plane_words >> 2u;
    let c_index = gid.y * tiles_x + gid.x;
    dst[y_plane_words + c_index] = u_word;
    dst[y_plane_words + c_plane_words + c_index] = v_word;
}
