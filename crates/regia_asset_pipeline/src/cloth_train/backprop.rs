// SPDX-License-Identifier: MPL-2.0
//! Forward and hand-written backward pass of the learned cloth network in `f64`.
//!
//! The forward pass computes what `regia_physics::cloth::learned::net::forward_reference` computes, but
//! reads `f64` parameters and keeps every activation the backward pass needs. The backward pass is
//! reverse-mode differentiation written out layer by layer for this one architecture: the network is
//! fixed, so there is no graph to record.

use regia_core::glam::DVec3;
use regia_physics::cloth::learned::net::{NetGraph, gradient_rms};
use regia_physics::cloth::learned::weights::{
    NET_HIDDEN_DIM, NET_INPUT_DIM, NET_MLP_DIM, NET_OUTPUT_DIM, NET_PARAM_COUNT, T_BLOCK_MLP_0_BIAS,
    T_BLOCK_MLP_0_WEIGHT, T_BLOCK_MLP_2_BIAS, T_BLOCK_MLP_2_WEIGHT, T_BLOCK_MSG_PROJ_BIAS,
    T_BLOCK_MSG_PROJ_WEIGHT, T_BLOCK_NORM1_WEIGHT, T_BLOCK_NORM2_BIAS, T_BLOCK_NORM2_WEIGHT,
    T_DIRECTION_HEAD_0_BIAS, T_DIRECTION_HEAD_0_WEIGHT, T_DIRECTION_HEAD_2_BIAS, T_DIRECTION_HEAD_2_WEIGHT,
    T_INPUT_ENCODER_0_WEIGHT, T_INPUT_ENCODER_2_BIAS, T_INPUT_ENCODER_2_WEIGHT, T_OUTPUT_NORM_BIAS,
    T_OUTPUT_NORM_WEIGHT, T_SCALE_HEAD_0_BIAS, T_SCALE_HEAD_0_WEIGHT, T_SCALE_HEAD_2_WEIGHT, TENSORS,
};

const H: usize = NET_HIDDEN_DIM;
const M: usize = NET_MLP_DIM;
const I: usize = NET_INPUT_DIM;
const O: usize = NET_OUTPUT_DIM;

/// Number of stages of [`NetTape::run_from`].
pub const STAGE_COUNT: usize = 10;

/// First stage of the forward pass that reads tensor `tensor` of `TENSORS`.
///
/// After a change to that tensor alone, [`NetTape::run_from`] with this stage gives the full result.
#[must_use]
pub fn first_stage_of(tensor: usize) -> usize {
    match tensor {
        T_INPUT_ENCODER_0_WEIGHT..=T_INPUT_ENCODER_2_BIAS => 0,
        T_BLOCK_NORM1_WEIGHT..=T_BLOCK_MSG_PROJ_BIAS => 1,
        T_BLOCK_NORM2_WEIGHT | T_BLOCK_NORM2_BIAS => 2,
        T_BLOCK_MLP_0_WEIGHT | T_BLOCK_MLP_0_BIAS => 3,
        T_BLOCK_MLP_2_WEIGHT | T_BLOCK_MLP_2_BIAS => 4,
        T_OUTPUT_NORM_WEIGHT | T_OUTPUT_NORM_BIAS => 5,
        T_DIRECTION_HEAD_0_WEIGHT | T_DIRECTION_HEAD_0_BIAS => 6,
        T_DIRECTION_HEAD_2_WEIGHT | T_DIRECTION_HEAD_2_BIAS => 7,
        T_SCALE_HEAD_0_WEIGHT | T_SCALE_HEAD_0_BIAS => 8,
        _ => 9,
    }
}

/// Values of tensor `index` inside a flat parameter vector.
pub(super) fn tensor(params: &[f64], index: usize) -> &[f64] {
    let spec = &TENSORS[index];
    &params[spec.offset..spec.offset + spec.len()]
}

fn tensor_mut(params: &mut [f64], index: usize) -> &mut [f64] {
    let spec = &TENSORS[index];
    &mut params[spec.offset..spec.offset + spec.len()]
}

