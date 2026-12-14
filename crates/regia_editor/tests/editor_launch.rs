// SPDX-License-Identifier: MPL-2.0
//! Launch standalone and Launch on Android device (`docs/specs/19-editor.md` § 4, ADR-8980), end to
//! end through the installed agent method table (the one the dispatcher serves).
//!
//! No real device and no real build: a fake `adb`, a fake `regia` CLI, a fake `cargo` and a fake
//! game are shell scripts written into a unique temp dir, and that dir is prepended to the PATH the
//! launcher searches and hands its children (`LaunchTools::path_env`; the process environment is
//! never changed). The Android SDK lookup is switched off (`SdkSource::None`), so an SDK on the
//! build host can never put a real `adb` first. Each fake records its argv, one line per call.
//! Waits block on the launcher's condition variable (woken by every line and state change), bounded
//! only so a broken build cannot hang the run; no assert reads the wall clock.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regia_ecs::prelude::*;
use regia_editor::launch::{LaunchTools, Launcher, SdkSource};
use serde_json::{Value, json};

/// The hang guard of every wait (never an assertion).
const HANG_GUARD: Duration = Duration::from_secs(120);

/// The log ring only fills under the `RingLayer` subscriber: install it once for this binary.
fn logging() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| regia_core::log::init(regia_core::log::LogConfig::default()).is_ok())
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is installed"));
    handler(world, &params)
}

fn code(err: &regia_agent::protocol::RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Writes an executable shell script.
fn script(path: &Path, body: &str) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("#!/bin/sh\n{body}")).expect("write script");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::rename(&tmp, path).expect("publish script");
}

/// A project with a launcher crate and an Android app id.
fn project(root: &Path) -> PathBuf {
    let project = root.join("project");
    std::fs::create_dir_all(project.join("assets")).expect("assets");
    std::fs::create_dir_all(project.join("launcher")).expect("launcher");
    std::fs::write(
        project.join("Regia.toml"),
        "[project]\nname = \"Launch\"\nid = \"dev.regia.launchtest\"\nversion = \"0.1.0\"\n\n\
         [platforms.android]\nabis = [\"arm64-v8a\", \"x86_64\"]\n",
    )
    .expect("Regia.toml");
    std::fs::write(
        project.join("launcher/Cargo.toml"),
        "[package]\nname = \"launch-launcher\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("launcher manifest");
    project
}

/// A project whose `[project] id` is `id` (written as a TOML string, so any text fits).
fn project_with_id(root: &Path, id: &str) -> PathBuf {
    let project = project(root);
    std::fs::write(
        project.join("Regia.toml"),
        format!(
            "[project]\nname = \"Launch\"\nid = {}\nversion = \"0.1.0\"\n",
            toml::Value::String(id.to_owned())
        ),
    )
    .expect("Regia.toml");
    project
}

/// The shell function every fake step uses to hold while `<root>/hold-<name>` exists: it records
/// its pid in `<name>.pid`, starts a grandchild (`<name>-grandchild.pid`, as cargo starts rustc),
/// then says `<name> holding` on stderr (always logged) and waits for the file to go.
fn hold_fn(root: &Path) -> String {
    let root = root.display();
    format!(
        r#"hold() {{
  if [ -e "{root}/hold-$1" ]; then
    echo $$ > "{root}/$1.pid"
    sleep 100000 &
    echo $! > "{root}/$1-grandchild.pid"
    echo "$1 holding" >&2
    while [ -e "{root}/hold-$1" ]; do sleep 0.05; done
    kill $! 2>/dev/null
  fi
}}
"#
    )
}

/// Makes the fake step `name` (`cargo`, `package`, `install`) hold until [`release`].
fn hold(root: &Path, name: &str) {
    std::fs::write(root.join(format!("hold-{name}")), b"").expect("hold file");
}

/// Lets a held fake step go on.
fn release(root: &Path, name: &str) {
    let _ = std::fs::remove_file(root.join(format!("hold-{name}")));
}

/// The fakes' directory, holding the `adb`, `regia`, `cargo` and game scripts. `devices` is the
/// body `adb devices -l` prints after its header.
fn fakes(root: &Path, devices: &str, cargo_fails: bool) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let log = root.join("argv.log");
    let log = log.display();
    let root_s = root.display();
    let hold_sh = hold_fn(root);
    script(
        &bin.join("adb"),
        &format!(
            r#"{hold_sh}echo "adb $*" >> "{log}"
if [ "$1" = "-s" ]; then shift; shift; fi
case "$1" in
  devices) printf 'List of devices attached\n{devices}\n' ;;
  install)
    hold install
    if [ -e "{root_s}/install-fail" ]; then echo "Failure [INSTALL_FAILED_TEST]"; exit 1; fi
    echo "Performing Streamed Install"; echo "Success" ;;
  reverse) if [ "$2" != "--remove" ]; then echo "41998"; fi ;;
  forward)
    if [ "$2" != "--remove" ]; then
      hold forward
      if [ -e "{root_s}/device-agent/forward-port" ]; then cat "{root_s}/device-agent/forward-port"; else echo "41999"; fi
    fi ;;
  logcat)
    echo $$ > "{root_s}/logcat.pid"
    echo "I regia: fake logcat line one"
    echo "I regia: fake logcat line two"
    exec sleep 100000 ;;
  shell)
    case "$2 $3" in
      "getprop ro.product.cpu.abi") echo "arm64-v8a" ;;
      "cat /proc/net/tcp") if [ -e "{root_s}/device-net" ]; then cat "{root_s}/device-net"; fi ;;
      "am start") echo "Starting: Intent {{ cmp=$5 }}" ;;
      "am force-stop") : ;;
      "pidof "*) echo "4242" ;;
    esac ;;
esac
"#
        ),
    );
    script(
        &bin.join("regia"),
        &format!(
            r#"{hold_sh}echo "regia $*" >> "{log}"
hold package
echo "packaging the fake apk" >&2
: > "{root_s}/app-debug.apk"
echo '{{"ok":true,"artifact":"{root_s}/app-debug.apk","platform":"android","profile":"dev"}}'
"#
        ),
    );
    let game = bin.join("fake-game");
    script(
        &game,
        &format!(
            r#"echo $$ > "{root_s}/game.pid"
echo "start $$" >> "{root_s}/order.log"
sleep 100000 &
echo $! > "{root_s}/grandchild.pid"
echo "fake game: hello"
echo "fake game: start level=$REGIA_START_LEVEL" >&2
echo "fake game: agent dir=$REGIA_AGENT_DIR" >&2
wait
"#
        ),
    );
    let cargo_body = if cargo_fails {
        format!(
            r#"echo "cargo $*" >> "{log}"
echo "   Compiling launch-launcher v0.1.0" >&2
echo "error[E0425]: cannot find value \`speed\` in this scope" >&2
echo " --> launcher/src/main.rs:3:5" >&2
echo "error: could not compile \`launch-launcher\` (bin \"launch-launcher\") due to 1 previous error" >&2
exit 101
"#
        )
    } else {
        format!(
            r#"{hold_sh}echo "cargo $*" >> "{log}"
if [ -e "{root_s}/game.pid" ] && kill -0 "$(cat "{root_s}/game.pid")" 2>/dev/null; then
  echo "cargo game-running" >> "{root_s}/order.log"
else
  echo "cargo game-gone" >> "{root_s}/order.log"
fi
hold cargo
echo "   Compiling launch-launcher v0.1.0" >&2
if [ -e "{root_s}/cargo-fail" ]; then
  echo "error: could not compile \`launch-launcher\` (bin \"launch-launcher\") due to 1 previous error" >&2
  exit 101
fi
echo '{{"reason":"compiler-artifact","package_id":"path+file:///p/launcher#launch-launcher@0.1.0","target":{{"kind":["bin"],"name":"launch-launcher"}},"executable":"{game}"}}'
echo '{{"reason":"build-finished","success":true}}'
"#,
            game = game.display()
        )
    };
    script(&bin.join("cargo"), &cargo_body);
    bin
}

/// An editor world over `project` whose launcher finds only the fakes.
fn editor_world(project: &Path, bin: &Path) -> World {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut world = std::mem::take(app.world_mut());
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.to_path_buf()),
    });
    let mut path = std::ffi::OsString::from(bin);
    if let Some(rest) = std::env::var_os("PATH") {
        path.push(":");
        path.push(rest);
    }
    let mut launcher = Launcher::default();
    launcher.tools = LaunchTools {
        cli: Some(bin.join("regia")),
        path_env: Some(path),
        sdk: SdkSource::None,
        ..LaunchTools::default()
    };
    world.insert_resource(launcher);
    world
}

