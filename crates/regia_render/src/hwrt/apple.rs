// SPDX-License-Identifier: MPL-2.0
//! Hardware ray tracing on Apple GPUs through Metal: the default-on rule (ADR-8896, ADR-8821
//! items 2 and 3f).
//!
//! wgpu 30.0.1 offers `EXPERIMENTAL_RAY_QUERY` on Metal only on macOS 15 or later, on a device
//! that answers `supportsRaytracing` and `supportsRaytracingFromRender` (read from the published
//! `wgpu-hal` 30.0.1 source, `src/metal/adapter.rs`). It never offers
//! `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` on Metal (naga 30.0.1's MSL writer has no hit-vertex
//! return), so ReSTIR GI, which reads the hit triangle that way, cannot run there.
//!
//! Every ray-traced feature stays opt-in for users on every class
//! ([`crate::RenderProfile::sun_shadow_trace`], [`crate::RenderProfile::restir_gi`]). This module
//! answers a narrower question for the Apple default profiles: may a feature be **on by default**
//! for an Apple GPU class? Only when the OS and the adapter allow it and a cost *measured on that
//! class* (never assumed: M1 and M2 answer the API but trace in shader code) fits
//! [`RT_FEATURE_BUDGET_MS`]. Pure functions of their inputs, so every branch is tested on Linux.

use super::probe::RayTracingProbe;

/// The first macOS major version on which wgpu 30.0.1 offers Metal ray queries.
pub const MIN_MACOS_MAJOR_FOR_RAY_QUERIES: u16 = 15;

/// The GPU time a ray-traced feature may add over the path it replaces, at the class's default
/// profile and resolution, to be on by default: a tenth of a 60 Hz frame (16.67 ms). ADR-8896.
pub const RT_FEATURE_BUDGET_MS: f32 = 1.667;

/// A macOS version (`major.minor`; the patch level is ignored).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MacosVersion {
    /// Major version (`15` for macOS 15 Sequoia, `26` for macOS 26).
    pub major: u16,
    /// Minor version.
    pub minor: u16,
}

impl MacosVersion {
    /// Parses `"26.6"`, `"15"` or `"15.0.1"`. `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = match parts.next() {
            None => 0,
            Some(minor) => minor.parse().ok()?,
        };
        match parts.next() {
            None => {}
            Some(patch) => {
                patch.parse::<u16>().ok()?;
            }
        }
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor })
    }

    /// The `ProductVersion` of a `SystemVersion.plist` (`/System/Library/CoreServices/`): the
    /// `<string>` right after `<key>ProductVersion</key>`. `None` when absent or malformed.
    #[must_use]
    pub fn from_system_version_plist(plist: &str) -> Option<Self> {
        let after_key = plist.split_once("<key>ProductVersion</key>")?.1;
        let value = after_key.trim_start().strip_prefix("<string>")?;
        let (value, _) = value.split_once("</string>")?;
        Self::parse(value)
    }

    /// Whether wgpu 30.0.1 may offer Metal ray queries on this OS (macOS 15 or later).
    #[must_use]
    pub fn allows_ray_queries(self) -> bool {
        self.major >= MIN_MACOS_MAJOR_FOR_RAY_QUERIES
    }
}

impl std::fmt::Display for MacosVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// The macOS version this process runs on, read from `SystemVersion.plist`. `None` on every other
/// OS, or when the file cannot be read.
#[must_use]
pub fn running_macos_version() -> Option<MacosVersion> {
    crate::platform::macos_system_version_plist()
        .and_then(|plist| MacosVersion::from_system_version_plist(&plist))
}

/// The Apple GPU generation of a Metal adapter name: `"Apple M5"` and `"Apple M3 Pro"` give 5 and
/// 3. `None` for any other name (an Intel or AMD GPU in an older Mac, an A-series name).
#[must_use]
pub fn apple_gpu_generation(adapter_name: &str) -> Option<u8> {
    let rest = adapter_name.trim().strip_prefix("Apple M")?;
    let digits_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    let (digits, tail) = rest.split_at(digits_end);
    if !(tail.is_empty() || tail.starts_with(' ')) {
        return None;
    }
    digits.parse().ok().filter(|generation| *generation > 0)
}

