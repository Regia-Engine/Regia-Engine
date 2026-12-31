// SPDX-License-Identifier: MIT-0
//! The benchmark's settings and their command line.

use std::path::PathBuf;

/// Where the frames go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The simulation tick only: no renderer, no window, a headless audio backend.
    Headless,
    /// The full frame drawn into an offscreen texture: needs a GPU but no display.
    Offscreen,
    /// The full frame in a window.
    Windowed,
}

impl Mode {
    /// The name used in the report.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Headless => "headless",
            Self::Offscreen => "offscreen",
            Self::Windowed => "windowed",
        }
    }
}

/// How many threads run the schedules and the engine's parallel jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workers {
    /// The engine's defaults: the platform's executor and task pool sizes.
    Default,
    /// The serial reference: the single-threaded executor and one compute thread.
    Serial,
    /// The multi-threaded executor on a compute pool of this many threads.
    Threads(usize),
    /// The deterministic parallel executor. `0` uses the engine compute pool; `n` is the calling
    /// thread plus a pool of `n - 1` workers (`1` runs every system on the calling thread).
    Deterministic(usize),
}

impl Workers {
    /// The name used in the report and on the command line.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Default => "default".into(),
            Self::Serial => "serial".into(),
            Self::Threads(n) => n.to_string(),
            Self::Deterministic(0) => "det".into(),
            Self::Deterministic(n) => format!("det:{n}"),
        }
    }
}

/// The look of the drawn modes. Both draw the same simulation ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Lit, shadowed materials with roughness and metal.
    Detailed,
    /// Flat, unshadowed colors over the same meshes.
    Classic,
}

impl Style {
    /// The name used in the report and on the command line.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Detailed => "detailed",
            Self::Classic => "classic",
        }
    }
}

/// How the contract script asks its spatial queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    /// One `regia.query_batch` per query kind against the host's shared index (built once per tick
    /// for every mod), answered on the compute pool.
    Batch,
    /// One host call per tick for all the positions into a table, a script-built index and one
    /// `regia.query_batch` per query kind: the deprecated path, kept for comparisons.
    Tables,
    /// Every unit's position through its own handle and every query as a scan in the script.
    PerUnit,
}

impl Script {
    /// The name used in the report and on the command line.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Batch => "batch",
            Self::Tables => "tables",
            Self::PerUnit => "per-unit",
        }
    }
}

/// How replicated items come and go on top of the battle (`--churn`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Churn {
    /// [`crate::churn::BURST_ITEMS`] items spawned in one tick near one point, all removed in one
    /// tick [`crate::churn::BURST_HOLD`] ticks later, every [`crate::churn::BURST_PERIOD`] ticks.
    Burst,
    /// [`crate::churn::STEADY_PER_TICK`] items spawned and as many removed every tick.
    Steady,
}

impl Churn {
    /// The name used in the report and on the command line.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Burst => "burst",
            Self::Steady => "steady",
        }
    }
}