fn argv(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("argv.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .trim()
        .parse()
        .expect("a pid")
}

/// Whether `pid` is a live process (`kill -0`; a zombie still answers, so the launcher must have
/// reaped its own child for this to be false).
fn alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether `pid` is gone or a zombie (an orphan the launcher does not own is reaped by init on its
/// own time; it must not still be *running*).
#[cfg(target_os = "linux")]
fn not_running(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X')),
    }
}

fn status(world: &mut World) -> Value {
    call(world, "editor.launch_status", json!({ "tail": 400 })).expect("launch_status")
}

fn tail_has(state: &Value, needle: &str) -> bool {
    state["log_tail"].as_array().is_some_and(|lines| {
        lines
            .iter()
            .any(|l| l.as_str().is_some_and(|l| l.contains(needle)))
    })
}

/// Blocks until the launch's log tail holds `needle` or it ended.
fn wait_line(world: &World, needle: &str) -> bool {
    world
        .resource::<Launcher>()
        .wait_for(|s| s.tail_contains(needle) || !s.state.is_active(), HANG_GUARD)
}

fn ring_has(needle: &str) -> bool {
    let (records, _) = regia_core::log::ring::recent(&regia_core::log::ring::LogQuery {
        target: Some(regia_editor::launch::LOG_TARGET.to_owned()),
        contains: Some(needle.to_owned()),
        ..Default::default()
    });
    !records.is_empty()
}

#[test]
fn android_launch_runs_devices_install_start_in_order_streams_logcat_and_stop_ends_both() {
    let logs = logging();
    let root = regia_test_utils::unique_temp_dir("launch-android");
    let project = project(&root);
    let bin = fakes(
        &root,
        "FAKE123\tdevice product:fake model:Fake_Phone device:fake transport_id:1",
        false,
    );
    let mut world = editor_world(&project, &bin);

    let devices = call(&mut world, "editor.launch_devices", json!({})).expect("launch_devices");
    assert_eq!(devices["devices"][0]["serial"], "FAKE123", "{devices:#}");
    assert_eq!(devices["devices"][0]["model"], "Fake_Phone");

    let started = call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    assert_eq!(started["target"], "android");
    assert_eq!(started["device"], "FAKE123", "the only device is picked");
    let id = started["id"].as_u64().expect("a launch id");

    assert!(
        wait_line(&world, "fake logcat line two"),
        "the launch ended early"
    );
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert_eq!(state["pid"], 4242, "the app pid from pidof");
    assert!(tail_has(&state, "fake logcat line one"), "{state:#}");
    assert!(
        tail_has(&state, "packaging the fake apk"),
        "the build output is streamed too"
    );
    if logs {
        assert!(
            ring_has(&format!("[launch {id}] I regia: fake logcat line two")),
            "logcat lines reach the Output Log tagged by launch id"
        );
    }

    let calls = argv(&root);
    let position = |needle: &str| {
        calls
            .iter()
            .position(|c| c.contains(needle))
            .unwrap_or_else(|| panic!("{needle} in {calls:#?}"))
    };
    let devices_at = position("adb devices -l");
    let package_at = position("regia package --platform android");
    let install_at = position("adb -s FAKE123 install -r");
    let start_at = position("adb -s FAKE123 shell am start -n dev.regia.launchtest/.RegiaActivity");
    let pidof_at = position("adb -s FAKE123 shell pidof dev.regia.launchtest");
    let logcat_at = position("adb -s FAKE123 logcat --pid 4242");
    assert!(
        devices_at < package_at
            && package_at < install_at
            && install_at < start_at
            && start_at < pidof_at
            && pidof_at < logcat_at,
        "devices → build → install → start → logcat: {calls:#?}"
    );
    assert!(
        calls[package_at].contains("--abi arm64-v8a"),
        "the device ABI is built when the manifest lists it: {}",
        calls[package_at]
    );
    assert!(
        calls[install_at].contains("app-debug.apk"),
        "the packaged APK is installed"
    );

    let logcat_pid = read_pid(&root.join("logcat.pid"));
    assert!(alive(logcat_pid), "logcat runs until Stop");

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    assert!(!alive(logcat_pid), "Stop ended logcat and reaped it");
    let calls = argv(&root);
    let force_stop = calls
        .iter()
        .position(|c| c.contains("adb -s FAKE123 shell am force-stop dev.regia.launchtest"))
        .unwrap_or_else(|| panic!("force-stop in {calls:#?}"));
    assert!(force_stop > logcat_at, "the app is force-stopped at Stop");
    let state = status(&mut world);
    assert_eq!(state["state"], "stopped", "{state:#}");
    assert_eq!(state["running"], false);

    // A second Stop has nothing to stop.
    let again = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop again");
    assert_eq!(again["stopped"], false);
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn standalone_launch_cooks_builds_streams_the_game_and_stop_kills_its_tree() {
    let logs = logging();
    let root = regia_test_utils::unique_temp_dir("launch-standalone");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);

    let started = call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    assert_eq!(started["target"], "standalone");
    let id = started["id"].as_u64().expect("a launch id");
    assert!(wait_line(&world, "fake game: hello"), "the launch ended early");
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert_eq!(state["running"], true);
    let steps: Vec<&str> = state["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(steps, ["cook", "cargo build", "run"], "{state:#}");
    assert!(
        tail_has(&state, "Compiling launch-launcher"),
        "cargo's output is streamed"
    );
    if logs {
        assert!(ring_has(&format!("[launch {id}] fake game: hello")));
    }
    let calls = argv(&root);
    let build = calls
        .iter()
        .find(|c| c.starts_with("cargo build"))
        .unwrap_or_else(|| panic!("cargo build in {calls:#?}"));
    assert!(build.contains("-p launch-launcher"), "{build}");
    assert!(
        build.contains("--message-format=json-render-diagnostics"),
        "{build}"
    );

    let game = read_pid(&root.join("game.pid"));
    let grandchild = read_pid(&root.join("grandchild.pid"));
    assert_eq!(state["pid"], game, "the game's pid");
    assert!(alive(game) && alive(grandchild));

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true);
    assert!(!alive(game), "Stop killed and reaped the game");
    #[cfg(target_os = "linux")]
    assert!(not_running(grandchild), "Stop killed the game's process group");
    assert_eq!(status(&mut world)["state"], "stopped");
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_build_failure_answers_launch_build_failed_with_the_log_tail() {
    let root = regia_test_utils::unique_temp_dir("launch-build-failed");
    let project = project(&root);
    let bin = fakes(&root, "", true);
    let mut world = editor_world(&project, &bin);

    let answer = call(
        &mut world,
        "editor.launch",
        json!({ "target": "standalone", "wait": true }),
    );
    let tail = match answer {
        Err(err) => {
            assert_eq!(code(&err), "launch_build_failed", "{err:?}");
            err.data
                .as_ref()
                .and_then(|d| d.get("log_tail"))
                .and_then(Value::as_array)
                .cloned()
                .expect("log_tail in the error data")
        }
        // `wait` is bounded (ADR-7548): on a loaded host the fake build may still run when the
        // bound passes; the answer is then `pending` and the status carries the same error.
        Ok(pending) => {
            assert_eq!(pending["pending"], true, "{pending:#}");
            assert!(
                world
                    .resource::<Launcher>()
                    .wait_for(|s| !s.state.is_active(), HANG_GUARD),
                "the launch never ended"
            );
            let state = status(&mut world);
            assert_eq!(state["error"]["code"], "launch_build_failed", "{state:#}");
            state["error"]["log_tail"]
                .as_array()
                .cloned()
                .expect("log_tail in the status error")
        }
    };
    assert!(
        tail.iter()
            .any(|l| l.as_str().is_some_and(|l| l.contains("error[E0425]"))),
        "{tail:?}"
    );
    let state = status(&mut world);
    assert_eq!(state["state"], "failed");
    assert_eq!(state["error"]["code"], "launch_build_failed");
    assert!(!root.join("game.pid").exists(), "no game ran");
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn android_device_choice_is_refused_with_none_several_or_an_unknown_serial() {
    let root = regia_test_utils::unique_temp_dir("launch-devices");
    let project = project(&root);

    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);
    let err = call(&mut world, "editor.launch", json!({ "target": "android" })).expect_err("no device");
    assert_eq!(code(&err), "launch_no_device");
    drop(world);

    let several = root.join("several");
    let bin = fakes(
        &several,
        "AAA\tdevice model:One\nBBB\tdevice model:Two\nCCC\tunauthorized",
        false,
    );
    let mut world = editor_world(&project, &bin);
    let err = call(&mut world, "editor.launch", json!({ "target": "android" })).expect_err("ambiguous");
    assert_eq!(code(&err), "launch_device_ambiguous");
    let err = call(
        &mut world,
        "editor.launch",
        json!({ "target": "android", "device": "ZZZ" }),
    )
    .expect_err("unknown serial");
    assert_eq!(code(&err), "launch_no_device");
    let err = call(
        &mut world,
        "editor.launch",
        json!({ "target": "android", "device": "CCC" }),
    )
    .expect_err("an unauthorized device is not usable");
    assert_eq!(code(&err), "launch_no_device");
    let err = call(&mut world, "editor.launch", json!({ "target": "console" })).expect_err("bad target");
    assert_eq!(code(&err), "launch_bad_target");
    assert!(
        !argv(&several).iter().any(|c| c.contains(" install ")),
        "nothing was installed"
    );
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_second_launch_while_one_runs_is_refused_until_stop() {
    let root = regia_test_utils::unique_temp_dir("launch-busy");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);
    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let err = call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect_err("busy");
    assert_eq!(code(&err), "launch_busy");
    assert!(wait_line(&world, "fake game: hello"));
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    let game = read_pid(&root.join("game.pid"));
    assert!(!alive(game));
    // After Stop a new launch is accepted (and dropping the editor stops it).
    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("relaunch");
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn launch_without_a_project_is_refused() {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut world = std::mem::take(app.world_mut());
    let err = call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect_err("no project");
    assert_eq!(code(&err), "launch_no_project");
    let state = call(&mut world, "editor.launch_status", json!({})).expect("status");
    assert_eq!(state["state"], "idle");
}

/// Whether a held fake step's process and its grandchild are both gone (Stop killed the tree and
/// reaped the child). The child is reaped before Stop answers; the grandchild was SIGKILLed with it,
/// but the kernel retires a killed process asynchronously (it must be scheduled once more), so its
/// state is re-read until it is gone. The bound is a hang guard for a kill that never came, not a
/// timing assert.
fn step_tree_gone(root: &Path, name: &str) -> bool {
    let child = read_pid(&root.join(format!("{name}.pid")));
    let grandchild = read_pid(&root.join(format!("{name}-grandchild.pid")));
    if alive(child) {
        return false;
    }
    #[cfg(target_os = "linux")]
    let gone = || not_running(grandchild);
    #[cfg(not(target_os = "linux"))]
    let gone = || !alive(grandchild);
    let guard = std::time::Instant::now() + HANG_GUARD;
    while !gone() {
        if std::time::Instant::now() > guard {
            return false;
        }
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// Every adb call that reached the device shell (`adb -s <serial> shell ...`).
fn shell_calls(root: &Path) -> Vec<String> {
    argv(root)
        .into_iter()
        .filter(|c| c.starts_with("adb ") && c.contains(" shell "))
        .collect()
}

/// ADR-7548: the Android application id comes from `Regia.toml` and ends up on the device's `sh`
/// command line (`adb shell` joins its arguments). An id outside the package-name grammar is
/// refused at launch with `launch_bad_app_id`, before any adb call, and so a Stop has nothing to
/// force-stop either.
#[test]
fn an_app_id_with_shell_characters_is_refused_and_never_reaches_the_device_shell() {
    let ids = [
        "com.x.game;am force-stop com.android.chrome",
        "com.x.game$(reboot)",
        "com.x.game`id`",
        "com.x.ga me",
        "com.x.\"game\"",
        "com.x.'game'",
        "com.x.game&&pm clear com.android.chrome",
        "com.x.game|sh",
        "com.x.game\nreboot",
        "com.x.game>/sdcard/x",
    ];
    for (i, id) in ids.iter().enumerate() {
        let root = regia_test_utils::unique_temp_dir(&format!("launch-bad-id-{i}"));
        let project = project_with_id(&root, id);
        let bin = fakes(&root, "FAKE123\tdevice model:Fake_Phone", false);
        // Hold the build, so a launch that was wrongly accepted is still building at Stop.
        hold(&root, "package");
        let mut world = editor_world(&project, &bin);
        let launched = call(&mut world, "editor.launch", json!({ "target": "android" }));
        let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
        let shell = shell_calls(&root);
        assert!(
            shell.is_empty(),
            "id {id:?}: the device shell ran {shell:#?} (launch answered {launched:?})"
        );
        let err = launched.expect_err("an id outside the package-name grammar is refused");
        assert_eq!(code(&err), "launch_bad_app_id", "id {id:?}: {err:?}");
        assert_eq!(stopped["stopped"], false, "id {id:?}: nothing was launched");
        assert!(
            !argv(&root).iter().any(|c| c.starts_with("regia package")),
            "id {id:?}: nothing was packaged"
        );
        drop(world);
        release(&root, "package");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Stop while the APK is packaging kills the packager's tree and sends no `am force-stop`: the
/// launch never started the app, so an app with that id already on the device (an earlier install)
/// is not its to stop.
#[test]
fn stop_during_android_packaging_kills_the_packager_and_force_stops_nothing() {
    let root = regia_test_utils::unique_temp_dir("launch-stop-packaging");
    let project = project(&root);
    let bin = fakes(&root, "FAKE123\tdevice model:Fake_Phone", false);
    hold(&root, "package");
    let mut world = editor_world(&project, &bin);
    call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    assert!(wait_line(&world, "package holding"), "the launch ended early");
    assert_eq!(status(&mut world)["state"], "building");

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    assert_eq!(stopped["state"], "stopped");
    assert!(
        step_tree_gone(&root, "package"),
        "Stop killed the packager and its child"
    );
    let calls = argv(&root);
    assert!(
        !calls.iter().any(|c| c.contains("force-stop")),
        "Stop during the build force-stopped an app it never started: {calls:#?}"
    );
    assert!(!calls.iter().any(|c| c.contains(" install ")), "{calls:#?}");
    drop(world);
    release(&root, "package");
    let _ = std::fs::remove_dir_all(&root);
}

/// Stop during `adb install` kills the install's tree and sends no `am force-stop` (the app was
/// never started by this launch); nothing is started afterwards.
#[test]
fn stop_during_android_install_kills_the_install_and_force_stops_nothing() {
    let root = regia_test_utils::unique_temp_dir("launch-stop-install");
    let project = project(&root);
    let bin = fakes(&root, "FAKE123\tdevice model:Fake_Phone", false);
    hold(&root, "install");
    let mut world = editor_world(&project, &bin);
    call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    assert!(wait_line(&world, "install holding"), "the launch ended early");
    assert_eq!(status(&mut world)["state"], "installing");

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    assert_eq!(stopped["state"], "stopped");
    assert!(
        step_tree_gone(&root, "install"),
        "Stop killed adb install and its child"
    );
    let calls = argv(&root);
    assert!(
        !calls.iter().any(|c| c.contains("force-stop")),
        "Stop during the install force-stopped an app it never started: {calls:#?}"
    );
    assert!(
        !calls.iter().any(|c| c.contains("am start")),
        "nothing starts after Stop: {calls:#?}"
    );
    drop(world);
    release(&root, "install");
    let _ = std::fs::remove_dir_all(&root);
}

/// Stop during the standalone cargo build kills cargo with its children (rustc) and runs no game.
#[test]
fn stop_during_the_standalone_build_kills_cargo_and_its_children() {
    let root = regia_test_utils::unique_temp_dir("launch-stop-cargo");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    hold(&root, "cargo");
    let mut world = editor_world(&project, &bin);
    call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    assert!(wait_line(&world, "cargo holding"), "the launch ended early");
    assert_eq!(status(&mut world)["step"], "cargo build");

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    assert!(step_tree_gone(&root, "cargo"), "Stop killed cargo and its child");
    assert!(!root.join("game.pid").exists(), "no game ran");
    assert_eq!(status(&mut world)["state"], "stopped");
    drop(world);
    release(&root, "cargo");
    let _ = std::fs::remove_dir_all(&root);
}

/// ADR-7548: `editor.launch { wait: true }` runs on the editor thread, so it must not hold the
/// frame for the build. Whatever `timeout_ms` asks, the wait is bounded; a launch still building
/// then answers `pending: true` and the agent follows it with `editor.launch_status`, which keeps
/// answering (the frame ticks) while the build runs. The handler runs on a helper thread here only
/// so that a blocking answer shows as a failure instead of hanging the run.
#[test]
fn launch_wait_never_holds_the_editor_frame_for_a_long_build() {
    let root = regia_test_utils::unique_temp_dir("launch-wait-bounded");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    hold(&root, "cargo");
    let world = editor_world(&project, &bin);

    let (answered_tx, answered_rx) = std::sync::mpsc::channel();
    let handler = std::thread::spawn(move || {
        let mut world = world;
        let answer = call(
            &mut world,
            "editor.launch",
            json!({ "target": "standalone", "wait": true, "timeout_ms": 600_000 }),
        );
        let _ = answered_tx.send(());
        (world, answer)
    });
    let answered = answered_rx.recv_timeout(HANG_GUARD).is_ok();
    if !answered {
        // Let the blocked handler finish, so the run ends and reports.
        release(&root, "cargo");
    }
    let (mut world, answer) = handler.join().expect("the handler thread");
    assert!(
        answered,
        "editor.launch {{ wait: true }} held the editor frame while the build ran: {answer:?}"
    );
    let answer = answer.expect("a building launch is not an error");
    assert_eq!(answer["pending"], true, "{answer:#}");
    assert_eq!(answer["state"], "building", "{answer:#}");
    assert_eq!(answer["running"], true);

    // The editor keeps serving calls (its frame ticks) while the build is held.
    assert!(wait_line(&world, "cargo holding"), "the launch ended early");
    for _ in 0..5 {
        let state = status(&mut world);
        assert_eq!(state["state"], "building", "{state:#}");
        assert_eq!(state["step"], "cargo build", "{state:#}");
    }
    release(&root, "cargo");

    // The released build goes on to run the game, which the agent sees by polling.
    assert!(wait_line(&world, "fake game: hello"), "the launch ended early");
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

/// P-301 (ADR-7836): a standalone game gets its own agent directory, and an asset the live cooker
/// rebuilt while it runs is pushed into it with `assets.push` over the real agent client: the
/// endpoint and token are read from that directory, the bytes arrive as base64, and the launch
/// bar's count (`editor.launch_status.pushed`) goes up. The game's side is a loopback agent server
/// whose requests this test answers; the runtime handler has its own dispatcher tests
/// (`regia_agent` `assets_push`).
#[test]
fn a_rebuilt_asset_is_pushed_into_the_running_standalone_game() {
    let root = regia_test_utils::unique_temp_dir("launch-push");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);

    let started = call(&mut world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let id = u32::try_from(started["id"].as_u64().expect("a launch id")).expect("u32 id");
    let agent_dir = regia_editor::launch::agent_dir_in(&project, id);
    assert!(
        world.resource::<Launcher>().wait_for(
            |s| (s.state == regia_editor::launch::LaunchState::Running && s.tail_contains("agent dir="))
                || !s.state.is_active(),
            HANG_GUARD
        ),
        "the game did not run"
    );
    let state = status(&mut world);
    assert!(
        tail_has(&state, &format!("fake game: agent dir={}", agent_dir.display())),
        "the game runs with REGIA_AGENT_DIR set to the launch's own directory: {state:#}"
    );
    assert_eq!(state["pushed"], 0);

    // The game's agent server: a real loopback listener advertised in the launch's directory.
    let server = regia_agent::server::start("push-token".into()).expect("server starts");
    regia_agent::endpoint::write(
        &agent_dir,
        &regia_agent::protocol::Endpoint {
            url: format!("ws://{}", server.addr),
            pid: std::process::id(),
            protocol: regia_agent::protocol::PROTOCOL_VERSION.to_owned(),
            token_file: agent_dir.join("token").display().to_string(),
            app: "fake-game".to_owned(),
        },
        "push-token",
    )
    .expect("endpoint");
    let inbox = server.inbox.clone();
    let answering = std::thread::spawn(move || {
        let inbound = inbox.recv_timeout(HANG_GUARD).expect("a push reached the game");
        let request_id = inbound.request.id.clone().expect("request id");
        let _ = inbound.reply.send(regia_agent::protocol::Response::ok(
            request_id,
            json!({ "kind": "asset", "changed": true }),
        ));
        (inbound.request.method.clone(), inbound.request.params.clone())
    });

    // The live cooker rebuilt one asset into the editor's cooked cache.
    let asset = regia_asset::AssetId::new_random();
    let cache = regia_asset::cooked_cache_dir(&project, &regia_asset::current_platform());
    std::fs::create_dir_all(&cache).expect("cache");
    let cooked = b"cooked bytes of the rebuilt asset".to_vec();
    std::fs::write(cache.join(regia_asset::cooked_file_name(asset)), &cooked).expect("cooked file");
    let queued = regia_editor::launch::forward_reloads(
        &world,
        &[
            regia_asset::ReloadMessage::Reload(asset),
            regia_asset::ReloadMessage::Reload(asset),
        ],
    );
    assert_eq!(queued, 1, "one push per rebuilt asset");
    assert!(world.resource::<Launcher>().wait_pushes(1, HANG_GUARD));
    let (method, params) = answering.join().expect("answering thread");
    assert_eq!(method, "assets.push");
    assert_eq!(params["asset"], asset.to_string());
    let data = params["data"].as_str().expect("base64 data");
    assert_eq!(
        regia_editor::reference::base64_decode(data).expect("standard base64"),
        cooked
    );
    let state = status(&mut world);
    assert_eq!(state["pushed"], 1, "{state:#}");
    assert_eq!(state["push_failed"], 0, "{state:#}");

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true);
    assert!(!agent_dir.exists(), "Stop removes the launch's agent directory");
    assert_eq!(
        regia_editor::launch::forward_reloads(&world, &[regia_asset::ReloadMessage::Reload(asset)]),
        0,
        "nothing is pushed once the game stopped"
    );
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn named_profile_launch_preserves_level_and_passes_argument_tokens() {
    let root = regia_test_utils::unique_temp_dir("named-profile-launch");
    let project = project(&root);
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels");
    let level = project.join("assets/levels/review.level.ron");
    std::fs::write(&level, b"explicit level remains after stop").expect("level");
    let bin = fakes(&root, "A device", false);
    script(
        &bin.join("fake-game"),
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\necho \"fake game: start level=$REGIA_START_LEVEL\"\nexec sleep 100000\n",
            root.join("game-args").display()
        ),
    );
    let mut world = editor_world(&project, &bin);
    let profile = json!({"name":"Review", "target":"standalone", "build_profile":"shipping", "cook":"skip", "package":false,
        "device":null,"start_level":"levels/review.level.ron","extra_arguments":["--review","two words","literal;$HOME"]});
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save","profile":profile}),
    )
    .expect("save");
    call(&mut world, "editor.launch", json!({"profile":"Review"})).expect("launch");
    assert!(wait_line(&world, "fake game: start level="));
    let status = status(&mut world);
    assert_eq!(status["steps"], json!(["cargo build", "run"]));
    assert!(argv(&root).iter().any(|line| line.contains("--profile shipping")));
    assert_eq!(
        std::fs::read_to_string(root.join("game-args")).expect("arguments"),
        "--review\ntwo words\nliteral;$HOME\n"
    );
    assert!(
        world
            .resource::<Launcher>()
            .status()
            .expect("status")
            .tail_contains(&level.display().to_string())
    );
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    assert!(
        level.is_file(),
        "an explicit start level is never removed as a play copy"
    );
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// PIE-12: the launch's debug overlays reach the game as one `--debug-overlays` argument, sorted,
/// after the profile's own arguments; the choice stays for the next launch.
#[test]
fn a_launch_passes_the_debug_overlays_to_the_game() {
    let root = regia_test_utils::unique_temp_dir("launch-debug-overlays");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    script(
        &bin.join("fake-game"),
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\necho \"fake game: overlays\"\nexec sleep 100000\n",
            root.join("game-args").display()
        ),
    );
    let mut world = editor_world(&project, &bin);
    call(
        &mut world,
        "editor.launch",
        json!({"target":"standalone", "debug_overlays":["avoidance", "colliders"]}),
    )
    .expect("launch");
    assert!(wait_line(&world, "fake game: overlays"));
    assert_eq!(
        std::fs::read_to_string(root.join("game-args")).expect("arguments"),
        "--debug-overlays=colliders,avoidance\n"
    );
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    assert_eq!(
        regia_editor::launch_overlays_ui::selected(&world),
        vec![
            regia_framework::launch_overlays::LaunchOverlay::Colliders,
            regia_framework::launch_overlays::LaunchOverlay::Avoidance
        ]
    );
    let error = call(
        &mut world,
        "editor.launch",
        json!({"target":"standalone", "debug_overlays":["redraw"]}),
    )
    .expect_err("unknown overlay");
    assert_eq!(code(&error), "launch_bad_overlay");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn android_profile_selects_build_profile_and_refuses_package_off_before_adb() {
    let root = regia_test_utils::unique_temp_dir("android-profile-launch");
    let project = project(&root);
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels");
    std::fs::write(project.join("assets/levels/review.level.ron"), "()").expect("level");
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    // ADR-8472: a package-off Android launch has nothing current to start; refused before adb.
    let mut profile = json!({"name":"Phone", "target":"android", "build_profile":"shipping", "cook":"incremental", "package":false,
        "device":"A","start_level":"levels/review.level.ron","extra_arguments":[]});
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save","profile":profile}),
    )
    .expect("save");
    let error = call(&mut world, "editor.launch", json!({"profile":"Phone"})).expect_err("package off");
    assert_eq!(code(&error), "launch_profile_unsupported");
    assert!(argv(&root).is_empty(), "refused before any adb IO");
    // The start level is no longer refused (it rides on the launch intent).
    profile["package"] = json!(true);
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save","profile":profile}),
    )
    .expect("save");
    call(&mut world, "editor.launch", json!({"profile":"Phone"})).expect("launch");
    assert!(wait_line(&world, "fake logcat line one"));
    assert!(
        argv(&root)
            .iter()
            .any(|line| line.contains("package --platform android --profile shipping"))
    );
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

struct DevSourceAck(&'static str);

impl regia_editor::launch::PushTransport for DevSourceAck {
    fn call(&mut self, method: &str, _params: Value) -> Result<Value, String> {
        assert_eq!(
            method, "assets.list",
            "startup asks the runtime to confirm its source"
        );
        Ok(json!({ "assets": [], "count": 0, "dev_source": self.0 }))
    }
}

fn dev_source_ack(world: &mut World, source: &'static str) {
    world.resource_mut::<Launcher>().push_connector = Some(std::sync::Arc::new(move |_: &Path| {
        Ok(Box::new(DevSourceAck(source)) as Box<dyn regia_editor::launch::PushTransport>)
    }));
}

/// A package-off recipe uses the opted-in dev cache and cleans up its reverse mapping.
#[test]
fn parity_16_p342_package_off_serves_host_bytes_and_removes_its_mapping() {
    use std::io::{Read as _, Write as _};
    let root = regia_test_utils::unique_temp_dir("android-package-off");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    std::fs::create_dir_all(&cache).expect("cache");
    regia_asset::AssetManifest::default()
        .write_to_cache(&cache)
        .expect("manifest");
    let id = regia_asset::AssetId::new_random();
    std::fs::write(
        cache.join(regia_asset::cooked_file_name(id)),
        b"served cooked bytes",
    )
    .expect("cooked");
    let mut world = editor_world(&project, &bin);
    dev_source_ack(&mut world, "remote");
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save", "profile": {
            "name":"Reuse", "target":"android", "build_profile":"dev", "cook":"skip",
            "package":false, "device":"A", "start_level":null, "extra_arguments":["--seed", "7"]
        }}),
    )
    .expect("save");
    call(&mut world, "editor.launch", json!({"profile":"Reuse"})).expect("launch installed dev APK");
    assert!(wait_line(&world, "fake logcat line one"));
    let commands = argv(&root);
    assert!(
        !commands
            .iter()
            .any(|line| line.starts_with("regia package") || line.contains(" install "))
    );
    let reverse = commands
        .iter()
        .find(|line| line.contains("reverse tcp:0 tcp:"))
        .expect("reverse");
    let host_port: u16 = reverse
        .rsplit("tcp:")
        .next()
        .expect("port")
        .parse()
        .expect("numeric port");
    let start = commands
        .iter()
        .find(|line| line.contains("am start"))
        .expect("start");
    assert!(
        start.contains("am start -S -n"),
        "the installed APK starts a fresh process"
    );
    let encoded = start.split_whitespace().last().expect("intent extra");
    assert!(encoded.contains(".r41998.k"), "explicit remote cache opt-in");
    let token = encoded.rsplit(".k").next().expect("token");
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", host_port)).expect("host server");
    stream.set_read_timeout(Some(HANG_GUARD)).expect("hang guard");
    writeln!(stream, "{token} {id}").expect("request");
    let mut len = [0; 8];
    stream.read_exact(&mut len).expect("length");
    assert_eq!(u64::from_be_bytes(len), 19);
    let mut bytes = [0; 19];
    stream.read_exact(&mut bytes).expect("bytes");
    assert_eq!(&bytes, b"served cooked bytes");
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    assert!(
        argv(&root)
            .iter()
            .any(|line| line.contains("reverse --remove tcp:41998"))
    );
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", host_port)).is_err(),
        "host joined before Stop returns"
    );
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Package-off incremental cook skips raw `.level.ron` files (matching `regia cook`) while still
/// failing on a real cook error such as a malformed material.
#[test]
fn parity_16_p342_package_off_cook_skips_raw_level_and_fails_real_cook_errors() {
    let root = regia_test_utils::unique_temp_dir("android-package-off-raw-level");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels dir");
    std::fs::create_dir_all(project.join("assets/materials")).expect("materials dir");
    std::fs::write(
        project.join("assets/levels/start.level.ron"),
        "(format_version: 1, entities: [])\n",
    )
    .expect("level");
    std::fs::write(
        project.join("assets/materials/swatch.material.ron"),
        "(format_version: 7, shader: Standard, base: (base_color: (0.9, 0.05, 0.05, 1.0), metallic: 0.0, roughness: 0.6))\n",
    )
    .expect("material");
    let mut world = editor_world(&project, &bin);
    dev_source_ack(&mut world, "remote");
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save", "profile": {
            "name":"ReuseCook", "target":"android", "build_profile":"dev", "cook":"incremental",
            "package":false, "device":"A", "start_level":"levels/start.level.ron", "extra_arguments":[]
        }}),
    )
    .expect("save");
    call(&mut world, "editor.launch", json!({"profile":"ReuseCook"})).expect("launch");
    assert!(wait_line(&world, "fake logcat line one"));
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");

    // Real cook errors stay fatal.
    std::fs::write(
        project.join("assets/materials/broken.material.ron"),
        "not valid ron (((",
    )
    .expect("broken material");
    let failed = call(
        &mut world,
        "editor.launch",
        json!({"profile":"ReuseCook", "wait": true}),
    )
    .expect_err("broken material must fail cook");
    assert_eq!(code(&failed), "launch_build_failed");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Stop kills the client and removes a daemon mapping whose allocation reply was lost.
#[test]
fn parity_16_p342_package_off_stop_during_reverse_cleans_the_new_mapping() {
    use std::io::Write as _;
    use std::sync::mpsc;

    type PipeReceiver = mpsc::Receiver<std::io::Result<Vec<u8>>>;

    fn read_pipe(path: PathBuf) -> (PipeReceiver, std::thread::JoinHandle<()>) {
        let (tx, rx) = mpsc::sync_channel(1);
        let reader = std::thread::spawn(move || {
            let _ = tx.send(std::fs::read(path));
        });
        (rx, reader)
    }

    let root = regia_test_utils::unique_temp_dir("android-stop-reverse-reply");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    std::fs::create_dir_all(&cache).expect("cache");
    regia_asset::AssetManifest::default()
        .write_to_cache(&cache)
        .expect("manifest");
    let ready = root.join("reverse-ready.pipe");
    let reply = root.join("reverse-reply.pipe");
    let removed = root.join("reverse-removed.pipe");
    for path in [&ready, &reply, &removed] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .expect("POSIX named pipe")
                .success()
        );
    }
    let mapping = root.join("reverse-mapping");
    let adb = bin.join("adb");
    let original = std::fs::read_to_string(&adb).expect("fake adb");
    let arm = "  reverse) if [ \"$2\" != \"--remove\" ]; then echo \"41998\"; fi ;;";
    assert!(original.contains(arm), "replace only the fake reverse arm");
    let delayed = format!(
        r#"  reverse)
    if [ "$2" = "--list" ]; then
      if [ -f "{mapping}" ]; then
        printf 'host-0 tcp:41998 '
        cat "{mapping}"
      fi
    elif [ "$2" = "--remove" ]; then
      rm -f "{mapping}"
      printf 'removed\n' > "{removed}"
    else
      printf '%s\n' "$3" > "{mapping}.next"
      mv "{mapping}.next" "{mapping}"
      printf 'ready\n' > "{ready}"
      read -r cache_reply < "{reply}"
      printf '41998\n'
    fi ;;"#,
        mapping = mapping.display(),
        removed = removed.display(),
        ready = ready.display(),
        reply = reply.display(),
    );
    script(
        &adb,
        &original
            .strip_prefix("#!/bin/sh\n")
            .expect("fake shell header")
            .replacen(arm, &delayed, 1),
    );
    let (ready_rx, ready_reader) = read_pipe(ready);
    let (removed_rx, removed_reader) = read_pipe(removed);
    let mut world = editor_world(&project, &bin);
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save", "profile": {
            "name":"Reuse", "target":"android", "build_profile":"dev", "cook":"skip",
            "package":false, "device":"A", "start_level":null, "extra_arguments":[]
        }}),
    )
    .expect("save");
    call(&mut world, "editor.launch", json!({"profile":"Reuse"})).expect("launch installed dev APK");
    assert_eq!(
        ready_rx
            .recv_timeout(HANG_GUARD)
            .expect("reverse readiness")
            .expect("ready pipe"),
        b"ready\n"
    );
    // Opening the writer synchronizes with the fake daemon's pending allocation reply.
    let mut release = std::fs::OpenOptions::new()
        .write(true)
        .open(reply)
        .expect("reverse reply gate");
    assert!(mapping.is_file(), "the daemon allocated its mapping before Stop");
    let host_port: u16 = std::fs::read_to_string(&mapping)
        .expect("allocated host endpoint")
        .trim()
        .strip_prefix("tcp:")
        .expect("TCP endpoint")
        .parse()
        .expect("host port");
    call(&mut world, "editor.launch_stop", json!({})).expect("stop during reverse");
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", host_port)).is_err(),
        "Stop joins the host still owned by the startup worker"
    );
    assert!(
        release.write_all(b"reply\n").is_err(),
        "Stop reaps the allocation client even when its reply has not arrived"
    );
    drop(release);
    assert_eq!(
        removed_rx
            .recv_timeout(HANG_GUARD)
            .expect("reverse cleanup")
            .expect("removed pipe"),
        b"removed\n"
    );
    ready_reader.join().expect("ready reader");
    removed_reader.join().expect("removed reader");
    assert!(!mapping.exists());
    assert_eq!(status(&mut world)["state"], "stopped");
    let commands = argv(&root);
    assert!(
        commands
            .iter()
            .any(|line| line.contains("reverse --remove tcp:41998"))
    );
    assert!(!commands.iter().any(|line| line.contains("am start")));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn package_off_refuses_an_apk_that_does_not_confirm_the_remote_source() {
    let root = regia_test_utils::unique_temp_dir("android-package-off-refusal");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    std::fs::create_dir_all(&cache).expect("cache");
    regia_asset::AssetManifest::default()
        .write_to_cache(&cache)
        .expect("manifest");
    let mut world = editor_world(&project, &bin);
    dev_source_ack(&mut world, "local");
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save", "profile": {
            "name":"Reuse", "target":"android", "build_profile":"dev", "cook":"skip",
            "package":false, "device":"A", "start_level":null, "extra_arguments":[]
        }}),
    )
    .expect("save");
    call(&mut world, "editor.launch", json!({"profile":"Reuse"})).expect("launch scheduled");
    assert!(world.resource::<Launcher>().wait_for(
        |status| status.state == regia_editor::launch::LaunchState::Failed,
        HANG_GUARD
    ));
    let status = call(&mut world, "editor.launch_status", json!({})).expect("status");
    assert_eq!(status["error"]["code"], "launch_start_failed");
    let commands = argv(&root);
    assert!(
        commands
            .iter()
            .any(|line| line.contains("am force-stop dev.regia.launchtest"))
    );
    assert!(
        commands
            .iter()
            .any(|line| line.contains("reverse --remove tcp:41998"))
    );
    assert!(
        commands
            .iter()
            .any(|line| line.contains("forward --remove tcp:41999"))
    );
    assert!(!commands.iter().any(|line| line.contains(" logcat ")));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A push transport that records each call (method, params) and answers ok.
