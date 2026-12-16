// SPDX-License-Identifier: MPL-2.0
//! The agent endpoint forwards to a browser page (spec 141 § 10, ADR-11328): a normal
//! `regia_agent::client::Client` on the loopback endpoint reaches the page facade through
//! `regia_agent::web_bridge::serve`, with ids, permissions and refusals intact. The page here is
//! the in-process transport (fixed frames); real browsers are `regia_web_bridge`'s browser tests.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_agent::client::{Client, ClientError};
use regia_agent::web_bridge::bridge::devtools::WebBridge;
use regia_agent::web_bridge::bridge::devtools::in_process::{InProcessTransport, SteppedHost};
use regia_agent::web_bridge::bridge::error::BridgeError;
use regia_agent::web_bridge::bridge::facade::{
    CaptureRequest, CaptureTicket, CapturedImage, ConditionResult, WebGameHost,
};
use regia_agent::web_bridge::bridge::status::{
    LifecycleStatus, NetworkStatus, PackageStatus, StorageStatus, WebCapabilities,
};
use regia_agent::web_bridge::bridge::{
    BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist,
};
use serde_json::{Value, json};

#[derive(Default)]
struct Page {
    frame: u64,
    paused: bool,
    steps: u64,
}

impl WebGameHost for Page {
    fn app_name(&self) -> String {
        "endpoint_page".into()
    }
    fn origin(&self) -> String {
        "http://127.0.0.1:8080".into()
    }
    fn frame_label(&self) -> String {
        "top".into()
    }
    fn game_frame(&self) -> u64 {
        self.frame
    }
    fn paused(&self) -> bool {
        self.paused
    }
    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }
    fn set_step_budget(&mut self, frames: u64) {
        self.steps = frames;
    }
    fn inject_input(&mut self, _params: &Value) -> Result<Value, BridgeError> {
        Ok(json!({ "injected": 0, "scheduled": 0 }))
    }
    fn evaluate(&mut self, _condition: &Value) -> Result<ConditionResult, BridgeError> {
        Ok(ConditionResult {
            pass: true,
            detail: Value::Null,
        })
    }
    fn begin_capture(&mut self, _request: &CaptureRequest) -> Result<CaptureTicket, BridgeError> {
        Err(BridgeError::invalid_params("no capture in this page"))
    }
    fn poll_capture(&mut self, _ticket: CaptureTicket) -> Option<Result<CapturedImage, BridgeError>> {
        None
    }
    fn capabilities(&self) -> Option<WebCapabilities> {
        None
    }
    fn package_status(&self) -> Option<PackageStatus> {
        None
    }
    fn storage_status(&self) -> Option<StorageStatus> {
        None
    }
    fn lifecycle_status(&self) -> Option<LifecycleStatus> {
        None
    }
    fn network_status(&self) -> Option<NetworkStatus> {
        None
    }
}

impl SteppedHost for Page {
    fn run_frame(&mut self) {
        if !self.paused || self.steps > 0 {
            self.steps = self.steps.saturating_sub(1);
            self.frame += 1;
        }
    }
}

#[test]
fn the_agent_endpoint_forwards_to_a_browser_page() {
    let token = regia_agent::endpoint::new_token();
    let server = regia_agent::server::start(token.clone()).expect("server");
    let url = format!("ws://{}", server.addr);
    let policy = BridgePolicy {
        token: BridgeToken::generate(),
        origins: OriginAllowlist::new(["http://127.0.0.1:8080"]).expect("allowlist"),
        frame: FrameSelector::Top,
        permissions: BTreeSet::from([BridgePermission::Read, BridgePermission::Play]),
    };
    let mut bridge = WebBridge::attach(
        policy,
        InProcessTransport::new(Page::default(), "http://127.0.0.1:8080/index.html"),
    )
    .expect("attach");
    let stop = Arc::new(AtomicBool::new(false));
    let serving = {
        let stop = stop.clone();
        std::thread::spawn(move || regia_agent::web_bridge::serve(&server, &mut bridge, &stop))
    };

    let mut client = Client::connect(&url, &token).expect("connect");
    let hello = client
        .call("agent.hello", json!({ "client": "endpoint-test" }))
        .expect("hello");
    assert_eq!(hello["platform"], "web", "{hello}");
    assert_eq!(hello["app"], "endpoint_page");

    client.call("play.pause", json!({})).expect("pause");
    let stepped = client.call("play.step", json!({ "frames": 4 })).expect("step");
    assert_eq!(stepped["frame"], json!(4), "{stepped}");

    // Methods the bridge does not carry are refused with the documented code.
    match client.call("scene.spawn", json!({})) {
        Err(ClientError::Rpc(err)) => {
            let data = err.data.unwrap_or_default();
            assert_eq!(
                (data["code"].as_str(), data["reason"].as_str()),
                (Some("web_bridge_denied"), Some("method_not_bridged"))
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }

    stop.store(true, Ordering::Relaxed);
    serving.join().expect("serve thread");
}

#[test]
fn the_bridge_is_advertised_in_the_project_like_a_running_app() {
    let project = regia_test_utils::unique_temp_dir("web-bridge-advertise");
    let policy = BridgePolicy {
        token: BridgeToken::generate(),
        origins: OriginAllowlist::new(["http://127.0.0.1:8080"]).expect("allowlist"),
        frame: FrameSelector::Top,
        permissions: BTreeSet::from([BridgePermission::Read]),
    };
    let mut bridge = WebBridge::attach(
        policy,
        InProcessTransport::new(Page::default(), "http://127.0.0.1:8080/"),
    )
    .expect("attach");
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<String>();
    let serving = {
        let (stop, project) = (stop.clone(), project.clone());
        std::thread::spawn(move || {
            regia_agent::web_bridge::advertise_and_serve(&project, &mut bridge, &stop, |url| {
                let _ = ready_tx.send(url.to_string());
            })
        })
    };
    let url = ready_rx.recv().expect("advertised");
    assert!(url.starts_with("ws://127.0.0.1:"), "{url}");
    // The ordinary project client finds and authenticates to it.
    let mut client = Client::connect_project(&project).expect("connect through the project's endpoint");
    let hello = client.call("agent.hello", json!({})).expect("hello");
    assert_eq!(hello["platform"], "web");
    stop.store(true, Ordering::Relaxed);
    serving.join().expect("thread").expect("served");
    // Withdrawn on stop.
    let dir = regia_agent::endpoint::agent_dir(&project);
    assert!(
        !dir.join("endpoint.json").exists(),
        "the endpoint stays advertised after stop"
    );
    let _ = std::fs::remove_dir_all(&project);
}
