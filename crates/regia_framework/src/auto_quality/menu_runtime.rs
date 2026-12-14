// SPDX-License-Identifier: MPL-2.0
//! Opt-in scheduling for menu benchmarks and match boundaries (ADR-11293).
use super::menu::{MatchGovernor, MenuBench, MenuPick, MenuSample, cap_installed};
use super::{current_adapter, current_display};
use crate::settings::{
    DetectorWrote, GameSettings, GraphicsPreset, PresetSource, ProbeRecord, SettingsSystems,
};
use regia_app::prelude::*;
use regia_render::quality::{AdapterProfile, QualityTier};

/// Host-owned scene role. A live match keeps its role while presentation is paused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MenuQualityPhase {
    /// Between menus/matches, loading before play, or tools. Pause a live match with
    /// `scene_ready = false` while keeping the `Match` role.
    #[default]
    Inactive,
    /// A live menu scene. Sampling waits for the host's `scene_ready` and menu warm jobs.
    Menu,
    /// A live match; reductions accumulate from ready frames and apply at the actual boundary.
    Match,
}

/// Opt-in live-menu policy; insert before `AutoQualityPlugin` or at runtime. The host updates
/// `phase`, `scene_ready` and `installed_ceiling`. DefaultPlugins never inserts it implicitly.
#[derive(Resource, Clone, Debug)]
pub struct MenuQuality {
    /// Current logical scene role, set by the host.
    pub phase: MenuQualityPhase,
    /// The previous frame actually presented real menu or match content. False during loading
    /// or suspension within a match; menu sampling also waits for upload convergence.
    pub scene_ready: bool,
    /// Highest tier for which the host has installed data.
    pub installed_ceiling: QualityTier,
    /// Budget for new menu mesh/material payloads at the renderer prepare boundary.
    pub upload_budget: regia_render::menu_upload::MenuUploadBudget,
    previous: MenuQualityPhase,
    key: Option<(AdapterProfile, [u32; 2])>,
    bench: Option<MenuBench>,
    elapsed: f32,
    governor: MatchGovernor,
    last_pick: Option<MenuPick>,
    gpu_sample: u64,
    force: bool,
    detections: u32,
}
impl Default for MenuQuality {
    fn default() -> Self {
        Self {
            phase: MenuQualityPhase::Inactive,
            scene_ready: false,
            installed_ceiling: QualityTier::Ultra,
            upload_budget: regia_render::menu_upload::MenuUploadBudget::default(),
            previous: MenuQualityPhase::Inactive,
            key: None,
            bench: None,
            elapsed: 0.0,
            governor: MatchGovernor::default(),
            last_pick: None,
            gpu_sample: 0,
            force: false,
            detections: 0,
        }
    }
}
impl MenuQuality {
    /// Starts a fresh menu run at the next ready scene frame (the agent's quality.detect also
    /// calls this). Does not override a player-selected preset.
    pub fn request_rebench(&mut self) {
        self.force = true;
        self.bench = None;
        self.elapsed = 0.0;
    }

    /// Live menu run's completed windows, or zero without an open run.
    #[must_use]
    pub fn windows_done(&self) -> u32 {
        self.bench.as_ref().map_or(0, MenuBench::windows_done)
    }
    /// Whether a live menu run is sampling frames.
    #[must_use]
    pub fn is_benching(&self) -> bool {
        self.bench.as_ref().is_some_and(|b| !b.is_done())
    }
    /// Most recently applied menu or match-boundary decision.
    #[must_use]
    pub fn last_pick(&self) -> Option<MenuPick> {
        self.last_pick
    }
    /// Reduction queued by sustained slow match frames; not yet applied.
    #[must_use]
    pub fn pending_match_tier(&self) -> Option<QualityTier> {
        self.governor.pending()
    }
}

pub(super) fn install(app: &mut App) {
    app.add_systems(
        Update,
        update_menu_quality
            .after(super::auto_detect_quality)
            .before(SettingsSystems::Apply),
    );
}