struct Recorder(
    std::sync::Arc<std::sync::Mutex<Vec<(PathBuf, String, Value)>>>,
    PathBuf,
);

impl regia_editor::launch::PushTransport for Recorder {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.0
            .lock()
            .expect("record")
            .push((self.1.clone(), method.to_owned(), params));
        Ok(json!({ "pushed": true }))
    }
}

/// `/proc/net/tcp6` text (as the device prints it) with a loopback listener on every port in `ports`.
fn device_net(ports: impl IntoIterator<Item = u16>) -> String {
    let mut text = String::from(
        "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
    );
    for (row, port) in ports.into_iter().enumerate() {
        text.push_str(&format!(
            "  {row}: 0000000000000000FFFF00000100007F:{port:04X} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 10200        0 {row} 1 0000000000000000 100 0 0 10 0\n"
        ));
    }
    text
}

/// Saves an Android profile `Phone` on device `A` and launches it; returns the launch id.
fn launch_phone(world: &mut World) -> u32 {
    call(
        world,
        "editor.launch_profiles",
        json!({"op":"save","profile":{
            "name":"Phone","target":"android","build_profile":"dev","cook":"incremental","package":true,
            "device":"A","start_level":null,"extra_arguments":[]
        }}),
    )
    .expect("save");
    let started = call(world, "editor.launch", json!({"profile":"Phone"})).expect("launch");
    started["id"].as_u64().expect("id") as u32
}

