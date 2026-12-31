// SPDX-License-Identifier: MPL-2.0
// History confidence from retraced samples, the GPU twin of `src/gi_denoise/confidence.rs`
// (ADR-16976). Appended to a denoiser as one module: `gi_denoise.wgsl`, or the compact one inside
// `restir_gi.wgsl`. The denoiser declares the `cells` buffer and four accessors for its own
// layouts, and its temporal pass reads what these passes leave in `cells`:
//   confidence_grid()         cell side in pixels, columns of cells, rows of cells, filter passes
//                             already run
//   confidence_frame()        frame width and height in pixels
//   confidence_tolerance()    the reprojection's relative depth tolerance and normal cosine
//   previous_guide_at(i)      the previous frame's normal (xyz) and depth (w, 0: no surface)
//
// Schied, Peters, Dachsbacher, "Gradient Estimation for Real-Time Adaptive Temporal Filtering",
// HPG 2018: one sample of the previous frame per cell traced again in the current scene, the
// difference normalized by the larger value and filtered over the sparse grid with
// edge-stopping weights. The maximum in the first pass and the plane-predicted depth test are
// this engine's.
//
// `cells` has three sections of `cols × rows` slots. Section 0 holds the samples, written by
// the source that retraced them: (stored luminance, retraced luminance, pixel x, pixel y), a
// stored value below 0 for a cell without a sample. Init consumes only its own record and
// replaces it with the previous normal and depth. Sections 1 and 2 ping-pong the difference,
// pixel x, sample flag and pixel y. The 24 neighbors now read the compact grid instead of
// gathering guides from scattered full-resolution history pixels on every pass (ADR-17127).
// Entry points, dispatched in order before `temporal`, one invocation per cell:
// confidence_init, then confidence_filter once per pass with `confidence_grid().w` counting
// the passes already run. Everything here reads the previous frame's guide, since the samples and
// the cells belong to the previous frame's screen.

const CONFIDENCE_FINITE_MAX: f32 = 3.4e38;
// A neighbor whose depth differs by more than this part of the pixel's is across an edge
// (`GRADIENT_EDGE` in the denoiser).
const CONFIDENCE_GRADIENT_EDGE: f32 = 0.25;

fn confidence_has_surface(z: f32) -> bool {
    return z > 0.0 && z <= CONFIDENCE_FINITE_MAX;
}

// The 5×5 B3-spline kernel by tap distance.
fn confidence_b3(d: i32) -> f32 {
    return select(select(0.0625, 0.25, d == 1), 0.375, d == 0);
}

fn confidence_cols() -> u32 {
    return u32(confidence_grid().y);
}

fn confidence_rows() -> u32 {
    return u32(confidence_grid().z);
}

// A pixel of cell `cell` to retrace on `frame` (`retrace_pixel` on the CPU): a hash of the cell
// and the frame picks one of the cell's pixels, clamped to the screen. The mixing steps are the
// 32-bit finalizer of MurmurHash3 (Appleby, public domain).
fn confidence_retrace_pixel(cell: vec2<u32>, frame: u32, divisor: u32, size: vec2<u32>) -> vec2<u32> {
    var v = cell.x * 0x9E3779B9u + cell.y * 0x85EBCA6Bu + frame * 0xC2B2AE35u;
    v ^= v >> 16u;
    v *= 0x85EBCA6Bu;
    v ^= v >> 13u;
    v *= 0xC2B2AE35u;
    v ^= v >> 16u;
    let offset = vec2<u32>((v & 0xFFFFu) % divisor, (v >> 16u) % divisor);
    return min(cell * divisor + offset, size - vec2<u32>(1u));
}

// The pixel cell `cell` stands at (xy) and whether it holds a sample (z = 1): the sample's
// pixel, or the cell's center, clamped to the screen, when the cell has no sample on screen.
fn confidence_pixel(cell: vec2<u32>) -> vec3<i32> {
    let size = confidence_frame();
    let s = cells[cell.y * confidence_cols() + cell.x];
    let sampled = s.x >= 0.0 && s.x <= CONFIDENCE_FINITE_MAX && s.z >= 0.0 && s.w >= 0.0
        && s.z < f32(size.x) && s.w < f32(size.y);
    if sampled {
        return vec3<i32>(i32(s.z), i32(s.w), 1);
    }
    let divisor = max(u32(confidence_grid().x), 1u);
    let center = min(cell * divisor + vec2<u32>(divisor / 2u), size - vec2<u32>(1u));
    return vec3<i32>(vec2<i32>(center), 0);
}

fn confidence_index(p: vec2<i32>) -> u32 {
    return u32(p.y) * confidence_frame().x + u32(p.x);
}

// One side's depth difference on the previous frame's guide (x), and whether it counts (y).
fn previous_gradient_side(p: vec2<i32>, d: vec2<i32>, z: f32, sgn: f32) -> vec2<f32> {
    let q = p + d;
    let size = vec2<i32>(confidence_frame());
    if q.x < 0 || q.y < 0 || q.x >= size.x || q.y >= size.y {
        return vec2<f32>(0.0, 0.0);
    }
    let zq = previous_guide_at(confidence_index(q)).w;
    if !confidence_has_surface(zq) || abs(zq - z) > CONFIDENCE_GRADIENT_EDGE * z {
        return vec2<f32>(0.0, 0.0);
    }
    return vec2<f32>(sgn * (zq - z), 1.0);
}

