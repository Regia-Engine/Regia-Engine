// SPDX-License-Identifier: MPL-2.0
//! A deterministic fixture host: a counter game whose `Score` rises by one per game frame.

#![allow(dead_code)] // each test binary uses a different part of the fixture

use std::collections::BTreeSet;

use regia_web_bridge::devtools::in_process::{InProcessTransport, SteppedHost};
use regia_web_bridge::error::{BridgeError, WEB_CAPTURE_FAILED};
use regia_web_bridge::facade::{CaptureRequest, CaptureTicket, CapturedImage, ConditionResult, WebGameHost};
use regia_web_bridge::status::{
    AudioState, CacheState, ConnectionState, DisabledPass, GraphicsBackend, InputLocks, LifecycleStatus,
    NetworkStatus, PackageStatus, SaveSlot, StorageBackend, StorageStatus, TransportKind, UnavailableFeature,
    Visibility, WebCapabilities, WorkerMode,
};
use regia_web_bridge::{BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist};
use serde_json::{Value, json};

pub const PAGE: &str = "http://127.0.0.1:8080/game/index.html";
pub const ORIGIN: &str = "http://127.0.0.1:8080";

#[derive(Debug, Default)]
pub struct Fixture {
    pub origin: String,
    pub frame_label: String,
    pub game_frame: u64,
    pub page_frames: u64,
    pub paused: bool,
    pub steps_left: u64,
    pub score: u64,
    pub injected: Vec<Value>,
    pub captures: Vec<(u64, CaptureRequest, u64)>, // (ticket, request, ready at page frame)
    pub next_ticket: u64,
    pub fail_capture: bool,
    pub capabilities: Option<WebCapabilities>,
    pub package: Option<PackageStatus>,
    pub storage: Option<StorageStatus>,
    pub lifecycle: Option<LifecycleStatus>,
    pub network: Option<NetworkStatus>,
}

impl Fixture {
    pub fn new() -> Self {
        Self {
            origin: ORIGIN.into(),
            frame_label: "top".into(),
            ..Self::default()
        }
    }

    /// The fixture with every status the "browser" would report on a WebGL2 fallback page.
    pub fn with_statuses(mut self) -> Self {
        self.capabilities = Some(WebCapabilities {
            backend: GraphicsBackend::Webgl2,
            tier: "low".into(),
            disabled_passes: vec![
                DisabledPass {
                    pass: "ssgi".into(),
                    reason: "backend_lacks_compute".into(),
                },
                DisabledPass {
                    pass: "virtual_shadows".into(),
                    reason: "backend_lacks_compute".into(),
                },
            ],
            cross_origin_isolated: false,
            shared_memory: false,
            workers: WorkerMode::SingleThread,
            audio: AudioState::Locked,
            input: InputLocks {
                pointer_lock: false,
                keyboard_lock: false,
                gamepads: 1,
            },
            storage: StorageBackend::IndexedDb,
            transports: vec![TransportKind::WebSocket],
            unavailable: vec![
                UnavailableFeature {
                    feature: "threads".into(),
                    code: "web_headers_missing".into(),
                },
                UnavailableFeature {
                    feature: "web_transport".into(),
                    code: "web_transport_unavailable".into(),
                },
                UnavailableFeature {
                    feature: "lockstep".into(),
                    code: "web_lockstep_unverified".into(),
                },
            ],
            dev_bridge: true,
        });
        self.package = Some(PackageStatus {
            package: "arena".into(),
            version: "0.9.0-dev".into(),
            content_hash: "5f0c".repeat(16),
            files_total: 12,
            files_verified: 12,
            bytes_total: 9_812_345,
            bytes_verified: 9_812_345,
            cache: CacheState::Warm,
            integrity_failures: 0,
        });
        self.storage = Some(StorageStatus {
            backend: StorageBackend::IndexedDb,
            committed: vec![SaveSlot {
                slot: "autosave".into(),
                generation: 3,
                bytes: 4096,
            }],
            pending_writes: 0,
            quota_bytes: Some(1 << 30),
            usage_bytes: Some(1 << 20),
            persisted: false,
            last_error: None,
        });
        self.network = Some(NetworkStatus {
            transport: Some(TransportKind::WebSocket),
            state: ConnectionState::Connected,
            endpoint_origin: Some("wss://127.0.0.1:7777".into()),
            rtt_ms: Some(1.5),
            queued_messages: 0,
            bytes_sent: 1200,
            bytes_received: 3400,
            last_error: None,
        });
        self
    }
}

