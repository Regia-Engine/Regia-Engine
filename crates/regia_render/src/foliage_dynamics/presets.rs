// SPDX-License-Identifier: MPL-2.0
//! The foliage preset table (spec 141 § 3.2, § 9.2). A preset sets the material and aerodynamic
//! constants the cook and the run time read, and the classes the contact, audio and grass stages
//! look up (resistance, rustle bank, trample class). Values are typical green-wood and plant
//! figures from the public literature cited in spec 141 § 17 (bending modulus 4-12 GPa for green
//! wood, damping ratios 0.03-0.15 for field-measured trees, Strouhal flutter from the leaf width, a
//! negative reconfiguration exponent for leaves that streamline). The source format names a preset
//! by string, so adding one is not a format change.
//!
//! **Frequency band** (§ 9.2, ADR-10995): field measurements of tree sway put the first-mode
//! frequency roughly proportional to trunk diameter over height squared (Moore and Maguire,
//! Trees 18, 2004). That is the Euler-Bernoulli law of a uniform cantilever,
//! `f₁ = (β₁² / 2π) (d / 4) √(E / ρ) / h²` with `β₁ = 1.8751`, so each preset's band is centered on
//! it with its own `E / ρ`, and is [`BAND_LOW_FACTOR`]..[`BAND_HIGH_FACTOR`] times that wide: a
//! tapered stem is stiffer than the cylinder of its base diameter, a heavy crown is slower, and the
//! band takes both. A cooked or tuned plant outside the band gets a warning (the editor panel and
//! the agent methods show it); nothing is refused.

/// One preset row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FoliagePreset {
    /// The name `.plantdyn.ron` uses (`shrub`, `broadleaf_tree`, ...).
    pub name: &'static str,
    /// Green wood density `ρ_w`, kg/m³.
    pub wood_density_kg_m3: f64,
    /// Bending modulus `E`, Pa.
    pub bending_modulus_pa: f64,
    /// Damping ratio `ζ` of the first mode: the plant's linear (small-amplitude) damping, as a
    /// pull-and-release test measures it; the per-bone leaf drag adds an amplitude-dependent share
    /// at run time (ADR-11096).
    pub damping_ratio: f64,
    /// Leaf mass per leaf area, kg/m².
    pub leaf_areal_density_kg_m2: f64,
    /// Drag coefficient `C_d`.
    pub drag_coefficient: f64,
    /// Reconfiguration exponent `β ∈ [−1, 0]` (§ 4.2).
    pub reconfiguration_exponent: f64,
    /// Leaf width for the flutter frequency, meters (§ 4.2).
    pub leaf_width_m: f64,
    /// The soft clamp `α_max` of a joint's accumulated angle, radians (§ 4.3).
    pub alpha_max_rad: f64,
    /// Whether storm breaks apply (§ 10.3).
    pub breakable: bool,
    /// Modulus of rupture of the wood, Pa (§ 3.4, § 10.3).
    pub modulus_of_rupture_pa: f64,
    /// The resistance class a character walking through it reads (§ 6.5): `none`, `lawn`,
    /// `tall_grass`, `shrub` or `dense_shrub`.
    pub resistance_class: &'static str,
    /// The rustle bank contact and ambience play (§ 6.6): `grass`, `reed`, `leaves`, `needles`,
    /// `fronds` or `dry`.
    pub rustle_bank: &'static str,
    /// The trample class of § 6.4 (`lawn`, `meadow`, `tall_grass`, `crushed`), or `none` for a
    /// plant that is not stamped into the trample field.
    pub trample_class: &'static str,
    /// Typical plant heights for the preset, meters (`foliage.adopt` picks among the presets whose
    /// range holds the mesh's height).
    pub height_range_m: (f64, f64),
}

/// Lower edge of a preset's first-mode band, as a factor of the uniform-cantilever frequency.
pub const BAND_LOW_FACTOR: f64 = 0.25;

/// Upper edge of a preset's first-mode band, as a factor of the uniform-cantilever frequency.
pub const BAND_HIGH_FACTOR: f64 = 3.0;

/// `β₁² / 2π / 4` of the uniform cantilever (`β₁ = 1.875 104`): `f₁ = C √(E/ρ) d / h²`.
const CANTILEVER_COEFFICIENT: f64 =
    1.875_104_068_711_961 * 1.875_104_068_711_961 / std::f64::consts::TAU / 4.0;

/// Where a first-mode frequency sits against a preset's band ([`FoliagePreset::check_first_mode`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrequencyBand {
    /// The band's lower edge, Hz.
    pub low_hz: f64,
    /// The uniform-cantilever frequency the band is centered on, Hz.
    pub cantilever_hz: f64,
    /// The band's upper edge, Hz.
    pub high_hz: f64,
    /// The frequency checked, Hz.
    pub first_mode_hz: f64,
}

impl FrequencyBand {
    /// Whether the frequency lies inside the band.
    pub fn inside(&self) -> bool {
        (self.low_hz..=self.high_hz).contains(&self.first_mode_hz)
    }

