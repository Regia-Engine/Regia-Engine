// SPDX-License-Identifier: MPL-2.0
//! Multi-seat offline log tools (ADR-14448): `regia logs merge` builds one timeline from several
//! seats' logs, `regia logs rss-trend` fits a memory slope per seat after a warmup, and
//! `regia net desync-bisect` names the first tick whose logged state hash differs across seats.
//! Every fixture is a generated session log in a fresh temp directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use regia_test_utils::temp::TempDir;
use serde_json::{Value, json};

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("run regia")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn json_of(out: &Output) -> Value {
    let text = stdout(out);
    serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("one JSON object: {e}\n{text}"))
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 temp path")
}

fn write(dir: &Path, rel: &str, lines: &[String]) -> PathBuf {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture folder");
    }
    let mut text = lines.join("\n");
    text.push('\n');
    std::fs::write(&path, text).expect("write fixture log");
    path
}

/// A session-log line in the engine's JSONL shape.
fn session_line(t_ms: f64, wall: &str, target: &str, msg: &str, fields: &Value) -> String {
    json!({
        "t_ms": t_ms,
        "wall": wall,
        "level": "INFO",
        "target": target,
        "msg": msg,
        "fields": fields,
        "span": [],
    })
    .to_string()
}

fn ticked(tick: u64, wall: &str, msg: &str) -> String {
    session_line(0.0, wall, "game::sim", msg, &json!({ "tick": tick }))
}

fn exit_code(out: &Output) -> Option<i32> {
    out.status.code()
}

fn seat_names(v: &Value) -> Vec<String> {
    v["seats"]
        .as_array()
        .expect("seats array")
        .iter()
        .map(|s| s["name"].as_str().expect("seat name").to_owned())
        .collect()
}

fn merged(v: &Value) -> Vec<(String, String)> {
    v["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .map(|l| {
            (
                l["seat"].as_str().expect("line seat").to_owned(),
                l["text"].as_str().expect("line text").to_owned(),
            )
        })
        .collect()
}

