// SPDX-License-Identifier: MIT
// Ported from pmp-library/pmp-library @ 1c0820b19bfbd6eb1e92859f5194e477e044c848 (MIT),
// https://github.com/pmp-library/pmp-library
// src/pmp/algorithms/{curvature,laplace,fairing,geodesics,hole_filling,remeshing,decimation}.cpp.
// Copyright 2011-2020 the Polygon Mesh Processing Library developers.
// Copyright 2011-2023 the Polygon Mesh Processing Library developers.
// Copyright 2020 Astrid Bunge, Philipp Herholz, Misha Kazhdan, Mario Botsch.
// MIT License
//
// Copyright (C) 2011-2026 the Polygon Mesh Processing Library developers.
// Copyright (C) 2001-2005 by Computer Graphics Group, RWTH Aachen
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Deterministic geometry processing for [`crate::edit::EditMesh`].
//!
//! Kernels accept finite, consistently oriented manifold triangle meshes. Equal position/UV
//! tuples are welded in first-seen order; attribute seams and boundaries constrain edits.
//! All iteration and tie orders are fixed. Arithmetic uses f64 intermediates, f32 positions,
//! correctly rounded square roots and Regia's deterministic angle function, never platform libm.
//! Operations return new meshes; failure leaves the input unchanged. No persistent format changes.

mod analysis;
mod decimation;
mod fairing;
mod hole_refine;
mod holes;
mod remesh;
mod topology;

pub use analysis::{curvature, geodesic};
pub use decimation::decimate;
pub use fairing::fair;
pub use holes::fill_holes;
pub use remesh::{adaptive_remesh, uniform_remesh};

use super::EditMesh;
use crate::GenError;
use serde::{Deserialize, Serialize};

/// Input/output vertex bound for these interactive tools.
pub const MAX_PROCESSING_VERTICES: usize = 32_768;
/// Maximum boundary-loop size for cubic-time Liepa triangulation.
pub const MAX_HOLE_EDGES: usize = 256;

/// Counts and edge histogram returned by topology-changing operations.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProcessingStats {
    /// Output vertices.
    pub vertices: usize,
    /// Output triangles.
    pub triangles: usize,
    /// Undirected output edges after welding equal position/UV tuples.
    pub edges: usize,
    /// Edges within [0.8, 4/3] times their requested local target (remeshing only).
    pub edges_in_band: usize,
    /// Minimum output edge length, zero for no edges.
    pub min_edge_length: f64,
    /// Maximum output edge length, zero for no edges.
    pub max_edge_length: f64,
    /// Mean output edge length, zero for no edges.
    pub mean_edge_length: f64,
    /// Number of edge splits.
    pub splits: usize,
    /// Number of edge collapses.
    pub collapses: usize,
    /// Number of edge flips.
    pub flips: usize,
    /// Boundary loops filled.
    pub holes_filled: usize,
    /// Solver iterations, summed over the coordinate solves.
    pub solver_iterations: usize,
    /// Requested face target reached (decimation only).
    pub target_reached: bool,
}

/// A new editable mesh and facts about the work performed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProcessingResult {
    /// Output document, including UV0 and triangle materials.
    pub mesh: EditMesh,
    /// Work and geometry counts.
    pub stats: ProcessingStats,
}

/// Curvature post-filter settings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CurvatureParams {
    /// Jacobi neighbor averaging steps, at most 16.
    pub smoothing_steps: u32,
}

/// Discrete curvatures at one vertex. Mean and principal curvature use the unsigned
/// cotangent-Laplacian convention; Gaussian curvature retains its sign.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct VertexCurvature {
    /// Half the norm of the mass-normalized cotangent Laplacian.
    pub mean: f64,
    /// Angle deficit divided by mixed Voronoi area.
    pub gaussian: f64,
    /// `mean - sqrt(max(0, mean*mean - gaussian))`.
    pub min: f64,
    /// `mean + sqrt(max(0, mean*mean - gaussian))`.
    pub max: f64,
}

/// Curvature values in original input vertex order.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CurvatureResult {
    /// None for isolated vertices or boundaries without an interior neighbor.
    pub values: Vec<Option<VertexCurvature>>,
}

