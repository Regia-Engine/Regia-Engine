// SPDX-License-Identifier: MPL-2.0
//! Pixel capture and player-rule adapters for package parity (ADR-11298).
mod platform;
use regia_agent::release_tools::{VIEWS, compare_stills};
use regia_cli::session::{Poll, decode_base64};
use regia_core::project_path::canonicalize_plain;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

/// Dispatch opt-in proof modes. Returns `None` for the original access-trace mode.
pub(super) fn run(args: &[String]) -> Option<i32> {
    if args.iter().any(|s| matches!(s.as_str(), "--help" | "-h")) {
        return None;
    }
    if !args
        .iter()
        .any(|s| matches!(s.as_str(), "--pixels" | "--player-bin"))
    {
        return None;
    }
    let result = execute(args);
    Some(match result {
        Ok(report) => {
            println!("{report}");
            if report["ok"] == true { 0 } else { 1 }
        }
        Err(error) => {
            eprintln!("parity_proof: {error:#}");
            2
        }
    })
}

fn option(args: &[String], name: &str) -> anyhow::Result<Option<String>> {
    match args.iter().position(|s| s == name) {
        Some(i) => Ok(Some(
            args.get(i + 1)
                .filter(|s| !s.starts_with("--"))
                .ok_or_else(|| anyhow::anyhow!("{name} requires a value"))?
                .clone(),
        )),
        None => Ok(None),
    }
}
fn required(args: &[String], name: &str) -> anyhow::Result<String> {
    option(args, name)?.ok_or_else(|| anyhow::anyhow!("{name} is required"))
}

