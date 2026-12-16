// SPDX-License-Identifier: MPL-2.0
//! Multi-seat offline log tools (ADR-14448): `regia logs merge`, `regia logs rss-trend` and
//! `regia net desync-bisect`.
//!
//! Each input is one seat's log: a session JSONL file, a plain text log, or a mix of both. A seat
//! is named `NAME=PATH`, or by its layout: the folder when every seat has its own folder, else
//! the leading `seatN` of the file stem, else the file stem. All seat files share one read
//! budget (`--max-bytes`, `--max-files`).
//!
//! A line's sim tick comes from the JSON fields `fields.tick`, `fields.data.tick` or `tick`, then
//! from a `tick N` / `tick=N` / `tick: N` in the message or text. Its wall time comes from the
//! JSON `wall` field or a leading ISO 8601 stamp; a stamp without an offset is UTC.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use regex::Regex;
use serde_json::{Value, json};

use super::input::FileBudget;
use super::{Failure, Result, fail};

/// Seat logs and read limits shared by the multi-seat commands.
#[derive(Debug, Args)]
pub struct SeatInputs {
    /// Seat logs, one per seat: `PATH`, or `NAME=PATH` to name the seat.
    #[arg(required = true, value_name = "[NAME=]PATH")]
    pub seats: Vec<String>,
    /// Combined read budget for all seat files, in bytes.
    #[arg(long, default_value_t = 256 * 1024 * 1024)]
    pub max_bytes: usize,
    /// Maximum number of seat files.
    #[arg(long, default_value_t = 64)]
    pub max_files: usize,
}

/// Settings of `regia logs merge`.
#[derive(Debug, Args)]
pub struct MergeArgs {
    /// Seat logs and read limits.
    #[command(flatten)]
    pub input: SeatInputs,
    /// Keep only lines matching this regular expression (case-sensitive).
    #[arg(long)]
    pub grep: Option<String>,
    /// Drop ticked lines before this tick (inclusive bound); unticked lines are kept.
    #[arg(long)]
    pub from_tick: Option<u64>,
    /// Drop ticked lines after this tick (inclusive bound); unticked lines are kept.
    #[arg(long)]
    pub to_tick: Option<u64>,
    /// Write the timeline (or the JSON document) to this file and print nothing.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Print one JSON document (`regia.logs.merge/1`) instead of prefixed lines.
    #[arg(long)]
    pub json: bool,
}

/// Settings of `regia logs rss-trend`.
#[derive(Debug, Args)]
pub struct RssTrendArgs {
    /// Seat logs and read limits.
    #[command(flatten)]
    pub input: SeatInputs,
    /// A seat leaks when its resident memory grows faster than this many MiB per 10 minutes.
    #[arg(long, default_value_t = 50.0)]
    pub leak_mb_per_10min: f64,
    /// Minutes after a seat's first sample that the fit ignores (start-up loading).
    #[arg(long, default_value_t = 5.0)]
    pub warmup_min: f64,
    /// Print one JSON document (`regia.logs.rss_trend/1`) instead of a table.
    #[arg(long)]
    pub json: bool,
}

/// Settings of `regia net desync-bisect`.
#[derive(Debug, Args)]
pub struct BisectArgs {
    /// Seat logs and read limits.
    #[command(flatten)]
    pub input: SeatInputs,
    /// Ticks of each seat's log to show before and after the first divergent tick.
    #[arg(long, default_value_t = 5)]
    pub context: u64,
    /// Print one JSON document (`regia.net.desync_bisect/1`) instead of text.
    #[arg(long)]
    pub json: bool,
}

/// Lines of one seat's context shown at most, so a dense log cannot flood the report.
const CONTEXT_LINE_CAP: usize = 400;

/// One seat: its name and its non-blank lines in file order.
struct Seat {
    name: String,
    lines: Vec<String>,
}

/// What the parsers read from one line.
struct Parsed {
    json: Option<Value>,
    tick: Option<u64>,
    /// Nanoseconds since 1970-01-01 UTC, and the stamp as written.
    wall: Option<(i128, String)>,
}

struct Patterns {
    tick: Regex,
    stamp: Regex,
    hash: Regex,
    seat_stem: Regex,
}

