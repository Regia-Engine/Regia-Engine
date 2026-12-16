// SPDX-License-Identifier: MPL-2.0
//! Error codes and the JSON-RPC error shape of the browser bridge (spec 141 § 10).
//!
//! The error object matches `regia_agent::protocol::RpcError` on the wire (`{ code, message,
//! data: { code, hint, ... } }`), so an agent sees one shape whether a method ran natively or in
//! the browser. Codes are part of the protocol: lowercase ASCII, digits and `_`, documented in
//! `book/agents/web-games.md`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// JSON-RPC `code` for a refused call (the agent protocol's `PERMISSION_DENIED`).
pub const RPC_PERMISSION_DENIED: i64 = -32005;
/// JSON-RPC `code` for an unsupported request (the agent protocol's `UNSUPPORTED`).
pub const RPC_UNSUPPORTED: i64 = -32004;
/// JSON-RPC `code` for a method the facade does not have.
pub const RPC_METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC `code` for bad parameters.
pub const RPC_INVALID_PARAMS: i64 = -32602;
/// JSON-RPC `code` for an internal failure (transport, browser exception).
pub const RPC_INTERNAL_ERROR: i64 = -32603;
/// JSON-RPC `code` for a request that ran out of time.
pub const RPC_TIMEOUT: i64 = -32002;

/// The browser feature is not available in this browser or build.
pub const WEB_UNSUPPORTED: &str = "web_unsupported";
/// The page is not served with the headers a feature needs (cross-origin isolation).
pub const WEB_HEADERS_MISSING: &str = "web_headers_missing";
/// A worker failed to start or died.
pub const WEB_WORKER_FAILED: &str = "web_worker_failed";
/// A fetched asset failed its integrity check.
pub const WEB_ASSET_INTEGRITY: &str = "web_asset_integrity";
/// Audio is still locked behind a user activation.
pub const WEB_AUDIO_LOCKED: &str = "web_audio_locked";
/// Browser storage refused a write for quota.
pub const WEB_STORAGE_QUOTA: &str = "web_storage_quota";
/// No browser transport (WebTransport or WebSocket) is available.
pub const WEB_TRANSPORT_UNAVAILABLE: &str = "web_transport_unavailable";
/// Lockstep was requested but the browser/native arithmetic profile is not proven.
pub const WEB_LOCKSTEP_UNVERIFIED: &str = "web_lockstep_unverified";
/// The bridge refused the call: token, origin, frame, listener or permission (`data.reason`).
pub const WEB_BRIDGE_DENIED: &str = "web_bridge_denied";
/// A pending browser call was cancelled (its caller gave up or the bridge closed).
pub const WEB_REQUEST_CANCELLED: &str = "web_request_cancelled";
/// The devtools transport failed (browser gone, protocol error, page exception).
pub const WEB_DEVTOOLS_FAILED: &str = "web_devtools_failed";
/// A screenshot could not be read back from its capture target (lost context, security error).
pub const WEB_CAPTURE_FAILED: &str = "web_capture_failed";
/// More calls are pending in the page than the facade holds (`facade::MAX_PENDING`).
pub const RATE_LIMITED: &str = "rate_limited";

/// Every error code this crate can answer, for the book page and the code-format test.
pub const ALL_CODES: &[&str] = &[
    WEB_UNSUPPORTED,
    WEB_HEADERS_MISSING,
    WEB_WORKER_FAILED,
    WEB_ASSET_INTEGRITY,
    WEB_AUDIO_LOCKED,
    WEB_STORAGE_QUOTA,
    WEB_TRANSPORT_UNAVAILABLE,
    WEB_LOCKSTEP_UNVERIFIED,
    WEB_BRIDGE_DENIED,
    WEB_REQUEST_CANCELLED,
    WEB_DEVTOOLS_FAILED,
    WEB_CAPTURE_FAILED,
    RATE_LIMITED,
];

/// Why the bridge refused a call (`data.reason` of a `web_bridge_denied` error).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenyReason {
    /// The call carried no token.
    TokenMissing,
    /// The call's token is not this run's token.
    TokenMismatch,
    /// The facade has not been authorized by the devtools adapter yet.
    NotAuthorized,
    /// A second, different token tried to authorize an already authorized facade.
    TokenAlreadySet,
    /// The page or call origin is not on the allowlist, or differs from the facade's own origin.
    OriginNotAllowed,
    /// The call targets a frame other than the selected one.
    FrameMismatch,
    /// The selected page or frame does not exist, or more than one matches.
    TargetNotFound,
    /// A listener or devtools endpoint is not on a loopback address.
    NotLoopback,
    /// The bridge's permission set does not include the method's permission.
    Permission,
    /// The method is not reachable through the bridge.
    MethodNotBridged,
}

