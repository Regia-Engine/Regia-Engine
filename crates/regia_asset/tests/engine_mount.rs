// SPDX-License-Identifier: MPL-2.0
//! The read-only `engine://` mount through the crate's public API (ADR-10497): the root lists the
//! engine roots only, and a save, rename or delete of an engine path is refused with
//! `asset_engine_readonly`.

use regia_asset::engine_mount::{
    ENGINE_READONLY_CODE, ENGINE_ROOT, EngineEntryKind, EngineMount, WriteOp, check_all_writable,
    check_writable,
};
use regia_asset::engine_source::EngineAssets;

#[test]
fn the_engine_root_lists_engine_roots_and_refuses_writes() {
    let mut engine = EngineAssets::default();
    engine
        .insert("engine://net/profiles/default.netprofile.ron", "NetProfile()")
        .expect("valid path");
    engine.insert("engine://ui/theme.ron", "()").expect("valid path");
    let mount = EngineMount::new(&engine);

    let roots = mount.list(ENGINE_ROOT).expect("the root lists");
    assert_eq!(
        roots
            .iter()
            .map(|e| (e.path.as_str(), e.kind))
            .collect::<Vec<_>>(),
        [
            ("engine://net", EngineEntryKind::Folder),
            ("engine://ui", EngineEntryKind::Folder)
        ]
    );
    assert!(
        roots
            .iter()
            .all(|e| check_writable(WriteOp::Save, &e.path).is_err()),
        "no writable project path is listed: {roots:?}"
    );
    assert!(
        mount.list("assets").is_err(),
        "a project folder is not an engine folder"
    );

    let file = "engine://net/profiles/default.netprofile.ron";
    for refused in [
        mount.save(file, b"x").expect_err("save"),
        mount
            .rename(file, "assets/default.netprofile.ron")
            .expect_err("rename"),
        mount.delete(file).expect_err("delete"),
        check_writable(WriteOp::Save, file).expect_err("save guard"),
        check_all_writable(WriteOp::Rename, ["assets/a.ron", file]).expect_err("rename guard"),
        check_writable(WriteOp::Delete, file).expect_err("delete guard"),
    ] {
        assert_eq!(refused.code(), ENGINE_READONLY_CODE);
        assert_eq!(refused.code(), "asset_engine_readonly");
    }
    assert!(check_writable(WriteOp::Delete, "assets/props/rock.glb").is_ok());
}