    /// The warning text when the frequency lies outside the band, `None` inside.
    pub fn warning(&self, preset: &str) -> Option<String> {
        if self.inside() {
            return None;
        }
        let side = if self.first_mode_hz < self.low_hz {
            "below"
        } else {
            "above"
        };
        Some(format!(
            "first mode {:.3} Hz is {side} the {preset} band {:.3}-{:.3} Hz for this height and trunk (field-measured \
             scaling d/h²); check the preset or the overrides",
            self.first_mode_hz, self.low_hz, self.high_hz
        ))
    }
}

impl FoliagePreset {
    /// The first-mode band for a plant of `height_m` whose trunk (or main stem) has
    /// `base_diameter_m` low on it (the cook uses the main stem a quarter of the way up): `[BAND_LOW_FACTOR, BAND_HIGH_FACTOR]` times the uniform
    /// cantilever of the preset's `E / ρ`. Returns `(low, cantilever, high)` in Hz; zero for a
    /// non-positive height or diameter.
    pub fn first_mode_band_hz(&self, height_m: f64, base_diameter_m: f64) -> (f64, f64, f64) {
        let valid = height_m > 0.0 && base_diameter_m > 0.0;
        if !valid {
            return (0.0, 0.0, 0.0);
        }
        let c = CANTILEVER_COEFFICIENT
            * (self.bending_modulus_pa / self.wood_density_kg_m3).sqrt()
            * base_diameter_m
            / (height_m * height_m);
        (BAND_LOW_FACTOR * c, c, BAND_HIGH_FACTOR * c)
    }

    /// Checks a cooked first-mode frequency against the band for the plant's height and base
    /// diameter (spec 141 § 9.2).
    pub fn check_first_mode(&self, height_m: f64, base_diameter_m: f64, first_mode_hz: f64) -> FrequencyBand {
        let (low_hz, cantilever_hz, high_hz) = self.first_mode_band_hz(height_m, base_diameter_m);
        FrequencyBand {
            low_hz,
            cantilever_hz,
            high_hz,
            first_mode_hz,
        }
    }
}

