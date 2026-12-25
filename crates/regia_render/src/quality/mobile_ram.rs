// SPDX-License-Identifier: MPL-2.0
//! Phone RAM ceiling and the opt-in low-memory step-down (spec 146 § 8, spec 140 § 8.2, ADR-16401).
//!
//! The ceiling runs from [`super::detect`] after the platform remap. The step-down is a
//! [`Lifecycle`] system installed with the renderer: three `LowMemory` events inside
//! [`STEP_DOWN_WINDOW_MS`] lower the live profile one tier when [`LowMemoryStepDown`] is on.

use std::time::{SystemTime, UNIX_EPOCH};

use regia_app::prelude::*;
use regia_platform::{AppLifecycle, LifecycleEvent};

use super::{AdapterProfile, QualityTier};

/// Phones at or under this total RAM cap at Mobile Low. The full 4 GiB, inclusive (ADR-16401).
pub const RAM_CEILING_MIB: u64 = 4096;

/// Events counted toward the opt-in step-down.
pub const STEP_DOWN_EVENTS: u32 = 3;

/// Width of the step-down window, in milliseconds. An event this old still counts.
pub const STEP_DOWN_WINDOW_MS: u64 = 60_000;

/// A14–A15 at or above this total are not the "less than 6 GB" row.
const IOS_SIX_GIB_MIB: u64 = 6 * 1024;

/// A19 and later at or above this total are Mobile High. Unknown RAM is not punished.
const IOS_EIGHT_GIB_MIB: u64 = 8 * 1024;

/// Newest events kept in the window. The rule needs three; a stuck signal must not grow the buffer.
const STEP_DOWN_WINDOW_CAP: usize = 8;

/// What spec 140 § 8.2 picks for an iOS GPU name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IosQualityTier {
    /// A tier the class table allows. Detection may only lower to it.
    Tier(QualityTier),
    /// Below A14. Detection caps to Mobile Low and records `ios_gpu_unsupported`.
    Unsupported,
}

/// The spec 140 § 8.2 class table.
///
/// `simulator` is an argument because a Linux unit test is not the Simulator target. The live
/// adapter sets it from `target_os = "ios"` and `target_abi = "sim"`. `available_mib` is the
/// advisory headroom from spec 140 § 8.1 and does not change the class: low headroom stays on
/// the trim path and on the opt-in step-down.
#[must_use]
pub fn ios_quality_tier(
    gpu_name: &str,
    total_ram_mib: Option<u64>,
    available_mib: Option<u64>,
    simulator: bool,
) -> IosQualityTier {
    let _ = available_mib;
    if simulator {
        return IosQualityTier::Tier(QualityTier::MobileLow);
    }
    let Some(generation) = apple_a_generation(gpu_name) else {
        return IosQualityTier::Tier(ram_only_class(total_ram_mib));
    };
    if generation < 14 {
        return IosQualityTier::Unsupported;
    }
    let tier = match generation {
        14 | 15 => {
            if total_ram_mib.is_some_and(|ram| ram >= IOS_SIX_GIB_MIB) {
                QualityTier::MobileHigh
            } else {
                QualityTier::MobileLow
            }
        }
        16..=18 => QualityTier::MobileHigh,
        _ => {
            if total_ram_mib.is_none_or(|ram| ram >= IOS_EIGHT_GIB_MIB) {
                QualityTier::MobileHigh
            } else {
                QualityTier::MobileLow
            }
        }
    };
    IosQualityTier::Tier(tier)
}

/// No `Apple A<n>` number: under 6 GiB, or unknown RAM, stays on the cheap class.
fn ram_only_class(total_ram_mib: Option<u64>) -> QualityTier {
    if total_ram_mib.is_some_and(|ram| ram >= IOS_SIX_GIB_MIB) {
        QualityTier::MobileHigh
    } else {
        QualityTier::MobileLow
    }
}

/// The `Apple A<n>` generation in `name`, if the name has one.
fn apple_a_generation(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0;
    while index + 6 <= bytes.len() {
        if bytes[index..].starts_with(b"apple") {
            let mut cursor = index + 5;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'a' {
                let start = cursor + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if end > start {
                    return lower[start..end].parse().ok();
                }
            }
        }
        index += 1;
    }
    None
}

