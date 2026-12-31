// SPDX-License-Identifier: BSD-3-Clause
// Portions ported from Project Chrono (https://github.com/projectchrono/chrono, commit
// bfb9e63c403b021bb2acc23bc8c80eba4cdc3b56), src/chrono_vehicle/terrain/SCMTerrain.h and
// src/chrono_vehicle/terrain/SCMTerrain.cpp, BSD-3-Clause license.
// Copyright (c) 2016, Project Chrono Development Team
// All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification, are permitted
// provided that the following conditions are met:
//
//  - Redistributions of source code must retain the above copyright notice, this list of conditions
//    and the following disclaimer.
//  - Redistributions in binary form must reproduce the above copyright notice, this list of
//    conditions and the following disclaimer in the documentation and/or other materials provided
//    with the distribution.
//  - Neither the name of the copyright holder nor the names of its contributors may be used to
//    endorse or promote products derived from this software without specific prior written
//    permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR
// IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
// FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR
// CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
// DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER
// IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT
// OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//
// ADR-16973. Mark: adapt. Ported: the scheme of SCMLoader::ComputeInternalForces: a height grid with
// a plastic and an elastic sinkage per node, contact patches by flood fill over the nodes in contact,
// the Bekker-Wong pressure with the patch term from perimeter over twice the area, the elastic line
// with a yield pressure, the Janosi-Hanamoto shear from slip kept per node, the Mohr-Coulomb cap,
// and soil moved from a patch to its border nodes and then eroded to a slope limit. Changed: Y up,
// `f32` through the pinned math provider, nodes in fixed tiles in an ordered map, footprints as
// analytic shapes instead of ray casts against collision models, a vector slip that is cleared on
// release, displaced soil that keeps its volume, and a state that saves, loads and digests.

//! Deterministic soft-soil contact on a sparse height grid (ADR-16973).
//!
//! A [`SoilGrid`] holds the soil a vehicle has touched: nodes on a square lattice, each owning one
//! cell of ground, kept in 16 by 16 tiles that are created the first time a footprint comes near and
//! dropped again, oldest idle tile first, when the tile budget is full. A node remembers how far it
//! was pressed in for good (plastic sinkage), how far it is pressed in right now (elastic sinkage),
//! how far the surface above it has slipped, and how much loose soil lies on it.
//!
//! Each fixed step the caller hands in the [`Footprint`]s of its wheels, track pads and plates with
//! their velocities. [`SoilGrid::step`] presses them into the grid and returns, per footprint, the
//! force and torque of the soil on it, its sinkage, slip and motion resistance
//! ([`FootprintResult`]). The grid never moves a body: the caller owns the dynamics.
//!
//! # The laws
//!
//! - Normal pressure, first loading (Bekker, in Wong's form): `p = (k_c / b + k_phi) * z^n`, with `z`
//!   the sinkage along the ground normal and `b` the short dimension of the contact patch, taken as
//!   twice the patch area over its perimeter.
//! - Unloading and reloading follow a straight elastic line of slope
//!   [`SoilParams::elastic_stiffness`] from the plastic sinkage; the soil yields again only once the
//!   line passes the first-loading curve.
//! - Shear stress (Janosi and Hanamoto): `tau = (c + p * tan(phi)) * (1 - exp(-j / K))`, with `j` the
//!   slip the cell has seen since the footprint came down on it. `c + p * tan(phi)` is the
//!   Mohr-Coulomb strength and the cap of any tangential stress.
//! - Soil pressed down under a patch is moved to the cells around the patch and then slides until no
//!   step between neighboring cells is steeper than [`SoilParams::bulldozing_angle`]. Volume is kept.
//!
//! # Determinism
//!
//! The step runs on the fixed step length it is given, uses only the [`crate::DetMath`] provider for
//! powers, exponentials and tangents, walks tiles and cells in key order, and gives the same state
//! and the same results for any order of the footprint list and any worker count of
//! [`SoilGrid::step_with`]. The grid is a [`crate::state::DetState`] with a [`SoilGrid::digest`].
//!
//! # Units
//!
//! SI throughout: meters, seconds, newtons, pascals, radians. Y is up.

mod contact;
mod displace;
mod grid;
mod params;
mod state;

pub use contact::{Footprint, FootprintResult, FootprintShape, MAX_FOOTPRINT_VERTS, SoilStepReport};
pub use grid::{FlatSurface, SoilCell, SoilGrid, SoilGridConfig, SoilSurface, SoilVolume};
pub use params::SoilParams;

/// A refused soft-soil input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoilError {
    /// A [`SoilParams`] value is not finite or outside its documented range.
    BadParams,
    /// A [`SoilGridConfig`] value is outside its documented range.
    BadConfig,
    /// The step length is not a finite positive number.
    BadStep,
    /// A footprint could not be built: a plate with fewer than 3 or more than
    /// [`MAX_FOOTPRINT_VERTS`] corners, a corner that is not finite, or an outline that is not convex.
    BadFootprint,
}

impl SoilError {
    /// Stable lowercase error code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadParams => "soil_bad_params",
            Self::BadConfig => "soil_bad_config",
            Self::BadStep => "soil_bad_step",
            Self::BadFootprint => "soil_bad_footprint",
        }
    }
}

impl core::fmt::Display for SoilError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for SoilError {}
