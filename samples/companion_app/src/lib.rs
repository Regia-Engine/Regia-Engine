// SPDX-License-Identifier: MIT-0
//! Regia Companion store app (`org.regiaengine.companion`, publisher Sphenisca Regia LLC; ADR-16863).
//!
//! Game-agnostic Android and iOS companion app built with Regia (`regia_quick` UI) and the
//! shared `regia_handoff` receiver (no fork):
//! - scans pairing QR codes via `regia_handoff::platform` (Google Code Scanner on Android without
//!   `CAMERA` permission; AVFoundation with typed-code + Bonjour fallback on iOS);
//! - receives sealed multi-gigabyte bundles over the LAN with chunk-level resume and SHA-256
//!   verification;
//! - maintains a local game catalog derived from verified `regia-bundle/1` manifests (display
//!   name, icon hash, package id);
//! - hands verified bundles to target Regia games (Android explicit `IMPORT_BUNDLE` intent with a
//!   `FileProvider` read grant; iOS `.regiabundle` share sheet for UTType `org.regiaengine.bundle`);
//! - deletes staged bundles only after import confirmation, collects zero data, and never uploads.

#![warn(missing_docs)]

#[cfg(feature = "agent")]
pub mod agent;
pub mod catalog;
pub mod error;
pub mod icons;
pub mod platform;
pub mod state;
pub mod ui;

use std::path::PathBuf;

use regia::prelude::*;
use regia::quick::QuickEngine;
use regia_quick::Quick;

use crate::state::CompanionCore;
use crate::ui::{CompanionUiState, handle_ui_input, render_companion_ui};

/// User-facing application name.
pub const APP_NAME: &str = "Regia Companion";

/// Reverse-DNS package / bundle identifier on Android and iOS (ADR-16863).
pub const APP_ID: &str = "org.regiaengine.companion";

/// Store publisher name.
pub const PUBLISHER: &str = "Sphenisca Regia LLC";

/// Semantic application version.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Startup configuration for [`CompanionPlugin`].
#[derive(Debug, Clone, Default)]
pub struct CompanionConfig {
    /// Override app data directory (`None` uses the platform app-private directory).
    pub data_dir: Option<PathBuf>,
    /// Override desktop test-sink directory (`None` uses `<data_dir>/desktop-sink`).
    pub desktop_sink_dir: Option<PathBuf>,
    /// Optional pairing URI to pull immediately on startup.
    pub initial_uri: Option<String>,
    /// Optional frame limit for automated smoke runs.
    pub exit_after_frames: Option<u64>,
}

/// ECS resource owning the live [`CompanionCore`] state machine (independent of the GPU surface so
/// transfers survive Android/iOS suspend and resume).
#[derive(Resource)]
pub struct CompanionResource {
    /// Core companion state machine.
    pub core: CompanionCore,
}

#[derive(Resource)]
struct StartupConfig(CompanionConfig);

#[derive(Resource, Default)]
struct FrameCounter(u64);

/// Main Regia [`Plugin`] for Regia Companion.
#[derive(Debug, Clone, Default)]
pub struct CompanionPlugin {
    /// Startup configuration.
    pub config: CompanionConfig,
}

impl CompanionPlugin {
    /// Creates a plugin with explicit startup configuration.
    #[must_use]
    pub fn with_config(config: CompanionConfig) -> Self {
        Self { config }
    }
}

impl Plugin for CompanionPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins(QuickEngine)
            .insert_resource(ClearColor([0.055, 0.067, 0.090, 1.0]))
            .insert_resource(StartupConfig(self.config.clone()))
            .insert_resource(CompanionUiState::new())
            .insert_resource(FrameCounter::default())
            .add_systems(Startup, setup_companion)
            .add_systems(
                Update,
                (sync_theme, poll_and_draw_companion, check_exit_after_frames).chain(),
            );

        #[cfg(feature = "agent")]
        agent::install(app);
    }
}

fn setup_companion(
    mut commands: Commands,
    cfg: Res<StartupConfig>,
    mut keep_screen: Option<ResMut<KeepScreenOn>>,
) {
    let data_dir = match &cfg.0.data_dir {
        Some(dir) => dir.clone(),
        None => match platform::default_data_dir() {
            Ok(dir) => dir,
            Err(err) => {
                error!(target: "companion_app", "failed to resolve data dir: {err}");
                std::env::temp_dir().join("regia-companion")
            }
        },
    };
    let forwarder = platform::default_forwarder(cfg.0.desktop_sink_dir.clone());
    let mut core = match CompanionCore::new(data_dir.clone(), forwarder) {
        Ok(core) => core,
        Err(err) => {
            error!(target: "companion_app", "failed to initialize companion core: {err}");
            let fallback = std::env::temp_dir().join("regia-companion-fallback");
            let _ = std::fs::create_dir_all(&fallback);
            match CompanionCore::new(
                fallback,
                platform::default_forwarder(cfg.0.desktop_sink_dir.clone()),
            ) {
                Ok(core) => core,
                Err(fallback_err) => {
                    error!(
                        target: "companion_app",
                        "companion fallback initialization failed: {fallback_err}"
                    );
                    return;
                }
            }
        }
    };
    if let Some(uri) = cfg.0.initial_uri.as_deref()
        && let Err(err) = core.start_receive_uri(uri, None)
    {
        warn!(target: "companion_app", "initial URI rejected: {err}");
    }
    if let Some(keep) = keep_screen.as_deref_mut() {
        keep.0 = true;
    }
    info!(
        target: "companion_app",
        app_id = APP_ID,
        version = APP_VERSION,
        data_dir = %data_dir.display(),
        "companion started"
    );
    commands.insert_resource(CompanionResource { core });
}

fn sync_theme(mut events: MessageReader<SystemThemeChanged>, mut ui: ResMut<CompanionUiState>) {
    for ev in events.read() {
        ui.dark_mode = ev.dark;
    }
}

fn poll_and_draw_companion(
    q: Quick,
    mut companion: Option<ResMut<CompanionResource>>,
    mut ui: ResMut<CompanionUiState>,
    safe_area: Option<Res<SafeArea>>,
    clipboard: Option<Res<Clipboard>>,
    mut typed_events: MessageReader<TextTyped>,
    mut keep_screen: Option<ResMut<KeepScreenOn>>,
) {
    let Some(companion) = companion.as_mut() else {
        return;
    };
    let typed: Vec<String> = typed_events.read().map(|e| e.text.clone()).collect();
    handle_ui_input(&q, &ui, &mut companion.core, clipboard.as_deref(), &typed);
    companion.core.poll();

    if let Some(keep) = keep_screen.as_deref_mut() {
        keep.0 = companion.core.transfer().active;
    }

    let safe = safe_area.map_or(SafeArea::default(), |s| *s);
    let draw = q.draw();
    render_companion_ui(
        &draw,
        q.window_size(),
        safe,
        q.scale_factor(),
        &companion.core,
        &mut ui,
    );
}

fn check_exit_after_frames(
    cfg: Res<StartupConfig>,
    mut counter: ResMut<FrameCounter>,
    mut exit: MessageWriter<AppExit>,
) {
    counter.0 = counter.0.saturating_add(1);
    if let Some(limit) = cfg.0.exit_after_frames
        && counter.0 >= limit
    {
        exit.write(AppExit::Success);
    }
}