/// A ray-traced feature the default rule covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetalRtFeature {
    /// The sun-shadow trace ([`crate::RenderProfile::sun_shadow_trace`] `On`).
    SunShadowTrace,
    /// ReSTIR GI ([`crate::RenderProfile::restir_gi`]); needs hit-vertex return.
    RestirGi,
}

impl MetalRtFeature {
    /// Every feature.
    pub const ALL: [Self; 2] = [Self::SunShadowTrace, Self::RestirGi];

    /// `"sun_shadow_trace"` or `"restir_gi"` (agent protocol).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SunShadowTrace => "sun_shadow_trace",
            Self::RestirGi => "restir_gi",
        }
    }

    /// Whether the feature needs `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` besides ray queries.
    #[must_use]
    pub fn needs_vertex_return(self) -> bool {
        matches!(self, Self::RestirGi)
    }
}

/// One measured cost of a ray-traced feature on an Apple GPU generation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetalRtCost {
    /// Apple GPU generation measured (`5` for M5).
    pub generation: u8,
    /// The feature.
    pub feature: MetalRtFeature,
    /// GPU milliseconds the feature adds over the path it replaces (an upper bound when only the
    /// feature's own pass was timed), at [`Self::pixels`] (`docs/perf-log.md` has the run).
    pub added_ms: f32,
    /// Pixels (one ray each) the measurement traced: `1920 * 1080` for a 1080p run.
    pub pixels: u32,
}

impl MetalRtCost {
    /// The cost at `pixels` rays, scaled linearly from the measured run (a per-pixel trace's cost
    /// follows its ray count). `None` keeps the measured resolution.
    #[must_use]
    pub fn ms_at(&self, pixels: Option<u32>) -> f32 {
        match pixels {
            Some(p) if self.pixels > 0 => self.added_ms * (p as f32 / self.pixels as f32),
            _ => self.added_ms,
        }
    }
}

/// The measured costs the default rule reads (ADR-8896 has the runs). A generation newer than
/// every measured one reads the newest row (unknown future chips map to the newest known class);
/// an older one without its own row is not measured.
///
/// - M5, sun-shadow trace: the ray-query trace pass alone, 1920 x 1080 rays against 1600
///   instances (19,200 triangles), 1.130 / 1.133 / 1.134 ms in three runs on an Apple M5 MacBook
///   Air, macOS 26.6 (`hwrt_metal` `shadow_trace_gpu_cost_on_this_adapter`). The trace replaces the
///   contact-shadow pass, so this is an upper bound of what it adds.
pub const MEASURED_COSTS: &[MetalRtCost] = &[MetalRtCost {
    generation: 5,
    feature: MetalRtFeature::SunShadowTrace,
    added_ms: 1.134,
    pixels: 1920 * 1080,
}];

/// Why a feature is on or off by default on a Metal adapter. [`Self::code`] is part of the agent
/// protocol (`render.hwrt` `metal_defaults`, `book/agents/hwrt.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetalRtReason {
    /// The measured cost fits [`RT_FEATURE_BUDGET_MS`]: on by default.
    FitsBudget,
    /// The adapter is not a Metal adapter: the rule does not apply (the feature stays opt-in).
    NotMetal,
    /// The OS is older than macOS 15: never on.
    MacosBelow15,
    /// The adapter offers no ray queries.
    NoAdapterRayQuery,
    /// The feature needs hit-vertex return, which wgpu 30.0.1 never offers on Metal.
    NoVertexReturn,
    /// The adapter name is not an Apple M-series GPU.
    UnknownAppleGpu,
    /// No cost has been measured on this generation (M1 and M2 trace in shader code: measure,
    /// never assume).
    NotMeasured,
    /// The measured cost is over [`RT_FEATURE_BUDGET_MS`].
    OverBudget,
}

