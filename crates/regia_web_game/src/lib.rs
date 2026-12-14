// SPDX-License-Identifier: MPL-2.0
//! `regia_web_game`: the browser game host and its shared native fixture (`docs/specs/141-web-games.md`
//! §§ 1, 2.1, 4, 11; plan row W01; ADR-11334).
//!
//! Regia games run in browsers through this crate, not through the product viewer (`regia_web`). It holds
//! the parts every browser game needs and that later browser lanes build on:
//!
//! - [`host`]: [`WebGameHost`], one game [`regia_app::App`] driven by host frame callbacks, with fixed
//!   ticks kept apart from the display cadence and a teardown after which no callback or late
//!   completion ticks the game;
//! - [`tasks`]: the bounded cooperative [`TaskQueue`] (no `block_on`, no threads), cancellation and the
//!   [`oneshot`] completion ports browser callbacks deliver through;
//! - [`seams`]: the asynchronous [`seams::ByteSource`] and [`seams::SaveStorage`] interfaces the asset and
//!   storage lanes implement, with in-memory test doubles;
//! - [`fixture`]: [`WebFixturePlugin`], the game plugin the native harness and the browser host share;
//! - [`edges`]: the audit that refuses native-only crates in the browser dependency graph and names the
//!   chain that reaches them.
//!
//! On `wasm32-unknown-unknown` the crate is also the wasm-bindgen module: `start_fixture` (async),
//! `WebGame::destroy`, `teardown` (async) and the development self-test `run_self_test`. Everything else
//! builds and is tested natively.
//!
//! The graph is the core ECS/app/platform graph only (W01 core proof): the renderer, audio and assets
//! are ported by the P2 lanes, and nothing here reports them as available. Agent page:
//! `book/agents/web-games.md`.

pub mod edges;
pub mod fixture;
pub mod host;
pub mod seams;
pub mod tasks;
#[cfg(target_arch = "wasm32")]
mod web;

pub use fixture::{FixtureCounters, WebFixturePlugin};
pub use host::{FrameOutcome, FrameToken, HostConfig, HostState, HostStats, Refusal, WebGameHost};
pub use tasks::{CancelToken, Completion, CompletionPort, LateCompletions, TaskQueue, oneshot, yield_now};
#[cfg(target_arch = "wasm32")]
pub use web::{WebGame, run_self_test, start_fixture, teardown};

/// Lowercase agent-protocol error codes this crate reports (`book/agents/web-games.md`).
pub const ERROR_CODES: &[&str] = &[
    "web_unsupported",
    "web_asset_missing",
    "web_asset_too_large",
    "web_asset_integrity",
    "web_asset_offline",
    "web_asset_denied",
    "web_storage_quota",
    "web_storage_unavailable",
    "web_storage_corrupt",
    "web_storage_invalid_slot",
];
