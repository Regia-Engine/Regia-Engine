// SPDX-License-Identifier: MPL-2.0
//! `web_agent_shipping_has_no_bridge` (spec 141 W09): the shipping audit refuses a package that
//! carries the facade's export, its marker strings, a token parameter or the bridge loader, and a
//! development package must say so explicitly. This test proves the audit on constructed modules
//! and on this crate's manifest; the audit of an actual shipping package built by the web packager
//! is that change's integration step (and `tests/web_agent_browser.rs` audits the built probe modules
//! under `browser-tests`).

use regia_web_bridge::audit::{
    BRIDGE_MARKERS, FACADE_EXPORT_PREFIX, PackageProfile, audit_package, wasm_exports_and_blobs,
};

fn leb(mut n: usize, out: &mut Vec<u8>) {
    loop {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn section(id: u8, payload: &[u8], out: &mut Vec<u8>) {
    out.push(id);
    leb(payload.len(), out);
    out.extend_from_slice(payload);
}

/// A minimal module: exports (all as function 0, which the audit does not validate) and one
/// passive data segment.
fn module(exports: &[&str], data: &[u8]) -> Vec<u8> {
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    let mut ex = Vec::new();
    leb(exports.len(), &mut ex);
    for name in exports {
        leb(name.len(), &mut ex);
        ex.extend_from_slice(name.as_bytes());
        ex.push(0x00); // func
        leb(0, &mut ex);
    }
    section(7, &ex, &mut m);
    let mut ds = Vec::new();
    leb(1, &mut ds);
    ds.push(0x01); // passive segment
    leb(data.len(), &mut ds);
    ds.extend_from_slice(data);
    section(11, &ds, &mut m);
    // A custom "name" section like a debug build keeps.
    let mut custom = Vec::new();
    leb(4, &mut custom);
    custom.extend_from_slice(b"name");
    section(0, &custom, &mut m);
    m
}

#[test]
fn web_agent_shipping_has_no_bridge() {
    let clean = module(
        &["memory", "__wbindgen_start", "regia_game_start"],
        b"arena\0hello",
    );
    let (exports, _) = wasm_exports_and_blobs(&clean).expect("parse");
    assert_eq!(exports, ["memory", "__wbindgen_start", "regia_game_start"]);
    let loader = b"import init from './game.js'; await init();".as_slice();
    let manifest = br#"{"package":"arena","files":[{"path":"game_bg.wasm","sha256":"5f0c"}]}"#.as_slice();
    assert!(
        audit_package(
            PackageProfile::Shipping,
            [
                ("game_bg.wasm", clean.as_slice()),
                ("loader.js", loader),
                ("manifest.json", manifest)
            ]
        )
        .is_empty(),
        "a clean shipping package passes"
    );

    // The facade's export alone fails it.
    let with_export = module(&["memory", "regia_web_bridge_installed"], b"arena");
    let findings = audit_package(
        PackageProfile::Shipping,
        [("game_bg.wasm", with_export.as_slice())],
    );
    assert!(
        findings
            .iter()
            .any(|f| f.what == "export:regia_web_bridge_installed"),
        "{findings:?}"
    );

    // Marker strings in data (the facade's global name, the bridge protocol) fail it.
    for marker in BRIDGE_MARKERS {
        let m = module(&["memory"], format!("xx{marker}yy").as_bytes());
        let findings = audit_package(PackageProfile::Shipping, [("game_bg.wasm", m.as_slice())]);
        assert!(
            findings.iter().any(|f| f.what == format!("marker:{marker}")),
            "{marker}: {findings:?}"
        );
    }

    // A loader or page that installs or passes a token fails it.
    let bad_loader =
        b"window.regiaAgent = {}; const u = new URL(location); u.searchParams.get('regia_bridge_token');"
            .as_slice();
    let findings = audit_package(PackageProfile::Shipping, [("loader.js", bad_loader)]);
    let whats: Vec<&str> = findings.iter().map(|f| f.what.as_str()).collect();
    assert_eq!(whats, ["marker:regiaAgent", "marker:regia_bridge_token"]);

    // A file that claims to be wasm but is not is a finding, not a pass.
    let findings = audit_package(
        PackageProfile::Shipping,
        [("game_bg.wasm", b"\0asm\x02\0\0\0".as_slice())],
    );
    assert_eq!(findings.len(), 1);
    assert!(findings[0].what.starts_with("malformed_wasm:"));
    let truncated = &clean[..clean.len() - 3];
    assert!(!audit_package(PackageProfile::Shipping, [("game_bg.wasm", truncated)]).is_empty());

    // A development package must be declared as such; it then carries the bridge legitimately.
    assert!(
        audit_package(
            PackageProfile::Development,
            [("game_bg.wasm", with_export.as_slice())]
        )
        .is_empty()
    );
    assert!(FACADE_EXPORT_PREFIX.ends_with('_'));
}

#[test]
fn the_facade_export_is_opt_in() {
    // The JavaScript export exists only behind `facade-js`, which no default feature enables.
    let manifest =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).expect("manifest");
    assert!(manifest.contains("facade-js = ["), "the feature exists");
    assert!(
        !manifest.contains("default ="),
        "no default features at all: {manifest}"
    );
}
