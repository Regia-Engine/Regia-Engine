// SPDX-License-Identifier: MPL-2.0
//! The bridge's own envelope (ADR-11328): JSON text handed to `window.regiaAgent.call` by a devtools
//! evaluation and returned the same way. It wraps an unchanged JSON-RPC 2.0 agent request; no
//! existing agent wire or content format changes.
//!
//! The native adapter numbers calls with its own `seq`; the client's JSON-RPC `id` travels inside
//! `request` untouched and comes back in `response`, so request ids are preserved end to end.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::BridgeError;

/// Version of the bridge envelope. The facade refuses a frame of another major version.
pub const BRIDGE_PROTOCOL: &str = "regia-web-bridge/1";

/// Largest frame text accepted on either side (the screenshot reply is the large one).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// A frame from the native adapter to the facade.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToPage {
    /// First frame of a run: sets the facade's token. The facade first compares `origin` and `frame`
    /// with its own and refuses a mismatch (`origin_not_allowed`, `frame_mismatch`) without binding,
    /// so a mis-aimed attach never claims the page. Accepted once; a different token later is
    /// refused (`token_already_set`).
    Authorize {
        /// [`BRIDGE_PROTOCOL`].
        protocol: String,
        /// This run's token.
        token: String,
        /// The page origin the adapter verified against its allowlist.
        origin: String,
        /// The frame label the adapter targeted (`FrameSelector::label`).
        frame: String,
    },
    /// One agent request.
    Call {
        /// [`BRIDGE_PROTOCOL`].
        protocol: String,
        /// The run's token (omitted = `token_missing`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// Adapter-side call number, unique per run.
        seq: u64,
        /// The page origin the adapter verified (the facade compares it with its own).
        origin: String,
        /// The frame label the adapter targeted (`FrameSelector::label`).
        frame: String,
        /// The client's JSON-RPC request, unchanged.
        request: Value,
        /// How long, in page-clock milliseconds from the page's last frame before the call
        /// arrived, the page keeps the call before it drops it as if cancelled (ADR-12382). The
        /// adapter sends the time it will spend on the call and its cancel, so a call whose cancel
        /// cannot reach the page (a dead devtools link) still stops by the caller's deadline.
        /// Omitted: no lease (an older adapter).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease_ms: Option<f64>,
    },
    /// The caller gave up on call `seq`: drop it and answer `web_request_cancelled`.
    Cancel {
        /// [`BRIDGE_PROTOCOL`].
        protocol: String,
        /// The run's token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// The call to cancel.
        seq: u64,
    },
}

/// A frame from the facade back to the native adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FromPage {
    /// The authorize frame was accepted.
    Authorized {
        /// The facade's origin (`location.origin`).
        origin: String,
        /// The facade's frame label.
        frame: String,
    },
    /// The reply of one call (a `call` evaluation resolves when its call completes, which for
    /// fixed steps and waits is a later frame).
    Reply(Reply),
    /// A cancel frame was handled; `cancelled` says whether the call was still pending.
    Cancelled {
        /// The call named by the cancel frame.
        seq: u64,
        /// Whether it was pending (its own evaluation then resolves with `web_request_cancelled`).
        cancelled: bool,
    },
    /// The frame itself was refused (bad token, origin, frame or envelope).
    Refused {
        /// The refusal.
        error: BridgeError,
    },
}

/// One completed call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    /// The adapter's call number.
    pub seq: u64,
    /// The JSON-RPC response (its `id` is the client's request id).
    pub response: Value,
}

/// Parses a frame text, with the size cap.
pub fn parse_frame<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, BridgeError> {
    if text.len() > MAX_FRAME_BYTES {
        return Err(BridgeError::invalid_params(format!(
            "bridge frame of {} bytes is over the {MAX_FRAME_BYTES}-byte cap",
            text.len()
        )));
    }
    serde_json::from_str(text).map_err(|e| BridgeError::invalid_params(format!("bad bridge frame: {e}")))
}

/// A JSON-RPC success response.
#[must_use]
pub fn rpc_ok(id: &Value, result: Value) -> Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// A JSON-RPC error response.
#[must_use]
pub fn rpc_err(id: &Value, error: &BridgeError) -> Value {
    serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_cap() {
        let call = ToPage::Call {
            protocol: BRIDGE_PROTOCOL.into(),
            token: None,
            seq: 7,
            origin: "http://127.0.0.1:8080".into(),
            frame: "top".into(),
            request: serde_json::json!({ "jsonrpc": "2.0", "id": "a-1", "method": "agent.hello" }),
            lease_ms: None,
        };
        let text = serde_json::to_string(&call).expect("encode");
        assert!(
            !text.contains("\"token\""),
            "a missing token is omitted, not null"
        );
        assert!(
            !text.contains("\"lease_ms\""),
            "a missing lease is omitted, not null"
        );
        let back: ToPage = parse_frame(&text).expect("decode");
        assert_eq!(back, call);
        let huge = "x".repeat(MAX_FRAME_BYTES + 1);
        assert!(parse_frame::<ToPage>(&huge).is_err());
        assert!(parse_frame::<ToPage>("{\"kind\":\"launch\"}").is_err());
    }
}