impl Patterns {
    fn new() -> Result<Self> {
        let build = |re: &str| {
            Regex::new(re).map_err(|_| fail("logs_internal", "a built-in pattern did not compile"))
        };
        Ok(Self {
            tick: build(r"(?i)\btick\b\s*[=:#]?\s*(\d+)")?,
            stamp: build(
                r"^\s*\[?(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:[.,](\d{1,9}))?\s*(Z|[+-]\d{2}:?\d{2})?",
            )?,
            hash: build(
                r"(?i)\btick\b\s*[=:#]?\s*(\d+)\b.*?\b(?:state[_ -]?)?hash\b\s*[=:]?\s*(?:0x)?([0-9a-f]+)\b",
            )?,
            seat_stem: build(r"^(seat\d+)(?:[-_.]|$)")?,
        })
    }

    fn parse(&self, line: &str) -> Parsed {
        let json = line
            .trim_start()
            .starts_with('{')
            .then(|| serde_json::from_str::<Value>(line).ok())
            .flatten()
            .filter(Value::is_object);
        let Some(v) = json else {
            return Parsed {
                json: None,
                tick: self.text_tick(line),
                wall: self.stamp(line),
            };
        };
        let tick = json_tick(&v).or_else(|| v["msg"].as_str().and_then(|m| self.text_tick(m)));
        let wall = v["wall"].as_str().and_then(|w| self.stamp(w));
        Parsed {
            json: Some(v),
            tick,
            wall,
        }
    }

    fn text_tick(&self, text: &str) -> Option<u64> {
        self.tick.captures(text)?.get(1)?.as_str().parse().ok()
    }

    /// A leading ISO 8601 stamp as nanoseconds since the Unix epoch, plus its text.
    fn stamp(&self, text: &str) -> Option<(i128, String)> {
        let c = self.stamp.captures(text)?;
        let num = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<i64>().ok());
        let (year, month, day) = (num(1)?, num(2)?, num(3)?);
        let (hour, minute, second) = (num(4)?, num(5)?, num(6)?);
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let nanos = c.get(7).map_or(0, |m| {
            let digits = m.as_str();
            let value: i128 = digits.parse().unwrap_or(0);
            let width = u32::try_from(digits.len()).unwrap_or(9);
            value * 10_i128.pow(9_u32.saturating_sub(width))
        });
        let offset_s = c.get(8).map_or(0, |m| zone_seconds(m.as_str()));
        let days = crate::commands::package::package_ios::days_from_civil(year, month, day);
        let secs = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_s;
        let whole = c.get(0)?.as_str().trim().trim_start_matches('[');
        Some((i128::from(secs) * 1_000_000_000 + nanos, whole.to_owned()))
    }

    /// A `tick N ... hash=H` record: the JSON fields first, then the message or line text.
    fn hash(&self, line: &str, parsed: &Parsed) -> Option<(u64, String)> {
        if let Some(v) = &parsed.json {
            let field = ["hash", "state_hash"].iter().find_map(|k| {
                let f = &v["fields"];
                [&f[*k], &f["data"][*k], &v[*k]]
                    .into_iter()
                    .find(|x| !x.is_null())
                    .cloned()
            });
            if let (Some(tick), Some(hash)) = (json_tick(v), field.as_ref().and_then(hash_text)) {
                return Some((tick, hash));
            }
            return v["msg"].as_str().and_then(|m| self.text_hash(m));
        }
        self.text_hash(line)
    }

    fn text_hash(&self, text: &str) -> Option<(u64, String)> {
        let c = self.hash.captures(text)?;
        let tick = c.get(1)?.as_str().parse().ok()?;
        Some((tick, normalize_hash(c.get(2)?.as_str())))
    }
}

fn json_tick(v: &Value) -> Option<u64> {
    [&v["fields"]["tick"], &v["fields"]["data"]["tick"], &v["tick"]]
        .into_iter()
        .find_map(Value::as_u64)
}

fn hash_text(v: &Value) -> Option<String> {
    if let Some(n) = v.as_u64() {
        return Some(format!("{n:x}"));
    }
    let s = v.as_str()?.trim();
    let digits = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit())).then(|| normalize_hash(digits))
}

