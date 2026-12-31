// SPDX-License-Identifier: MPL-2.0
//! Apple GPU classes on macOS: which quality tier a Mac starts on, and how a tier draws on a
//! Retina display (ADR-16858, ADR-8821 items 3e and 3f).
//!
//! wgpu reports an Apple GPU by its marketing name (`"Apple M3 Max"`) and gives no core count, so
//! the class comes from the name and the core range from a table. The starting tier is not stored
//! per class: [`AppleGpuClass::default_tier`] derives it from the frame times measured on the
//! M5 ([`MEASURED_FRAMES`]) and the class's throughput relative to that chip, so a new
//! measurement moves every class at once. Only the M5 is measured; every other class is an
//! estimate and says so through [`AppleGpuClass::measured`].
//!
//! iOS and iPadOS name their GPUs the same way and have their own rules
//! ([`super::ios_quality_tier`]); [`AppleGpu::of_adapter`] is `None` there.

use regia_app::prelude::{Res, ResMut, Resource, bevy_ecs};

use super::{AdapterProfile, Evidence, QualityTier};
use crate::upscaler::UpscalerKind;
use crate::{AntiAliasing, RenderDevice, TemporalUpscaler};

/// The size of an Apple M-series chip within its generation, smallest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppleGpuVariant {
    /// The plain chip ("Apple M4").
    Base,
    /// "Apple M4 Pro".
    Pro,
    /// "Apple M4 Max".
    Max,
    /// "Apple M3 Ultra" (two Max dies).
    Ultra,
}

impl AppleGpuVariant {
    /// Every variant, smallest first.
    pub const ALL: [Self; 4] = [Self::Base, Self::Pro, Self::Max, Self::Ultra];

    /// Stable lowercase name (agent protocol): `base`, `pro`, `max` or `ultra`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Pro => "pro",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }
}

/// One row of [`APPLE_GPU_CLASSES`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppleGpuClass {
    /// Stable id, used as the detector's rule id (`apple_m5_pro`).
    pub id: &'static str,
    /// M-series generation (`5` for M5).
    pub generation: u8,
    /// Chip size.
    pub variant: AppleGpuVariant,
    /// Fewest GPU cores the chip ships with. The tier is derived from this one, because the
    /// adapter does not say which configuration it is.
    pub min_cores: u8,
    /// Most GPU cores the chip ships with.
    pub max_cores: u8,
}

const fn class(
    id: &'static str,
    generation: u8,
    variant: AppleGpuVariant,
    min_cores: u8,
    max_cores: u8,
) -> AppleGpuClass {
    AppleGpuClass {
        id,
        generation,
        variant,
        min_cores,
        max_cores,
    }
}

/// Every known M-series GPU, by generation and then by size.
pub const APPLE_GPU_CLASSES: &[AppleGpuClass] = &[
    class("apple_m1", 1, AppleGpuVariant::Base, 7, 8),
    class("apple_m1_pro", 1, AppleGpuVariant::Pro, 14, 16),
    class("apple_m1_max", 1, AppleGpuVariant::Max, 24, 32),
    class("apple_m1_ultra", 1, AppleGpuVariant::Ultra, 48, 64),
    class("apple_m2", 2, AppleGpuVariant::Base, 8, 10),
    class("apple_m2_pro", 2, AppleGpuVariant::Pro, 16, 19),
    class("apple_m2_max", 2, AppleGpuVariant::Max, 30, 38),
    class("apple_m2_ultra", 2, AppleGpuVariant::Ultra, 60, 76),
    class("apple_m3", 3, AppleGpuVariant::Base, 8, 10),
    class("apple_m3_pro", 3, AppleGpuVariant::Pro, 14, 18),
    class("apple_m3_max", 3, AppleGpuVariant::Max, 30, 40),
    class("apple_m3_ultra", 3, AppleGpuVariant::Ultra, 60, 80),
    class("apple_m4", 4, AppleGpuVariant::Base, 8, 10),
    class("apple_m4_pro", 4, AppleGpuVariant::Pro, 16, 20),
    class("apple_m4_max", 4, AppleGpuVariant::Max, 32, 40),
    class("apple_m5", 5, AppleGpuVariant::Base, 8, 10),
    class("apple_m5_pro", 5, AppleGpuVariant::Pro, 16, 20),
    class("apple_m5_max", 5, AppleGpuVariant::Max, 32, 40),
];

