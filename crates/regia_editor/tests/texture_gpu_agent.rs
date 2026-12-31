// SPDX-License-Identifier: MPL-2.0
//! `asset.texture_pack_export` and `asset.texture_effects` through the editor's agent dispatcher
//! (ADR-16020).
use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use serde_json::{Value, json};

struct Client {
    app: App,
    inbox: Sender<Inbound>,
    next: u64,
}
impl Client {
    fn new(root: &std::path::Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, receiver) = crossbeam_channel::unbounded();
        app.world_mut().insert_resource(regia_agent::AgentInbox(receiver));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self { app, inbox, next: 0 }
    }
    fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("send");
        self.app.update();
        let response = answer.try_recv().expect("reply in one frame");
        match (response.result, response.error) {
            (_, Some(e)) => Err(e),
            (Some(v), None) => Ok(v),
            _ => panic!("missing response"),
        }
    }
}

fn fixture(root: &std::path::Path) {
    std::fs::create_dir_all(root).expect("root");
    let gray = |name: &str, value: fn(u32, u32) -> u8| {
        image::GrayImage::from_fn(8, 4, |x, y| image::Luma([value(x, y)]))
            .save(root.join(name))
            .expect("write the source");
    };
    gray("ao.png", |x, _| 200 + x as u8);
    gray("rough.png", |x, y| (x * 16 + y) as u8);
    std::fs::write(
        root.join("orm.texpack.ron"),
        r#"(format_version: 1, sources: {"ao": "ao.png", "rough": "rough.png"},
            r: Source(source: "ao", channel: "r"), g: Source(source: "rough", channel: "r"),
            b: Constant(0.0), a: Constant(1.0))"#,
    )
    .expect("recipe");
}

fn texels(path: &std::path::Path) -> Vec<u8> {
    image::open(path).expect("decode").into_rgba8().into_raw()
}

fn reason(e: &RpcError) -> Value {
    e.data.as_ref().expect("data")["reason"].clone()
}

#[test]
fn agent_packs_a_recipe_and_refuses_to_overwrite() {
    let root = regia_test_utils::unique_temp_dir("texture-agent-pack");
    fixture(&root);
    let mut c = Client::new(&root);
    let hello = c.call("agent.hello", json!({})).expect("discover");
    assert!(
        hello["capabilities"]
            .as_array()
            .expect("capabilities")
            .contains(&json!("texture_effects"))
    );
    let params = json!({"path": "orm.texpack.ron", "out": "orm.png"});
    let done = c.call("asset.texture_pack_export", params.clone()).expect("pack");
    assert_eq!((&done["width"], &done["height"]), (&json!(8), &json!(4)));
    assert_eq!(done["backend"], "cpu", "this editor has no device");
    let packed = texels(&root.join("orm.png"));
    assert_eq!(packed.as_chunks::<4>().0[8 * 2 + 3], [203, 50, 0, 255]);

    let e = c
        .call("asset.texture_pack_export", params)
        .expect_err("the file exists");
    assert_eq!(reason(&e), "texture_output_exists");
    c.call(
        "asset.texture_pack_export",
        json!({"path": "orm.texpack.ron", "out": "orm.png", "overwrite": true}),
    )
    .expect("overwrite");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn agent_runs_effect_chains_on_one_source() {
    let root = regia_test_utils::unique_temp_dir("texture-agent-effects");
    fixture(&root);
    let mut c = Client::new(&root);
    let done = c
        .call(
            "asset.texture_effects",
            json!({"path": "rough.png", "outputs": [
                {"out": "gloss.png", "effects": [{"effect": "invert"}]},
                {"out": "same.png", "effects": [{"effect": "invert"}, {"effect": "invert"}]},
            ]}),
        )
        .expect("effects");
    assert_eq!(done["files"][1]["out"], "same.png");
    assert_eq!(done["transfers"]["readbacks"], 0, "the CPU reads nothing back");
    assert_eq!(texels(&root.join("same.png")), texels(&root.join("rough.png")));
    assert_eq!(texels(&root.join("gloss.png"))[0], 255);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn agent_refuses_bad_requests_with_stable_reasons_and_writes_nothing() {
    let root = regia_test_utils::unique_temp_dir("texture-agent-errors");
    fixture(&root);
    let mut c = Client::new(&root);
    let effects = |outputs: Value| json!({"path": "rough.png", "outputs": outputs});
    for (method, params, expected) in [
        (
            "asset.texture_pack_export",
            json!({"path": "orm.texpack.ron", "out": "../orm.png"}),
            "path_outside_project",
        ),
        (
            "asset.texture_pack_export",
            json!({"path": "orm.texpack.ron", "out": "orm.jpg"}),
            "texture_gpu_bad_output",
        ),
        (
            "asset.texture_pack_export",
            json!({"path": "orm.texpack.ron", "out": "orm.png", "backend": "gpu"}),
            "texture_gpu_no_adapter",
        ),
        (
            "asset.texture_pack_export",
            json!({"path": "orm.texpack.ron", "out": "ao.png", "overwrite": true}),
            "texture_gpu_bad_output",
        ),
        ("asset.texture_effects", effects(json!([])), "texture_params"),
        (
            "asset.texture_effects",
            effects(json!([{"out": "x.png", "effects": [{"effect": "sharpen"}]}])),
            "texture_params",
        ),
        (
            "asset.texture_effects",
            effects(json!([
                {"out": "x.png", "effects": []},
                {"out": "y.png", "effects": [{"effect": "box_blur", "radius": 100_000}]},
            ])),
            "texture_gpu_bad_effect",
        ),
    ] {
        let e = c.call(method, params).expect_err("refused");
        assert_eq!(reason(&e), expected, "{}", e.message);
    }
    for name in ["orm.png", "x.png", "y.png"] {
        assert!(!root.join(name).exists(), "{name} was written");
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn read_only_clients_cannot_write_textures() {
    let root = regia_test_utils::unique_temp_dir("texture-agent-readonly");
    fixture(&root);
    let mut c = Client::new(&root);
    c.app.world_mut().insert_resource(regia_agent::AgentPermissions {
        config: regia_agent::AgentConfig {
            read_only: true,
            ..Default::default()
        },
        source: None,
    });
    let e = c
        .call(
            "asset.texture_pack_export",
            json!({"path": "orm.texpack.ron", "out": "orm.png"}),
        )
        .expect_err("denied");
    assert_eq!(e.data.as_ref().expect("data")["code"], "F0012");
    assert!(!root.join("orm.png").exists());
    std::fs::remove_dir_all(root).expect("cleanup");
}
