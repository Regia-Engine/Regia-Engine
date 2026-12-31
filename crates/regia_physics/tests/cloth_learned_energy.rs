// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for learned GPU cloth incremental-potential energies and gradients
//! (spec 55 §§ 11.3, 11.4, 11.9, 11.13).

use glam::{DVec3, Vec3};
use regia_physics::cloth::learned::ref_energy;
use regia_physics::cloth::learned::{
    BEND_DEGENERATE_EPS, DEFAULT_ATTACH_STIFFNESS, DEFAULT_DENSITY, DEFAULT_DT, DEFAULT_EDGE_KE,
    DEFAULT_STITCH_STIFFNESS, DEFAULT_TRI_KA, DEFAULT_TRI_KE, ENERGY_SHADERS, FLAG_ACCUM_CLAMPED,
    FLAG_NON_FINITE, LearnedEnergyMesh, LearnedEnergyParams, LearnedEnergyState, LearnedHinge, LearnedStitch,
    LearnedTet, LearnedTriangle, LearnedVertex, MAX_STORAGE_BUFFERS_PER_STAGE, MAX_WORKGROUP_MEMORY_BYTES,
    WORKGROUP_SIZE, add_q31_32_words, decode_q31_32, encode_q31_32,
};

const FD_H: f64 = 1e-6;
const FD_REL_TOL: f64 = 1e-5;
const FD_ABS_FLOOR: f64 = 1e-7;

/// Verifies analytic gradients against central finite differences `h = 1e-6` (`rel_err < 1e-5`).
fn assert_fd_matches<F>(label: &str, positions: &[DVec3], analytic: &[DVec3], mut eval_energy: F)
where
    F: FnMut(&[DVec3]) -> f64,
{
    assert_eq!(positions.len(), analytic.len());
    let mut scratch = positions.to_vec();
    let mut max_rel = 0.0_f64;
    let mut non_zero_components = 0usize;
    for v in 0..positions.len() {
        for axis in 0..3 {
            let orig = positions[v][axis];
            scratch[v][axis] = orig + FD_H;
            let e_plus = eval_energy(&scratch);
            scratch[v][axis] = orig - FD_H;
            let e_minus = eval_energy(&scratch);
            scratch[v][axis] = orig;
            let fd = (e_plus - e_minus) / (2.0 * FD_H);
            let ana = analytic[v][axis];
            let denom = fd.abs().max(ana.abs()).max(1.0);
            let abs_err = (ana - fd).abs();
            let rel_err = abs_err / denom;
            if fd.abs() > 1e-6 || ana.abs() > 1e-6 {
                non_zero_components += 1;
            }
            if abs_err > FD_ABS_FLOOR {
                assert!(
                    rel_err < FD_REL_TOL,
                    "{label}: vertex {v} axis {axis}: analytic={ana:.12e}, fd={fd:.12e}, \
                     abs_err={abs_err:.3e}, rel_err={rel_err:.3e} >= {FD_REL_TOL}"
                );
            }
            max_rel = max_rel.max(rel_err);
        }
    }
    assert!(
        non_zero_components > 0,
        "{label}: expected non-zero gradient components in finite-difference check (max_rel={max_rel:.3e})"
    );
}