/// Fast marching sources and optional distance cutoff.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeodesicParams {
    /// Original input vertex indices; at least one is required.
    pub sources: Vec<u32>,
    /// Optional nonnegative finite maximum distance in mesh units.
    pub max_distance: Option<f64>,
}

/// Fast marching distances in original input vertex order.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GeodesicResult {
    /// None for unreachable vertices or vertices beyond the cutoff.
    pub distances: Vec<Option<f64>>,
    /// Number of reached original input vertices.
    pub reached: usize,
}

/// Variational objective for constrained fairing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FairingObjective {
    /// Harmonic area minimization with fixed boundary.
    #[default]
    Area,
    /// Biharmonic curvature minimization, fixing boundary and its one-ring.
    Curvature,
}

/// Fairing constraints and solver settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FairingParams {
    /// Area or curvature energy.
    pub objective: FairingObjective,
    /// Additional fixed vertices, in original input order.
    pub locked_vertices: Vec<u32>,
    /// Maximum conjugate-gradient iterations per coordinate (1..=4096).
    pub max_iterations: u32,
    /// Relative residual tolerance (1e-12..=1e-2).
    pub tolerance: f64,
}
impl Default for FairingParams {
    fn default() -> Self {
        Self {
            objective: FairingObjective::Area,
            locked_vertices: Vec::new(),
            max_iterations: 2048,
            tolerance: 1e-9,
        }
    }
}

/// Liepa hole-filling, patch refinement and fairing parameters.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HoleFillParams {
    /// Maximum loop size to fill (3..=256); larger loops are left unchanged.
    pub max_edges: usize,
    /// Material assigned to the new triangles (0..=255).
    pub material: u32,
    /// Refine and curvature-fair the new patch, keeping the existing surface fixed.
    pub refine: bool,
    /// Patch refinement passes (1..=10).
    pub refinement_iterations: u32,
}
impl Default for HoleFillParams {
    fn default() -> Self {
        Self {
            max_edges: 256,
            material: 0,
            refine: true,
            refinement_iterations: 5,
        }
    }
}

/// Uniform isotropic remeshing parameters.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UniformRemeshParams {
    /// Positive finite target edge length in mesh units.
    pub edge_length: f64,
    /// Split/collapse/flip/relax passes (1..=16).
    pub iterations: u32,
    /// Project relaxed positions to the original triangle surface.
    pub project: bool,
}
impl Default for UniformRemeshParams {
    fn default() -> Self {
        Self {
            edge_length: 0.1,
            iterations: 5,
            project: true,
        }
    }
}

/// Curvature-dependent isotropic remeshing parameters.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdaptiveRemeshParams {
    /// Minimum positive target edge length.
    pub min_edge_length: f64,
    /// Maximum target edge length (at least min).
    pub max_edge_length: f64,
    /// Positive chord approximation error in mesh units.
    pub approx_error: f64,
    /// Split/collapse/flip/relax passes (1..=16).
    pub iterations: u32,
    /// Project relaxed positions to the original triangle surface.
    pub project: bool,
}
impl Default for AdaptiveRemeshParams {
    fn default() -> Self {
        Self {
            min_edge_length: 0.05,
            max_edge_length: 0.2,
            approx_error: 0.01,
            iterations: 5,
            project: true,
        }
    }
}

/// Endpoint quadric-error decimation settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecimateParams {
    /// Desired maximum triangle count (at least 4); constraints may prevent reaching it.
    pub target_triangles: usize,
    /// Maximum accumulated squared plane error per collapse; None means unbounded.
    pub max_error: Option<f64>,
}
impl Default for DecimateParams {
    fn default() -> Self {
        Self {
            target_triangles: 1000,
            max_error: None,
        }
    }
}

fn invalid(message: impl Into<String>) -> GenError {
    GenError::InvalidInput(message.into())
}
fn positive(v: f64, name: &str) -> Result<(), GenError> {
    if v.is_finite() && v > 0.0 {
        Ok(())
    } else {
        Err(invalid(format!("{name} must be positive and finite")))
    }
}