/// Lower case, without leading zeros: `0x00AB` and `ab` are one hash.
fn normalize_hash(hex: &str) -> String {
    let lower = hex.to_ascii_lowercase();
    let trimmed = lower.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `Z`, `+HH:MM`, `-HHMM` as seconds east of UTC.
fn zone_seconds(zone: &str) -> i64 {
    let Some(sign) = zone.chars().next().filter(|c| *c == '+' || *c == '-') else {
        return 0;
    };
    let digits: String = zone.chars().filter(char::is_ascii_digit).collect();
    let hours: i64 = digits.get(0..2).and_then(|h| h.parse().ok()).unwrap_or(0);
    let minutes: i64 = digits.get(2..4).and_then(|m| m.parse().ok()).unwrap_or(0);
    let total = hours * 3_600 + minutes * 60;
    if sign == '-' { -total } else { total }
}

fn valid_seat_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Splits `NAME=PATH` arguments and names the rest by their layout.
fn name_seats(raw: &[String], patterns: &Patterns) -> Result<Vec<(String, PathBuf)>> {
    let specs: Vec<(Option<String>, PathBuf)> = raw
        .iter()
        .map(|arg| match arg.split_once('=') {
            Some((name, path)) if valid_seat_name(name) && !Path::new(arg).exists() => {
                (Some(name.to_owned()), PathBuf::from(path))
            }
            _ => (None, PathBuf::from(arg)),
        })
        .collect();
    let parents: Vec<Option<PathBuf>> = specs
        .iter()
        .map(|(_, p)| {
            std::path::absolute(p)
                .ok()
                .and_then(|a| a.parent().map(Path::to_path_buf))
        })
        .collect();
    let distinct: BTreeSet<&PathBuf> = parents.iter().flatten().collect();
    let by_folder = distinct.len() == specs.len();
    let mut named = Vec::with_capacity(specs.len());
    for (index, ((explicit, path), parent)) in specs.into_iter().zip(parents).enumerate() {
        let folder = parent
            .as_deref()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|_| by_folder);
        let stem = path.file_stem().map(|s| {
            let s = s.to_string_lossy();
            match patterns.seat_stem.captures(&s).and_then(|c| c.get(1)) {
                Some(seat) => seat.as_str().to_owned(),
                None => s.into_owned(),
            }
        });
        let name = explicit
            .or(folder)
            .or(stem)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("seat{index}"));
        named.push((name, path));
    }
    let mut seen = BTreeSet::new();
    for (name, _) in &named {
        if !seen.insert(name.as_str()) {
            return Err(fail(
                "logs_seat_name",
                format!("two seats are named `{name}`; name them with NAME=PATH"),
            ));
        }
    }
    Ok(named)
}

fn load_seats(input: &SeatInputs, patterns: &Patterns) -> Result<Vec<Seat>> {
    let named = name_seats(&input.seats, patterns)?;
    let mut budget = FileBudget::new(input.max_bytes, input.max_files);
    let mut seats = Vec::with_capacity(named.len());
    for (name, path) in named {
        let bytes = budget.read(&path)?;
        let lines = String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect();
        seats.push(Seat { name, lines });
    }
    Ok(seats)
}

/// Prints the command's result or failure and maps it to an exit code: a failure is always 2.
fn finish(result: Result<(Value, String, u8)>, json_mode: bool) -> ExitCode {
    match result {
        Ok((value, text, code)) => {
            if json_mode {
                outln!("{value}");
            } else {
                out!("{text}");
            }
            ExitCode::from(code)
        }
        Err(Failure { code, message }) => {
            let message = regia_core::privacy::scrub_report(&message);
            if json_mode {
                outln!(
                    "{}",
                    json!({"ok": false, "error": {"code": code, "message": message}})
                );
            } else {
                eprintln!("{code}: {message}");
            }
            ExitCode::from(2)
        }
    }
}

struct Entry<'a> {
    seat: usize,
    order: usize,
    tick: Option<u64>,
    wall: Option<(i128, String)>,
    text: &'a str,
}