/// Dot product summed in eight lanes, which the compiler can turn into vector code.
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let (a_chunks, a_rest) = a.as_chunks::<8>();
    let (b_chunks, b_rest) = b.as_chunks::<8>();
    let mut lanes = [0.0_f64; 8];
    for (ca, cb) in a_chunks.iter().zip(b_chunks) {
        for ((lane, x), y) in lanes.iter_mut().zip(ca).zip(cb) {
            *lane += x * y;
        }
    }
    let tail: f64 = a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum();
    lanes.iter().sum::<f64>() + tail
}

/// `y += k * x`.
fn axpy(y: &mut [f64], k: f64, x: &[f64]) {
    for (y, x) in y.iter_mut().zip(x) {
        *y += k * x;
    }
}

/// `out = weight * input + bias` for a row-major matrix.
fn affine(params: &[f64], weight: usize, input: &[f64], out: &mut [f64]) {
    let rows = tensor(params, weight).chunks_exact(input.len());
    for ((o, row), bias) in out.iter_mut().zip(rows).zip(tensor(params, weight + 1)) {
        *o = dot(row, input) + bias;
    }
}

/// Backward pass of [`affine`]: adds the parameter gradients and adds `weight^T * d_out` to `d_input`.
fn affine_back(
    params: &[f64],
    grads: &mut [f64],
    weight: usize,
    input: &[f64],
    d_out: &[f64],
    d_input: Option<&mut [f64]>,
) {
    for (row, d) in tensor_mut(grads, weight).chunks_exact_mut(input.len()).zip(d_out) {
        axpy(row, *d, input);
    }
    axpy(tensor_mut(grads, weight + 1), 1.0, d_out);
    if let Some(d_input) = d_input {
        for (row, d) in tensor(params, weight).chunks_exact(input.len()).zip(d_out) {
            axpy(d_input, *d, row);
        }
    }
}

fn silu(x: f64) -> f64 {
    x / (1.0 + (-x).exp())
}

fn silu_slope(x: f64) -> f64 {
    let s = 1.0 / (1.0 + (-x).exp());
    s + x * s * (1.0 - s)
}

const GELU_CUBIC: f64 = 0.044715;

fn gelu_scale() -> f64 {
    (2.0 / std::f64::consts::PI).sqrt()
}

fn gelu(x: f64) -> f64 {
    0.5 * x * (1.0 + (gelu_scale() * (x + GELU_CUBIC * x * x * x)).tanh())
}

fn gelu_slope(x: f64) -> f64 {
    let t = (gelu_scale() * (x + GELU_CUBIC * x * x * x)).tanh();
    0.5 * (1.0 + t) + 0.5 * x * (1.0 - t * t) * gelu_scale() * (1.0 + 3.0 * GELU_CUBIC * x * x)
}

/// Layer normalization over one row: writes the normalized row `z` and the output `z * gain + bias`, and
/// returns the inverse deviation.
fn layer_norm(params: &[f64], gain: usize, eps: f64, x: &[f64], z: &mut [f64], out: &mut [f64]) -> f64 {
    let inv_n = 1.0 / x.len() as f64;
    let mean = x.iter().sum::<f64>() * inv_n;
    let variance = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() * inv_n;
    let inv_deviation = 1.0 / (variance + eps).sqrt();
    let gains = tensor(params, gain);
    let biases = tensor(params, gain + 1);
    for (((z, o), v), (g, b)) in z.iter_mut().zip(out).zip(x).zip(gains.iter().zip(biases)) {
        *z = (v - mean) * inv_deviation;
        *o = *z * g + b;
    }
    inv_deviation
}