/// The agent options the device got in the `am start` extra.
fn device_agent(root: &Path) -> Option<regia_framework::dev_launch::DevAgent> {
    let calls = argv(root);
    let start = calls
        .iter()
        .find(|c| c.contains("shell am start -n dev.regia.launchtest/.RegiaActivity"))
        .unwrap_or_else(|| panic!("am start in {calls:#?}"));
    let (_, value) = start.split_once("--es regia.dev_launch ")?;
    regia_framework::dev_launch::DevLaunch::decode(value.trim())
        .expect("decodes")
        .agent
}

/// KI-PL-008 (ADR-10244): when something on the device already listens on the launch's agent port
/// (an earlier launch's app that is still dying, another app), the launch reads the device's socket
/// tables and hands the game the next free port of the span, so it keeps its forward, asset push
/// and remote panels. Before: the game was told the taken port, its agent server failed to bind
/// and the launch ran without the transport.
#[test]
fn android_launch_moves_its_agent_off_a_taken_device_port() {
    let root = regia_test_utils::unique_temp_dir("android-taken-port");
    let project = project(&root);
    // Ports 47800..=47849 are taken; launch ids 0..50 all land in that range.
    let taken_through = regia_editor::device_transport::DEVICE_PORT_BASE + 49;
    std::fs::write(
        root.join("device-net"),
        device_net(regia_editor::device_transport::DEVICE_PORT_BASE..=taken_through),
    )
    .expect("device-net");
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    let id = launch_phone(&mut world);
    assert!(id % 100 < 50, "launch id {id} lands in the taken range");
    assert!(wait_line(&world, "fake logcat line one"));

    let calls = argv(&root);
    let probe_at = calls
        .iter()
        .position(|c| c.contains("adb -s A shell cat /proc/net/tcp /proc/net/tcp6"))
        .unwrap_or_else(|| panic!("the socket probe in {calls:#?}"));
    let start_at = calls
        .iter()
        .position(|c| c.contains("shell am start"))
        .expect("am start");
    assert!(probe_at < start_at, "the probe runs before the app starts");
    let agent = device_agent(&root).expect("an agent transport");
    assert_eq!(
        agent.port,
        taken_through + 1,
        "the first free port after the taken ones"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.contains(&format!("adb -s A forward tcp:0 tcp:{}", taken_through + 1))),
        "the forward goes to the port the game was given: {calls:#?}"
    );
    // The user sees why in the launch's log (`editor.launch_status`, the agent protocol).
    let state = status(&mut world);
    let moved = format!(
        "device port {} is taken on A; the agent uses device port {}",
        regia_editor::device_transport::device_port(id),
        taken_through + 1
    );
    assert!(tail_has(&state, &moved), "{moved} in {state:#}");
    assert_eq!(state["transport"]["host_port"], 41999, "{state:#}");
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// KI-PL-008 (ADR-10244): with every port of the span taken the launch hands the game no agent
/// port and opens no forward (it says so), instead of naming a port the game cannot bind.
#[test]
fn android_launch_with_every_device_port_taken_runs_without_a_transport() {
    let root = regia_test_utils::unique_temp_dir("android-full-span");
    let project = project(&root);
    let base = regia_editor::device_transport::DEVICE_PORT_BASE;
    let span = regia_editor::device_transport::DEVICE_PORT_SPAN;
    std::fs::write(root.join("device-net"), device_net(base..base + span)).expect("device-net");
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    launch_phone(&mut world);
    assert!(wait_line(&world, "fake logcat line one"));
    assert_eq!(device_agent(&root), None, "no agent port for the game");
    assert!(
        !argv(&root).iter().any(|c| c.contains("forward tcp:0")),
        "no forward"
    );
    let state = status(&mut world);
    assert!(
        tail_has(&state, "is taken on A; no asset push or remote panels"),
        "{state:#}"
    );
    assert!(state["transport"].is_null(), "{state:#}");
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// P-301 / P-342 / P-302 device half (ADR-8472): an Android launch hands the game its profile's
/// start level and arguments and a one-time agent token in one intent extra, forwards a host port
/// to the game's agent port, advertises it in the launch's agent directory (so the remote panels
/// list the device game and the asset pusher reaches it, cooking for android first), and Stop
/// removes the forward and the directory.
#[test]
fn android_launch_hands_the_device_its_options_and_a_transport() {
    let root = regia_test_utils::unique_temp_dir("android-transport");
    let project = project(&root);
    std::fs::create_dir_all(project.join("assets/levels")).expect("levels");
    std::fs::write(project.join("assets/levels/review.level.ron"), "()").expect("level");
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    let pushes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let cooks = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let mut launcher = world.resource_mut::<Launcher>();
        let record = std::sync::Arc::clone(&pushes);
        launcher.push_connector = Some(std::sync::Arc::new(move |dir: &Path| {
            Ok(
                Box::new(Recorder(std::sync::Arc::clone(&record), dir.to_path_buf()))
                    as Box<dyn regia_editor::launch::PushTransport>,
            )
        }));
        let cooked = std::sync::Arc::clone(&cooks);
        launcher.push_cooker = Some(std::sync::Arc::new(move |_: &Path, platform: &str| {
            cooked.lock().expect("cooks").push(platform.to_owned());
            Ok(())
        }));
    }
    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save","profile":{
            "name":"Phone","target":"android","build_profile":"dev","cook":"incremental","package":true,
            "device":"A","start_level":"levels/review.level.ron","extra_arguments":["--seed","7 8; reboot"]
        }}),
    )
    .expect("save");
    let started = call(&mut world, "editor.launch", json!({"profile":"Phone"})).expect("launch");
    let id = started["id"].as_u64().expect("id") as u32;
    assert!(wait_line(&world, "fake logcat line one"));

    // The options ride on one intent extra: decode what the device got.
    let calls = argv(&root);
    let start = calls
        .iter()
        .find(|c| c.contains("shell am start -n dev.regia.launchtest/.RegiaActivity"))
        .unwrap_or_else(|| panic!("am start in {calls:#?}"));
    let (_, value) = start
        .split_once("--es regia.dev_launch ")
        .unwrap_or_else(|| panic!("the extra in {start}"));
    let options = regia_framework::dev_launch::DevLaunch::decode(value.trim()).expect("decodes");
    assert_eq!(options.start_level.as_deref(), Some("levels/review.level.ron"));
    assert_eq!(options.args, ["--seed", "7 8; reboot"]);
    let agent = options.agent.expect("an agent transport");
    assert_eq!(agent.port, regia_editor::device_transport::device_port(id));
    assert!(regia_framework::dev_launch::check_token(&agent.token).is_ok());

    // The forward, and the host endpoint the panels and the pusher read.
    let forward_at = calls
        .iter()
        .position(|c| c.contains(&format!("adb -s A forward tcp:0 tcp:{}", agent.port)))
        .unwrap_or_else(|| panic!("forward in {calls:#?}"));
    let logcat_at = calls
        .iter()
        .position(|c| c.contains("logcat --pid 4242"))
        .expect("logcat");
    assert!(
        forward_at < logcat_at,
        "the transport opens before logcat streams"
    );
    let state = status(&mut world);
    assert_eq!(state["transport"]["host_port"], 41999, "{state:#}");
    let dir = regia_editor::launch::agent_dir_in(&project, id);
    let (endpoint, token) = regia_agent::endpoint::read(&dir).expect("host endpoint");
    assert_eq!(endpoint.url, "ws://127.0.0.1:41999");
    assert_eq!(endpoint.pid, 4242);
    assert_eq!(
        token, agent.token,
        "the editor reaches the game with the token it handed over"
    );

    // The device game is a remote source.
    let sources = call(&mut world, "editor.remote_sources", json!({})).expect("sources");
    let device = sources["sources"]
        .as_array()
        .and_then(|list| list.iter().find(|s| s["id"] == "device"))
        .unwrap_or_else(|| panic!("a device source in {sources:#}"));
    assert_eq!(device["kind"], "device");
    assert_eq!(device["remote"], true);
    assert!(
        device["label"].as_str().is_some_and(|l| l.contains("(A)")),
        "{device}"
    );

    // A rebuilt texture is cooked for android and pushed into the device game.
    let asset = regia_asset::AssetId::new_random();
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    std::fs::create_dir_all(&cache).expect("cache");
    std::fs::write(
        cache.join(regia_asset::cooked_file_name(asset)),
        b"android-cooked",
    )
    .expect("fckd");
    let launcher = world.resource::<Launcher>();
    assert_eq!(
        launcher.queue_push(vec![regia_editor::launch::PushItem::Cooked(asset)]),
        1
    );
    assert!(launcher.wait_pushes(1, HANG_GUARD), "the push was answered");
    assert_eq!(launcher.push_counts().pushed, 1, "{:?}", launcher.push_counts());
    assert_eq!(*cooks.lock().expect("cooks"), ["android"]);
    {
        let pushes = pushes.lock().expect("pushes");
        let (pushed_dir, method, params) = &pushes[0];
        assert_eq!(
            pushed_dir, &dir,
            "the push goes through the launch's agent directory"
        );
        assert_eq!(method, "assets.push");
        assert_eq!(params["asset"], asset.to_string());
        assert_eq!(params["data"], regia_agent::base64_encode(b"android-cooked"));
    }

    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    assert!(
        argv(&root)
            .iter()
            .any(|c| c.contains("adb -s A forward --remove tcp:41999")),
        "Stop removes the forward"
    );
    assert!(!dir.exists(), "Stop removes the launch's agent directory");
    let sources = call(&mut world, "editor.remote_sources", json!({})).expect("sources");
    assert!(
        !sources.to_string().contains("\"device\""),
        "no device source after Stop: {sources:#}"
    );
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// If the launch cannot write the forwarded endpoint into its agent directory, it must not still
/// report a live transport or expose a `device` remote source: a forward left recorded after the
/// directory write failed would make the UI and remote panels claim the device is reachable
/// when the endpoint was never published.
#[test]
fn android_launch_without_a_published_endpoint_does_not_claim_a_transport() {
    let root = regia_test_utils::unique_temp_dir("android-transport-advertise-fail");
    let project = project(&root);
    let state_dir = regia_core::brand::project_state_dir(&project);
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::write(
        state_dir.join("launch"),
        b"this file blocks the launch agent directory",
    )
    .expect("blocking file");
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    launch_phone(&mut world);
    assert!(wait_line(&world, "fake logcat line one"));

    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert!(tail_has(&state, "agent transport not advertised in"), "{state:#}");
    assert!(state["agent"].is_null(), "{state:#}");
    assert!(state["transport"].is_null(), "{state:#}");
    assert!(
        argv(&root)
            .iter()
            .any(|line| line.contains("forward --remove tcp:41999")),
        "an unpublished endpoint must not retain its adb forward"
    );

    let sources = call(&mut world, "editor.remote_sources", json!({})).expect("sources");
    assert!(
        !sources.to_string().contains("\"device\""),
        "no device source without a published endpoint: {sources:#}"
    );

    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn desktop_profile_packages_before_starting_the_published_binary() {
    let root = regia_test_utils::unique_temp_dir("desktop-package-profile");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let bundle = root.join("bundle");
    std::fs::create_dir_all(&bundle).expect("bundle");
    script(
        &bundle.join("launch-launcher"),
        "echo 'published game running'\nexec sleep 100000\n",
    );
    script(
        &bin.join("regia"),
        &format!(
            "echo \"regia $*\" >> '{}'\necho '{{\"ok\":true,\"artifact\":\"{}\"}}'\n",
            root.join("argv.log").display(),
            bundle.display()
        ),
    );
    let mut world = editor_world(&project, &bin);
    call(&mut world,"editor.launch_profiles",json!({"op":"save","profile":{
        "name":"Bundle","target":"standalone","build_profile":"dev","cook":"incremental","package":true,"device":null,"start_level":null,"extra_arguments":[]
    }})).expect("save");
    call(&mut world, "editor.launch", json!({"profile":"Bundle"})).expect("launch");
    assert!(wait_line(&world, "published game running"));
    assert_eq!(status(&mut world)["steps"], json!(["package", "run"]));
    assert!(
        argv(&root)
            .iter()
            .any(|line| line.contains("--format dir --json"))
    );
    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// v06-editor-usability-b item 3 (ADR-8594), on the integrated ADR-8472 transport: an Android
/// launch hands the game a device port and a one-time token, forwards a host port to it, writes
/// the host endpoint into the launch's agent directory and reports it as `agent`; a client that
/// reads only that directory reaches the app's agent server. A REAL loopback `regia_agent` server
/// stands in for the app, started with the token the launch handed the device (the fake `adb
/// forward` holds until it listens, then answers its port). Stop removes the forward and the
/// directory.
#[test]
fn android_launch_attaches_the_apps_agent_through_adb_forward() {
    let root = regia_test_utils::unique_temp_dir("launch-android-agent");
    let project = project(&root);
    let bin = fakes(
        &root,
        "FAKE123\tdevice product:fake model:Fake_Phone device:fake transport_id:1",
        false,
    );
    hold(&root, "forward");
    let mut world = editor_world(&project, &bin);
    let started = call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    let id = u32::try_from(started["id"].as_u64().expect("a launch id")).expect("id");
    assert!(
        wait_line(&world, "forward holding"),
        "the launch ended before the forward"
    );

    // The app on the device: an agent server with the token the launch handed over.
    let calls = argv(&root);
    let start = calls
        .iter()
        .find(|c| c.contains("shell am start"))
        .unwrap_or_else(|| panic!("am start in {calls:#?}"));
    let (_, value) = start
        .split_once("--es regia.dev_launch ")
        .unwrap_or_else(|| panic!("the extra in {start}"));
    let handed = regia_framework::dev_launch::DevLaunch::decode(value.trim())
        .expect("decodes")
        .agent
        .expect("an agent transport");
    let server = regia_agent::server::start(handed.token.clone()).expect("a loopback agent server");
    let port = server.addr.port();
    let device_agent = root.join("device-agent");
    std::fs::create_dir_all(&device_agent).expect("device agent dir");
    std::fs::write(device_agent.join("forward-port"), format!("{port}\n")).expect("port");
    // The "app": answers one call from the agent inbox.
    let answered = std::thread::spawn(move || {
        let inbound = server
            .inbox
            .recv_timeout(HANG_GUARD)
            .expect("a call reached the app");
        let method = inbound.request.method.clone();
        let id = inbound.request.id.clone().unwrap_or(Value::Null);
        inbound
            .reply
            .send(regia_agent::protocol::Response::ok(
                id,
                json!({ "app": "on the device" }),
            ))
            .expect("reply");
        method
    });
    release(&root, "forward");
    assert!(
        world
            .resource::<Launcher>()
            .wait_for(|s| s.agent.is_some() || !s.state.is_active(), HANG_GUARD),
        "the attach never came"
    );
    assert!(
        world.resource::<Launcher>().wait_for(
            |s| s.state.as_str() == "running" || !s.state.is_active(),
            HANG_GUARD
        ),
        "the launch never reached running"
    );
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    let url = format!("ws://127.0.0.1:{port}");
    assert_eq!(state["agent"], json!(url), "{state:#}");
    assert_eq!(state["transport"]["host_port"], port, "{state:#}");

    let dir = regia_editor::launch::agent_dir_in(&project, id);
    assert_eq!(
        regia_editor::launch::device_agent_dir(&world),
        Some((id, "FAKE123".to_owned(), dir.clone())),
        "the remote Outliner and Inspector find the device's agent"
    );
    let (endpoint, token) = regia_agent::endpoint::read(&dir).expect("the forwarded endpoint");
    assert_eq!(endpoint.url, url);
    assert_eq!(endpoint.pid, 4242);
    assert_eq!(token, handed.token);
    let mut client = regia_agent::client::Client::connect(&endpoint.url, &token).expect("connect");
    let answer = client.call("app.ping", json!({})).expect("the app answers");
    assert_eq!(answer["app"], "on the device");
    assert_eq!(answered.join().expect("app thread"), "app.ping");

    // The launcher enters `running` as soon as logcat is spawned; the fake adb writes its argv line
    // once its shell starts, which on macOS came after the read below (ADR-10111). Logcat's own
    // output proves the line is written.
    assert!(wait_line(&world, "fake logcat line two"), "logcat never streamed");
    let calls = argv(&root);
    let position = |needle: &str| {
        calls
            .iter()
            .position(|c| c.contains(needle))
            .unwrap_or_else(|| panic!("{needle} in {calls:#?}"))
    };
    let start_at = position("adb -s FAKE123 shell am start");
    let forward_at = position(&format!("adb -s FAKE123 forward tcp:0 tcp:{}", handed.port));
    let logcat_at = position("adb -s FAKE123 logcat --pid 4242");
    assert!(start_at < forward_at && forward_at < logcat_at, "{calls:#?}");

    let stopped = call(&mut world, "editor.launch_stop", json!({})).expect("launch_stop");
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    let calls = argv(&root);
    assert!(
        calls
            .iter()
            .skip(forward_at)
            .any(|c| c.contains(&format!("adb -s FAKE123 forward --remove tcp:{port}"))),
        "Stop removes the forward: {calls:#?}"
    );
    assert!(!dir.exists(), "Stop removes the launch's agent directory");
    assert_eq!(status(&mut world)["agent"], Value::Null);
    assert_eq!(regia_editor::launch::device_agent_dir(&world), None);
    drop(world);
    let _ = std::fs::remove_dir_all(&root);
}

/// Fast iterate (P-300 part 1, ADR-10223) into an Android launch: the baseline is the `android`
/// cooked cache when the launch runs; `editor.fast_iterate_push` cooks for android, then pushes only
/// the changed and the new cooked files through the launch's agent directory (the adb-forwarded
/// endpoint), with a timing breakdown; a push with nothing changed sends nothing; after Stop the
/// push is refused with `fast_iterate_no_launch`.
#[test]
fn editor_fast_iterate_push_sends_only_the_changed_cooked_files_to_the_device_launch() {
    let root = regia_test_utils::unique_temp_dir("fast-iterate-android");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    std::fs::create_dir_all(&cache).expect("cache");
    let (kept, edited, added) = (
        regia_asset::AssetId::new_random(),
        regia_asset::AssetId::new_random(),
        regia_asset::AssetId::new_random(),
    );
    // What the APK was packaged from.
    std::fs::write(cache.join(regia_asset::cooked_file_name(kept)), b"kept").expect("kept");
    std::fs::write(cache.join(regia_asset::cooked_file_name(edited)), b"material red").expect("edited");
    let pushes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let cooks = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let mut launcher = world.resource_mut::<Launcher>();
        let record = std::sync::Arc::clone(&pushes);
        launcher.push_connector = Some(std::sync::Arc::new(move |dir: &Path| {
            Ok(
                Box::new(Recorder(std::sync::Arc::clone(&record), dir.to_path_buf()))
                    as Box<dyn regia_editor::launch::PushTransport>,
            )
        }));
        let cooked = std::sync::Arc::clone(&cooks);
        let cook_cache = cache.clone();
        launcher.push_cooker = Some(std::sync::Arc::new(move |_: &Path, platform: &str| {
            let mut cooks = cooked.lock().expect("cooks");
            cooks.push(platform.to_owned());
            // The first cook after the edit: the material changed and a texture is new; the second
            // cook finds nothing to do.
            if cooks.len() == 1 {
                std::fs::write(
                    cook_cache.join(regia_asset::cooked_file_name(edited)),
                    b"material green",
                )
                .map_err(|e| e.to_string())?;
                std::fs::write(
                    cook_cache.join(regia_asset::cooked_file_name(added)),
                    b"new texture",
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(())
        }));
    }
    let refused = call(&mut world, "editor.fast_iterate_push", json!({})).expect_err("no launch yet");
    assert_eq!(code(&refused), "fast_iterate_no_launch");

    let started = call(
        &mut world,
        "editor.launch",
        json!({ "target": "android", "device": "A" }),
    )
    .expect("launch");
    let id = started["id"].as_u64().expect("id") as u32;
    assert!(wait_line(&world, "fake logcat line one"));
    assert!(
        world
            .resource::<Launcher>()
            .wait_for(|s| s.agent.is_some() || !s.state.is_active(), HANG_GUARD),
        "the transport opened"
    );
    let dir = regia_editor::launch::agent_dir_in(&project, id);
    // The editor frame notices the running launch and hashes its cooked cache.
    let state = call(&mut world, "editor.fast_iterate_status", json!({})).expect("status");
    assert_eq!(state["launch"], id, "{state:#}");

    let first = call(&mut world, "editor.fast_iterate_push", json!({ "wait_ms": 0 })).expect("push");
    assert_eq!(first["run"], 1, "{first:#}");
    let report = regia_editor::fast_iterate::wait_report(&mut world, HANG_GUARD).expect("a report");
    assert!(report.ok(), "{:#}", report.to_json());
    assert_eq!(report.platform, "android");
    let mut want = vec![edited, added];
    want.sort();
    assert_eq!(
        report.delta.sent, want,
        "only the changed and the new cooked files"
    );
    assert_eq!(report.delta.unchanged, 1);
    assert_eq!(*cooks.lock().expect("cooks"), ["android"]);
    {
        let pushes = pushes.lock().expect("pushes");
        assert_eq!(pushes.len(), 2, "{pushes:#?}");
        for (pushed_dir, method, params) in pushes.iter() {
            assert_eq!(pushed_dir, &dir, "through the launch's forwarded agent directory");
            assert_eq!(method, "assets.push");
            assert!(params["asset"] == edited.to_string() || params["asset"] == added.to_string());
        }
        let green = pushes
            .iter()
            .find(|(_, _, p)| p["asset"] == edited.to_string())
            .expect("the edited material");
        assert_eq!(green.2["data"], regia_agent::base64_encode(b"material green"));
    }
    let state = call(&mut world, "editor.fast_iterate_status", json!({})).expect("status");
    let timing = &state["last"]["timing_ms"];
    for part in ["cook", "hash", "transfer", "reload", "total"] {
        assert!(timing[part].is_f64(), "timing_ms.{part}: {state:#}");
    }

    // Nothing changed since: the second push cooks again and sends nothing.
    call(&mut world, "editor.fast_iterate_push", json!({ "wait_ms": 0 })).expect("second push");
    let second = regia_editor::fast_iterate::wait_report(&mut world, HANG_GUARD).expect("a report");
    assert_eq!(second.run, 2);
    assert!(second.delta.sent.is_empty(), "{:#}", second.to_json());
    assert_eq!(second.delta.unchanged, 3);
    assert_eq!(pushes.lock().expect("pushes").len(), 2, "no new push");

    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    let refused = call(&mut world, "editor.fast_iterate_push", json!({})).expect_err("stopped");
    assert_eq!(code(&refused), "fast_iterate_no_launch");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// ADR-11634 / ADR-11360: on a package-off Android launch, `open_transport`
/// opens the adb forward and writes the on-disk endpoint so `confirm_remote_cache` can verify
/// `dev_source: "remote"`, but `editor.launch_status.agent`, `transport`, `pid` and the
/// `agent transport:` log line stay withheld while `state` is `starting`, and appear atomically
/// with `state == "running"` once confirmed.
#[test]
fn package_off_withholds_agent_transport_until_remote_cache_is_confirmed_and_running() {
    use std::sync::{Arc, Mutex, mpsc};

    struct GatedAck {
        entered: Arc<Mutex<Option<mpsc::SyncSender<()>>>>,
        release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
    }

    impl regia_editor::launch::PushTransport for GatedAck {
        fn call(&mut self, method: &str, _params: Value) -> Result<Value, String> {
            assert_eq!(method, "assets.list");
            if let Some(tx) = self.entered.lock().expect("entered lock").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().expect("release lock").take() {
                let _ = rx.recv_timeout(HANG_GUARD);
            }
            Ok(json!({ "assets": [], "count": 0, "dev_source": "remote" }))
        }
    }

    let root = regia_test_utils::unique_temp_dir("android-package-off-agent-order");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let cache = regia_asset::cooked_cache_dir(&project, "android");
    std::fs::create_dir_all(&cache).expect("cache");
    regia_asset::AssetManifest::default()
        .write_to_cache(&cache)
        .expect("manifest");

    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let entered = Arc::new(Mutex::new(Some(entered_tx)));
    let release = Arc::new(Mutex::new(Some(release_rx)));

    let mut world = editor_world(&project, &bin);
    world.resource_mut::<Launcher>().push_connector = Some(Arc::new(move |dir: &Path| {
        // The on-disk endpoint must already exist so `confirm_remote_cache` can connect.
        assert!(
            regia_agent::endpoint::read(dir).is_ok(),
            "on-disk endpoint exists during remote cache confirmation"
        );
        Ok(Box::new(GatedAck {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }) as Box<dyn regia_editor::launch::PushTransport>)
    }));

    call(
        &mut world,
        "editor.launch_profiles",
        json!({"op":"save", "profile": {
            "name":"ReuseGate", "target":"android", "build_profile":"dev", "cook":"skip",
            "package":false, "device":"A", "start_level":null, "extra_arguments":[]
        }}),
    )
    .expect("save");
    let started = call(&mut world, "editor.launch", json!({"profile":"ReuseGate"})).expect("launch");
    let id = started["id"].as_u64().expect("id") as u32;

    // Wait until the worker is inside `confirm_remote_cache` (after `open_transport`, before `Running`).
    entered_rx
        .recv_timeout(HANG_GUARD)
        .expect("entered confirm_remote_cache");

    let starting = status(&mut world);
    assert_eq!(starting["state"], "starting", "{starting:#}");
    assert!(
        starting["agent"].is_null(),
        "agent must stay null while state is starting: {starting:#}"
    );
    assert!(
        starting["transport"].is_null(),
        "transport must stay null while state is starting: {starting:#}"
    );
    assert!(
        !tail_has(&starting, "agent transport:"),
        "agent transport log line must stay withheld while state is starting: {starting:#}"
    );
    assert_eq!(regia_editor::launch::device_agent_dir(&world), None);
    let fast_starting = call(&mut world, "editor.fast_iterate_status", json!({})).expect("fast status");
    assert!(fast_starting["launch"].is_null(), "{fast_starting:#}");

    // Allow `confirm_remote_cache` to acknowledge `dev_source: "remote"`.
    release_tx.send(()).expect("release confirm_remote_cache");

    // Wait only on `agent.is_some()`, not on logcat: `agent: Some` must imply `state == Running`.
    assert!(
        world
            .resource::<Launcher>()
            .wait_for(|s| s.agent.is_some() || !s.state.is_active(), HANG_GUARD),
        "agent never became visible"
    );
    let running = status(&mut world);
    assert_eq!(
        running["state"], "running",
        "agent: Some must imply state == running: {running:#}"
    );
    assert_eq!(running["pid"], 4242, "{running:#}");
    assert_eq!(running["agent"], "ws://127.0.0.1:41999", "{running:#}");
    assert_eq!(running["transport"]["host_port"], 41999, "{running:#}");
    assert!(tail_has(&running, "agent transport:"), "{running:#}");
    assert!(regia_editor::launch::device_agent_dir(&world).is_some());
    let fast_running = call(&mut world, "editor.fast_iterate_status", json!({})).expect("fast status");
    assert_eq!(fast_running["launch"], id, "{fast_running:#}");

    call(&mut world, "editor.launch_stop", json!({})).expect("stop");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Clicking Stop on the launch bar must not block the egui frame waiting for
/// `am force-stop` or killed process groups to finish exiting.
#[test]
fn launch_bar_stop_click_runs_off_the_ui_frame() {
    use std::io::Write as _;
    use std::sync::mpsc;

    let root = regia_test_utils::unique_temp_dir("launch-bar-stop-nonblocking");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let entered = root.join("stop-entered.pipe");
    let gate = root.join("stop-gate.pipe");
    let finished = root.join("stop-finished.pipe");
    for path in [&entered, &gate, &finished] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .expect("mkfifo")
                .success()
        );
    }
    let adb = bin.join("adb");
    let original = std::fs::read_to_string(&adb).expect("fake adb");
    let arm = r#"      "am force-stop") : ;;"#;
    assert!(original.contains(arm), "replace only the fake am force-stop arm");
    let gated = format!(
        r#"      "am force-stop")
        printf 'entered\n' > "{entered}"
        read -r _ < "{gate}"
        printf 'finished\n' > "{finished}" ;;"#,
        entered = entered.display(),
        gate = gate.display(),
        finished = finished.display(),
    );
    script(
        &adb,
        &original
            .strip_prefix("#!/bin/sh\n")
            .expect("fake shell header")
            .replacen(arm, &gated, 1),
    );

    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let entered_path = entered.clone();
    let entered_reader = std::thread::spawn(move || {
        let _ = entered_tx.send(std::fs::read(entered_path));
    });
    let (finished_tx, finished_rx) = mpsc::sync_channel(1);
    let finished_path = finished.clone();
    let finished_reader = std::thread::spawn(move || {
        let _ = finished_tx.send(std::fs::read(finished_path));
    });

    let mut world = editor_world(&project, &bin);
    launch_phone(&mut world);
    assert!(wait_line(&world, "fake logcat line one"));

    let ctx = egui::Context::default();
    let mut time = 0.0_f64;
    let mut run_frame = |world: &mut World, events: Vec<egui::Event>| -> Vec<(String, egui::Rect)> {
        time += 1.0 / 60.0;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 400.0),
            )),
            events,
            time: Some(time),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                regia_editor::launch::launch_bar(ui, world);
            });
        });
        output.textures_delta.clear();
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    };

    run_frame(&mut world, vec![]);
    let texts = run_frame(&mut world, vec![]);
    let stop_pos = texts
        .iter()
        .find(|(text, _)| text == "Stop launch")
        .map(|(_, rect)| rect.center())
        .unwrap_or_else(|| panic!("Stop launch button in {texts:?}"));
    let button = |pressed| egui::Event::PointerButton {
        pos: stop_pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    run_frame(&mut world, vec![egui::Event::PointerMoved(stop_pos)]);
    run_frame(&mut world, vec![button(true)]);
    // This frame triggers the Stop click handler: it must return while `am force-stop` is still
    // blocked on `stop-gate.pipe`, rather than stalling the UI frame until Stop finishes.
    run_frame(&mut world, vec![button(false)]);

    assert_eq!(
        entered_rx
            .recv_timeout(HANG_GUARD)
            .expect("stop worker reached am force-stop")
            .expect("read entered pipe"),
        b"entered\n"
    );
    let mid_stop = status(&mut world);
    assert_ne!(
        mid_stop["state"], "stopped",
        "launch_bar returned before the background stop completed: {mid_stop:#}"
    );
    let mut gate_writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&gate)
        .expect("open stop gate");
    gate_writer.write_all(b"go\n").expect("release stop gate");
    drop(gate_writer);

    assert_eq!(
        finished_rx
            .recv_timeout(HANG_GUARD)
            .expect("am force-stop completed after gate opened")
            .expect("read finished pipe"),
        b"finished\n"
    );
    assert!(
        world.resource::<Launcher>().wait_for(
            |s| s.state == regia_editor::launch::LaunchState::Stopped,
            HANG_GUARD,
        ),
        "background stop finishes cleanly"
    );
    entered_reader.join().expect("entered reader");
    finished_reader.join().expect("finished reader");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