/// One benchmark run.
#[derive(Debug, Clone, PartialEq)]
pub struct ArmyConfig {
    /// Where the frames go.
    pub mode: Mode,
    /// Units over both teams.
    pub units: usize,
    /// Lua mods, each in its own VM. 0 leaves the scripts out; Rust then picks the waypoints.
    pub lua_vms: usize,
    /// Opt the Lua mods into parallel `on_tick` (`luamod.ron` v2 `parallel_tick: true`).
    pub lua_parallel: bool,
    /// Net peers the server sends snapshots to. 0 leaves the net layer out.
    pub clients: usize,
    /// Net interest management (`NetInterest`) with a spatial profile.
    pub interest: bool,
    /// Seed of every random choice.
    pub seed: u64,
    /// Measured ticks.
    pub ticks: usize,
    /// Ticks run before the measurement starts.
    pub warmup: usize,
    /// Print the state hash every 100 ticks.
    pub hash: bool,
    /// Also write the summary JSON to this file.
    pub json: Option<PathBuf>,
    /// Offscreen mode: write the last frame to this PNG file.
    pub png: Option<PathBuf>,
    /// Render size in pixels.
    pub size: (u32, u32),
    /// Drawn modes: every unit part owns its mesh and material, so nothing can be instanced.
    pub unique_meshes: bool,
    /// Drawn modes: units whose chassis mesh is replaced by a new one every tick.
    pub rebuild_meshes: usize,
    /// The contract shape: eight groups with four stationary defenders each, shots in flight with
    /// swept queries, units that go down and come back, the per-tick script query mix and two
    /// measured windows. Set with `--contract army200|army400`, which also sets the run lengths.
    pub contract: bool,
    /// Threads for schedules and parallel jobs.
    pub workers: Workers,
    /// Threads for the targeting cone and line-of-fire batches: 1 runs them on the targeting
    /// system's own thread, more runs them on a pool of this many threads of their own, besides
    /// the calling thread. The answers are the same for every value.
    pub query_workers: usize,
    /// The look of the drawn modes.
    pub style: Style,
    /// How the contract script asks its queries (the squad scripts ignore it).
    pub script: Script,
    /// Run the order checks: the same run at serial, 1, 2, 4 and 8 workers, compared service by
    /// service, plus the in-run serial reference checks.
    pub check_order: bool,
    /// Write one line of per-service digests per tick to this file.
    pub digest: Option<PathBuf>,
    /// Write the physics step time and its stages for each measured frame to this CSV file.
    pub frame_rows: Option<PathBuf>,
    /// Write the AI targeting span and its stages for each measured frame to this CSV file.
    pub ai_rows: Option<PathBuf>,
    /// Replicated items spawned and removed on top of the battle; `None` leaves them out.
    pub churn: Option<Churn>,
    /// The snapshot gather's per-connection stages: the calling thread and pool helpers claim the
    /// connections one at a time (`true`, the engine's default) or the calling thread runs them
    /// alone. Set with `--gather claim|single`; the bytes are the same either way.
    pub gather_claim: bool,
    /// Fixes whether spawn records go as references to their frame's spawn template (ADR-16196)
    /// for every peer: `Some(false)` keeps them in full, `Some(true)` sends references. `None`
    /// leaves it to the negotiation, which sends references once a client's first acknowledgment
    /// names protocol 5: the server offers templates by default (ADR-16214) and the bench
    /// acknowledges every frame at the current protocol.
    pub spawn_templates: Option<bool>,
    /// Each net connection's commit reads a shared update record in place (else copies it per
    /// connection; the bytes are the same). `--net-commit-share on|off`, for A/B timing in one
    /// binary.
    pub net_commit_share: bool,
    /// Windowed mode: present with vsync, so a frame time is at least the display's refresh
    /// interval. Off by default, which presents at once and times the work alone.
    pub vsync: bool,
}

/// Ticks before the contract's measurement (ticks 1 to 1200).
pub const CONTRACT_WARMUP: usize = 1200;
/// Measured ticks of the contract (ticks 1201 to 2400, two windows of 600).
pub const CONTRACT_TICKS: usize = 1200;
/// Snapshot recipients of the contract shape.
pub const CONTRACT_RECIPIENTS: usize = 14;
/// Render size of the contract's drawn bench.
pub const CONTRACT_SIZE: (u32, u32) = (1280, 720);

impl Default for ArmyConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Windowed,
            units: 200,
            lua_vms: 14,
            lua_parallel: false,
            clients: 8,
            interest: false,
            seed: 1,
            ticks: 1200,
            warmup: 300,
            hash: false,
            json: None,
            png: None,
            size: (1920, 1080),
            unique_meshes: false,
            rebuild_meshes: 0,
            contract: false,
            workers: Workers::Default,
            query_workers: 1,
            style: Style::Detailed,
            script: Script::Batch,
            check_order: false,
            digest: None,
            frame_rows: None,
            ai_rows: None,
            churn: None,
            gather_claim: true,
            spawn_templates: None,
            net_commit_share: true,
            vsync: false,
        }
    }
}

impl ArmyConfig {
    /// The contract preset for `units` craft: one script VM, [`CONTRACT_RECIPIENTS`] net peers
    /// sent to at 20 Hz, 1200 warm-up and 1200 measured ticks, 1280x720, state hashes at the
    /// ends of both windows.
    #[must_use]
    pub fn contract(mut self, units: usize) -> Self {
        self.contract = true;
        self.units = units;
        self.lua_vms = 1;
        self.clients = CONTRACT_RECIPIENTS;
        self.warmup = CONTRACT_WARMUP;
        self.ticks = CONTRACT_TICKS;
        self.size = CONTRACT_SIZE;
        self
    }
}

/// Scales a per-tick rate the contract gives at 200 and 400 craft to `units` craft: in proportion
/// below 200, on the line through the two points from 200 up (never below zero).
#[must_use]
pub fn contract_rate(units: usize, at200: f32, at400: f32) -> f32 {
    let n = units as f32;
    if n <= 200.0 {
        at200 * n / 200.0
    } else {
        (at200 + (at400 - at200) * (n - 200.0) / 200.0).max(0.0)
    }
}

