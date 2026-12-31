// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask replay-budget`: replays a project's recorded input in its own game and fails when
//! a frame-time limit of the project's `[perf_budget]` table is exceeded
//! (`docs/formats/regia-toml-perf-budget.md`, `book/agents/replay-budget.md`, ADR-16866).
//!
//! The command builds the game (or takes `--exe`), starts it without a window but with a GPU
//! device (`REGIA_SESSION_RENDER=offscreen`), draws the views offscreen until the pipelines are
//! warm, then calls `play.replay_budget`. The method's report goes to `--out` as JSON, whether it
//! passed or not; a run that ended without a report writes the error there instead.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use regia_agent::client::{Client, ClientError};
use regia_framework::perf_budget::{PerfBudget, REPORT_FORMAT, REPORT_VERSION};
use serde_json::{Value, json};

/// Pause between two polls of the starting game.
const POLL: Duration = Duration::from_millis(250);

/// Arguments of `cargo xtask replay-budget`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// The game project: the folder with `Regia.toml` (and `Cargo.toml` unless `--exe` is given).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// A built game to run instead of building the project. It needs the engine's `agent` feature.
    #[arg(long)]
    pub exe: Option<PathBuf>,
    /// The binary to build and run when the project has more than one.
    #[arg(long, conflicts_with = "exe")]
    pub bin: Option<String>,
    /// The Cargo profile of the build.
    #[arg(long, default_value = "release", conflicts_with = "exe")]
    pub profile: String,
    /// Another recording than the table's `replay` (a path inside the project).
    #[arg(long)]
    pub replay: Option<String>,
    /// Where the JSON report goes; the game's log is written beside it (`.log`).
    #[arg(long, default_value = "target/replay-budget/report.json")]
    pub out: PathBuf,
    /// Seconds the game may take to start and to warm its pipelines, each.
    #[arg(long, default_value_t = 180)]
    pub start_s: u64,
    /// Seconds the replay may take.
    #[arg(long, default_value_t = 1800)]
    pub timeout_s: u64,
    /// Arguments for the game, after `--`.
    #[arg(last = true)]
    pub game_args: Vec<OsString>,
}

/// Runs the command. Relative `--project` and `--out` paths are under `root`.
///
/// # Errors
/// A project without a budget or a replay, a failed build, a game that does not start, or an
/// output file that cannot be written.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let project = std::path::absolute(root.join(&args.project))?;
    if !project.is_dir() {
        bail!("no project folder {}", project.display());
    }
    let budget = PerfBudget::load(&project)?;
    if budget.is_none() && args.replay.is_none() {
        bail!(
            "{} has no [perf_budget] table; add one, or name a recording with --replay to measure without limits",
            project.join("Regia.toml").display()
        );
    }
    let out = std::path::absolute(root.join(&args.out))?;
    let folder = out.parent().context("--out needs a file name")?;
    fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;

    let exe = match &args.exe {
        Some(exe) => root.join(exe),
        None => build_game(&project, args)?,
    };
    let agent_dir = folder.join(format!("agent-{}", std::process::id()));
    fs::create_dir_all(&agent_dir).with_context(|| format!("creating {}", agent_dir.display()))?;
    let log = out.with_extension("log");
    let outcome = measure(&project, &exe, &agent_dir, &log, budget.unwrap_or_default(), args);
    // The folder holds the endpoint and its token of a process that has ended.
    let _ = fs::remove_dir_all(&agent_dir);
    let (body, passed) = report_body(outcome?);
    let text = serde_json::to_string_pretty(&body)?;
    fs::write(&out, text + "\n").with_context(|| format!("writing {}", out.display()))?;
    print!("{}", summary(&body));
    println!("report: {}\nlog: {}", out.display(), log.display());
    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Builds the project's game and returns its executable.
