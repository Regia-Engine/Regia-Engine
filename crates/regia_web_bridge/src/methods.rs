// SPDX-License-Identifier: MPL-2.0
//! The methods a browser game answers through the bridge, with their permissions.
//!
//! Existing agent methods keep their native names and result shapes (`agent.hello`,
//! `agent.schema`, `play.pause`, `play.resume`, `play.step`, `play.inject_input`,
//! `play.wait_until`, `play.expect`, `seeing.screenshot`); the `web.*` status methods are new
//! (spec 141 § 10). A `web.*` method is listed and answered only when the page's host reports that
//! status: there are no placeholder answers.

use serde::Serialize;

use crate::policy::BridgePermission;
use crate::status::StatusKind;

/// One parameter of a bridged method.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct WebParam {
    /// Parameter name.
    pub name: &'static str,
    /// JSON type.
    #[serde(rename = "type")]
    pub ty: &'static str,
    /// Whether the call must give it.
    pub required: bool,
    /// What it means.
    pub description: &'static str,
}

/// One bridged method.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct WebMethod {
    /// JSON-RPC method name.
    pub name: &'static str,
    /// What it does.
    pub description: &'static str,
    /// Parameters.
    pub params: &'static [WebParam],
    /// Result shape.
    pub result: &'static str,
    /// Whether it changes game state.
    pub mutating: bool,
    /// Permission the bridge must hold.
    pub permission: BridgePermission,
    /// For `web.*`: the status the host must report for the method to exist.
    #[serde(skip)]
    pub status: Option<StatusKind>,
}

const fn p(name: &'static str, ty: &'static str, required: bool, description: &'static str) -> WebParam {
    WebParam {
        name,
        ty,
        required,
        description,
    }
}

