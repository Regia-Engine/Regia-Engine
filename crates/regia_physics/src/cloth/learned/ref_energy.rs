// SPDX-License-Identifier: MPL-2.0
//! CPU `f64` reference implementation of every learned-cloth incremental-potential energy term
//! and analytic gradient (spec 55 § 11.3).
//!
//! Sources: incremental-potential cloth energy terms from spec 55 § 11.3 (derived from NeDO
//! `energy/kernels.py` membrane stretch and dihedral bending, Grinspun et al. 2003 discrete
//! shells with rest dihedral `theta_0`, harmonic stitches, soft pose attachment, and Smith et al.
//! 2018 Stable Neo-Hookean tetrahedra). Original Rust implementation from the spec.

use glam::DVec3;

use super::{
    BEND_DEGENERATE_EPS, EnergyBreakdown, EnergyEvaluation, LearnedEnergyError, LearnedEnergyMesh,
    LearnedEnergyParams, LearnedEnergyState, MIN_VERTEX_MASS, STITCH_DEGENERATE_EPS, STRETCH_DET_EPS,
    STRETCH_J0,
};

/// Evaluates `E_inertia` and accumulates its unmasked `f64` gradient into `grad`.
pub fn inertia_energy_and_grad(
    mesh: &LearnedEnergyMesh,
    positions: &[DVec3],
    x_inertial: &[DVec3],
    params: &LearnedEnergyParams,
    grad: &mut [DVec3],
) -> f64 {
    let dt = f64::from(params.dt);
    let inv_dt_sq = 1.0 / (dt * dt);
    let mut energy = 0.0_f64;
    for (i, v) in mesh.vertices.iter().enumerate() {
        let m = f64::from(v.mass.max(MIN_VERTEX_MASS));
        let diff = positions[i] - x_inertial[i];
        let k = m * inv_dt_sq;
        energy += 0.5 * k * diff.length_squared();
        grad[i] += k * diff;
    }
    energy
}

/// Evaluates `E_gravity` and accumulates its unmasked `f64` gradient into `grad`.
pub fn gravity_energy_and_grad(
    mesh: &LearnedEnergyMesh,
    positions: &[DVec3],
    params: &LearnedEnergyParams,
    grad: &mut [DVec3],
) -> f64 {
    let g_vec = params.gravity.as_dvec3();
    let mut energy = 0.0_f64;
    for (i, v) in mesh.vertices.iter().enumerate() {
        let m = f64::from(v.mass.max(MIN_VERTEX_MASS));
        energy += -m * g_vec.dot(positions[i]);
        grad[i] += -m * g_vec;
    }
    energy
}

/// Evaluates `E_wind` and accumulates its unmasked `f64` gradient into `grad`.
pub fn wind_energy_and_grad(
    mesh: &LearnedEnergyMesh,
    positions: &[DVec3],
    f_wind: &[DVec3],
    params: &LearnedEnergyParams,
    grad: &mut [DVec3],
) -> f64 {
    let wind_scale = f64::from(params.wind_scale);
    let mut energy = 0.0_f64;
    for ((g, &pos), &wind) in grad
        .iter_mut()
        .zip(positions)
        .zip(f_wind)
        .take(mesh.vertices.len())
    {
        let fw = wind_scale * wind;
        energy += -fw.dot(pos);
        *g += -fw;
    }
    energy
}