/// Builds a two-layer cloth mesh (two 3×3 grids connected by stitches, with non-zero rest
/// dihedrals, pins, soft attachment weights, wind forces, and two volumetric trim tetrahedra).
fn build_two_layer_garment() -> (LearnedEnergyMesh, LearnedEnergyState, LearnedEnergyParams) {
    let cols = 3usize;
    let rows = 3usize;
    let per_layer = cols * rows;
    let cell = 0.12_f32;

    let mut rest_positions = Vec::with_capacity(per_layer * 2 + 2);
    let mut vertices = Vec::with_capacity(per_layer * 2 + 2);

    // Layer 0 (z = 0.0) and Layer 1 (z = 0.018), with a gentle rest crease along column 1.
    for layer in 0u8..2u8 {
        let z_base = if layer == 0 { 0.0_f32 } else { 0.018_f32 };
        for r in 0..rows {
            for c in 0..cols {
                let x = c as f32 * cell;
                let y = -(r as f32) * cell;
                let crease_z = if c == 2 { 0.03_f32 } else { 0.0_f32 };
                rest_positions.push(Vec3::new(x, y, z_base + crease_z));
                let is_pin = r == 0 && (c == 0 || c == cols - 1) && layer == 0;
                let attach = if r == 0 && !is_pin { 0.35 } else { 0.0 };
                vertices.push(LearnedVertex {
                    mass: 0.01,
                    attach,
                    pin: is_pin,
                    layer,
                    ..LearnedVertex::default()
                });
            }
        }
    }

    // Two extra vertices forming volumetric trim tetrahedra attached to Layer 0's bottom edge.
    let tet_apex_a = rest_positions.len() as u32;
    rest_positions.push(Vec3::new(0.06, -0.24, -0.05));
    vertices.push(LearnedVertex {
        mass: 0.02,
        layer: 0,
        ..LearnedVertex::default()
    });
    let tet_apex_b = rest_positions.len() as u32;
    rest_positions.push(Vec3::new(0.18, -0.24, -0.05));
    vertices.push(LearnedVertex {
        mass: 0.02,
        layer: 0,
        ..LearnedVertex::default()
    });

    let mut triangles = Vec::new();
    let mut hinges = Vec::new();

    for layer in 0usize..2usize {
        let base = layer * per_layer;
        let tri_ke = DEFAULT_TRI_KE * (1.0 + 0.3 * layer as f32);
        let tri_ka = DEFAULT_TRI_KA * (1.0 + 0.2 * layer as f32);
        let edge_ke = DEFAULT_EDGE_KE * (2.5 + layer as f32);

        for r in 0..(rows - 1) {
            for c in 0..(cols - 1) {
                let v00 = (base + r * cols + c) as u32;
                let v10 = (base + r * cols + c + 1) as u32;
                let v01 = (base + (r + 1) * cols + c) as u32;
                let v11 = (base + (r + 1) * cols + c + 1) as u32;

                triangles.push(
                    LearnedTriangle::from_rest_3d(
                        [v00, v10, v11],
                        layer as u8,
                        &rest_positions,
                        tri_ke,
                        tri_ka,
                    )
                    .expect("valid rest triangle"),
                );
                triangles.push(
                    LearnedTriangle::from_rest_3d(
                        [v00, v11, v01],
                        layer as u8,
                        &rest_positions,
                        tri_ke,
                        tri_ka,
                    )
                    .expect("valid rest triangle"),
                );

                // Diagonal hinge inside the cell (shared edge (v00, v11), wings v10 and v01).
                let mut diag_hinge =
                    LearnedHinge::from_rest_3d([v10, v01, v00, v11], &rest_positions, edge_ke)
                        .expect("valid diagonal hinge");
                // Mix flat and explicit non-zero rest angles across hinges.
                diag_hinge.rest_angle = match (layer, r, c) {
                    (0, 0, 0) => 0.0,
                    (0, 0, 1) => 0.75,
                    (0, 1, 0) => -1.0,
                    (1, 0, 1) => -0.45,
                    _ => 0.35,
                };
                hinges.push(diag_hinge);
            }
        }
        // Vertical interior edge hinges between adjacent columns.
        for r in 0..(rows - 1) {
            let v00 = (base + r * cols) as u32;
            let v10 = (base + r * cols + 1) as u32;
            let v20 = (base + r * cols + 2) as u32;
            let v01 = (base + (r + 1) * cols) as u32;
            let v11 = (base + (r + 1) * cols + 1) as u32;
            let v21 = (base + (r + 1) * cols + 2) as u32;
            let mut h = LearnedHinge::from_rest_3d([v00, v21, v10, v11], &rest_positions, edge_ke)
                .expect("valid vertical hinge");
            h.rest_angle = if layer == 0 { 0.55 } else { -0.65 };
            hinges.push(h);
            let _ = (v01, v20);
        }
    }

    // Stitches joining Layer 0 and Layer 1: both zero-rest-length and positive-rest-length.
    let stitches = vec![
        LearnedStitch {
            u: 1,
            v: (per_layer + 1) as u32,
            rest_length: 0.0,
            stiffness: DEFAULT_STITCH_STIFFNESS,
        },
        LearnedStitch {
            u: 4,
            v: (per_layer + 4) as u32,
            rest_length: 0.015,
            stiffness: 650.0,
        },
        LearnedStitch {
            u: 7,
            v: (per_layer + 7) as u32,
            rest_length: 0.022,
            stiffness: 420.0,
        },
    ];

    // Two volumetric trim tetrahedra on the bottom edge of Layer 0.
    let tets = vec![
        LearnedTet::from_rest_3d([6, 7, 4, tet_apex_a], &rest_positions, 5_000.0, 0.35).expect("valid tet A"),
        LearnedTet::from_rest_3d([7, 8, 5, tet_apex_b], &rest_positions, 8_000.0, 0.40).expect("valid tet B"),
    ];

    let mut mesh = LearnedEnergyMesh {
        vertices,
        triangles,
        hinges,
        stitches,
        tets,
    };
    let densities = vec![DEFAULT_DENSITY; mesh.vertices.len()];
    mesh.compute_vertex_masses(&densities);
    // Keep trim apex vertices heavier than MIN_VERTEX_MASS since they have no cloth triangles.
    mesh.vertices[tet_apex_a as usize].mass = 0.015;
    mesh.vertices[tet_apex_b as usize].mass = 0.018;

    // Deformed state so every term has a strong, non-trivial gradient.
    let n = mesh.vertices.len();
    let mut positions = Vec::with_capacity(n);
    let mut x_inertial = Vec::with_capacity(n);
    let mut targets = Vec::with_capacity(n);
    let mut f_wind = Vec::with_capacity(n);
    for (i, &p) in rest_positions.iter().enumerate() {
        let fi = i as f32;
        let disp = Vec3::new(
            0.014 * (fi * 0.73).sin(),
            -0.012 * (fi * 0.41).cos() - 0.006,
            0.025 * (fi * 1.13).sin() + 0.008 * (fi * 0.29).cos(),
        );
        positions.push(p + disp);
        x_inertial.push(p + disp * 0.75 + Vec3::new(0.003, -0.004, 0.002));
        targets.push(p + Vec3::new(0.002, 0.005, -0.003));
        f_wind.push(Vec3::new(
            0.08 * (fi * 0.5).cos(),
            0.02 * (fi * 0.9).sin(),
            0.15 + 0.05 * (fi * 0.3).sin(),
        ));
    }

    let state = LearnedEnergyState {
        positions,
        x_inertial,
        targets,
        f_wind,
    };
    let params = LearnedEnergyParams {
        dt: DEFAULT_DT,
        gravity: Vec3::new(0.0, -9.81, 0.0),
        attach_stiffness: DEFAULT_ATTACH_STIFFNESS,
        wind_scale: 1.25,
    };
    (mesh, state, params)
}

