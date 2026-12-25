// SPDX-License-Identifier: MPL-2.0
//! The load bot and the headless load server (ADR-16178, `book/user-guide/stress-test-rehearsal.md`):
//! rehearse a public multiplayer stress test on one machine before players arrive.
//!
//! - [`fleet`]: N headless clients built on `regia_net`'s public client API ([`regia_net::prelude::NetClient`],
//!   and [`regia_net::server_host::JoinPath`] for joins through a relay), joining and leaving on a
//!   [`schedule`], each with its own loss, latency and jitter, sending inputs from a [`input::BotInput`]
//!   at the server's tick rate.
//! - [`server`]: an ECS-free dedicated server that replicates an army of units ([`game::Army`]) so the
//!   bots load something real, and measures its tick cost, bandwidth per client, joins, refusals and
//!   disconnect reasons.
//! - [`stats`]: nearest-rank percentiles, the resident set size, and the text table.
//! - [`config`]: the bot's TOML file and command-line flags.
//! - [`addr`]: target checks. The bot connects only to the address it is given (default
//!   `127.0.0.1:7777`), resolves no host names, and warns when the target is neither loopback nor a
//!   private range. Nothing here sends anything anywhere else.
//!
//! The `net_load_bot` and `net_load_server` binaries are thin command-line shells over these modules.

pub mod addr;
pub mod config;
pub mod fleet;
pub mod game;
pub mod input;
pub mod schedule;
pub mod server;
pub mod stats;

pub use addr::{AddrScope, listen_warning, parse_target, scope, target_warning};
pub use config::{LinkGroup, LinkProfile, LoadConfig, ProcessFlags};
pub use fleet::{
    BotSocket, ClientRow, CountingSocket, Fleet, FleetConfig, FleetRoute, FleetSummary, SocketCounts,
    SocketFactory, end_code, shard_bots,
};
pub use game::{Army, LoadGame, LoadInput, SnapshotHeader, decode_snapshot};
pub use input::{BotInput, LoadInputs, RandomWalk, Scripted};
pub use schedule::{Schedule, ScheduleAction, ScheduleEvent};
pub use server::{LoadServer, LoadServerConfig, ServerSummary};
pub use stats::{Quantiles, Rss, nearest_rank, read_rss, render_table};
