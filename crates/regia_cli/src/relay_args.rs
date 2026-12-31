// SPDX-License-Identifier: MPL-2.0
//! The command line of `regia-relay` (ADR-16839). It lives in the library so the server package's
//! unit test parses the `regia-relay.service` ExecStart with the same parser the binary runs.

use std::path::PathBuf;

use clap::Parser;

/// `regia-relay [--config PATH] [--bind IP[:PORT]] [--status-every SECONDS] [--status-json]`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "regia-relay", about = "Self-hosted relay for online sessions")]
pub struct RelayArgs {
    /// Config file with the `[relay]` section of `hub.toml`. Without this flag the relay reads
    /// `regia-relay.toml` in the working directory, or uses the built-in defaults when there is none.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// UDP listen address, `IP` or `IP:PORT`. Overrides `relay.bind` (and `relay.port`) in the
    /// file. Port 0 takes a free port; the first status line names it.
    #[arg(long, value_name = "IP[:PORT]")]
    pub bind: Option<String>,
    /// Seconds between two status lines on stdout.
    #[arg(long, value_name = "SECONDS", default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=86_400))]
    pub status_every: u32,
    /// Print every status line as one JSON object.
    #[arg(long)]
    pub status_json: bool,
}
