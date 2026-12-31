// SPDX-License-Identifier: MPL-2.0
//! Step truncation for learned cloth: the limit that keeps a solver step from carrying cloth through
//! cloth or through the body (spec 55 § 11.5).
//!
//! Every listed contact pair is split by a plane through the midpoint of its two closest points, normal
//! to the line between them. The point (or first edge) keeps to one side and the triangle (or second
//! edge) to the other, each by half the contact thickness. A vertex whose proposed step would leave its
//! side has its step fraction lowered to `gamma` times the fraction that reaches the boundary; a vertex
//! takes the smallest fraction over all its pairs and all analytic proxies. Every vertex of a pair then
//! stays inside a convex region for the whole step, so the pair cannot cross.
//!
//! Pairs that are not listed were at least the query radius apart at the last pair refresh. The step is
//! therefore also clamped into a ball of `truncation_radius` (less than half the query radius) around
//! each vertex's position at that refresh, which keeps unlisted pairs apart until the next refresh. A
//! refresh is requested whenever a step was cut or a vertex is `refresh_radius` or more from its
//! reference.
//!
//! Pinned vertices take their proposed position unchanged: they follow their pose target. Body mesh
//! vertices and proxies do not move within a truncated step.
//!
//! [`truncate_cpu`] is the CPU `f64` reference. With the `cloth-gpu` feature, `GpuDat` runs the same
//! steps as `wgpu` compute passes; the per-vertex minimum is an unsigned `atomicMin` over the bit
//! patterns of the step fractions, which order like the values because the fractions are never negative.

use glam::{DVec3, Vec3};

use super::contact::{
    BodyProxy, ContactMesh, ContactPairs, ContactParams, MAX_BODY_PROXIES, PARALLEL_SEGMENTS, Stencil,
    for_each_stencil, segment_parameter, stencil_weights,
};
use super::{DEFAULT_DAT_GAMMA, DEFAULT_REFRESH_RADIUS, DEFAULT_TRUNCATION_RADIUS};

/// Default separation kept between the two sides of a contact pair by truncation, in meters.
pub const DEFAULT_CONTACT_THICKNESS: f32 = 0.001;

/// Distances below this have no usable direction, in meters.
const MIN_DISTANCE: f64 = 1e-7;
/// Squared normal lengths below this are treated as zero.
const TINY: f64 = 1e-30;
/// `(file name, WGSL source)` of every truncation compute shader, for shader checks.
pub const DAT_SHADERS: &[(&str, &str)] = &[
    ("dat-vt.wgsl", include_str!("shaders/dat-vt.wgsl")),
    ("dat-ee.wgsl", include_str!("shaders/dat-ee.wgsl")),
    ("dat-apply.wgsl", include_str!("shaders/dat-apply.wgsl")),
];

/// Limits of the truncated step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DatParams {
    /// Part of the way to a pair's boundary a vertex may travel in one step, in `(0, 1]`.
    pub gamma: f32,
    /// Radius of the ball around a vertex's reference position that it may not leave, in meters.
    pub truncation_radius: f32,
    /// Distance from the reference position at which a pair refresh is requested, in meters.
    pub refresh_radius: f32,
    /// Separation kept between the two sides of a pair, in meters. A pair that starts closer keeps the
    /// gap it has: its vertices may move apart but not toward each other.
    pub contact_thickness: f32,
}

impl Default for DatParams {
    fn default() -> Self {
        Self {
            gamma: DEFAULT_DAT_GAMMA,
            truncation_radius: DEFAULT_TRUNCATION_RADIUS,
            refresh_radius: DEFAULT_REFRESH_RADIUS,
            contact_thickness: DEFAULT_CONTACT_THICKNESS,
        }
    }
}

impl DatParams {
    /// Whether every limit is finite and in range.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.gamma > 0.0
            && self.gamma <= 1.0
            && self.truncation_radius.is_finite()
            && self.truncation_radius > 0.0
            && self.refresh_radius.is_finite()
            && self.refresh_radius > 0.0
            && self.contact_thickness.is_finite()
            && self.contact_thickness >= 0.0
    }
}

/// Truncation limits in GPU uniform layout (WGSL `DatParams`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuDatParams {
    /// `vertex_count, pair_capacity, unused, flags` (bit 0: the first pair index is a body vertex,
    /// bit 1: the second is a body primitive).
    pub counts: [u32; 4],
    /// `body_base, unused, unused, unused`: offset of the body points in the auxiliary point buffer.
    pub bases: [u32; 4],
    /// `gamma, truncation_radius, refresh_radius, contact_thickness`.
    pub limits: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuDatParams>() == 48);