/// The command-line help.
pub const USAGE: &str =
    "army_bench [--headless | --offscreen] [--units N] [--lua-vms N] [--lua-parallel] [--clients N] [--interest] \
[--seed N] [--ticks N] [--warmup N] [--size WxH] [--unique-meshes] [--rebuild-meshes N] [--hash] \
[--json FILE] [--png FILE] [--contract army200|army400] [--workers serial|det|det:N|N] [--query-workers N] \
[--style detailed|classic] [--script batch|tables|per-unit] [--check-order] [--census] [--digest FILE] [--frame-rows FILE] [--ai-rows FILE] \
[--churn burst|steady] [--gather claim|single] [--spawn-templates off|on] \
[--net-commit-share on|off] [--vsync]
  --headless   simulation tick only, no GPU and no window
  --offscreen  full frame into a texture, no window (needs a GPU)
  (neither)    full frame in a window
  --units      units over both teams (default 200)
  --lua-vms    Lua mods, one VM each (default 14; 0 = no scripts)
  --lua-parallel  opt Lua mods into parallel on_tick (luamod.ron v2 parallel_tick: true)
  --clients    net peers that get snapshots (default 8; 0 = no net layer)
  --interest   use net interest management
  --seed       seed of the run (default 1)
  --ticks      measured ticks (default 1200)
  --warmup     ticks before the measurement (default 300)
  --size       render size (default 1920x1080)
  --unique-meshes     drawn modes: every unit part owns its mesh and material (no instancing)
  --rebuild-meshes N  drawn modes: N units get a new chassis mesh every tick (default 0)
  --hash       print the state hash every 100 ticks
  --json       also write the summary JSON to FILE
  --png        offscreen mode: write the last frame to FILE
  --contract   army200 or army400: the contract shape (8 groups, 4 defenders each, shots in flight,
               1 Lua VM, no peers, 1200 + 1200 ticks, 1280x720); flags after it override
  --workers    serial (single-threaded executor, 1 compute thread), det or det:N (deterministic
               parallel: det uses the compute pool, det:N uses N threads) or N compute threads
               with the multi-threaded executor (default: the engine's choice)
  --query-workers  targeting batches: 1 (default) on the targeting thread, or N threads of their own
  --style      drawn modes: detailed (default) or classic
  --script     contract script: batch (default; regia.query_batch against the host's shared
               index), tables (positions into a table and a script-built index) or per-unit (a
               handle call per position, every query scanned in the script)
  --check-order  run serial, 1, 2, 4 and 8 workers and compare every service's output per tick
  --census     print each schedule's ambiguous system pairs (systems and the component or resource
               they conflict on), the executable order and the deterministic executor's refusal;
               one frame, no hash pin. With --json, the same text is written to FILE
  --digest     write per-tick per-service digests to FILE
  --frame-rows write the physics step time and its stages per measured frame to FILE (CSV)
  --ai-rows    write the AI targeting time and its stages per measured frame to FILE (CSV)
  --churn      replicated items on top of the battle: burst (1000 spawned in one tick, all removed
               one second later, every 2 s) or steady (50 spawned and 50 removed every tick)
  --gather     snapshot gather per-connection stages: claim (default; the calling thread and pool
               helpers take connections one at a time) or single (the calling thread alone)
  --spawn-templates  off: spawn records in full; on: a frame's spawn records after the first go
               as references to its spawn template (default: negotiated, which is on)
  --net-commit-share  on (default) or off: off copies each shared net update record per connection
               (same bytes; for timing the two in one binary)
  --vsync      windowed mode: present with vsync (default: off)";

/// Most units one run takes.
pub const MAX_UNITS: usize = 10_000;

