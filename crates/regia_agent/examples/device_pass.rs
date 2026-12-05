// SPDX-License-Identifier: MPL-2.0
//! The iOS device pass driver (spec 140 § 9 rung 5): drives a game that a dev launch started on a
//! phone or tablet with the LAN agent listener (`h<host>`, spec 140 § 6.5), over Wi-Fi, through
//! [`Client::connect_remote`]. Every answer is written raw to `<out_dir>`, so a field this driver
//! does not read is still in the record.
//!
//! ```sh
//! cargo run -p regia_agent --example device_pass -- <device-ip:port> <token> <out_dir> \
//!     [--soak-minutes N] [--profile MobileLow] [--call METHOD JSON]... [--watch-secs N] [--drill N]
//! ```
//!
//! A loopback `<ip:port>` (`127.0.0.1`) connects with [`Client::connect`] instead, for the
//! Simulator comparison run over its loopback listener.
//!
//! Steps: connect (retrying for 90 s while the app starts and the user answers the local network
//! prompt), `agent.hello`, wait for frame 120, two `seeing.screenshot`s 1.5 s apart (PNG files and
//! the centre pixel), optional `render.set_profile`, each `--call` (any agent method with its JSON
//! params, in order; for example `thermal.set_override` to drive the governor's render scale), then `--soak-minutes` rounds of
//! `play.hitch_report` (60 s each) with `memory.report`, `thermal.get`, `platform.power_state`,
//! `lifecycle.get` and `render.get_frame_stats` after each round (`soak.jsonl`), then
//! `lifecycle.drill` (`--drill` cycles). `--watch-secs` polls `lifecycle.get` and the window size
//! once a second and prints every change, for a real background or rotation done meanwhile (the app
//! is unreachable while iOS has it suspended: those seconds print `unreachable`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use regia_agent::client::Client;
use serde_json::{Value, json};

struct Options {
    addr: SocketAddr,
    token: String,
    out: PathBuf,
    soak_minutes: u64,
    profile: Option<String>,
    calls: Vec<(String, Value)>,
    watch_secs: u64,
    drill: u64,
}

fn parse() -> Result<Options, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [addr, token, out, ..] = args.as_slice() else {
        return Err("usage: device_pass <ip:port> <token> <out_dir> [--soak-minutes N] [--profile P] [--call METHOD JSON]... [--watch-secs N] [--drill N]".into());
    };
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let number = |name: &str, default: u64| -> Result<u64, String> {
        flag(name).map_or(Ok(default), |v| {
            v.parse().map_err(|_| format!("{name} needs a number"))
        })
    };
    let mut calls = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if arg == "--call" {
            let (Some(method), Some(params)) = (args.get(i + 1), args.get(i + 2)) else {
                return Err("--call needs METHOD and JSON".into());
            };
            let params = serde_json::from_str(params).map_err(|e| format!("--call {method}: {e}"))?;
            calls.push((method.clone(), params));
        }
    }
    Ok(Options {
        addr: addr.parse().map_err(|e| format!("{addr}: {e}"))?,
        token: token.clone(),
        out: PathBuf::from(out),
        soak_minutes: number("--soak-minutes", 0)?,
        profile: flag("--profile").cloned(),
        calls,
        watch_secs: number("--watch-secs", 0)?,
        drill: number("--drill", 0)?,
    })
}

fn stamp(start: Instant) -> String {
    format!("[{:7.1}s]", start.elapsed().as_secs_f64())
}

fn save(out: &Path, name: &str, value: &Value) {
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    if let Err(err) = std::fs::write(out.join(name), text) {
        eprintln!("cannot write {name}: {err}");
    }
}

/// A device over Wi-Fi through [`Client::connect_remote`]; a loopback address (the Simulator's
/// loopback listener, for the comparison run) through [`Client::connect`].
fn dial(opts: &Options) -> Result<Client, regia_agent::client::ClientError> {
    if opts.addr.ip().is_loopback() {
        Client::connect(&format!("ws://{}", opts.addr), &opts.token)
    } else {
        Client::connect_remote(opts.addr, &opts.token)
    }
}