/// Backward pass of [`layer_norm`]: adds the parameter gradients and adds the input gradient to `d_x`.
fn layer_norm_back(
    params: &[f64],
    grads: &mut [f64],
    gain: usize,
    z: &[f64],
    inv_deviation: f64,
    d_out: &[f64],
    d_x: &mut [f64],
) {
    for ((g, d), z) in tensor_mut(grads, gain).iter_mut().zip(d_out).zip(z) {
        *g += d * z;
    }
    axpy(tensor_mut(grads, gain + 1), 1.0, d_out);
    let gains = tensor(params, gain);
    let inv_n = 1.0 / z.len() as f64;
    let mut mean = 0.0;
    let mut along = 0.0;
    for ((d, g), z) in d_out.iter().zip(gains).zip(z) {
        mean += d * g;
        along += d * g * z;
    }
    mean *= inv_n;
    along *= inv_n;
    for (((dx, d), g), z) in d_x.iter_mut().zip(d_out).zip(gains).zip(z) {
        *dx += (d * g - mean - z * along) * inv_deviation;
    }
}

/// Encoder input rows of one garment, nine numbers per vertex.
///
/// Mirrors the runtime: gradients divided by the gradient RMS, the last update divided by its own scale,
/// everything soft-clipped, and zeros for pinned vertices.
#[must_use]
pub fn encode_inputs(
    grad: &[DVec3],
    prev_grad: &[DVec3],
    prev_update: &[DVec3],
    prev_log_scale: [f64; 3],
    pinned: &[bool],
    rms_eps: f64,
) -> Vec<f64> {
    let (rms, _) = gradient_rms(grad, pinned, rms_eps);
    let prev_scale = DVec3::from_array(prev_log_scale.map(f64::exp));
    let mut rows = vec![0.0; grad.len() * I];
    for (i, row) in rows.as_chunks_mut::<I>().0.iter_mut().enumerate() {
        if pinned[i] {
            continue;
        }
        let parts = [grad[i] / rms, prev_grad[i] / rms, prev_update[i] / prev_scale];
        for (slot, value) in row.iter_mut().zip(parts.iter().flat_map(|p| p.to_array())) {
            *slot = 10.0 * (value / 10.0).tanh();
        }
    }
    rows
}

/// Activations of one forward pass over one garment.
#[derive(Debug, Clone)]
pub struct NetTape {
    n: usize,
    ln_eps: f64,
    input: Vec<f64>,
    encoder_pre: Vec<f64>,
    encoder_act: Vec<f64>,
    encoded: Vec<f64>,
    norm1_z: Vec<f64>,
    norm1_out: Vec<f64>,
    norm1_inv: Vec<f64>,
    neighbor_mean: Vec<f64>,
    passed: Vec<f64>,
    norm2_z: Vec<f64>,
    norm2_out: Vec<f64>,
    norm2_inv: Vec<f64>,
    mlp_pre: Vec<f64>,
    mlp_act: Vec<f64>,
    mixed: Vec<f64>,
    norm3_z: Vec<f64>,
    norm3_out: Vec<f64>,
    norm3_inv: Vec<f64>,
    direction_pre: Vec<f64>,
    direction_act: Vec<f64>,
    direction: Vec<f64>,
    pooled: [f64; H],
    scale_pre: [f64; H],
    scale_act: [f64; H],
    /// `tanh` of half the scale head's output.
    scale_half_tanh: [f64; O],
}

impl NetTape {
    /// Runs the full forward pass on `input` ([`encode_inputs`]) with `params` in `TENSORS` order.
    ///
    /// # Panics
    /// When `params` or `input` has the wrong length.
    #[must_use]
    pub fn forward(params: &[f64], graph: &NetGraph, input: Vec<f64>, ln_eps: f64) -> Self {
        let n = graph.vertex_count();
        assert_eq!(params.len(), NET_PARAM_COUNT, "parameter count");
        assert_eq!(input.len(), n * I, "encoder input length");
        let rows = |width: usize| vec![0.0; n * width];
        let mut tape = Self {
            n,
            ln_eps,
            input,
            encoder_pre: rows(H),
            encoder_act: rows(H),
            encoded: rows(H),
            norm1_z: rows(H),
            norm1_out: rows(H),
            norm1_inv: rows(1),
            neighbor_mean: rows(H),
            passed: rows(H),
            norm2_z: rows(H),
            norm2_out: rows(H),
            norm2_inv: rows(1),
            mlp_pre: rows(M),
            mlp_act: rows(M),
            mixed: rows(H),
            norm3_z: rows(H),
            norm3_out: rows(H),
            norm3_inv: rows(1),
            direction_pre: rows(H),
            direction_act: rows(H),
            direction: rows(O),
            pooled: [0.0; H],
            scale_pre: [0.0; H],
            scale_act: [0.0; H],
            scale_half_tanh: [0.0; O],
        };
        tape.run_from(0, params, graph);
        tape
    }