/// Evaluates `E_stretch` across all triangles (regular `det >= 1e-20` and `det < 1e-20` linear
/// `C^1` extension) and accumulates its unmasked `f64` gradient into `grad`.
pub fn stretch_energy_and_grad(mesh: &LearnedEnergyMesh, positions: &[DVec3], grad: &mut [DVec3]) -> f64 {
    let mut energy = 0.0_f64;
    for tri in &mesh.triangles {
        let i = tri.indices[0] as usize;
        let j = tri.indices[1] as usize;
        let k = tri.indices[2] as usize;
        let dm00 = f64::from(tri.dm_inv[0]);
        let dm01 = f64::from(tri.dm_inv[1]);
        let dm10 = f64::from(tri.dm_inv[2]);
        let dm11 = f64::from(tri.dm_inv[3]);
        let area = f64::from(tri.area);
        let mu = f64::from(tri.mu);
        let bulk = f64::from(tri.bulk);

        let a = positions[j] - positions[i];
        let b = positions[k] - positions[i];
        let f0 = a * dm00 + b * dm10;
        let f1 = a * dm01 + b * dm11;

        let c = f0.cross(f1);
        let det = c.dot(c);
        let inv_i = f0.dot(f0) + f1.dot(f1);

        let (psi, dpsi_ddet) = if det >= STRETCH_DET_EPS {
            let j_val = det.sqrt();
            let psi = 0.5 * mu * (inv_i - 2.0 * j_val) + 0.5 * bulk * (j_val - 1.0) * (j_val - 1.0);
            let dpsi_ddet = (bulk * (j_val - 1.0) - mu) / (2.0 * j_val);
            (psi, dpsi_ddet)
        } else {
            let slope = (bulk * (STRETCH_J0 - 1.0) - mu) / (2.0 * STRETCH_J0);
            let psi = 0.5 * mu * (inv_i - 2.0 * STRETCH_J0)
                + 0.5 * bulk * (STRETCH_J0 - 1.0) * (STRETCH_J0 - 1.0)
                + slope * (det - STRETCH_DET_EPS);
            (psi, slope)
        };

        energy += area * psi;

        let g_f0 = area * (mu * f0 + (2.0 * dpsi_ddet) * f1.cross(c));
        let g_f1 = area * (mu * f1 + (2.0 * dpsi_ddet) * c.cross(f0));
        let g_j = g_f0 * dm00 + g_f1 * dm01;
        let g_k = g_f0 * dm10 + g_f1 * dm11;
        let g_i = -(g_j + g_k);

        grad[i] += g_i;
        grad[j] += g_j;
        grad[k] += g_k;
    }
    energy
}

/// Evaluates `E_bend` across all interior dihedral hinges (with rest angle `theta_0` and
/// degenerate skip `< 1e-6`) and accumulates its unmasked `f64` gradient into `grad`.
pub fn bend_energy_and_grad(mesh: &LearnedEnergyMesh, positions: &[DVec3], grad: &mut [DVec3]) -> f64 {
    let mut energy = 0.0_f64;
    for hinge in &mesh.hinges {
        let i0 = hinge.indices[0] as usize;
        let i1 = hinge.indices[1] as usize;
        let i2 = hinge.indices[2] as usize;
        let i3 = hinge.indices[3] as usize;

        let x0 = positions[i0];
        let x1 = positions[i1];
        let x2 = positions[i2];
        let x3 = positions[i3];

        let a = x2 - x0;
        let b = x3 - x0;
        let c = x3 - x1;
        let d = x2 - x1;
        let e = x3 - x2;
        let l = e.length();
        let n1 = a.cross(b);
        let n2 = c.cross(d);
        let n1_sq = n1.length_squared();
        let n2_sq = n2.length_squared();

        if l < BEND_DEGENERATE_EPS
            || n1_sq.sqrt() < BEND_DEGENERATE_EPS
            || n2_sq.sqrt() < BEND_DEGENERATE_EPS
            || a.length() < BEND_DEGENERATE_EPS
            || b.length() < BEND_DEGENERATE_EPS
            || c.length() < BEND_DEGENERATE_EPS
            || d.length() < BEND_DEGENERATE_EPS
        {
            continue;
        }

        let theta = (n1.cross(n2).dot(e) / l).atan2(n1.dot(n2));
        let diff = theta - f64::from(hinge.rest_angle);
        let delta_theta = diff.sin().atan2(diff.cos());

        let k_l = f64::from(hinge.edge_ke) * f64::from(hinge.rest_length);
        energy += 0.5 * k_l * delta_theta * delta_theta;
        let d_e_dtheta = k_l * delta_theta;

        let inv_n1 = 1.0 / n1_sq;
        let inv_n2 = 1.0 / n2_sq;
        let inv_l_n1 = inv_n1 / l;
        let inv_l_n2 = inv_n2 / l;

        let g0 = -(l * inv_n1) * n1;
        let g1 = -(l * inv_n2) * n2;
        let g2 = (b.dot(e) * inv_l_n1) * n1 + (c.dot(e) * inv_l_n2) * n2;
        let g3 = -(a.dot(e) * inv_l_n1) * n1 - (d.dot(e) * inv_l_n2) * n2;

        grad[i0] += d_e_dtheta * g0;
        grad[i1] += d_e_dtheta * g1;
        grad[i2] += d_e_dtheta * g2;
        grad[i3] += d_e_dtheta * g3;
    }
    energy
}

