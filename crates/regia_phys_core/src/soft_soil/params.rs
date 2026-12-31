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
// ADR-16973. Mark: adapt. Ported: the soil parameter set of SCMTerrain::SetSoilParameters (Bekker
// moduli and exponent, Mohr cohesion and friction angle, Janosi shear coefficient, elastic stiffness,
// damping) with the erosion angle of SetBulldozingParameters. The presets are not from the port: each
// is cited to a public table in its documentation.

//! Soil parameters of the soft-soil contact model, with presets.

/// One degree in radians.
const DEG: f32 = core::f32::consts::PI / 180.0;

/// Parameters of one soil for the soft-soil contact model, in SI units.
///
/// Pressure under a footprint follows Bekker's pressure-sinkage relation
/// `p = (k_c / b + k_phi) * z^n`, where `z` is the sinkage in meters and `b` the smaller dimension of
/// the contact patch in meters. Shear stress follows the Janosi-Hanamoto relation
/// `tau = (c + p * tan(phi)) * (1 - exp(-j / K))`, where `j` is the shear displacement in meters.
///
/// Presets: [`SoilParams::DRY_SAND`], [`SoilParams::WET_SAND`], [`SoilParams::LOAM`],
/// [`SoilParams::CLAY_MUD`] and [`SoilParams::SNOW`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoilParams {
    /// Bekker cohesive modulus `k_c`, in N/m^(n+1).
    pub cohesive_modulus: f32,
    /// Bekker frictional modulus `k_phi`, in N/m^(n+2).
    pub frictional_modulus: f32,
    /// Bekker sinkage exponent `n`, dimensionless.
    pub sinkage_exponent: f32,
    /// Mohr-Coulomb cohesion `c`, in Pa.
    pub cohesion: f32,
    /// Mohr-Coulomb internal friction angle `phi`, in radians.
    pub friction_angle: f32,
    /// Janosi-Hanamoto shear deformation modulus `K`, in meters.
    pub shear_modulus: f32,
    /// Elastic stiffness of the soil on unloading and reloading, in Pa/m.
    pub elastic_stiffness: f32,
    /// Damping of the soil against the speed of the footprint surface, in Pa*s/m.
    pub damping: f32,
    /// Steepest slope that displaced soil holds before it slides, in radians.
    pub bulldozing_angle: f32,
}

impl SoilParams {
    /// Dry sand.
    ///
    /// Pressure-sinkage and strength values: J. Y. Wong, "Theory of Ground Vehicles", table of mean
    /// terrain values (Table 2.3 in the 3rd edition), row "Dry sand (Land Locomotion Lab., LLL)":
    /// `n = 1.1`, `k_c = 0.99 kN/m^(n+1)`, `k_phi = 1528.43 kN/m^(n+2)`, `c = 1.04 kPa`, `phi = 28 deg`.
    /// Shear modulus: the same book's shear section gives about 2.5 cm for loose sand. The bulldozing
    /// angle is the dry angle of repose used by the terrain sand slump (tangent 0.675).
    pub const DRY_SAND: Self = Self {
        cohesive_modulus: 0.99e3,
        frictional_modulus: 1528.43e3,
        sinkage_exponent: 1.1,
        cohesion: 1.04e3,
        friction_angle: 28.0 * DEG,
        shear_modulus: 0.025,
        elastic_stiffness: 2.0e8,
        damping: 3.0e4,
        bulldozing_angle: 34.0 * DEG,
    };

    /// Wet, firm sand.
    ///
    /// Pressure-sinkage and strength values: Wong, same table, row "LETE sand" (Wong): `n = 0.79`,
    /// `k_c = 102 kN/m^(n+1)`, `k_phi = 5301 kN/m^(n+2)`, `c = 1.3 kPa`, `phi = 31.1 deg`. Shear
    /// modulus: about 1 cm for firm sand in the same book. The bulldozing angle is the damp angle of
    /// repose used by the terrain sand slump (tangent 0.9).
    pub const WET_SAND: Self = Self {
        cohesive_modulus: 102.0e3,
        frictional_modulus: 5301.0e3,
        sinkage_exponent: 0.79,
        cohesion: 1.3e3,
        friction_angle: 31.1 * DEG,
        shear_modulus: 0.01,
        elastic_stiffness: 2.0e8,
        damping: 3.0e4,
        bulldozing_angle: 42.0 * DEG,
    };

