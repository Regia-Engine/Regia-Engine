// SPDX-License-Identifier: MPL-2.0
//! `update.status` and `update.check` through the agent dispatcher: the plugin-less answer, a check started by the
//! agent that finishes on later frames, and the install mode with its player sentence.

use std::sync::Arc;
use std::time::{Duration, Instant};

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_update::install::InstallLayout;
use regia_update::sign::{PlatformFile, SigningKey, manifest_text, sign_manifest};
use regia_update::{
    Artifact, Checker, DEFAULT_CONTEXT, FetchError, Http, ReleaseSource, Trust, UpdatePlugin, UpdateSettings,
    platform_key,
};
use semver::Version;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("update-methods-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} answers immediately"),
    }
}

/// A release source that answers with one fixed signed envelope, without a network.
struct Fixed(Vec<u8>);

impl ReleaseSource for Fixed {
    fn manifest(&self, _http: &Http) -> Result<Option<Vec<u8>>, FetchError> {
        Ok(Some(self.0.clone()))
    }

    fn artifact_url(&self, artifact: &Artifact) -> String {
        artifact.url.clone()
    }
}

fn envelope(key: &SigningKey) -> Vec<u8> {
    let platform = platform_key();
    let url = "https://downloads.partner-game.invalid/0.3.0.tar.gz";
    let file = PlatformFile {
        platform: &platform,
        url,
        size: 32,
        sha256: [3u8; 32],
    };
    let text = manifest_text("0.3.0", 1, "0.0.1", false, "", &[file]);
    sign_manifest(key, DEFAULT_CONTEXT, &text).into_bytes()
}

fn app(root: &std::path::Path) -> App {
    let key = SigningKey::from_seed(&[4u8; 32]).unwrap_or_else(|err| panic!("{err}"));
    let settings = UpdateSettings {
        source: Arc::new(Fixed(envelope(&key))),
        trust: Trust::from_key_texts(&[&key.public_key_text()], DEFAULT_CONTEXT).expect("trust"),
        checker: Checker::new(Duration::from_secs(120)),
        layout: InstallLayout::new("Partner Game", "partner-game-launch", "partner-game"),
        root: root.to_path_buf(),
        current: Version::new(0, 2, 0),
        launcher: Version::new(0, 2, 0),
        check_on_start: false,
    };
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, UpdatePlugin::new(settings)));
    app.insert_resource(regia_agent::AgentPermissions::default());
    regia_agent::install_builtin_extensions(app.world_mut());
    app.update();
    app
}

#[test]
fn without_update_plugin_the_methods_answer_plugin_false() {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentPermissions::default());
    world.insert_resource(regia_app::Time::default());
    regia_agent::install_builtin_extensions(&mut world);
    assert_eq!(
        call(&mut world, "update.status", json!({})).expect("status"),
        json!({ "plugin": false })
    );
    let check = call(&mut world, "update.check", json!({})).expect("check");
    assert_eq!(check["plugin"], false);
    assert_eq!(check["started"], false);
    let err = call(&mut world, "update.status", json!({ "verbose": true })).expect_err("no params");
    assert_eq!(
        err.data.as_ref().map(|d| d["reason"].clone()),
        Some(json!("unknown_field"))
    );
}

#[test]
fn an_agent_check_finishes_on_later_frames_and_shows_in_update_status() {
    let project = regia_test_utils::TempDir::new("update-methods");
    let root = project.path().join("partner-game");
    let suffix = std::env::consts::EXE_SUFFIX;
    std::fs::create_dir_all(root.join("bin")).expect("bin");
    std::fs::write(root.join("VERSION"), "v0.2.0\n").expect("version");
    std::fs::write(root.join(format!("partner-game-launch{suffix}")), "launcher").expect("launcher");
    std::fs::write(root.join("bin").join(format!("partner-game{suffix}")), "game").expect("game");
    let mut app = app(&root);

    let before = call(app.world_mut(), "update.status", json!({})).expect("status");
    assert_eq!(before["plugin"], true);
    assert_eq!(before["mode"], "apply");
    assert_eq!(before["current"], "0.2.0");
    assert_eq!(before["decision"], Value::Null);
    assert_eq!(before["checks"], 0);
    assert_eq!(before["journal_phase"], Value::Null);
    assert_eq!(before["bad_version"], Value::Null);

    let check = call(app.world_mut(), "update.check", json!({})).expect("check");
    assert_eq!(
        check,
        json!({ "plugin": true, "started": true, "checking": true })
    );
    let again = call(app.world_mut(), "update.check", json!({})).expect("check again");
    assert_eq!(again["started"], false);

    // Frames poll the check; the deadline only bounds a broken check thread.
    let give_up = Instant::now() + Duration::from_secs(120);
    let status = loop {
        app.update();
        let status = call(app.world_mut(), "update.status", json!({})).expect("status");
        if status["checking"] == false {
            break status;
        }
        assert!(Instant::now() < give_up, "the check never finished: {status}");
        std::thread::yield_now();
    };
    assert_eq!(status["decision"], "install", "{status}");
    assert_eq!(status["offered"], "0.3.0");
    assert_eq!(status["error"], Value::Null);
    assert_eq!(status["checks"], 1);
}

#[test]
fn a_folder_that_is_not_a_release_is_check_only_with_a_sentence() {
    let project = regia_test_utils::TempDir::new("update-methods-empty");
    let mut app = app(project.path());
    let status = call(app.world_mut(), "update.status", json!({})).expect("status");
    assert_eq!(status["mode"], "check_only");
    let text = status["mode_text"].as_str().expect("a sentence");
    assert!(text.contains("Partner Game") && text.ends_with('.'), "{text}");
}
