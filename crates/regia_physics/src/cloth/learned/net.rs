// SPDX-License-Identifier: MPL-2.0
//! The learned cloth optimizer network (spec 55 § 11.4): 113,574 parameters, width 96, one
//! message-passing block.
//!
//! Per solver iteration the network reads, for every vertex, the gradient of the incremental
//! potential, the previous gradient and the previous update (nine soft-clipped channels), and
//! returns a bounded step direction per vertex plus one log-scale increment per axis for the
//! whole garment. This module holds:
//!
//! - [`NetGraph`]: the mesh graph of the neighbor mean (triangle edges and stitches) in
//!   compressed rows;
//! - [`forward_reference`]: the CPU `f64` forward pass that the GPU path is tested against;
//! - [`NET_SHADERS`]: the WGSL sources of the forward pass and of the solver loop around it, and
//!   [`f16_shader_variant`], which derives the half-precision matmul variant of a source;
//! - `gpu::GpuNet` (feature `cloth-gpu`): the wgpu compute forward pass.
//!
//! The GPU path keeps every per-vertex intermediate in storage rows: the WGSL holds no
//! function-local array. Reductions that cross vertices (gradient scale, neighbor mean, global
//! mean) run on integers, so the result does not depend on the order in which invocations land.

use glam::DVec3;

use super::weights::{
    ClothNetPrecision, ClothNetWeights, NET_HIDDEN_DIM, NET_INPUT_DIM, NET_MLP_DIM, NET_OUTPUT_DIM,
    T_BLOCK_MLP_0_BIAS, T_BLOCK_MLP_0_WEIGHT, T_BLOCK_MLP_2_BIAS, T_BLOCK_MLP_2_WEIGHT,
    T_BLOCK_MSG_PROJ_BIAS, T_BLOCK_MSG_PROJ_WEIGHT, T_BLOCK_NORM1_BIAS, T_BLOCK_NORM1_WEIGHT,
    T_BLOCK_NORM2_BIAS, T_BLOCK_NORM2_WEIGHT, T_DIRECTION_HEAD_0_BIAS, T_DIRECTION_HEAD_0_WEIGHT,
    T_DIRECTION_HEAD_2_BIAS, T_DIRECTION_HEAD_2_WEIGHT, T_INPUT_ENCODER_0_BIAS, T_INPUT_ENCODER_0_WEIGHT,
    T_INPUT_ENCODER_2_BIAS, T_INPUT_ENCODER_2_WEIGHT, T_OUTPUT_NORM_BIAS, T_OUTPUT_NORM_WEIGHT,
    T_SCALE_HEAD_0_BIAS, T_SCALE_HEAD_0_WEIGHT, T_SCALE_HEAD_2_BIAS, T_SCALE_HEAD_2_WEIGHT, round_to_f16,
};
use super::{LearnedEnergyError, LearnedEnergyMesh, MAX_LEARNED_VERTICES};

/// WGSL sources of the network forward pass and of the solver loop around it, as
/// `(file name, source)`. The first four files are the forward pass; the rest are the substep
/// start, proposal, accept and finish stages of [`super::solver`].
pub const NET_SHADERS: &[(&str, &str)] = &[
    ("net-rms.wgsl", include_str!("shaders/net-rms.wgsl")),
    ("net-encode.wgsl", include_str!("shaders/net-encode.wgsl")),
    ("net-block.wgsl", include_str!("shaders/net-block.wgsl")),
    ("net-scale.wgsl", include_str!("shaders/net-scale.wgsl")),
    ("net-begin.wgsl", include_str!("shaders/net-begin.wgsl")),
    ("net-step.wgsl", include_str!("shaders/net-step.wgsl")),
    ("net-accept.wgsl", include_str!("shaders/net-accept.wgsl")),
    ("net-finish.wgsl", include_str!("shaders/net-finish.wgsl")),
];

/// Files of [`NET_SHADERS`] that multiply by network weights and so have a half-precision variant.
pub const NET_F16_SHADERS: [&str; 3] = ["net-encode.wgsl", "net-block.wgsl", "net-scale.wgsl"];

/// Floats in one vertex's scratch row on the GPU: 96 for the current normalized vector and 384
/// for the hidden layer of the MLP.
pub const NET_SCRATCH_STRIDE: usize = NET_HIDDEN_DIM + NET_MLP_DIM;

/// Word count of the shared `net_state` buffer (`array<atomic<u32>>`).
pub const NET_STATE_WORDS: usize = 416;
/// `net_state` word: fault and clamp flags raised so far in the current substep.
pub const NS_FLAGS_STICKY: usize = 0;
/// `net_state` word: substeps that ended in a non-finite fault since the solver was created.
pub const NS_NAN_FAULTS: usize = 1;
/// `net_state` word: substeps that ended in an explosion fault since the solver was created.
pub const NS_EXPLOSION_FAULTS: usize = 2;
/// `net_state` word: substep counter.
pub const NS_STEPS: usize = 3;
/// `net_state` word: flags raised by the current iteration.
pub const NS_FLAGS_ITER: usize = 4;
/// `net_state` word: bit pattern of the largest absolute free-vertex gradient component.
pub const NS_GMAX_BITS: usize = 5;
/// `net_state` word: low half of the Q31.32 sum of squared scaled gradients.
pub const NS_RMS_SUM_LO: usize = 6;
/// `net_state` word: high half of the Q31.32 sum of squared scaled gradients.
pub const NS_RMS_SUM_HI: usize = 7;
/// `net_state` word: bit pattern of the gradient scale (with epsilon).
pub const NS_RMS_BITS: usize = 8;
/// `net_state` words (3): bit patterns of the candidate log scale per axis.
pub const NS_LOG_SCALE: usize = 9;
/// `net_state` words (3): bit patterns of the committed log scale per axis.
pub const NS_PREV_LOG_SCALE: usize = 12;
/// `net_state` word: bit pattern of the gradient residual (without epsilon).
pub const NS_RESIDUAL_BITS: usize = 15;
/// `net_state` word: iterations finished in the current substep.
pub const NS_ITERATION: usize = 16;
/// `net_state` words (3): bit patterns of the last log-scale increment per axis.
pub const NS_INCREMENT: usize = 17;
/// `net_state` word: the sticky flags of the last finished substep.
pub const NS_LAST_FLAGS: usize = 20;
/// `net_state` words (96): bit patterns of the global mean of the output features.
pub const NS_HMEAN: usize = 32;
/// `net_state` words (96): bit patterns of the hidden layer of the scale head.
pub const NS_SCALE_HIDDEN: usize = 128;
/// `net_state` words (192): Q31.32 `(lo, hi)` sums of the output features per channel.
pub const NS_HSUM: usize = 224;