// ---------------------------------------------------------------------------
// Code reload into the launched game (spec 20 § 7, ADR-12506)
// ---------------------------------------------------------------------------

/// The launch's code-reload counters (`editor.launch_status.code_reload`).
fn code_reload(world: &mut World) -> Value {
    status(world)["code_reload"].clone()
}

/// Lines of `<root>/order.log`: `cargo game-running|game-gone` per build, `start <pid>` per game.
fn order(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("order.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A loopback agent server advertised in `dir` as the game's endpoint. It answers one call per
/// entry of `answers` (`Ok` result or `Err` not-found message) and returns the calls it saw.
fn serve_game_agent(
    dir: &Path,
    token: &str,
    answers: Vec<Result<Value, String>>,
) -> std::thread::JoinHandle<Vec<(String, Value)>> {
    let server = regia_agent::server::start(token.to_owned()).expect("server starts");
    regia_agent::endpoint::write(
        dir,
        &regia_agent::protocol::Endpoint {
            url: format!("ws://{}", server.addr),
            pid: std::process::id(),
            protocol: regia_agent::protocol::PROTOCOL_VERSION.to_owned(),
            token_file: dir.join("token").display().to_string(),
            app: "fake-game".to_owned(),
        },
        token,
    )
    .expect("endpoint");
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        for answer in answers {
            let inbound = server
                .inbox
                .recv_timeout(HANG_GUARD)
                .expect("a call reached the game");
            let id = inbound.request.id.clone().unwrap_or(Value::Null);
            let reply = match answer {
                Ok(result) => regia_agent::protocol::Response::ok(id, result),
                Err(message) => regia_agent::protocol::Response::err(
                    id,
                    regia_agent::protocol::RpcError::not_found(message, "add SavePlugin"),
                ),
            };
            let _ = inbound.reply.send(reply);
            seen.push((inbound.request.method.clone(), inbound.request.params.clone()));
        }
        seen
    })
}

