// SPDX-License-Identifier: MPL-2.0
//! With the `openxr-loader` feature on and the dynamic loader library missing, Auto
//! and OpenXr start Off with `xr_no_loader` and never open a hardware session
//! (spec 58 § 2.2 rule 5, § 2.3 step 1). The message is the loader's own text.
//! The feature-off build keeps `xr_no_loader` with the binding-is-not-built sentence
//! (`tests/no_loader.rs`).
//!
//! A host that has the loader library but no active runtime (no `active_runtime.json`) cannot show
//! the missing-loader case. There the same two tests assert its twin, found by `loader_probe`:
//! `xr_no_runtime` with the "no OpenXR runtime is active" text, app state Off and no session
//! (spec 58 § 5.3). Every other assertion is the same on both hosts.
#![cfg(feature = "openxr-loader")]

mod loader_probe;

use loader_probe::LoaderHost;
use regia_app::prelude::*;
use regia_platform::xr::XrRuntime;
use regia_xr::{
    OptionValue, XrActionStates, XrAppState, XrBackendKind, XrConfig, XrPlugin, XrSession, XrState,
    set_option,
};

const LOADER_KINDS: [XrBackendKind; 2] = [XrBackendKind::Auto, XrBackendKind::OpenXr];

fn app_with(config: XrConfig) -> App {
    let mut app = App::new();
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins(XrPlugin::new(config));
    app
}

fn loader_app(kind: XrBackendKind) -> App {
    app_with(XrConfig {
        backend: kind,
        retry_frames: 3,
        ..XrConfig::default()
    })
}

fn state(app: &App) -> &XrState {
    app.world().resource::<XrState>()
}

fn exits(app: &mut App) -> Vec<AppExit> {
    let messages = app.world_mut().resource_mut::<Messages<AppExit>>();
    let mut cursor = messages.get_cursor();
    cursor.read(&messages).cloned().collect()
}

/// The code this host must answer with, or `None` (printed) when the host has a working runtime.
fn host_code() -> Option<(LoaderHost, &'static str)> {
    let host = loader_probe::probe();
    match host.expected_code() {
        Ok(code) => Some((host, code)),
        Err(reason) => {
            eprintln!("openxr_loader_absent: skipped: {reason}");
            None
        }
    }
}

fn assert_no_hardware_session(app: &App, kind: XrBackendKind, when: &str, host: &LoaderHost) {
    let st = state(app);
    assert_eq!(st.app, XrAppState::Off, "{kind:?} {when}: app state");
    assert_eq!(st.backend_kind, kind, "{kind:?} {when}: configured backend kept");
    assert_eq!(st.backend, "none", "{kind:?} {when}: no backend opened");
    assert_eq!(st.runtime, None, "{kind:?} {when}: no runtime name");
    assert_eq!(st.system, None, "{kind:?} {when}: no headset name");
    assert_eq!(st.sessions_created, 0, "{kind:?} {when}: no session created");
    assert_eq!(
        st.retry_in, None,
        "{kind:?} {when}: a missing runtime is not retried"
    );
    assert_eq!(st.refresh_hz, 0.0, "{kind:?} {when}: no display rate");
    assert!(
        st.extensions_enabled.is_empty(),
        "{kind:?} {when}: no instance extensions"
    );
    assert_eq!(st.play_area, None, "{kind:?} {when}: no stage bounds");
    assert_eq!(st.stats, Default::default(), "{kind:?} {when}: no frames");
    let (code, message) = st.last_error.clone().expect("reason recorded");
    match host {
        LoaderHost::NoRuntime => {
            assert_eq!(
                code, "xr_no_runtime",
                "{kind:?} {when}: spec 58 § 5.3, the loader is present (probe), reason was {message:?}"
            );
            assert!(
                message.contains("no OpenXR runtime is active"),
                "{kind:?} {when}: the loader ran and found no active runtime: {message:?}"
            );
            assert!(
                !message.contains("dynamic library") && !message.contains("failed loading"),
                "{kind:?} {when}: the loader library was loaded: {message:?}"
            );
        }
        _ => {
            assert_eq!(
                code, "xr_no_loader",
                "{kind:?} {when}: spec 58 § 2.3 step 1, reason was {message:?}"
            );
            assert!(
                message.contains("dynamic library") || message.contains("failed loading"),
                "{kind:?} {when}: the loader library was not loaded: {message:?}"
            );
            assert!(
                !message.contains("no OpenXR runtime is installed"),
                "{kind:?} {when}: the runtime was not checked: {message:?}"
            );
            assert!(
                message.contains("runs without XR"),
                "{kind:?} {when}: {message:?}"
            );
        }
    }
    assert!(
        !message.contains("binding is not built"),
        "{kind:?} {when}: a built loader must not blame the build: {message:?}"
    );
    assert!(
        !app.world().contains_resource::<XrRuntime>(),
        "{kind:?} {when}: no runtime resource"
    );
    assert_eq!(
        regia_xr::option_value(app.world(), "enabled").ok(),
        Some(OptionValue::Bool(false)),
        "{kind:?} {when}: enabled is false"
    );
}

#[test]
fn openxr_loader_absent_reports_xr_no_loader() {
    let Some((host, expected)) = host_code() else {
        return;
    };
    for kind in LOADER_KINDS {
        let mut app = loader_app(kind);
        assert_no_hardware_session(&app, kind, "after build", &host);
        app.update();
        assert_no_hardware_session(&app, kind, "after one frame", &host);
        assert!(exits(&mut app).is_empty(), "{kind:?}: the game keeps running");
        for _ in 0..40 {
            app.update();
        }
        assert_no_hardware_session(&app, kind, "after 40 frames", &host);
        let actions = app.world().resource::<XrActionStates>();
        assert!(actions.iter().all(|(_, active, _)| !active));
        let err = set_option(app.world_mut(), "enabled", &OptionValue::Bool(true))
            .expect_err("no runtime: enabling cannot succeed");
        assert_eq!(err.code(), expected, "{kind:?}: probe found {host:?}");
        assert_no_hardware_session(&app, kind, "after enabled=true", &host);
    }
}

#[test]
fn required_openxr_without_a_runtime_exits_without_a_session() {
    let Some((host, expected)) = host_code() else {
        return;
    };
    for kind in LOADER_KINDS {
        let mut app = app_with(XrConfig {
            backend: kind,
            required: true,
            ..XrConfig::default()
        });
        let exit = exits(&mut app);
        assert_eq!(exit.len(), 1, "{kind:?}");
        assert!(matches!(exit[0], AppExit::Error(_)), "{kind:?}: {:?}", exit[0]);
        assert_eq!(state(&app).app, XrAppState::Off);
        assert_eq!(state(&app).sessions_created, 0);
        assert!(!app.world().contains_resource::<XrRuntime>());
        let (code, _) = state(&app).last_error.clone().expect("reason");
        assert_eq!(code, expected, "{kind:?}: probe found {host:?}");
        assert_eq!(app.world().resource::<XrSession>().tick(), 0);
    }
}