/// Name and value of every `NS_*` constant the WGSL sources may declare, for the consistency test.
pub const NET_STATE_LAYOUT: [(&str, usize); 19] = [
    ("NS_FLAGS_STICKY", NS_FLAGS_STICKY),
    ("NS_NAN_FAULTS", NS_NAN_FAULTS),
    ("NS_EXPLOSION_FAULTS", NS_EXPLOSION_FAULTS),
    ("NS_STEPS", NS_STEPS),
    ("NS_FLAGS_ITER", NS_FLAGS_ITER),
    ("NS_GMAX_BITS", NS_GMAX_BITS),
    ("NS_RMS_SUM_LO", NS_RMS_SUM_LO),
    ("NS_RMS_SUM_HI", NS_RMS_SUM_HI),
    ("NS_RMS_BITS", NS_RMS_BITS),
    ("NS_LOG_SCALE", NS_LOG_SCALE),
    ("NS_PREV_LOG_SCALE", NS_PREV_LOG_SCALE),
    ("NS_RESIDUAL_BITS", NS_RESIDUAL_BITS),
    ("NS_ITERATION", NS_ITERATION),
    ("NS_INCREMENT", NS_INCREMENT),
    ("NS_LAST_FLAGS", NS_LAST_FLAGS),
    ("NS_HMEAN", NS_HMEAN),
    ("NS_SCALE_HIDDEN", NS_SCALE_HIDDEN),
    ("NS_HSUM", NS_HSUM),
    ("NS_WORDS", NET_STATE_WORDS),
];

const _: () = assert!(NS_HSUM + 2 * NET_HIDDEN_DIM == NET_STATE_WORDS);
const _: () = assert!(NS_SCALE_HIDDEN + NET_HIDDEN_DIM == NS_HSUM);
const _: () = assert!(NS_HMEAN + NET_HIDDEN_DIM == NS_SCALE_HIDDEN);

/// Uniform block shared by every network and solver shader (WGSL `NetParams`, 80 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuNetParams {
    /// Vertex count, free (unpinned) vertex count, guard triangle count, iterations per substep.
    pub counts: [u32; 4],
    /// `dt`, velocity damping factor `exp(-damping * dt)`, gradient-scale epsilon, LayerNorm epsilon.
    pub scalars0: [f32; 4],
    /// Log-scale floor, log-scale cap, truncation radius, refresh radius.
    pub scalars1: [f32; 4],
    /// Largest displacement per substep, largest edge stretch ratio, truncation switch (0 or 1), unused.
    pub scalars2: [f32; 4],
    /// Log scale at the start of each substep per axis; the fourth lane is unused.
    pub log_scale_init: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuNetParams>() == 80);

/// Optimizer history of one vertex (WGSL `NetHistory`, 32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuNetHistory {
    /// Gradient of the last accepted iteration (pinned vertices zero); the fourth lane is unused.
    pub prev_grad: [f32; 4],
    /// Update of the last accepted iteration before truncation; the fourth lane is unused.
    pub prev_update: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuNetHistory>() == 32);

/// Derives the half-precision variant of a weight-multiplying shader of [`NET_SHADERS`]: the
/// weight buffer becomes `array<f16>` and every matmul input is rounded through `f16`, while
/// sums, norms and activations stay `f32`. Returns `None` when the source does not hold each of
/// the three replaced lines exactly once.
#[must_use]
pub fn f16_shader_variant(source: &str) -> Option<String> {
    const BUFFER: (&str, &str) = (
        "var<storage, read> weights: array<f32>;",
        "var<storage, read> weights: array<f16>;",
    );
    const FETCH: (&str, &str) = ("    return weights[idx];", "    return f32(weights[idx]);");
    const ROUND: (&str, &str) = (
        "fn quant(x: f32) -> f32 {\n    return x;\n}",
        "fn quant(x: f32) -> f32 {\n    return f32(f16(clamp(x, -65504.0, 65504.0)));\n}",
    );
    let mut text = String::with_capacity(source.len() + 96);
    text.push_str("enable f16;\n");
    text.push_str(source);
    for (from, to) in [BUFFER, FETCH, ROUND] {
        if text.matches(from).count() != 1 {
            return None;
        }
        text = text.replacen(from, to, 1);
    }
    Some(text)
}

/// Mesh graph of the neighbor mean: for every vertex the sorted, duplicate-free list of vertices
/// that share a triangle edge or a stitch with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetGraph {
    offsets: Vec<u32>,
    neighbors: Vec<u32>,
}

impl NetGraph {
    /// Builds the graph of `mesh` from its triangle edges and stitches.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::InvalidMesh`] when `mesh` fails validation.
    pub fn from_mesh(mesh: &LearnedEnergyMesh) -> Result<Self, LearnedEnergyError> {
        mesh.validate()?;
        let mut edges = Vec::with_capacity(mesh.triangles.len() * 3 + mesh.stitches.len());
        for tri in &mesh.triangles {
            let [a, b, c] = tri.indices;
            edges.push((a, b));
            edges.push((b, c));
            edges.push((c, a));
        }
        for stitch in &mesh.stitches {
            edges.push((stitch.u, stitch.v));
        }
        Self::from_edges(mesh.vertices.len(), &edges)
    }

    /// Builds the graph of `vertex_count` vertices from undirected `edges`. Self edges and
    /// repeated edges are dropped.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::InvalidMesh`] when the vertex count is zero or above
    /// [`MAX_LEARNED_VERTICES`], or an edge names a vertex out of range.
    pub fn from_edges(vertex_count: usize, edges: &[(u32, u32)]) -> Result<Self, LearnedEnergyError> {
        if vertex_count == 0 || vertex_count > MAX_LEARNED_VERTICES {
            return Err(LearnedEnergyError::InvalidMesh(format!(
                "network graph needs 1..={MAX_LEARNED_VERTICES} vertices, got {vertex_count}"
            )));
        }
        let mut directed = Vec::with_capacity(edges.len() * 2);
        for &(a, b) in edges {
            if a as usize >= vertex_count || b as usize >= vertex_count {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "network graph edge ({a}, {b}) names a vertex outside 0..{vertex_count}"
                )));
            }
            if a != b {
                directed.push((a, b));
                directed.push((b, a));
            }
        }
        directed.sort_unstable();
        directed.dedup();
        let mut offsets = vec![0_u32; vertex_count + 1];
        for &(a, _) in &directed {
            offsets[a as usize + 1] += 1;
        }
        let mut running = 0_u32;
        for slot in &mut offsets {
            running += *slot;
            *slot = running;
        }
        let neighbors = directed.into_iter().map(|(_, b)| b).collect();
        Ok(Self { offsets, neighbors })
    }

    /// Vertex count of the graph.
    #[must_use]
    pub fn vertex_count(&self) -> usize {
        self.offsets.len() - 1
    }

    /// Sorted neighbors of `vertex`; empty for a vertex out of range.
    #[must_use]
    pub fn neighbors(&self, vertex: usize) -> &[u32] {
        match (self.offsets.get(vertex), self.offsets.get(vertex + 1)) {
            (Some(&first), Some(&last)) => &self.neighbors[first as usize..last as usize],
            _ => &[],
        }
    }

    /// The graph as one `array<u32>` for the GPU: `vertex_count + 1` row offsets (absolute word
    /// indices into this same array) followed by the neighbor indices.
    #[must_use]
    pub fn gpu_words(&self) -> Vec<u32> {
        let header = self.offsets.len() as u32;
        let mut words = Vec::with_capacity(self.offsets.len() + self.neighbors.len());
        words.extend(self.offsets.iter().map(|&offset| offset + header));
        words.extend_from_slice(&self.neighbors);
        words
    }
}

