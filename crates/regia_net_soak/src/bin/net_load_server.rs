// SPDX-License-Identifier: MPL-2.0
//! `net_load_server`: the headless dedicated server for stress-test rehearsals (ADR-16178).
//!
//! Runs `regia_net`'s ECS-free server with an army of replicated units on a real UDP socket, direct
//! or registered with a relay, and writes a JSON summary and a text table when the run ends.
//! See `book/user-guide/stress-test-rehearsal.md`.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regia_net::prelude::*;
use regia_net::relay::{RelayConfig, RelayServer, RelayStatus};
use regia_net::server_host::{JoinTicket, RelayRegistrar, relay_split};
use regia_net_soak::load::config::{DEFAULT_PORT, parse_crypto};
use regia_net_soak::load::{LoadServer, LoadServerConfig, listen_warning, parse_target};

const USAGE: &str = "\
net_load_server: headless regia_net load server (ECS-free core, replicated unit army)

  --bind ADDR             listen address                       (default 127.0.0.1:7777)
  --max-peers N           peer cap                             (default 256)
  --tick-hz N             ticks per second, 1..=240            (default 30)
  --units N               units replicated                     (default 200)
  --units-per-tick N      units per snapshot                   (default 64)
  --duration-s S          stop after S seconds                 (default 60)
  --exit-when-empty-s S   stop S seconds after the last peer left (once one joined)
  --relay ADDR            register with this relay and print a join code
  --relay local[:PORT]    host a relay in this process on 127.0.0.1 (default port 7780)
  --code-file PATH        write the join code here
  --crypto MODE           off | auto | required                (default auto)
  --summary PATH          write the JSON summary here
";

/// Port of `--relay local` when none is given.
const LOCAL_RELAY_PORT: u16 = 7780;

struct Args {
    bind: SocketAddr,
    config: LoadServerConfig,
    duration_ms: u64,
    exit_when_empty_ms: Option<u64>,
    relay: Option<String>,
    code_file: Option<String>,
    summary: Option<String>,
}

fn seconds_ms(text: &str, flag: &str) -> Result<u64, String> {
    let s: f64 = text
        .parse()
        .map_err(|_| format!("{flag}: `{text}` is not a number"))?;
    if !(s.is_finite() && s >= 0.0) {
        return Err(format!("{flag}: must be >= 0"));
    }
    Ok((s * 1000.0).round() as u64)
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut out = Args {
        bind: parse_target("127.0.0.1:7777", DEFAULT_PORT)?,
        config: LoadServerConfig::default(),
        duration_ms: 60_000,
        exit_when_empty_ms: None,
        relay: None,
        code_file: None,
        summary: None,
    };
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = || {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        let num = |text: String| -> Result<u64, String> {
            text.parse()
                .map_err(|_| format!("{flag}: `{text}` is not a number"))
        };
        // A value outside the range is refused rather than clamped, so the run is the one asked for.
        let ranged = |text: String, lo: u64, hi: u64| -> Result<u64, String> {
            let n = num(text)?;
            if (lo..=hi).contains(&n) {
                Ok(n)
            } else {
                Err(format!("{flag}: {n} is outside {lo}..={hi}"))
            }
        };
        let max16 = u64::from(u16::MAX);
        match flag {
            "--bind" => {
                // A listen address may be the unspecified address (every interface).
                let text = value()?;
                out.bind = text
                    .parse()
                    .or_else(|_| parse_target(&text, DEFAULT_PORT))
                    .map_err(|e| format!("--bind: {e}"))?;
            }
            "--max-peers" => out.config.max_peers = ranged(value()?, 1, max16)? as usize,
            "--tick-hz" => out.config.tick_rate_hz = ranged(value()?, 1, 240)? as u32,
            "--units" => out.config.units = ranged(value()?, 0, max16)? as u16,
            "--units-per-tick" => out.config.units_per_tick = ranged(value()?, 1, max16)? as u16,
            "--duration-s" => out.duration_ms = seconds_ms(&value()?, flag)?,
            "--exit-when-empty-s" => out.exit_when_empty_ms = Some(seconds_ms(&value()?, flag)?),
            "--relay" => out.relay = Some(value()?),
            "--code-file" => out.code_file = Some(value()?),
            "--crypto" => out.config.crypto = parse_crypto(&value()?)?,
            "--summary" => out.summary = Some(value()?),
            other => return Err(format!("unknown flag `{other}` (try --help)")),
        }
        i += 1;
    }
    Ok(out)
}

