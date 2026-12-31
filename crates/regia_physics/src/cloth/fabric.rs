// SPDX-License-Identifier: MPL-2.0
//! Fabrics in the units textile laboratories measure: weight in g/m², bending rigidity in µN·m,
//! stretch along warp and weft and shear in N/m, bending hysteresis in mN.
//!
//! A [`FabricLayer`] is a [`Fabric`] with an optional [`Interlining`].
//! [`CookedGarment::set_fabric`](super::garment::build::CookedGarment::set_fabric) puts it on a layer
//! of a garment, and the solver's compliances follow from these numbers and the rest triangles alone,
//! so neither the mesh nor the substep count changes how the cloth hangs. The derivation is in
//! `docs/specs/55-cloth-and-soft-body.md`.
//!
//! A garment file has no fields for separate warp and weft, for shear on its own, for hysteresis or
//! for interlining. [`FabricLayer::maps`] gives the closest values of the maps it does have.
//!
//! The rows of [`FABRICS`] are representative values inside the ranges the Kawabata Evaluation System
//! gives for such cloth (S. Kawabata, "The Standardization and Analysis of Hand Evaluation", Textile
//! Machinery Society of Japan, 1980; W. E. Morton and J. W. S. Hearle, "Physical Properties of Textile
//! Fibres", Woodhead 2008). They are no measurements of one cloth. Its units convert as
//! 1 gf·cm²/cm = 98.07 µN·m for bending, 1 gf·cm/cm = 9.807 mN for hysteresis and
//! 1 gf/(cm·deg) = 56.2 N/m for shear.

use thiserror::Error;

use super::ClothError;

/// The width a hinge averages its curvature over, per edge length, on a mesh of equilateral triangles.
const HINGE_WIDTH: f32 = 0.866_025_4;

/// A woven, knitted or solid sheet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fabric {
    /// Mass per area in g/m².
    pub weight: f32,
    /// Bending rigidity in µN·m: moment per width and curvature.
    pub bending: f32,
    /// Stretch stiffness along the warp in N/m: force per width and strain.
    pub stretch_warp: f32,
    /// Stretch stiffness along the weft in N/m.
    pub stretch_weft: f32,
    /// Shear stiffness in N/m: shear force per width and shear angle in radians.
    pub shear: f32,
    /// Poisson's ratio, the geometric mean of both directions; from 0 to below 1.
    pub poisson: f32,
    /// Bending hysteresis in mN: how far the moments per width of bending and unbending lie apart.
    pub hysteresis: f32,
}

/// A second sheet fused to a fabric. It adds mass and bending rigidity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Interlining {
    /// Mass per area in g/m², with its glue.
    pub weight: f32,
    /// Bending rigidity in µN·m that it adds to the fabric's.
    pub bending: f32,
}

/// What one layer of a garment is made of.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FabricLayer {
    /// The outer fabric.
    pub fabric: Fabric,
    /// The sheet fused to it.
    pub interlining: Option<Interlining>,
}

impl From<Fabric> for FabricLayer {
    fn from(fabric: Fabric) -> Self {
        Self {
            fabric,
            interlining: None,
        }
    }
}

impl FabricLayer {
    /// Checks the ranges of every value.
    ///
    /// # Errors
    /// [`ClothError::NonFinite`] or [`ClothError::BadParam`] with the name of the value.
    pub fn validate(&self) -> Result<(), ClothError> {
        let f = &self.fabric;
        let lining = self.interlining.unwrap_or(Interlining {
            weight: 0.0,
            bending: 0.0,
        });
        for (what, value, ok) in [
            ("weight", f.weight, f.weight > 0.0),
            ("bending", f.bending, f.bending >= 0.0),
            ("stretch_warp", f.stretch_warp, f.stretch_warp > 0.0),
            ("stretch_weft", f.stretch_weft, f.stretch_weft > 0.0),
            ("shear", f.shear, f.shear > 0.0),
            ("poisson", f.poisson, (0.0..1.0).contains(&f.poisson)),
            ("hysteresis", f.hysteresis, f.hysteresis >= 0.0),
            ("interlining weight", lining.weight, lining.weight >= 0.0),
            ("interlining bending", lining.bending, lining.bending >= 0.0),
        ] {
            if !value.is_finite() {
                return Err(ClothError::NonFinite { what });
            }
            if !ok {
                return Err(ClothError::BadParam { what });
            }
        }
        Ok(())
    }

    /// Mass per area in kg/m², interlining included.
    #[must_use]
    pub fn density(&self) -> f32 {
        (self.fabric.weight + self.interlining.map_or(0.0, |i| i.weight)) * 1e-3
    }

    /// Bending rigidity in N·m, interlining included.
    #[must_use]
    pub fn bending(&self) -> f32 {
        (self.fabric.bending + self.interlining.map_or(0.0, |i| i.bending)) * 1e-6
    }

    /// Friction moment per width in N: half of what bending and unbending differ by.
    #[must_use]
    pub fn friction_moment(&self) -> f32 {
        0.5e-3 * self.fabric.hysteresis
    }

    /// `(tri_ke, tri_ka)` in N/m of the isotropic sheet closest to the fabric: the geometric mean of
    /// both stretch stiffnesses and the Poisson's ratio. Its shear follows from them.
    #[must_use]
    pub fn isotropic(&self) -> (f32, f32) {
        let f = &self.fabric;
        let stretch = (f.stretch_warp * f.stretch_weft).sqrt();
        let ke = stretch / (2.0 * (1.0 + f.poisson));
        (ke, 2.0 * ke * f.poisson / (1.0 - f.poisson))
    }