/// Inputs of one network evaluation. Every slice holds one entry per vertex.
#[derive(Debug, Clone, Copy)]
pub struct NetInputs<'a> {
    /// Gradient of the incremental potential at the current positions.
    pub grad: &'a [DVec3],
    /// Gradient of the last accepted iteration (zero on the first iteration of a substep).
    pub prev_grad: &'a [DVec3],
    /// Update of the last accepted iteration (zero on the first iteration of a substep).
    pub prev_update: &'a [DVec3],
    /// Committed log scale per axis.
    pub prev_log_scale: [f64; 3],
    /// Pin flag per vertex; a pinned vertex feeds zeros and is left out of the gradient scale.
    pub pinned: &'a [bool],
}

/// Outputs of one network evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct NetOutput {
    /// Step direction per vertex, each component in `(-1, 1)`.
    pub direction: Vec<DVec3>,
    /// Log-scale increment per axis, each in `(-3, 1)`.
    pub increment: [f64; 3],
    /// Gradient scale the inputs were divided by (root mean square over free vertices, with the
    /// epsilon of the weight file).
    pub rms: f64,
    /// Root mean square of the free-vertex gradient without the epsilon.
    pub residual: f64,
    /// True when the scale, a direction or an increment is NaN or infinite.
    pub non_finite: bool,
}

/// Root mean square of the gradient over free vertices, in the two-pass form of spec 55 § 11.4:
/// scale by the largest absolute component first, so the squares cannot overflow. Returns
/// `(rms, residual)`: with and without `rms_eps` under the root.
#[must_use]
pub fn gradient_rms(grad: &[DVec3], pinned: &[bool], rms_eps: f64) -> (f64, f64) {
    let mut g_max = 0.0_f64;
    let mut free = 0_usize;
    for (g, _) in grad.iter().zip(pinned).filter(|(_, pin)| !**pin) {
        free += 1;
        g_max = g_max.max(g.abs().max_element());
    }
    if g_max <= 0.0 {
        return (rms_eps.sqrt(), 0.0);
    }
    let mut sum = 0.0_f64;
    for (g, _) in grad.iter().zip(pinned).filter(|(_, pin)| !**pin) {
        let u = *g / g_max;
        sum += u.length_squared();
    }
    let residual = g_max * (sum / (3.0 * free.max(1) as f64)).sqrt();
    // sqrt(residual^2 + rms_eps) with the larger term factored out, so neither square overflows.
    // A NaN residual fails both comparisons and reaches the product unchanged.
    let eps_root = rms_eps.sqrt();
    let (big, small) = if residual < eps_root {
        (eps_root, residual)
    } else {
        (residual, eps_root)
    };
    let ratio = if big > 0.0 { small / big } else { 0.0 };
    (big * (1.0 + ratio * ratio).sqrt(), residual)
}

fn soft_clip(u: DVec3) -> [f64; 3] {
    [
        10.0 * (u.x / 10.0).tanh(),
        10.0 * (u.y / 10.0).tanh(),
        10.0 * (u.z / 10.0).tanh(),
    ]
}

fn silu(x: f64) -> f64 {
    x / (1.0 + (-x).exp())
}

fn gelu_tanh(z: f64) -> f64 {
    let inner = (2.0 / std::f64::consts::PI).sqrt() * (z + 0.044_715 * z * z * z);
    0.5 * z * (1.0 + inner.tanh())
}

/// Copies `src` into `dst`. With `half` set every value is rounded through `f32` and binary16
/// first, the arithmetic of the half-precision GPU matmul inputs.
fn quantize_into(dst: &mut Vec<f64>, src: &[f64], half: bool) {
    dst.clear();
    if half {
        dst.extend(
            src.iter()
                .map(|&v| f64::from(round_to_f16((v as f32).clamp(-65504.0, 65504.0)))),
        );
    } else {
        dst.extend_from_slice(src);
    }
}

/// `out = weight * input + bias` with `weight` stored row-major as `out.len()` rows of
/// `input.len()` columns.
fn affine(weight: &[f32], bias: &[f32], input: &[f64], out: &mut [f64]) {
    for ((slot, row), b) in out.iter_mut().zip(weight.chunks_exact(input.len())).zip(bias) {
        let mut acc = f64::from(*b);
        for (w, x) in row.iter().zip(input) {
            acc += f64::from(*w) * x;
        }
        *slot = acc;
    }
}

/// LayerNorm over the whole of `x` with population variance.
fn layer_norm(x: &[f64], gain: &[f32], bias: &[f32], eps: f64, out: &mut [f64]) {
    let count = x.len().max(1) as f64;
    let mean = x.iter().sum::<f64>() / count;
    let variance = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / count;
    let inv_std = 1.0 / (variance + eps).sqrt();
    for (((slot, v), g), b) in out.iter_mut().zip(x).zip(gain).zip(bias) {
        *slot = (v - mean) * inv_std * f64::from(*g) + f64::from(*b);
    }
}

fn check_len(field: &'static str, expected: usize, actual: usize) -> Result<(), LearnedEnergyError> {
    if expected == actual {
        Ok(())
    } else {
        Err(LearnedEnergyError::StateLengthMismatch {
            field,
            expected,
            actual,
        })
    }
}