fn execute(args: &[String]) -> anyhow::Result<Value> {
    // Proof modes deliberately reject unrelated trace flags rather than silently skipping a gate.
    let mut index = 0;
    while index < args.len() {
        let flag = &args[index];
        match flag.as_str() {
            "--pixels" | "--json" | "--system-trace" => index += 1,
            "--dev-stills" | "--package-stills" | "--threshold" | "--capture-plan" | "--dev-command"
            | "--package-command" | "--dev-root" | "--package-root" | "--out" | "--player-bin"
            | "--dev-bin" | "--forbidden" | "--timeout-seconds" | "--width" | "--height" => {
                required(args, flag)?;
                index += 2;
            }
            _ => anyhow::bail!("unknown proof option {flag}"),
        }
    }
    if option(args, "--player-bin")?.is_some() {
        if args
            .iter()
            .filter(|s| s.starts_with("--"))
            .any(|s| !["--player-bin", "--dev-bin", "--forbidden", "--json"].contains(&s.as_str()))
        {
            anyhow::bail!("player proof cannot be combined with capture or pixel options");
        }
        use std::io::Read;
        let rule_path = required(args, "--forbidden")?;
        let meta = fs::symlink_metadata(&rule_path)?;
        if !meta.is_file() || meta.len() > 1024 * 1024 {
            anyhow::bail!("player_rules_invalid: rules must be a regular text file of at most 1 MiB");
        }
        let mut rule_text = String::new();
        fs::File::open(rule_path)?
            .take(1024 * 1024 + 1)
            .read_to_string(&mut rule_text)?;
        if rule_text.len() > 1024 * 1024 {
            anyhow::bail!("player_rules_invalid: rule file grew beyond its limit");
        }
        let rules = rule_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        return crate::commands::package_parity::agent_proof(
            &json!({"mode":"player","player_bin":required(args,"--player-bin")?,"dev_bin":required(args,"--dev-bin")?,"rules":rules}),
        );
    }
    if args
        .iter()
        .any(|s| matches!(s.as_str(), "--dev-bin" | "--forbidden"))
    {
        anyhow::bail!("player options require --player-bin");
    }
    let seconds = option(args, "--timeout-seconds")?
        .map(|s| s.parse::<u64>())
        .transpose()?
        .unwrap_or(900);
    if seconds == 0 || seconds > 86_400 {
        anyhow::bail!("parity_bad_params: timeout-seconds must be 1..=86400");
    }
    let timeout = Duration::from_secs(seconds);
    let width = option(args, "--width")?
        .map(|s| s.parse::<u32>())
        .transpose()?
        .unwrap_or(1280);
    let height = option(args, "--height")?
        .map(|s| s.parse::<u32>())
        .transpose()?
        .unwrap_or(720);
    if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
        anyhow::bail!("parity_bad_params: capture dimensions must be 1..=4096");
    }
    let dimensions = (width, height);
    let threshold = option(args, "--threshold")?
        .map(|s| s.parse::<f64>())
        .transpose()?
        .unwrap_or(0.03);
    if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
        anyhow::bail!("parity_bad_params: threshold must be in 0..=1");
    }
    let (dev, pkg, audit) = if let Some(plan_path) = option(args, "--capture-plan")? {
        if args
            .iter()
            .any(|s| matches!(s.as_str(), "--dev-stills" | "--package-stills"))
        {
            anyhow::bail!("capture plan cannot reuse offline still directories");
        }
        let plan: Value = serde_json::from_slice(&fs::read(plan_path)?)?;
        validate_plan(&plan)?;
        let out = PathBuf::from(required(args, "--out")?);
        // Refuse stale output; a partial or failed run cannot masquerade as a fresh capture.
        fs::create_dir(&out)?;
        let out = canonicalize_plain(&out)?;
        let mut audits = Vec::new();
        for side in ["dev", "package"] {
            audits.push(capture(
                &required(args, &format!("--{side}-command"))?,
                Path::new(&required(args, &format!("--{side}-root"))?),
                &out.join(side),
                &plan,
                args.iter().any(|s| s == "--system-trace"),
                timeout,
                dimensions,
            )?);
        }
        (out.join("dev"), out.join("package"), json!(audits))
    } else {
        if args.iter().any(|s| {
            matches!(
                s.as_str(),
                "--dev-command"
                    | "--package-command"
                    | "--system-trace"
                    | "--out"
                    | "--dev-root"
                    | "--package-root"
                    | "--timeout-seconds"
                    | "--width"
                    | "--height"
            )
        }) {
            anyhow::bail!("capture commands require --capture-plan and --out");
        }
        (
            required(args, "--dev-stills")?.into(),
            required(args, "--package-stills")?.into(),
            Value::Null,
        )
    };
    let mut report = compare_stills(&dev, &pkg, threshold).map_err(|code| anyhow::anyhow!(code))?;
    report["file_audit"] = audit;
    if option(args, "--capture-plan")?.is_some() {
        if report["views"].as_array().into_iter().flatten().any(|v| {
            v["width"].as_u64() != Some(u64::from(width)) || v["height"].as_u64() != Some(u64::from(height))
        }) {
            anyhow::bail!("parity_image_size: capture dimensions differ from the requested size");
        }
        let package_log =
            fs::read_to_string(pkg.join("stderr.log"))? + &fs::read_to_string(pkg.join("stdout.log"))?;
        let missing_lines = package_log
            .lines()
            .filter(|line| {
                let line = line.to_ascii_lowercase();
                [
                    "missing asset",
                    "no such file",
                    "fell back",
                    "fallback",
                    "not found",
                ]
                .iter()
                .any(|pattern| line.contains(pattern))
            })
            .count();
        report["package_log_failures"] = json!(missing_lines);
        if missing_lines > 0 {
            report["ok"] = json!(false);
        }
        let trace_name = if args.iter().any(|s| s == "--system-trace") {
            "system.normalized.trace"
        } else {
            "assets.trace"
        };
        let dev_root = canonicalize_plain(Path::new(&required(args, "--dev-root")?))?;
        let package_root = canonicalize_plain(Path::new(&required(args, "--package-root")?))?;
        let paths = regia_asset::package_parity::diff_paths_mode(
            &dev.join(trace_name),
            &dev_root,
            &pkg.join(trace_name),
            &package_root,
            false,
        )?;
        if paths.exit_code != 0 {
            report["ok"] = json!(false);
        }
        report["access_parity"] = paths.json_value();
    }
    Ok(report)
}

fn validate_plan(plan: &Value) -> anyhow::Result<()> {
    let views = plan
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("capture plan must map seven view names to agent-call arrays"))?;
    if views.len() != VIEWS.len() {
        anyhow::bail!("capture plan requires six cameras and chase");
    }
    for view in VIEWS {
        let steps = views
            .get(view)
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("missing view {view}"))?;
        if steps.len() > 256 {
            anyhow::bail!("too many capture steps");
        }
        for step in steps {
            if step["method"].as_str().is_none() || !step["params"].is_object() {
                anyhow::bail!("each step requires method and params");
            }
        }
    }
    Ok(())
}

fn set_deadline(client: &mut regia_agent::client::Client, deadline: Instant) -> anyhow::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        anyhow::bail!("parity_run_failed: side capture timeout");
    }
    client.set_read_timeout(Some(remaining.min(Duration::from_secs(130))))?;
    Ok(())
}

