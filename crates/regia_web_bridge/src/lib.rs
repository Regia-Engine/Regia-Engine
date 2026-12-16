// SPDX-License-Identifier: MPL-2.0
//! Development-only agent bridge for browser games (spec 141 § 10, ADR-11328).
//!
//! An agent drives a Regia game running in a browser with the agent protocol it already knows
//! (`agent.hello`, `agent.schema`, `play.step`, `play.wait_until`, `play.expect`,
//! `play.inject_input`, `seeing.screenshot`) plus the `web.*` status methods. The page never
//! listens on a socket and there is no MCP server in the browser:
//!
//! ```text
//!  agent ── JSON-RPC ──► native adapter (WebBridge) ── CDP Runtime.evaluate / WebDriver execute/async ──►
//!        window.regiaAgent.call(frame)  (facade, Rust wasm, development packages only)
//! ```
//!
//! - [`policy`]: per-run token, origin allowlist, exact frame, permissions, loopback checks.
//! - [`wire`]: the bridge envelope around unchanged JSON-RPC requests (ids preserved).
//! - [`facade`]: the page side, target independent; [`facade::WebGameHost`] is what the browser
//!   game host implements.
//! - `devtools` (native): the adapter and its CDP, WebDriver and in-process transports.
//! - [`audit`]: proves a shipping package carries none of it.
//! - [`status`]: the `web.*` answers.
//!
//! Error codes are in [`error`] and `book/agents/web-games.md`.

pub mod audit;
pub mod base64;
#[cfg(not(target_arch = "wasm32"))]
pub mod devtools;
pub mod error;
pub mod facade;
#[cfg(all(target_arch = "wasm32", feature = "facade-js"))]
pub mod js;
pub mod methods;
pub mod policy;
pub mod status;
pub mod wire;

pub use error::{BridgeError, DenyReason};
pub use facade::{Facade, WebGameHost};
pub use policy::{BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist};