/// CPU `f64` reference forward pass of the network.
///
/// With [`ClothNetPrecision::F16`] weights the inputs of every matrix product are rounded
/// through binary16 as the half-precision GPU path does; sums, norms and activations stay `f64`.
///
/// # Errors
/// Returns [`LearnedEnergyError::StateLengthMismatch`] when a slice of `inputs` does not hold
/// one entry per vertex of `graph`.
pub fn forward_reference(
    weights: &ClothNetWeights,
    graph: &NetGraph,
    inputs: &NetInputs<'_>,
) -> Result<NetOutput, LearnedEnergyError> {
    let n = graph.vertex_count();
    check_len("grad", n, inputs.grad.len())?;
    check_len("prev_grad", n, inputs.prev_grad.len())?;
    check_len("prev_update", n, inputs.prev_update.len())?;
    check_len("pinned", n, inputs.pinned.len())?;

    let half = weights.precision() == ClothNetPrecision::F16;
    let meta = weights.meta();
    let ln_eps = f64::from(meta.layernorm_eps);
    let (rms, residual) = gradient_rms(inputs.grad, inputs.pinned, f64::from(meta.rms_eps));
    let prev_scale = DVec3::new(
        inputs.prev_log_scale[0].exp(),
        inputs.prev_log_scale[1].exp(),
        inputs.prev_log_scale[2].exp(),
    );

    // Stages 0 to 3 per vertex: inputs, encoder, first norm.
    let mut stream = vec![[0.0_f64; NET_HIDDEN_DIM]; n];
    let mut normed = vec![[0.0_f64; NET_HIDDEN_DIM]; n];
    let mut q = Vec::with_capacity(NET_MLP_DIM);
    let mut hidden96 = [0.0_f64; NET_HIDDEN_DIM];
    for (i, (x_row, n_row)) in stream.iter_mut().zip(normed.iter_mut()).enumerate() {
        let mut input = [0.0_f64; NET_INPUT_DIM];
        if !inputs.pinned[i] {
            input[0..3].copy_from_slice(&soft_clip(inputs.grad[i] / rms));
            input[3..6].copy_from_slice(&soft_clip(inputs.prev_grad[i] / rms));
            input[6..9].copy_from_slice(&soft_clip(inputs.prev_update[i] / prev_scale));
        }
        quantize_into(&mut q, &input, half);
        affine(
            weights.tensor(T_INPUT_ENCODER_0_WEIGHT),
            weights.tensor(T_INPUT_ENCODER_0_BIAS),
            &q,
            &mut hidden96,
        );
        for v in &mut hidden96 {
            *v = silu(*v);
        }
        quantize_into(&mut q, &hidden96, half);
        affine(
            weights.tensor(T_INPUT_ENCODER_2_WEIGHT),
            weights.tensor(T_INPUT_ENCODER_2_BIAS),
            &q,
            x_row,
        );
        layer_norm(
            x_row,
            weights.tensor(T_BLOCK_NORM1_WEIGHT),
            weights.tensor(T_BLOCK_NORM1_BIAS),
            ln_eps,
            n_row,
        );
    }

    // Stages 4 to 10 per vertex: neighbor mean, message projection, MLP, output norm, direction.
    let mut direction = Vec::with_capacity(n);
    let mut h_sum = [0.0_f64; NET_HIDDEN_DIM];
    let mut mean = [0.0_f64; NET_HIDDEN_DIM];
    let mut delta = [0.0_f64; NET_HIDDEN_DIM];
    let mut vector = [0.0_f64; NET_HIDDEN_DIM];
    let mut mlp_hidden = vec![0.0_f64; NET_MLP_DIM];
    let mut out3 = [0.0_f64; NET_OUTPUT_DIM];
    for (i, x_row) in stream.iter_mut().enumerate() {
        mean.fill(0.0);
        let neighbors = graph.neighbors(i);
        for &j in neighbors {
            for (m, v) in mean.iter_mut().zip(&normed[j as usize]) {
                *m += v;
            }
        }
        if !neighbors.is_empty() {
            let inv = 1.0 / neighbors.len() as f64;
            for m in &mut mean {
                *m *= inv;
            }
        }
        quantize_into(&mut q, &mean, half);
        affine(
            weights.tensor(T_BLOCK_MSG_PROJ_WEIGHT),
            weights.tensor(T_BLOCK_MSG_PROJ_BIAS),
            &q,
            &mut delta,
        );
        for (x, d) in x_row.iter_mut().zip(&delta) {
            *x += d;
        }
        layer_norm(
            x_row,
            weights.tensor(T_BLOCK_NORM2_WEIGHT),
            weights.tensor(T_BLOCK_NORM2_BIAS),
            ln_eps,
            &mut vector,
        );
        quantize_into(&mut q, &vector, half);
        affine(
            weights.tensor(T_BLOCK_MLP_0_WEIGHT),
            weights.tensor(T_BLOCK_MLP_0_BIAS),
            &q,
            &mut mlp_hidden,
        );
        for v in &mut mlp_hidden {
            *v = gelu_tanh(*v);
        }
        quantize_into(&mut q, &mlp_hidden, half);
        affine(
            weights.tensor(T_BLOCK_MLP_2_WEIGHT),
            weights.tensor(T_BLOCK_MLP_2_BIAS),
            &q,
            &mut delta,
        );
        for (x, d) in x_row.iter_mut().zip(&delta) {
            *x += d;
        }
        layer_norm(
            x_row,
            weights.tensor(T_OUTPUT_NORM_WEIGHT),
            weights.tensor(T_OUTPUT_NORM_BIAS),
            ln_eps,
            &mut vector,
        );
        for (s, v) in h_sum.iter_mut().zip(&vector) {
            *s += v;
        }
        quantize_into(&mut q, &vector, half);
        affine(
            weights.tensor(T_DIRECTION_HEAD_0_WEIGHT),
            weights.tensor(T_DIRECTION_HEAD_0_BIAS),
            &q,
            &mut hidden96,
        );
        for v in &mut hidden96 {
            *v = silu(*v);
        }
        quantize_into(&mut q, &hidden96, half);
        affine(
            weights.tensor(T_DIRECTION_HEAD_2_WEIGHT),
            weights.tensor(T_DIRECTION_HEAD_2_BIAS),
            &q,
            &mut out3,
        );
        direction.push(DVec3::new(out3[0].tanh(), out3[1].tanh(), out3[2].tanh()));
    }

    // Stage 11: scale head on the mean over every vertex.
    let inv_n = 1.0 / n.max(1) as f64;
    for s in &mut h_sum {
        *s *= inv_n;
    }
    quantize_into(&mut q, &h_sum, half);
    affine(
        weights.tensor(T_SCALE_HEAD_0_WEIGHT),
        weights.tensor(T_SCALE_HEAD_0_BIAS),
        &q,
        &mut hidden96,
    );
    for v in &mut hidden96 {
        *v = silu(*v);
    }
    quantize_into(&mut q, &hidden96, half);
    affine(
        weights.tensor(T_SCALE_HEAD_2_WEIGHT),
        weights.tensor(T_SCALE_HEAD_2_BIAS),
        &q,
        &mut out3,
    );
    let increment = [
        2.0 * (out3[0] * 0.5).tanh() - 1.0,
        2.0 * (out3[1] * 0.5).tanh() - 1.0,
        2.0 * (out3[2] * 0.5).tanh() - 1.0,
    ];
    let non_finite = !rms.is_finite()
        || increment.iter().any(|v| !v.is_finite())
        || direction.iter().any(|d| !d.is_finite());
    Ok(NetOutput {
        direction,
        increment,
        rms,
        residual,
        non_finite,
    })
}