#[test]
fn cpu_ref_inertia_finite_difference() {
    let (mesh, state, params) = build_two_layer_garment();
    let pos: Vec<DVec3> = state.positions.iter().map(|v| v.as_dvec3()).collect();
    let xi: Vec<DVec3> = state.x_inertial.iter().map(|v| v.as_dvec3()).collect();
    let mut grad = vec![DVec3::ZERO; pos.len()];
    let energy = ref_energy::inertia_energy_and_grad(&mesh, &pos, &xi, &params, &mut grad);
    assert!(energy > 0.0 && energy.is_finite());
    assert_fd_matches("inertia", &pos, &grad, |p| {
        let mut g = vec![DVec3::ZERO; p.len()];
        ref_energy::inertia_energy_and_grad(&mesh, p, &xi, &params, &mut g)
    });
}

#[test]
fn cpu_ref_gravity_finite_difference() {
    let (mesh, state, params) = build_two_layer_garment();
    let pos: Vec<DVec3> = state.positions.iter().map(|v| v.as_dvec3()).collect();
    let mut grad = vec![DVec3::ZERO; pos.len()];
    let energy = ref_energy::gravity_energy_and_grad(&mesh, &pos, &params, &mut grad);
    assert!(energy.is_finite());
    assert_fd_matches("gravity", &pos, &grad, |p| {
        let mut g = vec![DVec3::ZERO; p.len()];
        ref_energy::gravity_energy_and_grad(&mesh, p, &params, &mut g)
    });
}

#[test]
fn cpu_ref_wind_finite_difference() {
    let (mesh, state, params) = build_two_layer_garment();
    let pos: Vec<DVec3> = state.positions.iter().map(|v| v.as_dvec3()).collect();
    let wind: Vec<DVec3> = state.f_wind.iter().map(|v| v.as_dvec3()).collect();
    let mut grad = vec![DVec3::ZERO; pos.len()];
    let energy = ref_energy::wind_energy_and_grad(&mesh, &pos, &wind, &params, &mut grad);
    assert!(energy.is_finite());
    assert_fd_matches("wind", &pos, &grad, |p| {
        let mut g = vec![DVec3::ZERO; p.len()];
        ref_energy::wind_energy_and_grad(&mesh, p, &wind, &params, &mut g)
    });
}

#[test]
fn cpu_ref_stretch_finite_difference_regular_and_degenerate() {
    let rest = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.2, 0.0, 0.0),
        Vec3::new(0.05, 0.18, 0.0),
    ];
    let tri = LearnedTriangle::from_rest_3d([0, 1, 2], 0, &rest, 12.0, 25.0).expect("tri");
    let mesh = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 3],
        triangles: vec![tri],
        ..LearnedEnergyMesh::default()
    };

    // Case 1: regular deformed triangle (det >= 1e-20).
    let regular_pos = [
        DVec3::new(0.01, -0.02, 0.03),
        DVec3::new(0.25, 0.04, -0.01),
        DVec3::new(0.02, 0.21, 0.07),
    ];
    let mut grad_reg = [DVec3::ZERO; 3];
    let e_reg = ref_energy::stretch_energy_and_grad(&mesh, &regular_pos, &mut grad_reg);
    assert!(e_reg > 0.0 && e_reg.is_finite());
    assert_fd_matches("stretch_regular", &regular_pos, &grad_reg, |p| {
        let mut g = [DVec3::ZERO; 3];
        ref_energy::stretch_energy_and_grad(&mesh, p, &mut g)
    });

    // Case 2: near-collinear triangle strictly inside the det < 1e-20 linear C^1 extension.
    // Keep edges parallel so ||f_0 x f_1||^2 = 0 << 1e-20, and verify FD with smaller step h_deg
    // so perturbed states also stay inside det < 1e-20, AND at h = 1e-6 where det crosses cleanly.
    let degen_pos = [
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(0.2, 0.0, 0.0),
        DVec3::new(0.1, 1e-13, 0.0),
    ];
    let mut grad_deg = [DVec3::ZERO; 3];
    let e_deg = ref_energy::stretch_energy_and_grad(&mesh, &degen_pos, &mut grad_deg);
    assert!(e_deg > 0.0 && e_deg.is_finite());
    assert!(grad_deg.iter().all(|g| g.is_finite()));
    // Linear-branch finite difference. The energy is quadratic in each coordinate here, so the central
    // difference has no truncation error; h = 1e-11 keeps det below 1e-20 and keeps `f64` rounding of
    // the energy (about 1e-16 / 2h) below the tolerance.
    let mut scratch = degen_pos;
    let h_lin = 1e-11_f64;
    let mut checked = 0usize;
    for v in 0..3 {
        for axis in 0..3 {
            let orig = degen_pos[v][axis];
            scratch[v][axis] = orig + h_lin;
            let ep = ref_energy::stretch_energy_and_grad(&mesh, &scratch, &mut [DVec3::ZERO; 3]);
            scratch[v][axis] = orig - h_lin;
            let em = ref_energy::stretch_energy_and_grad(&mesh, &scratch, &mut [DVec3::ZERO; 3]);
            scratch[v][axis] = orig;
            let fd = (ep - em) / (2.0 * h_lin);
            let ana = grad_deg[v][axis];
            let denom = fd.abs().max(ana.abs()).max(1.0);
            let rel = (ana - fd).abs() / denom;
            if ana.abs() > 1e-6 {
                checked += 1;
            }
            assert!(
                rel < FD_REL_TOL,
                "stretch_degenerate v={v} axis={axis}: ana={ana:.12e} fd={fd:.12e} rel={rel:.3e}"
            );
        }
    }
    assert!(checked > 0);
    // Also verify standard h = 1e-6 FD for a configuration strictly inside det < 1e-20
    // (det ~ 7.7e-22, staying below 1e-20 under ±1e-6 perturbations).
    let tiny_pos = [
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(1e-6, 0.0, 0.0),
        DVec3::new(0.5e-6, 1e-6, 0.0),
    ];
    let mut grad_tiny = [DVec3::ZERO; 3];
    let e_tiny = ref_energy::stretch_energy_and_grad(&mesh, &tiny_pos, &mut grad_tiny);
    assert!(e_tiny > 0.0 && e_tiny.is_finite());
    assert_fd_matches("stretch_degenerate_h1e6", &tiny_pos, &grad_tiny, |p| {
        let mut g = [DVec3::ZERO; 3];
        ref_energy::stretch_energy_and_grad(&mesh, p, &mut g)
    });
}