/// Per-core throughput of each generation relative to an M5 core. Estimates, not measurements:
/// they place the classes no machine here can measure.
const CORE_THROUGHPUT: [f32; 5] = [0.50, 0.54, 0.61, 0.77, 1.0];

/// GPU cores of the M5 that [`MEASURED_FRAMES`] was measured on.
pub const MEASURED_CORES: u8 = 10;

/// Share of the frame budget an estimated frame may use. The rest covers what the measurement
/// leaves out: presenting, the compositor, and a scene heavier than the one measured.
pub const FRAME_BUDGET_SHARE: f32 = 0.85;

/// One frame time measured on the M5 with [`MEASURED_CORES`] cores.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppleFrameCost {
    /// The tier drawn.
    pub tier: QualityTier,
    /// Mean whole-frame time, ms, at the Retina default of a scale 2 display.
    pub frame_ms: f32,
}

/// The measured frames [`AppleGpuClass::default_tier`] reads (`docs/perf-log.md` has the runs).
/// Metal gives no per-pass times here, so these are whole offscreen frames without presenting.
/// A tier without a row is never chosen above [`QualityTier::Low`].
pub const MEASURED_FRAMES: &[AppleFrameCost] = &[AppleFrameCost {
    tier: QualityTier::High,
    frame_ms: 28.241,
}];

impl AppleGpuClass {
    /// Throughput relative to the measured M5, for the smallest configuration of the chip.
    #[must_use]
    pub fn relative_throughput(&self) -> f32 {
        let index = usize::from(self.generation.saturating_sub(1));
        let core = CORE_THROUGHPUT.get(index).copied().unwrap_or(1.0);
        core * f32::from(self.min_cores) / f32::from(MEASURED_CORES)
    }

    /// The frame time this class is expected to need for `tier`, from `frames`. `None` when the
    /// tier has no measurement.
    #[must_use]
    pub fn estimated_frame_ms(&self, tier: QualityTier, frames: &[AppleFrameCost]) -> Option<f32> {
        frames
            .iter()
            .find(|f| f.tier == tier)
            .map(|f| f.frame_ms / self.relative_throughput())
    }

    /// The tier a Mac of this class starts on, from `frames`: the highest of Ultra, High and
    /// Medium whose estimate stays within [`FRAME_BUDGET_SHARE`] of its target frame time.
    /// Otherwise Low, or Very Low when Low misses [`QualityTier::VERY_LOW_TRIGGER_FPS`].
    #[must_use]
    pub fn tier_from(&self, frames: &[AppleFrameCost]) -> QualityTier {
        let fits = |tier: QualityTier, fps: f32| {
            self.estimated_frame_ms(tier, frames)
                .map(|ms| ms <= FRAME_BUDGET_SHARE * 1000.0 / fps)
        };
        for tier in [QualityTier::Ultra, QualityTier::High, QualityTier::Medium] {
            if fits(tier, tier.default_target_fps()) == Some(true) {
                return tier;
            }
        }
        if fits(QualityTier::Low, QualityTier::VERY_LOW_TRIGGER_FPS) == Some(false) {
            QualityTier::VeryLow
        } else {
            QualityTier::Low
        }
    }

    /// [`Self::tier_from`] with [`MEASURED_FRAMES`].
    #[must_use]
    pub fn default_tier(&self) -> QualityTier {
        self.tier_from(MEASURED_FRAMES)
    }

    /// Whether the class itself was measured (the M5), not estimated from it.
    #[must_use]
    pub fn measured(&self) -> bool {
        self.generation == 5 && self.variant == AppleGpuVariant::Base
    }