fn build_game(project: &Path, args: &Args) -> Result<PathBuf> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--message-format=json-render-diagnostics", "--profile"])
        .arg(&args.profile)
        .arg("--manifest-path")
        .arg(project.join("Cargo.toml"))
        .stderr(Stdio::inherit());
    if let Some(bin) = &args.bin {
        cmd.args(["--bin", bin]);
    }
    let output = cmd.output().context("running cargo build")?;
    if !output.status.success() {
        bail!("cargo build failed ({})", output.status);
    }
    game_executable(&String::from_utf8_lossy(&output.stdout), args.bin.as_deref())
}

/// The game's executable from cargo's JSON messages: the one binary built, or the one named `bin`.
fn game_executable(messages: &str, bin: Option<&str>) -> Result<PathBuf> {
    let found: Vec<(String, PathBuf)> = messages
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|m| m["reason"] == "compiler-artifact")
        .filter(|m| {
            m["target"]["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .filter_map(|m| {
            let name = m["target"]["name"].as_str()?.to_owned();
            let exe = PathBuf::from(m["executable"].as_str()?);
            bin.is_none_or(|bin| bin == name).then_some((name, exe))
        })
        .collect();
    match found.as_slice() {
        [(_, exe)] => Ok(exe.clone()),
        [] => bail!("the project builds no binary; name the game with --exe"),
        many => {
            let names: Vec<&str> = many.iter().map(|(name, _)| name.as_str()).collect();
            bail!("the project builds {}; choose one with --bin", names.join(", "))
        }
    }
}

/// Ends the game when the command returns, on an error path too.
struct Game(Child);