    /// Recomputes every stage from `stage` on, reading the kept activations of the stages before it.
    pub fn run_from(&mut self, stage: usize, params: &[f64], graph: &NetGraph) {
        for s in stage..STAGE_COUNT {
            match s {
                0 => self.run_encoder(params),
                1 => self.run_messages(params, graph),
                2 => self.run_norm2(params),
                3 => self.run_mlp_in(params),
                4 => self.run_mlp_out(params),
                5 => self.run_output_norm(params),
                6 => {
                    for i in 0..self.n {
                        let pre = &mut self.direction_pre[i * H..][..H];
                        affine(
                            params,
                            T_DIRECTION_HEAD_0_WEIGHT,
                            &self.norm3_out[i * H..][..H],
                            pre,
                        );
                        for (a, p) in self.direction_act[i * H..][..H].iter_mut().zip(pre) {
                            *a = silu(*p);
                        }
                    }
                }
                7 => {
                    for i in 0..self.n {
                        let out = &mut self.direction[i * O..][..O];
                        affine(
                            params,
                            T_DIRECTION_HEAD_2_WEIGHT,
                            &self.direction_act[i * H..][..H],
                            out,
                        );
                        for v in out {
                            *v = v.tanh();
                        }
                    }
                }
                8 => {
                    affine(params, T_SCALE_HEAD_0_WEIGHT, &self.pooled, &mut self.scale_pre);
                    self.scale_act = self.scale_pre.map(silu);
                }
                _ => {
                    affine(
                        params,
                        T_SCALE_HEAD_2_WEIGHT,
                        &self.scale_act,
                        &mut self.scale_half_tanh,
                    );
                    self.scale_half_tanh = self.scale_half_tanh.map(|v| (0.5 * v).tanh());
                }
            }
        }
    }

    fn run_encoder(&mut self, params: &[f64]) {
        for i in 0..self.n {
            let pre = &mut self.encoder_pre[i * H..][..H];
            affine(params, T_INPUT_ENCODER_0_WEIGHT, &self.input[i * I..][..I], pre);
            let act = &mut self.encoder_act[i * H..][..H];
            for (a, p) in act.iter_mut().zip(pre) {
                *a = silu(*p);
            }
            affine(
                params,
                T_INPUT_ENCODER_2_WEIGHT,
                act,
                &mut self.encoded[i * H..][..H],
            );
        }
    }

    fn run_messages(&mut self, params: &[f64], graph: &NetGraph) {
        for i in 0..self.n {
            self.norm1_inv[i] = layer_norm(
                params,
                T_BLOCK_NORM1_WEIGHT,
                self.ln_eps,
                &self.encoded[i * H..][..H],
                &mut self.norm1_z[i * H..][..H],
                &mut self.norm1_out[i * H..][..H],
            );
        }
        for i in 0..self.n {
            let mean = &mut self.neighbor_mean[i * H..][..H];
            mean.fill(0.0);
            let neighbors = graph.neighbors(i);
            if !neighbors.is_empty() {
                let share = 1.0 / neighbors.len() as f64;
                for &j in neighbors {
                    axpy(mean, share, &self.norm1_out[j as usize * H..][..H]);
                }
            }
            let out = &mut self.passed[i * H..][..H];
            affine(params, T_BLOCK_MSG_PROJ_WEIGHT, mean, out);
            axpy(out, 1.0, &self.encoded[i * H..][..H]);
        }
    }