fn apply(world: &mut World, pick: MenuPick, origin: &str) {
    let mut changed = false;
    if let Some(mut settings) = world.get_resource_mut::<GameSettings>() {
        changed = settings.graphics.preset != GraphicsPreset::from_tier(pick.tier)
            || settings.graphics.render_scale != Some(pick.scale);
        settings.graphics.preset = GraphicsPreset::from_tier(pick.tier);
        settings.graphics.render_scale = Some(pick.scale);
        if let Some(d) = settings.graphics.detected.as_mut() {
            d.tier = pick.tier.name().into();
            if changed {
                d.reason.push_str(&format!(
                    "; {origin}: {} at {:.0}% scale",
                    pick.tier.name(),
                    pick.scale * 100.0
                ));
            }
        }
    }
    world.insert_resource(DetectorWrote);
    if changed {
        super::rewarm(world);
    }
}

#[tracing::instrument(skip_all, target = "regia_framework")]
fn update_menu_quality(world: &mut World) {
    let Some(mut state) = world.remove_resource::<MenuQuality>() else {
        return;
    };
    let frame_ms = world
        .get_resource::<regia_app::RealTime>()
        .map_or(0.0, |t| t.raw_delta().as_secs_f32() * 1000.0);
    let warm_ready = world
        .get_resource::<regia_render::PipelineWarmQueue>()
        .is_none_or(|q| q.progress().is_tier_ready(regia_render::WarmTier::Menu));
    if let Some(mut renderer) = world.get_resource_mut::<regia_render::RuntimeRenderer>() {
        renderer.0.configure_menu_uploads(
            (state.phase == MenuQualityPhase::Menu).then_some(state.upload_budget),
            frame_ms,
            warm_ready,
        );
    }
    update(world, &mut state);
    world.insert_resource(state);
}