/// Lowers `tier` for a phone with little RAM, or for an iOS class below the table pick.
///
/// A desktop adapter (`android` and `ios` both false) is left alone. A tier that is already
/// Mobile Low keeps the GPU row's rule, except the Simulator and a below-A14 GPU, which name
/// their own rule. The 4 GiB line sets `ram_ceiling` only when it is what lowers the tier.
pub(crate) fn apply_mobile_caps(
    tier: &mut QualityTier,
    rule: &mut String,
    evidence: &mut String,
    note: &mut String,
    caps: &mut Vec<String>,
    adapter: &AdapterProfile,
) {
    if !adapter.android && !adapter.ios {
        return;
    }
    let mut written = WrittenDetection {
        tier,
        rule,
        evidence,
        note,
        caps,
    };
    if adapter.ios && adapter.ios_simulator {
        lower_to(
            &mut written,
            QualityTier::MobileLow,
            "ios_simulator",
            "by_class",
            "iOS Simulator".to_string(),
        );
        // A Simulator on a Mac has plenty of RAM. That is not a phone ceiling.
        *written.rule = "ios_simulator".to_string();
        *written.evidence = "by_class".to_string();
        *written.note = "iOS Simulator".to_string();
        return;
    }
    let ram = adapter.total_ram_mib.filter(|mib| *mib > 0);
    let ram_caps = ram.is_some_and(|mib| mib <= RAM_CEILING_MIB);
    if adapter.ios {
        match ios_quality_tier(adapter.name.as_str(), ram, None, false) {
            IosQualityTier::Unsupported => {
                let below = format!("{} is below A14", adapter.name);
                lower_to(
                    &mut written,
                    QualityTier::MobileLow,
                    "ios_gpu_unsupported",
                    "by_class",
                    below.clone(),
                );
                *written.rule = "ios_gpu_unsupported".to_string();
                *written.evidence = "by_class".to_string();
                *written.note = below;
            }
            IosQualityTier::Tier(class_tier) if !ram_caps => {
                lower_to(
                    &mut written,
                    class_tier,
                    "ios_class",
                    "by_class",
                    ios_class_note(adapter.name.as_str(), ram),
                );
            }
            IosQualityTier::Tier(_) => {}
        }
    }
    if let Some(mib) = ram.filter(|mib| *mib <= RAM_CEILING_MIB) {
        lower_to(
            &mut written,
            QualityTier::MobileLow,
            "ram_ceiling",
            "measured",
            format!("{mib} MiB total RAM"),
        );
    }
}

/// The detection fields a cap may rewrite. One value keeps `lower_to` under the argument limit.
struct WrittenDetection<'a> {
    tier: &'a mut QualityTier,
    rule: &'a mut String,
    evidence: &'a mut String,
    note: &'a mut String,
    caps: &'a mut Vec<String>,
}

fn ios_class_note(name: &str, ram: Option<u64>) -> String {
    match ram {
        Some(mib) => format!("{name}, {mib} MiB"),
        None => format!("{name}, RAM unknown"),
    }
}

/// Drops the tier when `target` is strictly cheaper, and records why.
fn lower_to(
    written: &mut WrittenDetection<'_>,
    target: QualityTier,
    new_rule: &str,
    new_evidence: &str,
    new_note: String,
) {
    if target.rank() >= written.tier.rank() {
        return;
    }
    written
        .caps
        .push(format!("{} → {target}: {new_note}", written.tier));
    *written.tier = target;
    *written.rule = new_rule.to_string();
    *written.evidence = new_evidence.to_string();
    *written.note = new_note;
}

/// Project opt-in for the mid-run step-down. Default off: a tier change compiles pipelines.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LowMemoryStepDown(
    /// `true` when `[render] low_memory_step_down` is set, or the game turned it on in code.
    pub bool,
);

/// Unix milliseconds the step-down reads when this resource is present.
///
/// Tests insert it. Absent, the system reads the process clock.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowMemoryClock(
    /// Milliseconds since the Unix epoch.
    pub u64,
);

/// How many `LowMemory` events this process has seen, and whether the step already ran.
#[derive(Resource, Debug, Clone, Default)]
pub struct LowMemoryLedger {
    count: u64,
    last_unix_ms: Option<u64>,
    stepped: bool,
    window: Vec<u64>,
}

impl LowMemoryLedger {
    /// Events seen, including those ignored while the setting was off.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Timestamp of the latest event, if any.
    #[must_use]
    pub fn last_unix_ms(&self) -> Option<u64> {
        self.last_unix_ms
    }

    /// Whether this run already stepped the tier down.
    #[must_use]
    pub fn stepped(&self) -> bool {
        self.stepped
    }

