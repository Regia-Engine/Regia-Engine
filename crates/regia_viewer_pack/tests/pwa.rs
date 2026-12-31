// SPDX-License-Identifier: MPL-2.0
//! Static PWA deployment contracts; browser behavior lives in regia_web's harness.
#![cfg(feature = "cook")]

use regia_viewer_pack::{
    cook::{self, CookOptions},
    standin,
};
use std::path::PathBuf;

#[path = "../../regia_test_utils/src/temp.rs"]
pub mod regia_test_utils;

fn fixture() -> (PathBuf, PathBuf, PathBuf) {
    let root = regia_test_utils::unique_temp_dir("viewer-pwa");
    let set = standin::write(&root.join("input")).expect("standin");
    let out = root.join("app");
    cook::pack(
        &set.kit_dir,
        &set.recipes[0],
        &out,
        &CookOptions {
            option_graph: Some(set.option_graphs[0].clone()),
            materials: Some(set.library),
            ..CookOptions::default()
        },
    )
    .expect("pack");
    let player = root.join("player");
    std::fs::create_dir_all(&player).expect("player dir");
    std::fs::write(player.join("regia_web.js"), b"export default async function(){};").expect("glue");
    std::fs::write(player.join("regia_web_bg.wasm"), b"\0asm\x01\0\0\0").expect("wasm");
    (root, out, player)
}

#[test]
fn viewer_pwa_manifest_validity() {
    let (root, out, player) = fixture();
    let product_manifest = std::fs::read(out.join("manifest.json")).expect("original product manifest");
    regia_viewer_pack::pwa::write(&out, &player, None).expect("PWA");
    assert_eq!(
        std::fs::read(out.join("manifest.json")).expect("product manifest after PWA"),
        product_manifest
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("manifest.webmanifest")).expect("manifest"))
            .expect("JSON");
    assert_eq!(manifest["display"], "standalone");
    for icon in manifest["icons"].as_array().expect("icons") {
        assert!(out.join(icon["src"].as_str().expect("src")).is_file());
    }
    for file in [
        "index.html",
        "sw.js",
        "startup-error.html",
        "regia_web.js",
        "regia_web_bg.wasm",
    ] {
        assert!(out.join(file).is_file(), "{file}");
    }
    assert!(
        regia_viewer_pack::read_dir(&out).is_ok(),
        "the frozen product package is unchanged"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_pwa_new_hash_changes_worker_and_is_repeatable() {
    let (root, out, player) = fixture();
    regia_viewer_pack::pwa::write(&out, &player, None).expect("PWA");
    let first = std::fs::read(out.join("sw.js")).expect("worker");
    regia_viewer_pack::pwa::write(&out, &player, None).expect("repeat");
    assert_eq!(first, std::fs::read(out.join("sw.js")).expect("same worker"));
    std::fs::write(player.join("regia_web.js"), b"// new glue").expect("edit");
    regia_viewer_pack::pwa::write(&out, &player, None).expect("update");
    assert_ne!(first, std::fs::read(out.join("sw.js")).expect("new worker"));
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_pwa_missing_input_keeps_the_previous_worker() {
    let (root, out, player) = fixture();
    regia_viewer_pack::pwa::write(&out, &player, None).expect("initial PWA");
    let old = std::fs::read(out.join("sw.js")).expect("old worker");
    std::fs::remove_file(player.join("regia_web_bg.wasm")).expect("missing input");
    assert_eq!(
        regia_viewer_pack::pwa::write(&out, &player, None)
            .expect_err("refused")
            .code,
        "pack_io"
    );
    assert_eq!(
        old,
        std::fs::read(out.join("sw.js")).expect("previous worker stays")
    );
    assert!(regia_viewer_pack::read_dir(&out).is_ok());
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// The bytes of the files a republish must not tear.
fn deployed(out: &std::path::Path) -> Vec<(&'static str, Vec<u8>)> {
    ["index.html", "regia_web.js", "regia_web_bg.wasm", "sw.js"]
        .into_iter()
        .map(|file| (file, std::fs::read(out.join(file)).expect(file)))
        .collect()
}

/// No file whose name marks a staged or displaced copy is left in `out`.
fn assert_no_leftovers(out: &std::path::Path) {
    for entry in std::fs::read_dir(out).expect("out").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".pwa-"), "leftover {name}");
    }
}

