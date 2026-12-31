// SPDX-License-Identifier: MPL-2.0
//! Dynamic GI quality tiers (`specs/79-dynamic-gi.md`, ADR-1679; `specs/27` § 4.2 stage 2a).
//!
//! The GPU irradiance probes (`crate::ddgi`, ADR-132) are traced against the exact terrain
//! heightfield and per-mesh signed-distance bricks, and every shading lookup weighs its probes
//! by their distance moments (Chebyshev visibility), so light does not pass through closed
//! walls. This module sizes that field per quality tier: how many cascades and probes, how
//! often a settled probe re-traces, how many mesh bricks each cascade traces and how large the
//! brick pool is. A tier writes only those fields of [`DdgiSettings`]; biases, hysteresis,
//! emitters and the diagnostics stay what the host set.
//!
//! A renderer starts at [`DynamicGiTier::High`]. Since ADR-5001 High and Ultra space their
//! finest cascade 1 m apart (each coarser one × 3.8, so the reach stays about 550 m) and turn on
//! ADR-2605's seeding, visibility blend and running-average weighting: 2 m probes could not hold
//! a 3–6 m room. Since ADR-7994 every tier stands on that grid: [`DynamicGiTier::Low`] (the Deck
//! and Desktop Low budget) re-traces a settled probe every 64 frames and [`DynamicGiTier::Medium`]
//! every 16, where High does every 8, and both cap the young probes a frame traces
//! ([`LOW_YOUNG_BUDGET`], ADR-7870). [`DdgiSettings::default`] keeps the layout High had before
//! ADR-5001 (2 m, × 3, no options) for hosts that build their own settings on it.
//! [`DynamicGiTier::Ultra`] keeps High's probe grid with twice High's mesh bricks (128) and twice
//! its brick pool (64 MB). That is four times Low's 32-brick cascade.
//!
//! Whether the probes run at all is the lighting option (`crate::GiLook`, the runtime switch);
//! the tier only decides what they cost when they run.

use crate::ddgi::{DdgiState, RAYS_PER_PROBE, finest_window_m};
use crate::{DdgiSettings, RenderProfilePreset};

/// How large and how fast the GPU irradiance probe field is (`specs/79` § 2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DynamicGiTier {
    /// Steam Deck and Desktop Low: High's probe grid (four cascades of 20 × 12 × 20, the finest 1 m
    /// apart; ADR-7994), a settled probe re-traced every 64 frames (9 000 rays a frame, Low's 2 m
    /// grid's 8 640 before), at most [`LOW_YOUNG_BUDGET`] young probes a frame, 32 bricks per
    /// cascade, a 16 MB brick pool.
    Low,
    /// High's probe grid re-traced every 32 frames, at most [`LOW_YOUNG_BUDGET`] young probes a
    /// frame, 48 bricks per cascade, 24 MB (ADR-7994).
    Medium,
    /// Desktop High: four cascades of 20 × 12 × 20 probes, the finest 1 m apart (ADR-5001) and
    /// holding 3.5 m over the eye (ADR-5290), every 8 frames, 64 bricks per cascade, 32 MB.
    #[default]
    High,
    /// Desktop Ultra: High's probe grid, 128 bricks per cascade and a 64 MB pool, so a dense
    /// scene keeps more of its meshes in the probes' rays.
    Ultra,
}

/// The seed weight, in updates, of the Low and Medium tiers ([`DdgiSettings::seed_updates`]).
pub const LOW_SEED_UPDATES: u32 = 4;
/// The running-average weighting of the Low and Medium tiers ([`DdgiSettings::recent_weight`]):
/// 60 frames after a camera stopped from 0.5 m a frame, Low read 1.985 luma levels from the held view
/// with 1 and 1.732 with 3 (ADR-2605).
pub const LOW_RECENT_WEIGHT: u32 = 3;

/// The finest probe spacing of the High and Ultra tiers, metres (ADR-5001). With 2 m probes a 3 m
/// tunnel read 0.75 and a 6 × 3 × 6 m room 1.5 times the path tracer's indirect light once the
/// probes' sun shadow ray stopped shadowing its own floor; 1 m read 0.83 and 1.28.
pub const HIGH_SPACING_M: f32 = 1.0;
/// How much wider each coarser High and Ultra cascade is than the last (ADR-5001): 3.8 keeps the
/// coarsest at 54.9 m, the reach the 2 m × 3 layout had.
pub const HIGH_SPACING_RATIO: f32 = 3.8;
/// Probe layers of the High and Ultra cascades (ADR-5290). Ten 1 m layers held 2 m over the eye and
/// 2.5 m under it, so a 6 m room's ceiling (4.4 m over a standing eye) lay past the finest cascade's
/// blend window and the 3.8 m cascade lit it alone: 2.16 % of the sunlit ground. Twelve hold
/// [`HIGH_FINEST_HEADROOM_M`] over the eye and 3 m under it: the ceiling reads 0.0002 %.
pub const HIGH_LAYERS: u32 = 12;
/// How far over the eye the finest cascade is placed to hold at full weight, metres, on every tier
/// since ADR-7994 ([`DdgiSettings::finest_headroom_m`], ADR-5290; the lookup holds half a cell more,
/// ADR-5909: [`DynamicGiBudget::finest_above_m`]). The 2 m layout Low and Medium had before was placed
/// for 3 m.
pub const HIGH_FINEST_HEADROOM_M: f32 = 3.5;

/// Update divisor of the Low tier (ADR-7994): a settled probe of the finest cascade re-traces every 64
/// frames, an eighth of High's rate, so High's 19 200 probes trace 9 000 rays a settled frame (ADR-5938:
/// the 2 m grid traced 8 640 at 16).
pub const LOW_UPDATE_DIVISOR: u32 = 64;
/// Update divisor of the Medium tier (ADR-7994): a quarter of High's rate, 18 000 rays a settled frame. At 16 the
/// frozen color room read 0.0802 mean FLIP on the Steam Deck (bar 0.08), at 32 0.0786.
pub const MEDIUM_UPDATE_DIVISOR: u32 = 32;
/// Young probes the Low and Medium tiers trace at most in one frame ([`DdgiSettings::young_budget`],
/// ADR-7870, ADR-7994). A start-up or a light cut re-traces every probe for sixteen updates; on the Steam
/// Deck 3 072 a frame keeps every such frame of High's grid under the 2 m grid's own worst frame (22.5 ms
/// worst for 23.3 ms; 85 ms without the budget), and the field settles in at most 116 frames.
pub const LOW_YOUNG_BUDGET: u32 = 3072;