    /// Counts one event at `now_ms`.
    ///
    /// Returns whether the opt-in step should run: the setting is on, this run has not stepped,
    /// and at least [`STEP_DOWN_EVENTS`] timestamps in the window are within
    /// [`STEP_DOWN_WINDOW_MS`] of `now_ms` (the edge is inclusive). While the setting is off the
    /// window is not filled, so a later opt-in counts only new events.
    #[must_use]
    pub fn record(&mut self, now_ms: u64, enabled: bool) -> bool {
        self.count = self.count.saturating_add(1);
        self.last_unix_ms = Some(now_ms);
        if !enabled || self.stepped {
            return false;
        }
        self.window
            .retain(|then| now_ms.saturating_sub(*then) <= STEP_DOWN_WINDOW_MS);
        self.window.push(now_ms);
        if self.window.len() > STEP_DOWN_WINDOW_CAP {
            let extra = self.window.len() - STEP_DOWN_WINDOW_CAP;
            self.window.drain(..extra);
        }
        self.window.len() >= STEP_DOWN_EVENTS as usize
    }

    fn mark_stepped(&mut self) {
        self.stepped = true;
        self.window.clear();
    }
}

/// Inserts the ledger and the step-down system. Does not turn the setting on, and does not
/// replace a [`LowMemoryStepDown`] the game already inserted.
pub(crate) fn install(app: &mut App) {
    if !app.world().contains_resource::<LowMemoryStepDown>() {
        app.insert_resource(LowMemoryStepDown::default());
    }
    app.init_resource::<LowMemoryLedger>();
    app.add_systems(Lifecycle, on_low_memory);
}

fn on_low_memory(world: &mut World) {
    let is_low = world
        .get_resource::<AppLifecycle>()
        .and_then(|life| life.last_event)
        == Some(LifecycleEvent::LowMemory);
    if !is_low {
        return;
    }
    let now = world
        .get_resource::<LowMemoryClock>()
        .map(|clock| clock.0)
        .unwrap_or_else(unix_now_ms);
    let enabled = world
        .get_resource::<LowMemoryStepDown>()
        .is_some_and(|flag| flag.0);
    let ready = {
        let Some(mut ledger) = world.get_resource_mut::<LowMemoryLedger>() else {
            return;
        };
        ledger.record(now, enabled)
    };
    if ready {
        apply_step(world);
    }
}