impl Drop for Game {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the game, warms it and asks for the measurement. The inner result is the method's.
fn measure(
    project: &Path,
    exe: &Path,
    agent_dir: &Path,
    log: &Path,
    budget: PerfBudget,
    args: &Args,
) -> Result<Result<Value, ClientError>> {
    let file = File::create(log).with_context(|| format!("creating {}", log.display()))?;
    let mut cmd = Command::new(exe);
    cmd.args(&args.game_args)
        .current_dir(project)
        .env("REGIA_SESSION_RENDER", "offscreen")
        .env("REGIA_AGENT_DIR", agent_dir)
        .env("REGIA_PROJECT_DIR", project)
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    let assets = project.join("assets");
    if assets.is_dir() {
        cmd.env("REGIA_ASSETS", assets);
    }
    let mut game = Game(
        cmd.spawn()
            .with_context(|| format!("starting {}", exe.display()))?,
    );
    let start_limit = Duration::from_secs(args.start_s);
    let mut client = connect(agent_dir, &mut game.0, start_limit, log)?;
    client.set_read_timeout(Some(start_limit))?;
    warm(&mut client, budget.resolution, start_limit);

    // The game answers first when time runs out: its error says how far the replay came.
    client.set_read_timeout(Some(Duration::from_secs(args.timeout_s.saturating_add(30))))?;
    let mut params = json!({ "timeout_ms": args.timeout_s.saturating_mul(1000) });
    if let Some(replay) = &args.replay {
        params["replay"] = json!(replay);
    }
    let answer = client.call("play.replay_budget", params);
    let _ = client.call("quit.request", json!({}));
    Ok(answer)
}

/// Waits for the game's agent endpoint and connects to it.
fn connect(agent_dir: &Path, game: &mut Child, limit: Duration, log: &Path) -> Result<Client> {
    let start = Instant::now();
    loop {
        if let Ok((endpoint, token)) = regia_agent::endpoint::read(agent_dir)
            && let Ok(client) = Client::connect(&endpoint.url, &token)
        {
            return Ok(client);
        }
        if let Some(status) = game.try_wait()? {
            bail!(
                "the game ended ({status}) before its agent endpoint appeared; see {}",
                log.display()
            );
        }
        if start.elapsed() > limit {
            bail!(
                "no agent endpoint after {} s (the build needs the `agent` feature); see {}",
                limit.as_secs(),
                log.display()
            );
        }
        std::thread::sleep(POLL);
    }
}

/// Draws the views at the budget's size until no pipeline is compiling, so the replay measures
/// frames and not a cold shader cache. Without a renderer there is nothing to warm.
fn warm(client: &mut Client, [width, height]: [u32; 2], limit: Duration) {
    let draw = json!({ "on": true, "width": width, "height": height });
    if let Err(error) = client.call("render.headless_draw", draw) {
        println!("replay-budget: no offscreen renderer ({error}); measuring CPU time only");
        return;
    }
    let start = Instant::now();
    // The first drawn frames are what queues the views' pipelines.
    let mut quiet = 0;
    while quiet < 4 {
        std::thread::sleep(POLL);
        match client.call("render.pipeline_warm", json!({})) {
            Ok(state) if state["boot_background"]["idle"] == true => quiet += 1,
            Ok(_) => quiet = 0,
            Err(error) => {
                println!("replay-budget: render.pipeline_warm: {error}; not waiting for pipelines");
                return;
            }
        }
        if start.elapsed() > limit {
            println!(
                "replay-budget: pipelines still compile after {} s; measuring anyway",
                limit.as_secs()
            );
            return;
        }
    }
}

/// The JSON to write and whether the run passed. An over-budget answer carries the full report; any
/// other failure becomes a body with `error` in its place.
fn report_body(answer: Result<Value, ClientError>) -> (Value, bool) {
    let failed = |code: &str, message: String| {
        json!({
            "format": REPORT_FORMAT,
            "version": REPORT_VERSION,
            "passed": false,
            "error": { "code": code, "message": message },
        })
    };
    match answer {
        Ok(report) => {
            let passed = report["passed"] == true;
            (report, passed)
        }
        Err(ClientError::Rpc(error)) => {
            let mut data = error.data.unwrap_or_default();
            if let Some(report) = data.get_mut("report").map(Value::take) {
                return (report, false);
            }
            let mut body = failed(data["code"].as_str().unwrap_or("error"), error.message);
            if let Some(tick) = data.get("tick") {
                body["error"]["tick"] = tick.clone();
            }
            (body, false)
        }
        Err(error) => (failed("no_answer", error.to_string()), false),
    }
}

/// The report as a few lines of text.
fn summary(body: &Value) -> String {
    let mut text = String::new();
    if let Some(error) = body.get("error") {
        let _ = writeln!(
            text,
            "replay-budget: FAILED {}: {}",
            error["code"].as_str().unwrap_or("error"),
            error["message"].as_str().unwrap_or_default()
        );
        return text;
    }
    let run = &body["run"];
    let _ = writeln!(
        text,
        "replay-budget: {} on {} ({} build), state hashes {}",
        body["budget"]["replay"].as_str().unwrap_or("?"),
        run["adapter"].as_str().unwrap_or("no GPU"),
        run["build"].as_str().unwrap_or("?"),
        if run["hashes_checked"] == true {
            "checked"
        } else {
            "not checked"
        }
    );
    for name in ["work", "cpu", "gpu"] {
        let stats = &body[name];
        if stats.is_null() {
            let _ = writeln!(text, "  {name:<5} not measured");
            continue;
        }
        let ms = |key: &str| stats[key].as_f64().unwrap_or_default();
        let _ = writeln!(
            text,
            "  {name:<5} p50 {:.3}  p95 {:.3}  p99 {:.3}  max {:.3} ms over {} frames",
            ms("p50_ms"),
            ms("p95_ms"),
            ms("p99_ms"),
            ms("max_ms"),
            stats["frames"]
        );
    }
    for frame in body["worst"].as_array().into_iter().flatten() {
        let spans: Vec<String> = frame["spans"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|span| {
                format!(
                    "{} {} {:.3}",
                    span["source"].as_str().unwrap_or("?"),
                    span["name"].as_str().unwrap_or("?"),
                    span["ms"].as_f64().unwrap_or_default()
                )
            })
            .collect();
        let _ = writeln!(
            text,
            "  frame {:>6}  {:.3} ms  {}",
            frame["frame"],
            frame["work_ms"].as_f64().unwrap_or_default(),
            spans.join(", ")
        );
    }
    for over in body["exceeded"].as_array().into_iter().flatten() {
        let _ = writeln!(
            text,
            "  OVER {} {:.3} ms, budget {:.3} ms",
            over["limit"].as_str().unwrap_or("?"),
            over["measured_ms"].as_f64().unwrap_or_default(),
            over["budget_ms"].as_f64().unwrap_or_default()
        );
    }
    let _ = writeln!(
        text,
        "replay-budget: {}",
        if body["passed"] == true { "PASS" } else { "FAILED" }
    );
    text
}

#[cfg(test)]
mod tests {
    use regia_agent::protocol::RpcError;