/// The wgpu compute forward pass of the network.
#[cfg(feature = "cloth-gpu")]
pub mod gpu {
    use tracing::debug_span;
    use wgpu::util::DeviceExt;

    use super::super::gpu_energy::check_device_limits;
    use super::super::weights::{
        ClothNetMeta, ClothNetPrecision, ClothNetWeights, NET_HIDDEN_DIM, f32_to_f16_bits,
    };
    use super::super::{LearnedEnergyError, MIN_LOG_SCALE, WORKGROUP_SIZE};
    use super::{
        GpuNetHistory, GpuNetParams, NET_SCRATCH_STRIDE, NET_SHADERS, NET_STATE_WORDS, NS_FLAGS_ITER,
        NS_INCREMENT, NS_LOG_SCALE, NS_PREV_LOG_SCALE, NS_RESIDUAL_BITS, NS_RMS_BITS, NetGraph,
        f16_shader_variant,
    };

    const MAX_WORKGROUPS_1D: u32 = 65_535;

    /// Workgroup count of a one-dimensional dispatch over `count` items.
    pub(crate) fn workgroups_1d(count: u32) -> Result<u32, LearnedEnergyError> {
        let groups = count.div_ceil(WORKGROUP_SIZE);
        if groups > MAX_WORKGROUPS_1D {
            return Err(LearnedEnergyError::DispatchTooLarge(groups));
        }
        Ok(groups)
    }