/// Bytes of the probe field's buffers that scale with the tier (`specs/79` § 7).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynamicGiBudget {
    /// Probe slots in all cascades.
    pub probes: u64,
    /// Rays a settled field traces per frame on average when every probe is active: a probe
    /// of cascade `c` casts `RAYS_PER_PROBE` rays every `update_divisor << min(c, 3)` frames
    /// (coarser cascades re-trace half as often per level); a new probe traces every frame.
    pub rays_per_frame: u64,
    /// Probe records, irradiance and distance tiles, ray results and the update queue, bytes. The ray results
    /// are a row per probe, or with a young-probe budget a row per probe a frame can trace
    /// ([`DdgiSettings::ray_rows`], ADR-10133).
    /// The half-resolution screen lookup region is not counted. Its size is per tier; see
    /// [`Self::screen_bytes`].
    pub probe_bytes: u64,
    /// Signed-distance brick pool, bytes.
    pub sdf_pool_bytes: u64,
    /// Horizontal half extent of the coarsest cascade, metres: no probe light beyond it.
    pub reach_m: f32,
    /// How far above the eye the finest cascade holds at full weight, metres. A surface higher
    /// than this reads a coarser cascade, whose spacing may not resolve a thin roof.
    pub finest_above_m: f32,
    /// The same below the eye, metres.
    pub finest_below_m: f32,
    /// Whether this layout runs the room rule (`specs/79` § 9.1): a cascade is too coarse to
    /// resolve a room, so the finest one holds the room around the eye and a ray hit keeps to its
    /// own cascade. True on every tier; a host layout of fine cascades does not need it.
    pub room_rule: bool,
    /// Bytes of the screen lookup region ([`DdgiSettings::screen_max`]), which `probe_bytes` does
    /// not count: 66.4 MB on High and Ultra, 16.6 MB on Low, 29.5 MB on Medium.
    pub screen_bytes: u64,
    /// Most young probes traced in one frame ([`DdgiSettings::young_budget`], ADR-7870); 0 = every young
    /// probe every frame (every tier).
    pub young_budget: u32,
    /// Frames after which a field that restarted (a start-up, a light cut) has taken every probe's sixteen
    /// young updates, at most ([`DdgiSettings::young_settle_frames`]): 16 without a budget.
    pub young_settle_frames: u32,
}

impl DynamicGiTier {
    /// Every tier, cheapest first.
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Ultra];

    /// The protocol and settings name: `low`, `medium`, `high` or `ultra`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Ultra => "ultra",
        }
    }

    /// The tier named `name` (see [`Self::name`]), ASCII case-insensitive.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.name().eq_ignore_ascii_case(name))
    }

    /// The tier a preset ships with. Mobile presets get [`Self::Low`]: Android never runs the
    /// probes (`crate::GiLook::depth_available`), so the value only matters if that changes.
    #[must_use]
    pub const fn of_preset(preset: RenderProfilePreset) -> Self {
        match preset {
            RenderProfilePreset::MobileLow
            | RenderProfilePreset::MobileHigh
            | RenderProfilePreset::DesktopLow
            | RenderProfilePreset::Deck => Self::Low,
            RenderProfilePreset::DesktopHigh => Self::High,
            RenderProfilePreset::DesktopUltra | RenderProfilePreset::Cinematic => Self::Ultra,
        }
    }

    /// Writes this tier's fields into `settings` (cascades, probes per axis, spacing and its
    /// growth, update divisor, bricks per cascade, brick pool, the probe seeding, the visibility
    /// blend, the screen lookup region, the running-average weighting, the finest cascade's
    /// headroom, the front weights, which every tier turns on, the edge visibility, which no tier
    /// turns on since ADR-7994, the young-probe budget, [`LOW_YOUNG_BUDGET`] on Low and Medium
    /// and off on High and Ultra, and the crease gradients, which every tier turns on at strength
    /// [`TIER_CREASE_GRADIENTS`] since ADR-10722) and leaves every other field.
    ///
    /// Every tier seeds probes that start over and keeps a point on the finest cascade where a
    /// coarser one cannot see it (ADR-2605). Every tier spaces its finest cascade 1 m apart (× 3.8),
    /// so a small room holds finest probes (ADR-5001,
    /// `specs/79` § 9.2); Low and Medium re-trace a settled probe less often (ADR-7994; their 2 m
    /// layout missed the 0.08 mean-FLIP bar in three acceptance scenes, ADR-5938).
    pub fn apply(self, settings: &mut DdgiSettings) {
        let (update_divisor, bricks, pool_mb, young_budget) = match self {
            Self::Low => (LOW_UPDATE_DIVISOR, 32, 16, LOW_YOUNG_BUDGET),
            Self::Medium => (MEDIUM_UPDATE_DIVISOR, 48, 24, LOW_YOUNG_BUDGET),
            Self::High => (8, 64, 32, 0),
            Self::Ultra => (8, 128, 64, 0),
        };
        let screen_max = match self {
            // A 1920 × 1080 frame at half resolution (the Deck's 1280 × 800 needs 640 × 400).
            Self::Low => [960, 540],
            // 2560 × 1440 at half resolution.
            Self::Medium => [1280, 720],
            Self::High | Self::Ultra => crate::ddgi::SCREEN_LOOKUP_MAX,
        };
        let (seed_updates, visibility_blend, recent_weight) = (LOW_SEED_UPDATES, true, LOW_RECENT_WEIGHT);
        settings.cascades = 4;
        settings.dims = [20, HIGH_LAYERS, 20];
        // 1, 3.8, 14.4 and 54.9 m: the reach of 2, 6, 18 and 54 m, with finest probes that fit
        // a 3 m room (ADR-5001) and reach a 6 m room's ceiling (ADR-5290).
        settings.spacing = HIGH_SPACING_M;
        settings.spacing_ratio = HIGH_SPACING_RATIO;
        settings.update_divisor = update_divisor;
        settings.max_instances_per_cascade = bricks;
        settings.sdf_pool_bytes = pool_mb << 20;
        settings.seed_updates = seed_updates;
        settings.visibility_blend = visibility_blend;
        settings.screen_max = screen_max;
        settings.recent_weight = recent_weight;
        settings.finest_headroom_m = HIGH_FINEST_HEADROOM_M;
        settings.front_weights = true;
        settings.edge_visibility = false;
        settings.young_budget = young_budget;
        settings.irradiance_gradients = TIER_CREASE_GRADIENTS;
    }

    /// [`DdgiSettings::default`] with this tier applied.
    #[must_use]
    pub fn settings(self) -> DdgiSettings {
        let mut s = DdgiSettings::default();
        self.apply(&mut s);
        s
    }

    /// Whether `settings` holds exactly this tier's fields (a host that called
    /// `FrameRenderer::set_ddgi_settings` with its own sizes no longer does). The young-probe budget
    /// is not compared: a tier writes its own, and a host may tune it without leaving the tier
    /// (ADR-7870, ADR-7994).
    #[must_use]
    pub fn matches(self, settings: &DdgiSettings) -> bool {
        let mut tiered = settings.clone();
        self.apply(&mut tiered);
        tiered.young_budget = settings.young_budget;
        tiered == *settings
    }

    /// What this tier's probe field holds and traces.
    #[must_use]
    pub fn budget(self) -> DynamicGiBudget {
        budget_of(&self.settings())
    }
}

/// [`DdgiSettings::irradiance_gradients`] on every tier (ADR-10722): the crease gradients at the strength of the
/// estimate as measured.
pub const TIER_CREASE_GRADIENTS: f32 = 1.0;

