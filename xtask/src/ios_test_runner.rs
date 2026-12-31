// SPDX-License-Identifier: MPL-2.0
//! Simulator libtest sweep with machine-readable evidence and isolated retries (ADR-10921).
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The core CPU packages in spec 140 § 9 rung 2. No GPU-dependent test is silently filtered.
pub const PACKAGES: [&str; 17] = [
    "regia_core",
    "regia_ecs",
    "regia_app",
    "regia_asset",
    "regia_scene",
    "regia_physics",
    "regia_net",
    "regia_input",
    "regia_platform",
    "regia_audio",
    "regia_agent",
    "regia_agent_content",
    "regia_agent_core",
    "regia_agent_play",
    "regia_agent_render",
    "regia_agent_sim",
    "regia_agent_world",
];

/// Options shared by the Simulator sweep entry point.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Select the Simulator transport (the only transport provided here).
    #[arg(long)]
    pub sim: bool,
    /// Explicit booted Simulator UDID; never selects or modifies a real device.
    #[arg(long)]
    pub udid: String,
    /// Package subset; default is the full core CPU list.
    #[arg(long = "package", value_delimiter = ',')]
    pub packages: Vec<String>,
    /// Destination for build messages, per-binary logs, retries and summary.json.
    #[arg(long, default_value = "target/ios-test-runner")]
    pub out: PathBuf,
    /// Seconds per test binary (timed-out binaries are rerun test by test).
    #[arg(long, default_value_t = 1500, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: u64,
}

/// Process outcome; a timeout is always a failure, regardless of printed summaries.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    /// Successful process exit before the deadline.
    pub success: bool,
    /// Deadline reached; the process group was killed and reaped.
    pub timed_out: bool,
}

/// Run a command with bounded time and merged stdout/stderr in a file, without shell interpolation.
pub fn execute(command: &mut Command, log: &Path, seconds: u64) -> Result<Outcome> {
    let file = File::create(log).with_context(|| format!("create {}", log.display()))?;
    command
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().with_context(|| format!("spawn {command:?}"))?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Outcome {
                success: status.success(),
                timed_out: false,
            });
        }
        if start.elapsed() >= Duration::from_secs(seconds) {
            #[cfg(unix)]
            {
                // simctl and any children must not outlive a timed-out sweep.
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .status();
            }
            let _ = child.kill();
            child.wait()?;
            return Ok(Outcome {
                success: false,
                timed_out: true,
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Atomically publish JSON so consumers never see a partially written summary.
pub fn write_json(path: &Path, value: &Value) -> Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = path.with_extension(format!("json.{}.{serial}.tmp", std::process::id()));
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(temporary, path)?;
    Ok(())
}

/// Transport seam for app-hosted device runners as well as simctl.
pub trait Host {
    /// Stable device identifier recorded beside every result.
    fn id(&self) -> &str;
    /// Execute one test binary; preserve its working directory for fixture-based tests.
    fn run(
        &self,
        executable: &Path,
        cwd: &Path,
        args: &[String],
        log: &Path,
        seconds: u64,
    ) -> Result<Outcome>;
}

/// Require an explicit UUID, excluding simctl aliases such as `booted` and `all`.
pub fn validate_udid(udid: &str) -> Result<()> {
    let groups: Vec<_> = udid.split('-').collect();
    if groups.len() != 5
        || !groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        bail!("ios_simulator_invalid: supply the UUID of one booted Simulator");
    }
    Ok(())
}

/// Test processes spawned in one explicitly selected booted Simulator.
pub struct Simulator {
    /// Simulator UDID, never a real-device identifier.
    pub udid: String,
}
impl Host for Simulator {
    fn id(&self) -> &str {
        &self.udid
    }
    fn run(
        &self,
        executable: &Path,
        cwd: &Path,
        args: &[String],
        log: &Path,
        seconds: u64,
    ) -> Result<Outcome> {
        let outcome = execute(
            Command::new("xcrun")
                .current_dir(cwd)
                .env("SIMCTL_CHILD_CARGO_MANIFEST_DIR", cwd)
                .env("SIMCTL_CHILD_RUST_BACKTRACE", "1")
                .args(["simctl", "spawn", &self.udid])
                .arg(executable)
                .args(args),
            log,
            seconds,
        )?;
        if outcome.timed_out {
            stop_simulator_tests(executable, log)?;
        }
        Ok(outcome)
    }
}

// Simulator launchd owns the spawned test in a separate process group from simctl.
// Killing simctl alone therefore cannot guarantee that the actual test has stopped.
fn simulator_processes(snapshot: &str, executable: &Path) -> Vec<(u32, u32)> {
    snapshot
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (group, command) = rest.trim_start().split_once(char::is_whitespace)?;
            if command.trim() != executable.to_string_lossy() {
                return None;
            }
            Some((pid.parse().ok()?, group.parse().ok()?))
        })
        .collect()
}