    /// Loam.
    ///
    /// Pressure-sinkage and strength values: Wong, same table, row "Grenville loam" (Wong):
    /// `n = 1.01`, `k_c = 0.06 kN/m^(n+1)`, `k_phi = 5880 kN/m^(n+2)`, `c = 3.1 kPa`,
    /// `phi = 29.8 deg`. Shear modulus about 1 cm; the bulldozing angle is a tuning value.
    pub const LOAM: Self = Self {
        cohesive_modulus: 0.06e3,
        frictional_modulus: 5880.0e3,
        sinkage_exponent: 1.01,
        cohesion: 3.1e3,
        friction_angle: 29.8 * DEG,
        shear_modulus: 0.01,
        elastic_stiffness: 2.0e8,
        damping: 3.0e4,
        bulldozing_angle: 36.0 * DEG,
    };

    /// Soft clay mud.
    ///
    /// Pressure-sinkage and strength values: Wong, same table, row "Heavy clay (Waterways Experiment
    /// Station, WES)" at 40 % moisture: `n = 0.11`, `k_c = 1.84 kN/m^(n+1)`,
    /// `k_phi = 103.27 kN/m^(n+2)`, `c = 20.69 kPa`, `phi = 6 deg`. Shear modulus: about 0.6 cm for
    /// clay in the same book. Elastic stiffness and bulldozing angle are tuning values.
    pub const CLAY_MUD: Self = Self {
        cohesive_modulus: 1.84e3,
        frictional_modulus: 103.27e3,
        sinkage_exponent: 0.11,
        cohesion: 20.69e3,
        friction_angle: 6.0 * DEG,
        shear_modulus: 0.006,
        elastic_stiffness: 1.0e8,
        damping: 3.0e4,
        bulldozing_angle: 20.0 * DEG,
    };

    /// Snow.
    ///
    /// Pressure-sinkage and strength values: Wong, same table, row "Snow (U.S.)" (Harrison):
    /// `n = 1.6`, `k_c = 4.37 kN/m^(n+1)`, `k_phi = 196.72 kN/m^(n+2)`, `c = 1.03 kPa`,
    /// `phi = 19.7 deg`. Shear modulus: the same book gives 2.5 to 5 cm for snow. Elastic stiffness
    /// and bulldozing angle are tuning values.
    pub const SNOW: Self = Self {
        cohesive_modulus: 4.37e3,
        frictional_modulus: 196.72e3,
        sinkage_exponent: 1.6,
        cohesion: 1.03e3,
        friction_angle: 19.7 * DEG,
        shear_modulus: 0.04,
        elastic_stiffness: 5.0e7,
        damping: 1.0e4,
        bulldozing_angle: 38.0 * DEG,
    };

    /// Whether every value is finite and inside the range the model is built for.
    ///
    /// Ranges: moduli `>= 0` with a positive sum, exponent in `0.05..=3`, cohesion `>= 0`, friction
    /// angle in `0..=1.4` rad, shear modulus in `1e-4..=1` m, elastic stiffness in `1e4..=1e12` Pa/m,
    /// damping in `0..=1e9` Pa*s/m, bulldozing angle in `0.02..=1.4` rad.
    pub fn validate(&self) -> bool {
        let Self {
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle,
        } = *self;
        let in_range = |v: f32, lo: f32, hi: f32| v.is_finite() && v >= lo && v <= hi;
        in_range(cohesive_modulus, 0.0, 1.0e12)
            && in_range(frictional_modulus, 0.0, 1.0e12)
            && cohesive_modulus + frictional_modulus > 0.0
            && in_range(sinkage_exponent, 0.05, 3.0)
            && in_range(cohesion, 0.0, 1.0e9)
            && in_range(friction_angle, 0.0, 1.4)
            && in_range(shear_modulus, 1.0e-4, 1.0)
            && in_range(elastic_stiffness, 1.0e4, 1.0e12)
            && in_range(damping, 0.0, 1.0e9)
            && in_range(bulldozing_angle, 0.02, 1.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_valid() {
        for soil in [
            SoilParams::DRY_SAND,
            SoilParams::WET_SAND,
            SoilParams::LOAM,
            SoilParams::CLAY_MUD,
            SoilParams::SNOW,
        ] {
            assert!(soil.validate(), "{soil:?}");
        }
    }

    #[test]
    fn bad_values_are_refused() {
        let mut soil = SoilParams::LOAM;
        soil.sinkage_exponent = 0.0;
        assert!(!soil.validate());
        let mut soil = SoilParams::LOAM;
        soil.elastic_stiffness = f32::NAN;
        assert!(!soil.validate());
        let mut soil = SoilParams::LOAM;
        soil.cohesive_modulus = 0.0;
        soil.frictional_modulus = 0.0;
        assert!(!soil.validate());
    }
}