    /// Bind-group layout entry of a uniform buffer.
    pub(crate) fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }
    }

    /// Bind-group layout entry of a storage buffer.
    pub(crate) fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }
    }

    /// Layout entries of a shader whose binding 0 is the uniform block and whose bindings
    /// `1..=read_only.len()` are storage buffers with the given access.
    pub(crate) fn layout_entries(read_only: &[bool]) -> Vec<wgpu::BindGroupLayoutEntry> {
        let mut entries = vec![uniform_entry(0)];
        entries.extend(
            read_only
                .iter()
                .enumerate()
                .map(|(slot, &ro)| storage_entry(slot as u32 + 1, ro)),
        );
        entries
    }

    /// Compiles one WGSL module and one compute pipeline per entry point, all on one bind-group
    /// layout.
    pub(crate) fn build_pipelines(
        device: &wgpu::Device,
        label: &str,
        source: &str,
        entries: &[wgpu::BindGroupLayoutEntry],
        entry_points: &[&str],
    ) -> (wgpu::BindGroupLayout, Vec<wgpu::ComputePipeline>) {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipelines = entry_points
            .iter()
            .map(|entry_point| {
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry_point),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some(entry_point),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    cache: None,
                })
            })
            .collect();
        (layout, pipelines)
    }

    /// Bind group over whole buffers at bindings `0..buffers.len()`.
    pub(crate) fn bind_buffers(
        device: &wgpu::Device,
        label: &str,
        layout: &wgpu::BindGroupLayout,
        buffers: &[&wgpu::Buffer],
    ) -> wgpu::BindGroup {
        let entries: Vec<wgpu::BindGroupEntry<'_>> = buffers
            .iter()
            .enumerate()
            .map(|(slot, buffer)| wgpu::BindGroupEntry {
                binding: slot as u32,
                resource: buffer.as_entire_binding(),
            })
            .collect();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &entries,
        })
    }

    /// Encodes one compute pass with one dispatch.
    pub(crate) fn encode_pass(
        encoder: &mut wgpu::CommandEncoder,
        label: &str,
        pipeline: &wgpu::ComputePipeline,
        bind_group: &wgpu::BindGroup,
        groups: u32,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(label),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, Some(bind_group), &[]);
        pass.dispatch_workgroups(groups, 1, 1);
    }

    /// Source of a shader of [`NET_SHADERS`] by file name; empty when the name is unknown.
    pub(crate) fn shader_source(name: &str) -> &'static str {
        NET_SHADERS
            .iter()
            .find(|(file, _)| *file == name)
            .map_or("", |(_, source)| *source)
    }

    /// Zero-filled storage buffer of `bytes` bytes (at least four).
    pub(crate) fn zeroed_storage(device: &wgpu::Device, label: &str, bytes: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: bytes.max(4).next_multiple_of(4),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    }

    /// Appends copies of `sources` (buffer, byte count) to `encoder`, submits it and returns the
    /// copied bytes back to back.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::ReadBack`] when the device poll or the buffer map fails.
    pub(crate) fn submit_and_read(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut encoder: wgpu::CommandEncoder,
        sources: &[(&wgpu::Buffer, u64)],
    ) -> Result<Vec<u8>, LearnedEnergyError> {
        let total: u64 = sources.iter().map(|(_, bytes)| *bytes).sum();
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cloth_learned_net_readback"),
            size: total.max(4),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut offset = 0_u64;
        for (buffer, bytes) in sources {
            encoder.copy_buffer_to_buffer(buffer, 0, &staging, offset, *bytes);
            offset += *bytes;
        }
        queue.submit([encoder.finish()]);

        let (tx, rx) = std::sync::mpsc::channel();
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let output = (|| {
            device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
            rx.recv()
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
            let view = slice
                .get_mapped_range()
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
            Ok(view[..total as usize].to_vec())
        })();
        staging.unmap();
        output
    }

    /// Reads little-endian `f32` words out of read-back bytes.
    pub(crate) fn words_f32(bytes: &[u8]) -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect()
    }

    /// Reads little-endian `u32` words out of read-back bytes.
    pub(crate) fn words_u32(bytes: &[u8]) -> Vec<u32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect()
    }

    impl GpuNetParams {
        /// Parameters for a stand-alone forward pass: counts, the epsilons of the weight file and
        /// the log-scale clamp. The solver-only lanes are zero.
        #[must_use]
        pub fn for_forward(
            vertex_count: u32,
            free_vertex_count: u32,
            meta: &ClothNetMeta,
            log_scale_cap: f32,
        ) -> Self {
            Self {
                counts: [vertex_count, free_vertex_count, 0, 1],
                scalars0: [0.0, 1.0, meta.rms_eps, meta.layernorm_eps],
                scalars1: [MIN_LOG_SCALE, log_scale_cap, 0.0, 0.0],
                scalars2: [0.0; 4],
                log_scale_init: [
                    meta.log_scale_init[0],
                    meta.log_scale_init[1],
                    meta.log_scale_init[2],
                    0.0,
                ],
            }
        }
    }

    /// GPU buffers owned by one garment's network.
    #[derive(Debug)]
    pub struct GpuNetBuffers {
        /// Uniform `NetParams` block.
        pub params: wgpu::Buffer,
        /// Network weights, `array<f32>` or `array<f16>` in tensor order.
        pub weights: wgpu::Buffer,
        /// Mesh graph, the layout of [`NetGraph::gpu_words`].
        pub adjacency: wgpu::Buffer,
        /// Residual stream, 96 floats per vertex.
        pub feat_x: wgpu::Buffer,
        /// Normalized features read by the neighbor mean, 96 floats per vertex.
        pub feat_h: wgpu::Buffer,
        /// Scratch rows, [`NET_SCRATCH_STRIDE`] floats per vertex.
        pub scratch: wgpu::Buffer,
        /// Step direction per vertex (`array<vec4<f32>>`).
        pub direction: wgpu::Buffer,
        /// Optimizer history per vertex (`array<NetHistory>`).
        pub history: wgpu::Buffer,
        /// Shared reduction, log-scale and fault words ([`NET_STATE_WORDS`] `atomic<u32>`).
        pub net_state: wgpu::Buffer,
        /// Vertex count.
        pub vertex_count: u32,
    }

    /// Outputs of one GPU network evaluation, read back for tests and tools.
    #[derive(Debug, Clone, PartialEq)]
    pub struct GpuNetOutput {
        /// Step direction per vertex.
        pub direction: Vec<[f32; 3]>,
        /// Log-scale increment per axis.
        pub increment: [f32; 3],
        /// Candidate log scale per axis (committed scale plus increment, clamped).
        pub log_scale: [f32; 3],
        /// Gradient scale the inputs were divided by.
        pub rms: f32,
        /// Root mean square of the free-vertex gradient without the epsilon.
        pub residual: f32,
        /// Flags raised by this evaluation (`FLAG_NON_FINITE`, `FLAG_ACCUM_CLAMPED`).
        pub flags: u32,
    }

    /// The network of one garment on the GPU: weights, graph, feature buffers and the eight
    /// forward-pass pipelines. The gradient and static vertex buffers are borrowed from the energy
    /// evaluator of the same garment.
    #[derive(Debug)]
    pub struct GpuNet {
        buffers: GpuNetBuffers,
        half_precision: bool,
        rms_pipelines: Vec<wgpu::ComputePipeline>,
        rms_bind: wgpu::BindGroup,
        encode_pipelines: Vec<wgpu::ComputePipeline>,
        encode_bind: wgpu::BindGroup,
        block_pipelines: Vec<wgpu::ComputePipeline>,
        block_bind: wgpu::BindGroup,
        scale_pipelines: Vec<wgpu::ComputePipeline>,
        scale_bind: wgpu::BindGroup,
    }

    impl GpuNet {
        /// Uploads `weights` and `graph` and compiles the forward pass. `grad` is the decoded
        /// gradient buffer (`array<vec4<f32>>`) and `vertex_static` the static vertex buffer of the
        /// same garment's energy evaluator.
        ///
        /// Half-precision weights and matmul inputs are used when `weights` are
        /// [`ClothNetPrecision::F16`] and `device` has `wgpu::Features::SHADER_F16`; otherwise the
        /// values are stored and multiplied as `f32`.
        ///
        /// # Errors
        /// Returns [`LearnedEnergyError::DeviceUnsupported`] when `device` lacks the compute
        /// limits of spec 55 § 11.9.
        pub fn new(
            device: &wgpu::Device,
            weights: &ClothNetWeights,
            graph: &NetGraph,
            grad: &wgpu::Buffer,
            vertex_static: &wgpu::Buffer,
        ) -> Result<Self, LearnedEnergyError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_net_new").entered();
            check_device_limits(device)?;
            let half_precision = weights.precision() == ClothNetPrecision::F16
                && device.features().contains(wgpu::Features::SHADER_F16);
            let n = graph.vertex_count() as u64;
            let storage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;

            let weight_bytes: Vec<u8> = if half_precision {
                weights
                    .values()
                    .iter()
                    .flat_map(|&v| f32_to_f16_bits(v).to_le_bytes())
                    .collect()
            } else {
                weights.values().iter().flat_map(|v| v.to_le_bytes()).collect()
            };
            let buffers = GpuNetBuffers {
                params: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("cloth_learned_net_params"),
                    size: std::mem::size_of::<GpuNetParams>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                weights: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("cloth_learned_net_weights"),
                    contents: &weight_bytes,
                    usage: storage,
                }),
                adjacency: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("cloth_learned_net_adjacency"),
                    contents: bytemuck::cast_slice(&graph.gpu_words()),
                    usage: storage,
                }),
                feat_x: zeroed_storage(device, "cloth_learned_net_feat_x", n * NET_HIDDEN_DIM as u64 * 4),
                feat_h: zeroed_storage(device, "cloth_learned_net_feat_h", n * NET_HIDDEN_DIM as u64 * 4),
                scratch: zeroed_storage(
                    device,
                    "cloth_learned_net_scratch",
                    n * NET_SCRATCH_STRIDE as u64 * 4,
                ),
                direction: zeroed_storage(device, "cloth_learned_net_direction", n * 16),
                history: zeroed_storage(
                    device,
                    "cloth_learned_net_history",
                    n * std::mem::size_of::<GpuNetHistory>() as u64,
                ),
                net_state: zeroed_storage(device, "cloth_learned_net_state", NET_STATE_WORDS as u64 * 4),
                vertex_count: graph.vertex_count() as u32,
            };

            let variant = |name: &str| -> Result<String, LearnedEnergyError> {
                let source = shader_source(name);
                if half_precision {
                    f16_shader_variant(source).ok_or_else(|| {
                        LearnedEnergyError::DeviceUnsupported(format!("{name} has no half-precision variant"))
                    })
                } else {
                    Ok(source.to_string())
                }
            };

            let (rms_layout, rms_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_rms",
                shader_source("net-rms.wgsl"),
                &layout_entries(&[true, true, false]),
                &["net_clear", "rms_max", "rms_sum", "rms_finish"],
            );
            let rms_bind = bind_buffers(
                device,
                "cloth_learned_net_rms",
                &rms_layout,
                &[&buffers.params, grad, vertex_static, &buffers.net_state],
            );
            let (encode_layout, encode_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_encode",
                &variant("net-encode.wgsl")?,
                &layout_entries(&[true, true, true, false, true, false, false]),
                &["net_encode"],
            );
            let encode_bind = bind_buffers(
                device,
                "cloth_learned_net_encode",
                &encode_layout,
                &[
                    &buffers.params,
                    grad,
                    vertex_static,
                    &buffers.history,
                    &buffers.net_state,
                    &buffers.weights,
                    &buffers.feat_x,
                    &buffers.feat_h,
                ],
            );
            let (block_layout, block_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_block",
                &variant("net-block.wgsl")?,
                &layout_entries(&[false, true, false, true, true, false, false]),
                &["net_message", "net_mlp"],
            );
            let block_bind = bind_buffers(
                device,
                "cloth_learned_net_block",
                &block_layout,
                &[
                    &buffers.params,
                    &buffers.feat_x,
                    &buffers.feat_h,
                    &buffers.scratch,
                    &buffers.adjacency,
                    &buffers.weights,
                    &buffers.net_state,
                    &buffers.direction,
                ],
            );
            let (scale_layout, scale_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_scale",
                &variant("net-scale.wgsl")?,
                &layout_entries(&[true, false]),
                &["net_scale"],
            );
            let scale_bind = bind_buffers(
                device,
                "cloth_learned_net_scale",
                &scale_layout,
                &[&buffers.params, &buffers.weights, &buffers.net_state],
            );

            Ok(Self {
                buffers,
                half_precision,
                rms_pipelines,
                rms_bind,
                encode_pipelines,
                encode_bind,
                block_pipelines,
                block_bind,
                scale_pipelines,
                scale_bind,
            })
        }

        /// The buffers of this network, shared with the solver stages.
        #[must_use]
        pub fn buffers(&self) -> &GpuNetBuffers {
            &self.buffers
        }

        /// True when weights and matmul inputs run in half precision on this device.
        #[must_use]
        pub fn uses_half_precision(&self) -> bool {
            self.half_precision
        }

        /// Uploads the uniform block.
        pub fn write_params(&self, queue: &wgpu::Queue, params: &GpuNetParams) {
            queue.write_buffer(&self.buffers.params, 0, bytemuck::bytes_of(params));
        }

        /// Uploads the optimizer history and the committed log scale, for a forward pass outside
        /// the solver loop.
        ///
        /// # Errors
        /// Returns [`LearnedEnergyError::StateLengthMismatch`] when a slice does not hold one
        /// entry per vertex.
        pub fn write_history(
            &self,
            queue: &wgpu::Queue,
            prev_grad: &[[f32; 3]],
            prev_update: &[[f32; 3]],
            prev_log_scale: [f32; 3],
        ) -> Result<(), LearnedEnergyError> {
            let n = self.buffers.vertex_count as usize;
            super::check_len("prev_grad", n, prev_grad.len())?;
            super::check_len("prev_update", n, prev_update.len())?;
            let rows: Vec<GpuNetHistory> = prev_grad
                .iter()
                .zip(prev_update)
                .map(|(g, u)| GpuNetHistory {
                    prev_grad: [g[0], g[1], g[2], 0.0],
                    prev_update: [u[0], u[1], u[2], 0.0],
                })
                .collect();
            queue.write_buffer(&self.buffers.history, 0, bytemuck::cast_slice(&rows));
            let words = prev_log_scale.map(f32::to_bits);
            queue.write_buffer(
                &self.buffers.net_state,
                NS_PREV_LOG_SCALE as u64 * 4,
                bytemuck::cast_slice(&words),
            );
            Ok(())
        }

        /// Encodes one forward pass: gradient scale, encoder, message block, heads. Each dispatch
        /// is its own compute pass, so every stage sees the finished output of the one before.
        ///
        /// # Errors
        /// Returns [`LearnedEnergyError::DispatchTooLarge`] when the vertex count needs more than
        /// 65,535 workgroups.
        pub fn encode_forward(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
            let groups = workgroups_1d(self.buffers.vertex_count)?;
            encode_pass(encoder, "net_clear", &self.rms_pipelines[0], &self.rms_bind, 1);
            encode_pass(encoder, "rms_max", &self.rms_pipelines[1], &self.rms_bind, groups);
            encode_pass(encoder, "rms_sum", &self.rms_pipelines[2], &self.rms_bind, groups);
            encode_pass(encoder, "rms_finish", &self.rms_pipelines[3], &self.rms_bind, 1);
            encode_pass(
                encoder,
                "net_encode",
                &self.encode_pipelines[0],
                &self.encode_bind,
                groups,
            );
            encode_pass(
                encoder,
                "net_message",
                &self.block_pipelines[0],
                &self.block_bind,
                groups,
            );
            encode_pass(
                encoder,
                "net_mlp",
                &self.block_pipelines[1],
                &self.block_bind,
                groups,
            );
            encode_pass(
                encoder,
                "net_scale",
                &self.scale_pipelines[0],
                &self.scale_bind,
                1,
            );
            Ok(())
        }

        /// Runs one forward pass on the current gradient, history and log scale and reads the
        /// outputs back.
        ///
        /// # Errors
        /// Returns [`LearnedEnergyError`] on a dispatch overflow or a failed readback.
        pub fn evaluate(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<GpuNetOutput, LearnedEnergyError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_net_evaluate_gpu").entered();
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cloth_learned_net_encoder"),
            });
            self.encode_forward(&mut encoder)?;
            let direction_bytes = u64::from(self.buffers.vertex_count) * 16;
            let state_bytes = NET_STATE_WORDS as u64 * 4;
            let bytes = submit_and_read(
                device,
                queue,
                encoder,
                &[
                    (&self.buffers.direction, direction_bytes),
                    (&self.buffers.net_state, state_bytes),
                ],
            )?;
            let (direction_part, state_part) = bytes.split_at(direction_bytes as usize);
            let direction = words_f32(direction_part)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|d| [d[0], d[1], d[2]])
                .collect();
            let state = words_u32(state_part);
            let triple = |base: usize| {
                [
                    f32::from_bits(state[base]),
                    f32::from_bits(state[base + 1]),
                    f32::from_bits(state[base + 2]),
                ]
            };
            Ok(GpuNetOutput {
                direction,
                increment: triple(NS_INCREMENT),
                log_scale: triple(NS_LOG_SCALE),
                rms: f32::from_bits(state[NS_RMS_BITS]),
                residual: f32::from_bits(state[NS_RESIDUAL_BITS]),
                flags: state[NS_FLAGS_ITER],
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::weights::{ClothNetPrecision, ClothNetWeights, TENSORS};
    use super::*;

    /// Every `const NAME: u32 = <n>u;` line of a WGSL source.
    fn wgsl_u32_consts(source: &str) -> Vec<(String, u64)> {
        source
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("const ")?;
                let (name, value) = rest.split_once(": u32 = ")?;
                let digits = value.strip_suffix("u;")?;
                Some((name.to_string(), digits.parse().ok()?))
            })
            .collect()
    }

    #[test]
    fn shader_constants_match_the_rust_tables() {
        let mut seen_offsets = 0;
        let mut seen_state = std::collections::BTreeSet::new();
        for (file, source) in NET_SHADERS {
            for (name, value) in wgsl_u32_consts(source) {
                if let Some(tensor) = name.strip_prefix("OFF_") {
                    let spec = TENSORS
                        .iter()
                        .find(|t| t.name.to_uppercase().replace('.', "_") == tensor)
                        .unwrap_or_else(|| panic!("{file}: {name} names no tensor"));
                    assert_eq!(value, spec.offset as u64, "{file}: {name}");
                    seen_offsets += 1;
                } else if name.starts_with("NS_") {
                    let (_, expected) = NET_STATE_LAYOUT
                        .iter()
                        .find(|(known, _)| *known == name)
                        .unwrap_or_else(|| panic!("{file}: {name} is not in NET_STATE_LAYOUT"));
                    assert_eq!(value, *expected as u64, "{file}: {name}");
                    seen_state.insert(name.clone());
                } else if name.starts_with("FLAG_") {
                    let expected = match name.as_str() {
                        "FLAG_NON_FINITE" => super::super::FLAG_NON_FINITE,
                        "FLAG_EXPLOSION" => super::super::FLAG_EXPLOSION,
                        "FLAG_ACCUM_CLAMPED" => super::super::FLAG_ACCUM_CLAMPED,
                        "FLAG_REFRESH_NEEDED" => super::super::FLAG_REFRESH_NEEDED,
                        "FLAG_FAULT_MASK" => super::super::FLAG_NON_FINITE | super::super::FLAG_EXPLOSION,
                        other => panic!("{file}: unknown flag constant {other}"),
                    };
                    assert_eq!(value, u64::from(expected), "{file}: {name}");
                }
            }
        }
        assert_eq!(
            seen_offsets,
            TENSORS.len(),
            "each tensor offset is declared by exactly one shader"
        );
        for (name, _) in NET_STATE_LAYOUT {
            assert!(
                name == "NS_WORDS" || seen_state.contains(name),
                "{name} is declared by no shader"
            );
        }
    }

    #[test]
    fn half_precision_variants_exist_only_for_the_weight_shaders() {
        for (file, source) in NET_SHADERS {
            assert!(
                !source.contains("enable f16"),
                "{file}: the f32 source must stay core WGSL"
            );
            let variant = f16_shader_variant(source);
            if NET_F16_SHADERS.contains(file) {
                let text = variant.unwrap_or_else(|| panic!("{file}: no half-precision variant"));
                assert!(text.starts_with("enable f16;\n"));
                assert!(text.contains("weights: array<f16>;"));
                assert!(text.contains("return f32(weights[idx]);"));
                assert!(text.contains("return f32(f16(clamp(x, -65504.0, 65504.0)));"));
            } else {
                assert!(variant.is_none(), "{file}: unexpected half-precision variant");
            }
        }
    }

    #[test]
    fn graph_rows_are_sorted_unique_and_symmetric() {
        let graph =
            NetGraph::from_edges(5, &[(0, 1), (1, 0), (1, 2), (2, 2), (3, 1), (0, 1)]).expect("valid graph");
        assert_eq!(graph.vertex_count(), 5);
        assert_eq!(graph.neighbors(0), &[1]);
        assert_eq!(graph.neighbors(1), &[0, 2, 3]);
        assert_eq!(graph.neighbors(2), &[1]);
        assert_eq!(graph.neighbors(3), &[1]);
        assert!(graph.neighbors(4).is_empty());
        assert!(graph.neighbors(9).is_empty());
        let words = graph.gpu_words();
        assert_eq!(&words[..6], &[6, 7, 10, 11, 12, 12]);
        assert_eq!(&words[6..], &[1, 0, 2, 3, 1, 1]);
        assert!(NetGraph::from_edges(0, &[]).is_err());
        assert!(NetGraph::from_edges(2, &[(0, 2)]).is_err());
    }

    #[test]
    fn gradient_rms_skips_pinned_vertices_and_survives_large_values() {
        let grad = [DVec3::new(3.0, 0.0, 4.0), DVec3::splat(1.0e30), DVec3::ZERO];
        let pinned = [false, true, false];
        let (rms, residual) = gradient_rms(&grad, &pinned, 1.0e-8);
        let expected = (25.0_f64 / 6.0).sqrt();
        assert!((residual - expected).abs() < 1.0e-12);
        assert!(rms > residual && (rms - expected).abs() < 1.0e-8);
        let (zero_rms, zero_residual) = gradient_rms(&[DVec3::ZERO], &[false], 1.0e-8);
        assert!((zero_rms - 1.0e-4).abs() < 1.0e-12);
        assert_eq!(zero_residual, 0.0);
        let (huge, _) = gradient_rms(&[DVec3::splat(1.0e200)], &[false], 1.0e-8);
        assert!(huge.is_finite());
    }

    #[test]
    fn reference_forward_is_bounded_and_ignores_pinned_inputs() {
        let weights = ClothNetWeights::seeded_random(7);
        let graph = NetGraph::from_edges(4, &[(0, 1), (1, 2), (2, 3), (3, 0)]).expect("valid graph");
        let grad = [
            DVec3::new(0.5, -2.0, 1.0),
            DVec3::new(-40.0, 3.0, 0.25),
            DVec3::new(1.0, 1.0, -1.0),
            DVec3::new(0.0, 9.0, 2.0),
        ];
        let zero = [DVec3::ZERO; 4];
        let pinned = [false, false, true, false];
        let inputs = NetInputs {
            grad: &grad,
            prev_grad: &zero,
            prev_update: &zero,
            prev_log_scale: [-6.9; 3],
            pinned: &pinned,
        };
        let out = forward_reference(&weights, &graph, &inputs).expect("forward");
        assert!(!out.non_finite);
        assert_eq!(out.direction.len(), 4);
        for d in &out.direction {
            assert!(d.abs().max_element() < 1.0);
        }
        for inc in out.increment {
            assert!(inc > -3.0 && inc < 1.0);
        }

        // The gradient of a pinned vertex never reaches the network.
        let mut other = grad;
        other[2] = DVec3::new(123.0, -456.0, 789.0);
        let again = forward_reference(
            &weights,
            &graph,
            &NetInputs {
                grad: &other,
                ..inputs
            },
        )
        .expect("forward");
        assert_eq!(out, again);

        // Half precision changes the numbers a little, not the shape of the result.
        let half = weights
            .with_precision(ClothNetPrecision::F16)
            .expect("f16 weights");
        let out_half = forward_reference(&half, &graph, &inputs).expect("forward");
        let mut worst = 0.0_f64;
        for (a, b) in out.direction.iter().zip(&out_half.direction) {
            worst = worst.max((*a - *b).abs().max_element());
        }
        assert!(worst > 0.0 && worst < 0.05, "f16 drift {worst}");

        let short = NetInputs {
            grad: &grad[..3],
            ..inputs
        };
        assert_eq!(
            forward_reference(&weights, &graph, &short).map_err(|e| e.code()),
            Err("cloth_gpu_state_mismatch")
        );
    }
}