/// Launches standalone and waits until the game runs; returns the launch's agent directory and the
/// game's pid.
fn launch_standalone_game(world: &mut World, project: &Path, root: &Path) -> (PathBuf, u32) {
    let started = call(world, "editor.launch", json!({ "target": "standalone" })).expect("launch");
    let id = u32::try_from(started["id"].as_u64().expect("a launch id")).expect("u32 id");
    assert!(
        world.resource::<Launcher>().wait_for(
            |s| (s.state == regia_editor::launch::LaunchState::Running && s.tail_contains("agent dir="))
                || !s.state.is_active(),
            HANG_GUARD
        ),
        "the game did not run"
    );
    let agent_dir = regia_editor::launch::agent_dir_in(project, id);
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    (agent_dir, read_pid(&root.join("game.pid")))
}

fn wait_reload(world: &World, done: impl Fn(&regia_editor::launch::CodeReloadStatus) -> bool) -> bool {
    world.resource::<Launcher>().wait_for(
        |s| {
            (s.code_reload.phase == regia_editor::launch::CodeReloadPhase::Idle && done(&s.code_reload))
                || !s.state.is_active()
        },
        HANG_GUARD,
    )
}

/// Waits for the spawned fixture's PID file; its stdout wakes the launcher's condition variable
/// after the file is written. A running status alone only guarantees that spawning succeeded.
fn ready_game_pid(world: &World, root: &Path) -> u32 {
    let expected = world
        .resource::<Launcher>()
        .status()
        .and_then(|status| status.pid)
        .expect("a spawned game pid");
    let path = root.join("game.pid");
    assert!(
        world.resource::<Launcher>().wait_for(
            |_| {
                std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok())
                    == Some(expected)
            },
            HANG_GUARD,
        ),
        "the new game did not publish its pid"
    );
    read_pid(&path)
}