#[test]
fn merge_orders_by_tick_then_time() {
    let dir = TempDir::new("logs-merge-order");
    let a = write(
        &dir,
        "a.jsonl",
        &[
            ticked(3, "2026-01-02T00:00:03.000Z", "marker-a3"),
            ticked(1, "2026-01-02T00:00:01.500Z", "marker-a1"),
            session_line(
                0.0,
                "2026-01-02T00:00:00.500Z",
                "game::boot",
                "marker-a-boot",
                &json!({}),
            ),
            String::new(),
            "marker-a-plain".to_owned(),
        ],
    );
    let b = write(
        &dir,
        "b.log",
        &[
            ticked(1, "2026-01-02T00:00:01.000Z", "marker-b1"),
            ticked(2, "2026-01-02T00:00:02.000Z", "marker-b2"),
            "2026-01-02T00:00:00.250Z  INFO game: marker-b-boot".to_owned(),
            "tick=4 marker-b4".to_owned(),
        ],
    );
    let a_arg = format!("alpha={}", path_str(&a));
    let b_arg = format!("bravo={}", path_str(&b));

    let out = regia(&["logs", "merge", &a_arg, &b_arg, "--json"]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["schema"], "regia.logs.merge/1");
    assert_eq!(seat_names(&v), ["alpha", "bravo"]);
    let order: Vec<(String, &str)> = merged(&v)
        .into_iter()
        .map(|(seat, text)| {
            let marker = [
                "marker-a3",
                "marker-a1",
                "marker-a-boot",
                "marker-a-plain",
                "marker-b1",
                "marker-b2",
                "marker-b-boot",
                "marker-b4",
            ]
            .into_iter()
            .find(|m| {
                text.contains(&format!("{m}\"")) || text.ends_with(m) || text.contains(&format!("{m} "))
            })
            .unwrap_or_else(|| panic!("no marker in {text}"));
            (seat, marker)
        })
        .collect();
    let expected = [
        ("bravo", "marker-b1"),
        ("alpha", "marker-a1"),
        ("bravo", "marker-b2"),
        ("alpha", "marker-a3"),
        ("bravo", "marker-b4"),
        ("bravo", "marker-b-boot"),
        ("alpha", "marker-a-boot"),
        ("alpha", "marker-a-plain"),
    ];
    let expected: Vec<(String, &str)> = expected.iter().map(|(s, m)| ((*s).to_owned(), *m)).collect();
    assert_eq!(
        order, expected,
        "blank lines are skipped; ticked, then stamped, then the rest"
    );
    let ticks: Vec<Value> = v["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|l| l["tick"].clone())
        .collect();
    assert_eq!(
        ticks,
        [
            json!(1),
            json!(1),
            json!(2),
            json!(3),
            json!(4),
            json!(null),
            json!(null),
            json!(null)
        ]
    );

    let out = regia(&["logs", "merge", &a_arg, &b_arg]);
    assert_eq!(exit_code(&out), Some(0));
    let text = stdout(&out);
    let first = text.lines().next().expect("a merged line");
    assert!(
        first.starts_with("[bravo] "),
        "each line carries its seat: {first}"
    );
    assert!(first.contains("marker-b1"), "{first}");
    assert_eq!(text.lines().count(), 8, "{text}");
}

#[test]
fn merge_seat_name_from_layout() {
    let dir = TempDir::new("logs-merge-layout");
    let host = write(
        &dir,
        "run/host/session.jsonl",
        &[ticked(1, "2026-01-02T00:00:01.000Z", "h")],
    );
    let client = write(
        &dir,
        "run/client/session.jsonl",
        &[ticked(1, "2026-01-02T00:00:01.000Z", "c")],
    );
    let out = regia(&["logs", "merge", path_str(&host), path_str(&client), "--json"]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        seat_names(&json_of(&out)),
        ["host", "client"],
        "one folder per seat names the seat"
    );

    let s0 = write(&dir, "flat/seat0-server.log", &["tick 1 s0".to_owned()]);
    let s1 = write(&dir, "flat/seat1-client.log", &["tick 1 s1".to_owned()]);
    let out = regia(&["logs", "merge", path_str(&s0), path_str(&s1), "--json"]);
    assert_eq!(exit_code(&out), Some(0));
    assert_eq!(
        seat_names(&json_of(&out)),
        ["seat0", "seat1"],
        "a shared folder falls back to the seatN stem"
    );

    let x = write(&dir, "flat/match-east.log", &["tick 1 x".to_owned()]);
    let y = write(&dir, "flat/match-west.log", &["tick 1 y".to_owned()]);
    let out = regia(&["logs", "merge", path_str(&x), path_str(&y), "--json"]);
    assert_eq!(exit_code(&out), Some(0));
    assert_eq!(
        seat_names(&json_of(&out)),
        ["match-east", "match-west"],
        "otherwise the file stem"
    );

    let named = format!("left={}", path_str(&x));
    let out = regia(&["logs", "merge", &named, path_str(&y), "--json"]);
    assert_eq!(exit_code(&out), Some(0));
    assert_eq!(
        seat_names(&json_of(&out)),
        ["left", "match-west"],
        "NAME=PATH wins"
    );

    let out = regia(&["logs", "merge", path_str(&host), path_str(&host), "--json"]);
    assert_eq!(exit_code(&out), Some(2), "two seats with one name are refused");
    let v = json_of(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "logs_seat_name");
}

#[test]
fn merge_tick_range_and_grep() {
    let dir = TempDir::new("logs-merge-range");
    let mut lines: Vec<String> = (1..=6)
        .map(|t| {
            ticked(
                t,
                &format!("2026-01-02T00:00:0{t}.000Z"),
                &format!("step {t} fire"),
            )
        })
        .collect();
    lines.push(session_line(
        0.0,
        "2026-01-02T00:00:09.000Z",
        "game::net",
        "Fire unticked",
        &json!({}),
    ));
    lines.push("tick 3 Fire text".to_owned());
    let log = write(&dir, "solo/session.jsonl", &lines);

    let out = regia(&[
        "logs",
        "merge",
        path_str(&log),
        "--from-tick",
        "2",
        "--to-tick",
        "4",
        "--json",
    ]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    let ticks: Vec<Value> = v["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|l| l["tick"].clone())
        .collect();
    assert_eq!(
        ticks,
        [json!(2), json!(3), json!(3), json!(4), json!(null)],
        "inclusive range keeps unticked lines"
    );

    let out = regia(&["logs", "merge", path_str(&log), "--grep", "fire", "--json"]);
    assert_eq!(exit_code(&out), Some(0));
    let v = json_of(&out);
    let texts = merged(&v);
    assert_eq!(texts.len(), 6, "case-sensitive: {texts:?}");
    assert!(texts.iter().all(|(_, t)| t.contains("fire")));

    let out = regia(&[
        "logs",
        "merge",
        path_str(&log),
        "--grep",
        "^tick \\d+ Fire",
        "--from-tick",
        "3",
        "--to-tick",
        "3",
    ]);
    assert_eq!(exit_code(&out), Some(0));
    assert_eq!(stdout(&out).trim(), "[solo] tick 3 Fire text");

    let out = regia(&["logs", "merge", path_str(&log), "--grep", "nothing-matches-this"]);
    assert_eq!(exit_code(&out), Some(0), "an empty result is not an error");
    assert!(stdout(&out).is_empty());

    let target = dir.join("merged.txt");
    let out = regia(&[
        "logs",
        "merge",
        path_str(&log),
        "--to-tick",
        "1",
        "--output",
        path_str(&target),
    ]);
    assert_eq!(exit_code(&out), Some(0));
    assert!(stdout(&out).is_empty(), "--output prints nothing");
    let written = std::fs::read_to_string(&target).expect("merged file");
    assert!(written.starts_with("[solo] "), "{written}");
    assert!(written.contains("step 1 fire"), "{written}");
    assert!(!written.contains("step 2 fire"), "{written}");

    let out = regia(&[
        "logs",
        "merge",
        path_str(&log),
        "--from-tick",
        "5",
        "--to-tick",
        "4",
        "--json",
    ]);
    assert_eq!(exit_code(&out), Some(2));
    assert_eq!(json_of(&out)["error"]["code"], "logs_merge_range");
    let out = regia(&["logs", "merge", path_str(&log), "--grep", "(", "--json"]);
    assert_eq!(exit_code(&out), Some(2));
    assert_eq!(json_of(&out)["error"]["code"], "logs_merge_grep");
    let missing = dir.join("absent.jsonl");
    let out = regia(&["logs", "merge", path_str(&missing)]);
    assert_eq!(exit_code(&out), Some(2));
}

/// One frame summary per sample; `points` are (minutes since start, MiB resident).
fn rss_log(dir: &Path, rel: &str, points: &[(f64, f64)]) -> PathBuf {
    let lines: Vec<String> = points
        .iter()
        .map(|&(min, mib)| {
            let ms = min * 60_000.0;
            let secs = (min * 60.0).round() as u64;
            let wall = format!(
                "2026-01-02T{:02}:{:02}:{:02}.000Z",
                secs / 3600,
                (secs / 60) % 60,
                secs % 60
            );
            let rss = (mib * 1_048_576.0).round() as u64;
            session_line(
                ms,
                &wall,
                "regia::frame_summary",
                "frame summary",
                &json!({ "data": { "memory": { "rss_bytes": rss, "rss_peak_bytes": rss } } }),
            )
        })
        .collect();
    write(dir, rel, &lines)
}

fn seat<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["seats"]
        .as_array()
        .expect("seats")
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("seat {name} in {v}"))
}

#[test]
fn rss_trend_flags_leak_after_warmup() {
    let dir = TempDir::new("logs-rss-leak");
    let flat: Vec<(f64, f64)> = (0..=30).map(|m| (f64::from(m), 200.0)).collect();
    let leaky: Vec<(f64, f64)> = (0..=30)
        .map(|m| {
            (
                f64::from(m),
                if m < 5 {
                    200.0
                } else {
                    200.0 + 10.0 * f64::from(m - 5)
                },
            )
        })
        .collect();
    let steady = rss_log(&dir, "steady/session.jsonl", &flat);
    let leaking = rss_log(&dir, "leaky/session.jsonl", &leaky);

    let out = regia(&[
        "logs",
        "rss-trend",
        path_str(&steady),
        path_str(&leaking),
        "--json",
    ]);
    assert_eq!(exit_code(&out), Some(1), "a leaking seat fails: {}", stdout(&out));
    let v = json_of(&out);
    assert_eq!(v["schema"], "regia.logs.rss_trend/1");
    assert_eq!(v["leak"], true);
    assert_eq!(v["leak_mb_per_10min"], 50.0);
    assert_eq!(v["warmup_min"], 5.0);
    let leaky = seat(&v, "leaky");
    assert_eq!(leaky["leak"], true);
    assert_eq!(leaky["samples_used"], 26);
    let slope = leaky["slope_mb_per_10min"].as_f64().expect("slope");
    assert!((slope - 100.0).abs() < 1e-6, "{slope}");
    let steady = seat(&v, "steady");
    assert_eq!(steady["leak"], false);
    assert!(steady["slope_mb_per_10min"].as_f64().expect("slope").abs() < 1e-9);

    let out = regia(&["logs", "rss-trend", path_str(&leaking)]);
    assert_eq!(exit_code(&out), Some(1));
    assert!(stdout(&out).contains("leaky"), "{}", stdout(&out));
    assert!(stdout(&out).contains("LEAK"), "{}", stdout(&out));

    let out = regia(&[
        "logs",
        "rss-trend",
        path_str(&leaking),
        "--leak-mb-per-10min",
        "150",
    ]);
    assert_eq!(exit_code(&out), Some(0), "a looser limit passes");
}

#[test]
fn rss_trend_ignores_warmup_growth() {
    let dir = TempDir::new("logs-rss-warmup");
    let log = rss_log(
        &dir,
        "seat/session.jsonl",
        &[(0.0, 100.0), (1.0, 300.0), (6.0, 310.0), (11.0, 320.0)],
    );

    let out = regia(&["logs", "rss-trend", path_str(&log), "--json"]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "warmup growth is ignored: {}",
        stdout(&out)
    );
    let v = json_of(&out);
    let s = seat(&v, "seat");
    assert_eq!(s["samples"], 4);
    assert_eq!(s["samples_used"], 2);
    assert!((s["slope_mb_per_10min"].as_f64().expect("slope") - 20.0).abs() < 1e-9);
    assert_eq!(s["leak"], false);

    let out = regia(&[
        "logs",
        "rss-trend",
        path_str(&log),
        "--leak-mb-per-10min",
        "20",
        "--json",
    ]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "a slope equal to the limit is not a leak"
    );

    let out = regia(&["logs", "rss-trend", path_str(&log), "--warmup-min", "0", "--json"]);
    assert_eq!(
        exit_code(&out),
        Some(1),
        "without a warmup the start-up growth counts"
    );
    let s = seat(&json_of(&out), "seat").clone();
    assert!((s["slope_mb_per_10min"].as_f64().expect("slope") - 1045.0 / 77.0 * 10.0).abs() < 1e-9);

    let single = rss_log(&dir, "one/session.jsonl", &[(0.0, 100.0)]);
    let out = regia(&["logs", "rss-trend", path_str(&single), "--json"]);
    assert_eq!(exit_code(&out), Some(0), "one sample has no trend");
    assert_eq!(seat(&json_of(&out), "one")["slope_mb_per_10min"], Value::Null);

    let none = write(&dir, "empty/session.jsonl", &["tick 1 nothing".to_owned()]);
    let out = regia(&["logs", "rss-trend", path_str(&none), "--json"]);
    assert_eq!(exit_code(&out), Some(2), "no memory samples at all is bad input");
    assert_eq!(json_of(&out)["error"]["code"], "logs_rss_none");
}

/// A per-tick hash line as the lockstep tick-hash diagnostics write it.
fn hash_line(tick: u64, hash: u64) -> String {
    session_line(
        0.0,
        "2026-01-02T00:00:00.000Z",
        "regia::net::tick_hash",
        "tick hash",
        &json!({ "seat": 0, "tick": tick, "hash": format!("{hash:016x}") }),
    )
}

fn good(tick: u64) -> u64 {
    0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(tick + 1)
}

#[test]
fn desync_bisect_finds_first_divergent_tick() {
    let dir = TempDir::new("net-bisect-diverge");
    let a: Vec<String> = (0..=20).map(|t| hash_line(t, good(t))).collect();
    // Another seat writes plain text, upper-case hex with a 0x prefix, and other ticked lines.
    let mut b = Vec::new();
    for t in 0..=20 {
        b.push(format!("tick {t} state_hash=0x{:016X}", good(t)));
        b.push(format!("tick {t} moved 3 units"));
    }
    let c: Vec<String> = (0..=20)
        .map(|t| hash_line(t, if t >= 12 { good(t) ^ 1 } else { good(t) }))
        .collect();
    let a = write(&dir, "a/session.jsonl", &a);
    let b = write(&dir, "b/session.log", &b);
    let c = write(&dir, "c/session.jsonl", &c);

    let out = regia(&[
        "net",
        "desync-bisect",
        path_str(&a),
        path_str(&b),
        path_str(&c),
        "--json",
    ]);
    assert_eq!(
        exit_code(&out),
        Some(1),
        "a divergence exits 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert_eq!(v["schema"], "regia.net.desync_bisect/1");
    assert_eq!(v["ok"], true);
    assert_eq!(v["diverged"], true);
    let d = &v["divergence"];
    assert_eq!(d["tick"], 12);
    assert_eq!(d["last_agreed_tick"], 11);
    assert_eq!(d["missing"], json!([]));
    let hashes = d["hashes"].as_array().expect("hashes");
    assert_eq!(hashes.len(), 3);
    assert_eq!(hashes[0]["seat"], "a");
    assert_eq!(hashes[0]["hash"], hashes[1]["hash"], "case and 0x do not matter");
    assert_ne!(hashes[0]["hash"], hashes[2]["hash"]);
    let context = v["context"].as_array().expect("context");
    assert_eq!(context.len(), 3);
    let b_ticks: Vec<u64> = context[1]["lines"]
        .as_array()
        .expect("b lines")
        .iter()
        .map(|l| l["tick"].as_u64().expect("tick"))
        .collect();
    assert_eq!(b_ticks.first(), Some(&7), "five ticks of context before");
    assert_eq!(b_ticks.last(), Some(&17), "and after");
    assert_eq!(b_ticks.len(), 22, "every ticked line of the seat in range");

    let out = regia(&[
        "net",
        "desync-bisect",
        path_str(&a),
        path_str(&c),
        "--context",
        "1",
    ]);
    assert_eq!(exit_code(&out), Some(1));
    let text = stdout(&out);
    assert!(text.contains("first divergence at tick 12"), "{text}");
    assert!(text.contains("last agreed tick 11"), "{text}");
    assert!(!text.contains("tick\":10"), "context 1 stops at tick 11: {text}");
}

#[test]
fn desync_bisect_reports_no_divergence() {
    let dir = TempDir::new("net-bisect-agree");
    let lines: Vec<String> = (0..=20).map(|t| hash_line(t, good(t))).collect();
    let a = write(&dir, "a/session.jsonl", &lines);
    let b = write(&dir, "b/session.jsonl", &lines);

    let out = regia(&["net", "desync-bisect", path_str(&a), path_str(&b)]);
    assert_eq!(
        exit_code(&out),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout(&out).contains("no divergence across 21 tick(s)"),
        "{}",
        stdout(&out)
    );

    let out = regia(&["net", "desync-bisect", path_str(&a), path_str(&b), "--json"]);
    assert_eq!(exit_code(&out), Some(0));
    let v = json_of(&out);
    assert_eq!(v["diverged"], false);
    assert_eq!(v["divergence"], Value::Null);
    assert_eq!(v["compared_ticks"], 21);

    let silent = write(&dir, "c/session.jsonl", &["tick 4 no hash here".to_owned()]);
    let out = regia(&["net", "desync-bisect", path_str(&a), path_str(&silent), "--json"]);
    assert_eq!(exit_code(&out), Some(2), "a seat without hash lines is bad input");
    assert_eq!(json_of(&out)["error"]["code"], "net_bisect_no_hashes");

    let out = regia(&["net", "desync-bisect", path_str(&a), "--json"]);
    assert_eq!(exit_code(&out), Some(2), "one seat has nothing to compare");
}

#[test]
fn desync_bisect_handles_missing_ticks_on_one_seat() {
    let dir = TempDir::new("net-bisect-missing");
    let a: Vec<String> = (0..=20)
        .map(|t| hash_line(t, if t >= 7 { good(t) ^ 0xff } else { good(t) }))
        .collect();
    let b: Vec<String> = (0..=20)
        .filter(|t| !(5..=8).contains(t))
        .map(|t| hash_line(t, good(t)))
        .collect();
    let c: Vec<String> = (0..=20).map(|t| hash_line(t, good(t))).collect();
    let a = write(&dir, "a/session.jsonl", &a);
    let b = write(&dir, "b/session.jsonl", &b);
    let c = write(&dir, "c/session.jsonl", &c);

    let out = regia(&[
        "net",
        "desync-bisect",
        path_str(&a),
        path_str(&b),
        path_str(&c),
        "--json",
    ]);
    assert_eq!(
        exit_code(&out),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    let d = &v["divergence"];
    assert_eq!(
        d["tick"], 7,
        "the seats that logged a tick are compared even when one did not"
    );
    assert_eq!(d["missing"], json!(["b"]));
    assert_eq!(d["hashes"].as_array().expect("hashes").len(), 2);
    assert_eq!(d["last_agreed_tick"], 6);
    assert_eq!(v["partial_ticks"], 4, "ticks 5..=8 are not on every seat");

    let out = regia(&["net", "desync-bisect", path_str(&b), path_str(&c)]);
    assert_eq!(exit_code(&out), Some(0));
    let text = stdout(&out);
    assert!(
        text.contains("no divergence across 17 tick(s)"),
        "only ticks two seats logged compare: {text}"
    );
    assert!(text.contains("4 tick(s) not on every seat"), "{text}");
}