    /// Where the default tier comes from, for the detector.
    #[must_use]
    pub fn evidence(&self) -> Evidence {
        if self.measured() {
            Evidence::Measured(format!(
                "whole offscreen frames on a {MEASURED_CORES}-core M5 at half of a Retina display (ADR-16858)"
            ))
        } else {
            Evidence::ByClass(format!(
                "estimated at {:.2} times the measured M5, from its {} GPU cores (ADR-16858)",
                self.relative_throughput(),
                self.min_cores
            ))
        }
    }
}

/// An Apple GPU recognized on macOS.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppleGpu {
    /// The generation in the adapter's name.
    pub generation: u8,
    /// The variant in the adapter's name.
    pub variant: AppleGpuVariant,
    /// The row that stands for it.
    pub class: &'static AppleGpuClass,
}

impl AppleGpu {
    /// Reads an adapter name: `"Apple M4"`, `"Apple M3 Max"`. A word after the generation that is
    /// not a known size counts as the base chip, the smallest. A generation or size without a row
    /// takes the newest known generation and the largest size not above its own. `None` for any
    /// name that is not an M-series GPU.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let generation = crate::hwrt::apple_gpu_generation(name)?;
        let variant = match name.split_whitespace().nth(2) {
            Some("Pro") => AppleGpuVariant::Pro,
            Some("Max") => AppleGpuVariant::Max,
            Some("Ultra") => AppleGpuVariant::Ultra,
            _ => AppleGpuVariant::Base,
        };
        let class = APPLE_GPU_CLASSES
            .iter()
            .filter(|c| c.generation <= generation && c.variant <= variant)
            .max_by_key(|c| (c.generation, c.variant))?;
        Some(Self {
            generation,
            variant,
            class,
        })
    }

    /// The Apple GPU of a Mac's `adapter`; `None` on iOS, Android and every other GPU.
    #[must_use]
    pub fn of_adapter(adapter: &AdapterProfile) -> Option<Self> {
        if adapter.ios || adapter.android {
            return None;
        }
        Self::from_name(&adapter.name)
    }

    /// Whether the name has its own row (`false` for a chip newer than the table).
    #[must_use]
    pub fn known(&self) -> bool {
        self.class.generation == self.generation && self.class.variant == self.variant
    }
}

/// The scale a tier draws at on a display with backing scale `backing` on an Apple GPU: the
/// tier's own `tier_scale`, but never more than one pixel per point.
#[must_use]
pub fn retina_scale(tier_scale: f32, backing: f32) -> f32 {
    if backing.is_finite() && backing > 1.0 {
        tier_scale.min(1.0 / backing)
    } else {
        tier_scale
    }
}

/// The upscaler that rebuilds the Retina image for a profile with `anti_aliasing`. `None` for a
/// profile without temporal anti-aliasing: it keeps its own spatial filter.
///
/// Always a built-in upscaler: [`crate::upscaler::VendorUpscaler::MetalFx`] runs only when a host
/// selects it.
#[must_use]
pub fn retina_upscaler(anti_aliasing: AntiAliasing) -> Option<UpscalerKind> {
    matches!(anti_aliasing, AntiAliasing::Taa).then_some(UpscalerKind::Builtin(TemporalUpscaler::Taau))
}

/// The Apple GPU this app renders with on macOS, `None` inside for any other GPU. Published when
/// the render device appears or changes, so per-frame readers do not query the adapter.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveAppleGpu(pub Option<AppleGpu>);