impl ArmyConfig {
    /// Reads the arguments after the program name.
    ///
    /// # Errors
    /// An unknown flag, a missing or unreadable value, or a value out of range.
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Self, String> {
        fn number<T: std::str::FromStr>(name: &str, value: Option<String>) -> Result<T, String> {
            value
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| format!("{name} needs a number"))
        }
        let mut config = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--headless" => config.mode = Mode::Headless,
                "--offscreen" => config.mode = Mode::Offscreen,
                "--interest" => config.interest = true,
                "--hash" => config.hash = true,
                "--unique-meshes" => config.unique_meshes = true,
                "--rebuild-meshes" => config.rebuild_meshes = number(&arg, args.next())?,
                "--units" => config.units = number(&arg, args.next())?,
                "--lua-vms" => config.lua_vms = number(&arg, args.next())?,
                "--lua-parallel" => config.lua_parallel = true,
                "--clients" => config.clients = number(&arg, args.next())?,
                "--seed" => config.seed = number(&arg, args.next())?,
                "--ticks" => config.ticks = number(&arg, args.next())?,
                "--warmup" => config.warmup = number(&arg, args.next())?,
                "--png" => {
                    config.png = Some(args.next().ok_or("--png needs a file")?.into());
                }
                "--json" => {
                    config.json = Some(args.next().ok_or("--json needs a file")?.into());
                }
                "--contract" => {
                    config = match args.next().as_deref() {
                        Some("army200") => config.contract(200),
                        Some("army400") => config.contract(400),
                        _ => return Err("--contract needs army200 or army400".into()),
                    };
                }
                "--workers" => {
                    config.workers = match args.next().as_deref() {
                        Some("serial") => Workers::Serial,
                        Some("det") => Workers::Deterministic(0),
                        Some(v) if v.starts_with("det:") => {
                            let n = v["det:".len()..]
                                .parse::<usize>()
                                .ok()
                                .filter(|n| (0..=256).contains(n));
                            Workers::Deterministic(n.ok_or("--workers det:N needs N from 0 to 256")?)
                        }
                        v => Workers::Threads(
                            number::<usize>(&arg, v.map(str::to_owned))
                                .ok()
                                .filter(|n| (1..=256).contains(n))
                                .ok_or("--workers needs serial, det, det:N or 1 to 256")?,
                        ),
                    };
                }
                "--query-workers" => {
                    config.query_workers = number::<usize>(&arg, args.next())
                        .ok()
                        .filter(|n| (1..=256).contains(n))
                        .ok_or("--query-workers needs 1 to 256")?;
                }
                "--style" => {
                    config.style = match args.next().as_deref() {
                        Some("detailed") => Style::Detailed,
                        Some("classic") => Style::Classic,
                        _ => return Err("--style needs detailed or classic".into()),
                    };
                }
                "--script" => {
                    config.script = match args.next().as_deref() {
                        Some("batch") => Script::Batch,
                        Some("tables") => Script::Tables,
                        Some("per-unit") => Script::PerUnit,
                        _ => return Err("--script needs batch, tables or per-unit".into()),
                    };
                }
                "--check-order" => config.check_order = true,
                "--gather" => {
                    config.gather_claim = match args.next().as_deref() {
                        Some("claim") => true,
                        Some("single") => false,
                        _ => return Err("--gather needs claim or single".into()),
                    };
                }
                "--churn" => {
                    config.churn = match args.next().as_deref() {
                        Some("burst") => Some(Churn::Burst),
                        Some("steady") => Some(Churn::Steady),
                        _ => return Err("--churn needs burst or steady".into()),
                    };
                }
                "--spawn-templates" => {
                    config.spawn_templates = match args.next().as_deref() {
                        Some("off") => Some(false),
                        Some("on") => Some(true),
                        _ => return Err("--spawn-templates needs off or on".into()),
                    };
                }
                "--net-commit-share" => {
                    config.net_commit_share = match args.next().as_deref() {
                        Some("on") => true,
                        Some("off") => false,
                        _ => return Err("--net-commit-share needs on or off".into()),
                    };
                }
                "--vsync" => config.vsync = true,
                "--digest" => {
                    config.digest = Some(args.next().ok_or("--digest needs a file")?.into());
                }
                "--frame-rows" => {
                    config.frame_rows = Some(args.next().ok_or("--frame-rows needs a file")?.into());
                }
                "--ai-rows" => {
                    config.ai_rows = Some(args.next().ok_or("--ai-rows needs a file")?.into());
                }
                "--size" => {
                    let value = args.next().unwrap_or_default();
                    config.size = value
                        .split_once('x')
                        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                        .filter(|&(w, h): &(u32, u32)| (16..=8192).contains(&w) && (16..=8192).contains(&h))
                        .ok_or("--size needs WIDTHxHEIGHT, each 16 to 8192")?;
                }
                _ => return Err(format!("unknown argument {arg}")),
            }
        }
        if !(2..=MAX_UNITS).contains(&config.units) {
            return Err(format!("--units must be 2 to {MAX_UNITS}"));
        }
        if config.ticks == 0 {
            return Err("--ticks must be at least 1".into());
        }
        if config.lua_vms > 64 {
            return Err("--lua-vms must be at most 64".into());
        }
        if config.clients > 64 {
            return Err("--clients must be at most 64".into());
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<ArmyConfig, String> {
        ArmyConfig::parse(args.iter().map(ToString::to_string))
    }

    #[test]
    fn no_arguments_is_the_documented_default() {
        let config = parse(&[]).expect("defaults parse");
        assert_eq!(config, ArmyConfig::default());
        assert_eq!((config.units, config.lua_vms, config.clients), (200, 14, 8));
    }

    #[test]
    fn every_flag_is_read() {
        let config = parse(&[
            "--headless",
            "--units",
            "400",
            "--lua-vms",
            "3",
            "--lua-parallel",
            "--clients",
            "2",
            "--interest",
            "--seed",
            "9",
            "--ticks",
            "50",
            "--warmup",
            "5",
            "--size",
            "640x360",
            "--hash",
            "--json",
            "out.json",
            "--png",
            "last.png",
            "--unique-meshes",
            "--rebuild-meshes",
            "7",
            "--workers",
            "4",
            "--query-workers",
            "3",
            "--style",
            "classic",
            "--script",
            "per-unit",
            "--check-order",
            "--digest",
            "d.txt",
            "--frame-rows",
            "rows.csv",
            "--ai-rows",
            "ai.csv",
            "--churn",
            "steady",
            "--gather",
            "single",
            "--spawn-templates",
            "off",
            "--net-commit-share",
            "off",
            "--vsync",
        ])
        .expect("parses");
        let expected = ArmyConfig {
            mode: Mode::Headless,
            units: 400,
            lua_vms: 3,
            lua_parallel: true,
            clients: 2,
            interest: true,
            seed: 9,
            ticks: 50,
            warmup: 5,
            hash: true,
            json: Some("out.json".into()),
            png: Some("last.png".into()),
            size: (640, 360),
            unique_meshes: true,
            rebuild_meshes: 7,
            contract: false,
            workers: Workers::Threads(4),
            query_workers: 3,
            style: Style::Classic,
            script: Script::PerUnit,
            check_order: true,
            digest: Some("d.txt".into()),
            frame_rows: Some("rows.csv".into()),
            ai_rows: Some("ai.csv".into()),
            churn: Some(Churn::Steady),
            gather_claim: false,
            spawn_templates: Some(false),
            net_commit_share: false,
            vsync: true,
        };
        assert_eq!(config, expected);
    }

    #[test]
    fn det_workers_parse() {
        let zero = parse(&["--workers", "det"]).expect("det");
        assert_eq!(zero.workers, Workers::Deterministic(0));
        assert_eq!(zero.workers.name(), "det");
        let four = parse(&["--workers", "det:4"]).expect("det:4");
        assert_eq!(four.workers, Workers::Deterministic(4));
        assert_eq!(four.workers.name(), "det:4");
        assert!(parse(&["--workers", "det:0"]).is_ok());
        assert!(parse(&["--workers", "det:257"]).is_err());
    }

    #[test]
    fn contract_rates_meet_both_measured_points() {
        assert_eq!(contract_rate(200, 35.71, 65.72), 35.71);
        assert!((contract_rate(400, 35.71, 65.72) - 65.72).abs() < 1e-4);
        assert!((contract_rate(100, 35.71, 65.72) - 17.855).abs() < 1e-4);
        assert!((contract_rate(300, 347.0, 594.0) - 470.5).abs() < 1e-3);
        assert_eq!(contract_rate(0, 1.0, 2.0), 0.0);
    }

    #[test]
    fn the_contract_presets_set_the_run_and_later_flags_override() {
        let config = parse(&["--headless", "--contract", "army400"]).expect("parses");
        assert!(config.contract);
        assert_eq!((config.units, config.lua_vms, config.clients), (400, 1, 14));
        assert_eq!(
            (config.warmup, config.ticks, config.size),
            (1200, 1200, (1280, 720))
        );
        let config =
            parse(&["--contract", "army200", "--lua-vms", "8", "--workers", "serial"]).expect("parses");
        assert_eq!(
            (config.units, config.lua_vms, config.workers),
            (200, 8, Workers::Serial)
        );
    }

    #[test]
    fn bad_arguments_are_refused() {
        for args in [
            &["--units"][..],
            &["--units", "one"],
            &["--units", "1"],
            &["--units", "10001"],
            &["--ticks", "0"],
            &["--lua-vms", "65"],
            &["--clients", "65"],
            &["--size", "640"],
            &["--size", "1x1"],
            &["--json"],
            &["--unknown"],
            &["--contract", "army300"],
            &["--workers", "0"],
            &["--workers", "many"],
            &["--query-workers", "0"],
            &["--query-workers", "257"],
            &["--style", "retro"],
            &["--script", "fast"],
            &["--digest"],
            &["--frame-rows"],
            &["--ai-rows"],
            &["--churn"],
            &["--churn", "often"],
            &["--spawn-templates"],
            &["--spawn-templates", "maybe"],
            &["--net-commit-share", "maybe"],
        ] {
            assert!(parse(args).is_err(), "{args:?} must be refused");
        }
    }
}