fn update(world: &mut World, state: &mut MenuQuality) {
    if world
        .get_resource::<super::AutoQuality>()
        .is_some_and(|a| !a.enabled)
        || crate::packaged_config::active_profile(world).is_some()
    {
        state.bench = None;
        state.governor.end_match();
        state.previous = state.phase;
        return;
    }
    let Some(settings) = world.get_resource::<GameSettings>() else {
        return;
    };
    if settings.graphics.source() != PresetSource::Detected
        || crate::settings::pending_player_preset_edit(world)
    {
        state.bench = None;
        state.governor.end_match();
        state.previous = state.phase;
        return;
    }
    let detections = world
        .get_resource::<super::AutoQuality>()
        .map_or(0, super::AutoQuality::detections_run);
    if detections != state.detections {
        if state.key.is_some() {
            state.request_rebench();
        }
        state.detections = detections;
    }
    let mut tier = settings.graphics.preset.tier(cfg!(target_os = "android"));
    // Keep an explicit override separate from a tier's own profile scale so stepping down
    // carries the cheaper tier's lower render scale instead of pinning the old tier's default.
    let explicit_scale = settings
        .graphics
        .render_scale
        .filter(|s| s.is_finite() && *s > 0.0);
    let mut scale = explicit_scale.unwrap_or_else(|| tier.profile().render_scale);
    // Cached detected plans need the same content ceiling as a fresh GPU-table pick,
    // including while a scene is loading and cannot yet supply benchmark samples.
    let capped = cap_installed(tier, state.installed_ceiling);
    if capped != tier {
        tier = capped;
        scale = explicit_scale
            .unwrap_or_else(|| tier.profile().render_scale)
            .min(tier.profile().render_scale);
        apply(world, MenuPick { tier, scale }, "installed content ceiling");
    }
    if state.previous == MenuQualityPhase::Match
        && state.phase != MenuQualityPhase::Match
        && let Some(lower) = state.governor.end_match()
    {
        tier = cap_installed(lower, state.installed_ceiling);
        scale = explicit_scale
            .unwrap_or_else(|| tier.profile().render_scale)
            .min(tier.profile().render_scale);
        let pick = MenuPick { tier, scale };
        apply(world, pick, "match governor");
        // A prior menu/offscreen probe did not cause this match-boundary reduction.
        if let Some(mut settings) = world.get_resource_mut::<GameSettings>()
            && let Some(detected) = settings.graphics.detected.as_mut()
        {
            detected.probe = None;
        }
        state.last_pick = Some(pick);
        state.bench = None;
        state.key = None;
        state.force = true;
    }
    state.previous = state.phase;
    let frame_ms = world
        .get_resource::<regia_app::RealTime>()
        .map_or(0.0, |t| t.raw_delta().as_secs_f32() * 1000.0);
    if state.phase == MenuQualityPhase::Match {
        if state.scene_ready {
            state.governor.push(frame_ms, tier);
        }
        return;
    }
    if state.phase != MenuQualityPhase::Menu || !state.scene_ready {
        return;
    }
    if world
        .get_resource::<regia_render::GameFrameWarm>()
        .is_some_and(|w| w.is_pending() || w.holds_scene())
    {
        return;
    }
    if world
        .get_resource::<regia_render::RuntimeRenderer>()
        .is_some_and(|r| {
            let report = r.0.load_budget_report();
            report.deferred_draws > 0 || report.deferred_meshes > 0
        })
    {
        return;
    }
    if world
        .get_resource::<regia_render::RuntimeRenderer>()
        .and_then(|r| r.0.menu_upload_report())
        .is_some_and(|r| r.held_draws > 0 || r.waiting_for_warm)
    {
        return;
    }
    if world
        .get_resource::<regia_render::PipelineWarmQueue>()
        .is_some_and(|q| !q.progress().is_tier_ready(regia_render::WarmTier::Menu))
    {
        return;
    }
    let Some(adapter) = current_adapter(world) else {
        return;
    };
    let Some(size) = current_display(world)
        .window_size
        .filter(|s| s[0] > 0 && s[1] > 0)
    else {
        return;
    };
    let saved = world.resource::<GameSettings>().graphics.detected.as_ref();
    let gpu_changed = saved.is_some_and(|d| {
        d.gpu != adapter.name || d.pci_id != [adapter.vendor, adapter.device] || d.driver != adapter.driver
    });
    let output_changed = state.key.as_ref().is_some_and(|(_, old)| *old != size)
        || saved.is_some_and(|d| {
            d.probe
                .as_ref()
                .is_some_and(|p| p.clock == "menu_wall" && p.size != size)
        });
    if gpu_changed || output_changed {
        if let Some(mut auto) = world.get_resource_mut::<super::AutoQuality>() {
            auto.request_redetect();
        }
        // A new GPU/output starts from its table plan again, not an old GPU's pixel cut.
        world.resource_mut::<GameSettings>().graphics.render_scale = None;
        world.insert_resource(DetectorWrote);
        state.key = None;
        state.bench = None;
        state.force = true;
        return;
    }
    let saved_matches = saved.is_some_and(|d| {
        d.probe
            .as_ref()
            .is_some_and(|p| p.clock == "menu_wall" && p.size == size)
    });
    let key = (adapter, size);
    if state.force || state.key.as_ref() != Some(&key) {
        let adopt_saved = !state.force && state.key.is_none() && saved_matches;
        state.key = Some(key);
        state.bench = (!adopt_saved).then(|| {
            let fps = world
                .get_resource::<super::AutoQuality>()
                .map_or_else(|| tier.default_target_fps(), |auto| auto.target_fps_for(tier));
            MenuBench::new(tier, scale).with_target_fps(fps)
        });
        state.elapsed = 0.0;
        state.force = false;
    }
    let Some(bench) = state.bench.as_mut().filter(|b| !b.is_done()) else {
        return;
    };
    let gpu_ms = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .and_then(|r| {
            let t = r.0.gpu_timings();
            if t.sample_id == 0 || t.sample_id == state.gpu_sample {
                return None;
            }
            state.gpu_sample = t.sample_id;
            Some(t.frame_ms)
        });
    bench.push(MenuSample { frame_ms, gpu_ms });
    if !frame_ms.is_finite() || frame_ms <= 0.0 {
        return;
    }
    state.elapsed += frame_ms.min(1000.0) / 1000.0;
    if state.elapsed < 5.0 {
        return;
    }
    state.elapsed = 0.0;
    let pick = bench.finish_window(state.installed_ceiling);
    let done = bench.is_done();
    let (frames, median, p95) = bench.measurements();
    let budget_ms = bench.budget_ms();
    let stepped_down = bench.lowered_tier();
    apply(world, pick, "live menu benchmark");
    state.last_pick = Some(pick);
    // Reuse the existing diagnostic record: no persisted format shape changes.
    if done
        && let Some(mut settings) = world.get_resource_mut::<GameSettings>()
        && let Some(d) = settings.graphics.detected.as_mut()
    {
        d.probe = Some(ProbeRecord {
            size,
            frames,
            p50_ms: median.map_or(0.0, |s| s.frame_ms),
            p95_ms: p95.unwrap_or(0.0),
            budget_ms,
            stepped_down,
            clock: "menu_wall".into(),
            verdict: "four lower-only live-menu windows".into(),
            ..ProbeRecord::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_quality::{
        AdapterOverride, AutoQuality, AutoQualityPlugin, DisplayOverride, ProbeDisplay,
    };
    use crate::settings::{SettingsPath, SettingsPlugin};
    use std::time::Duration;

    fn app() -> App {
        app_with_ceiling(QualityTier::Ultra)
    }
    fn app_with_ceiling(ceiling: QualityTier) -> App {
        let menu = MenuQuality {
            installed_ceiling: ceiling,
            ..MenuQuality::default()
        };
        let mut app = App::new();
        app.insert_resource(SettingsPath(None))
            .insert_resource(AdapterOverride(AdapterProfile::named(
                "NVIDIA GeForce RTX 3080 Ti",
                0x10de,
                Some(12_288),
            )))
            .insert_resource(DisplayOverride(ProbeDisplay {
                window_size: Some([1920, 1080]),
                ..ProbeDisplay::default()
            }))
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(100)))
            .insert_resource(menu)
            .insert_resource(AutoQuality::default().with_confirm(true))
            .init_resource::<regia_render::QualityProbe>()
            .add_plugins((MinimalPlugins, SettingsPlugin, AutoQualityPlugin));
        app.update();
        app
    }
    #[test]
    fn bench_waits_for_real_menu_and_restarts_on_output_or_gpu_change() {
        let mut app = app();
        assert!(!app.world().resource::<regia_render::QualityProbe>().is_active());
        for _ in 0..100 {
            app.update();
        }
        assert!(!app.world().resource::<MenuQuality>().is_benching());
        {
            let mut menu = app.world_mut().resource_mut::<MenuQuality>();
            menu.phase = MenuQualityPhase::Menu;
            menu.scene_ready = true;
        }
        for _ in 0..240 {
            app.update();
        }
        assert!(!app.world().resource::<MenuQuality>().is_benching());
        assert_eq!(app.world().resource::<MenuQuality>().windows_done(), 4);
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::VeryLow
        );
        app.world_mut().resource_mut::<DisplayOverride>().0.window_size = Some([2560, 1440]);
        app.update();
        app.update();
        assert!(app.world().resource::<MenuQuality>().is_benching());
        assert_eq!(app.world().resource::<MenuQuality>().windows_done(), 0);
        app.world_mut().resource_mut::<AdapterOverride>().0.name = "NVIDIA GeForce GTX 1080".into();
        app.update();
        app.update();
        assert_eq!(app.world().resource::<AutoQuality>().detections_run(), 3);
        assert_eq!(
            app.world()
                .resource::<GameSettings>()
                .graphics
                .detected
                .as_ref()
                .map(|d| d.gpu.as_str()),
            Some("NVIDIA GeForce GTX 1080")
        );
    }
    #[test]
    fn match_reductions_apply_at_boundary_and_manual_choices_win() {
        let mut app = app();
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Match;
        app.world_mut().resource_mut::<MenuQuality>().scene_ready = true;
        let start = app.world().resource::<GameSettings>().graphics.preset;
        for _ in 0..120 {
            app.update();
        }
        assert_eq!(app.world().resource::<GameSettings>().graphics.preset, start);
        assert!(
            app.world()
                .resource::<MenuQuality>()
                .pending_match_tier()
                .is_some()
        );
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Inactive;
        app.update();
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::Medium
        );
        app.world_mut()
            .resource_mut::<GameSettings>()
            .graphics
            .choose_preset(GraphicsPreset::Ultra);
        {
            let mut m = app.world_mut().resource_mut::<MenuQuality>();
            m.phase = MenuQualityPhase::Menu;
            m.scene_ready = true;
            m.installed_ceiling = QualityTier::Low;
        }
        for _ in 0..240 {
            app.update();
        }
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::Ultra
        );
        assert!(!app.world().resource::<MenuQuality>().is_benching());
    }
    #[test]
    fn first_table_pick_is_capped_and_saved_menu_result_is_adopted() {
        let mut app = app();
        let mut saved = app.world().resource::<GameSettings>().clone();
        saved.graphics.detected.as_mut().expect("detected").probe = Some(ProbeRecord {
            clock: "menu_wall".into(),
            size: [1920, 1080],
            ..ProbeRecord::default()
        });
        app.world_mut().insert_resource(saved);
        {
            let mut m = app.world_mut().resource_mut::<MenuQuality>();
            m.phase = MenuQualityPhase::Menu;
            m.scene_ready = true;
            m.installed_ceiling = QualityTier::Low;
        }
        app.update();
        assert!(!app.world().resource::<MenuQuality>().is_benching());
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::Low
        );
        app.world_mut().resource_mut::<MenuQuality>().request_rebench();
        app.update();
        assert!(app.world().resource::<MenuQuality>().is_benching());
    }
    #[test]
    fn raw_player_preset_assignment_wins_before_settings_apply_marks_its_source() {
        let mut app = app();
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Match;
        app.world_mut().resource_mut::<MenuQuality>().scene_ready = true;
        for _ in 0..120 {
            app.update();
        }
        assert!(
            app.world()
                .resource::<MenuQuality>()
                .pending_match_tier()
                .is_some()
        );
        app.world_mut().resource_mut::<GameSettings>().graphics.preset = GraphicsPreset::Ultra;
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Inactive;
        app.update();
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::Ultra
        );
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.source(),
            PresetSource::Player
        );
        assert_eq!(app.world().resource::<MenuQuality>().pending_match_tier(), None);
    }
    #[test]
    fn installed_data_caps_the_instant_table_plan_even_before_the_menu_is_ready() {
        let app = app_with_ceiling(QualityTier::Low);
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::Low
        );
        let detected = app
            .world()
            .resource::<GameSettings>()
            .graphics
            .detected
            .as_ref()
            .expect("detected");
        assert!(detected.reason.contains("installed content ceiling"));
    }
    #[test]
    fn inserting_live_menu_policy_cancels_an_existing_offscreen_probe() {
        let mut app = App::new();
        app.insert_resource(SettingsPath(None))
            .insert_resource(AdapterOverride(AdapterProfile::named(
                "NVIDIA GeForce RTX 3080 Ti",
                0x10de,
                Some(12_288),
            )))
            .insert_resource(AutoQuality::default().with_confirm(true))
            .init_resource::<regia_render::QualityProbe>()
            .add_plugins((MinimalPlugins, SettingsPlugin, AutoQualityPlugin));
        app.update();
        assert!(app.world().resource::<AutoQuality>().is_probing());
        app.insert_resource(MenuQuality::default());
        app.update();
        assert!(!app.world().resource::<AutoQuality>().is_probing());
        assert!(!app.world().resource::<regia_render::QualityProbe>().is_active());
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::High
        );
    }
    #[test]
    fn live_menu_policy_discards_an_older_monitor_size_probe_retry() {
        let mut app = app();
        app.world_mut().resource_mut::<AutoQuality>().reprobe = Some(QualityTier::High);
        app.update();
        assert!(!app.world().resource::<AutoQuality>().reprobe_pending());
        assert!(!app.world().resource::<AutoQuality>().is_probing());
        assert!(!app.world().resource::<regia_render::QualityProbe>().is_active());
    }
    #[test]
    fn the_existing_redetect_api_restarts_menu_sampling_from_native_scale() {
        let mut app = app();
        {
            let mut menu = app.world_mut().resource_mut::<MenuQuality>();
            menu.phase = MenuQualityPhase::Menu;
            menu.scene_ready = true;
        }
        for _ in 0..240 {
            app.update();
        }
        assert_eq!(app.world().resource::<MenuQuality>().windows_done(), 4);
        assert!(
            app.world()
                .resource::<GameSettings>()
                .graphics
                .render_scale
                .is_some_and(|s| s < 1.0)
        );
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(10)));
        app.world_mut().resource_mut::<AutoQuality>().request_redetect();
        app.update();
        assert!(app.world().resource::<MenuQuality>().is_benching());
        assert_eq!(app.world().resource::<MenuQuality>().windows_done(), 0);
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::High
        );
        assert_eq!(app.world().resource::<GameSettings>().graphics.render_scale, None);
        assert_eq!(
            app.world()
                .resource::<regia_render::RenderSettings>()
                .profile
                .render_scale,
            QualityTier::High.profile().render_scale
        );
    }
    #[test]
    fn unpresented_match_frames_neither_measure_slow_cost_nor_consume_pending_steps() {
        let mut app = app();
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Match;
        for _ in 0..120 {
            app.update();
        }
        assert_eq!(app.world().resource::<MenuQuality>().pending_match_tier(), None);
        app.world_mut().resource_mut::<MenuQuality>().scene_ready = true;
        for _ in 0..120 {
            app.update();
        }
        assert_eq!(
            app.world().resource::<MenuQuality>().pending_match_tier(),
            Some(QualityTier::Medium)
        );
        app.world_mut().resource_mut::<MenuQuality>().scene_ready = false;
        for _ in 0..240 {
            app.update();
        }
        assert_eq!(
            app.world().resource::<MenuQuality>().pending_match_tier(),
            Some(QualityTier::Medium)
        );
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::High
        );
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Inactive;
        app.update();
        assert_eq!(
            app.world().resource::<GameSettings>().graphics.preset,
            GraphicsPreset::Medium
        );
    }
    #[test]
    fn a_fast_followup_menu_does_not_claim_the_governors_reduction_as_its_own() {
        let mut app = app();
        {
            let mut menu = app.world_mut().resource_mut::<MenuQuality>();
            menu.phase = MenuQualityPhase::Match;
            menu.scene_ready = true;
        }
        for _ in 0..120 {
            app.update();
        }
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Inactive;
        app.update();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(10)));
        app.world_mut().resource_mut::<MenuQuality>().phase = MenuQualityPhase::Menu;
        for _ in 0..2040 {
            app.update();
        }
        assert_eq!(app.world().resource::<MenuQuality>().windows_done(), 4);
        let detected = app
            .world()
            .resource::<GameSettings>()
            .graphics
            .detected
            .as_ref()
            .expect("detected");
        assert!(detected.reason.contains("match governor"));
        assert!(!detected.probe.as_ref().expect("menu result").stepped_down);
    }
}