/// Positions one truncated step works from.
#[derive(Debug, Clone, Copy)]
pub struct DatState<'a> {
    /// Current cloth positions.
    pub positions: &'a [Vec3],
    /// Cloth positions the solver proposes.
    pub proposal: &'a [Vec3],
    /// Cloth positions at the last pair refresh.
    pub x_ref: &'a [Vec3],
    /// Body mesh positions.
    pub body: &'a [Vec3],
    /// Analytic body proxies.
    pub proxies: &'a [BodyProxy],
}

/// Result of one truncated step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DatOutput {
    /// Accepted cloth positions.
    pub next: Vec<Vec3>,
    /// Step fraction of each vertex before the ball clamp, in `[0, 1]`.
    pub alpha: Vec<f32>,
    /// Whether the pair lists must be rebuilt before the next step.
    pub refresh_needed: bool,
}

/// Lowers `alpha` when a step would take a vertex out of its half-space. `s_curr` and `s_next` are the
/// vertex's signed distances into the half-space before and after the full step.
fn lower(alpha: &mut f64, gamma: f64, s_curr: f64, s_next: f64) {
    if s_next < 0.0 && s_next < s_curr {
        let fraction = (gamma * s_curr.max(0.0) / (s_curr - s_next)).clamp(0.0, 1.0);
        *alpha = alpha.min(fraction);
    }
}

/// Unit normal of a pair's separating plane, from the second side toward the first, with the distance
/// between the closest points and the weights of the stencil's points.
///
/// When the two sides touch, the geometric normal (of the triangle, or common to both edges) stands in,
/// pointing to the side the first primitive was on at the last pair refresh (`was`). `None` when no
/// normal can be told.
fn pair_normal(edge_edge: bool, now: &[DVec3; 4], was: &[DVec3; 4]) -> Option<(DVec3, f64, [f64; 4])> {
    let (weights, delta) = stencil_weights(edge_edge, now);
    let distance = delta.length();
    if distance >= MIN_DISTANCE {
        return Some((delta / distance, distance, weights));
    }
    let (first, second) = if edge_edge {
        (now[1] - now[0], now[3] - now[2])
    } else {
        (now[2] - now[1], now[3] - now[1])
    };
    let across = first.cross(second);
    let squared = across.length_squared();
    let floor = if edge_edge {
        (PARALLEL_SEGMENTS * first.length_squared() * second.length_squared()).max(TINY)
    } else {
        TINY
    };
    if squared.is_nan() || squared <= floor {
        return None;
    }
    let offset = weights[0] * was[0] + weights[1] * was[1] + weights[2] * was[2] + weights[3] * was[3];
    let side = offset.dot(across);
    if side == 0.0 || side.is_nan() {
        return None;
    }
    Some((across * (side.signum() / squared.sqrt()), distance, weights))
}

/// Applies the half-space limits of one pair to the step fractions of its cloth vertices.
fn limit_pair(
    stencil: &Stencil,
    now: &[DVec3; 4],
    was: &[DVec3; 4],
    moves: &[DVec3],
    params: &DatParams,
    alpha: &mut [f64],
) {
    let Some((normal, distance, weights)) = pair_normal(stencil.edge_edge, now, was) else {
        return;
    };
    // Half the contact thickness, or half the gap when the pair starts closer than the thickness: such a
    // pair has no room left toward the plane, so it may part but not approach.
    let pad = 0.5 * distance.min(f64::from(params.contact_thickness));
    // Points before `split` are the first side (the point, or the first edge).
    let split = if stencil.edge_edge { 2 } else { 1 };
    let mut near_first = DVec3::ZERO;
    let mut near_second = DVec3::ZERO;
    for i in 0..4 {
        if i < split {
            near_first += weights[i] * now[i];
        } else {
            near_second -= weights[i] * now[i];
        }
    }
    let owners = stencil.ids.iter().zip(&stencil.body);
    for (i, (&point, (&id, &is_body))) in now.iter().zip(owners).enumerate() {
        if is_body {
            continue;
        }
        let v = id as usize;
        let (Some(step), Some(fraction)) = (moves.get(v), alpha.get_mut(v)) else {
            continue;
        };
        let (inside, toward) = if i < split {
            ((point - near_first).dot(normal), step.dot(normal))
        } else {
            (-(point - near_second).dot(normal), -step.dot(normal))
        };
        let s_curr = inside + 0.5 * distance - pad;
        lower(fraction, f64::from(params.gamma), s_curr, s_curr + toward);
    }
}