fn stop_simulator_tests(executable: &Path, log: &Path) -> Result<()> {
    let snapshot = Command::new("/bin/ps")
        .args(["-axo", "pid=,pgid=,comm="])
        .output()?;
    if !snapshot.status.success() {
        bail!("ios_test_cleanup_failed: cannot inspect the timed-out test process");
    }
    let processes = simulator_processes(&String::from_utf8_lossy(&snapshot.stdout), executable);
    let mut stopped = Vec::new();
    for (pid, group) in processes {
        // Match only this change's exact executable path, never a name or other Simulator process.
        // Its own process group also covers any subprocesses it launched.
        let target = if pid == group {
            format!("-{pid}")
        } else {
            pid.to_string()
        };
        let status = Command::new("/bin/kill")
            .args(["-KILL", "--", &target])
            .status()?;
        stopped.push(json!({"pid":pid,"group":group,"signal_sent":status.success()}));
    }
    write_json(
        &log.with_extension("timeout-cleanup.json"),
        &json!({"executable":executable,"processes":stopped}),
    )?;
    if stopped.iter().any(|process| process["signal_sent"] != true) {
        bail!("ios_test_cleanup_failed: cannot stop the timed-out test; see timeout-cleanup.json");
    }
    Ok(())
}

/// Counts parsed from libtest's final summary, including ignored tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    /// Passing tests.
    pub passed: u64,
    /// Failing tests.
    pub failed: u64,
    /// Explicitly ignored tests, retained rather than counted as passes.
    pub ignored: u64,
}
/// Parse a complete libtest summary; missing or malformed summaries are errors, never zero passes.
pub fn parse_summary(log: &str) -> Option<Counts> {
    let line = log.lines().rev().find(|line| line.starts_with("test result: "))?;
    let mut counts = [None; 3];
    for field in line.split(';') {
        for (i, label) in ["passed", "failed", "ignored"].into_iter().enumerate() {
            let words: Vec<_> = field.split_whitespace().collect();
            if let Some(position) = words.iter().position(|word| *word == label) {
                counts[i] = words.get(position.checked_sub(1)?)?.parse().ok();
            }
        }
    }
    Some(Counts {
        passed: counts[0]?,
        failed: counts[1]?,
        ignored: counts[2]?,
    })
}

/// A Cargo test executable and the fixture root it was compiled from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Binary {
    /// Cargo target name.
    pub name: String,
    /// Executable selected from compiler-artifact messages, never a directory glob.
    pub executable: PathBuf,
    /// Crate directory used as the working directory.
    pub cwd: PathBuf,
}
/// Read test executables from Cargo's JSON stream and deduplicate repeated artifact messages.
pub fn artifacts(messages: &str) -> Result<Vec<Binary>> {
    let mut binaries = Vec::new();
    for line in messages.lines().filter(|line| line.starts_with('{')) {
        let message: Value = serde_json::from_str(line)?;
        if message["reason"] != "compiler-artifact" || message["profile"]["test"] != true {
            continue;
        }
        let Some(executable) = message["executable"].as_str() else {
            continue;
        };
        let manifest = message["manifest_path"]
            .as_str()
            .context("artifact missing manifest_path")?;
        let binary = Binary {
            name: message["target"]["name"]
                .as_str()
                .context("artifact missing target name")?
                .to_owned(),
            executable: executable.into(),
            cwd: Path::new(manifest)
                .parent()
                .context("manifest has no parent")?
                .into(),
        };
        if !binaries.contains(&binary) {
            binaries.push(binary);
        }
    }
    binaries.sort_by(|a, b| a.executable.cmp(&b.executable));
    Ok(binaries)
}