fn require_step_pass(response: &Value) -> anyhow::Result<()> {
    if ["ok", "pass", "satisfied"]
        .iter()
        .any(|key| response.get(*key) == Some(&Value::Bool(false)))
    {
        anyhow::bail!("parity_run_failed: capture plan assertion or wait failed");
    }
    Ok(())
}

fn capture(
    command: &str,
    root: &Path,
    out: &Path,
    plan: &Value,
    system_trace: bool,
    timeout: Duration,
    dimensions: (u32, u32),
) -> anyhow::Result<Value> {
    let root = canonicalize_plain(root)?;
    fs::create_dir(out)?;
    let home = out.join("home");
    fs::create_dir(&home)?;
    let asset_trace = out.join("assets.trace");
    fs::write(&asset_trace, [])?;
    let system = out.join("system.trace");
    let mut cmd = if system_trace {
        if !cfg!(target_os = "linux") {
            anyhow::bail!("parity_system_trace_unsupported: Linux strace required");
        }
        let mut c = regia_core::program::command("strace");
        c.args([
            "--kill-on-exit",
            "-f",
            "-qq",
            "-y",
            "-s",
            "4096",
            "-e",
            "trace=open,openat,openat2",
            "-o",
        ])
        .arg(&system)
        .args(["sh", "-c", &format!("exec {command}")]);
        c
    } else {
        platform::shell(command)
    };
    cmd.current_dir(&root)
        .env("REGIA_ASSET_TRACE", &asset_trace)
        .env("REGIA_PARITY_ROOT", &root)
        .env("REGIA_PROJECT_DIR", &root)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", home.join("config"))
        .env("LOCALAPPDATA", home.join("local"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .stdout(Stdio::from(fs::File::create(out.join("stdout.log"))?))
        .stderr(Stdio::from(fs::File::create(out.join("stderr.log"))?));
    let agent_dir = out.join("agent");
    fs::create_dir(&agent_dir)?;
    cmd.env("REGIA_AGENT_DIR", &agent_dir)
        .env_remove(regia_agent::transport::AGENT_PORT_ENV)
        .stdin(Stdio::piped());
    platform::isolate(&mut cmd);
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| anyhow::anyhow!("parity_bad_params: timeout is too large"))?;
    let mut process = cmd.spawn()?;
    // Always stop our child, including on a failed RPC or missing screenshot.
    let result = (|| -> anyhow::Result<()> {
        let poll = Poll::default().with_budget(timeout.as_secs());
        let mut ready = None;
        for _ in 0..poll.max_attempts {
            if let Ok(endpoint) = regia_agent::endpoint::read(&agent_dir) {
                ready = Some(endpoint);
                break;
            }
            if process.try_wait()?.is_some() {
                anyhow::bail!("parity_run_failed: child exited before agent readiness");
            }
            poll.pause_public();
        }
        let (endpoint, token) =
            ready.ok_or_else(|| anyhow::anyhow!("parity_run_failed: agent readiness timed out"))?;
        let mut client = regia_agent::client::Client::connect(&endpoint.url, &token)?;
        for view in VIEWS {
            for step in plan[view]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("invalid capture steps"))?
            {
                set_deadline(&mut client, deadline)?;
                let response = client.call(
                    step["method"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("invalid method"))?,
                    step["params"].clone(),
                )?;
                require_step_pass(&response)?;
            }
            set_deadline(&mut client, deadline)?;
            let shot = client.call(
                "seeing.screenshot",
                json!({"target":"offscreen","width":dimensions.0,"height":dimensions.1}),
            )?;
            let bytes = decode_base64(
                shot["png_base64"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("screenshot has no PNG"))?,
            )
            .map_err(anyhow::Error::msg)?;
            fs::write(out.join(format!("{view}.png")), bytes)?;
        }
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        let _ = client.call("quit.request", json!({"mode":"fast"}));
        Ok(())
    })();
    process.stdin.take();
    let poll = Poll::default();
    let mut exit = None;
    for _ in 0..poll.max_attempts {
        match process.try_wait() {
            Ok(Some(status)) => {
                exit = Some(status);
                break;
            }
            Err(_) => break,
            Ok(None) => poll.pause_public(),
        }
    }
    if exit.is_none() {
        platform::kill_tree(&mut process);
        let reap = Poll::default().with_budget(5);
        for _ in 0..reap.max_attempts {
            if let Ok(Some(_)) = process.try_wait() {
                break;
            }
            reap.pause_public();
        }
        if !matches!(process.try_wait(), Ok(Some(_))) {
            anyhow::bail!(
                "parity_cleanup_failed: child {} did not exit after its group was signaled",
                process.id()
            );
        }
    }
    result.map_err(|error| with_side_log(error, out))?;
    if !exit.is_some_and(|s| s.success()) {
        return Err(with_side_log(
            anyhow::anyhow!("parity_run_failed: child failed or did not quit within the cleanup budget"),
            out,
        ));
    }
    if system_trace {
        crate::commands::package_parity_trace::audit(&system, &asset_trace, &root)
    } else {
        Ok(json!({"coverage":"asset_layer_only","bypass_reads_checked":false}))
    }
}