/// Spec 20 § 7: `editor.launch_reload_code` rebuilds while the old game runs, saves its state to the
/// `code-reload` slot through the game's agent, stops it, starts the new build and loads the slot
/// into it, then deletes the slot. Before: the method did not exist and a launched game could only
/// be stopped and launched again, losing its state.
#[test]
fn code_reload_rebuilds_saves_restarts_and_restores_the_standalone_game() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);
    world.resource_mut::<Launcher>().tools.stop_before_rebuild = Some(false);
    let (agent_dir, old_pid) = launch_standalone_game(&mut world, &project, &root);
    assert_eq!(code_reload(&mut world)["reloads"], 0);

    let old_game = serve_game_agent(
        &agent_dir,
        "old-token",
        vec![Ok(json!({ "slot": "code-reload", "bytes": 12 }))],
    );
    let queued = call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert_eq!(queued["queued"], true, "{queued:#}");
    assert_eq!(queued["state"], "running", "{queued:#}");

    // The new build's game starts once the old one is saved and stopped.
    assert!(
        world.resource::<Launcher>().wait_for(
            |s| s.pid.is_some_and(|pid| pid != old_pid) || !s.state.is_active(),
            HANG_GUARD
        ),
        "the new game never started"
    );
    let saved = old_game.join().expect("old game");
    assert_eq!(
        saved,
        vec![("save.save".to_owned(), json!({ "slot": "code-reload" }))]
    );
    let new_game = serve_game_agent(
        &agent_dir,
        "new-token",
        vec![
            Ok(json!({ "slot": "code-reload", "loaded": true })),
            Ok(json!({ "slot": "code-reload", "deleted": true })),
        ],
    );
    assert!(wait_reload(&world, |r| r.reloads == 1), "the reload never ended");
    let restored = new_game.join().expect("new game");
    assert_eq!(
        restored,
        vec![
            ("save.load".to_owned(), json!({ "slot": "code-reload" })),
            ("save.delete".to_owned(), json!({ "slot": "code-reload" })),
        ]
    );

    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    let reload = &state["code_reload"];
    assert_eq!(reload["phase"], "idle", "{state:#}");
    assert_eq!(reload["reloads"], 1, "{state:#}");
    assert_eq!(reload["failed"], 0, "{state:#}");
    assert_eq!(reload["carried"], true, "{state:#}");
    assert!(reload["ms"].is_u64(), "{state:#}");
    assert_eq!(reload["error"], Value::Null, "{state:#}");
    let new_pid = ready_game_pid(&world, &root);
    assert_eq!(state["pid"], new_pid, "{state:#}");
    assert!(!alive(old_pid), "the old game {old_pid} still runs");
    assert!(alive(new_pid), "the new game {new_pid} is not running");
    // Built while the old game ran, then the new game started.
    assert_eq!(
        order(&root),
        vec![
            "cargo game-gone".to_owned(),
            format!("start {old_pid}"),
            "cargo game-running".to_owned(),
            format!("start {new_pid}"),
        ]
    );
    assert!(tail_has(&state, "code reload 1:"), "{state:#}");

    assert!(regia_editor::launch::stop(&mut world));
    assert!(!alive(new_pid));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A failed restore keeps the new game running and the saved slot intact, but reports the reload