impl Entry<'_> {
    /// Ticked lines first, then lines with only a wall stamp, then the rest.
    fn section(&self) -> u8 {
        match (self.tick, &self.wall) {
            (Some(_), _) => 0,
            (None, Some(_)) => 1,
            (None, None) => 2,
        }
    }
}

/// Timeline order: by tick, then wall time (stamped before unstamped), then seat, then file order.
fn timeline_cmp(a: &Entry<'_>, b: &Entry<'_>) -> Ordering {
    let wall = |e: &Entry<'_>| (e.wall.is_none(), e.wall.as_ref().map(|w| w.0));
    a.section()
        .cmp(&b.section())
        .then(a.tick.cmp(&b.tick))
        .then_with(|| wall(a).cmp(&wall(b)))
        .then(a.seat.cmp(&b.seat))
        .then(a.order.cmp(&b.order))
}

fn merge(args: &MergeArgs) -> Result<(Value, String, u8)> {
    let patterns = Patterns::new()?;
    if let (Some(from), Some(to)) = (args.from_tick, args.to_tick)
        && from > to
    {
        return Err(fail(
            "logs_merge_range",
            format!("--from-tick {from} is after --to-tick {to}"),
        ));
    }
    let grep = args.grep.as_deref().map(Regex::new).transpose().map_err(|e| {
        fail(
            "logs_merge_grep",
            format!("--grep is not a valid regular expression: {e}"),
        )
    })?;
    let seats = load_seats(&args.input, &patterns)?;
    let mut entries = Vec::new();
    for (seat, s) in seats.iter().enumerate() {
        for (order, line) in s.lines.iter().enumerate() {
            if grep.as_ref().is_some_and(|re| !re.is_match(line)) {
                continue;
            }
            let parsed = patterns.parse(line);
            if let Some(tick) = parsed.tick
                && (args.from_tick.is_some_and(|f| tick < f) || args.to_tick.is_some_and(|t| tick > t))
            {
                continue;
            }
            entries.push(Entry {
                seat,
                order,
                tick: parsed.tick,
                wall: parsed.wall,
                text: line,
            });
        }
    }
    entries.sort_by(timeline_cmp);
    let mut text = String::new();
    let mut lines = Vec::with_capacity(entries.len());
    for e in &entries {
        let name = &seats[e.seat].name;
        text.push_str(&format!("[{name}] {}\n", e.text));
        if args.json {
            lines.push(json!({
                "seat": name,
                "tick": e.tick,
                "wall": e.wall.as_ref().map(|w| w.1.as_str()),
                "text": e.text,
            }));
        }
    }
    let value = json!({
        "schema": "regia.logs.merge/1",
        "ok": true,
        "seats": seats.iter().map(|s| json!({"name": s.name, "lines": s.lines.len()})).collect::<Vec<_>>(),
        "kept": entries.len(),
        "lines": lines,
    });
    if let Some(path) = &args.output {
        let body = if args.json { format!("{value}\n") } else { text };
        std::fs::write(path, body)
            .map_err(|_| fail("logs_merge_output", "could not write the --output file"))?;
        return Ok((Value::Null, String::new(), 0));
    }
    Ok((value, text, 0))
}

/// Runs `regia logs merge`. Exit 0 with a timeline (possibly empty), 2 on bad input.
pub fn run_merge(args: &MergeArgs) -> ExitCode {
    let result = merge(args);
    if args.output.is_some() && result.is_ok() {
        return ExitCode::SUCCESS;
    }
    finish(result, args.json)
}

const MIB: f64 = 1_048_576.0;

struct Sample {
    t_ms: Option<f64>,
    wall_ns: Option<i128>,
    mib: f64,
}

fn rss_bytes(v: &Value) -> Option<f64> {
    let f = &v["fields"];
    [
        &f["data"]["memory"]["rss_bytes"],
        &f["memory"]["rss_bytes"],
        &f["rss_bytes"],
    ]
    .into_iter()
    .find_map(Value::as_f64)
    .filter(|b| b.is_finite() && *b >= 0.0)
}