/// The budget of any probe settings (a tier's, or a host's own).
#[must_use]
pub fn budget_of(settings: &DdgiSettings) -> DynamicGiBudget {
    let s = settings.clone().clamped();
    let probes = s.probe_count();
    // Words before the screen lookup region: the probe records and their packed copy.
    let (_, _, _, _, words_before_screen, _) = DdgiState::data_words(&s);
    let rays = u64::from(RAYS_PER_PROBE);
    let coarsest = s.spacing_of(s.cascades.saturating_sub(1));
    let (finest_above_m, finest_below_m) = finest_window_m(&s);
    DynamicGiBudget {
        probes,
        rays_per_frame: settled_rays_per_frame(&s),
        // The moving-caster stamps (ADR-16364) sit after the screen lookup; none while off.
        probe_bytes: (words_before_screen + s.moving_caster_words()) * 4
            + s.ray_rows() * rays * 16
            + s.queue_words() * 4,
        sdf_pool_bytes: s.sdf_pool_values() * 4,
        reach_m: 0.5 * coarsest * s.dims[0].max(s.dims[2]) as f32,
        finest_above_m,
        finest_below_m,
        room_rule: s.needs_room_rule(),
        screen_bytes: s.screen_bytes(),
        young_budget: s.young_budget,
        young_settle_frames: s.young_settle_frames(),
    }
}

/// Apple's PCI vendor. A Metal backend or this vendor selects the low-bandwidth probe hint
/// (ADR-16455). An integrated-class adapter does not.
pub const APPLE_PCI_VENDOR: u32 = 0x106b;

/// Settled probes per frame the Apple hint asks for on a grid whose authored cadence is faster.
pub const APPLE_PROBE_UPDATES_PER_FRAME: u32 = 192;

/// Young probes per frame the Apple hint traces when the authored young budget is off.
pub const APPLE_YOUNG_PROBES_PER_FRAME: u32 = 256;

/// True for a Metal backend or Apple's PCI vendor.
#[must_use]
pub fn apple_low_bandwidth_gpu(metal_backend: bool, vendor: u32) -> bool {
    metal_backend || vendor == APPLE_PCI_VENDOR
}

/// Update divisor that keeps a settled field at or under `budget` probes per frame.
///
/// `budget == 0` returns the authored divisor. The result is never below the authored divisor,
/// so a tier that already updates more slowly stays there.
#[must_use]
pub fn settled_divisor_for_budget(settings: &DdgiSettings, budget: u32) -> u32 {
    let authored = settings
        .update_divisor
        .clamp(1, crate::ddgi::DDGI_MAX_UPDATE_DIVISOR);
    if budget == 0 {
        return authored;
    }
    let s = settings.clone().clamped();
    let cascades = s.cascades.max(1);
    let per = s.probe_count() / u64::from(cascades);
    let slow_shift = (cascades - 1).min(3);
    let period_at_1 = 1u64 << slow_shift;
    let weighted: u64 = (0..cascades).map(|c| period_at_1 / (1u64 << c.min(3))).sum();
    let denom = period_at_1.saturating_mul(u64::from(budget));
    let need = per.saturating_mul(weighted).div_ceil(denom.max(1));
    let need = u32::try_from(need).unwrap_or(crate::ddgi::DDGI_MAX_UPDATE_DIVISOR);
    authored.max(need).clamp(1, crate::ddgi::DDGI_MAX_UPDATE_DIVISOR)
}

/// `(settled probes per frame, young-probe cap)`.
///
/// `Some(0)` is the authored cadence on every adapter. `Some(n)` caps settled probes at `n`
/// and leaves the young path as authored. `None` on an Apple adapter uses
/// [`APPLE_PROBE_UPDATES_PER_FRAME`], and also [`APPLE_YOUNG_PROBES_PER_FRAME`] when the
/// authored young budget is off. `None` elsewhere is the authored cadence.
#[must_use]
pub fn effective_probe_budgets(set: Option<u32>, apple: bool, authored_young: u32) -> (Option<u32>, u32) {
    match set {
        Some(0) => (None, 0),
        Some(n) => (Some(n), 0),
        None if apple && authored_young == 0 => {
            (Some(APPLE_PROBE_UPDATES_PER_FRAME), APPLE_YOUNG_PROBES_PER_FRAME)
        }
        None if apple => (Some(APPLE_PROBE_UPDATES_PER_FRAME), 0),
        None => (None, 0),
    }
}

/// Rays a settled, active field of `s` (already clamped) traces per frame on average, as
/// `ddgi_trace.wgsl` `classify` queues them: cascade `c` re-traces every
/// `update_divisor << min(c, 3)` frames (the divisor clamped like `ctrl.z`). Counted over one
/// period of the slowest cascade, so the per-cascade shares add without rounding each.
fn settled_rays_per_frame(s: &DdgiSettings) -> u64 {
    let cascades = s.cascades.max(1);
    let per_cascade = s.probe_count() / u64::from(cascades);
    let divisor = u64::from(s.update_divisor.clamp(1, crate::ddgi::DDGI_MAX_UPDATE_DIVISOR));
    let period = divisor << (cascades - 1).min(3);
    let traces: u64 = (0..cascades)
        .map(|c| per_cascade * (period / (divisor << c.min(3))))
        .sum();
    traces * u64::from(RAYS_PER_PROBE) / period
}

/// What `FrameRenderer::dynamic_gi_status` reports (agent `render.get_dynamic_gi`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynamicGiStatus {
    /// The tier last applied ([`DynamicGiTier::High`] until one is set).
    pub tier: DynamicGiTier,
    /// The probe settings no longer match the tier: the host set its own sizes since.
    pub custom: bool,
    /// The probes ran on the last frame.
    pub active: bool,
    /// The host's on/off override (`FrameRenderer::set_ddgi_enabled`); `None` follows the
    /// lighting option.
    pub enabled_override: Option<bool>,
    /// The budget of the settings in use.
    pub budget: DynamicGiBudget,
    /// Frames the traced scene has been unchanged; `u32::MAX` when the probes are off.
    pub settled_frames: u32,
    /// Mesh bricks still baking (those meshes do not occlude probe rays yet).
    pub pending_bakes: usize,
    /// Emitters in the probes' emitter list on the last frame.
    pub emitters: usize,
    /// GPU time of the probe update plus the screen lookup on the last timed frame, ms (0
    /// without GPU timing, `FrameRenderer::set_gpu_timing`).
    pub gpu_ms: f32,
    /// Its stages: trace, relocate, irradiance blend, distance blend, screen lookup (ms).
    pub gpu_stages_ms: [f32; 5],
    /// The heightfield max pyramid's rebuilds (ADR-7659).
    pub pyramid: DdgiPyramidStats,
}

/// Counters of the probes' heightfield max pyramid (ADR-7659): a new heights generation
/// re-reduces only the texels its changed samples reach, or the whole pyramid on a whole-map
/// change. Counted when the probe update records the reduction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DdgiPyramidStats {
    /// Texels of the whole pyramid (every level) for the current map; 0 without a heightfield.
    pub full_texels: u64,
    /// Whole-pyramid rebuilds so far (first build, a new map or epoch, a whole-map change, a
    /// missed generation step).
    pub full_rebuilds: u64,
    /// Regional rebuilds so far (only the edited rectangles' texels at every level).
    pub regional_rebuilds: u64,
    /// Texels re-reduced so far, every level, both kinds.
    pub texels_reduced: u64,
    /// Texels the last rebuild re-reduced.
    pub last_texels: u64,
}