/// failure instead of counting it as a successful reload.
#[test]
fn code_reload_restore_failure_is_reported_without_stopping_the_new_game() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload-restore-fail");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);
    world.resource_mut::<Launcher>().tools.stop_before_rebuild = Some(false);
    let (agent_dir, old_pid) = launch_standalone_game(&mut world, &project, &root);
    let old_game = serve_game_agent(
        &agent_dir,
        "old-token",
        vec![Ok(json!({ "slot": "code-reload", "bytes": 12 }))],
    );
    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert!(world.resource::<Launcher>().wait_for(
        |s| s.pid.is_some_and(|pid| pid != old_pid) || !s.state.is_active(),
        HANG_GUARD,
    ));
    assert_eq!(old_game.join().expect("old game").len(), 1);
    let new_game = serve_game_agent(
        &agent_dir,
        "new-token",
        vec![Err("saved state is incompatible".to_owned())],
    );
    assert!(wait_reload(&world, |r| r.failed + r.reloads == 1));
    assert_eq!(
        new_game.join().expect("new game"),
        vec![("save.load".to_owned(), json!({ "slot": "code-reload" }))],
        "a failed load must not delete the saved slot"
    );
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert_eq!(state["error"], Value::Null, "the launch stays healthy: {state:#}");
    let reload = &state["code_reload"];
    assert_eq!(reload["carried"], false, "{state:#}");
    assert_eq!(reload["reloads"], 0, "{state:#}");
    assert_eq!(reload["failed"], 1, "{state:#}");
    assert!(
        reload["error"]
            .as_str()
            .is_some_and(|error| error.contains("saved state is incompatible")),
        "{state:#}"
    );
    let new_pid = u32::try_from(state["pid"].as_u64().expect("new process pid")).expect("u32 pid");
    assert_ne!(new_pid, old_pid);
    assert!(alive(new_pid));
    assert!(!alive(old_pid));
    assert!(regia_editor::launch::stop(&mut world));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A reload whose build fails keeps the old game running untouched (nothing reaches its agent) and
/// says why; a game without the agent restarts without its state (`carried: false`). Without a
/// running launch the method answers `launch_reload_not_running`.
#[test]
fn code_reload_build_failure_keeps_the_old_game_and_a_game_without_agent_restarts_uncarried() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload-fail");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);
    world.resource_mut::<Launcher>().tools.stop_before_rebuild = Some(false);

    let err = call(&mut world, "editor.launch_reload_code", json!({})).expect_err("nothing runs");
    assert_eq!(code(&err), "launch_reload_not_running", "{err:?}");

    let (_agent_dir, old_pid) = launch_standalone_game(&mut world, &project, &root);
    std::fs::write(root.join("cargo-fail"), b"").expect("cargo-fail");
    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert!(
        wait_reload(&world, |r| r.failed == 1),
        "the failed reload never ended"
    );
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert_eq!(state["pid"], old_pid, "{state:#}");
    assert!(alive(old_pid), "the old game must keep running");
    let reload = &state["code_reload"];
    assert_eq!(reload["reloads"], 0, "{state:#}");
    assert_eq!(reload["carried"], Value::Null, "{state:#}");
    assert!(
        reload["error"]
            .as_str()
            .is_some_and(|e| e.contains("cargo build failed")),
        "{state:#}"
    );
    assert!(tail_has(&state, "could not compile"), "{state:#}");
    assert_eq!(
        state["error"],
        Value::Null,
        "the launch itself did not fail: {state:#}"
    );

    // The fixed build: the game has no agent endpoint, so it restarts without its state.
    std::fs::remove_file(root.join("cargo-fail")).expect("fixed");
    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert!(wait_reload(&world, |r| r.reloads == 1), "the reload never ended");
    let state = status(&mut world);
    let reload = &state["code_reload"];
    assert_eq!(reload["carried"], false, "{state:#}");
    assert_eq!(reload["failed"], 1, "{state:#}");
    assert_eq!(reload["error"], Value::Null, "{state:#}");
    let new_pid = ready_game_pid(&world, &root);
    assert_ne!(new_pid, old_pid);
    assert_eq!(state["pid"], new_pid, "{state:#}");
    assert!(!alive(old_pid));

    assert!(regia_editor::launch::stop(&mut world));
    let err = call(&mut world, "editor.launch_reload_code", json!({})).expect_err("stopped");
    assert_eq!(code(&err), "launch_reload_not_running", "{err:?}");
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Windows order (`stop_before_rebuild`, a running executable cannot be overwritten there): save,
/// stop, then build; a failed build restarts the previous binary so the session goes on.
#[test]
fn code_reload_stop_before_rebuild_restarts_the_previous_binary_when_the_build_fails() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload-win");
    let project = project(&root);
    let bin = fakes(&root, "", false);
    let mut world = editor_world(&project, &bin);
    world.resource_mut::<Launcher>().tools.stop_before_rebuild = Some(true);
    let (agent_dir, first_pid) = launch_standalone_game(&mut world, &project, &root);

    let old_game = serve_game_agent(
        &agent_dir,
        "old-token",
        vec![Ok(json!({ "slot": "code-reload", "bytes": 3 }))],
    );
    std::fs::write(root.join("cargo-fail"), b"").expect("cargo-fail");
    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    // The previous binary restarts after the failed build and gets its state back.
    assert!(
        world.resource::<Launcher>().wait_for(
            |s| s.pid.is_some_and(|pid| pid != first_pid) || !s.state.is_active(),
            HANG_GUARD
        ),
        "the previous binary never restarted"
    );
    assert_eq!(
        old_game.join().expect("old game"),
        vec![("save.save".to_owned(), json!({ "slot": "code-reload" }))]
    );
    let restarted = serve_game_agent(
        &agent_dir,
        "restart-token",
        vec![
            Ok(json!({ "slot": "code-reload", "loaded": true })),
            Ok(json!({ "slot": "code-reload", "deleted": true })),
        ],
    );
    assert!(
        wait_reload(&world, |r| r.failed == 1),
        "the failed reload never ended"
    );
    assert_eq!(restarted.join().expect("restarted game").len(), 2);
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    let reload = &state["code_reload"];
    assert_eq!(reload["reloads"], 0, "{state:#}");
    assert_eq!(reload["carried"], true, "{state:#}");
    assert!(
        reload["error"]
            .as_str()
            .is_some_and(|e| e.contains("cargo build failed")),
        "{state:#}"
    );
    let second_pid = ready_game_pid(&world, &root);
    assert!(alive(second_pid));
    assert!(!alive(first_pid));
    assert_eq!(
        order(&root),
        vec![
            "cargo game-gone".to_owned(),
            format!("start {first_pid}"),
            "cargo game-gone".to_owned(),
            format!("start {second_pid}"),
        ],
        "save and stop come before the build"
    );

    assert!(regia_editor::launch::stop(&mut world));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Android (spec 20 § 7 step 4): the reload packages the new APK while the app runs, force-stops
/// the app, installs over it and starts it again with the launch's agent transport, and logcat
/// follows the new app.
#[test]
fn code_reload_on_android_repackages_reinstalls_and_restarts_the_app() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload-android");
    let project = project(&root);
    let bin = fakes(
        &root,
        "FAKE123\tdevice product:fake model:Fake_Phone device:fake transport_id:1",
        false,
    );
    let mut world = editor_world(&project, &bin);
    call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    assert!(
        wait_line(&world, "fake logcat line two"),
        "the launch ended early"
    );
    let first_logcat = read_pid(&root.join("logcat.pid"));
    let before = argv(&root).len();

    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert!(wait_reload(&world, |r| r.reloads == 1), "the reload never ended");
    // The new logcat child is spawned before the reload ends but writes its argv line and pid file
    // on its own; its first output line (written after both) wakes the launcher's waiters.
    let relogged = || {
        argv(&root)[before..].iter().any(|c| c.contains("logcat --pid"))
            && std::fs::read_to_string(root.join("logcat.pid"))
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
                .is_some_and(|pid| pid != first_logcat)
    };
    assert!(
        world
            .resource::<Launcher>()
            .wait_for(|s| relogged() || !s.state.is_active(), HANG_GUARD),
        "the new logcat never started"
    );
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert_eq!(
        state["code_reload"]["carried"], false,
        "no agent answered: {state:#}"
    );
    assert!(
        state["agent"].is_string(),
        "the transport is open again: {state:#}"
    );
    let calls: Vec<String> = argv(&root)[before..].to_vec();
    let at = |needle: &str| {
        calls
            .iter()
            .position(|c| c.contains(needle))
            .unwrap_or_else(|| panic!("{needle} in {calls:#?}"))
    };
    let package = at("regia package --platform android");
    let force_stop = at("shell am force-stop dev.regia.launchtest");
    let install = at("install -r");
    let start = at("shell am start -n dev.regia.launchtest/.RegiaActivity");
    let logcat = calls
        .iter()
        .rposition(|c| c.contains("logcat --pid"))
        .unwrap_or_else(|| panic!("logcat in {calls:#?}"));
    assert!(
        package < force_stop && force_stop < install && install < start && start < logcat,
        "{calls:#?}"
    );
    let second_logcat = read_pid(&root.join("logcat.pid"));
    assert_ne!(second_logcat, first_logcat);
    assert!(!alive(first_logcat), "the old logcat still runs");

    assert!(regia_editor::launch::stop(&mut world));
    assert!(!alive(second_logcat));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Android reload uses the launch's agent transport to save before restarting and restore and
/// delete the slot after restarting, reporting that the state was carried.
#[test]
fn code_reload_on_android_carries_state_through_the_launch_transport() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload-android-state");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = std::sync::Arc::clone(&calls);
    world.resource_mut::<Launcher>().push_connector = Some(std::sync::Arc::new(move |dir: &Path| {
        Ok(
            Box::new(Recorder(std::sync::Arc::clone(&record), dir.to_path_buf()))
                as Box<dyn regia_editor::launch::PushTransport>,
        )
    }));
    call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    assert!(wait_line(&world, "fake logcat line two"));
    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert!(wait_reload(&world, |r| r.reloads + r.failed == 1));
    let state = status(&mut world);
    assert_eq!(state["state"], "running", "{state:#}");
    assert_eq!(state["code_reload"]["carried"], true, "{state:#}");
    assert_eq!(state["code_reload"]["reloads"], 1, "{state:#}");
    assert_eq!(state["code_reload"]["failed"], 0, "{state:#}");
    assert_eq!(state["code_reload"]["error"], Value::Null, "{state:#}");
    let seen = calls.lock().expect("calls").clone();
    assert_eq!(seen.len(), 3, "{seen:#?}");
    for ((dir, method, params), expected) in seen.iter().zip(["save.save", "save.load", "save.delete"]) {
        assert_eq!(method, expected);
        assert_eq!(params, &json!({ "slot": "code-reload" }));
        assert_eq!(dir, &seen[0].0, "one launch transport across the restart");
    }
    assert!(regia_editor::launch::stop(&mut world));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// A failed reinstall ends the launch and records the failure in the reload counters as well as
/// the launch error; the old logcat child is reaped.
#[test]
fn code_reload_android_install_failure_is_counted_and_reported() {
    let root = regia_test_utils::unique_temp_dir("launch-code-reload-install-fail");
    let project = project(&root);
    let bin = fakes(&root, "A device", false);
    let mut world = editor_world(&project, &bin);
    world.resource_mut::<Launcher>().push_connector = Some(std::sync::Arc::new(|_: &Path| {
        Err("no save transport in the reinstall-failure fixture".to_owned())
    }));
    call(&mut world, "editor.launch", json!({ "target": "android" })).expect("launch");
    assert!(wait_line(&world, "fake logcat line two"));
    let old_logcat = read_pid(&root.join("logcat.pid"));
    std::fs::write(root.join("install-fail"), b"").expect("fail the next install");
    call(&mut world, "editor.launch_reload_code", json!({})).expect("reload_code");
    assert!(world.resource::<Launcher>().wait_for(
        |status| {
            status.state == regia_editor::launch::LaunchState::Failed
                && status.code_reload.phase == regia_editor::launch::CodeReloadPhase::Idle
        },
        HANG_GUARD,
    ));
    let state = status(&mut world);
    assert_eq!(state["error"]["code"], "launch_install_failed", "{state:#}");
    assert_eq!(state["code_reload"]["reloads"], 0, "{state:#}");
    assert_eq!(state["code_reload"]["failed"], 1, "{state:#}");
    assert_eq!(
        state["code_reload"]["error"], state["error"]["message"],
        "{state:#}"
    );
    assert!(!alive(old_logcat));
    drop(world);
    std::fs::remove_dir_all(root).expect("cleanup");
}
