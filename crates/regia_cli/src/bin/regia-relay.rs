// SPDX-License-Identifier: MPL-2.0
//! The standalone relay process (ADR-16839). Reads the `[relay]` section of a `hub.toml`-shaped
//! file, relays until SIGTERM or SIGINT (Ctrl+C on Windows), and drains on the way out.
//!
//! Stdout holds the status lines only. Exit codes: 0 after a clean stop, 2 for a wrong command
//! line or config file, 3 when the port cannot be bound.

use std::io::Write;
use std::process::ExitCode;

use clap::Parser;
use regia_cli::relay_args::RelayArgs;
use regia_cli::relay_loop::{
    RelayProcess, RelayStatusLine, ServeEvent, ServerStop, load_relay_config, open_relay, relay_listen_addr,
    serve,
};
use regia_net::server_host::signals::HostSignals;

fn main() -> ExitCode {
    match run(&RelayArgs::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => stop.report(),
    }
}

fn run(args: &RelayArgs) -> Result<(), ServerStop> {
    let mut doc = load_relay_config(args.config.as_deref())?;
    let wanted = relay_listen_addr(&mut doc, args.bind.as_deref())?;
    let relay = open_relay(wanted, &doc.relay, wanted.port())?;
    let listen = relay
        .local_addr()
        .map_err(|e| ServerStop::Bind(format!("relay.bind: expected a bound address ({e})")))?
        .to_string();
    let mut process = RelayProcess::new(relay);
    let ports = process.status().ports;
    if ports < usize::from(doc.relay.allocation_cap) {
        eprintln!(
            "relay.allocation_cap: {} configured, {ports} ports bound (check the open-file limit)",
            doc.relay.allocation_cap
        );
    }
    // The handlers go in before the first line, so a supervisor that saw it can already stop us.
    let signals = HostSignals::new();
    if let Err(err) = signals.install_os_handlers() {
        eprintln!("signals: {err}");
    }

    let print = |process: &RelayProcess<_>, state: &'static str, now_ms: u64| {
        let line = RelayStatusLine {
            state,
            listen: listen.clone(),
            uptime_s: now_ms / 1000,
            relay: process.status(),
        };
        print_line(&if args.status_json {
            line.json()
        } else {
            line.to_string()
        });
    };
    print(&process, "listening", 0);
    let every_ms = u64::from(args.status_every) * 1000;
    let mut next_status_ms = every_ms;
    let mut last_ms = 0;
    serve(&mut process, &signals, |process, event| match event {
        ServeEvent::Tick(now_ms) => {
            last_ms = now_ms;
            if now_ms >= next_status_ms {
                next_status_ms = now_ms.saturating_add(every_ms);
                let state = if process.is_draining() {
                    "draining"
                } else {
                    "serving"
                };
                print(process, state, now_ms);
            }
        }
        ServeEvent::Draining => print(process, "draining", last_ms),
        ServeEvent::Stopped => print(process, "stopped", last_ms),
    });
    Ok(())
}

/// Writes one line to stdout. A closed pipe is ignored: the relay keeps serving.
fn print_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}