    use super::*;

    fn artifact(name: &str, kind: &str, exe: Option<&str>) -> String {
        json!({
            "reason": "compiler-artifact",
            "target": { "name": name, "kind": [kind] },
            "executable": exe,
        })
        .to_string()
    }

    #[test]
    fn the_one_binary_is_the_game() {
        let lib = artifact("game", "lib", None);
        let game = artifact("game", "bin", Some("/t/game"));
        let tool = artifact("tool", "bin", Some("/t/tool"));
        let one = format!("{lib}\nnot json\n{game}");
        assert_eq!(game_executable(&one, None).expect("one"), Path::new("/t/game"));
        let two = format!("{lib}\n{game}\n{tool}");
        let error = game_executable(&two, None).expect_err("ambiguous").to_string();
        assert!(error.contains("game, tool"), "{error}");
        assert_eq!(
            game_executable(&two, Some("tool")).expect("named"),
            Path::new("/t/tool")
        );
        assert!(game_executable(&lib, None).is_err());
    }

    fn report(passed: bool) -> Value {
        let stats = json!({ "frames": 3, "p50_ms": 1.0, "p95_ms": 2.0, "p99_ms": 2.0, "max_ms": 9.0 });
        json!({
            "passed": passed,
            "budget": { "replay": "run.regiademo" },
            "run": { "adapter": null, "build": "release", "hashes_checked": true },
            "work": stats, "cpu": stats, "gpu": null,
            "exceeded": if passed { json!([]) } else { json!([{ "limit": "max_ms", "budget_ms": 5.0, "measured_ms": 9.0 }]) },
            "worst": [{ "frame": 7, "work_ms": 9.0, "spans": [{ "name": "physics", "ms": 8.0, "source": "cpu" }] }],
        })
    }

    #[test]
    fn an_over_budget_answer_keeps_its_report() {
        let mut error = RpcError::new(-32600, "budget_exceeded", "over", "hint");
        if let Some(data) = &mut error.data {
            data["report"] = report(false);
        }
        let (body, passed) = report_body(Err(ClientError::Rpc(error)));
        assert!(!passed);
        assert_eq!(body, report(false));
        let text = summary(&body);
        assert!(text.contains("OVER max_ms 9.000 ms, budget 5.000 ms"), "{text}");
        assert!(text.contains("cpu physics 8.000"), "{text}");
        assert!(text.ends_with("FAILED\n"), "{text}");
    }

    #[test]
    fn a_desync_fails_without_statistics() {
        let mut error = RpcError::new(-32600, "replay_desync", "differs", "hint");
        if let Some(data) = &mut error.data {
            data["tick"] = json!(12);
        }
        let (body, passed) = report_body(Err(ClientError::Rpc(error)));
        assert!(!passed);
        assert_eq!(body["error"]["code"], "replay_desync");
        assert_eq!(body["error"]["tick"], 12);
        assert!(summary(&body).contains("FAILED replay_desync"));
    }

    #[test]
    fn a_passing_report_passes() {
        let (body, passed) = report_body(Ok(report(true)));
        assert!(passed);
        assert!(summary(&body).ends_with("PASS\n"));
    }
}