fn apply_step(world: &mut World) {
    // Frame extract draws `RenderSettings::default()` when the resource is absent and does not
    // store it, so a window can be showing a named tier that this system cannot see. Store that
    // default before the step when it is a tier that can move.
    if !world.contains_resource::<crate::RenderSettings>() {
        let default = crate::RenderSettings::default();
        if QualityTier::of_settings(&default)
            .and_then(QualityTier::step_down)
            .is_none()
        {
            return;
        }
        world.insert_resource(default);
    }
    let Some(from) = world
        .get_resource::<crate::RenderSettings>()
        .and_then(QualityTier::of_settings)
    else {
        return;
    };
    let Some(to) = from.step_down() else {
        return;
    };
    {
        let Some(mut settings) = world.get_resource_mut::<crate::RenderSettings>() else {
            return;
        };
        to.apply(&mut settings);
    }
    let events = world
        .get_resource::<LowMemoryLedger>()
        .map(|ledger| ledger.count())
        .unwrap_or(0);
    if let Some(mut ledger) = world.get_resource_mut::<LowMemoryLedger>() {
        ledger.mark_stepped();
    }
    tracing::info!(
        target: "regia_render",
        from = from.name(),
        to = to.name(),
        events,
        "low-memory step-down lowered the render tier for the rest of this run"
    );
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use regia_platform::OsInfo;

    use super::*;
    use crate::RenderProfilePreset;
    use crate::RenderSettings;
    use crate::quality::{GpuTierTable, detect};

    fn gib(whole: u64, tenths: u64) -> u64 {
        (whole * 10 + tenths) * (1024 * 1024 * 1024) / 10
    }

    fn adreno(ram_mib: Option<u64>) -> AdapterProfile {
        let mut adapter = AdapterProfile::named("Adreno (TM) 740", 0x5143, None);
        adapter.android = true;
        adapter.total_ram_mib = ram_mib;
        adapter
    }

    fn phone_from_os(bytes: u64) -> AdapterProfile {
        let os = OsInfo::with_ram_bytes(bytes);
        adreno(os.total_ram_mib())
    }

    fn desktop_from_os(bytes: u64) -> AdapterProfile {
        let os = OsInfo::with_ram_bytes(bytes);
        let mut adapter = AdapterProfile::named("NVIDIA GeForce RTX 3080 Ti", 0x10de, Some(12_288));
        adapter.total_ram_mib = os.total_ram_mib();
        adapter
    }

    fn ios_gpu(name: &str, ram_mib: Option<u64>, simulator: bool) -> AdapterProfile {
        let mut adapter = AdapterProfile::named(name, 0x106b, None);
        adapter.android = true;
        adapter.ios = true;
        adapter.ios_simulator = simulator;
        adapter.total_ram_mib = ram_mib;
        adapter
    }

    #[test]
    fn ios_tiers_match_spec_140() {
        let high = IosQualityTier::Tier(QualityTier::MobileHigh);
        let low = IosQualityTier::Tier(QualityTier::MobileLow);
        assert_eq!(
            ios_quality_tier("Apple A17 Pro GPU", Some(16_384), Some(4_000), true),
            low
        );
        assert_eq!(ios_quality_tier("Apple A14 GPU", Some(3_840), None, false), low);
        assert_eq!(ios_quality_tier("Apple A15 GPU", Some(3_840), None, false), low);
        assert_eq!(ios_quality_tier("Apple A15 GPU", Some(6_143), None, false), low);
        assert_eq!(ios_quality_tier("Apple A14 GPU", Some(6_144), None, false), high);
        assert_eq!(ios_quality_tier("Apple A15 GPU", Some(6_144), None, false), high);
        assert_eq!(
            ios_quality_tier("Apple A16 GPU", Some(3_000), Some(100), false),
            high
        );
        assert_eq!(ios_quality_tier("Apple A17 Pro GPU", None, None, false), high);
        assert_eq!(ios_quality_tier("Apple A18 GPU", Some(6_000), None, false), high);
        assert_eq!(ios_quality_tier("Apple A19 GPU", Some(8_192), None, false), high);
        assert_eq!(ios_quality_tier("Apple A19 Pro GPU", None, Some(50), false), high);
        assert_eq!(ios_quality_tier("Apple A19 GPU", Some(8_191), None, false), low);
        assert_eq!(
            ios_quality_tier("Apple A13 GPU", Some(4_000), None, false),
            IosQualityTier::Unsupported
        );
        assert_eq!(ios_quality_tier("Apple GPU", Some(6_144), None, false), high);
        assert_eq!(ios_quality_tier("Apple GPU", Some(6_143), None, false), low);
        assert_eq!(ios_quality_tier("Apple GPU", None, Some(9_000), false), low);
    }

    #[test]
    fn injected_ram_caps_phones_at_four_gib_and_leaves_desktops() {
        let cases = [
            (3, 5, 3584, true),
            (4, 0, 4096, true),
            (4, 1, 4198, false),
            (8, 0, 8192, false),
        ];
        let table = GpuTierTable::builtin();
        for (whole, tenths, mib, caps) in cases {
            let bytes = gib(whole, tenths);
            let os = OsInfo::with_ram_bytes(bytes);
            assert_eq!(os.total_ram_mib(), Some(mib), "{whole}.{tenths} GiB");
            let phone = detect(&phone_from_os(bytes), &table);
            if caps {
                assert_eq!(phone.tier, QualityTier::MobileLow, "{mib}");
                assert_eq!(phone.rule, "ram_ceiling", "{mib}");
                assert!(phone.note.contains(&mib.to_string()), "{}", phone.note);
                assert_eq!(phone.evidence, "measured");
            } else {
                assert_eq!(phone.tier, QualityTier::MobileHigh, "{mib}");
                assert_ne!(phone.rule, "ram_ceiling", "{mib} {}", phone.rule);
            }
            let desktop = detect(&desktop_from_os(bytes), &table);
            let mut bare = desktop_from_os(bytes);
            bare.total_ram_mib = None;
            let untouched = detect(&bare, &table);
            assert_eq!(desktop.tier, untouched.tier, "desktop {mib}");
            assert_eq!(desktop.rule, untouched.rule, "desktop {mib}");
            assert_ne!(desktop.rule, "ram_ceiling");
            assert!(desktop.tier.is_desktop(), "{}", desktop.reason);
        }
    }

    #[test]
    fn mobile_high_row_at_3800_mib_caps_and_7800_does_not() {
        let table = GpuTierTable::builtin();
        let low = detect(&adreno(Some(3800)), &table);
        assert_eq!(low.tier, QualityTier::MobileLow);
        assert_eq!(low.rule, "ram_ceiling");
        assert!(low.note.contains("3800"), "{}", low.note);
        assert!(low.reason.contains("ram_ceiling"), "{}", low.reason);
        let high = detect(&adreno(Some(7800)), &table);
        assert_eq!(high.tier, QualityTier::MobileHigh);
        assert_eq!(high.rule, "adreno_7_8");
        assert_eq!(detect(&adreno(None), &table).tier, QualityTier::MobileHigh);
        assert_eq!(detect(&adreno(Some(0)), &table).tier, QualityTier::MobileHigh);
        let mut old = AdapterProfile::named("Adreno (TM) 530", 0x5143, None);
        old.android = true;
        old.total_ram_mib = Some(2_000);
        let already = detect(&old, &table);
        assert_eq!(already.tier, QualityTier::MobileLow);
        assert_eq!(
            already.rule, "mobile_low",
            "a row already on Mobile Low keeps its rule"
        );
    }

    #[test]
    fn simulator_caps_without_using_the_ram_line() {
        let table = GpuTierTable::builtin();
        let found = detect(&ios_gpu("Apple A17 Pro GPU", Some(16_384), true), &table);
        assert_eq!(found.tier, QualityTier::MobileLow);
        assert_eq!(found.rule, "ios_simulator");
        assert_ne!(found.rule, "ram_ceiling");
    }

    #[test]
    fn ios_class_and_unsupported_are_distinct_from_the_ram_ceiling() {
        let table = GpuTierTable::builtin();
        let a14 = detect(&ios_gpu("Apple A14 GPU", Some(5_120), false), &table);
        assert_eq!(a14.tier, QualityTier::MobileLow);
        assert_eq!(a14.rule, "ios_class", "{}", a14.reason);
        let a16_small = detect(&ios_gpu("Apple A16 GPU", Some(3_000), false), &table);
        assert_eq!(a16_small.tier, QualityTier::MobileLow);
        assert_eq!(a16_small.rule, "ram_ceiling", "{}", a16_small.reason);
        let a19 = detect(&ios_gpu("Apple A19 GPU", Some(7_000), false), &table);
        assert_eq!(a19.tier, QualityTier::MobileLow);
        assert_eq!(a19.rule, "ios_class", "{}", a19.reason);
        let old = detect(&ios_gpu("Apple A12 GPU", Some(3_000), false), &table);
        assert_eq!(old.tier, QualityTier::MobileLow);
        assert_eq!(old.rule, "ios_gpu_unsupported", "{}", old.reason);
        let a17 = detect(&ios_gpu("Apple A17 Pro GPU", Some(7_800), false), &table);
        assert_eq!(a17.tier, QualityTier::MobileHigh);
        assert_ne!(a17.rule, "ram_ceiling");
        assert_ne!(a17.rule, "ios_class");
    }

    fn app_at(preset: RenderProfilePreset, enabled: bool) -> App {
        let mut app = App::new();
        install(&mut app);
        app.insert_resource(LowMemoryStepDown(enabled));
        app.insert_resource(RenderSettings::from_profile(preset));
        app
    }

    fn drive(app: &mut App, now_ms: u64) {
        app.insert_resource(LowMemoryClock(now_ms));
        app.insert_resource(AppLifecycle {
            last_event: Some(LifecycleEvent::LowMemory),
            ..AppLifecycle::default()
        });
        app.run_lifecycle();
    }

    #[test]
    fn three_low_memory_events_step_down_only_when_enabled() {
        let mut on = app_at(RenderProfilePreset::MobileHigh, true);
        drive(&mut on, 0);
        drive(&mut on, 30_000);
        assert_eq!(
            QualityTier::of_settings(on.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileHigh)
        );
        assert!(!on.world().resource::<LowMemoryLedger>().stepped());
        drive(&mut on, 60_000);
        assert_eq!(
            QualityTier::of_settings(on.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileLow)
        );
        assert!(on.world().resource::<LowMemoryLedger>().stepped());
        assert_eq!(on.world().resource::<LowMemoryLedger>().count(), 3);
        {
            let mut settings = on.world_mut().resource_mut::<RenderSettings>();
            QualityTier::MobileHigh.apply(&mut settings);
        }
        drive(&mut on, 70_000);
        assert_eq!(
            QualityTier::of_settings(on.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileHigh),
            "a later event does not step again"
        );

        let mut off = app_at(RenderProfilePreset::MobileHigh, false);
        drive(&mut off, 0);
        drive(&mut off, 1_000);
        drive(&mut off, 2_000);
        assert_eq!(
            QualityTier::of_settings(off.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileHigh)
        );
        assert_eq!(off.world().resource::<LowMemoryLedger>().count(), 3);
        assert!(!off.world().resource::<LowMemoryLedger>().stepped());

        let mut desktop = app_at(RenderProfilePreset::DesktopHigh, true);
        drive(&mut desktop, 0);
        drive(&mut desktop, 1);
        drive(&mut desktop, 2);
        assert_eq!(
            QualityTier::of_settings(desktop.world().resource::<RenderSettings>()),
            Some(QualityTier::Medium),
            "the step is not limited to phones"
        );
    }

    #[test]
    fn step_down_window_drops_an_event_older_than_sixty_seconds() {
        let mut app = app_at(RenderProfilePreset::MobileHigh, true);
        drive(&mut app, 0);
        drive(&mut app, 30_000);
        drive(&mut app, 60_001);
        assert_eq!(
            QualityTier::of_settings(app.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileHigh)
        );
        assert!(!app.world().resource::<LowMemoryLedger>().stepped());
        drive(&mut app, 60_001);
        assert_eq!(
            QualityTier::of_settings(app.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileLow)
        );
    }

    #[test]
    fn a_custom_profile_and_the_floor_do_not_step() {
        let mut custom = app_at(RenderProfilePreset::MobileHigh, true);
        custom
            .world_mut()
            .resource_mut::<RenderSettings>()
            .profile
            .render_scale = 0.42;
        assert!(QualityTier::of_settings(custom.world().resource::<RenderSettings>()).is_none());
        drive(&mut custom, 0);
        drive(&mut custom, 1);
        drive(&mut custom, 2);
        assert!(
            (custom.world().resource::<RenderSettings>().profile.render_scale - 0.42).abs() < f32::EPSILON
        );
        assert!(!custom.world().resource::<LowMemoryLedger>().stepped());

        let mut floor = app_at(RenderProfilePreset::MobileLow, true);
        drive(&mut floor, 0);
        drive(&mut floor, 1);
        drive(&mut floor, 2);
        assert_eq!(
            QualityTier::of_settings(floor.world().resource::<RenderSettings>()),
            Some(QualityTier::MobileLow)
        );
        assert!(!floor.world().resource::<LowMemoryLedger>().stepped());
    }

    #[test]
    fn the_same_timestamp_three_times_steps() {
        let mut ledger = LowMemoryLedger::default();
        assert!(!ledger.record(5, true));
        assert!(!ledger.record(5, true));
        assert!(ledger.record(5, true));
    }

    /// The renderer draws `RenderSettings::default` when the resource is absent. Three events
    /// with the setting on store that profile one tier lower. The resource stays absent while
    /// the setting is off.
    #[test]
    fn a_missing_render_settings_steps_the_runtime_default() {
        let mut on = App::new();
        install(&mut on);
        on.insert_resource(LowMemoryStepDown(true));
        assert!(!on.world().contains_resource::<RenderSettings>());
        let from = QualityTier::of_settings(&RenderSettings::default()).expect("runtime default is a tier");
        let to = from.step_down().expect("runtime default can step");
        drive(&mut on, 0);
        drive(&mut on, 1_000);
        assert!(
            !on.world().contains_resource::<RenderSettings>(),
            "two events do not store a profile"
        );
        drive(&mut on, 2_000);
        assert_eq!(
            QualityTier::of_settings(on.world().resource::<RenderSettings>()),
            Some(to)
        );
        assert!(on.world().resource::<LowMemoryLedger>().stepped());
        assert_eq!(on.world().resource::<LowMemoryLedger>().count(), 3);

        let mut off = App::new();
        install(&mut off);
        off.insert_resource(LowMemoryStepDown(false));
        drive(&mut off, 0);
        drive(&mut off, 1_000);
        drive(&mut off, 2_000);
        assert!(!off.world().contains_resource::<RenderSettings>());
        assert_eq!(off.world().resource::<LowMemoryLedger>().count(), 3);
        assert!(!off.world().resource::<LowMemoryLedger>().stepped());
    }
}