fn connect(opts: &Options, start: Instant, patience: Duration) -> Result<Client, String> {
    let deadline = Instant::now() + patience;
    loop {
        match dial(opts) {
            Ok(mut client) => {
                let _ = client.set_read_timeout(Some(Duration::from_secs(90)));
                return Ok(client);
            }
            Err(err) if Instant::now() < deadline => {
                eprintln!("{} connect {}: {err} (retrying)", stamp(start), opts.addr);
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(err) => return Err(format!("connect {}: {err}", opts.addr)),
        }
    }
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let bytes: Vec<u8> = text
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let (mut acc, mut bits) = (0_u32, 0_u32);
    for b in bytes {
        acc = (acc << 6) | u32::from(value(b)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn run(opts: &Options) -> Result<(), String> {
    let start = Instant::now();
    std::fs::create_dir_all(&opts.out).map_err(|e| format!("{}: {e}", opts.out.display()))?;
    let mut client = connect(opts, start, Duration::from_secs(90))?;
    let connected_after = start.elapsed();
    let call = |client: &mut Client, method: &str, params: Value| {
        client.call(method, params).map_err(|e| format!("{method}: {e}"))
    };

    let hello = call(&mut client, "agent.hello", json!({}))?;
    save(&opts.out, "hello.json", &hello);
    println!(
        "{} connected after {:.1} s: protocol {} frame {}",
        stamp(start),
        connected_after.as_secs_f64(),
        hello["protocol"],
        hello["frame"]
    );

    let wait = Instant::now();
    let mut frame = hello["frame"].as_u64().unwrap_or(0);
    while frame < 120 && wait.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(500));
        frame = call(&mut client, "agent.hello", json!({}))?["frame"]
            .as_u64()
            .unwrap_or(0);
    }
    println!("{} frame {frame} (wanted >= 120)", stamp(start));

    for (i, pause) in [(0, 0), (1, 1500)] {
        std::thread::sleep(Duration::from_millis(pause));
        let shot = call(&mut client, "seeing.screenshot", json!({ "target": "window" }))?;
        let png = shot["png_base64"].as_str().and_then(base64_decode);
        let mut meta = shot.clone();
        if let Some(map) = meta.as_object_mut() {
            map.remove("png_base64");
        }
        save(&opts.out, &format!("screenshot-{i}.json"), &meta);
        match png {
            Some(bytes) => {
                let path = opts.out.join(format!("agent-screenshot-{i}.png"));
                std::fs::write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                println!(
                    "{} seeing.screenshot {}x{} -> {} ({} bytes)",
                    stamp(start),
                    shot["width"],
                    shot["height"],
                    path.display(),
                    bytes.len()
                );
            }
            None => println!("{} seeing.screenshot returned no PNG: {meta}", stamp(start)),
        }
    }

    for method in [
        "render.get_profile",
        "platform.power_state",
        "thermal.get",
        "memory.report",
        "lifecycle.get",
    ] {
        match call(&mut client, method, json!({})) {
            Ok(v) => save(&opts.out, &format!("{method}.json"), &v),
            Err(err) => println!("{} {err}", stamp(start)),
        }
    }
    if let Some(profile) = &opts.profile {
        let set = call(&mut client, "render.set_profile", json!({ "preset": profile }))?;
        save(&opts.out, "render.set_profile.json", &set);
        println!("{} render.set_profile {profile}", stamp(start));
        std::thread::sleep(Duration::from_secs(2));
    }
    for (n, (method, params)) in opts.calls.iter().enumerate() {
        let answer = call(&mut client, method, params.clone())?;
        save(&opts.out, &format!("call-{n}-{method}.json"), &answer);
        println!("{} {method} {params} -> {answer}", stamp(start));
    }
    if !opts.calls.is_empty() {
        std::thread::sleep(Duration::from_secs(2));
    }

    let mut soak = String::new();
    for minute in 0..opts.soak_minutes {
        let hitch = call(
            &mut client,
            "play.hitch_report",
            json!({ "seconds": 60, "warmup_s": if minute == 0 { 2 } else { 0 }, "timeout_ms": 70_000 }),
        )?;
        let mut row = json!({ "minute": minute + 1, "t_s": start.elapsed().as_secs_f64(), "hitch": hitch });
        for method in [
            "memory.report",
            "thermal.get",
            "platform.power_state",
            "lifecycle.get",
            "render.get_frame_stats",
        ] {
            row[method] = call(&mut client, method, json!({})).unwrap_or_else(|e| json!({ "error": e }));
        }
        println!(
            "{} soak minute {}: frames {} p50 {} p99 {} longest {} ms; footprint {} available {} rss {}; thermal {}",
            stamp(start),
            minute + 1,
            hitch["frames"],
            hitch["p50_ms"],
            hitch["p99_ms"],
            hitch["longest_ms"],
            row["memory.report"]["process"]["footprint_bytes"],
            row["memory.report"]["process"]["available_bytes"],
            row["memory.report"]["process"]["rss_bytes"],
            row["thermal.get"]["reading"]
        );
        soak.push_str(&row.to_string());
        soak.push('\n');
        std::fs::write(opts.out.join("soak.jsonl"), &soak).map_err(|e| format!("soak.jsonl: {e}"))?;
    }

    if opts.drill > 0 {
        let queued = call(&mut client, "lifecycle.drill", json!({ "cycles": opts.drill }))?;
        save(&opts.out, "lifecycle.drill.json", &queued);
        std::thread::sleep(Duration::from_secs(3));
        let after = call(&mut client, "lifecycle.get", json!({}))?;
        save(&opts.out, "lifecycle.after_drill.json", &after);
        println!("{} lifecycle.drill {} -> {}", stamp(start), opts.drill, after);
    }

    if opts.watch_secs > 0 {
        watch(opts, start, client)?;
    }
    println!("{} done", stamp(start));
    Ok(())
}

/// Polls the lifecycle and the window size once a second, printing each change; reconnects when
/// the app comes back after iOS suspended it.
fn watch(opts: &Options, start: Instant, client: Client) -> Result<(), String> {
    let mut client = Some(client);
    let mut last = String::new();
    let mut log = String::new();
    let end = Instant::now() + Duration::from_secs(opts.watch_secs);
    while Instant::now() < end {
        let now = match client.as_mut() {
            Some(c) => {
                let life = c.call("lifecycle.get", json!({}));
                let shot = c.call("render.get_frame_stats", json!({}));
                match (life, shot) {
                    (Ok(life), Ok(stats)) => format!(
                        "state {} resumes {} audit_clean {} surface {}x{}",
                        life["state"],
                        life["resume_count"],
                        life["surface_audit"]["clean"],
                        stats["width"],
                        stats["height"]
                    ),
                    (Err(err), _) | (_, Err(err)) => {
                        client = None;
                        format!("unreachable ({err})")
                    }
                }
            }
            None => match dial(opts) {
                Ok(mut c) => {
                    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                    client = Some(c);
                    "reconnected".to_owned()
                }
                Err(_) => "unreachable".to_owned(),
            },
        };
        if now != last {
            let line = format!("{} {now}", stamp(start));
            println!("{line}");
            log.push_str(&line);
            log.push('\n');
            last = now;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    std::fs::write(opts.out.join("watch.log"), log).map_err(|e| format!("watch.log: {e}"))
}

fn main() -> ExitCode {
    let opts = match parse() {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    match run(&opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("device_pass: {err}");
            ExitCode::FAILURE
        }
    }
}