impl MetalRtReason {
    /// Stable lowercase code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::FitsBudget => "metal_rt_fits_budget",
            Self::NotMetal => "metal_rt_not_metal",
            Self::MacosBelow15 => "metal_rt_macos_below_15",
            Self::NoAdapterRayQuery => "metal_rt_no_adapter_ray_query",
            Self::NoVertexReturn => "metal_rt_no_vertex_return",
            Self::UnknownAppleGpu => "metal_rt_unknown_apple_gpu",
            Self::NotMeasured => "metal_rt_not_measured",
            Self::OverBudget => "metal_rt_over_budget",
        }
    }

    /// One sentence for logs and the agent.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::FitsBudget => "the cost measured on this Apple GPU class fits the ray-tracing budget",
            Self::NotMetal => "not a Metal adapter: ray-traced features stay opt-in",
            Self::MacosBelow15 => "Metal ray queries need macOS 15 or later",
            Self::NoAdapterRayQuery => "the Metal adapter offers no ray queries",
            Self::NoVertexReturn => {
                "the feature needs hit-vertex return, which wgpu 30.0.1 does not offer on Metal"
            }
            Self::UnknownAppleGpu => "the adapter is not a known Apple M-series GPU",
            Self::NotMeasured => "no cost has been measured on this Apple GPU class",
            Self::OverBudget => "the cost measured on this Apple GPU class is over the ray-tracing budget",
        }
    }
}

/// The default-on verdict for one feature on one adapter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetalRtDefault {
    /// The feature.
    pub feature: MetalRtFeature,
    /// On by default.
    pub on: bool,
    /// Why.
    pub reason: MetalRtReason,
    /// The measured cost the verdict read, if any.
    pub cost: Option<MetalRtCost>,
    /// That cost at the render resolution the verdict was asked for (milliseconds), if any.
    pub cost_ms: Option<f32>,
}

/// The cost row `costs` holds for `generation` and `feature`: its own row, or for a generation
/// newer than every measured one, the newest row.
#[must_use]
pub fn measured_cost(costs: &[MetalRtCost], generation: u8, feature: MetalRtFeature) -> Option<MetalRtCost> {
    let rows = costs.iter().filter(|c| c.feature == feature);
    if let Some(own) = rows.clone().find(|c| c.generation == generation) {
        return Some(*own);
    }
    rows.max_by_key(|c| c.generation)
        .filter(|newest| newest.generation < generation)
        .copied()
}

/// Whether `feature` is on by default on the adapter `probe` describes (named `adapter_name`),
/// on `macos` (`None` when unknown: the adapter's own gate decides), with the measured `costs`,
/// for a profile that renders `render_pixels` pixels (the internal resolution after render
/// scale; `None` reads each cost at its measured resolution).
#[must_use]
pub fn metal_rt_default(
    feature: MetalRtFeature,
    adapter_name: &str,
    probe: &RayTracingProbe,
    macos: Option<MacosVersion>,
    costs: &[MetalRtCost],
    render_pixels: Option<u32>,
) -> MetalRtDefault {
    let verdict = |reason, cost: Option<MetalRtCost>| MetalRtDefault {
        feature,
        on: reason == MetalRtReason::FitsBudget,
        reason,
        cost,
        cost_ms: cost.map(|c| c.ms_at(render_pixels)),
    };
    if probe.backend != wgpu::Backend::Metal {
        return verdict(MetalRtReason::NotMetal, None);
    }
    if macos.is_some_and(|v| !v.allows_ray_queries()) {
        return verdict(MetalRtReason::MacosBelow15, None);
    }
    if !probe.ray_query || !probe.limits.is_usable() {
        return verdict(MetalRtReason::NoAdapterRayQuery, None);
    }
    if feature.needs_vertex_return() && !probe.vertex_return {
        return verdict(MetalRtReason::NoVertexReturn, None);
    }
    let Some(generation) = apple_gpu_generation(adapter_name) else {
        return verdict(MetalRtReason::UnknownAppleGpu, None);
    };
    match measured_cost(costs, generation, feature) {
        None => verdict(MetalRtReason::NotMeasured, None),
        Some(cost) if cost.ms_at(render_pixels) <= RT_FEATURE_BUDGET_MS => {
            verdict(MetalRtReason::FitsBudget, Some(cost))
        }
        Some(cost) => verdict(MetalRtReason::OverBudget, Some(cost)),
    }
}