/// Evaluates `E_stitch` across all runtime stitches (`rest_length == 0` and `rest_length > 0`)
/// and accumulates its unmasked `f64` gradient into `grad`.
pub fn stitch_energy_and_grad(mesh: &LearnedEnergyMesh, positions: &[DVec3], grad: &mut [DVec3]) -> f64 {
    let mut energy = 0.0_f64;
    for stitch in &mesh.stitches {
        let u = stitch.u as usize;
        let v = stitch.v as usize;
        let rest = f64::from(stitch.rest_length);
        let k = f64::from(stitch.stiffness);
        let r = positions[u] - positions[v];

        if rest == 0.0 {
            energy += 0.5 * k * r.length_squared();
            let g_u = k * r;
            grad[u] += g_u;
            grad[v] -= g_u;
        } else {
            let dist = r.length();
            let err = dist - rest;
            energy += 0.5 * k * err * err;
            if dist > STITCH_DEGENERATE_EPS {
                let g_u = (k * err / dist) * r;
                grad[u] += g_u;
                grad[v] -= g_u;
            }
        }
    }
    energy
}

/// Evaluates `E_attach` for free vertices (`pin == false` and `attach > 0`) and accumulates its
/// `f64` gradient into `grad`.
pub fn attach_energy_and_grad(
    mesh: &LearnedEnergyMesh,
    positions: &[DVec3],
    targets: &[DVec3],
    params: &LearnedEnergyParams,
    grad: &mut [DVec3],
) -> f64 {
    let k_attach = f64::from(params.attach_stiffness);
    let mut energy = 0.0_f64;
    for (i, v) in mesh.vertices.iter().enumerate() {
        if v.pin || v.attach <= 0.0 {
            continue;
        }
        let w = k_attach * f64::from(v.attach);
        let diff = positions[i] - targets[i];
        energy += 0.5 * w * diff.length_squared();
        grad[i] += w * diff;
    }
    energy
}

/// Evaluates `E_tet` (Stable Neo-Hookean tetrahedra, Smith et al. 2018) and accumulates its
/// unmasked `f64` gradient into `grad`.
pub fn tet_energy_and_grad(mesh: &LearnedEnergyMesh, positions: &[DVec3], grad: &mut [DVec3]) -> f64 {
    let mut energy = 0.0_f64;
    for tet in &mesh.tets {
        let vol = f64::from(tet.rest_volume);
        let mu = f64::from(tet.mu);
        let lam = f64::from(tet.lambda);
        if vol <= 0.0 || lam <= 0.0 {
            continue;
        }
        let i0 = tet.indices[0] as usize;
        let i1 = tet.indices[1] as usize;
        let i2 = tet.indices[2] as usize;
        let i3 = tet.indices[3] as usize;

        let x0 = positions[i0];
        let s0 = positions[i1] - x0;
        let s1 = positions[i2] - x0;
        let s2 = positions[i3] - x0;

        let dm00 = f64::from(tet.dm_inv[0][0]);
        let dm10 = f64::from(tet.dm_inv[0][1]);
        let dm20 = f64::from(tet.dm_inv[0][2]);
        let dm01 = f64::from(tet.dm_inv[1][0]);
        let dm11 = f64::from(tet.dm_inv[1][1]);
        let dm21 = f64::from(tet.dm_inv[1][2]);
        let dm02 = f64::from(tet.dm_inv[2][0]);
        let dm12 = f64::from(tet.dm_inv[2][1]);
        let dm22 = f64::from(tet.dm_inv[2][2]);

        let f0 = s0 * dm00 + s1 * dm10 + s2 * dm20;
        let f1 = s0 * dm01 + s1 * dm11 + s2 * dm21;
        let f2 = s0 * dm02 + s1 * dm12 + s2 * dm22;

        let ic = f0.length_squared() + f1.length_squared() + f2.length_squared();
        let cof0 = f1.cross(f2);
        let cof1 = f2.cross(f0);
        let cof2 = f0.cross(f1);
        let j_det = f0.dot(cof0);
        let alpha = 1.0 + mu / lam;

        let psi = 0.5 * mu * (ic - 3.0) + 0.5 * lam * (j_det - alpha) * (j_det - alpha) - 0.5 * mu * mu / lam;
        energy += vol * psi;

        let j_term = lam * (j_det - alpha);
        let p0 = mu * f0 + j_term * cof0;
        let p1 = mu * f1 + j_term * cof1;
        let p2 = mu * f2 + j_term * cof2;

        let g1 = vol * (p0 * dm00 + p1 * dm01 + p2 * dm02);
        let g2 = vol * (p0 * dm10 + p1 * dm11 + p2 * dm12);
        let g3 = vol * (p0 * dm20 + p1 * dm21 + p2 * dm22);
        let g0 = -(g1 + g2 + g3);

        grad[i0] += g0;
        grad[i1] += g1;
        grad[i2] += g2;
        grad[i3] += g3;
    }
    energy
}