#[test]
fn viewer_pwa_failed_write_keeps_the_previous_deployment() {
    let (root, out, player) = fixture();
    regia_viewer_pack::pwa::write(&out, &player, None).expect("initial PWA");
    let before = deployed(&out);
    std::fs::write(player.join("regia_web.js"), b"// new glue").expect("new glue");
    std::fs::write(player.join("regia_web_bg.wasm"), b"\0asm\x01\0\0\0new").expect("new wasm");
    // `studio/env.renv` is written after `index.html` and the player files; a plain file named
    // `studio` makes its directory, and so the publish, fail there.
    let studio = root.join("studio-input");
    std::fs::create_dir_all(&studio).expect("studio input");
    std::fs::write(studio.join("env.renv"), b"studio").expect("studio env");
    std::fs::write(out.join("studio"), b"not a directory").expect("obstacle");
    assert_eq!(
        regia_viewer_pack::pwa::write(&out, &player, Some(&studio))
            .expect_err("refused")
            .code,
        "pack_io"
    );
    assert_eq!(
        deployed(&out),
        before,
        "no file of the previous deployment changed"
    );
    assert_no_leftovers(&out);
    assert!(regia_viewer_pack::read_dir(&out).is_ok());
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_pwa_failed_rename_restores_the_replaced_files() {
    let (root, out, player) = fixture();
    regia_viewer_pack::pwa::write(&out, &player, None).expect("initial PWA");
    let before = deployed(&out);
    std::fs::write(player.join("regia_web.js"), b"// new glue").expect("new glue");
    // Every file stages, then the rename onto `startup-error.html` (after `index.html` and the
    // player files) fails because a directory holds that name.
    std::fs::remove_file(out.join("startup-error.html")).expect("fallback page");
    std::fs::create_dir_all(out.join("startup-error.html").join("keep")).expect("obstacle");
    assert_eq!(
        regia_viewer_pack::pwa::write(&out, &player, None)
            .expect_err("refused")
            .code,
        "pack_io"
    );
    assert_eq!(
        deployed(&out),
        before,
        "the files renamed before the failure are restored"
    );
    assert_no_leftovers(&out);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn viewer_pwa_shell_uses_the_player_error_code() {
    let (root, out, player) = fixture();
    regia_viewer_pack::pwa::write(&out, &player, None).expect("PWA");
    let shell = std::fs::read_to_string(out.join("index.html")).expect("shell");
    let start = shell.find("const categories=").expect("categories table") + "const categories=".len();
    let end = start + shell[start..].find(";\n").expect("table end");
    let categories: serde_json::Value = serde_json::from_str(&shell[start..end]).expect("JSON table");
    assert_eq!(
        categories["package_version_unsupported"],
        "package-version-unsupported"
    );
    assert_eq!(categories["render_failed"], "render-failed");
    for (code, category) in regia_viewer_pack::STARTUP_CATEGORIES {
        assert_eq!(categories[*code], *category, "{code}");
    }
    let messages = regia_viewer_pack::STARTUP_MESSAGES;
    for category in categories.as_object().expect("object").values() {
        let key = format!("viewer-startup-{} = ", category.as_str().expect("category"));
        assert!(messages.contains(&key), "{key} has text");
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// The player files and the studio have a size limit, checked before they are read. The files are sparse.
#[test]
fn viewer_pwa_refuses_oversized_inputs() {
    let (root, out, player) = fixture();
    let studio = root.join("studio-input");
    std::fs::create_dir_all(&studio).expect("studio input");
    std::fs::write(studio.join("env.renv"), b"studio").expect("studio env");
    let player_limit = 256 << 20;
    for (file, limit) in [
        (player.join("regia_web.js"), player_limit),
        (player.join("regia_web_bg.wasm"), player_limit),
        (studio.join("env.renv"), regia_viewer_pack::MAX_FILE_BYTES),
    ] {
        let kept = std::fs::read(&file).expect("input");
        std::fs::File::create(&file)
            .and_then(|f| f.set_len(limit + 1))
            .expect("sparse file");
        assert_eq!(
            regia_viewer_pack::pwa::write(&out, &player, Some(&studio))
                .map_err(|e| e.code)
                .err(),
            Some("pack_too_large"),
            "{}",
            file.display()
        );
        assert!(!out.join("index.html").exists(), "nothing was written");
        std::fs::write(&file, kept).expect("restore");
    }
    regia_viewer_pack::pwa::write(&out, &player, Some(&studio)).expect("inputs inside the limit");
    std::fs::remove_dir_all(root).expect("cleanup");
}