#[test]
fn cpu_ref_bend_finite_difference_flat_and_nonzero_rest_angles() {
    let base_pos = [
        DVec3::new(-0.15, 0.02, 0.07),
        DVec3::new(0.14, 0.05, 0.09),
        DVec3::new(0.0, -0.01, 0.0),
        DVec3::new(0.01, 0.21, 0.01),
    ];

    for (name, theta0) in [
        ("bend_flat_0", 0.0_f32),
        ("bend_neg_1", -1.0_f32),
        ("bend_pos_075", 0.75_f32),
    ] {
        let mesh = LearnedEnergyMesh {
            vertices: vec![LearnedVertex::default(); 4],
            hinges: vec![LearnedHinge {
                indices: [0, 1, 2, 3],
                rest_length: 0.22,
                rest_angle: theta0,
                edge_ke: 0.05,
            }],
            ..LearnedEnergyMesh::default()
        };
        let mut grad = [DVec3::ZERO; 4];
        let e = ref_energy::bend_energy_and_grad(&mesh, &base_pos, &mut grad);
        assert!(e > 0.0 && e.is_finite(), "{name}: e={e}");
        // Rigid translation invariance: sum of all 4 gradients must be zero.
        let sum = grad[0] + grad[1] + grad[2] + grad[3];
        assert!(
            sum.length() < 1e-12,
            "{name}: hinge gradients must sum to zero, got {sum:?}"
        );
        assert_fd_matches(name, &base_pos, &grad, |p| {
            let mut g = [DVec3::ZERO; 4];
            ref_energy::bend_energy_and_grad(&mesh, p, &mut g)
        });
    }

    // Degenerate skip: shared edge shorter than BEND_DEGENERATE_EPS -> 0 energy and 0 gradient.
    let degen_edge = [
        DVec3::new(-0.1, 0.0, 0.0),
        DVec3::new(0.1, 0.0, 0.0),
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(0.0, 0.2 * BEND_DEGENERATE_EPS, 0.0),
    ];
    let mesh = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 4],
        hinges: vec![LearnedHinge {
            indices: [0, 1, 2, 3],
            rest_length: 0.2,
            rest_angle: 0.5,
            edge_ke: 0.05,
        }],
        ..LearnedEnergyMesh::default()
    };
    let mut grad = [DVec3::ZERO; 4];
    let e = ref_energy::bend_energy_and_grad(&mesh, &degen_edge, &mut grad);
    assert_eq!(e, 0.0);
    assert_eq!(grad, [DVec3::ZERO; 4]);

    // Degenerate wing normal (< BEND_DEGENERATE_EPS): x0 collinear with edge (x2, x3).
    let degen_normal = [
        DVec3::new(0.0, 0.1, 0.0),
        DVec3::new(0.1, 0.0, 0.0),
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(0.0, 0.2, 0.0),
    ];
    let mut grad_dn = [DVec3::ZERO; 4];
    let e_dn = ref_energy::bend_energy_and_grad(&mesh, &degen_normal, &mut grad_dn);
    assert_eq!(e_dn, 0.0);
    assert_eq!(grad_dn, [DVec3::ZERO; 4]);

    // Branch-cut wrap: theta near +2.9 rad with rest_angle = -2.9 rad -> shortest residual ~ -0.483 rad.
    let wrap_pos = [
        DVec3::new(-0.1, 0.0, 0.0),
        DVec3::new(-0.097, 0.0, -0.024),
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(0.0, 0.2, 0.0),
    ];
    let mesh_wrap = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 4],
        hinges: vec![LearnedHinge {
            indices: [0, 1, 2, 3],
            rest_length: 0.2,
            rest_angle: -2.9,
            edge_ke: 0.05,
        }],
        ..LearnedEnergyMesh::default()
    };
    let mut grad_wrap = [DVec3::ZERO; 4];
    let e_wrap = ref_energy::bend_energy_and_grad(&mesh_wrap, &wrap_pos, &mut grad_wrap);
    // Unwrapped difference would be ~5.8 rad -> E ~ 0.17; wrapped residual is ~0.5 rad -> E < 0.005.
    assert!(
        e_wrap > 0.0 && e_wrap < 0.01,
        "wrapped dihedral energy should reflect shortest arc, got {e_wrap}"
    );
    assert_fd_matches("bend_wrap", &wrap_pos, &grad_wrap, |p| {
        let mut g = [DVec3::ZERO; 4];
        ref_energy::bend_energy_and_grad(&mesh_wrap, p, &mut g)
    });
}