/// Evaluates all incremental-potential energy terms directly on `f64` vertex vectors.
///
/// When `mask_pins` is `true`, gradients of pinned vertices (`pin == true`) are zeroed to match
/// the GPU `energy-resolve` stage.
///
/// # Errors
/// Returns [`LearnedEnergyError`] if the mesh, slice lengths, or scalar parameters are invalid.
pub fn evaluate_total_energy_f64(
    mesh: &LearnedEnergyMesh,
    positions: &[DVec3],
    x_inertial: &[DVec3],
    targets: &[DVec3],
    f_wind: &[DVec3],
    params: &LearnedEnergyParams,
    mask_pins: bool,
) -> Result<EnergyEvaluation, LearnedEnergyError> {
    mesh.validate()?;
    let n = mesh.vertices.len();
    for (field, actual) in [
        ("positions", positions.len()),
        ("x_inertial", x_inertial.len()),
        ("targets", targets.len()),
        ("f_wind", f_wind.len()),
    ] {
        if actual != n {
            return Err(LearnedEnergyError::StateLengthMismatch {
                field,
                expected: n,
                actual,
            });
        }
    }
    let _ = params.to_gpu(mesh)?;

    let mut gradients = vec![DVec3::ZERO; n];
    let breakdown = EnergyBreakdown {
        inertia: inertia_energy_and_grad(mesh, positions, x_inertial, params, &mut gradients),
        gravity: gravity_energy_and_grad(mesh, positions, params, &mut gradients),
        wind: wind_energy_and_grad(mesh, positions, f_wind, params, &mut gradients),
        stretch: stretch_energy_and_grad(mesh, positions, &mut gradients),
        bend: bend_energy_and_grad(mesh, positions, &mut gradients),
        stitch: stitch_energy_and_grad(mesh, positions, &mut gradients),
        attach: attach_energy_and_grad(mesh, positions, targets, params, &mut gradients),
        tet: tet_energy_and_grad(mesh, positions, &mut gradients),
    };

    if mask_pins {
        for (i, v) in mesh.vertices.iter().enumerate() {
            if v.pin {
                gradients[i] = DVec3::ZERO;
            }
        }
    }

    Ok(EnergyEvaluation { breakdown, gradients })
}

/// Evaluates all incremental-potential energy terms on CPU in `f64` by promoting `state` from
/// `f32` to `f64`.
///
/// # Errors
/// Returns [`LearnedEnergyError`] if the mesh, dynamic state lengths, or scalar parameters are invalid.
pub fn evaluate_total_energy(
    mesh: &LearnedEnergyMesh,
    state: &LearnedEnergyState,
    params: &LearnedEnergyParams,
    mask_pins: bool,
) -> Result<EnergyEvaluation, LearnedEnergyError> {
    state.validate_len(mesh.vertices.len())?;
    let positions: Vec<DVec3> = state.positions.iter().map(|v| v.as_dvec3()).collect();
    let x_inertial: Vec<DVec3> = state.x_inertial.iter().map(|v| v.as_dvec3()).collect();
    let targets: Vec<DVec3> = state.targets.iter().map(|v| v.as_dvec3()).collect();
    let f_wind: Vec<DVec3> = state.f_wind.iter().map(|v| v.as_dvec3()).collect();
    evaluate_total_energy_f64(
        mesh,
        &positions,
        &x_inertial,
        &targets,
        &f_wind,
        params,
        mask_pins,
    )
}
