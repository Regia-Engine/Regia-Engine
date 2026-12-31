// SPDX-License-Identifier: MPL-2.0
// Runtime BC1 / BC3 / BC4 / BC5 / BC6H encode (ADR-16665).
// One invocation compresses one 4×4. Layouts follow the Khronos Data Format
// Specification (S3TC, RGTC, BPTC mode 11). The CPU reference is `bcn_encode::cpu`.
// Blocks land in `blocks` at a 256-byte row stride so copy_buffer_to_texture can
// consume the buffer unchanged.

struct BcnParams {
    width: u32,
    height: u32,
    blocks_x: u32,
    row_stride_bytes: u32,
    // 1 BC1, 3 BC3, 4 BC4, 5 BC5, 6 BC6H.
    format: u32,
    // Bit 0: bias RGB from −1..1 into 0..1 before an unorm encode (map B normals).
    flags: u32,
    blocks_y: u32,
    words_len: u32,
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> blocks: array<u32>;
@group(0) @binding(2) var<uniform> params: BcnParams;

const BC6_W: array<u32, 16> = array<u32, 16>(
    0u, 4u, 9u, 13u, 17u, 21u, 26u, 30u, 34u, 38u, 43u, 47u, 51u, 55u, 60u, 64u
);

fn put_bits(words: ptr<function, array<u32, 4>>, pos: ptr<function, u32>, value: u32, nbits: u32) {
    var w = *words;
    for (var i = 0u; i < nbits; i = i + 1u) {
        let p = *pos + i;
        let bit = (value >> i) & 1u;
        let wi = p >> 5u;
        let sh = p & 31u;
        w[wi] = w[wi] | (bit << sh);
    }
    *words = w;
    *pos = *pos + nbits;
}

fn load_texel(x: u32, y: u32) -> vec4<f32> {
    let xx = min(x, params.width - 1u);
    let yy = min(y, params.height - 1u);
    var c = textureLoad(src_tex, vec2<i32>(i32(xx), i32(yy)), 0);
    if (params.format == 6u) {
        return vec4<f32>(clamp(c.xyz, vec3<f32>(0.0), vec3<f32>(65504.0)), 1.0);
    }
    if ((params.flags & 1u) != 0u) {
        c = vec4<f32>(c.xyz * 0.5 + 0.5, c.w);
    }
    return clamp(c, vec4<f32>(0.0), vec4<f32>(1.0));
}

fn q8(v: f32) -> u32 {
    return u32(clamp(v, 0.0, 1.0) * 255.0 + 0.5);
}

fn expand5(q: u32) -> u32 {
    return (q << 3u) | (q >> 2u);
}

fn expand6(q: u32) -> u32 {
    return (q << 2u) | (q >> 4u);
}

fn nearest5(c: u32) -> u32 {
    var best = 0u;
    var best_d = 1000u;
    for (var q = 0u; q < 32u; q = q + 1u) {
        let d = abs(i32(expand5(q)) - i32(c));
        if (u32(d) < best_d) {
            best_d = u32(d);
            best = q;
        }
    }
    return best;
}

fn nearest6(c: u32) -> u32 {
    var best = 0u;
    var best_d = 1000u;
    for (var q = 0u; q < 64u; q = q + 1u) {
        let d = abs(i32(expand6(q)) - i32(c));
        if (u32(d) < best_d) {
            best_d = u32(d);
            best = q;
        }
    }
    return best;
}

fn pack565(r: u32, g: u32, b: u32) -> u32 {
    return (nearest5(r) << 11u) | (nearest6(g) << 5u) | nearest5(b);
}

fn rgb565(c: u32) -> vec3<u32> {
    let r = c >> 11u;
    let g = (c >> 5u) & 63u;
    let b = c & 31u;
    return vec3<u32>(expand5(r), expand6(g), expand5(b));
}

fn order_opaque(c0_in: u32, c1_in: u32) -> vec2<u32> {
    var c0 = c0_in;
    var c1 = c1_in;
    if (c0 < c1) {
        let s = c0;
        c0 = c1;
        c1 = s;
    }
    if (c0 == c1) {
        if (c0 < 65535u) {
            c0 = c0 + 1u;
        } else {
            c1 = c1 - 1u;
        }
    }
    return vec2<u32>(c0, c1);
}

fn pal4(c0: u32, c1: u32, k: u32) -> vec3<u32> {
    let e0 = rgb565(c0);
    let e1 = rgb565(c1);
    var w0 = 1u;
    var w1 = 0u;
    var d = 1u;
    if (k == 1u) {
        w0 = 0u;
        w1 = 1u;
        d = 1u;
    } else if (k == 2u) {
        w0 = 2u;
        w1 = 1u;
        d = 3u;
    } else if (k == 3u) {
        w0 = 1u;
        w1 = 2u;
        d = 3u;
    }
    return vec3<u32>((w0 * e0.x + w1 * e1.x) / d, (w0 * e0.y + w1 * e1.y) / d, (w0 * e0.z + w1 * e1.z) / d);
}

fn sse_bc1(pix: array<vec3<u32>, 16>, c0: u32, c1: u32) -> vec2<u32> {
    var bits = 0u;
    var err = 0u;
    for (var i = 0u; i < 16u; i = i + 1u) {
        var best = 0u;
        var best_e = 0xFFFFFFFFu;
        let p = pix[i];
        for (var k = 0u; k < 4u; k = k + 1u) {
            let col = pal4(c0, c1, k);
            let dr = i32(p.x) - i32(col.x);
            let dg = i32(p.y) - i32(col.y);
            let db = i32(p.z) - i32(col.z);
            let e = u32(dr * dr + dg * dg + db * db);
            if (e < best_e) {
                best_e = e;
                best = k;
            }
        }
        bits = bits | (best << (2u * i));
        err = err + best_e;
    }
    return vec2<u32>(err, bits);
}

fn inset_end(lo: u32, hi: u32) -> vec2<u32> {
    let range = i32(hi) - i32(lo);
    let d = range / 16;
    let a = clamp(i32(lo) + d, 0, 255);
    let b = clamp(i32(hi) - d, 0, 255);
    if (a <= b) {
        return vec2<u32>(u32(a), u32(b));
    }
    return vec2<u32>(lo, hi);
}

// One-hot mask of the widest channel; the first wins a tie.
fn widest_axis(range: vec3<f32>) -> vec3<f32> {
    if (range.x >= range.y && range.x >= range.z) {
        return vec3<f32>(1.0, 0.0, 0.0);
    }
    if (range.y >= range.z) {
        return vec3<f32>(0.0, 1.0, 0.0);
    }
    return vec3<f32>(0.0, 0.0, 1.0);
}

// Which channels fall while the block's widest channel rises: the sign of each channel's covariance
// with it. Integers, so the result is exactly the CPU reference's.
fn opposed_channels(pix: array<vec3<u32>, 16>, lo: vec3<u32>, hi: vec3<u32>) -> vec3<bool> {
    let axis = vec3<i32>(widest_axis(vec3<f32>(hi - lo)));
    var sum = vec3<i32>(0);
    var product = vec3<i32>(0);
    for (var i = 0u; i < 16u; i = i + 1u) {
        let p = vec3<i32>(pix[i]);
        sum = sum + p;
        product = product + p * dot(p, axis);
    }
    return (16 * product - sum * dot(sum, axis)) < vec3<i32>(0);
}

fn encode_bc1(pix: array<vec3<u32>, 16>) -> array<u32, 2> {
    var lo = vec3<u32>(255u, 255u, 255u);
    var hi = vec3<u32>(0u, 0u, 0u);
    for (var i = 0u; i < 16u; i = i + 1u) {
        lo = min(lo, pix[i]);
        hi = max(hi, pix[i]);
    }
    let rx = inset_end(lo.x, hi.x);
    let ry = inset_end(lo.y, hi.y);
    let rz = inset_end(lo.z, hi.z);
    let inset_lo = vec3<u32>(rx.x, ry.x, rz.x);
    let inset_hi = vec3<u32>(rx.y, ry.y, rz.y);
    // The bounding box has four diagonals: the first two attempts run along the one where every channel
    // rises together, the last two along the one the texels follow, when that is another.
    let opposed = opposed_channels(pix, lo, hi);
    let attempts = select(2u, 4u, any(opposed));
    var best_err = 0xFFFFFFFFu;
    var best_c0 = 1u;
    var best_c1 = 0u;
    var best_bits = 0u;
    for (var attempt = 0u; attempt < attempts; attempt = attempt + 1u) {
        var a = lo;
        var b = hi;
        if ((attempt & 1u) == 1u) {
            a = inset_lo;
            b = inset_hi;
        }
        if (attempt >= 2u) {
            let rising = a;
            a = select(rising, b, opposed);
            b = select(b, rising, opposed);
        }
        let packed = order_opaque(pack565(a.x, a.y, a.z), pack565(b.x, b.y, b.z));
        let scored = sse_bc1(pix, packed.x, packed.y);
        if (scored.x < best_err) {
            best_err = scored.x;
            best_c0 = packed.x;
            best_c1 = packed.y;
            best_bits = scored.y;
        }
    }
    var words = array<u32, 4>(0u, 0u, 0u, 0u);
    var pos = 0u;
    put_bits(&words, &pos, best_c0, 16u);
    put_bits(&words, &pos, best_c1, 16u);
    put_bits(&words, &pos, best_bits, 32u);
    return array<u32, 2>(words[0], words[1]);
}

fn bc4_pal(a0: u32, a1: u32, k: u32) -> u32 {
    if (k == 0u) {
        return a0;
    }
    if (k == 1u) {
        return a1;
    }
    if (a0 > a1) {
        return ((8u - k) * a0 + (k - 1u) * a1) / 7u;
    }
    if (k < 6u) {
        return ((6u - k) * a0 + (k - 1u) * a1) / 5u;
    }
    if (k == 6u) {
        return 0u;
    }
    return 255u;
}

fn encode_bc4(ch: array<u32, 16>) -> array<u32, 2> {
    var lo = 255u;
    var hi = 0u;
    for (var i = 0u; i < 16u; i = i + 1u) {
        lo = min(lo, ch[i]);
        hi = max(hi, ch[i]);
    }
    var a0 = lo;
    var a1 = lo;
    if (hi > lo) {
        a0 = hi;
        a1 = lo;
    }
    var bits_lo = 0u;
    var bits_hi = 0u;
    for (var i = 0u; i < 16u; i = i + 1u) {
        var best = 0u;
        var best_e = 1000u;
        for (var k = 0u; k < 8u; k = k + 1u) {
            let p = bc4_pal(a0, a1, k);
            let e = abs(i32(p) - i32(ch[i]));
            if (u32(e) < best_e) {
                best_e = u32(e);
                best = k;
            }
        }
        let at = 3u * i;
        if (at < 32u) {
            bits_lo = bits_lo | (best << at);
            if (at + 3u > 32u) {
                bits_hi = bits_hi | (best >> (32u - at));
            }
        } else {
            bits_hi = bits_hi | (best << (at - 32u));
        }
    }
    // Bytes: a0, a1, then 6 index bytes. Word 0 holds a0, a1 and the first 16 index bits.
    let word0 = a0 | (a1 << 8u) | ((bits_lo & 0xFFFFu) << 16u);
    let word1 = (bits_lo >> 16u) | (bits_hi << 16u);
    return array<u32, 2>(word0, word1);
}

// `pack2x16float` and `unpack2x16float` need naga's optional SHADER_FLOAT16_IN_FLOAT32 capability,
// so the half-float conversions are written out.
// The IEEE half of `v`, rounded to nearest even. Above 65504 clamps; NaN and negatives store 0.
fn f16_bits(v: f32) -> u32 {
    let x = min(select(0.0, v, v > 0.0), 65504.0);
    if (x < 6.103515625e-5) {
        // Subnormal: a multiple of 2^-24 (1024 is the smallest normal, which is also exact).
        return u32(round(x * 16777216.0));
    }
    let b = bitcast<u32>(x);
    let m = b & 0x7fffffu;
    var h = ((((b >> 23u) & 255u) - 112u) << 10u) | (m >> 13u);
    let rest = m & 0x1fffu;
    if (rest > 0x1000u || (rest == 0x1000u && (h & 1u) == 1u)) {
        h = h + 1u;
    }
    return h;
}

// The value of a finite, non-negative half. BC6H endpoints never reach the infinity exponent.
fn f16_to_f32(bits: u32) -> f32 {
    let e = (bits >> 10u) & 31u;
    let m = f32(bits & 1023u);
    if (e == 0u) {
        return m * (1.0 / 16777216.0);
    }
    return ldexp(1.0 + m / 1024.0, i32(e) - 15);
}

fn unquantize10(q: u32) -> u32 {
    if (q == 0u) {
        return 0u;
    }
    if (q >= 1023u) {
        return 65535u;
    }
    return ((q << 16u) + 0x8000u) >> 10u;
}

fn quantize10(want: u32) -> u32 {
    let guess = i32(round(f32(want) / 64.0 - 0.5));
    var best = 0u;
    var best_d = 1000000u;
    for (var k: i32 = -1; k <= 1; k = k + 1) {
        let q = u32(clamp(guess + k, 0, 1023));
        let d = abs(i32(unquantize10(q)) - i32(want));
        if (u32(d) < best_d) {
            best_d = u32(d);
            best = q;
        }
    }
    return best;
}

// A half-float bit pattern on the 16-bit scale the endpoints interpolate on. The decoder
// finishes an unsigned value with `(v * 31) >> 6`; this is the middle of the range it maps to `h`.
fn bc6_scale(h: u32) -> u32 {
    return (h * 64u + 32u) / 31u;
}

fn bc6_endpoint(v: f32) -> u32 {
    return quantize10(bc6_scale(f16_bits(v)));
}

fn bc6_f32(u0: u32, u1: u32, index: u32) -> f32 {
    let wt = BC6_W[index];
    let h = (((u0 * (64u - wt) + u1 * wt + 32u) >> 6u) * 31u) >> 6u;
    return f16_to_f32(h);
}

struct Bc6Fit {
    q0: vec3<u32>,
    q1: vec3<u32>,
    idx: array<u32, 16>,
    err: f32,
}

fn bc6_fit(rgb: array<vec3<f32>, 16>, a: vec3<f32>, b: vec3<f32>) -> Bc6Fit {
    var fit: Bc6Fit;
    fit.q0 = vec3<u32>(bc6_endpoint(a.x), bc6_endpoint(a.y), bc6_endpoint(a.z));
    fit.q1 = vec3<u32>(bc6_endpoint(b.x), bc6_endpoint(b.y), bc6_endpoint(b.z));
    let u0 = vec3<u32>(unquantize10(fit.q0.x), unquantize10(fit.q0.y), unquantize10(fit.q0.z));
    let u1 = vec3<u32>(unquantize10(fit.q1.x), unquantize10(fit.q1.y), unquantize10(fit.q1.z));
    fit.err = 0.0;
    for (var i = 0u; i < 16u; i = i + 1u) {
        var best = 0u;
        var best_e = 1e30;
        for (var k = 0u; k < 16u; k = k + 1u) {
            let pr = bc6_f32(u0.x, u1.x, k) - rgb[i].x;
            let pg = bc6_f32(u0.y, u1.y, k) - rgb[i].y;
            let pb = bc6_f32(u0.z, u1.z, k) - rgb[i].z;
            let e = pr * pr + pg * pg + pb * pb;
            if (e < best_e) {
                best_e = e;
                best = k;
            }
        }
        fit.idx[i] = best;
        fit.err = fit.err + best_e;
    }
    return fit;
}

// `opposed_channels` for the HDR texels.
fn opposed_hdr(rgb: array<vec3<f32>, 16>, lo: vec3<f32>, hi: vec3<f32>) -> vec3<bool> {
    let axis = widest_axis(hi - lo);
    var mean = vec3<f32>(0.0);
    for (var i = 0u; i < 16u; i = i + 1u) {
        mean = mean + rgb[i] / 16.0;
    }
    var covariance = vec3<f32>(0.0);
    for (var i = 0u; i < 16u; i = i + 1u) {
        let d = rgb[i] - mean;
        covariance = covariance + d * dot(d, axis);
    }
    return covariance < vec3<f32>(0.0);
}

fn encode_bc6(rgb: array<vec3<f32>, 16>) -> array<u32, 4> {
    var lo = vec3<f32>(65504.0, 65504.0, 65504.0);
    var hi = vec3<f32>(0.0, 0.0, 0.0);
    for (var i = 0u; i < 16u; i = i + 1u) {
        lo = min(lo, rgb[i]);
        hi = max(hi, rgb[i]);
    }
    var fit = bc6_fit(rgb, lo, hi);
    let opposed = opposed_hdr(rgb, lo, hi);
    if (any(opposed)) {
        let turned = bc6_fit(rgb, select(lo, hi, opposed), select(hi, lo, opposed));
        if (turned.err < fit.err) {
            fit = turned;
        }
    }
    var q0 = fit.q0;
    var q1 = fit.q1;
    var idx = fit.idx;
    // Texel 0 is stored in 3 bits (the top bit is implied 0). Swap endpoints so it lands in 0..7.
    if (idx[0] >= 8u) {
        let s = q0;
        q0 = q1;
        q1 = s;
        for (var i = 0u; i < 16u; i = i + 1u) {
            idx[i] = 15u - idx[i];
        }
    }
    var words = array<u32, 4>(0u, 0u, 0u, 0u);
    var pos = 0u;
    put_bits(&words, &pos, 0x3u, 5u);
    put_bits(&words, &pos, q0.x, 10u);
    put_bits(&words, &pos, q0.y, 10u);
    put_bits(&words, &pos, q0.z, 10u);
    put_bits(&words, &pos, q1.x, 10u);
    put_bits(&words, &pos, q1.y, 10u);
    put_bits(&words, &pos, q1.z, 10u);
    put_bits(&words, &pos, idx[0], 3u);
    for (var i = 1u; i < 16u; i = i + 1u) {
        put_bits(&words, &pos, idx[i], 4u);
    }
    return words;
}

fn block_bytes() -> u32 {
    if (params.format == 1u || params.format == 4u) {
        return 8u;
    }
    return 16u;
}

@compute @workgroup_size(8, 8, 1)
fn cs_bcn(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= params.blocks_x || gid.y >= params.blocks_y) {
        return;
    }
    var rgb8 = array<vec3<u32>, 16>(
        vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u),
        vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u),
        vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u),
        vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u), vec3<u32>(0u)
    );
    var alpha = array<u32, 16>(0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
    var red = array<u32, 16>(0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
    var green = array<u32, 16>(0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
    var hdr = array<vec3<f32>, 16>(
        vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0),
        vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0),
        vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0),
        vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0)
    );
    for (var py = 0u; py < 4u; py = py + 1u) {
        for (var px = 0u; px < 4u; px = px + 1u) {
            let c = load_texel(gid.x * 4u + px, gid.y * 4u + py);
            let i = py * 4u + px;
            if (params.format == 6u) {
                hdr[i] = clamp(c.xyz, vec3<f32>(0.0), vec3<f32>(65504.0));
            } else {
                // load_texel clamped unorm formats to 0..1. BC6H above rereads the raw range.
                rgb8[i] = vec3<u32>(q8(c.x), q8(c.y), q8(c.z));
                alpha[i] = q8(c.w);
                red[i] = q8(c.x);
                green[i] = q8(c.y);
            }
        }
    }
    var words = array<u32, 4>(0u, 0u, 0u, 0u);
    var nwords = 4u;
    if (params.format == 1u) {
        let w = encode_bc1(rgb8);
        words[0] = w[0];
        words[1] = w[1];
        nwords = 2u;
    } else if (params.format == 3u) {
        let a = encode_bc4(alpha);
        let c = encode_bc1(rgb8);
        words[0] = a[0];
        words[1] = a[1];
        words[2] = c[0];
        words[3] = c[1];
    } else if (params.format == 4u) {
        let w = encode_bc4(red);
        words[0] = w[0];
        words[1] = w[1];
        nwords = 2u;
    } else if (params.format == 5u) {
        let r = encode_bc4(red);
        let g = encode_bc4(green);
        words[0] = r[0];
        words[1] = r[1];
        words[2] = g[0];
        words[3] = g[1];
    } else if (params.format == 6u) {
        words = encode_bc6(hdr);
    }
    let byte_off = gid.y * params.row_stride_bytes + gid.x * block_bytes();
    let word = byte_off >> 2u;
    for (var i = 0u; i < nwords; i = i + 1u) {
        let at = word + i;
        if (at < params.words_len) {
            blocks[at] = words[i];
        }
    }
}