#[test]
fn cpu_ref_stitch_finite_difference_zero_and_positive_rest_length() {
    let pos = [
        DVec3::new(0.1, 0.2, -0.05),
        DVec3::new(0.14, 0.17, 0.02),
        DVec3::new(-0.2, 0.0, 0.1),
        DVec3::new(-0.12, 0.03, 0.11),
    ];
    let mesh = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 4],
        stitches: vec![
            LearnedStitch {
                u: 0,
                v: 1,
                rest_length: 0.0,
                stiffness: 1000.0,
            },
            LearnedStitch {
                u: 2,
                v: 3,
                rest_length: 0.04,
                stiffness: 750.0,
            },
        ],
        ..LearnedEnergyMesh::default()
    };
    let mut grad = [DVec3::ZERO; 4];
    let e = ref_energy::stitch_energy_and_grad(&mesh, &pos, &mut grad);
    assert!(e > 0.0 && e.is_finite());
    assert_fd_matches("stitch", &pos, &grad, |p| {
        let mut g = [DVec3::ZERO; 4];
        ref_energy::stitch_energy_and_grad(&mesh, p, &mut g)
    });

    // Coincident vertices with rest_length > 0 must yield zero gradient without NaN.
    let coincident = [DVec3::ZERO, DVec3::new(1e-9, 0.0, 0.0)];
    let mesh_c = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 2],
        stitches: vec![LearnedStitch {
            u: 0,
            v: 1,
            rest_length: 0.05,
            stiffness: 500.0,
        }],
        ..LearnedEnergyMesh::default()
    };
    let mut grad_c = [DVec3::ZERO; 2];
    let ec = ref_energy::stitch_energy_and_grad(&mesh_c, &coincident, &mut grad_c);
    assert!(ec > 0.0 && ec.is_finite());
    assert_eq!(grad_c, [DVec3::ZERO; 2]);
}

#[test]
fn cpu_ref_attach_finite_difference_free_and_pinned() {
    let mesh = LearnedEnergyMesh {
        vertices: vec![
            LearnedVertex {
                attach: 0.8,
                pin: false,
                ..LearnedVertex::default()
            },
            LearnedVertex {
                attach: 1.0,
                pin: true,
                ..LearnedVertex::default()
            },
            LearnedVertex {
                attach: 0.0,
                pin: false,
                ..LearnedVertex::default()
            },
        ],
        ..LearnedEnergyMesh::default()
    };
    let pos = [
        DVec3::new(0.1, -0.2, 0.3),
        DVec3::new(0.5, 0.4, -0.1),
        DVec3::new(-0.2, 0.1, 0.0),
    ];
    let targets = [
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(1.0, 1.0, 1.0),
    ];
    let params = LearnedEnergyParams::default();
    let mut grad = [DVec3::ZERO; 3];
    let e = ref_energy::attach_energy_and_grad(&mesh, &pos, &targets, &params, &mut grad);
    assert!(e > 0.0 && e.is_finite());
    // Pinned vertex 1 and zero-attach vertex 2 contribute zero gradient.
    assert_eq!(grad[1], DVec3::ZERO);
    assert_eq!(grad[2], DVec3::ZERO);
    assert_fd_matches("attach", &pos, &grad, |p| {
        let mut g = [DVec3::ZERO; 3];
        ref_energy::attach_energy_and_grad(&mesh, p, &targets, &params, &mut g)
    });
}

#[test]
fn cpu_ref_tet_stable_neohookean_finite_difference() {
    let rest = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.15, 0.0, 0.0),
        Vec3::new(0.02, 0.14, 0.0),
        Vec3::new(0.04, 0.03, 0.16),
    ];
    let tet = LearnedTet::from_rest_3d([0, 1, 2, 3], &rest, 100_000.0, 0.45).expect("valid tet");
    let mesh = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 4],
        tets: vec![tet],
        ..LearnedEnergyMesh::default()
    };

    // At rest: energy and gradient must be zero. The inverse rest matrix is stored in `f32`, so this
    // uses power-of-two edges whose inverse is exact; otherwise its rounding leaves a residual force.
    let exact_rest = [
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.125, 0.0, 0.0),
        Vec3::new(0.0625, 0.125, 0.0),
        Vec3::new(0.0625, 0.0625, 0.125),
    ];
    let mesh_exact = LearnedEnergyMesh {
        vertices: vec![LearnedVertex::default(); 4],
        tets: vec![LearnedTet::from_rest_3d([0, 1, 2, 3], &exact_rest, 100_000.0, 0.45).expect("valid tet")],
        ..LearnedEnergyMesh::default()
    };
    let rest_d: Vec<DVec3> = exact_rest.iter().map(|v| v.as_dvec3()).collect();
    let mut g_rest = [DVec3::ZERO; 4];
    let e_rest = ref_energy::tet_energy_and_grad(&mesh_exact, &rest_d, &mut g_rest);
    assert!(e_rest.abs() < 1e-10, "rest tet energy={e_rest}");
    assert!(
        g_rest.iter().all(|g| g.length() < 1e-8),
        "rest tet gradient={g_rest:?}"
    );

    // General deformed state: check FD and rigid-translation zero sum.
    let deformed = [
        DVec3::new(0.01, -0.01, 0.02),
        DVec3::new(0.19, 0.03, -0.02),
        DVec3::new(-0.01, 0.16, 0.04),
        DVec3::new(0.07, 0.02, 0.13),
    ];
    let mut grad = [DVec3::ZERO; 4];
    let e = ref_energy::tet_energy_and_grad(&mesh, &deformed, &mut grad);
    assert!(e > 0.0 && e.is_finite());
    let sum = grad[0] + grad[1] + grad[2] + grad[3];
    assert!(sum.length() < 1e-10, "tet gradient sum={sum:?}");
    assert_fd_matches("tet_deformed", &deformed, &grad, |p| {
        let mut g = [DVec3::ZERO; 4];
        ref_energy::tet_energy_and_grad(&mesh, p, &mut g)
    });

    // Inverted tet (J < 0): Stable Neo-Hookean stays finite and differentiable!
    let inverted = [
        DVec3::new(0.0, 0.0, 0.0),
        DVec3::new(0.15, 0.01, 0.0),
        DVec3::new(0.02, 0.14, 0.0),
        DVec3::new(0.04, 0.03, -0.08),
    ];
    let mut grad_inv = [DVec3::ZERO; 4];
    let e_inv = ref_energy::tet_energy_and_grad(&mesh, &inverted, &mut grad_inv);
    assert!(e_inv > 0.0 && e_inv.is_finite());
    assert_fd_matches("tet_inverted", &inverted, &grad_inv, |p| {
        let mut g = [DVec3::ZERO; 4];
        ref_energy::tet_energy_and_grad(&mesh, p, &mut g)
    });
}