/// Minutes since the seat's first sample: the session clock `t_ms` while it only moves forward
/// (one process), else the wall clock (a log that spans restarts).
fn minutes(samples: &[Sample]) -> Option<Vec<f64>> {
    let session: Option<Vec<f64>> = samples.iter().map(|s| s.t_ms).collect();
    if let Some(t) = session
        && t.windows(2).all(|w| w[1] >= w[0])
        && let Some(&first) = t.first()
    {
        return Some(t.iter().map(|ms| (ms - first) / 60_000.0).collect());
    }
    let wall: Option<Vec<i128>> = samples.iter().map(|s| s.wall_ns).collect();
    let wall = wall?;
    let first = *wall.iter().min()?;
    Some(wall.iter().map(|ns| (ns - first) as f64 / 60e9).collect())
}

/// The least-squares slope of `y` over `x`, or `None` with fewer than two distinct `x`.
fn slope(points: &[(f64, f64)]) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len() as f64;
    let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n;
    let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|p| (p.0 - mean_x) * (p.0 - mean_x)).sum();
    let sxy: f64 = points.iter().map(|p| (p.0 - mean_x) * (p.1 - mean_y)).sum();
    (sxx > 0.0).then(|| sxy / sxx)
}

fn rss_trend(args: &RssTrendArgs) -> Result<(Value, String, u8)> {
    let limit = args.leak_mb_per_10min;
    let warmup = args.warmup_min;
    if !limit.is_finite() || limit < 0.0 || !warmup.is_finite() || warmup < 0.0 {
        return Err(fail(
            "logs_rss_settings",
            "--leak-mb-per-10min and --warmup-min must be finite and not negative",
        ));
    }
    let patterns = Patterns::new()?;
    let seats = load_seats(&args.input, &patterns)?;
    let mut rows = Vec::new();
    let mut text = String::new();
    let mut leaking = Vec::new();
    let mut any = false;
    for seat in &seats {
        let samples: Vec<Sample> = seat
            .lines
            .iter()
            .filter_map(|line| {
                let parsed = patterns.parse(line);
                let v = parsed.json?;
                Some(Sample {
                    t_ms: v["t_ms"].as_f64(),
                    wall_ns: parsed.wall.map(|w| w.0),
                    mib: rss_bytes(&v)? / MIB,
                })
            })
            .collect();
        any |= !samples.is_empty();
        let times = if samples.is_empty() {
            Some(Vec::new())
        } else {
            minutes(&samples)
        };
        let Some(times) = times else {
            return Err(fail(
                "logs_rss_time",
                format!(
                    "seat `{}` has memory samples without a usable t_ms or wall time",
                    seat.name
                ),
            ));
        };
        let kept: Vec<(f64, f64)> = times
            .iter()
            .zip(&samples)
            .filter(|(t, _)| **t >= warmup)
            .map(|(t, s)| (*t, s.mib))
            .collect();
        let per_10 = slope(&kept).map(|s| s * 10.0);
        let leak = per_10.is_some_and(|s| s > limit);
        if leak {
            leaking.push(seat.name.clone());
        }
        let span = times.iter().copied().fold(0.0_f64, f64::max);
        rows.push(json!({
            "name": seat.name,
            "samples": samples.len(),
            "samples_used": kept.len(),
            "span_min": span,
            "first_mb": samples.first().map(|s| s.mib),
            "last_mb": samples.last().map(|s| s.mib),
            "slope_mb_per_10min": per_10,
            "leak": leak,
        }));
        let verdict = match per_10 {
            None => "n/a".to_owned(),
            Some(s) if leak => format!("{s:+.1} MB/10min LEAK"),
            Some(s) => format!("{s:+.1} MB/10min ok"),
        };
        text.push_str(&format!(
            "{}: {} sample(s), {} after warmup: {verdict}\n",
            seat.name,
            samples.len(),
            kept.len()
        ));
    }
    if !any {
        return Err(fail(
            "logs_rss_none",
            "no seat log holds a memory sample (frame summaries with memory.rss_bytes)",
        ));
    }
    if leaking.is_empty() {
        text.push_str(&format!(
            "no seat grows faster than {limit} MB/10min after {warmup} min\n"
        ));
    } else {
        text.push_str(&format!(
            "LEAK: {} grow(s) faster than {limit} MB/10min after {warmup} min\n",
            leaking.join(", ")
        ));
    }
    let value = json!({
        "schema": "regia.logs.rss_trend/1",
        "ok": true,
        "leak_mb_per_10min": limit,
        "warmup_min": warmup,
        "leak": !leaking.is_empty(),
        "seats": rows,
    });
    Ok((value, text, u8::from(!leaking.is_empty())))
}

