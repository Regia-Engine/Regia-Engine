// SPDX-License-Identifier: MPL-2.0
//! `regia`'s `crash` feature alone gives a game a working `https://` crash endpoint (ADR-14452):
//! the facade turns on `regia_crash/tls`, so an https upload goes through the TLS client instead of
//! being refused with `TlsUnavailable`.

use std::time::Duration;

use regia::crash::transport::{TransportError, TransportTimeouts, post};

/// Port 1 on loopback has no listener, so the TLS client fails at connect without any network
/// access; the point is which path answers, not whether the upload succeeds.
#[test]
fn https_through_the_facade_reaches_the_tls_client() {
    let timeouts = TransportTimeouts {
        connect: Duration::from_secs(2),
        read: Duration::from_secs(2),
        write: Duration::from_secs(2),
    };
    let result = post("https://127.0.0.1:1/crash", b"body", "text/plain", None, timeouts);
    assert!(
        !matches!(result, Err(TransportError::TlsUnavailable { .. })),
        "the `crash` feature must bring the https transport: {result:?}"
    );
    assert!(
        matches!(result, Err(TransportError::Request { .. })),
        "an https upload to a closed loopback port fails in the TLS client: {result:?}"
    );
}

/// The facade forwards `crash` and `steamworks` into the umbrella, and the umbrella still turns on
/// `regia_crash/tls` and `regia_steam/steamworks`, so each integration is one feature in a game's
/// `Cargo.toml`.
#[test]
fn facade_features_forward_the_integrations() {
    let facade = include_str!("../Cargo.toml");
    let internal = include_str!("../../regia_internal/Cargo.toml");
    let crash = feature_members(facade, "crash");
    assert!(crash.contains(&"regia_internal?/crash".to_owned()), "{crash:?}");
    assert!(crash.contains(&"regia_dylib?/crash".to_owned()), "{crash:?}");
    let crash_internal = feature_members(internal, "crash");
    assert!(
        crash_internal.contains(&"dep:regia_crash".to_owned()),
        "{crash_internal:?}"
    );
    assert!(
        crash_internal.contains(&"regia_crash/tls".to_owned()),
        "{crash_internal:?}"
    );
    let steamworks = feature_members(facade, "steamworks");
    assert!(steamworks.contains(&"steam".to_owned()), "{steamworks:?}");
    assert!(
        steamworks.contains(&"regia_internal?/steamworks".to_owned()),
        "{steamworks:?}"
    );
    assert!(
        steamworks.contains(&"regia_dylib?/steamworks".to_owned()),
        "{steamworks:?}"
    );
    let steamworks_internal = feature_members(internal, "steamworks");
    assert!(
        steamworks_internal.contains(&"regia_steam/steamworks".to_owned()),
        "{steamworks_internal:?}"
    );
}

/// Every umbrella feature is named on the facade as both optional forwards, so a static build
/// and a hot-reload build enable the same umbrella features. `link-static` and `hot-reload`
/// exist only on the facade.
#[test]
fn facade_forwards_every_umbrella_feature() {
    let facade = include_str!("../Cargo.toml");
    let internal = include_str!("../../regia_internal/Cargo.toml");
    let mut saw_umbrella = false;
    for name in feature_names(internal) {
        if name == "default" {
            continue;
        }
        saw_umbrella = true;
        let members = feature_members(facade, &name);
        let internal_forward = format!("regia_internal?/{name}");
        let dylib_forward = format!("regia_dylib?/{name}");
        assert!(
            members.iter().any(|member| member == &internal_forward),
            "facade feature `{name}` does not forward {internal_forward}: {members:?}"
        );
        assert!(
            members.iter().any(|member| member == &dylib_forward),
            "facade feature `{name}` does not forward {dylib_forward}: {members:?}"
        );
    }
    assert!(saw_umbrella, "regia_internal features were not parsed");
}

/// The quoted members of `name = [ ... ]` in the manifest's `[features]` table (one array, which
/// may span lines); empty when the feature is absent.
fn feature_members(manifest: &str, name: &str) -> Vec<String> {
    let Some(features) = manifest.split("\n[features]\n").nth(1) else {
        return Vec::new();
    };
    let features = features.split("\n[").next().unwrap_or(features);
    let prefix = format!("{name} = [");
    let Some(start) = features.lines().position(|line| line.starts_with(&prefix)) else {
        return Vec::new();
    };
    let mut array = String::new();
    for line in features.lines().skip(start) {
        array.push_str(line);
        if line.contains(']') {
            break;
        }
    }
    array.split('"').skip(1).step_by(2).map(str::to_owned).collect()
}

/// Feature names in the manifest's `[features]` table. Continuation lines of a multi-line
/// array have no `=` and are skipped.
fn feature_names(manifest: &str) -> Vec<String> {
    let Some(features) = manifest.split("\n[features]\n").nth(1) else {
        return Vec::new();
    };
    let features = features.split("\n[").next().unwrap_or(features);
    let mut names = Vec::new();
    for line in features.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, _)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.contains(' ') {
            continue;
        }
        names.push(name.to_owned());
    }
    names
}
