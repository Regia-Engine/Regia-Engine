// SPDX-License-Identifier: MPL-2.0
//! The media catalog through the dispatcher (ADR-16868): list missing media, relink it, and the
//! refusals.

use regia_agent::protocol::RpcError;
use regia_agent::{AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} answers at once"),
    }
}

fn code(result: Result<Value, RpcError>) -> (String, Option<String>) {
    let data = result.expect_err("refused").data.expect("error data");
    let text = |key: &str| data[key].as_str().map(str::to_string);
    (text("code").expect("code"), text("path_reason"))
}

fn project(tag: &str) -> (std::path::PathBuf, World) {
    let root = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(root.join("assets/new")).expect("assets");
    let mut world = World::new();
    world.insert_resource(AgentSettings {
        project_dir: Some(root.clone()),
    });
    (root, world)
}

#[test]
fn an_agent_lists_missing_media_and_relinks_it() {
    let (root, mut world) = project("agent-media");
    std::fs::write(root.join("assets/rock.png"), b"the rock").expect("rock");
    std::fs::write(root.join("assets/lost.png"), b"the lost").expect("lost");
    std::fs::write(
        root.join("assets/one.scene.ron"),
        "(texture: \"assets/rock.png\")\n",
    )
    .expect("scene");
    let scan = call(&mut world, "assets.media_scan", json!({})).expect("scan");
    assert_eq!(scan["folders"], json!(["assets"]));
    assert_eq!(scan["scan"]["counts"]["added"], 2);

    std::fs::rename(root.join("assets/rock.png"), root.join("assets/new/stone.png")).expect("move");
    std::fs::remove_file(root.join("assets/lost.png")).expect("remove");
    call(&mut world, "assets.media_scan", json!({})).expect("scan");
    let list = call(&mut world, "assets.media_list", json!({})).expect("list");
    assert_eq!(list["count"], 3);
    assert_eq!(list["missing"], 2);
    assert_eq!(list["media"][0]["path"], "assets/lost.png");
    assert_eq!(list["media"][0]["matches"], json!([]));
    assert_eq!(list["media"][1]["path"], "assets/rock.png");
    assert_eq!(
        list["media"][1]["matches"],
        json!([{ "path": "assets/new/stone.png", "by": "content_key" }])
    );
    let one = call(
        &mut world,
        "assets.media_list",
        json!({ "all": true, "limit": 1 }),
    )
    .expect("list");
    assert_eq!(one["media"].as_array().map(Vec::len), Some(1));
    assert_eq!(one["truncated"], true);

    let dry = call(&mut world, "assets.media_relink", json!({ "dry_run": true })).expect("dry run");
    assert_eq!(dry["relinked"][0]["to"], "assets/new/stone.png");
    assert!(!root.join("assets/.redirects.ron").exists());
    let done = call(&mut world, "assets.media_relink", json!({})).expect("relink");
    assert_eq!(
        done["relinked"],
        json!([{
            "from": "assets/rock.png",
            "to": "assets/new/stone.png",
            "by": "content_key",
            "sidecar": "absent",
        }])
    );
    assert_eq!(done["unmatched"], json!(["assets/lost.png"]));
    assert_eq!(done["rewritten"][0]["file"], "assets/one.scene.ron");
    let scene = std::fs::read_to_string(root.join("assets/one.scene.ron")).expect("scene");
    assert_eq!(scene, "(texture: \"assets/new/stone.png\")\n");

    let gone = call(
        &mut world,
        "assets.media_forget",
        json!({ "path": "assets/lost.png" }),
    )
    .expect("forget");
    assert_eq!(
        gone,
        json!({ "path": "assets/lost.png", "count": 1, "missing": 0 })
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn refusals_have_codes_and_write_nothing() {
    let (root, mut world) = project("agent-media-refused");
    std::fs::write(root.join("assets/rock.png"), b"the rock").expect("rock");
    let folders = json!({ "folders": ["../elsewhere"] });
    assert_eq!(
        code(call(&mut world, "assets.media_scan", folders)),
        ("media_path_refused".into(), Some("path_parent".into()))
    );
    assert!(!root.join("config/media_catalog.ron").exists());
    assert_eq!(
        code(call(&mut world, "assets.media_scan", json!({ "folders": [1] }))).0,
        "F0002"
    );
    call(&mut world, "assets.media_scan", json!({})).expect("scan");
    for (method, params, expected) in [
        (
            "assets.media_relink",
            json!({ "path": "assets/rock.png" }),
            "media_not_missing",
        ),
        (
            "assets.media_relink",
            json!({ "path": "assets/no.png" }),
            "media_unknown",
        ),
        (
            "assets.media_relink",
            json!({ "to": "assets/rock.png" }),
            "media_target_unknown",
        ),
        ("assets.media_forget", json!({}), "F0002"),
        ("assets.media_list", json!({ "limit": 1_000_000 }), "F0002"),
    ] {
        assert_eq!(code(call(&mut world, method, params)).0, expected, "{method}");
    }
    let key = "0".repeat(64);
    let text =
        format!("(format_version: 1, media: [(path: \"assets/../../x.png\", key: \"{key}\", size: 1)])");
    std::fs::write(root.join("config/media_catalog.ron"), &text).expect("catalog");
    for method in ["assets.media_list", "assets.media_scan", "assets.media_relink"] {
        let refused = code(call(&mut world, method, json!({})));
        assert_eq!(refused, ("media_path_refused".into(), Some("path_parent".into())));
    }
    let kept = std::fs::read_to_string(root.join("config/media_catalog.ron")).expect("catalog");
    assert_eq!(kept, text);
    let _ = std::fs::remove_dir_all(&root);
}