#[test]
fn cpu_ref_total_energy_matches_term_sum_and_masks_pins() {
    let (mesh, state, params) = build_two_layer_garment();
    let eval_masked =
        ref_energy::evaluate_total_energy(&mesh, &state, &params, true).expect("masked total energy");
    let eval_unmasked =
        ref_energy::evaluate_total_energy(&mesh, &state, &params, false).expect("unmasked total energy");

    assert_eq!(eval_masked.breakdown, eval_unmasked.breakdown);
    assert!(eval_masked.breakdown.total().is_finite());
    assert!(eval_masked.breakdown.stretch > 0.0);
    assert!(eval_masked.breakdown.bend > 0.0);
    assert!(eval_masked.breakdown.stitch > 0.0);
    assert!(eval_masked.breakdown.attach > 0.0);
    assert!(eval_masked.breakdown.tet > 0.0);

    for (i, v) in mesh.vertices.iter().enumerate() {
        if v.pin {
            assert_eq!(
                eval_masked.gradients[i],
                DVec3::ZERO,
                "pinned vertex {i} must have zero masked gradient"
            );
        } else {
            assert_eq!(eval_masked.gradients[i], eval_unmasked.gradients[i]);
        }
    }
}

#[test]
fn q31_32_cpu_encoding_roundtrip_and_order_independence() {
    let samples = [
        0.0_f32,
        -0.0_f32,
        1.0,
        -1.0,
        0.5,
        -0.5,
        123.456_79,
        -9876.543,
        1e-5,
        -1e-5,
        500_000.25,
        -500_000.25,
    ];
    for &v in &samples {
        let (lo, hi, flags) = encode_q31_32(v);
        assert_eq!(flags, 0, "unexpected flags for {v}");
        let back = decode_q31_32(lo, hi);
        let err = (back - v).abs();
        let tol = 1e-6_f32 * v.abs().max(1.0);
        assert!(err <= tol, "v={v} back={back} err={err}");
    }

    // Order independence across forward and reversed sequences with mixed signs.
    let mut fwd = (0u32, 0u32);
    for &v in &samples {
        let (lo, hi, _) = encode_q31_32(v);
        fwd = add_q31_32_words(fwd, (lo, hi));
    }
    let mut rev = (0u32, 0u32);
    for &v in samples.iter().rev() {
        let (lo, hi, _) = encode_q31_32(v);
        rev = add_q31_32_words(rev, (lo, hi));
    }
    assert_eq!(
        fwd, rev,
        "Q31.32 accumulation must be bit-identical in reverse order"
    );

    // Non-finite inputs set FLAG_NON_FINITE and emit (0, 0).
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let (lo, hi, flags) = encode_q31_32(bad);
        assert_eq!((lo, hi), (0, 0));
        assert_eq!(flags, FLAG_NON_FINITE);
    }

    // Oversized magnitude sets FLAG_ACCUM_CLAMPED.
    let (_, _, clamp_flags) = encode_q31_32(2_000_000.0);
    assert_eq!(clamp_flags, FLAG_ACCUM_CLAMPED);
}