/// `Render`, before the resolution policy: keeps [`LiveAppleGpu`] in step with the device.
pub(crate) fn publish_live_apple_gpu(device: Option<Res<RenderDevice>>, mut live: ResMut<LiveAppleGpu>) {
    use regia_app::prelude::DetectChanges;
    let Some(device) = device else { return };
    if !device.is_changed() || crate::MOBILE_OS {
        return;
    }
    let found = AppleGpu::from_name(&device.adapter.get_info().name);
    if live.0 != found {
        live.0 = found;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DeviceClass, GpuTierTable, detect};
    use super::*;
    use AppleGpuVariant::{Base, Max, Pro, Ultra};

    fn mac(name: &str) -> AdapterProfile {
        AdapterProfile {
            class: DeviceClass::Integrated,
            backend: "Metal".to_string(),
            timestamps: false,
            ..AdapterProfile::named(name, 0, None)
        }
    }

    #[test]
    fn every_m_series_name_finds_its_own_class() {
        for (name, id, generation, variant) in [
            ("Apple M1", "apple_m1", 1, Base),
            ("Apple M1 Pro", "apple_m1_pro", 1, Pro),
            ("Apple M1 Max", "apple_m1_max", 1, Max),
            ("Apple M1 Ultra", "apple_m1_ultra", 1, Ultra),
            ("Apple M2", "apple_m2", 2, Base),
            ("Apple M2 Pro", "apple_m2_pro", 2, Pro),
            ("Apple M2 Max", "apple_m2_max", 2, Max),
            ("Apple M2 Ultra", "apple_m2_ultra", 2, Ultra),
            ("Apple M3", "apple_m3", 3, Base),
            ("Apple M3 Pro", "apple_m3_pro", 3, Pro),
            ("Apple M3 Max", "apple_m3_max", 3, Max),
            ("Apple M3 Ultra", "apple_m3_ultra", 3, Ultra),
            ("Apple M4", "apple_m4", 4, Base),
            ("Apple M4 Pro", "apple_m4_pro", 4, Pro),
            ("Apple M4 Max", "apple_m4_max", 4, Max),
            ("Apple M5", "apple_m5", 5, Base),
            ("Apple M5 Pro", "apple_m5_pro", 5, Pro),
            ("Apple M5 Max", "apple_m5_max", 5, Max),
        ] {
            let gpu = AppleGpu::from_name(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(
                (gpu.class.id, gpu.generation, gpu.variant),
                (id, generation, variant)
            );
            assert!(gpu.known(), "{name}");
        }
    }

    #[test]
    fn a_name_without_a_row_takes_the_nearest_known_class() {
        for (name, id) in [
            ("Apple M6", "apple_m5"),
            ("Apple M6 Pro", "apple_m5_pro"),
            ("Apple M12 Ultra", "apple_m5_max"),
            ("Apple M4 Ultra", "apple_m4_max"),
        ] {
            let gpu = AppleGpu::from_name(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(gpu.class.id, id, "{name}");
            assert!(!gpu.known(), "{name}");
        }
        // An unknown size is the base chip, never a larger one.
        let odd = AppleGpu::from_name("Apple M5 Quad").expect("an M-series name");
        assert_eq!(odd.class.id, "apple_m5");
        for other in [
            "",
            "Apple",
            "Apple A17 GPU",
            "Apple Paravirtual device",
            "AMD Radeon Pro 5500M",
            "Intel(R) Iris(TM) Plus Graphics",
            "Apple M",
            "Apple M0",
            "Apple Max",
        ] {
            assert_eq!(AppleGpu::from_name(other), None, "{other:?}");
        }
    }

    #[test]
    fn phones_and_tablets_keep_their_own_rules() {
        let mut ipad = mac("Apple M4 GPU");
        assert!(AppleGpu::of_adapter(&ipad).is_some());
        ipad.ios = true;
        assert_eq!(AppleGpu::of_adapter(&ipad), None);
        assert!(
            !detect(&ipad, &GpuTierTable::builtin())
                .rule
                .starts_with("apple_m")
        );
    }

    #[test]
    fn every_class_starts_on_an_existing_desktop_profile() {
        for class in APPLE_GPU_CLASSES {
            let tier = class.default_tier();
            assert!(tier.is_desktop(), "{}: {tier}", class.id);
            assert!(QualityTier::EVERY.contains(&tier), "{}", class.id);
            assert!(class.min_cores <= class.max_cores, "{}", class.id);
            let mut settings = crate::RenderSettings::default();
            tier.apply(&mut settings);
            assert_eq!(QualityTier::of_settings(&settings), Some(tier), "{}", class.id);
            assert_eq!(settings.profile.temporal_upscaler, TemporalUpscaler::Taau);
        }
    }

    #[test]
    fn a_faster_class_never_starts_lower() {
        for a in APPLE_GPU_CLASSES {
            for b in APPLE_GPU_CLASSES {
                if a.relative_throughput() <= b.relative_throughput() {
                    let (low, high) = (a.default_tier().rank(), b.default_tier().rank());
                    assert!(low <= high, "{} above {}", a.id, b.id);
                }
            }
        }
    }

    #[test]
    fn the_tier_follows_the_measured_frames() {
        let m5 = AppleGpu::from_name("Apple M5").expect("M5").class;
        let at = |tier, frame_ms| AppleFrameCost { tier, frame_ms };
        // 8 of 10 cores: estimates are the measured time over 0.8; the 60 fps bar is 14.17 ms.
        assert_eq!(m5.tier_from(&[]), QualityTier::Low);
        assert_eq!(m5.tier_from(&[at(QualityTier::High, 11.3)]), QualityTier::High);
        assert_eq!(m5.tier_from(&[at(QualityTier::High, 11.4)]), QualityTier::Low);
        assert_eq!(
            m5.tier_from(&[at(QualityTier::High, 20.0), at(QualityTier::Medium, 10.0)]),
            QualityTier::Medium
        );
        // Low only has to hold 30 fps (28.33 ms after the share).
        assert_eq!(m5.tier_from(&[at(QualityTier::Low, 22.0)]), QualityTier::Low);
        assert_eq!(m5.tier_from(&[at(QualityTier::Low, 23.0)]), QualityTier::VeryLow);
    }

    #[test]
    fn detection_names_the_class_and_its_evidence() {
        let table = GpuTierTable::builtin();
        for class in APPLE_GPU_CLASSES {
            let size = match class.variant {
                Base => "",
                Pro => " Pro",
                Max => " Max",
                Ultra => " Ultra",
            };
            let found = detect(&mac(&format!("Apple M{}{size}", class.generation)), &table);
            assert_eq!(found.rule, class.id);
            assert_eq!(found.tier, class.default_tier(), "{}", class.id);
            assert_eq!(
                found.evidence,
                if class.measured() { "measured" } else { "by_class" }
            );
            assert!(found.caps.is_empty(), "{:?}", found.caps);
        }
        assert_eq!(detect(&mac("Apple M7 Max"), &table).evidence, "by_class");
        assert_eq!(detect(&mac("Apple M7"), &table).evidence, "by_class");
        assert_eq!(detect(&mac("Apple Paravirtual device"), &table).rule, "fallback");
    }

    #[test]
    fn a_games_own_row_wins_over_the_class() {
        let mut table = GpuTierTable::builtin();
        table.prepend([super::super::GpuRule {
            id: "game_m5".to_string(),
            vendor: None,
            device_ids: Vec::new(),
            any: vec!["Apple M5".to_string()],
            all: Vec::new(),
            none: Vec::new(),
            class: None,
            tier: QualityTier::Ultra,
            evidence: Evidence::Guess("a game's choice".to_string()),
        }]);
        assert_eq!(detect(&mac("Apple M5"), &table).rule, "game_m5");
    }

    #[test]
    fn retina_scale_is_at_most_one_pixel_per_point() {
        assert_eq!(retina_scale(1.0, 2.0), 0.5);
        assert_eq!(retina_scale(0.75, 2.0), 0.5);
        assert_eq!(retina_scale(0.67, 1.0), 0.67);
        assert_eq!(retina_scale(1.0 / 3.0, 2.0), 1.0 / 3.0);
        assert_eq!(retina_scale(0.75, f32::NAN), 0.75);
    }

    #[test]
    fn the_retina_upscaler_is_the_one_the_tiers_draw_with() {
        for tier in QualityTier::EVERY {
            let profile = tier.profile();
            if let Some(kind) = retina_upscaler(profile.anti_aliasing) {
                assert_eq!(kind, UpscalerKind::Builtin(profile.temporal_upscaler), "{tier}");
            }
        }
        assert_eq!(retina_upscaler(AntiAliasing::Fxaa), None);
    }
}