/// A relay hosted on its own thread; its status is shared for the summary.
struct LocalRelayThread {
    addr: SocketAddr,
    status: Arc<Mutex<RelayStatus>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LocalRelayThread {
    fn start(port: u16, max_peers: usize) -> std::io::Result<Self> {
        let clients = u32::try_from(max_peers).unwrap_or(u32::MAX).saturating_add(8);
        let config = RelayConfig {
            allocation_ports: u16::try_from(clients).unwrap_or(u16::MAX).saturating_add(8),
            max_clients_per_host: clients,
            max_allocations_per_ip: clients.saturating_add(8),
            ..RelayConfig::default()
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut relay = RelayServer::bind(addr, config, RELAY_SEED)?;
        let addr = relay.local_addr()?;
        let status = Arc::new(Mutex::new(relay.status()));
        let stop = Arc::new(AtomicBool::new(false));
        let (status2, stop2) = (status.clone(), stop.clone());
        let handle = std::thread::Builder::new()
            .name("load-relay".to_owned())
            .spawn(move || {
                let start = Instant::now();
                let mut last_status = 0;
                while !stop2.load(Ordering::Relaxed) {
                    let now = start.elapsed().as_millis() as u64;
                    relay.update(now);
                    if now >= last_status + 250 {
                        last_status = now;
                        if let Ok(mut s) = status2.lock() {
                            *s = relay.status();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                if let Ok(mut s) = status2.lock() {
                    *s = relay.status();
                }
            })?;
        Ok(Self {
            addr,
            status,
            stop,
            handle: Some(handle),
        })
    }

    fn finish(mut self) -> Option<RelayStatus> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.status.lock().ok().map(|s| s.clone())
    }
}

/// The hosted relay's seed (its cookie and allocation secrets derive from it); a rehearsal relay
/// on loopback needs no unpredictability.
const RELAY_SEED: u64 = 0x5eed_0f10_ad00_0001;

fn run(args: Args) -> Result<(), String> {
    if let Some(w) = listen_warning(args.bind) {
        eprintln!("net_load_server: warning: {w}");
    }
    let socket = UdpTransport::bind(args.bind).map_err(|e| format!("bind {}: {e}", args.bind))?;
    let local = socket.local_addr().map_err(|e| e.to_string())?;
    let mut local_relay = None;
    let relay_addr = match args.relay.as_deref() {
        None => None,
        Some(text) if text == "local" || text.starts_with("local:") => {
            let port = match text.strip_prefix("local:") {
                Some(p) => p.parse().map_err(|_| format!("--relay {text}: bad port"))?,
                None => LOCAL_RELAY_PORT,
            };
            let relay = LocalRelayThread::start(port, args.config.max_peers)
                .map_err(|e| format!("local relay on port {port}: {e}"))?;
            let addr = relay.addr;
            local_relay = Some(relay);
            println!("relay: local {addr}");
            Some(addr)
        }
        Some(text) => Some(parse_target(text, DEFAULT_PORT).map_err(|e| format!("--relay: {e}"))?),
    };
    let (mut server, mut registrar) = match relay_addr {
        None => {
            let server = LoadServer::new(
                Box::new(socket) as Box<dyn DatagramSocket + Send>,
                args.config.clone(),
                None,
            );
            (server, None)
        }
        Some(relay) => {
            let (game, control) = relay_split(socket, relay);
            let mut server = LoadServer::new(
                Box::new(game) as Box<dyn DatagramSocket + Send>,
                args.config.clone(),
                None,
            );
            server.net_mut().add_relay_ip(relay.ip());
            let ticket = JoinTicket::from_game_socket(server.net().server_key());
            // Relay-only: the host's address is hidden, so every bot's traffic crosses the relay,
            // which is what a relay rehearsal measures (a direct race would bypass it on a LAN).
            let registrar = RelayRegistrar::new(Box::new(control), relay, &ticket)
                .map_err(|e| e.to_string())?
                .relay_only();
            (server, Some(registrar))
        }
    };
    println!("listening: {local}");
    match server.net().server_key() {
        Some(key) => println!("server key: {key}"),
        None => println!("server key: none (crypto off)"),
    }
    let start = Instant::now();
    let mut code_printed = false;
    let mut empty_since: Option<u64> = None;
    let mut last_progress = 0;
    let end_ms = loop {
        let now = start.elapsed().as_millis() as u64;
        server.step(now);
        if let Some(r) = registrar.as_mut()
            && r.update(now)
            && !code_printed
            && let Some(code) = r.join_code()
        {
            code_printed = true;
            println!("join code: {code}");
            if let Some(path) = &args.code_file
                && let Err(e) = std::fs::write(path, code)
            {
                eprintln!("net_load_server: write {path}: {e}");
            }
        }
        if now >= last_progress + 5_000 {
            last_progress = now;
            println!(
                "t={:.0}s peers={} joins={} ticks={}",
                now as f64 / 1000.0,
                server.peers(),
                server.joins(),
                server.ticks()
            );
        }
        if now >= args.duration_ms {
            break now;
        }
        if let Some(wait) = args.exit_when_empty_ms {
            if server.peers() == 0 && server.joins() > 0 {
                let since = *empty_since.get_or_insert(now);
                if now >= since + wait {
                    break now;
                }
            } else {
                empty_since = None;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    if let Some(relay) = local_relay
        && let Some(status) = relay.finish()
    {
        server.set_relay_status(status);
    }
    let summary = server.summary(end_ms);
    println!("{}", summary.table());
    if let Some(path) = &args.summary {
        let json = serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("write {path}: {e}"))?;
        println!("summary: {path}");
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match parse_args(&args).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("net_load_server: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn out_of_range_flags_are_refused_not_clamped() {
        let ok = parse(&["--tick-hz", "60", "--bind", "0.0.0.0:7000"]).expect("valid flags");
        assert_eq!(ok.config.tick_rate_hz, 60);
        assert!(ok.bind.ip().is_unspecified());
        for (args, needle) in [
            (&["--tick-hz", "0"][..], "--tick-hz: 0 is outside 1..=240"),
            (&["--tick-hz", "1000"][..], "--tick-hz: 1000 is outside"),
            (&["--units", "70000"][..], "--units: 70000 is outside"),
            (&["--units-per-tick", "0"][..], "--units-per-tick: 0 is outside"),
            (&["--max-peers", "0"][..], "--max-peers: 0 is outside"),
            (&["--tick-hz", "fast"][..], "is not a number"),
        ] {
            let err = parse(args).err().unwrap_or_default();
            assert!(err.contains(needle), "{args:?}: {err}");
        }
    }
}