/// The presets this build knows (spec 141 § 9.2). The first five are the modal cook's
/// (ADR-10974) and keep their values; the rest are ADR-10995's.
pub const FOLIAGE_PRESETS: &[FoliagePreset] = &[
    FoliagePreset {
        name: "shrub",
        wood_density_kg_m3: 900.0,
        bending_modulus_pa: 4.0e9,
        // Leaf-on: inside the sourced 0.086 ± 0.022 of whole broadleaf trees pulled and released
        // leaf-on (leaf-off 0.039 ± 0.013), Jackson et al. 2019, J. R. Soc. Interface
        // 16(155):20190116 (ADR-11096 item 2).
        damping_ratio: 0.10,
        leaf_areal_density_kg_m2: 0.25,
        drag_coefficient: 0.8,
        reconfiguration_exponent: -0.6,
        leaf_width_m: 0.04,
        alpha_max_rad: 1.2,
        breakable: false,
        modulus_of_rupture_pa: 40.0e6,
        resistance_class: "shrub",
        rustle_bank: "leaves",
        trample_class: "none",
        height_range_m: (0.3, 4.0),
    },
    FoliagePreset {
        name: "broadleaf_tree",
        wood_density_kg_m3: 900.0,
        bending_modulus_pa: 8.0e9,
        damping_ratio: 0.06,
        leaf_areal_density_kg_m2: 0.20,
        drag_coefficient: 0.6,
        reconfiguration_exponent: -0.5,
        leaf_width_m: 0.07,
        alpha_max_rad: 1.0,
        breakable: true,
        modulus_of_rupture_pa: 50.0e6,
        resistance_class: "none",
        rustle_bank: "leaves",
        trample_class: "none",
        height_range_m: (3.0, 45.0),
    },
    FoliagePreset {
        name: "conifer",
        wood_density_kg_m3: 800.0,
        bending_modulus_pa: 9.0e9,
        damping_ratio: 0.05,
        leaf_areal_density_kg_m2: 0.60,
        drag_coefficient: 0.5,
        reconfiguration_exponent: -0.4,
        leaf_width_m: 0.01,
        alpha_max_rad: 0.9,
        breakable: true,
        modulus_of_rupture_pa: 40.0e6,
        resistance_class: "none",
        rustle_bank: "needles",
        trample_class: "none",
        height_range_m: (2.0, 70.0),
    },
    FoliagePreset {
        name: "grass_clump",
        wood_density_kg_m3: 400.0,
        bending_modulus_pa: 1.5e9,
        damping_ratio: 0.12,
        leaf_areal_density_kg_m2: 0.15,
        drag_coefficient: 1.0,
        reconfiguration_exponent: -0.7,
        leaf_width_m: 0.01,
        alpha_max_rad: 1.4,
        breakable: false,
        modulus_of_rupture_pa: 20.0e6,
        resistance_class: "tall_grass",
        rustle_bank: "grass",
        trample_class: "meadow",
        height_range_m: (0.05, 1.5),
    },
    FoliagePreset {
        name: "reed",
        wood_density_kg_m3: 500.0,
        bending_modulus_pa: 5.0e9,
        damping_ratio: 0.08,
        leaf_areal_density_kg_m2: 0.20,
        drag_coefficient: 0.9,
        reconfiguration_exponent: -0.6,
        leaf_width_m: 0.02,
        alpha_max_rad: 1.3,
        breakable: false,
        modulus_of_rupture_pa: 30.0e6,
        resistance_class: "tall_grass",
        rustle_bank: "reed",
        trample_class: "tall_grass",
        height_range_m: (0.5, 5.0),
    },
    FoliagePreset {
        name: "fern",
        wood_density_kg_m3: 300.0,
        bending_modulus_pa: 1.0e9,
        damping_ratio: 0.10,
        leaf_areal_density_kg_m2: 0.12,
        drag_coefficient: 1.0,
        reconfiguration_exponent: -0.7,
        leaf_width_m: 0.03,
        alpha_max_rad: 1.3,
        breakable: false,
        modulus_of_rupture_pa: 15.0e6,
        resistance_class: "tall_grass",
        rustle_bank: "leaves",
        trample_class: "tall_grass",
        height_range_m: (0.15, 2.0),
    },
    FoliagePreset {
        name: "dense_shrub",
        wood_density_kg_m3: 950.0,
        bending_modulus_pa: 5.0e9,
        damping_ratio: 0.12,
        leaf_areal_density_kg_m2: 0.30,
        drag_coefficient: 0.9,
        reconfiguration_exponent: -0.5,
        leaf_width_m: 0.03,
        alpha_max_rad: 1.1,
        breakable: false,
        modulus_of_rupture_pa: 45.0e6,
        resistance_class: "dense_shrub",
        rustle_bank: "dry",
        trample_class: "none",
        height_range_m: (0.3, 4.0),
    },
    FoliagePreset {
        name: "broadleaf_sapling",
        wood_density_kg_m3: 850.0,
        bending_modulus_pa: 6.0e9,
        damping_ratio: 0.08,
        leaf_areal_density_kg_m2: 0.20,
        drag_coefficient: 0.7,
        reconfiguration_exponent: -0.5,
        leaf_width_m: 0.06,
        alpha_max_rad: 1.1,
        breakable: true,
        modulus_of_rupture_pa: 45.0e6,
        resistance_class: "shrub",
        rustle_bank: "leaves",
        trample_class: "none",
        height_range_m: (1.0, 6.0),
    },
    FoliagePreset {
        name: "palm",
        wood_density_kg_m3: 700.0,
        bending_modulus_pa: 7.0e9,
        damping_ratio: 0.05,
        leaf_areal_density_kg_m2: 0.35,
        drag_coefficient: 0.6,
        reconfiguration_exponent: -0.5,
        leaf_width_m: 0.15,
        alpha_max_rad: 0.9,
        breakable: true,
        modulus_of_rupture_pa: 40.0e6,
        resistance_class: "none",
        rustle_bank: "fronds",
        trample_class: "none",
        height_range_m: (2.0, 30.0),
    },
    FoliagePreset {
        name: "bamboo",
        wood_density_kg_m3: 700.0,
        bending_modulus_pa: 15.0e9,
        damping_ratio: 0.05,
        leaf_areal_density_kg_m2: 0.15,
        drag_coefficient: 0.7,
        reconfiguration_exponent: -0.5,
        leaf_width_m: 0.02,
        alpha_max_rad: 1.2,
        breakable: true,
        modulus_of_rupture_pa: 120.0e6,
        resistance_class: "dense_shrub",
        rustle_bank: "leaves",
        trample_class: "none",
        height_range_m: (1.5, 25.0),
    },
    FoliagePreset {
        name: "dead_tree",
        wood_density_kg_m3: 600.0,
        bending_modulus_pa: 9.0e9,
        damping_ratio: 0.03,
        leaf_areal_density_kg_m2: 0.0,
        drag_coefficient: 0.8,
        reconfiguration_exponent: 0.0,
        leaf_width_m: 0.05,
        alpha_max_rad: 0.7,
        breakable: true,
        modulus_of_rupture_pa: 30.0e6,
        resistance_class: "none",
        rustle_bank: "dry",
        trample_class: "none",
        height_range_m: (1.5, 40.0),
    },
    FoliagePreset {
        name: "crop",
        wood_density_kg_m3: 350.0,
        bending_modulus_pa: 2.0e9,
        damping_ratio: 0.10,
        leaf_areal_density_kg_m2: 0.20,
        drag_coefficient: 1.0,
        reconfiguration_exponent: -0.6,
        leaf_width_m: 0.05,
        alpha_max_rad: 1.3,
        breakable: false,
        modulus_of_rupture_pa: 20.0e6,
        resistance_class: "tall_grass",
        rustle_bank: "grass",
        trample_class: "tall_grass",
        height_range_m: (0.3, 3.5),
    },
];

/// The preset named `name`, if this build has it.
pub fn foliage_preset(name: &str) -> Option<&'static FoliagePreset> {
    FOLIAGE_PRESETS.iter().find(|p| p.name == name)
}