    /// The `density`, `tri_ke`, `tri_ka` and `edge_ke` maps of a garment file that come closest to the
    /// fabric on a mesh with edges of `edge_length` meters. The mesh sets `edge_ke`, and the file holds
    /// neither the difference of warp and weft nor shear or hysteresis.
    ///
    /// # Errors
    /// [`Self::validate`]'s, and [`ClothError::BadParam`] for an edge length that is not positive.
    pub fn maps(&self, edge_length: f32) -> Result<[(&'static str, f32); 4], ClothError> {
        self.validate()?;
        let edge_ke = self.bending() / (HINGE_WIDTH * edge_length);
        if !(edge_length > 0.0 && edge_ke.is_finite()) {
            return Err(ClothError::BadParam { what: "edge_length" });
        }
        let (tri_ke, tri_ka) = self.isotropic();
        Ok([
            ("density", self.density()),
            ("tri_ke", tri_ke),
            ("tri_ka", tri_ka),
            ("edge_ke", edge_ke),
        ])
    }
}

/// A named fabric.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FabricRow {
    /// Name in the agent protocol and the editor.
    pub name: &'static str,
    /// One line on what it is.
    pub about: &'static str,
    /// Its numbers.
    pub fabric: Fabric,
}

/// The starter set.
pub static FABRICS: [FabricRow; 7] = [
    row(
        "light_cotton",
        "plain-woven shirt cotton",
        [115.0, 5.0, 20_000.0, 10_000.0, 50.0, 0.2, 0.4],
    ),
    row(
        "cotton_jersey",
        "knitted T-shirt cotton, stretchy across",
        [160.0, 2.0, 3300.0, 1200.0, 30.0, 0.3, 0.2],
    ),
    row(
        "silk",
        "light plain-woven silk",
        [60.0, 2.0, 16_000.0, 10_000.0, 20.0, 0.2, 0.1],
    ),
    row(
        "wool_suiting",
        "worsted wool for suits",
        [250.0, 12.0, 12_000.0, 7000.0, 45.0, 0.2, 0.4],
    ),
    row(
        "wool_coat",
        "milled wool for coats",
        [450.0, 40.0, 10_000.0, 6000.0, 67.0, 0.2, 2.0],
    ),
    row(
        "denim",
        "heavy cotton twill",
        [400.0, 50.0, 16_000.0, 8000.0, 170.0, 0.2, 5.0],
    ),
    row(
        "leather",
        "soft garment leather, without a grain",
        [600.0, 120.0, 5000.0, 5000.0, 600.0, 0.3, 10.0],
    ),
];

/// `values` in the order of the fields of [`Fabric`].
const fn row(name: &'static str, about: &'static str, values: [f32; 7]) -> FabricRow {
    let [
        weight,
        bending,
        stretch_warp,
        stretch_weft,
        shear,
        poisson,
        hysteresis,
    ] = values;
    FabricRow {
        name,
        about,
        fabric: Fabric {
            weight,
            bending,
            stretch_warp,
            stretch_weft,
            shear,
            poisson,
            hysteresis,
        },
    }
}

/// A fabric name [`FABRICS`] does not have.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("no fabric is named `{name}` (known: {known})", known = FABRICS.map(|row| row.name).join(", "))]
pub struct UnknownFabric {
    /// The name that was asked for.
    pub name: String,
}

impl UnknownFabric {
    /// The stable code of the agent protocol.
    #[must_use]
    pub fn code(&self) -> &'static str {
        "cloth_fabric_unknown"
    }
}

/// The row of [`FABRICS`] with this name.
///
/// # Errors
/// [`UnknownFabric`], which lists the known names.
pub fn fabric_by_name(name: &str) -> Result<&'static FabricRow, UnknownFabric> {
    FABRICS
        .iter()
        .find(|row| row.name == name)
        .ok_or_else(|| UnknownFabric {
            name: name.to_owned(),
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn every_row_is_valid_and_named_once() {
        for (i, row) in FABRICS.iter().enumerate() {
            FabricLayer::from(row.fabric).validate().unwrap();
            assert!(FABRICS[..i].iter().all(|other| other.name != row.name));
        }
    }

    #[test]
    fn maps_hold_the_isotropic_sheet() {
        let fabric = fabric_by_name("leather").unwrap().fabric;
        let layer = FabricLayer {
            fabric,
            interlining: Some(Interlining {
                weight: 40.0,
                bending: 10.0,
            }),
        };
        let [density, ke, ka, edge] = layer.maps(0.02).unwrap().map(|(_, value)| value);
        assert!((density - 0.64).abs() < 1e-6);
        let nu = ka / (ka + 2.0 * ke);
        assert!((nu - fabric.poisson).abs() < 1e-5);
        assert!((2.0 * ke * (1.0 + nu) - 5000.0).abs() < 0.1);
        assert!((edge * 0.02 * HINGE_WIDTH - 130e-6).abs() < 1e-9);
        assert!(layer.maps(0.0).is_err());
        assert!(layer.maps(f32::NAN).is_err());
    }

    #[test]
    fn a_value_out_of_range_is_named() {
        let mut layer = FabricLayer::from(FABRICS[0].fabric);
        layer.fabric.poisson = 1.0;
        assert_eq!(layer.validate(), Err(ClothError::BadParam { what: "poisson" }));
        layer.fabric.poisson = 0.2;
        layer.fabric.shear = f32::NAN;
        assert_eq!(layer.validate(), Err(ClothError::NonFinite { what: "shear" }));
    }
}