    fn run_norm2(&mut self, params: &[f64]) {
        for i in 0..self.n {
            self.norm2_inv[i] = layer_norm(
                params,
                T_BLOCK_NORM2_WEIGHT,
                self.ln_eps,
                &self.passed[i * H..][..H],
                &mut self.norm2_z[i * H..][..H],
                &mut self.norm2_out[i * H..][..H],
            );
        }
    }

    fn run_mlp_in(&mut self, params: &[f64]) {
        for i in 0..self.n {
            let pre = &mut self.mlp_pre[i * M..][..M];
            affine(params, T_BLOCK_MLP_0_WEIGHT, &self.norm2_out[i * H..][..H], pre);
            for (a, p) in self.mlp_act[i * M..][..M].iter_mut().zip(pre) {
                *a = gelu(*p);
            }
        }
    }

    fn run_mlp_out(&mut self, params: &[f64]) {
        for i in 0..self.n {
            let out = &mut self.mixed[i * H..][..H];
            affine(params, T_BLOCK_MLP_2_WEIGHT, &self.mlp_act[i * M..][..M], out);
            axpy(out, 1.0, &self.passed[i * H..][..H]);
        }
    }

    fn run_output_norm(&mut self, params: &[f64]) {
        self.pooled = [0.0; H];
        for i in 0..self.n {
            self.norm3_inv[i] = layer_norm(
                params,
                T_OUTPUT_NORM_WEIGHT,
                self.ln_eps,
                &self.mixed[i * H..][..H],
                &mut self.norm3_z[i * H..][..H],
                &mut self.norm3_out[i * H..][..H],
            );
            axpy(&mut self.pooled, 1.0, &self.norm3_out[i * H..][..H]);
        }
        let share = 1.0 / self.n.max(1) as f64;
        self.pooled = self.pooled.map(|v| v * share);
    }

    /// Step direction of vertex `i`, each component in `(-1, 1)`.
    #[must_use]
    pub fn direction(&self, i: usize) -> DVec3 {
        DVec3::from_slice(&self.direction[i * O..])
    }

    /// Change of the log step scale per axis, in `(-3, 1)`.
    #[must_use]
    pub fn increment(&self) -> [f64; 3] {
        self.scale_half_tanh.map(|t| 2.0 * t - 1.0)
    }

