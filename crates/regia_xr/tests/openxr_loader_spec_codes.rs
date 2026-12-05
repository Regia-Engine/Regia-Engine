// SPDX-License-Identifier: MPL-2.0
//! Spec 58 § 2.3 step 1, desktop, feature `openxr-loader`: if the dynamic
//! loader library is not present, Auto and OpenXr stay `Off` with
//! `xr_no_loader`. `xr_runtime_missing` is not a spec 58 § 5.3 code.
//! Fails while a failed `Entry::load` is reported as `XrError::RuntimeMissing`
//! (ADR-10451).
//!
//! On a host with the loader library and no active runtime, `Entry::load` succeeds and the
//! loader answers `ERROR_RUNTIME_UNAVAILABLE`: the twin is `xr_no_runtime` (spec 58 § 5.3), found
//! by `loader_probe`. `xr_runtime_missing` is refused on both hosts.
#![cfg(all(feature = "openxr-loader", not(target_os = "android")))]

mod loader_probe;

use loader_probe::LoaderHost;
use regia_app::prelude::*;
use regia_platform::xr::XrRuntime;
use regia_xr::{XrAppState, XrBackendKind, XrConfig, XrPlugin, XrState};

fn app_for(kind: XrBackendKind) -> App {
    let mut app = App::new();
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins(XrPlugin::new(XrConfig {
        backend: kind,
        ..XrConfig::default()
    }));
    app
}

#[test]
fn missing_loader_library_stays_xr_no_loader() {
    let host = loader_probe::probe();
    let expected = match host.expected_code() {
        Ok(code) => code,
        Err(reason) => {
            eprintln!("openxr_loader_spec_codes: skipped: {reason}");
            return;
        }
    };
    for kind in [XrBackendKind::Auto, XrBackendKind::OpenXr] {
        let app = app_for(kind);
        let st = app.world().resource::<XrState>();
        assert_eq!(st.app, XrAppState::Off, "{kind:?}");
        assert_eq!(st.sessions_created, 0, "{kind:?}");
        assert!(
            !app.world().contains_resource::<XrRuntime>(),
            "{kind:?}: no runtime resource"
        );
        let (code, message) = st.last_error.clone().expect("a reason is recorded");
        assert_ne!(code, "xr_runtime_missing", "{kind:?}: not a spec 58 § 5.3 code");
        if host == LoaderHost::NoRuntime {
            assert_eq!(
                code, expected,
                "{kind:?}: spec 58 § 5.3, the loader is present (probe), message {message}"
            );
            assert!(
                message.contains("no OpenXR runtime is active"),
                "{kind:?}: the loader ran and found no active runtime: {message}"
            );
        } else {
            assert!(
                message.contains("dynamic library") || message.contains("failed loading"),
                "{kind:?}: this host did not fail in Entry::load ({code}: {message})"
            );
            assert_eq!(
                code, expected,
                "{kind:?}: spec 58 § 2.3 step 1, message {message}"
            );
            assert!(
                !message.contains("no OpenXR runtime is installed"),
                "{kind:?}: the loader library was not loaded, so the runtime was not checked: {message}"
            );
        }
        assert!(
            !message.contains("binding is not built"),
            "{kind:?}: the feature is on: {message}"
        );
    }
}