/// [`metal_rt_default`] for every [`MetalRtFeature`], with [`MEASURED_COSTS`], at
/// `render_pixels` (`None`: each cost at its measured resolution).
#[must_use]
pub fn metal_rt_defaults(
    adapter_name: &str,
    probe: &RayTracingProbe,
    macos: Option<MacosVersion>,
    render_pixels: Option<u32>,
) -> [MetalRtDefault; 2] {
    MetalRtFeature::ALL
        .map(|feature| metal_rt_default(feature, adapter_name, probe, macos, MEASURED_COSTS, render_pixels))
}

/// Applies [`metal_rt_defaults`] to an Apple default `profile`, setting
/// [`crate::RenderProfile::sun_shadow_trace`] to [`super::RtShadowRequest::On`] only when
/// [`MetalRtFeature::SunShadowTrace`] is on by default (`Off` otherwise), and returns the
/// per-feature verdicts.
///
/// Preserves [`crate::RenderSettings::preset`] and [`crate::quality::QualityTier::of_settings`],
/// both of which mask `sun_shadow_trace`.
pub fn apply_metal_rt_defaults(
    profile: &mut crate::RenderProfile,
    adapter_name: &str,
    probe: &RayTracingProbe,
    macos: Option<MacosVersion>,
    render_pixels: Option<u32>,
) -> [MetalRtDefault; 2] {
    let verdicts = metal_rt_defaults(adapter_name, probe, macos, render_pixels);
    let sun_on = verdicts
        .iter()
        .any(|v| v.feature == MetalRtFeature::SunShadowTrace && v.on);
    profile.sun_shadow_trace = if sun_on {
        super::RtShadowRequest::On
    } else {
        super::RtShadowRequest::Off
    };
    verdicts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hwrt::AccelLimits;

    fn limits() -> AccelLimits {
        // wgpu-hal 30.0.1's Metal limits (`src/metal/adapter.rs`).
        AccelLimits {
            max_blas_primitive_count: 1 << 28,
            max_blas_geometry_count: 1 << 24,
            max_tlas_instance_count: 1 << 24,
            max_acceleration_structures_per_shader_stage: 29,
        }
    }

    fn probe(backend: wgpu::Backend, ray_query: bool, vertex_return: bool) -> RayTracingProbe {
        RayTracingProbe {
            backend,
            ray_query,
            vertex_return,
            limits: if ray_query {
                limits()
            } else {
                AccelLimits::default()
            },
        }
    }

    fn metal(ray_query: bool) -> RayTracingProbe {
        probe(wgpu::Backend::Metal, ray_query, false)
    }

    const P1080: u32 = 1920 * 1080;

    const fn cost(generation: u8, feature: MetalRtFeature, added_ms: f32) -> MetalRtCost {
        MetalRtCost {
            generation,
            feature,
            added_ms,
            pixels: P1080,
        }
    }

    fn v(major: u16, minor: u16) -> Option<MacosVersion> {
        Some(MacosVersion { major, minor })
    }

    #[test]
    fn macos_versions_parse_and_gate_at_15() {
        assert_eq!(MacosVersion::parse("26.6"), v(26, 6));
        assert_eq!(MacosVersion::parse(" 15 "), v(15, 0));
        assert_eq!(MacosVersion::parse("15.0.1"), v(15, 0));
        for bad in ["", "15.", "x.1", "15.1.2.3", "15.a", "15.1.b", "-1"] {
            assert_eq!(MacosVersion::parse(bad), None, "{bad:?}");
        }
        assert!(!MacosVersion { major: 13, minor: 0 }.allows_ray_queries());
        assert!(!MacosVersion { major: 14, minor: 7 }.allows_ray_queries());
        assert!(MacosVersion { major: 15, minor: 0 }.allows_ray_queries());
        assert!(MacosVersion { major: 26, minor: 6 }.allows_ray_queries());
        assert_eq!(MacosVersion { major: 26, minor: 6 }.to_string(), "26.6");
    }

    #[test]
    fn the_product_version_is_read_from_system_version_plist() {
        let plist = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>BuildID</key>\n\t\
                     <string>abc</string>\n\t<key>ProductBuildVersion</key>\n\t<string>25G72</string>\n\t\
                     <key>ProductName</key>\n\t<string>macOS</string>\n\t<key>ProductVersion</key>\n\t\
                     <string>26.6</string>\n</dict>\n</plist>\n";
        assert_eq!(MacosVersion::from_system_version_plist(plist), v(26, 6));
        assert_eq!(MacosVersion::from_system_version_plist("<dict></dict>"), None);
        assert_eq!(
            MacosVersion::from_system_version_plist("<key>ProductVersion</key><integer>15</integer>"),
            None
        );
    }

    #[test]
    fn apple_generations_come_from_the_adapter_name() {
        for (name, generation) in [
            ("Apple M1", Some(1)),
            ("Apple M1 Pro", Some(1)),
            ("Apple M1 Max", Some(1)),
            ("Apple M1 Ultra", Some(1)),
            ("Apple M2", Some(2)),
            ("Apple M2 Ultra", Some(2)),
            ("Apple M3", Some(3)),
            ("Apple M3 Max", Some(3)),
            ("Apple M4 Pro", Some(4)),
            ("Apple M5", Some(5)),
            ("Apple M12 Max", Some(12)),
            ("Apple M0", None),
            ("Apple M", None),
            ("Apple M5X", None),
            ("Apple A17 Pro GPU", None),
            ("AMD Radeon Pro 5500M", None),
            ("Intel(R) UHD Graphics 630", None),
            ("", None),
        ] {
            assert_eq!(apple_gpu_generation(name), generation, "{name:?}");
        }
    }

    /// The tier rule as a table: class x OS x adapter feature x measured cost -> on/off.
    #[test]
    fn the_tier_rule_table() {
        use MetalRtFeature::{RestirGi, SunShadowTrace};
        use MetalRtReason::*;
        let costs = [
            cost(3, SunShadowTrace, 1.2),
            cost(5, SunShadowTrace, 0.8),
            cost(4, SunShadowTrace, 2.5),
        ];
        let rows: &[(
            &str,
            Option<MacosVersion>,
            RayTracingProbe,
            MetalRtFeature,
            MetalRtReason,
        )] = &[
            // Below macOS 15: never, whatever the adapter reports.
            ("Apple M5", v(14, 7), metal(true), SunShadowTrace, MacosBelow15),
            ("Apple M5", v(13, 0), metal(false), SunShadowTrace, MacosBelow15),
            // macOS 15+: measured classes inside the budget are on.
            ("Apple M5", v(15, 0), metal(true), SunShadowTrace, FitsBudget),
            ("Apple M5", v(26, 6), metal(true), SunShadowTrace, FitsBudget),
            ("Apple M3 Pro", v(26, 6), metal(true), SunShadowTrace, FitsBudget),
            // A measured class over the budget is off.
            ("Apple M4", v(26, 6), metal(true), SunShadowTrace, OverBudget),
            // M1/M2 answer the API but trace in shader code: off until measured.
            ("Apple M1", v(26, 6), metal(true), SunShadowTrace, NotMeasured),
            ("Apple M2 Max", v(15, 1), metal(true), SunShadowTrace, NotMeasured),
            // A newer generation than every measured one reads the newest row (M5).
            ("Apple M6", v(26, 6), metal(true), SunShadowTrace, FitsBudget),
            // No adapter feature: off (the OS unknown leaves the gate to wgpu).
            ("Apple M5", None, metal(false), SunShadowTrace, NoAdapterRayQuery),
            ("Apple M5", None, metal(true), SunShadowTrace, FitsBudget),
            // ReSTIR GI needs hit-vertex return, which Metal never offers in wgpu 30.0.1.
            ("Apple M5", v(26, 6), metal(true), RestirGi, NoVertexReturn),
            // ... and with it offered (a later wgpu), it still waits for a measurement.
            (
                "Apple M5",
                v(26, 6),
                probe(wgpu::Backend::Metal, true, true),
                RestirGi,
                NotMeasured,
            ),
            // Not an Apple M GPU.
            (
                "AMD Radeon Pro 5500M",
                v(15, 0),
                metal(true),
                SunShadowTrace,
                UnknownAppleGpu,
            ),
            // Not Metal: the rule does not apply.
            (
                "NVIDIA GeForce RTX 5090",
                None,
                probe(wgpu::Backend::Vulkan, true, true),
                SunShadowTrace,
                NotMetal,
            ),
        ];
        for (name, macos, probe, feature, reason) in rows {
            let d = metal_rt_default(*feature, name, probe, *macos, &costs, None);
            assert_eq!(d.reason, *reason, "{name} {macos:?} {feature:?}");
            assert_eq!(d.on, *reason == FitsBudget, "{name} {macos:?} {feature:?}");
            assert_eq!(d.feature, *feature);
            assert_eq!(d.cost.is_some(), matches!(reason, FitsBudget | OverBudget));
            assert_eq!(d.cost_ms, d.cost.map(|c| c.added_ms), "measured resolution");
        }
    }

    #[test]
    fn a_zero_acceleration_limit_counts_as_no_ray_queries() {
        let mut p = metal(true);
        p.limits.max_acceleration_structures_per_shader_stage = 0;
        let d = metal_rt_default(
            MetalRtFeature::SunShadowTrace,
            "Apple M5",
            &p,
            v(26, 6),
            &[cost(5, MetalRtFeature::SunShadowTrace, 0.1)],
            None,
        );
        assert_eq!(d.reason, MetalRtReason::NoAdapterRayQuery);
    }

    #[test]
    fn the_budget_edge_is_inclusive() {
        let at = [cost(5, MetalRtFeature::SunShadowTrace, RT_FEATURE_BUDGET_MS)];
        let over = [cost(
            5,
            MetalRtFeature::SunShadowTrace,
            RT_FEATURE_BUDGET_MS + 0.001,
        )];
        let run = |costs: &[MetalRtCost]| {
            metal_rt_default(
                MetalRtFeature::SunShadowTrace,
                "Apple M5",
                &metal(true),
                v(26, 6),
                costs,
                None,
            )
            .on
        };
        assert!(run(&at));
        assert!(!run(&over));
    }

    #[test]
    fn older_unmeasured_generations_never_borrow_a_newer_row() {
        let costs = [cost(5, MetalRtFeature::SunShadowTrace, 0.5)];
        assert_eq!(measured_cost(&costs, 3, MetalRtFeature::SunShadowTrace), None);
        assert_eq!(
            measured_cost(&costs, 5, MetalRtFeature::SunShadowTrace),
            Some(costs[0])
        );
        assert_eq!(
            measured_cost(&costs, 7, MetalRtFeature::SunShadowTrace),
            Some(costs[0])
        );
        assert_eq!(measured_cost(&costs, 7, MetalRtFeature::RestirGi), None);
    }

    #[test]
    fn the_cost_scales_with_the_render_resolution() {
        let costs = [cost(5, MetalRtFeature::SunShadowTrace, 1.134)];
        let run = |pixels: Option<u32>| {
            metal_rt_default(
                MetalRtFeature::SunShadowTrace,
                "Apple M5",
                &metal(true),
                v(26, 6),
                &costs,
                pixels,
            )
        };
        // 1080p: the measured row.
        let at_1080 = run(Some(P1080));
        assert!(at_1080.on);
        assert!((at_1080.cost_ms.unwrap_or(0.0) - 1.134).abs() < 1e-4);
        // The 13-inch MacBook Air's native 2560 x 1664: about twice the rays, over the budget.
        let native = run(Some(2560 * 1664));
        assert_eq!(native.reason, MetalRtReason::OverBudget);
        assert!(
            native.cost_ms.is_some_and(|ms| ms > 2.0 && ms < 2.5),
            "{native:?}"
        );
        // Half that per axis (render scale 0.5): a quarter of the rays.
        let half = run(Some(1280 * 832));
        assert!(half.on, "{half:?}");
        assert_eq!(
            MetalRtCost {
                pixels: 0,
                ..costs[0]
            }
            .ms_at(Some(P1080)),
            1.134
        );
    }

    #[test]
    fn the_shipped_table_keeps_every_off_reason_honest() {
        // ReSTIR GI is off on Metal (no vertex return in wgpu 30.0.1) whatever the table holds, and
        // nothing is on below macOS 15 or on an unmeasured M1.
        for name in ["Apple M1", "Apple M3", "Apple M5", "Apple M9 Ultra"] {
            let [sun, gi] = metal_rt_defaults(name, &metal(true), v(26, 6), None);
            assert_eq!(gi.reason, MetalRtReason::NoVertexReturn, "{name}");
            assert_eq!(sun.feature, MetalRtFeature::SunShadowTrace);
            let [old_sun, _] = metal_rt_defaults(name, &metal(true), v(14, 6), None);
            assert!(!old_sun.on, "{name}");
        }
        assert!(
            MEASURED_COSTS.iter().all(|c| c.generation >= 3),
            "M1/M2 rows need their own measurement"
        );
        assert!(MEASURED_COSTS.iter().all(|c| c.pixels > 0 && c.added_ms > 0.0));
        let at = |name: &str, pixels: Option<u32>| metal_rt_defaults(name, &metal(true), v(26, 6), pixels)[0];
        // Measured on M5 (ADR-8896): the 1080p sun trace fits; M3 and M4 were not measured.
        assert_eq!(at("Apple M5", Some(P1080)).reason, MetalRtReason::FitsBudget);
        assert_eq!(at("Apple M6", Some(P1080)).reason, MetalRtReason::FitsBudget);
        assert_eq!(at("Apple M3 Max", Some(P1080)).reason, MetalRtReason::NotMeasured);
        assert_eq!(at("Apple M4", Some(P1080)).reason, MetalRtReason::NotMeasured);
        assert_eq!(at("Apple M1", Some(P1080)).reason, MetalRtReason::NotMeasured);
        assert_eq!(
            at("Apple M5", Some(2560 * 1664)).reason,
            MetalRtReason::OverBudget
        );
    }

    #[test]
    fn reason_codes_are_unique_lowercase_protocol_codes() {
        let all = [
            MetalRtReason::FitsBudget,
            MetalRtReason::NotMetal,
            MetalRtReason::MacosBelow15,
            MetalRtReason::NoAdapterRayQuery,
            MetalRtReason::NoVertexReturn,
            MetalRtReason::UnknownAppleGpu,
            MetalRtReason::NotMeasured,
            MetalRtReason::OverBudget,
        ];
        let mut codes: Vec<_> = all.iter().map(|r| r.code()).collect();
        for code in &codes {
            assert!(
                code.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{code}"
            );
        }
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
        assert!(all.iter().all(|r| !r.message().is_empty()));
    }

    #[test]
    fn apply_metal_rt_defaults_sets_sun_shadow_trace_only_when_on() {
        let mut on_profile = crate::RenderProfile::from_preset(crate::RenderProfilePreset::DesktopHigh);
        let verdicts =
            apply_metal_rt_defaults(&mut on_profile, "Apple M5", &metal(true), v(26, 6), Some(P1080));
        assert!(verdicts[0].on);
        assert_eq!(on_profile.sun_shadow_trace, crate::hwrt::RtShadowRequest::On);

        let mut retina_profile = on_profile.clone();
        let retina_verdicts = apply_metal_rt_defaults(
            &mut retina_profile,
            "Apple M5",
            &metal(true),
            v(26, 6),
            Some(2560 * 1664),
        );
        assert_eq!(retina_verdicts[0].reason, MetalRtReason::OverBudget);
        assert_eq!(retina_profile.sun_shadow_trace, crate::hwrt::RtShadowRequest::Off);

        let mut old_os = on_profile.clone();
        let old_verdicts =
            apply_metal_rt_defaults(&mut old_os, "Apple M5", &metal(true), v(14, 6), Some(P1080));
        assert_eq!(old_verdicts[0].reason, MetalRtReason::MacosBelow15);
        assert_eq!(old_os.sun_shadow_trace, crate::hwrt::RtShadowRequest::Off);
    }
}