    /// Adds the gradient of a loss with respect to every parameter to `grads`.
    ///
    /// `d_direction` and `d_increment` are the loss gradients with respect to [`NetTape::direction`] and
    /// [`NetTape::increment`]. The encoder inputs are constants: no gradient flows into earlier iterations.
    ///
    /// # Panics
    /// When `grads` or `d_direction` has the wrong length.
    pub fn backward(
        &self,
        params: &[f64],
        graph: &NetGraph,
        d_direction: &[DVec3],
        d_increment: [f64; 3],
        grads: &mut [f64],
    ) {
        assert_eq!(grads.len(), NET_PARAM_COUNT, "gradient count");
        assert_eq!(d_direction.len(), self.n, "direction gradient length");
        let d_pooled = self.back_scale_head(params, d_increment, grads);
        let pool_share = 1.0 / self.n.max(1) as f64;

        // Direction head to block, vertex by vertex. `d_norm1` gathers what the neighbors send back.
        let mut d_encoded = vec![0.0; self.n * H];
        let mut d_norm1 = vec![0.0; self.n * H];
        let mut d_mlp = vec![0.0; M];
        for i in 0..self.n {
            let row = |v: &[f64]| -> [f64; H] { std::array::from_fn(|k| v[i * H + k]) };
            let mut d_out = [0.0; O];
            for (k, d) in d_out.iter_mut().enumerate() {
                let t = self.direction[i * O + k];
                *d = d_direction[i][k] * (1.0 - t * t);
            }
            let mut d_act = [0.0; H];
            affine_back(
                params,
                grads,
                T_DIRECTION_HEAD_2_WEIGHT,
                &self.direction_act[i * H..][..H],
                &d_out,
                Some(&mut d_act),
            );
            for (d, p) in d_act.iter_mut().zip(row(&self.direction_pre)) {
                *d *= silu_slope(p);
            }
            let mut d_norm3 = d_pooled.map(|d| d * pool_share);
            affine_back(
                params,
                grads,
                T_DIRECTION_HEAD_0_WEIGHT,
                &self.norm3_out[i * H..][..H],
                &d_act,
                Some(&mut d_norm3),
            );

            let mut d_mixed = [0.0; H];
            layer_norm_back(
                params,
                grads,
                T_OUTPUT_NORM_WEIGHT,
                &self.norm3_z[i * H..][..H],
                self.norm3_inv[i],
                &d_norm3,
                &mut d_mixed,
            );

            d_mlp.fill(0.0);
            affine_back(
                params,
                grads,
                T_BLOCK_MLP_2_WEIGHT,
                &self.mlp_act[i * M..][..M],
                &d_mixed,
                Some(&mut d_mlp),
            );
            for (d, p) in d_mlp.iter_mut().zip(&self.mlp_pre[i * M..][..M]) {
                *d *= gelu_slope(*p);
            }
            let mut d_norm2 = [0.0; H];
            affine_back(
                params,
                grads,
                T_BLOCK_MLP_0_WEIGHT,
                &self.norm2_out[i * H..][..H],
                &d_mlp,
                Some(&mut d_norm2),
            );
            let mut d_passed = d_mixed;
            layer_norm_back(
                params,
                grads,
                T_BLOCK_NORM2_WEIGHT,
                &self.norm2_z[i * H..][..H],
                self.norm2_inv[i],
                &d_norm2,
                &mut d_passed,
            );

            d_encoded[i * H..][..H].copy_from_slice(&d_passed);
            let mut d_mean = [0.0; H];
            affine_back(
                params,
                grads,
                T_BLOCK_MSG_PROJ_WEIGHT,
                &self.neighbor_mean[i * H..][..H],
                &d_passed,
                Some(&mut d_mean),
            );
            let neighbors = graph.neighbors(i);
            if !neighbors.is_empty() {
                let share = 1.0 / neighbors.len() as f64;
                for &j in neighbors {
                    axpy(&mut d_norm1[j as usize * H..][..H], share, &d_mean);
                }
            }
        }

        for i in 0..self.n {
            let d_encoded = &mut d_encoded[i * H..][..H];
            layer_norm_back(
                params,
                grads,
                T_BLOCK_NORM1_WEIGHT,
                &self.norm1_z[i * H..][..H],
                self.norm1_inv[i],
                &d_norm1[i * H..][..H],
                d_encoded,
            );
            let mut d_act = [0.0; H];
            affine_back(
                params,
                grads,
                T_INPUT_ENCODER_2_WEIGHT,
                &self.encoder_act[i * H..][..H],
                d_encoded,
                Some(&mut d_act),
            );
            for (d, p) in d_act.iter_mut().zip(&self.encoder_pre[i * H..][..H]) {
                *d *= silu_slope(*p);
            }
            affine_back(
                params,
                grads,
                T_INPUT_ENCODER_0_WEIGHT,
                &self.input[i * I..][..I],
                &d_act,
                None,
            );
        }
    }

    /// Backward pass of the scale head; returns the gradient with respect to the pooled features.
    fn back_scale_head(&self, params: &[f64], d_increment: [f64; 3], grads: &mut [f64]) -> [f64; H] {
        // d/dv (2 tanh(v / 2) - 1) = 1 - tanh(v / 2)^2
        let d_out: [f64; O] =
            std::array::from_fn(|k| d_increment[k] * (1.0 - self.scale_half_tanh[k].powi(2)));
        let mut d_act = [0.0; H];
        affine_back(
            params,
            grads,
            T_SCALE_HEAD_2_WEIGHT,
            &self.scale_act,
            &d_out,
            Some(&mut d_act),
        );
        for (d, p) in d_act.iter_mut().zip(self.scale_pre) {
            *d *= silu_slope(p);
        }
        let mut d_pooled = [0.0; H];
        affine_back(
            params,
            grads,
            T_SCALE_HEAD_0_WEIGHT,
            &self.pooled,
            &d_act,
            Some(&mut d_pooled),
        );
        d_pooled
    }
}