/// Every method the facade can answer.
pub const WEB_METHODS: &[WebMethod] = &[
    WebMethod {
        name: "agent.hello",
        description: "Report the protocol and bridge versions, the page's identity and the methods it answers.",
        params: &[
            p("client", "string", false, "Your client name."),
            p("model", "string", false, "Your model name."),
        ],
        result: "{ protocol, bridge, engine, platform: \"web\", app, origin, frame, methods, capabilities, game_frame }",
        mutating: false,
        permission: BridgePermission::Read,
        status: None,
    },
    WebMethod {
        name: "agent.schema",
        description: "The schemas of the methods this page answers through the bridge.",
        params: &[],
        result: "{ protocol, bridge, methods: [{ name, description, params, result, mutating, permission }] }",
        mutating: false,
        permission: BridgePermission::Read,
        status: None,
    },
    WebMethod {
        name: "play.pause",
        description: "Pause gameplay time (frames keep rendering).",
        params: &[],
        result: "{ paused, frame }",
        mutating: true,
        permission: BridgePermission::Play,
        status: None,
    },
    WebMethod {
        name: "play.resume",
        description: "Resume gameplay time.",
        params: &[],
        result: "{ paused, frame }",
        mutating: true,
        permission: BridgePermission::Play,
        status: None,
    },
    WebMethod {
        name: "play.step",
        description: "While paused, run exactly `frames` game frames, then answer.",
        params: &[p(
            "frames",
            "number",
            false,
            "Frames to run (default 1, at most 10000).",
        )],
        result: "{ frame, paused }",
        mutating: true,
        permission: BridgePermission::Play,
        status: None,
    },
    WebMethod {
        name: "play.inject_input",
        description: "Inject synthetic input events and/or action values. Synthetic input never counts as a user activation: it cannot unlock audio, pointer lock or permission prompts.",
        params: &[
            p("events", "array", false, "Raw events as for the native method."),
            p(
                "actions",
                "array",
                false,
                "{ action, value, at_frame?, duration_frames? }.",
            ),
        ],
        result: "{ injected, scheduled, frame, trusted: false, user_activation: false }",
        mutating: true,
        permission: BridgePermission::Play,
        status: None,
    },
    WebMethod {
        name: "play.wait_until",
        description: "Answer once a world condition holds (checked every frame) or the budget runs out.",
        params: &[
            p(
                "condition",
                "object",
                true,
                "Predicate, as for the native method.",
            ),
            p(
                "timeout_frames",
                "number",
                false,
                "Give up after this many page frames (deterministic; preferred in tests).",
            ),
            p(
                "timeout_ms",
                "number",
                false,
                "Give up after this long by the page clock (default 10000, at most 120000).",
            ),
        ],
        result: "{ satisfied, frame, waited_frames, waited_ms, detail, last_error? }",
        mutating: false,
        permission: BridgePermission::Read,
        status: None,
    },
    WebMethod {
        name: "play.expect",
        description: "Evaluate assertions against the world now; returns a pass/fail report.",
        params: &[p("assertions", "array", true, "[{ name?, condition }].")],
        result: "{ results: [{ name, pass, detail, error? }], passed, failed, pass }",
        mutating: false,
        permission: BridgePermission::Read,
        status: None,
    },
    WebMethod {
        name: "seeing.screenshot",
        description: "Capture a PNG through an explicit capture render target and readback (never the presented canvas buffer).",
        params: &[
            p(
                "target",
                "string",
                false,
                "\"window\" (default: the game view at canvas size, rendered to a capture target), \"offscreen\" or \"camera\".",
            ),
            p("entity", "number", false, "Target \"camera\": the camera entity."),
            p(
                "width",
                "number",
                false,
                "Width for \"offscreen\" and \"camera\" (default 256).",
            ),
            p(
                "height",
                "number",
                false,
                "Height for \"offscreen\" and \"camera\" (default 144).",
            ),
        ],
        result: "{ width, height, mime, png_base64, target, capture: \"render_target\" }",
        mutating: false,
        permission: BridgePermission::Read,
        status: None,
    },
    WebMethod {
        name: "web.capabilities",
        description: "The page's selected graphics backend and tier, disabled passes, isolation and worker choice, storage and transport backends, audio and input locks, and unavailable features with their codes.",
        params: &[],
        result: "WebCapabilities (book/agents/web-games.md)",
        mutating: false,
        permission: BridgePermission::Read,
        status: Some(StatusKind::Capabilities),
    },
    WebMethod {
        name: "web.package_status",
        description: "The running package: id, version, content hash, verified files and bytes, cache state and integrity failures.",
        params: &[],
        result: "PackageStatus (book/agents/web-games.md)",
        mutating: false,
        permission: BridgePermission::Read,
        status: Some(StatusKind::Package),
    },
    WebMethod {
        name: "web.storage_status",
        description: "The save backend, committed save slots, pending writes, quota estimate, persistence grant and last storage error.",
        params: &[],
        result: "StorageStatus (book/agents/web-games.md)",
        mutating: false,
        permission: BridgePermission::Read,
        status: Some(StatusKind::Storage),
    },
    WebMethod {
        name: "web.lifecycle_status",
        description: "Visibility, suspension and its reason, frame and fixed-step counts, context losses, audio state and whether the page has had a real user activation.",
        params: &[],
        result: "LifecycleStatus (book/agents/web-games.md)",
        mutating: false,
        permission: BridgePermission::Read,
        status: Some(StatusKind::Lifecycle),
    },
    WebMethod {
        name: "web.network_status",
        description: "The selected transport, connection state, round trip, queue depth, byte counters and last transport error (endpoint origin only, never a URL query or credential).",
        params: &[],
        result: "NetworkStatus (book/agents/web-games.md)",
        mutating: false,
        permission: BridgePermission::Read,
        status: Some(StatusKind::Network),
    },
];

/// The bridged method named `name`.
#[must_use]
pub fn method(name: &str) -> Option<&'static WebMethod> {
    WEB_METHODS.iter().find(|m| m.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_web_methods_name_their_status() {
        let mut names: Vec<_> = WEB_METHODS.iter().map(|m| m.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), WEB_METHODS.len());
        for m in WEB_METHODS {
            assert_eq!(m.name.starts_with("web."), m.status.is_some(), "{}", m.name);
            assert_eq!(m.mutating, m.permission == BridgePermission::Play, "{}", m.name);
        }
    }
}