#[test]
fn cloth_learned_shaders_stay_inside_limits() {
    assert_eq!(ENERGY_SHADERS.len(), 7);
    let wg_tag = format!("@workgroup_size({WORKGROUP_SIZE}, 1, 1)");
    for &(name, src) in ENERGY_SHADERS {
        let code: String = src
            .lines()
            .map(|l| l.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(code.contains("@compute"), "{name}: missing @compute entry point");
        assert!(
            code.contains(&wg_tag),
            "{name}: must declare {wg_tag} (spec 55 § 11.9)"
        );

        let storage_bindings = code.matches("var<storage").count();
        assert!(
            (2..=MAX_STORAGE_BUFFERS_PER_STAGE).contains(&storage_bindings),
            "{name}: storage buffer count {storage_bindings} outside 2..={MAX_STORAGE_BUFFERS_PER_STAGE}"
        );

        // Workgroup shared memory must be <= 16 KiB; energy kernels require 0 workgroup vars.
        let workgroup_vars = code.matches("var<workgroup>").count();
        assert_eq!(
            workgroup_vars, 0,
            "{name}: unexpected var<workgroup> (must stay <= {MAX_WORKGROUP_MEMORY_BYTES} bytes)"
        );

        // Forbidden non-portable extensions / builtins in baseline core WGSL.
        for forbidden in [
            "atomic<f32>",
            "atomic<f16>",
            "atomic<i64>",
            "atomic<u64>",
            "enable f16",
            "isnan(",
            "isinf(",
            "erf(",
        ] {
            assert!(
                !code.contains(forbidden),
                "{name}: contains forbidden core-WGSL token `{forbidden}`"
            );
        }

        // Every accumulating energy kernel must guard non-finite values with FLAG_NON_FINITE.
        if name != "energy-clear.wgsl" && name != "energy-resolve.wgsl" {
            assert!(
                code.contains("FLAG_NON_FINITE") && code.contains("0x7F800000u"),
                "{name}: missing IEEE-754 non-finite guard setting FLAG_NON_FINITE"
            );
        }
    }
}

#[cfg(feature = "cloth-gpu")]
mod gpu_tests {
    use super::*;
    use regia_physics::cloth::learned::gpu_energy::GpuEnergyEvaluator;
    use std::sync::{Mutex, OnceLock};

    struct HeadlessGpu {
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_name: String,
        backend: wgpu::Backend,
    }

    fn shared_gpu() -> &'static HeadlessGpu {
        static GPU: OnceLock<HeadlessGpu> = OnceLock::new();
        static INIT_LOCK: Mutex<()> = Mutex::new(());
        GPU.get_or_init(|| {
            let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
            let instance = wgpu::Instance::new(desc);
            let adapter =
                regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    ..Default::default()
                }))
                .or_else(|_| {
                    regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::LowPower,
                        compatible_surface: None,
                        force_fallback_adapter: true,
                        ..Default::default()
                    }))
                })
                .expect("headless wgpu adapter (lavapipe or hardware GPU)");
            let info = adapter.get_info();
            let (device, queue) =
                regia_core::tasks::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("cloth_learned_energy_test"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                    ..Default::default()
                }))
                .expect("wgpu device");
            HeadlessGpu {
                device,
                queue,
                adapter_name: info.name,
                backend: info.backend,
            }
        })
    }

    #[test]
    fn gpu_energy_matches_cpu_ref_on_two_layer_mesh_with_rest_angles_stitches_and_tets() {
        let gpu = shared_gpu();
        let (mesh, state, params) = build_two_layer_garment();
        let cpu = ref_energy::evaluate_total_energy(&mesh, &state, &params, true).expect("cpu ref eval");
        let eval = GpuEnergyEvaluator::new(&gpu.device, &mesh).expect("gpu evaluator");
        let out = eval
            .evaluate_gradients(&gpu.device, &gpu.queue, &state, &params)
            .expect("gpu eval");

        assert_eq!(out.status_flags, 0, "unexpected GPU status flags");
        assert_eq!(out.gradients.len(), cpu.gradients.len());

        let mut max_abs = 0.0_f64;
        let mut max_rel = 0.0_f64;
        let mut non_zero = 0usize;
        for (i, (g_gpu, g_cpu)) in out.gradients.iter().zip(&cpu.gradients).enumerate() {
            assert!(g_gpu.is_finite(), "vertex {i} GPU grad non-finite: {g_gpu:?}");
            for axis in 0..3 {
                let gv = f64::from(g_gpu[axis]);
                let cv = g_cpu[axis];
                let abs_err = (gv - cv).abs();
                let rel_err = abs_err / cv.abs().max(1.0);
                if cv.abs() > 1e-4 {
                    non_zero += 1;
                }
                max_abs = max_abs.max(abs_err);
                max_rel = max_rel.max(rel_err);
                assert!(
                    abs_err <= 1e-5 || rel_err <= 1e-4,
                    "adapter={} ({:?}) vertex {i} axis {axis}: gpu={gv:.8e} cpu={cv:.8e} \
                     abs_err={abs_err:.3e} rel_err={rel_err:.3e}",
                    gpu.adapter_name,
                    gpu.backend
                );
            }
        }
        assert!(
            non_zero >= 12,
            "expected substantial non-zero gradients, saw {non_zero}"
        );
        eprintln!(
            "cloth_learned_energy GPU vs CPU ({}, {:?}): max_abs={max_abs:.3e}, max_rel={max_rel:.3e}",
            gpu.adapter_name, gpu.backend
        );
    }

    #[test]
    fn gpu_energy_q31_32_reduction_is_bit_exact_under_reversed_element_order() {
        let gpu = shared_gpu();
        let (mesh_fwd, state, params) = build_two_layer_garment();
        let mut mesh_rev = mesh_fwd.clone();
        mesh_rev.triangles.reverse();
        mesh_rev.hinges.reverse();
        mesh_rev.stitches.reverse();
        mesh_rev.tets.reverse();

        let eval_fwd = GpuEnergyEvaluator::new(&gpu.device, &mesh_fwd).expect("fwd eval");
        let eval_rev = GpuEnergyEvaluator::new(&gpu.device, &mesh_rev).expect("rev eval");
        let out_fwd = eval_fwd
            .evaluate_gradients(&gpu.device, &gpu.queue, &state, &params)
            .expect("fwd run");
        let out_rev = eval_rev
            .evaluate_gradients(&gpu.device, &gpu.queue, &state, &params)
            .expect("rev run");

        assert_eq!(out_fwd.status_flags, 0);
        assert_eq!(out_rev.status_flags, 0);
        // Must have non-zero accumulators so equality isn't vacuous.
        assert!(
            out_fwd.grad_acc_words.iter().any(|&w| w != 0),
            "expected non-zero Q31.32 accumulator words"
        );
        assert_eq!(
            out_fwd.grad_acc_words, out_rev.grad_acc_words,
            "Q31.32 raw accumulator words must be bit-identical under reversed triangle/hinge/stitch/tet order"
        );
        let bits_fwd: Vec<[u32; 3]> = out_fwd
            .gradients
            .iter()
            .map(|g| [g.x.to_bits(), g.y.to_bits(), g.z.to_bits()])
            .collect();
        let bits_rev: Vec<[u32; 3]> = out_rev
            .gradients
            .iter()
            .map(|g| [g.x.to_bits(), g.y.to_bits(), g.z.to_bits()])
            .collect();
        assert_eq!(
            bits_fwd, bits_rev,
            "decoded f32 gradients must be bit-identical under reversed element order"
        );
    }

    #[test]
    fn gpu_energy_injected_nan_sets_flag_and_leaves_healthy_sums_intact() {
        let gpu = shared_gpu();
        let (mesh, clean_state, params) = build_two_layer_garment();
        let eval = GpuEnergyEvaluator::new(&gpu.device, &mesh).expect("gpu eval");

        let clean = eval
            .evaluate_gradients(&gpu.device, &gpu.queue, &clean_state, &params)
            .expect("clean run");
        assert_eq!(clean.status_flags, 0);
        assert!(clean.grad_acc_words.iter().any(|&w| w != 0));

        // Case 1: inject NaN into f_wind of vertex 10 (Layer 1) while all positions stay finite.
        // Nodal term on vertex 10 must abort cleanly without corrupting stretch/bend/stitch sums,
        // and every other vertex must be bit-identical to the clean run.
        let mut bad_wind = clean_state.clone();
        bad_wind.f_wind[10].y = f32::NAN;
        let out_wind = eval
            .evaluate_gradients(&gpu.device, &gpu.queue, &bad_wind, &params)
            .expect("bad wind run");
        assert_ne!(
            out_wind.status_flags & FLAG_NON_FINITE,
            0,
            "injected NaN in f_wind must set FLAG_NON_FINITE"
        );
        assert!(
            out_wind.gradients.iter().all(|g| g.is_finite()),
            "no NaN/Inf may leak into resolved gradients"
        );
        for v in 0..mesh.vertices.len() {
            if v != 10 {
                let lo = v * 6;
                assert_eq!(
                    out_wind.grad_acc_words[lo..lo + 6],
                    clean.grad_acc_words[lo..lo + 6],
                    "healthy vertex {v} Q31.32 accumulator words must stay bit-identical"
                );
            }
        }

        // Case 2: inject NaN into positions of vertex 19 (trim apex B on Layer 0 bottom-right).
        // Layer 1 vertices (9..18) share no elements with vertex 19 and must stay bit-identical.
        let mut bad_pos = clean_state.clone();
        bad_pos.positions[19].x = f32::NAN;
        let out_pos = eval
            .evaluate_gradients(&gpu.device, &gpu.queue, &bad_pos, &params)
            .expect("bad pos run");
        assert_ne!(
            out_pos.status_flags & FLAG_NON_FINITE,
            0,
            "injected NaN in position must set FLAG_NON_FINITE"
        );
        assert!(out_pos.gradients.iter().all(|g| g.is_finite()));
        for v in 9..18 {
            let lo = v * 6;
            assert_eq!(
                out_pos.grad_acc_words[lo..lo + 6],
                clean.grad_acc_words[lo..lo + 6],
                "uninvolved Layer 1 vertex {v} Q31.32 words must stay intact on NaN position"
            );
        }

        // Case 3: inject +Inf into positions of vertex 19 -> also sets FLAG_NON_FINITE.
        let mut inf_pos = clean_state.clone();
        inf_pos.positions[19].z = f32::INFINITY;
        let out_inf = eval
            .evaluate_gradients(&gpu.device, &gpu.queue, &inf_pos, &params)
            .expect("inf pos run");
        assert_ne!(
            out_inf.status_flags & FLAG_NON_FINITE,
            0,
            "injected +Inf in position must set FLAG_NON_FINITE"
        );
    }

    #[test]
    fn gpu_energy_stretch_degenerate_branch_matches_cpu_ref() {
        let gpu = shared_gpu();
        let rest = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.2, 0.0, 0.0),
            Vec3::new(0.05, 0.18, 0.0),
        ];
        let tri = LearnedTriangle::from_rest_3d([0, 1, 2], 0, &rest, 12.0, 25.0).expect("tri");
        let mesh = LearnedEnergyMesh {
            vertices: vec![LearnedVertex::default(); 3],
            triangles: vec![tri],
            ..LearnedEnergyMesh::default()
        };
        // Collapsed collinear triangle -> det = 0 < 1e-20.
        let state = LearnedEnergyState {
            positions: vec![
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(0.2, 0.0, 0.0),
                Vec3::new(0.1, 0.0, 0.0),
            ],
            x_inertial: vec![
                Vec3::new(0.0, 0.0, 0.0),
                Vec3::new(0.2, 0.0, 0.0),
                Vec3::new(0.1, 0.0, 0.0),
            ],
            targets: vec![Vec3::ZERO; 3],
            f_wind: vec![Vec3::ZERO; 3],
        };
        let params = LearnedEnergyParams {
            dt: 1.0,
            gravity: Vec3::ZERO,
            attach_stiffness: 0.0,
            wind_scale: 0.0,
        };
        let cpu = ref_energy::evaluate_total_energy(&mesh, &state, &params, true).expect("cpu");
        assert!(
            cpu.gradients.iter().any(|g| g.length() > 1e-4),
            "expected non-zero degenerate stretch gradient"
        );
        let eval = GpuEnergyEvaluator::new(&gpu.device, &mesh).expect("gpu");
        let out = eval
            .evaluate_gradients(&gpu.device, &gpu.queue, &state, &params)
            .expect("eval");
        assert_eq!(out.status_flags, 0);
        for (i, (g_gpu, g_cpu)) in out.gradients.iter().zip(&cpu.gradients).enumerate() {
            assert!(g_gpu.is_finite());
            for axis in 0..3 {
                let gv = f64::from(g_gpu[axis]);
                let cv = g_cpu[axis];
                let abs_err = (gv - cv).abs();
                let rel_err = abs_err / cv.abs().max(1.0);
                assert!(
                    abs_err <= 1e-5 || rel_err <= 1e-4,
                    "degen stretch v={i} axis={axis}: gpu={gv:.8e} cpu={cv:.8e}"
                );
            }
        }
    }
}