// The smaller of the two sides' differences, or the one that counts, or 0.
fn previous_gradient_pick(a: vec2<f32>, b: vec2<f32>) -> f32 {
    if a.y > 0.0 && b.y > 0.0 {
        return select(b.x, a.x, abs(a.x) <= abs(b.x));
    }
    if a.y > 0.0 {
        return a.x;
    }
    if b.y > 0.0 {
        return b.x;
    }
    return 0.0;
}

// The previous frame's depth gradient, per pixel.
fn previous_depth_gradient(p: vec2<i32>, z: f32) -> vec2<f32> {
    let gx = previous_gradient_pick(
        previous_gradient_side(p, vec2<i32>(1, 0), z, 1.0),
        previous_gradient_side(p, vec2<i32>(-1, 0), z, -1.0),
    );
    let gy = previous_gradient_pick(
        previous_gradient_side(p, vec2<i32>(0, 1), z, 1.0),
        previous_gradient_side(p, vec2<i32>(0, -1), z, -1.0),
    );
    return vec2<f32>(gx, gy);
}

// A luminance that is negative or not finite counts as 0.
fn confidence_clean(v: f32) -> f32 {
    return select(0.0, v, v > 0.0 && v <= CONFIDENCE_FINITE_MAX);
}

// `|retraced − stored| / max(retraced, stored)`: 0 when both are 0, 1 when one is.
fn relative_difference(stored: f32, retraced: f32) -> f32 {
    let a = confidence_clean(stored);
    let b = confidence_clean(retraced);
    let top = max(a, b);
    if top > 0.0 {
        return abs(a - b) / top;
    }
    return 0.0;
}

// Each cell's unfiltered difference into section 1. A cell without a sample starts at 0 and
// takes part in the filter from its center pixel; a cell off every surface takes no part.
@compute @workgroup_size(8, 8)
fn confidence_init(@builtin(global_invocation_id) gid: vec3<u32>) {
    let cols = confidence_cols();
    let rows = confidence_rows();
    if gid.x >= cols || gid.y >= rows {
        return;
    }
    let k = gid.y * cols + gid.x;
    let at = confidence_pixel(gid.xy);
    let guide = previous_guide_at(confidence_index(at.xy));
    var out = vec4<f32>(0.0, f32(at.x), 0.0, f32(at.y));
    if confidence_has_surface(guide.w) {
        if at.z != 0 {
            let s = cells[k];
            out.x = relative_difference(s.x, s.y);
            out.z = 1.0;
        }
    }
    cells[k] = guide;
    cells[cols * rows + k] = out;
}

// One filter pass over the 5×5 cells around each cell, among the cells on the same surface: a
// neighbor counts when its depth is within the reprojection's tolerance of the depth the cell's
// own slope predicts at the neighbor's pixel and its normal is within the reprojection's cosine.
// The first pass takes the largest difference, the others a B3-weighted mean. The largest is what
// lets one sample in a cell follow an edge one pixel wide.
@compute @workgroup_size(8, 8)
fn confidence_filter(@builtin(global_invocation_id) gid: vec3<u32>) {
    let cols = confidence_cols();
    let rows = confidence_rows();
    if gid.x >= cols || gid.y >= rows {
        return;
    }
    let tolerance = confidence_tolerance();
    let count = cols * rows;
    let done = u32(confidence_grid().w);
    let read_base = (1u + (done % 2u)) * count;
    let write_base = (1u + ((done + 1u) % 2u)) * count;
    let k = gid.y * cols + gid.x;
    let own = cells[read_base + k];
    let a = cells[k];
    if !confidence_has_surface(a.w) {
        cells[write_base + k] = own;
        return;
    }
    let grad = previous_depth_gradient(vec2<i32>(own.yw), a.w);
    // The cell's own value always counts (weight 9/64 in a mean).
    var top = own.x;
    var sum = confidence_b3(0) * confidence_b3(0) * own.x;
    var weight = confidence_b3(0) * confidence_b3(0);
    for (var dy = -2; dy <= 2; dy++) {
        for (var dx = -2; dx <= 2; dx++) {
            let q = vec2<i32>(gid.xy) + vec2<i32>(dx, dy);
            if (dx == 0 && dy == 0) || q.x < 0 || q.y < 0 || q.x >= i32(cols) || q.y >= i32(rows) {
                continue;
            }
            let j = u32(q.y) * cols + u32(q.x);
            let b = cells[j];
            if !confidence_has_surface(b.w) {
                continue;
            }
            let other = cells[read_base + j];
            let d = other.yw - own.yw;
            let predicted = a.w + grad.x * d.x + grad.y * d.y;
            let normal_dot = a.x * b.x + a.y * b.y + a.z * b.z;
            if !(abs(b.w - predicted) <= tolerance.x * a.w && normal_dot >= tolerance.y) {
                continue;
            }
            top = max(top, other.x);
            let wt = confidence_b3(abs(dx)) * confidence_b3(abs(dy));
            sum += wt * other.x;
            weight += wt;
        }
    }
    cells[write_base + k] = vec4<f32>(select(sum / weight, top, done == 0u), own.yzw);
}
