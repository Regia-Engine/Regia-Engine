// SPDX-License-Identifier: MPL-2.0
//! `package.parity` through the real dispatcher (ADR-8428).

use regia_agent::{AgentConfig, AgentPermissions, LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(AgentPermissions {
        config: AgentConfig {
            read_only: true,
            ..Default::default()
        },
        source: None,
    });
    world
}

fn call(world: &mut World, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(world, "package.parity", params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("package.parity must be immediate"),
    }
}

fn code(err: &regia_agent::protocol::RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
}

#[test]
fn empty_params_are_parity_bad_params() {
    let err = call(&mut world(), json!({})).expect_err("missing paths");
    assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);
    assert_eq!(code(&err), Some("parity_bad_params"));
}

#[test]
fn dry_run_returns_the_plan() {
    let result = call(&mut world(), json!({"dry_run": true})).expect_err_as_ok();
    assert_eq!(result["ok"], true);
    assert_eq!(result["dry_run"], true);
    assert_eq!(result["method"], "package.parity");
}

trait ExpectOk {
    fn expect_err_as_ok(self) -> Value;
}

impl ExpectOk for Result<Value, regia_agent::protocol::RpcError> {
    fn expect_err_as_ok(self) -> Value {
        match self {
            Ok(value) => value,
            Err(err) => panic!("rpc error: {err:?}"),
        }
    }
}

#[test]
fn a_string_dry_run_is_a_type_error() {
    let err = call(&mut world(), json!({"dry_run": "yes"})).expect_err("type");
    assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);
    assert_eq!(code(&err), Some("F0002"));
}

#[test]
fn missing_trace_and_bad_root_are_named() {
    let tmp = regia_test_utils::TempDir::new("agent-parity-bad");
    let err = call(
        &mut world(),
        json!({
            "dev_trace": tmp.join("missing.log").display().to_string(),
            "dev_root": tmp.path().display().to_string(),
            "package_trace": tmp.join("also-missing.log").display().to_string(),
            "package_root": tmp.path().display().to_string(),
        }),
    )
    .expect_err("trace");
    assert_eq!(code(&err), Some("parity_trace_missing"));
    let dir = tmp.join("not-a-dir");
    std::fs::write(&dir, b"x").unwrap_or_else(|err| panic!("{err}"));
    let trace = tmp.join("dev.log");
    std::fs::write(&trace, b"").unwrap_or_else(|err| panic!("{err}"));
    let err = call(
        &mut world(),
        json!({
            "dev_trace": trace.display().to_string(),
            "dev_root": dir.display().to_string(),
            "package_trace": trace.display().to_string(),
            "package_root": tmp.path().display().to_string(),
        }),
    )
    .expect_err("dir");
    assert_eq!(code(&err), Some("parity_not_a_directory"));
}

#[test]
fn file_missing_from_package_is_in_the_result() {
    let tmp = regia_test_utils::TempDir::new("agent-parity-miss");
    let dev = tmp.join("dev");
    let pkg = tmp.join("pkg");
    std::fs::create_dir_all(dev.join("assets")).unwrap_or_else(|err| panic!("{err}"));
    std::fs::create_dir_all(&pkg).unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(dev.join("assets/needed.txt"), b"needed").unwrap_or_else(|err| panic!("{err}"));
    let dev_trace = tmp.join("dev.trace");
    let pkg_trace = tmp.join("pkg.trace");
    std::fs::write(
        &dev_trace,
        format!("ok open {}/assets/needed.txt\n", dev.display()),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(&pkg_trace, b"").unwrap_or_else(|err| panic!("{err}"));
    let result = call(
        &mut world(),
        json!({
            "dev_trace": dev_trace.display().to_string(),
            "dev_root": dev.display().to_string(),
            "package_trace": pkg_trace.display().to_string(),
            "package_root": pkg.display().to_string(),
        }),
    )
    .expect_err_as_ok();
    assert_eq!(result["ok"], false);
    assert_eq!(result["exit_code"], 1);
    assert_eq!(result["missing"], json!(["assets/needed.txt"]));
}

#[test]
fn readonly_agent_compares_seven_png_pairs_without_changing_them() {
    let dir = regia_test_utils::unique_temp_dir("agent-pixel-proof");
    let dev = dir.join("dev");
    let pkg = dir.join("pkg");
    std::fs::create_dir(&dev).expect("dev");
    std::fs::create_dir(&pkg).expect("pkg");
    for view in regia_agent::release_tools::VIEWS {
        image::RgbImage::from_pixel(2, 2, image::Rgb([100; 3]))
            .save(dev.join(format!("{view}.png")))
            .expect("dev png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([108; 3]))
            .save(pkg.join(format!("{view}.png")))
            .expect("pkg png");
    }
    let sentinel = std::fs::read(pkg.join("chase.png")).expect("before");
    let report = call(
        &mut world(),
        json!({"mode":"pixels","dev_stills":dev,"package_stills":pkg}),
    )
    .expect("pixel RPC");
    assert_eq!(report["ok"], false);
    assert_eq!(report["views"].as_array().expect("views").len(), 7);
    assert_eq!(std::fs::read(pkg.join("chase.png")).expect("after"), sentinel);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn readonly_agent_reports_player_rule_liveness_and_explains_the_new_codes() {
    let dir = regia_test_utils::unique_temp_dir("agent-player-proof");
    let player = dir.join("player");
    let dev = dir.join("dev");
    std::fs::write(&player, b"clean player").expect("player");
    std::fs::write(&dev, b"glued--dev-consolemore").expect("dev");
    let report = call(
        &mut world(),
        json!({"mode":"player","player_bin":player,"dev_bin":dev,"rules":["--dev-console","--renamed"]}),
    )
    .expect("player RPC");
    assert_eq!(report["forbidden_hits"], json!([]));
    assert_eq!(report["dead_rules"], json!([1]));
    for code in [
        "parity_image_missing",
        "parity_image_invalid",
        "parity_image_size",
        "player_rules_invalid",
    ] {
        let reply = call_local(&mut world(), "errors.explain", json!({"code":code}), None);
        assert!(matches!(reply, LocalReply::Done(Ok(_))), "{code}: {reply:?}");
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}