/// Runs `regia logs rss-trend`. Exit 0 when no seat leaks, 1 when one does, 2 on bad input.
pub fn run_rss_trend(args: &RssTrendArgs) -> ExitCode {
    finish(rss_trend(args), args.json)
}

struct HashedSeat<'a> {
    /// The last hash logged for each tick (a tick logged again replaces it).
    hashes: BTreeMap<u64, String>,
    /// Every ticked line, for the context.
    ticked: Vec<(u64, &'a str)>,
}

fn bisect(args: &BisectArgs) -> Result<(Value, String, u8)> {
    let patterns = Patterns::new()?;
    let seats = load_seats(&args.input, &patterns)?;
    if seats.len() < 2 {
        return Err(fail("net_bisect_seats", "pass at least two seat logs"));
    }
    let mut hashed = Vec::with_capacity(seats.len());
    for seat in &seats {
        let mut h = HashedSeat {
            hashes: BTreeMap::new(),
            ticked: Vec::new(),
        };
        for line in &seat.lines {
            let parsed = patterns.parse(line);
            if let Some((tick, hash)) = patterns.hash(line, &parsed) {
                h.hashes.insert(tick, hash);
            }
            if let Some(tick) = parsed.tick {
                h.ticked.push((tick, line.as_str()));
            }
        }
        if h.hashes.is_empty() {
            return Err(fail(
                "net_bisect_no_hashes",
                format!(
                    "seat `{}` logs no per-tick state hash; turn on the tick-hash diagnostics (book: networking)",
                    seat.name
                ),
            ));
        }
        hashed.push(h);
    }
    let all: BTreeSet<u64> = hashed.iter().flat_map(|h| h.hashes.keys().copied()).collect();
    let (mut compared, mut partial) = (0_usize, 0_usize);
    let mut last_agreed = None;
    let mut divergence: Option<u64> = None;
    for &tick in &all {
        let present: Vec<&String> = hashed.iter().filter_map(|h| h.hashes.get(&tick)).collect();
        if present.len() < hashed.len() {
            partial += 1;
        }
        if present.len() < 2 {
            continue;
        }
        compared += 1;
        if divergence.is_some() {
            continue;
        }
        if present.windows(2).all(|w| w[0] == w[1]) {
            last_agreed = Some(tick);
        } else {
            divergence = Some(tick);
        }
    }
    if compared == 0 {
        return Err(fail("net_bisect_no_common", "no tick was hashed by two seats"));
    }
    let seats_json: Vec<Value> = seats
        .iter()
        .zip(&hashed)
        .map(|(s, h)| json!({"name": s.name, "hashed_ticks": h.hashes.len()}))
        .collect();
    let Some(tick) = divergence else {
        let mut text = format!("no divergence across {compared} tick(s)\n");
        if partial > 0 {
            text.push_str(&format!(
                "{partial} tick(s) not on every seat (compared where at least two seats hashed them)\n"
            ));
        }
        let value = json!({
            "schema": "regia.net.desync_bisect/1", "ok": true, "diverged": false, "seats": seats_json,
            "compared_ticks": compared, "partial_ticks": partial, "divergence": null, "context": [],
        });
        return Ok((value, text, 0));
    };
    let mut text = format!("first divergence at tick {tick}");
    match last_agreed {
        Some(t) => text.push_str(&format!(" (last agreed tick {t})\n")),
        None => text.push_str(" (no earlier tick agreed)\n"),
    }
    let mut hashes = Vec::new();
    let mut missing = Vec::new();
    for (seat, h) in seats.iter().zip(&hashed) {
        match h.hashes.get(&tick) {
            Some(hash) => {
                text.push_str(&format!("  {}: {hash}\n", seat.name));
                hashes.push(json!({"seat": seat.name, "hash": hash}));
            }
            None => {
                text.push_str(&format!("  {}: no hash at this tick\n", seat.name));
                missing.push(seat.name.clone());
            }
        }
    }
    if partial > 0 {
        text.push_str(&format!(
            "{partial} tick(s) not on every seat (compared where at least two seats hashed them)\n"
        ));
    }
    let (lo, hi) = (
        tick.saturating_sub(args.context),
        tick.saturating_add(args.context),
    );
    let mut context = Vec::new();
    for (seat, h) in seats.iter().zip(&hashed) {
        let mut shown: Vec<&(u64, &str)> = h.ticked.iter().filter(|(t, _)| (lo..=hi).contains(t)).collect();
        // Stable: lines of one tick keep their file order.
        shown.sort_by_key(|(t, _)| *t);
        let truncated = shown.len() > CONTEXT_LINE_CAP;
        shown.truncate(CONTEXT_LINE_CAP);
        text.push_str(&format!("--- {}: ticks {lo}..={hi}\n", seat.name));
        for (_, line) in &shown {
            text.push_str(line);
            text.push('\n');
        }
        if truncated {
            text.push_str(&format!("  (first {CONTEXT_LINE_CAP} lines shown)\n"));
        }
        context.push(json!({
            "seat": seat.name,
            "truncated": truncated,
            "lines": shown.iter().map(|(t, line)| json!({"tick": t, "text": line})).collect::<Vec<_>>(),
        }));
    }
    let value = json!({
        "schema": "regia.net.desync_bisect/1", "ok": true, "diverged": true, "seats": seats_json,
        "compared_ticks": compared, "partial_ticks": partial,
        "divergence": {"tick": tick, "last_agreed_tick": last_agreed, "hashes": hashes, "missing": missing},
        "context": context,
    });
    Ok((value, text, 1))
}