/// Bytes read from the end of a side's stderr log when a capture fails.
const SIDE_LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Appends the side name, its stderr log path and the log's last non-empty line to a capture
/// failure, so a child that dies (for example on a missing packaged file) names its own error.
/// The error code stays the message prefix.
fn with_side_log(error: anyhow::Error, out: &Path) -> anyhow::Error {
    use std::io::{Read, Seek, SeekFrom};
    let log = out.join("stderr.log");
    let side = out
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let last = fs::File::open(&log).ok().and_then(|mut file| {
        let len = file.metadata().ok()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(SIDE_LOG_TAIL_BYTES)))
            .ok()?;
        let mut tail = Vec::new();
        file.take(SIDE_LOG_TAIL_BYTES).read_to_end(&mut tail).ok()?;
        String::from_utf8_lossy(&tail)
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| line.chars().take(400).collect::<String>())
    });
    match last {
        Some(line) => anyhow::anyhow!(
            "{error:#} ({side} log {}; last stderr line: {line})",
            log.display()
        ),
        None => anyhow::anyhow!("{error:#} ({side} log {}; stderr is empty)", log.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_proof_modes_and_invalid_timeouts_are_rejected_before_io() {
        for args in [
            vec![
                "--player-bin",
                "player",
                "--dev-bin",
                "dev",
                "--forbidden",
                "rules",
                "--capture-plan",
                "plan",
            ],
            vec!["--pixels", "--timeout-seconds", "0"],
            vec!["--pixels", "--width", "0"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(execute(&args).is_err());
        }
    }
    #[test]
    fn capture_steps_fail_on_unsatisfied_waits_and_assertions() {
        assert!(require_step_pass(&json!({"satisfied":false})).is_err());
        assert!(require_step_pass(&json!({"pass":false,"failed":1})).is_err());
        assert!(require_step_pass(&json!({"pass":true,"failed":0})).is_ok());
    }
    #[test]
    fn capture_plan_requires_all_views_and_valid_calls() {
        assert!(validate_plan(&json!({})).is_err());
        let plan: Value = VIEWS.into_iter().map(|v| (v.to_owned(), json!([]))).collect();
        assert!(validate_plan(&plan).is_ok());
        let mut bad = plan;
        bad["chase"] = json!([{"method":7,"params":{}}]);
        assert!(validate_plan(&bad).is_err());
    }
}

#[cfg(all(test, any(unix, windows)))]
mod capture_e2e {
    use super::*;
    use regia_agent::protocol::{Endpoint, Response};

    #[test]
    fn mock_agent_child() {
        if std::env::var("REGIA_PARITY_MOCK_CHILD").as_deref() != Ok("1") {
            return;
        }
        // Closing the held-open stdin is the harness's deterministic shutdown signal.
        let _stdin_monitor = std::thread::spawn(|| {
            use std::io::Read;
            let mut input = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut input);
            std::process::exit(0);
        });
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(
            std::env::var_os("REGIA_PROJECT_DIR").map(PathBuf::from),
            Some(cwd)
        );
        let dir = PathBuf::from(std::env::var_os("REGIA_AGENT_DIR").expect("agent dir"));
        let home = PathBuf::from(std::env::var_os("HOME").expect("home"));
        assert_eq!(dir.parent(), home.parent());
        assert_eq!(
            std::env::var_os("APPDATA").map(PathBuf::from),
            Some(home.join("config"))
        );
        assert_eq!(
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            Some(home.join("local"))
        );
        // A child that refuses to start, as a game does when a packaged file is missing.
        if std::env::var_os("REGIA_PARITY_MOCK_EXIT_EARLY").is_some() {
            eprintln!("fixture: error[scene_file_missing]: scene/gone.ron does not exist");
            std::process::exit(3);
        }
        // A direct read that bypasses the asset server, for the live strace proof.
        if let Some(rel) = std::env::var_os("REGIA_PARITY_MOCK_READ") {
            let _ = fs::read(&rel);
        }
        let token = regia_agent::endpoint::new_token();
        let server = regia_agent::server::start(token.clone()).expect("server");
        regia_agent::endpoint::write(
            &dir,
            &Endpoint {
                url: format!("ws://{}", server.addr),
                pid: std::process::id(),
                protocol: "0".into(),
                token_file: "token".into(),
                app: "parity-fixture".into(),
            },
            &token,
        )
        .expect("advertise");
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(2, 2, image::Rgb([100; 3])));
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).expect("png");
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(png.get_ref());
        while let Ok(inbound) = server.inbox.recv() {
            let result = match inbound.request.method.as_str() {
                "seeing.screenshot" => {
                    assert_eq!(inbound.request.params["target"], "offscreen");
                    assert_eq!(inbound.request.params["width"], 2);
                    assert_eq!(inbound.request.params["height"], 2);
                    json!({"png_base64":encoded,"width":2,"height":2})
                }
                "play.wait_until" => json!({"satisfied":inbound.request.params["fixture_satisfied"]}),
                "quit.request" => json!({"will_exit":true}),
                _ => json!({"ok":true}),
            };
            let quit = inbound.request.method == "quit.request";
            inbound
                .reply
                .send(Response::ok(inbound.request.id.unwrap_or(Value::Null), result))
                .expect("reply");
            if quit {
                break;
            }
        }
    }

    fn fixture_command() -> String {
        fixture_command_with("")
    }

    /// cmd.exe form: quoted `set` assignments and a quoted program path, as a user would write
    /// a command whose path contains spaces.
    #[cfg(windows)]
    fn fixture_command_with(extra_env: &str) -> String {
        let exe = std::env::current_exe().expect("test exe");
        let sets: String = std::iter::once("REGIA_PARITY_MOCK_CHILD=1")
            .chain(extra_env.split_whitespace())
            .map(|assignment| format!("set \"{assignment}\" && "))
            .collect();
        format!(
            "{sets}\"{}\" --exact commands::package_parity_proof::capture_e2e::mock_agent_child --nocapture",
            exe.display()
        )
    }

    #[cfg(unix)]
    fn fixture_command_with(extra_env: &str) -> String {
        let exe = std::env::current_exe()
            .expect("test exe")
            .to_string_lossy()
            .replace('\'', "'\\''");
        format!(
            "env REGIA_PARITY_MOCK_CHILD=1 {extra_env} '{exe}' --exact commands::package_parity_proof::capture_e2e::mock_agent_child --nocapture"
        )
    }

    #[test]
    fn captures_seven_pairs_over_real_agent_transport_and_rejects_stale_output() {
        let root = regia_test_utils::unique_temp_dir("parity-capture-e2e");
        let dev = root.join("project");
        let pkg = root.join("package");
        fs::create_dir(&dev).expect("dev");
        fs::create_dir(&pkg).expect("pkg");
        let plan: Value = VIEWS
            .into_iter()
            .map(|v| {
                (
                    v.to_owned(),
                    json!([{"method":"play.wait_until","params":{"fixture_satisfied":true}}]),
                )
            })
            .collect();
        let plan_path = root.join("plan.json");
        fs::write(&plan_path, plan.to_string()).expect("plan");
        let out = root.join("captures");
        let args = vec![
            "--pixels".into(),
            "--width".into(),
            "2".into(),
            "--height".into(),
            "2".into(),
            "--capture-plan".into(),
            plan_path.display().to_string(),
            "--out".into(),
            out.display().to_string(),
            "--dev-root".into(),
            dev.display().to_string(),
            "--package-root".into(),
            pkg.display().to_string(),
            "--dev-command".into(),
            fixture_command(),
            "--package-command".into(),
            fixture_command(),
        ];
        let report = execute(&args).expect("capture");
        assert_eq!(report["ok"], true);
        assert_eq!(report["views"].as_array().expect("views").len(), 7);
        assert_eq!(report["file_audit"][0]["bypass_reads_checked"], false);
        for side in ["dev", "package"] {
            for view in VIEWS {
                assert!(out.join(side).join(format!("{view}.png")).is_file());
            }
        }
        assert!(execute(&args).is_err(), "stale captures must not be reused");
        fs::remove_dir_all(root).expect("cleanup");
    }

    /// Live `--system-trace` proof: real `strace` over the real capture loop. Ignored by
    /// default because build hosts may lack strace; run it with `--ignored` where strace exists.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs Linux strace with -y and --kill-on-exit; run with --ignored"]
    fn live_strace_capture_sees_direct_reads_and_feeds_the_missing_file_gate() {
        let root = regia_test_utils::unique_temp_dir("parity-capture-strace");
        let dev = root.join("project");
        let pkg = root.join("package");
        for side in [&dev, &pkg] {
            fs::create_dir_all(side.join("assets")).expect("assets");
            fs::write(side.join("assets/direct.bin"), b"bytes").expect("asset");
        }
        let plan: Value = VIEWS
            .into_iter()
            .map(|v| {
                (
                    v.to_owned(),
                    json!([{"method":"play.wait_until","params":{"fixture_satisfied":true}}]),
                )
            })
            .collect();
        let plan_path = root.join("plan.json");
        fs::write(&plan_path, plan.to_string()).expect("plan");
        let command = fixture_command_with("REGIA_PARITY_MOCK_READ=assets/direct.bin");
        let args_for = |out: &Path| -> Vec<String> {
            [
                "--pixels",
                "--system-trace",
                "--width",
                "2",
                "--height",
                "2",
                "--capture-plan",
            ]
            .into_iter()
            .map(str::to_owned)
            .chain([
                plan_path.display().to_string(),
                "--out".into(),
                out.display().to_string(),
            ])
            .chain(["--dev-root".into(), dev.display().to_string()])
            .chain(["--package-root".into(), pkg.display().to_string()])
            .chain(["--dev-command".into(), command.clone()])
            .chain(["--package-command".into(), command.clone()])
            .collect()
        };
        let out = root.join("captures");
        let report = execute(&args_for(&out)).expect("live strace capture");
        assert_eq!(report["ok"], true, "{report}");
        for audit in report["file_audit"].as_array().expect("audits") {
            assert_eq!(audit["coverage"], "process_open_syscalls");
            assert_eq!(audit["bypass_reads_checked"], true);
            assert_eq!(
                audit["outside_asset_server"],
                json!(["assets/direct.bin"]),
                "{report}"
            );
        }
        assert_eq!(report["access_parity"]["ok"], true, "{report}");
        // The package loses the file: the syscall trace alone must fail the missing-file gate.
        fs::remove_file(pkg.join("assets/direct.bin")).expect("drop packaged file");
        let report = execute(&args_for(&root.join("captures-missing"))).expect("second capture");
        assert_eq!(report["ok"], false, "{report}");
        assert_eq!(
            report["access_parity"]["missing"],
            json!(["assets/direct.bin"]),
            "{report}"
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn failed_plan_wait_stops_child_without_claiming_a_capture() {
        let root = regia_test_utils::unique_temp_dir("parity-capture-failed");
        let plan: Value = VIEWS
            .into_iter()
            .map(|v| {
                (
                    v.to_owned(),
                    json!([{"method":"play.wait_until","params":{"fixture_satisfied":false}}]),
                )
            })
            .collect();
        let out = root.join("failed");
        assert!(
            capture(
                &fixture_command(),
                &root,
                &out,
                &plan,
                false,
                Duration::from_secs(900),
                (2, 2)
            )
            .is_err()
        );
        assert!(!out.join("camera-1.png").exists());
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn child_that_exits_before_readiness_names_its_side_log_and_last_error_line() {
        let root = regia_test_utils::unique_temp_dir("parity-capture-early-exit");
        let plan: Value = VIEWS.into_iter().map(|v| (v.to_owned(), json!([]))).collect();
        let out = root.join("package");
        let error = capture(
            &fixture_command_with("REGIA_PARITY_MOCK_EXIT_EARLY=1"),
            &root,
            &out,
            &plan,
            false,
            Duration::from_secs(900),
            (2, 2),
        )
        .expect_err("a child that exits before readiness fails the capture");
        let message = format!("{error:#}");
        assert!(
            message.starts_with("parity_run_failed: child exited before agent readiness"),
            "{message}"
        );
        assert!(message.contains("package log "), "{message}");
        assert!(message.contains("stderr.log"), "{message}");
        assert!(
            message.contains(
                "last stderr line: fixture: error[scene_file_missing]: scene/gone.ron does not exist"
            ),
            "{message}"
        );
        assert!(!out.join("camera-1.png").exists());
        fs::remove_dir_all(root).expect("cleanup");
    }
}