impl WebGameHost for Fixture {
    fn app_name(&self) -> String {
        "counter_fixture".into()
    }
    fn origin(&self) -> String {
        self.origin.clone()
    }
    fn frame_label(&self) -> String {
        self.frame_label.clone()
    }
    fn game_frame(&self) -> u64 {
        self.game_frame
    }
    fn paused(&self) -> bool {
        self.paused
    }
    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }
    fn set_step_budget(&mut self, frames: u64) {
        self.steps_left = frames;
    }
    fn inject_input(&mut self, params: &Value) -> Result<Value, BridgeError> {
        let events = params.get("events").and_then(Value::as_array).map_or(0, Vec::len);
        let actions = params
            .get("actions")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if events + actions == 0 {
            return Err(BridgeError::invalid_params("give `events` or `actions`"));
        }
        self.injected.push(params.clone());
        Ok(json!({ "injected": events, "scheduled": actions }))
    }
    fn evaluate(&mut self, condition: &Value) -> Result<ConditionResult, BridgeError> {
        if let Some(r) = condition.get("resource") {
            if r.get("name").and_then(Value::as_str) != Some("Score") {
                return Err(BridgeError::invalid_params("unknown resource"));
            }
            let want = r.get("value").and_then(Value::as_u64).unwrap_or(0);
            let pass = match r.get("op").and_then(Value::as_str).unwrap_or("==") {
                ">=" => self.score >= want,
                "==" => self.score == want,
                _ => return Err(BridgeError::invalid_params("op")),
            };
            return Ok(ConditionResult {
                pass,
                detail: json!({ "Score": self.score, "want": want }),
            });
        }
        if condition.get("state").and_then(Value::as_str) == Some("paused") {
            return Ok(ConditionResult {
                pass: self.paused,
                detail: json!({ "paused": self.paused }),
            });
        }
        Err(BridgeError::invalid_params("unsupported condition"))
    }
    fn begin_capture(&mut self, request: &CaptureRequest) -> Result<CaptureTicket, BridgeError> {
        self.next_ticket += 1;
        // The readback lands two page frames later, as a GPU map does.
        self.captures
            .push((self.next_ticket, request.clone(), self.page_frames + 2));
        Ok(CaptureTicket(self.next_ticket))
    }
    fn poll_capture(&mut self, ticket: CaptureTicket) -> Option<Result<CapturedImage, BridgeError>> {
        let at = self.captures.iter().position(|(t, _, _)| *t == ticket.0)?;
        if self.page_frames < self.captures[at].2 {
            return None;
        }
        let (_, request, _) = self.captures.remove(at);
        if self.fail_capture {
            return Some(Err(BridgeError::new(
                -32603,
                WEB_CAPTURE_FAILED,
                "context lost during readback",
                "retry",
            )));
        }
        let (w, h) = request.size.unwrap_or((4, 2));
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 40) as u8, (y * 100) as u8, self.score as u8, 255]);
            }
        }
        Some(Ok(CapturedImage {
            width: w,
            height: h,
            rgba,
        }))
    }
    fn capabilities(&self) -> Option<WebCapabilities> {
        self.capabilities.clone()
    }
    fn package_status(&self) -> Option<PackageStatus> {
        self.package.clone()
    }
    fn storage_status(&self) -> Option<StorageStatus> {
        self.storage.clone()
    }
    fn lifecycle_status(&self) -> Option<LifecycleStatus> {
        self.capabilities.as_ref().map(|c| LifecycleStatus {
            visibility: Visibility::Visible,
            suspended: None,
            frames: self.page_frames,
            fixed_steps: self.game_frame,
            context_losses: 0,
            audio: c.audio,
            user_activation: false,
        })
    }
    fn network_status(&self) -> Option<NetworkStatus> {
        self.network.clone()
    }
}

impl SteppedHost for Fixture {
    fn run_frame(&mut self) {
        self.page_frames += 1;
        if !self.paused || self.steps_left > 0 {
            self.steps_left = self.steps_left.saturating_sub(1);
            self.game_frame += 1;
            self.score += 1;
        }
    }
}

pub fn policy(token: &BridgeToken, permissions: &[BridgePermission]) -> BridgePolicy {
    BridgePolicy {
        token: token.clone(),
        origins: OriginAllowlist::new([ORIGIN]).expect("allowlist"),
        frame: FrameSelector::Top,
        permissions: permissions.iter().copied().collect::<BTreeSet<_>>(),
    }
}

pub fn transport(fixture: Fixture) -> InProcessTransport<Fixture> {
    InProcessTransport::new(fixture, PAGE)
}

pub fn req(id: Value, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub fn code(response: &Value) -> Option<&str> {
    response.get("error")?.get("data")?.get("code")?.as_str()
}

pub fn reason(response: &Value) -> Option<&str> {
    response.get("error")?.get("data")?.get("reason")?.as_str()
}