fn failed_names(log: &str) -> Vec<String> {
    let mut names: Vec<String> = log
        .lines()
        .filter_map(|line| {
            line.strip_prefix("test ")?
                .strip_suffix(" ... FAILED")
                .map(str::to_owned)
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Run one binary, retry individual failures once, and isolate every test following a timeout.
pub fn sweep_binary(
    host: &impl Host,
    binary: &Binary,
    out: &Path,
    index: usize,
    seconds: u64,
) -> Result<Value> {
    let log_path = out.join(format!("{index}-run.log"));
    let outcome = host.run(
        &binary.executable,
        &binary.cwd,
        &["--test-threads".into(), "4".into()],
        &log_path,
        seconds,
    )?;
    let log = fs::read_to_string(&log_path)?;
    let counts = parse_summary(&log);
    let mut names = failed_names(&log);
    let mut isolation_failed = false;
    if outcome.timed_out || (!outcome.success && counts.is_none()) {
        let list_path = out.join(format!("{index}-list.log"));
        let listed = host.run(
            &binary.executable,
            &binary.cwd,
            &["--list".into()],
            &list_path,
            120,
        )?;
        isolation_failed = !listed.success;
        names = fs::read_to_string(list_path)?
            .lines()
            .filter_map(|line| line.strip_suffix(": test").map(str::to_owned))
            .collect();
        if names.is_empty() {
            isolation_failed = true;
        }
    }
    let mut retries = Vec::new();
    for (retry_index, name) in names.iter().enumerate() {
        let retry_path = out.join(format!("{index}-retry-{retry_index}.log"));
        let retry = host.run(
            &binary.executable,
            &binary.cwd,
            &[
                name.clone(),
                "--exact".into(),
                "--test-threads".into(),
                "1".into(),
            ],
            &retry_path,
            120,
        )?;
        let summary = parse_summary(&fs::read_to_string(&retry_path)?);
        let passed = retry.success && summary.is_some_and(|c| c.passed + c.ignored == 1 && c.failed == 0);
        retries.push(json!({"name":name,"passed":passed,"outcome":retry,"counts":summary,"log":retry_path}));
    }
    let recovered = !retries.is_empty() && retries.iter().all(|r| r["passed"] == true);
    // A nonzero exit after successful assertions, a missing summary or an unexplained failure stays red.
    let passed = if outcome.timed_out {
        recovered && !isolation_failed
    } else {
        counts.is_some_and(|c| {
            (outcome.success && c.failed == 0)
                || (c.failed > 0 && c.failed == names.len() as u64 && recovered)
        })
    };
    Ok(
        json!({"binary":binary,"device":host.id(),"passed":passed,"outcome":outcome,"counts":counts,"retries":retries,"isolation_failed":isolation_failed,"exit_only_failure":!outcome.success && !outcome.timed_out && counts.is_some_and(|c|c.failed==0),"log":log_path}),
    )
}

/// Probe Metal device creation in a spawned process without UIApplication (spec 140 question 2).
/// This tests the native device factory; GPU unit-test correctness still belongs to each test.
pub fn metal_probe(host: &impl Host, out: &Path) -> Result<Value> {
    let source = out.join("metal-probe.rs");
    let executable = out.join("metal-probe");
    fs::write(
        &source,
        r#"
#[link(name = "Metal", kind = "framework")]
unsafe extern "C" { fn MTLCreateSystemDefaultDevice() -> *mut std::ffi::c_void; }
fn main() -> std::process::ExitCode {
    // The returned pointer is only checked, never dereferenced; the process owns no long-lived work.
    let present = !unsafe { MTLCreateSystemDefaultDevice() }.is_null();
    println!("metal_device_created={present}");
    if present { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE }
}
"#,
    )?;
    let built = execute(
        Command::new("rustc")
            .env("IPHONEOS_DEPLOYMENT_TARGET", "16.0")
            .args([
                "--edition",
                "2024",
                "--target",
                "aarch64-apple-ios-sim",
                "--crate-name",
                "regia_metal_probe",
            ])
            .arg(&source)
            .arg("-o")
            .arg(&executable),
        &out.join("metal-probe-build.log"),
        120,
    )?;
    if !built.success {
        return Ok(json!({"passed":false,"build":built}));
    }
    let log = out.join("metal-probe-run.log");
    let outcome = host.run(&executable, out, &[], &log, 120)?;
    let evidence = fs::read_to_string(&log)?;
    Ok(
        json!({"passed":outcome.success && evidence.contains("metal_device_created=true"),"outcome":outcome,"evidence":evidence}),
    )
}

/// Compile the selected CPU tests and run their emitted executables serially in the Simulator.
pub fn run(args: &Args, root: &Path) -> Result<()> {
    if !args.sim {
        bail!("ios_test_transport_required: select --sim");
    }
    super::ios_check::require_macos()?;
    validate_udid(&args.udid)?;
    let out = root.join(&args.out);
    fs::create_dir_all(&out)?;
    let packages: Vec<&str> = if args.packages.is_empty() {
        PACKAGES.to_vec()
    } else {
        args.packages.iter().map(String::as_str).collect()
    };
    for package in &packages {
        if !PACKAGES.contains(package) {
            bail!("ios_test_package_unknown: {package}");
        }
    }
    let host = Simulator {
        udid: args.udid.clone(),
    };
    let mut results = Vec::new();
    write_json(
        &out.join("summary.json"),
        &json!({"row":"IOS-10","device":host.id(),"metal_probe":null,"results":results,"complete":false}),
    )?;
    let metal =
        metal_probe(&host, &out).unwrap_or_else(|error| json!({"passed":false,"error":format!("{error:#}")}));
    write_json(
        &out.join("summary.json"),
        &json!({"row":"IOS-10","device":host.id(),"metal_probe":metal,"results":results,"complete":false}),
    )?;
    for package in packages {
        let build_log = out.join(format!("{package}-build.jsonl"));
        let built = execute(
            Command::new("cargo")
                .current_dir(root)
                .env("IPHONEOS_DEPLOYMENT_TARGET", "16.0")
                .args([
                    "test",
                    "--no-run",
                    "--target",
                    "aarch64-apple-ios-sim",
                    "-p",
                    package,
                    "--message-format=json",
                ]),
            &build_log,
            7200,
        )?;
        let binaries = if built.success {
            artifacts(&fs::read_to_string(&build_log)?)?
        } else {
            Vec::new()
        };
        let mut runs = Vec::new();
        for binary in &binaries {
            let run = sweep_binary(
                &host,
                binary,
                &out,
                results.len() * 1000 + runs.len(),
                args.timeout,
            )
            .unwrap_or_else(|error| json!({"binary":binary,"passed":false,"error":format!("{error:#}")}));
            runs.push(run);
        }
        let passed = built.success && !binaries.is_empty() && runs.iter().all(|r| r["passed"] == true);
        results
            .push(json!({"package":package,"build":built,"passed":passed,"runs":runs,"build_log":build_log}));
        write_json(
            &out.join("summary.json"),
            &json!({"row":"IOS-10","device":host.id(),"metal_probe":metal,"results":results,"complete":false}),
        )?;
    }
    write_json(
        &out.join("summary.json"),
        &json!({"row":"IOS-10","device":host.id(),"metal_probe":metal,"results":results,"complete":true}),
    )?;
    if !sweep_passed(&metal, &results) {
        bail!("ios_tests_failed: see summary.json");
    }
    Ok(())
}

fn sweep_passed(metal: &Value, results: &[Value]) -> bool {
    metal["passed"] == true && !results.is_empty() && results.iter().all(|r| r["passed"] == true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simulator_timeout_cleanup_matches_only_the_exact_lane_executable() {
        let snapshot = "  10 10 /lane/test\n11 10 /lane/test-helper\n12 12 /other/test\n 13  13 /lane/test\n14 14 /lane/test arg\ninvalid\n";
        assert_eq!(
            simulator_processes(snapshot, Path::new("/lane/test")),
            [(10, 10), (13, 13)]
        );
        assert!(simulator_processes(snapshot, Path::new("/absent")).is_empty());
    }
    #[test]
    fn a_successful_cpu_sweep_cannot_hide_a_failed_or_missing_metal_probe() {
        let packages = [json!({"passed":true})];
        assert!(sweep_passed(&json!({"passed":true}), &packages));
        assert!(!sweep_passed(&json!({"passed":false}), &packages));
        assert!(!sweep_passed(&json!({}), &packages));
        assert!(!sweep_passed(&json!({"passed":true}), &[]));
        assert!(!sweep_passed(&json!({"passed":true}), &[json!({"passed":false})]));
    }
    #[test]
    fn simulator_selection_never_accepts_an_implicit_device_alias() {
        assert!(validate_udid("75AB7516-1234-abcd-ABCD-0123456789AB").is_ok());
        for invalid in [
            "booted",
            "all",
            "",
            "--help",
            "00008150-000000000000A001",
            "75AB7516-1234-abcd-ABCD-0123456789AZ",
        ] {
            assert!(validate_udid(invalid).is_err());
        }
    }
    #[test]
    fn libtest_summary_never_invents_a_pass() {
        assert_eq!(
            parse_summary(
                "test result: ok. 12 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 1s"
            ),
            Some(Counts {
                passed: 12,
                failed: 0,
                ignored: 3
            })
        );
        assert_eq!(
            parse_summary("test result: FAILED. 1 passed; 2 failed; 0 ignored;"),
            Some(Counts {
                passed: 1,
                failed: 2,
                ignored: 0
            })
        );
        assert_eq!(parse_summary("killed\n"), None);
        assert_eq!(
            parse_summary("test result: ok. many passed; 0 failed; 0 ignored;"),
            None
        );
    }
    #[test]
    fn cargo_artifacts_ignore_non_tests_and_deduplicate() {
        let row = json!({"reason":"compiler-artifact","profile":{"test":true},"executable":"/build/test","manifest_path":"/src/crates/core/Cargo.toml","target":{"name":"core"}}).to_string();
        let binaries = artifacts(&format!(
            "{row}\n{row}\n{{\"reason\":\"build-finished\",\"success\":true}}\n"
        ))
        .expect("valid Cargo JSON fixture");
        assert_eq!(binaries.len(), 1);
        assert_eq!(binaries[0].cwd, Path::new("/src/crates/core"));
    }
    #[test]
    fn execute_child_fixture() {
        if std::env::var_os("REGIA_IOS_RUNNER_BLOCK_ON_STDIN").is_some() {
            use std::io::Read;
            let mut byte = [0];
            std::io::stdin()
                .read_exact(&mut byte)
                .expect("parent keeps stdin open until termination");
        }
    }
    #[test]
    fn deadline_kills_and_reaps_a_blocked_child_without_a_sleep() {
        let out = regia_test_utils::unique_temp_dir("ios-process-timeout");
        fs::create_dir_all(&out).expect("create unique test directory");
        let result = execute(
            Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", "ios_test_runner::tests::execute_child_fixture"])
                .env("REGIA_IOS_RUNNER_BLOCK_ON_STDIN", "1")
                .stdin(Stdio::piped()),
            &out.join("child.log"),
            0,
        )
        .expect("execute blocked test child");
        assert!(!result.success);
        assert!(result.timed_out);
        fs::remove_dir_all(out).expect("remove unique test directory");
    }
    struct ScriptHost {
        replies: std::cell::RefCell<std::collections::VecDeque<(Outcome, &'static str)>>,
        args: std::cell::RefCell<Vec<Vec<String>>>,
    }
    impl Host for ScriptHost {
        fn id(&self) -> &str {
            "script"
        }
        fn run(&self, _: &Path, _: &Path, args: &[String], log: &Path, _: u64) -> Result<Outcome> {
            self.args.borrow_mut().push(args.to_vec());
            let (outcome, text) = self.replies.borrow_mut().pop_front().expect("script exhausted");
            fs::write(log, text)?;
            Ok(outcome)
        }
    }
    #[test]
    fn timed_out_binary_is_isolated_and_ignored_tests_stay_ignored() {
        let out = regia_test_utils::unique_temp_dir("ios-timeout");
        fs::create_dir_all(&out).expect("create unique test directory");
        let binary = Binary {
            name: "fake".into(),
            executable: "/fake".into(),
            cwd: out.clone(),
        };
        let host = ScriptHost {
            replies: std::cell::RefCell::new(std::collections::VecDeque::from([
                (
                    Outcome {
                        success: false,
                        timed_out: true,
                    },
                    "test hang ...",
                ),
                (
                    Outcome {
                        success: true,
                        timed_out: false,
                    },
                    "hang: test\nignored: test\n",
                ),
                (
                    Outcome {
                        success: false,
                        timed_out: true,
                    },
                    "still hung",
                ),
                (
                    Outcome {
                        success: true,
                        timed_out: false,
                    },
                    "test result: ok. 0 passed; 0 failed; 1 ignored;",
                ),
            ])),
            args: std::cell::RefCell::new(Vec::new()),
        };
        let row = sweep_binary(&host, &binary, &out, 0, 1500).expect("fixture binary sweep");
        assert_eq!(row["passed"], false);
        assert_eq!(row["outcome"]["timed_out"], true);
        assert_eq!(row["retries"][0]["name"], "hang");
        assert_eq!(row["retries"][0]["passed"], false);
        assert_eq!(row["retries"][1]["counts"]["ignored"], 1);
        assert_eq!(row["retries"][1]["passed"], true);
        assert_eq!(host.args.borrow()[2], ["hang", "--exact", "--test-threads", "1"]);
        assert!(host.replies.borrow().is_empty());
        fs::remove_dir_all(out).expect("remove unique test directory");
    }
    #[test]
    fn crash_without_summary_is_isolated_for_triage_but_stays_red() {
        let out = regia_test_utils::unique_temp_dir("ios-crash");
        fs::create_dir_all(&out).expect("create unique test directory");
        let binary = Binary {
            name: "fake".into(),
            executable: "/fake".into(),
            cwd: out.clone(),
        };
        let host = ScriptHost {
            replies: std::cell::RefCell::new(std::collections::VecDeque::from([
                (
                    Outcome {
                        success: false,
                        timed_out: false,
                    },
                    "fatal runtime error",
                ),
                (
                    Outcome {
                        success: true,
                        timed_out: false,
                    },
                    "reproducing: test\n",
                ),
                (
                    Outcome {
                        success: true,
                        timed_out: false,
                    },
                    "test result: ok. 1 passed; 0 failed; 0 ignored;",
                ),
            ])),
            args: std::cell::RefCell::new(Vec::new()),
        };
        let row = sweep_binary(&host, &binary, &out, 0, 1500).expect("fixture binary sweep");
        assert_eq!(
            row["passed"], false,
            "a missing original summary must never become a pass"
        );
        assert_eq!(row["retries"][0]["name"], "reproducing");
        assert_eq!(row["retries"][0]["passed"], true);
        assert!(host.replies.borrow().is_empty());
        fs::remove_dir_all(out).expect("remove unique test directory");
    }
    #[test]
    fn successful_exit_without_a_libtest_summary_is_red() {
        let out = regia_test_utils::unique_temp_dir("ios-no-summary");
        fs::create_dir_all(&out).expect("create unique test directory");
        let binary = Binary {
            name: "fake".into(),
            executable: "/fake".into(),
            cwd: out.clone(),
        };
        let host = ScriptHost {
            replies: std::cell::RefCell::new(std::collections::VecDeque::from([(
                Outcome {
                    success: true,
                    timed_out: false,
                },
                "custom harness with no counts",
            )])),
            args: std::cell::RefCell::new(Vec::new()),
        };
        assert_eq!(
            sweep_binary(&host, &binary, &out, 0, 1500).expect("fixture binary sweep")["passed"],
            false
        );
        fs::remove_dir_all(out).expect("remove unique test directory");
    }
    struct FakeHost {
        calls: std::cell::Cell<usize>,
        retry_passes: bool,
        exit_only: bool,
    }
    impl Host for FakeHost {
        fn id(&self) -> &str {
            "fake"
        }
        fn run(&self, _: &Path, _: &Path, _: &[String], log: &Path, _: u64) -> Result<Outcome> {
            let first = self.calls.replace(self.calls.get() + 1) == 0;
            let pass = (!first && self.retry_passes) || self.exit_only;
            fs::write(
                log,
                if pass {
                    "test result: ok. 1 passed; 0 failed; 0 ignored;"
                } else {
                    "test broken ... FAILED\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;"
                },
            )?;
            Ok(Outcome {
                success: pass && !self.exit_only,
                timed_out: false,
            })
        }
    }
    #[test]
    fn sweep_keeps_failures_retries_and_exit_only_errors_distinct() {
        let out = regia_test_utils::unique_temp_dir("ios-sweep");
        fs::create_dir_all(&out).expect("create unique test directory");
        let binary = Binary {
            name: "fake".into(),
            executable: "/fake".into(),
            cwd: out.clone(),
        };
        for (retry_passes, exit_only, expected) in
            [(true, false, true), (false, false, false), (true, true, false)]
        {
            let host = FakeHost {
                calls: std::cell::Cell::new(0),
                retry_passes,
                exit_only,
            };
            let row = sweep_binary(&host, &binary, &out, 0, 1500).expect("fixture binary sweep");
            assert_eq!(row["passed"], expected);
            assert_eq!(host.calls.get(), if exit_only { 1 } else { 2 });
        }
        fs::remove_dir_all(out).expect("remove unique test directory");
    }
}