/// Runs `regia net desync-bisect`. Exit 0 when the seats agree, 1 at a divergence, 2 on bad input.
pub fn run_bisect(args: &BisectArgs) -> ExitCode {
    finish(bisect(args), args.json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_order_across_offsets_and_fractions() {
        let p = Patterns::new().expect("patterns");
        let utc = p.stamp("2026-01-02T10:00:00.5Z x").expect("utc").0;
        let east = p.stamp("2026-01-02T12:00:00.500+02:00 x").expect("east").0;
        let plain = p.stamp("[2026-01-02 10:00:00,500] x").expect("plain").0;
        assert_eq!(utc, east);
        assert_eq!(utc, plain);
        assert!(p.stamp("2026-13-02T10:00:00Z").is_none());
        assert!(p.stamp("no stamp 2026-01-02T10:00:00Z").is_none());
    }

    #[test]
    fn json_tick_wins_over_text_tick() {
        let p = Patterns::new().expect("patterns");
        let parsed = p.parse(r#"{"msg":"tick 9","fields":{"tick":4}}"#);
        assert_eq!(parsed.tick, Some(4));
        assert_eq!(p.parse(r#"{"msg":"at tick: 9"}"#).tick, Some(9));
        assert_eq!(p.parse("ticks 9").tick, None);
        assert_eq!(p.parse("Tick#12 go").tick, Some(12));
    }

    #[test]
    fn hashes_normalize_case_prefix_and_zeros() {
        let p = Patterns::new().expect("patterns");
        let text = "tick 3 state hash: 0x00AbC";
        assert_eq!(p.hash(text, &p.parse(text)), Some((3, "abc".to_owned())));
        let json = r#"{"fields":{"tick":3,"hash":"00000abc"}}"#;
        assert_eq!(p.hash(json, &p.parse(json)), Some((3, "abc".to_owned())));
        let number = r#"{"fields":{"tick":3,"state_hash":2748}}"#;
        assert_eq!(p.hash(number, &p.parse(number)), Some((3, "abc".to_owned())));
    }

    #[test]
    fn slope_needs_two_distinct_times() {
        assert_eq!(slope(&[(1.0, 5.0)]), None);
        assert_eq!(slope(&[(1.0, 5.0), (1.0, 9.0)]), None);
        assert_eq!(slope(&[(0.0, 1.0), (2.0, 5.0)]), Some(2.0));
    }
}