/// Truncates the step from `state.positions` to `state.proposal` (spec 55 § 11.5).
///
/// `pairs` are the pair lists extracted at `state.x_ref`. Vertices beyond the shortest of the three
/// cloth position slices are left out of the result; pairs that name them are skipped. A vertex whose
/// proposed position is not finite stays where it is.
#[must_use]
pub fn truncate_cpu(
    mesh: &ContactMesh,
    pairs: &ContactPairs,
    params: &DatParams,
    state: &DatState<'_>,
) -> DatOutput {
    let n = mesh
        .vertex_count
        .min(state.positions.len())
        .min(state.proposal.len())
        .min(state.x_ref.len());
    let x: Vec<DVec3> = state.positions[..n].iter().map(|p| p.as_dvec3()).collect();
    let reference: Vec<DVec3> = state.x_ref[..n].iter().map(|p| p.as_dvec3()).collect();
    let body: Vec<DVec3> = state.body.iter().map(|p| p.as_dvec3()).collect();
    let moves: Vec<DVec3> = (0..n).map(|i| state.proposal[i].as_dvec3() - x[i]).collect();
    let gamma = f64::from(params.gamma);
    let half_thickness = 0.5 * f64::from(params.contact_thickness);
    let mut alpha = vec![1.0_f64; n];

    // Only the stencil indices matter here, so the contact material is left at its defaults.
    let material = ContactParams::for_vertex_count(n);
    for_each_stencil(mesh, &material, pairs, |stencil| {
        if let (Some(now), Some(was)) = (stencil.gather(&x, &body), stencil.gather(&reference, &body)) {
            limit_pair(stencil, &now, &was, &moves, params, &mut alpha);
        }
    });

    let active = || {
        state
            .proxies
            .iter()
            .filter(|proxy| proxy.radius >= 0.0)
            .take(MAX_BODY_PROXIES)
    };
    for i in 0..n {
        for proxy in active() {
            let (a, b) = (proxy.a.as_dvec3(), proxy.b.as_dvec3());
            let away = x[i] - (a + segment_parameter(x[i], a, b) * (b - a));
            let distance = away.length();
            let gap = distance - f64::from(proxy.radius);
            if distance < MIN_DISTANCE || gap.is_nan() || gap <= 0.0 {
                continue;
            }
            // The vertex keeps outside the plane that touches the proxy below it.
            let normal = away / distance;
            // Room down to half the contact thickness above the surface; none when already closer.
            let s_curr = gap - half_thickness.min(gap);
            lower(&mut alpha[i], gamma, s_curr, s_curr + moves[i].dot(normal));
        }
    }

    let radius = f64::from(params.truncation_radius);
    let refresh_radius = f64::from(params.refresh_radius);
    let mut out = DatOutput {
        next: Vec::with_capacity(n),
        alpha: Vec::with_capacity(n),
        refresh_needed: false,
    };
    for i in 0..n {
        let fraction = alpha[i] as f32;
        out.alpha.push(fraction);
        if !state.proposal[i].is_finite() {
            out.next.push(state.positions[i]);
            continue;
        }
        let wanted = state.proposal[i].as_dvec3();
        let mut landed = wanted;
        if mesh.vertex_pinned.get(i) != Some(&true) {
            let moved = if fraction >= 1.0 {
                moves[i]
            } else {
                alpha[i] * moves[i]
            };
            let candidate = if fraction >= 1.0 { wanted } else { x[i] + moved };
            landed = candidate;
            if (candidate - reference[i]).length() > radius {
                // Largest part of the step that stays inside the ball; none of it when the vertex is
                // already outside.
                let from_ref = x[i] - reference[i];
                let qa = moved.dot(moved);
                let qb = from_ref.dot(moved);
                let qc = from_ref.dot(from_ref) - radius * radius;
                let part = if qc < 0.0 {
                    ((-qb + (qb * qb - qa * qc).max(0.0).sqrt()) / qa.max(1e-20)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                landed = x[i] + part * moved;
            }
        }
        let displacement = (landed - reference[i]).length();
        if fraction < 1.0 || displacement.is_nan() || displacement >= refresh_radius {
            out.refresh_needed = true;
        }
        out.next.push(landed.as_vec3());
    }
    out
}

// ---------------------------------------------------------------------------------------------------------
// GPU passes
// ---------------------------------------------------------------------------------------------------------

#[cfg(feature = "cloth-gpu")]
pub use gpu::GpuDat;

#[cfg(feature = "cloth-gpu")]
mod gpu {
    use glam::Vec3;
    use tracing::debug_span;

    use super::{DAT_SHADERS, DatParams, GpuDatParams};
    use crate::cloth::learned::LearnedEnergyError;
    use crate::cloth::learned::contact::{GpuContact, layout_entries, read_buffer_vec3s, write_points};
    use crate::cloth::learned::gpu_energy::LearnedEnergyBuffers;
    use crate::cloth::learned::lbvh::{
        Kernels, bind_buffers, build_kernels, dispatch, read_buffer_words, storage_buffer, uniform_buffer,
    };

    /// Bytes of one `vec4<f32>` point.
    const POINT_BYTES: u64 = 16;
    /// `DatParams.counts.w` bit: the first pair index is a body vertex.
    const POINT_IS_BODY: u32 = 1;
    /// `DatParams.counts.w` bit: the second pair index is a body primitive.
    const TARGET_IS_BODY: u32 = 2;

    /// The truncation pass of one pair set.
    struct SetPass {
        edge_edge: bool,
        groups: u32,
        bind_group: wgpu::BindGroup,
    }

    /// GPU step truncation for one garment.
    ///
    /// The object reads the pair lists, reference positions, body points and proxies of the
    /// [`GpuContact`] it was created with, and the cloth positions and status words of the energy
    /// buffers. One truncated step: upload the proposed positions with [`GpuDat::write_proposal`],
    /// encode [`GpuDat::encode_truncate`], then either read the accepted positions back or copy them
    /// over the cloth positions with [`GpuDat::encode_accept`].
    pub struct GpuDat {
        vertex_count: u32,
        vertex_groups: u32,
        positions: wgpu::Buffer,
        proposal: wgpu::Buffer,
        vertex_alpha: wgpu::Buffer,
        x_next: wgpu::Buffer,
        vt_kernels: Kernels,
        ee_kernels: Kernels,
        apply_kernels: Kernels,
        set_passes: Vec<SetPass>,
        apply_group: wgpu::BindGroup,
    }

    impl GpuDat {
        /// Creates the truncation buffers and passes for `contact`, whose cloth positions live in
        /// `energy`.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::InvalidMesh`] when a limit of `params` is out of range and
        /// [`LearnedEnergyError::StateLengthMismatch`] when `energy` holds a different number of
        /// vertices than `contact`.
        pub fn new(
            device: &wgpu::Device,
            contact: &GpuContact,
            energy: &LearnedEnergyBuffers,
            params: &DatParams,
        ) -> Result<Self, LearnedEnergyError> {
            if !params.is_valid() {
                return Err(LearnedEnergyError::InvalidMesh(
                    "truncation limits out of range".to_owned(),
                ));
            }
            let vertex_count = contact.vertex_count;
            if energy.vertex_count != vertex_count {
                return Err(LearnedEnergyError::StateLengthMismatch {
                    field: "positions",
                    expected: vertex_count as usize,
                    actual: energy.vertex_count as usize,
                });
            }
            let words = u64::from(vertex_count);
            let proposal = storage_buffer(device, "cloth_dat_proposal", 4 * words);
            let x_next = storage_buffer(device, "cloth_dat_next", 4 * words);
            let vertex_alpha = storage_buffer(device, "cloth_dat_alpha", words);

            let source = |index: usize| DAT_SHADERS[index].1;
            let vt_kernels = build_kernels(
                device,
                "cloth_dat_vt",
                source(0),
                &["dat_vt"],
                &layout_entries(6, 1),
            );
            let ee_kernels = build_kernels(
                device,
                "cloth_dat_ee",
                source(1),
                &["dat_ee"],
                &layout_entries(7, 1),
            );
            let apply_kernels = build_kernels(
                device,
                "cloth_dat_apply",
                source(2),
                &["alpha_reset", "apply_main"],
                &layout_entries(5, 3),
            );

            let uniform = |label: &str, capacity: u32, flags: u32| {
                let packed = GpuDatParams {
                    counts: [vertex_count, capacity, 0, flags],
                    bases: [vertex_count, 0, 0, 0],
                    limits: [
                        params.gamma,
                        params.truncation_radius,
                        params.refresh_radius,
                        params.contact_thickness,
                    ],
                };
                uniform_buffer(device, label, bytemuck::bytes_of(&packed))
            };

            let mut set_passes = Vec::new();
            for set in contact.sets.iter().filter(|set| set.active) {
                let flags = if set.point_is_body { POINT_IS_BODY } else { 0 }
                    | if set.target_is_body { TARGET_IS_BODY } else { 0 };
                let set_params = uniform("cloth_dat_set", set.capacity, flags);
                let bind_group = if set.edge_edge {
                    bind_buffers(
                        device,
                        "cloth_dat_ee",
                        &ee_kernels,
                        &[
                            &set_params,
                            &energy.positions,
                            &proposal,
                            &contact.x_ref,
                            &contact.aux,
                            &contact.cloth_edges,
                            &set.prims,
                            &set.pairs,
                            &vertex_alpha,
                        ],
                    )
                } else {
                    bind_buffers(
                        device,
                        "cloth_dat_vt",
                        &vt_kernels,
                        &[
                            &set_params,
                            &energy.positions,
                            &proposal,
                            &contact.x_ref,
                            &contact.aux,
                            &set.prims,
                            &set.pairs,
                            &vertex_alpha,
                        ],
                    )
                };
                set_passes.push(SetPass {
                    edge_edge: set.edge_edge,
                    groups: set.groups,
                    bind_group,
                });
            }

            let apply_params = uniform("cloth_dat_apply", 0, 0);
            let apply_group = bind_buffers(
                device,
                "cloth_dat_apply",
                &apply_kernels,
                &[
                    &apply_params,
                    &energy.positions,
                    &proposal,
                    &contact.x_ref,
                    &contact.contact_static,
                    &contact.proxies,
                    &vertex_alpha,
                    &x_next,
                    &energy.status,
                ],
            );

            Ok(Self {
                vertex_count,
                vertex_groups: contact.vertex_groups,
                positions: energy.positions.clone(),
                proposal,
                vertex_alpha,
                x_next,
                vt_kernels,
                ee_kernels,
                apply_kernels,
                set_passes,
                apply_group,
            })
        }

        /// Uploads the positions the solver proposes for this step.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::StateLengthMismatch`] when `proposal` does not hold one
        /// position per cloth vertex.
        pub fn write_proposal(
            &self,
            queue: &wgpu::Queue,
            proposal: &[Vec3],
        ) -> Result<(), LearnedEnergyError> {
            if proposal.len() != self.vertex_count as usize {
                return Err(LearnedEnergyError::StateLengthMismatch {
                    field: "proposal",
                    expected: self.vertex_count as usize,
                    actual: proposal.len(),
                });
            }
            write_points(queue, &self.proposal, 0, proposal);
            Ok(())
        }

        /// Encodes one truncated step: reset the step fractions, lower them pair set by pair set, then
        /// write the accepted positions and raise the refresh flag in the status words when needed.
        ///
        /// # Errors
        ///
        /// The passes cannot fail at present; the result is kept so that a later dispatch limit does not
        /// change the signature.
        pub fn encode_truncate(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_truncate").entered();
            dispatch(
                encoder,
                "cloth_dat_alpha_reset",
                &self.apply_kernels,
                0,
                &self.apply_group,
                self.vertex_groups,
            );
            for pass in &self.set_passes {
                let (label, kernels) = if pass.edge_edge {
                    ("cloth_dat_ee", &self.ee_kernels)
                } else {
                    ("cloth_dat_vt", &self.vt_kernels)
                };
                dispatch(encoder, label, kernels, 0, &pass.bind_group, pass.groups);
            }
            dispatch(
                encoder,
                "cloth_dat_apply",
                &self.apply_kernels,
                1,
                &self.apply_group,
                self.vertex_groups,
            );
            Ok(())
        }

        /// Encodes the copy of the accepted positions over the cloth positions.
        pub fn encode_accept(&self, encoder: &mut wgpu::CommandEncoder) {
            encoder.copy_buffer_to_buffer(
                &self.x_next,
                0,
                &self.positions,
                0,
                u64::from(self.vertex_count) * POINT_BYTES,
            );
        }

        /// Reads the accepted positions back to the CPU, waiting for the device.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::ReadBack`] when the buffer cannot be mapped.
        pub fn read_next(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<Vec<Vec3>, LearnedEnergyError> {
            read_buffer_vec3s(device, queue, &self.x_next, self.vertex_count as usize)
        }

        /// Reads the step fraction of every vertex back to the CPU, waiting for the device.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::ReadBack`] when the buffer cannot be mapped.
        pub fn read_alpha(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<Vec<f32>, LearnedEnergyError> {
            let words = read_buffer_words(device, queue, &self.vertex_alpha, u64::from(self.vertex_count))?;
            Ok(words
                .into_iter()
                .take(self.vertex_count as usize)
                .map(f32::from_bits)
                .collect())
        }
    }
}