impl DenyReason {
    /// The reason's wire name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::TokenMissing => "token_missing",
            Self::TokenMismatch => "token_mismatch",
            Self::NotAuthorized => "not_authorized",
            Self::TokenAlreadySet => "token_already_set",
            Self::OriginNotAllowed => "origin_not_allowed",
            Self::FrameMismatch => "frame_mismatch",
            Self::TargetNotFound => "target_not_found",
            Self::NotLoopback => "not_loopback",
            Self::Permission => "permission",
            Self::MethodNotBridged => "method_not_bridged",
        }
    }

    /// Every reason, for the book page and tests.
    pub const ALL: &'static [DenyReason] = &[
        Self::TokenMissing,
        Self::TokenMismatch,
        Self::NotAuthorized,
        Self::TokenAlreadySet,
        Self::OriginNotAllowed,
        Self::FrameMismatch,
        Self::TargetNotFound,
        Self::NotLoopback,
        Self::Permission,
        Self::MethodNotBridged,
    ];
}

/// A JSON-RPC error object, wire-compatible with the agent protocol's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BridgeError {
    /// JSON-RPC error code.
    pub code: i64,
    /// Human-readable message.
    pub message: String,
    /// `{ code: <regia code>, hint, ... }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl BridgeError {
    /// An error with a Regia code and a fix hint.
    pub fn new(code: i64, regia_code: &str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(json!({ "code": regia_code, "hint": hint.into() })),
        }
    }

    /// A `web_bridge_denied` refusal with its reason.
    pub fn denied(reason: DenyReason, message: impl Into<String>) -> Self {
        let mut err = Self::new(
            RPC_PERMISSION_DENIED,
            WEB_BRIDGE_DENIED,
            message,
            "see book/agents/web-games.md: attach through `regia_web_bridge` with this run's token, an allowlisted origin and the selected frame",
        );
        err.insert("reason", Value::String(reason.name().into()));
        err
    }

    /// Bad or missing parameters (`F0002`, as the native protocol answers).
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(
            RPC_INVALID_PARAMS,
            "F0002",
            message,
            "check the method's parameters in book/agents/web-games.md",
        )
    }

    /// The facade has no such method (`F0004`-style not found answered as JSON-RPC -32601).
    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            RPC_METHOD_NOT_FOUND,
            "method_not_found",
            format!("the browser facade has no method `{method}`"),
            "call agent.schema through the bridge for the methods this page offers",
        )
    }

    /// A feature this browser or build does not have.
    pub fn unsupported(regia_code: &str, message: impl Into<String>) -> Self {
        Self::new(
            RPC_UNSUPPORTED,
            regia_code,
            message,
            "web.capabilities lists what this page supports",
        )
    }

    /// A devtools transport failure.
    pub fn devtools(message: impl Into<String>) -> Self {
        Self::new(
            RPC_INTERNAL_ERROR,
            WEB_DEVTOOLS_FAILED,
            message,
            "check that the browser is running with its devtools endpoint on a loopback port",
        )
    }

    /// The Regia code in `data.code`, if any.
    #[must_use]
    pub fn regia_code(&self) -> Option<&str> {
        self.data.as_ref()?.get("code")?.as_str()
    }

    /// The `data.reason` of a `web_bridge_denied` error, if any.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        self.data.as_ref()?.get("reason")?.as_str()
    }

    /// Adds a field to `data`.
    pub fn insert(&mut self, key: &str, value: Value) {
        if let Some(Value::Object(data)) = self.data.as_mut() {
            data.insert(key.into(), value);
        }
    }
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.regia_code() {
            Some(code) => write!(f, "{code}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for BridgeError {}

/// Whether `code` is a well-formed protocol code: non-empty lowercase ASCII, digits and `_`.
#[must_use]
pub fn is_protocol_code(code: &str) -> bool {
    !code.is_empty()
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_and_reason_is_lowercase_ascii() {
        for code in ALL_CODES {
            assert!(is_protocol_code(code), "{code}");
        }
        for reason in DenyReason::ALL {
            assert!(is_protocol_code(reason.name()), "{reason:?}");
            let wire = serde_json::to_value(reason).unwrap_or_default();
            assert_eq!(wire.as_str(), Some(reason.name()));
        }
        assert!(!is_protocol_code("Web_Denied"));
        assert!(!is_protocol_code(""));
    }

    #[test]
    fn denied_carries_code_and_reason() {
        let err = BridgeError::denied(DenyReason::TokenMismatch, "wrong token");
        assert_eq!(err.code, RPC_PERMISSION_DENIED);
        assert_eq!(err.regia_code(), Some(WEB_BRIDGE_DENIED));
        assert_eq!(err.reason(), Some("token_mismatch"));
    }
}