/// Resident memory and reuse counters for DDGI's bounded ray scratch (ADR-7870, ADR-10133, ADR-10745).
///
/// Tracks the live GPU ray and update-queue buffers allocated by the probe runtime: resident
/// bytes, high-watermark bytes, total resident probe-buffer bytes (matching
/// [`DynamicGiBudget::probe_bytes`]), allocations, repeated-update reuses and drops.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DdgiRayScratchStats {
    /// Live GPU bytes of the ray and update-queue buffers (`0` before first use or after release).
    pub resident_bytes: u64,
    /// Live GPU bytes of all probe buffers (records, tiles, crease gradients, rays and queue,
    /// excluding the screen lookup region); agrees with [`DynamicGiBudget::probe_bytes`] while resident.
    pub resident_probe_bytes: u64,
    /// Peak live GPU bytes of the ray and update-queue buffers observed across the runtime's lifetime.
    pub high_watermark_bytes: u64,
    /// Ray-row capacity of the live ray buffer (`0` when not resident).
    pub ray_rows: u64,
    /// Ray-scratch buffer pairs (`rays` and `queue`) allocated so far.
    pub allocations: u64,
    /// Probe updates that reused the resident ray scratch without reallocating.
    pub reuses: u64,
    /// Previously allocated ray-scratch buffer pairs dropped on resize, layout rebuild or release.
    pub drops: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-5001: High is the probes' defaults with the finer layout, ADR-2605's options, the
    /// front weights every tier takes (ADR-5716) and the crease gradients every tier takes
    /// (ADR-10722); the defaults themselves keep the layout High had before.
    #[test]
    fn high_is_the_probes_defaults_with_a_finer_finest_cascade() {
        let high = DynamicGiTier::High.settings();
        let expect = DdgiSettings {
            dims: [20, HIGH_LAYERS, 20],
            spacing: HIGH_SPACING_M,
            spacing_ratio: HIGH_SPACING_RATIO,
            finest_headroom_m: HIGH_FINEST_HEADROOM_M,
            seed_updates: LOW_SEED_UPDATES,
            visibility_blend: true,
            recent_weight: LOW_RECENT_WEIGHT,
            front_weights: true,
            irradiance_gradients: TIER_CREASE_GRADIENTS,
            ..DdgiSettings::default()
        };
        assert_eq!(high, expect);
        assert!(!DynamicGiTier::High.matches(&DdgiSettings::default()));
        assert_eq!(DynamicGiTier::default(), DynamicGiTier::High);
        let legacy = DdgiSettings::default();
        assert!(
            (legacy.spacing - 2.0).abs() < f32::EPSILON && (legacy.spacing_ratio - 3.0).abs() < f32::EPSILON
        );
    }

    #[test]
    fn a_tier_writes_only_its_own_fields() {
        let mut host = DdgiSettings {
            hysteresis: 0.9,
            normal_bias: 0.25,
            emitters: false,
            bake_on_caller: true,
            ..DdgiSettings::default()
        };
        DynamicGiTier::Low.apply(&mut host);
        // ADR-7994: High's grid at an eighth of its update rate.
        assert_eq!(host.dims, [20, HIGH_LAYERS, 20]);
        assert_eq!(host.update_divisor, LOW_UPDATE_DIVISOR);
        assert_eq!(host.update_divisor, 64);
        assert!((host.hysteresis - 0.9).abs() < f32::EPSILON);
        assert!((host.normal_bias - 0.25).abs() < f32::EPSILON);
        assert!(!host.emitters);
        assert!(host.bake_on_caller);
        assert!(DynamicGiTier::Low.matches(&host));
        assert!(!DynamicGiTier::High.matches(&host));
    }

    #[test]
    fn tiers_cost_less_going_down_and_reach_far_enough() {
        let b = DynamicGiTier::ALL.map(DynamicGiTier::budget);
        for pair in b.windows(2) {
            assert!(pair[0].rays_per_frame <= pair[1].rays_per_frame, "{pair:?}");
            assert!(pair[0].probe_bytes <= pair[1].probe_bytes, "{pair:?}");
            assert!(pair[0].sdf_pool_bytes <= pair[1].sdf_pool_bytes, "{pair:?}");
        }
        // The Deck traces at most a quarter of High's rays: rays are what a tier's GPU time pays for.
        assert!(
            b[0].rays_per_frame * 4 <= b[2].rays_per_frame,
            "{:?} vs {:?}",
            b[0],
            b[2]
        );
        // Low's probe memory is bounded by High's, in the exact counts of the layout test
        // `every_tier_holds_one_lattice_and_low_pays_for_it_in_memory_not_in_rays` (the ray scratch; with the crease
        // gradients of ADR-10722 since, 43 841 540 for 60 134 400 before; a queue sized by the rows since ADR-10745,
        // 43 700 800 before the gradients).
        // ADR-10133 decision 1, ADR-10706: decision 6 follows ADR-7994 (the denser Low probes and
        // their Deck cost). This line used to hold Low's probe
        // buffers to half of High's (`b[0].probe_bytes * 2 <= b[2].probe_bytes`, ADR-1679), a rule of the
        // older layout in which Low had its own 2 m grid; on the one lattice every tier now shares it
        // cannot hold (the non-ray state alone is 67.2 % of High's probe buffers). The rays bar above
        // and the reach bar below are unchanged.
        assert!(b[0].probe_bytes < b[2].probe_bytes, "{:?} vs {:?}", b[0], b[2]);
        assert_eq!(
            (b[0].probe_bytes, b[2].probe_bytes),
            (49_230_400, 65_664_000),
            "{:?} vs {:?}",
            b[0],
            b[2]
        );
        // Every tier lights at least a 250 m radius around the eye.
        assert!(b.iter().all(|x| x.reach_m >= 250.0), "{b:?}");
        // Every tier fits the per-frame brick instance list (MAX_INSTANCES over all cascades).
        for t in DynamicGiTier::ALL {
            let s = t.settings();
            assert!(
                u64::from(s.max_instances_per_cascade) * u64::from(s.cascades)
                    <= crate::ddgi::MAX_INSTANCES as u64,
                "{t:?}"
            );
            assert_eq!(s.clone().clamped(), s, "{t:?} is inside the clamp");
        }
    }

    #[test]
    fn ultra_bricks_and_pool_are_twice_high() {
        let high = DynamicGiTier::High.settings();
        let ultra = DynamicGiTier::Ultra.settings();
        assert_eq!(high.max_instances_per_cascade, 64);
        assert_eq!(ultra.max_instances_per_cascade, 128);
        assert_eq!(
            ultra.max_instances_per_cascade,
            high.max_instances_per_cascade * 2
        );
        assert_eq!(high.sdf_pool_bytes, 32 << 20);
        assert_eq!(ultra.sdf_pool_bytes, 64 << 20);
        assert_eq!(ultra.sdf_pool_bytes, high.sdf_pool_bytes * 2);
        let low = DynamicGiTier::Low.budget().screen_bytes;
        let medium = DynamicGiTier::Medium.budget().screen_bytes;
        let high_screen = DynamicGiTier::High.budget().screen_bytes;
        let ultra_screen = DynamicGiTier::Ultra.budget().screen_bytes;
        assert!(low < medium && medium < high_screen);
        assert_eq!(high_screen, ultra_screen);
    }

    #[test]
    fn the_budget_numbers_are_the_ones_the_spec_quotes() {
        // specs/79 § 7 quotes these; a change here is a spec change.
        let low = DynamicGiTier::Low.budget();
        let high = DynamicGiTier::High.budget();
        // ADR-7994: every tier stands on High's grid (Low had 4 608 probes on its 2 m grid).
        assert_eq!(low.probes, 19_200);
        assert_eq!(DynamicGiTier::Medium.budget().probes, 19_200);
        assert_eq!(high.probes, 19_200);
        // Settled and active: cascade c re-traces every `update_divisor << min(c, 3)` frames
        // (`ddgi_trace.wgsl` `classify`). 4 800 probes per cascade, at divisors
        // 64, 128, 256, 512 on Low (8 640 rays on the 2 m grid before ADR-7994), 32 to 256 on Medium
        // (30 720 before) and 8 to 64 on High and Ultra.
        assert_eq!(low.rays_per_frame, 9_000);
        assert_eq!(DynamicGiTier::Medium.budget().rays_per_frame, 18_000);
        assert_eq!(high.rays_per_frame, 72_000);
        assert_eq!(DynamicGiTier::Ultra.budget().rays_per_frame, 72_000);
        // 526 words of probe record and tiles, 64 rays × 16 bytes, one queue word: 60.1 MB on High and Ultra,
        // and on Low and Medium until ADR-10133 (Low's 2 m grid held 4 608 × 3 132 B, 14.4 MB; ADR-7994
        // accepts the 45.7 MB more). ADR-10133 moved Low's and Medium's numbers on purpose: their
        // young-probe budget bounds the probes a frame traces, so their rays are a scratch of 3 214 and 3 354
        // rows instead of 19 200 (with two queue words a probe and one more), 43.8 and 44.0 MB.
        // ADR-10722 adds the crease gradients: 288 words for each of the finest cascade's 4 800 probes, 5 529 600 bytes
        // on every tier (43 841 540, 43 984 900 and 60 134 400 before).
        // ADR-10745 sizes the scratch's queue by its rows: a queue slot a row and two words (the count `relocate`
        // visits and the young count), for two words a probe and one: 140 740 bytes less on Low and 140 180 on Medium.
        assert_eq!(
            low.probe_bytes,
            19_200 * 526 * 4 + 3_214 * 64 * 16 + (3_214 + 2) * 4 + 4_800 * 288 * 4
        );
        assert_eq!(low.probe_bytes, 49_230_400);
        assert_eq!(DynamicGiTier::Medium.budget().probe_bytes, 49_374_320);
        assert_eq!(high.probe_bytes, 19_200 * 3_132 + 4_800 * 1_152);
        assert!((low.reach_m - 548.72).abs() < 1e-2, "{low:?}");
        assert!((high.reach_m - 548.72).abs() < 1e-2, "{high:?}");
        // The young-probe budget (ADR-7870): Low and Medium settle a restart in 16 · 19 200 / 3 072 + 16 frames.
        assert_eq!((low.young_budget, low.young_settle_frames), (3_072, 116));
        assert_eq!((high.young_budget, high.young_settle_frames), (0, 16));
        // The finest cascade's full weight around the eye, `specs/79` § 7.
        // The window the volumes are placed for (3.5 m over and 3 m under the eye on every tier since
        // ADR-7994) plus the half cell the lookup holds past it at each end since ADR-5909.
        assert!((low.finest_above_m - 4.0).abs() < 1e-3, "{low:?}");
        assert!((low.finest_below_m - 3.5).abs() < 1e-3, "{low:?}");
        assert!((high.finest_above_m - 4.0).abs() < 1e-3, "{high:?}");
        assert!((high.finest_below_m - 3.5).abs() < 1e-3, "{high:?}");
        assert!(low.room_rule && high.room_rule);
        let fine = DdgiSettings {
            cascades: 2,
            spacing: 1.0,
            spacing_ratio: 3.0,
            ..DdgiSettings::default()
        };
        assert!(!budget_of(&fine).room_rule, "1 and 3 m cascades resolve a room");
    }

    /// `rays_per_frame` is what `ddgi_trace.wgsl` `classify` queues for a settled, active field:
    /// probe `p` of cascade `c` traces on frames where `(p + frame) % (divisor << min(c, 3)) == 0`.
    /// Counted over one full period of the slowest cascade, for every tier and a host's own
    /// settings (more than four cascades, a divisor of 1, one past the shader's clamp).
    #[test]
    fn rays_per_frame_matches_the_classify_cadence() {
        let mut settings: Vec<DdgiSettings> = DynamicGiTier::ALL.iter().map(|t| t.settings()).collect();
        settings.push(DdgiSettings {
            cascades: 6,
            update_divisor: 1,
            ..DdgiSettings::default()
        });
        settings.push(DdgiSettings {
            cascades: 1,
            update_divisor: crate::ddgi::DDGI_MAX_UPDATE_DIVISOR + 5,
            ..DdgiSettings::default()
        });
        for s in settings {
            let c = s.clone().clamped();
            let per_cascade = c.probe_count() / u64::from(c.cascades.max(1));
            let divisor = c.update_divisor.clamp(1, crate::ddgi::DDGI_MAX_UPDATE_DIVISOR);
            let period = u64::from(divisor) << c.cascades.saturating_sub(1).min(3);
            let mut traced = 0u64;
            for frame in 0..period {
                for probe in 0..c.probe_count() {
                    let cascade = (probe / per_cascade) as u32;
                    let d = u64::from(divisor << cascade.min(3));
                    if (probe + frame).is_multiple_of(d) {
                        traced += 1;
                    }
                }
            }
            let average = traced * u64::from(RAYS_PER_PROBE) / period;
            assert_eq!(budget_of(&s).rays_per_frame, average, "{s:?}");
        }
    }

    /// ADR-2605: Low and Medium seed probes, blend by visibility and reserve a smaller lookup
    /// region; since ADR-5001 High and Ultra seed and blend too, on the default lookup region.
    #[test]
    fn low_and_medium_seed_and_blend_by_visibility_on_their_own_lookup_region() {
        for (tier, region) in [
            (DynamicGiTier::Low, [960, 540]),
            (DynamicGiTier::Medium, [1280, 720]),
        ] {
            let s = tier.settings();
            assert_eq!(s.seed_updates, LOW_SEED_UPDATES, "{tier:?}");
            assert_eq!(s.recent_weight, LOW_RECENT_WEIGHT, "{tier:?}");
            assert!(s.visibility_blend, "{tier:?}");
            assert_eq!(s.screen_max, region, "{tier:?}");
            assert_eq!(
                tier.budget().screen_bytes,
                u64::from(region[0]) * u64::from(region[1]) * 32
            );
        }
        for tier in [DynamicGiTier::High, DynamicGiTier::Ultra] {
            let s = tier.settings();
            assert_eq!(s.seed_updates, LOW_SEED_UPDATES);
            assert_eq!(s.recent_weight, LOW_RECENT_WEIGHT);
            assert!(s.visibility_blend);
            assert_eq!(s.screen_max, crate::ddgi::SCREEN_LOOKUP_MAX);
        }
        // The Deck's region is a quarter of the default's.
        assert_eq!(
            DynamicGiTier::Low.budget().screen_bytes * 4,
            DynamicGiTier::High.budget().screen_bytes
        );
        // A host's own seed weight is replaced by the tier's, like its sizes.
        let mut host = DdgiSettings {
            seed_updates: 9,
            ..DdgiSettings::default()
        };
        DynamicGiTier::High.apply(&mut host);
        assert_eq!(host, DynamicGiTier::High.settings());
    }

    /// ADR-5566, ADR-5716: every tier weighs its probes by which side of the point's surface they stand
    /// on. The edge visibility was the 2 m layout's (a 2 m probe straddles a house wall); since ADR-7994 no
    /// tier has that layout and none takes it. A switch to another tier writes both fields, like every tier
    /// field, so a host's edge visibility does not survive a tier.
    #[test]
    fn every_tier_takes_the_front_weights_and_none_the_edge_visibility() {
        for tier in DynamicGiTier::ALL {
            assert!(tier.settings().front_weights, "{tier:?}");
            assert!(!tier.settings().edge_visibility, "{tier:?}");
            assert!(
                (tier.settings().spacing - HIGH_SPACING_M).abs() < f32::EPSILON,
                "{tier:?}: the edge visibility is for 2 m probes"
            );
        }
        assert!(!DdgiSettings::default().front_weights);
        assert!(!DdgiSettings::default().edge_visibility);
        let mut host = DynamicGiTier::Low.settings();
        assert!(host.front_weights && !host.edge_visibility);
        DynamicGiTier::High.apply(&mut host);
        assert_eq!(host, DynamicGiTier::High.settings());
        assert!(host.front_weights && !host.edge_visibility);
        for tier in [DynamicGiTier::Low, DynamicGiTier::Medium, DynamicGiTier::High] {
            let mut host = DdgiSettings {
                edge_visibility: true,
                ..tier.settings()
            };
            assert!(!tier.matches(&host), "{tier:?}");
            tier.apply(&mut host);
            assert!(!host.edge_visibility, "{tier:?}");
        }
        let mut host = DdgiSettings::default();
        assert!(!DynamicGiTier::Medium.matches(&host));
        DynamicGiTier::Medium.apply(&mut host);
        assert!(host.front_weights && !host.edge_visibility);
        // The option costs no rays, probes or bytes: the tier's budget is what the spec quotes.
        assert_eq!(DynamicGiTier::Low.budget().rays_per_frame, 9_000);
        assert_eq!(DynamicGiTier::Low.budget().probes, 19_200);
    }

    #[test]
    fn names_round_trip_and_presets_map() {
        for t in DynamicGiTier::ALL {
            assert_eq!(DynamicGiTier::parse(t.name()), Some(t));
        }
        assert_eq!(DynamicGiTier::parse("ULTRA"), Some(DynamicGiTier::Ultra));
        assert_eq!(DynamicGiTier::parse("epic"), None);
        assert_eq!(
            DynamicGiTier::of_preset(RenderProfilePreset::Deck),
            DynamicGiTier::Low
        );
        assert_eq!(
            DynamicGiTier::of_preset(RenderProfilePreset::DesktopHigh),
            DynamicGiTier::High
        );
        assert_eq!(
            DynamicGiTier::of_preset(RenderProfilePreset::DesktopUltra),
            DynamicGiTier::Ultra
        );
    }

    /// ADR-7870, ADR-7994: Low and Medium trace at most [`LOW_YOUNG_BUDGET`] young probes a frame and High and
    /// Ultra every young probe (their start-up load is unchanged). A tier writes its budget like its sizes; a
    /// host may tune it without leaving the tier (`matches` does not compare it) until the next tier change, and
    /// the budget reports it with the frames a restart takes.
    #[test]
    fn low_and_medium_budget_their_young_probes_and_a_host_tunes_it_within_a_tier() {
        for t in DynamicGiTier::ALL {
            let want = match t {
                DynamicGiTier::Low | DynamicGiTier::Medium => (LOW_YOUNG_BUDGET, 16 * 19_200 / 3_072 + 16),
                DynamicGiTier::High | DynamicGiTier::Ultra => (0, 16),
            };
            assert_eq!(t.settings().young_budget, want.0, "{}", t.name());
            let b = t.budget();
            assert_eq!((b.young_budget, b.young_settle_frames), want, "{}", t.name());
        }
        let mut host = DdgiSettings {
            young_budget: 4096,
            ..DdgiSettings::default()
        };
        DynamicGiTier::High.apply(&mut host);
        assert_eq!(host.young_budget, 0, "the tier writes its own budget");
        host.young_budget = 4096;
        assert!(
            DynamicGiTier::High.matches(&host),
            "a host's budget does not leave the tier"
        );
        let b = budget_of(&host);
        assert_eq!(b.young_budget, 4096);
        // 19 200 probes: 16 · 19 200 / 4 096 = 75 frames at the budget, then at most 16 more.
        assert_eq!(b.young_settle_frames, 75 + 16);
        // What the budget meters is not what a settled frame costs.
        assert_eq!(b.rays_per_frame, DynamicGiTier::High.budget().rays_per_frame);
        // It does size the rays (ADR-10133): 4 096 rows and the 1 125 settled probes a frame of High's cadence
        // queues, for 19 200; with the scratch off the buffers are High's. Plus the crease gradients' 288 words for
        // each of the finest cascade's 4 800 probes (ADR-10722).
        assert_eq!(host.ray_rows(), 4_096 + 600 + 300 + 150 + 75);
        assert_eq!(
            b.probe_bytes,
            19_200 * 526 * 4 + 5_221 * 64 * 16 + (5_221 + 2) * 4 + 4_800 * 288 * 4
        );
        host.ray_scratch = false;
        assert!(DynamicGiTier::High.matches(&host), "nor does the scratch switch");
        assert_eq!(
            budget_of(&host).probe_bytes,
            DynamicGiTier::High.budget().probe_bytes
        );
        host.ray_scratch = true;
        DynamicGiTier::Low.apply(&mut host);
        assert_eq!(host.young_budget, LOW_YOUNG_BUDGET);
        host.young_budget = 0;
        assert!(DynamicGiTier::Low.matches(&host));
    }

    /// ADR-10133 (ADR-7994 decision 6): the layout in exact counts. Every tier holds one lattice, four
    /// cascades of 20 × 12 × 20 probes, so the tiers differ in rays and bricks, not in probes. The "at most
    /// half High's probe memory" line of `tiers_cost_less_going_down_and_reach_far_enough` was true of ADR-1679's
    /// tiers, which differed in probe counts (4 608 for 16 000); these are the numbers that line is checked
    /// against. A row of rays per probe made Low's buffers High's to the byte, 45 702 144 bytes over the 2 m grid's
    /// (the "about +45.7 MB" ADR-7994 accepts); with the ray scratch Low holds 29 409 284 over
    /// it, 72.9 % of High's probe buffers and 48.2 % of High's whole field. The crease gradients (ADR-10722) add
    /// 5 529 600 bytes to every tier: 34 938 884 over it, 75.2 % and 50.0 %. A queue sized by the scratch's rows
    /// (ADR-10745) takes 140 740 off: 34 798 144 over it, 75.0 % and 49.9 %.
    #[test]
    fn every_tier_holds_one_lattice_and_low_pays_for_it_in_memory_not_in_rays() {
        const RECORD_BYTES: u64 = 526 * 4;
        const ROW_BYTES: u64 = 64 * 16;
        // The finest cascade's crease gradients (ADR-10722): 288 words for each of its 4 800 probes.
        const GRADIENT_BYTES: u64 = 4_800 * 288 * 4;
        for t in DynamicGiTier::ALL {
            let s = t.settings();
            assert_eq!((s.cascades, s.dims), (4, [20, 12, 20]), "{}", t.name());
            assert_eq!(s.probe_count() / u64::from(s.cascades), 4_800, "{}", t.name());
            assert_eq!((s.spacing, s.spacing_ratio), (1.0, 3.8), "{}", t.name());
            assert_eq!(t.budget().probes, 19_200, "{}", t.name());
            // A row of rays for every probe, as ADR-7994 left every tier: 3 132 bytes a probe, 60.1 MB.
            let rows_per_probe = budget_of(&DdgiSettings {
                ray_scratch: false,
                ..s
            });
            assert_eq!(
                rows_per_probe.probe_bytes,
                19_200 * (RECORD_BYTES + ROW_BYTES + 4) + GRADIENT_BYTES,
                "{}",
                t.name()
            );
            assert_eq!(rows_per_probe.probe_bytes, 65_664_000, "{}", t.name());
        }
        // The layout Low shipped with until ADR-7994 (`gi_acceptance`'s `low_2m` control).
        let low_2m = budget_of(&DdgiSettings {
            dims: [12, 8, 12],
            spacing: 2.0,
            spacing_ratio: 3.0,
            update_divisor: 16,
            young_budget: 0,
            // It had no crease gradients (ADR-10722).
            irradiance_gradients: 0.0,
            ..DynamicGiTier::Low.settings()
        });
        assert_eq!(low_2m.probes, 4 * 12 * 8 * 12);
        assert_eq!(low_2m.probes, 4_608);
        assert_eq!(low_2m.probe_bytes, 14_432_256);
        assert_eq!(low_2m.rays_per_frame, 8_640);
        // High's buffers before ADR-10722 over the 2 m grid's: the cost ADR-7994 accepts.
        assert_eq!(60_134_400 - low_2m.probe_bytes, 45_702_144);
        let [low, medium, high, ultra] = DynamicGiTier::ALL.map(DynamicGiTier::budget);
        // The ray scratch (ADR-10133): the budgeted tiers keep a row for each probe a frame can trace.
        assert_eq!(
            (
                DynamicGiTier::Low.settings().ray_rows(),
                DynamicGiTier::Medium.settings().ray_rows(),
                DynamicGiTier::High.settings().ray_rows(),
                DynamicGiTier::Ultra.settings().ray_rows(),
            ),
            (3_214, 3_354, 19_200, 19_200)
        );
        assert_eq!(
            (
                low.probe_bytes,
                medium.probe_bytes,
                high.probe_bytes,
                ultra.probe_bytes
            ),
            (49_230_400, 49_374_320, 65_664_000, 65_664_000)
        );
        assert_eq!(low.probe_bytes - low_2m.probe_bytes, 34_798_144);
        assert_eq!(65_664_000 - low.probe_bytes, 16_433_600);
        // What Low saves is rays: an eighth of High's on a settled frame, Medium a quarter.
        assert_eq!(
            (
                low.rays_per_frame,
                medium.rays_per_frame,
                high.rays_per_frame,
                ultra.rays_per_frame
            ),
            (9_000, 18_000, 72_000, 72_000)
        );
        assert_eq!(low.rays_per_frame * 8, high.rays_per_frame);
        // The whole field (probe buffers, brick pool, screen lookup region), bytes: Low holds 49.9 % of High's
        // (50.0 % before the queue sized by the rows, ADR-10745; 48.2 % before the crease gradients, ADR-10722;
        // 58.4 % with a row per probe; the 2 m grid held 29.9 %),
        // 2.6 % of the Steam Deck's 3 GiB GPU budget.
        let whole = |b: &DynamicGiBudget| b.probe_bytes + b.sdf_pool_bytes + b.screen_bytes;
        assert_eq!(low.sdf_pool_bytes, 16 << 20);
        assert_eq!(low.screen_bytes, 960 * 540 * 32);
        assert_eq!(whole(&low), 82_596_416);
        assert_eq!(whole(&low_2m), 47_798_272);
        assert_eq!(whole(&high), 165_573_632);
        assert!(whole(&low) * 2 <= whole(&high));
        let deck = crate::memory_budget::MemoryBudget::for_tier(crate::memory_budget::BudgetTier::Deck);
        assert_eq!(deck.vram, 3 << 30);
    }

    /// ADR-10722: every tier turns the crease gradients on at strength 1; they hold 288 words for each of the finest
    /// cascade's 4 800 probes, 5 529 600 bytes, counted in `probe_bytes`, and no ray. Off (a host's 0), the layout
    /// holds what it held before.
    #[test]
    fn every_tier_takes_the_crease_gradients_and_their_memory_is_counted() {
        for t in DynamicGiTier::ALL {
            let s = t.settings();
            assert_eq!(s.irradiance_gradients, TIER_CREASE_GRADIENTS, "{}", t.name());
            let off = budget_of(&DdgiSettings {
                irradiance_gradients: 0.0,
                ..s.clone()
            });
            assert_eq!(
                t.budget().probe_bytes - off.probe_bytes,
                4_800 * 288 * 4,
                "{}",
                t.name()
            );
            assert_eq!(
                t.budget().probe_bytes - off.probe_bytes,
                5_529_600,
                "{}",
                t.name()
            );
            assert_eq!(
                off.rays_per_frame,
                t.budget().rays_per_frame,
                "no ray more: {}",
                t.name()
            );
            // A host that turns them off leaves the tier (the status reports `custom`).
            assert!(!t.matches(&DdgiSettings {
                irradiance_gradients: 0.0,
                ..s
            }));
        }
        let low_off = budget_of(&DdgiSettings {
            irradiance_gradients: 0.0,
            ..DynamicGiTier::Low.settings()
        });
        // 43 841 540 before ADR-10745 sized the scratch's queue by its rows.
        assert_eq!(low_off.probe_bytes, 43_700_800, "Low before ADR-10722");
    }

    /// ADR-7870 decision 8 (SP-36), ADR-10745: the dense layout's probe buffers with the ray scratch fit the 43.8 MB
    /// ADR-7870 estimated for them (60.1 MB with a row of rays per probe). That estimate counted the records, the
    /// rays of the budget's 3 072 young probes and the 142 settled ones a frame of Low's cadence can queue, and
    /// one queue word a probe; it predates the crease gradients (ADR-10722), which every tier adds on top and are
    /// counted apart here. The scratch as ADR-10133 built it kept two queue words a probe and read 43 841 540;
    /// sized by the rows (`DdgiSettings::queue_words`) the queue is 3 216 words and the buffers 43 700 800.
    /// A count of bytes: the same on every device.
    #[test]
    fn dense_ray_scratch_fits_the_adr7870_target() {
        // ADR-7870 decision 8's numbers: 60.1 MB with a row a probe, 43.8 MB with the scratch.
        const ROW_PER_PROBE: u64 = 60_134_400;
        const TARGET: u64 = 43_800_000;
        let low = DynamicGiTier::Low.settings();
        let gradients = low.gradient_words() * 4;
        assert_eq!(gradients, 5_529_600);
        let rows_per_probe = budget_of(&DdgiSettings {
            ray_scratch: false,
            ..low.clone()
        });
        assert_eq!(rows_per_probe.probe_bytes - gradients, ROW_PER_PROBE);
        let scratch = DynamicGiTier::Low.budget().probe_bytes - gradients;
        assert!(
            scratch <= TARGET,
            "the dense ray scratch holds {scratch} bytes of probe buffers, over ADR-7870's {TARGET}"
        );
        // ADR-7870's target is Low's (the dense candidate at Low's cadence). Medium keeps 140 rows more (282 settled
        // rows for 142), 143 920 bytes over Low; it has no target of its own.
        let medium = DynamicGiTier::Medium.budget().probe_bytes - gradients;
        assert_eq!(medium - scratch, 140 * 64 * 16 + 140 * 4);
        assert_eq!(medium, 43_844_720);
        // What the scratch saves is rays, and the queue no longer grows with the probes.
        assert_eq!(scratch, 43_700_800);
        assert_eq!(ROW_PER_PROBE - scratch, 16_433_600);
        assert_eq!(low.queue_words(), low.ray_rows() + 2);
    }

    /// ADR-10133's queue was two words a probe and one more on every budgeted tier (one probe count).
    /// ADR-10745's queue is `ray_rows + 2`. Medium keeps 140 more rows than Low, so it keeps 140 more
    /// queue words and saves 560 bytes less: Low 140 740, Medium 140 180. The absolute buffer sizes in
    /// this file are the Medium figure. `specs/79` § 7, ADR-10745 decision 2, the probe-seed release
    /// note's Upgrade line, and the comment on `the_budget_numbers_are_the_ones_the_spec_quotes` still
    /// charge both tiers Low's saving.
    #[test]
    fn medium_queue_saves_140_180_bytes_not_lows_140_740() {
        fn legacy_queue_words(probes: u64) -> u64 {
            2 * probes + 1
        }
        let saved = |tier: DynamicGiTier| {
            let settings = tier.settings();
            (legacy_queue_words(settings.probe_count()) - settings.queue_words()) * 4
        };
        let low = saved(DynamicGiTier::Low);
        let medium = saved(DynamicGiTier::Medium);
        assert_eq!(low, 140_740, "Low, against two queue words a probe and one more");
        assert_eq!(
            medium, 140_180,
            "Medium keeps 140 more rows, 140 fewer words saved"
        );
        assert_eq!(low - medium, 140 * 4);

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| {
            let path = root.join(rel);
            std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
        };
        let spec = read("docs/specs/79-dynamic-gi.md");
        let note = read("docs/releases/v0.1.28-v08-dgi-probe-seed.md");
        let adr = read("docs/decisions.md");
        let source = read("crates/regia_render/src/dynamic_gi.rs");
        // The last needle is split so this test's own source is not what the scan matches.
        let comment = ["140 740 bytes less on ", "Low and Medium"].concat();
        let mut wrong = Vec::new();
        if spec.contains("140 740 bytes more on each tier") {
            wrong.push("specs/79 § 7");
        }
        if note.contains("Medium gets 140 740 bytes less") {
            wrong.push("v08-dgi-probe-seed release Upgrade");
        }
        if adr.contains("140 740 bytes less on each budgeted tier") {
            wrong.push("ADR-10745 decision 2");
        }
        if source.contains(&comment) {
            wrong.push("the_budget_numbers comment");
        }
        assert!(
            wrong.is_empty(),
            "these charge Medium Low's 140 740 queue saving; Medium saves {medium}: {wrong:?}"
        );
    }

    fn settled_probes_at(settings: &DdgiSettings, divisor: u32) -> u64 {
        let s = settings.clone().clamped();
        let cascades = s.cascades.max(1);
        let per = s.probe_count() / u64::from(cascades);
        let divisor = u64::from(divisor.max(1));
        let period = divisor << (cascades - 1).min(3);
        let traces: u64 = (0..cascades)
            .map(|c| per * (period / (divisor << c.min(3))))
            .sum();
        traces / period
    }

    #[test]
    fn apple_hint_caps_high_and_leaves_a_discrete_gpu_authored() {
        assert!(apple_low_bandwidth_gpu(true, 0));
        assert!(apple_low_bandwidth_gpu(false, APPLE_PCI_VENDOR));
        assert!(!apple_low_bandwidth_gpu(false, 0x10de));
        assert_eq!(effective_probe_budgets(None, false, 0), (None, 0));
        assert_eq!(
            effective_probe_budgets(None, true, 0),
            (Some(APPLE_PROBE_UPDATES_PER_FRAME), APPLE_YOUNG_PROBES_PER_FRAME)
        );
        assert_eq!(effective_probe_budgets(Some(0), true, 0), (None, 0));
        assert_eq!(effective_probe_budgets(Some(64), false, 0), (Some(64), 0));
        assert_eq!(
            effective_probe_budgets(None, true, LOW_YOUNG_BUDGET),
            (Some(APPLE_PROBE_UPDATES_PER_FRAME), 0)
        );

        let high = DynamicGiTier::High.settings();
        assert_eq!(settled_divisor_for_budget(&high, 0), high.update_divisor);
        let divisor = settled_divisor_for_budget(&high, APPLE_PROBE_UPDATES_PER_FRAME);
        assert!(settled_probes_at(&high, divisor) <= u64::from(APPLE_PROBE_UPDATES_PER_FRAME));
        assert!(settled_probes_at(&high, divisor - 1) > u64::from(APPLE_PROBE_UPDATES_PER_FRAME));
        assert_eq!(divisor, 47);

        let low = DynamicGiTier::Low.settings();
        assert_eq!(
            settled_divisor_for_budget(&low, APPLE_PROBE_UPDATES_PER_FRAME),
            LOW_UPDATE_DIVISOR
        );
        let medium = DynamicGiTier::Medium.settings();
        assert_eq!(
            settled_divisor_for_budget(&medium, APPLE_PROBE_UPDATES_PER_FRAME),
            47
        );
    }
}
