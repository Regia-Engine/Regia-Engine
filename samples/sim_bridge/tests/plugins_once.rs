// SPDX-License-Identifier: MIT-0
//! The sample registers each plugin once (owed-runs row v08-po-sim-bridge-audio-twice).
//!
//! `regia::run_with` adds `DefaultPlugins` (which include `regia_audio::AudioPlugin`) before the
//! game's plugin, and the sample's plugin added `AudioPlugin` again: the app skipped the second and
//! logged `plugin regia_audio::plugin::AudioPlugin added twice; ignoring the second`, one of the
//! soak's warnings against its budget. The app keeps no public count of skipped duplicates, so this
//! test watches the one event that reports a skip (target `regia_app`, level WARN) through a scoped
//! subscriber while the plugins build, in the order `run_with` builds them.

use std::sync::{Arc, Mutex};

use regia::prelude::*;
use regia_audio::prelude::AudioSettings;
use regia_framework::settings::SettingsPath;
use sim_bridge::SimBridgeSample;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// Collects the messages of WARN events from `regia_app` (where the duplicate-plugin skip is
/// reported); every other event and all spans are ignored.
#[derive(Clone, Default)]
struct AppWarnings(Arc<Mutex<Vec<String>>>);

/// Reads an event's `message` field.
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for AppWarnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "regia_app" && *metadata.level() == Level::WARN
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        if let Ok(mut warnings) = self.0.lock() {
            warnings.push(message.0);
        }
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[test]
fn the_sample_adds_no_plugin_the_default_set_already_has() {
    let warnings = AppWarnings::default();
    let app = tracing::subscriber::with_default(warnings.clone(), || {
        let mut app = App::new();
        app.insert_resource(AudioSettings {
            headless: true,
            ..Default::default()
        });
        app.insert_resource(SettingsPath(None));
        // What `DefaultPlugins` registers that the sample also needs, in `run_with`'s order: the
        // engine set first, then the game plugin.
        app.add_plugins((
            MinimalPlugins,
            regia_render::RenderPlugin { headless: true },
            regia_audio::AudioPlugin,
        ));
        app.add_plugins(SimBridgeSample);
        app
    });
    let warnings = warnings.0.lock().map(|w| w.clone()).unwrap_or_default();
    let duplicates: Vec<&String> = warnings.iter().filter(|m| m.contains("added twice")).collect();
    assert!(
        duplicates.is_empty(),
        "the sample re-added a plugin the engine set already has: {duplicates:?}"
    );
    assert!(app.has_plugin(std::any::type_name::<regia_audio::AudioPlugin>()));
}

/// A host without the engine set (the sample's own tests, the bench) still gets audio from the
/// sample.
#[test]
fn a_bare_host_still_gets_audio_from_the_sample() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.insert_resource(SettingsPath(None));
    app.add_plugins((
        MinimalPlugins,
        regia_render::RenderPlugin { headless: true },
        SimBridgeSample,
    ));
    assert!(app.has_plugin(std::any::type_name::<regia_audio::AudioPlugin>()));
}
