// SPDX-License-Identifier: MPL-2.0
//! Deterministic acceptance checks for offline tools (ADR-12145).
use anyhow::Result;
use regia_cli::{
    key_track::PreparedTrack,
    play_physical::{self, PhysicalHost, PlayPose, Steering},
};

#[derive(Default)]
struct Host {
    events: Vec<String>,
    logs: Vec<String>,
    tick: usize,
    fail_wait_at: Option<usize>,
}
impl PhysicalHost for Host {
    fn key(&mut self, k: &str, down: bool) -> Result<()> {
        self.events.push(format!("key {k} {down}"));
        Ok(())
    }
    fn pointer(&mut self, x: i32, y: i32) -> Result<()> {
        self.events.push(format!("pointer {x} {y}"));
        Ok(())
    }
    fn scroll(&mut self, y: i32) -> Result<()> {
        self.events.push(format!("scroll {y}"));
        Ok(())
    }
    fn click(&mut self, button: &str) -> Result<()> {
        self.events.push(format!("click {button}"));
        Ok(())
    }
    fn wait(&mut self, _ms: u64) -> Result<()> {
        self.tick += 1;
        if self.fail_wait_at == Some(self.tick) {
            anyhow::bail!("transport")
        };
        Ok(())
    }
    fn log(&mut self) -> Result<String> {
        Ok(self
            .logs
            .get(self.tick.min(self.logs.len().saturating_sub(1)))
            .cloned()
            .unwrap_or_default())
    }
    fn screenshot(&mut self, i: usize) -> Result<()> {
        self.events.push(format!("capture {i}"));
        Ok(())
    }
}
#[test]
fn track_sends_real_pointer_wheel_and_releases_held_keys_on_failure() {
    let track=PreparedTrack::parse(r#"(format_version:1,steps:[Press(target:"key:KeyW"),Mouse(dx:17,dy:-2,millis:1),Wheel(notches:-2),Expect(pattern:"ready",within_millis:0)])"#).expect("track");
    let mut h = Host::default();
    assert!(play_physical::run_track(&mut h, &track, 1000).is_err());
    assert_eq!(
        h.events,
        ["key w true", "pointer 17 -2", "scroll 30", "key w false"]
    );
}
#[test]
fn repeated_expects_require_distinct_complete_lines() {
    let track=PreparedTrack::parse(r#"(format_version:1,steps:[Expect(pattern:"ready",within_millis:0),Expect(pattern:"ready",within_millis:25)])"#).expect("track");
    let mut h = Host {
        logs: vec!["ready\nready".into(), "ready\nready\n".into()],
        ..Host::default()
    };
    assert_eq!(
        play_physical::run_track(&mut h, &track, 100).expect("two lines"),
        2
    );
    assert_eq!(h.tick, 1);
}
#[test]
fn steer_wraps_yaw_and_refuses_bad_input() {
    let pose = PlayPose {
        x: 0.,
        z: 0.,
        yaw: std::f64::consts::TAU,
    };
    assert_eq!(
        play_physical::steer(pose, [0., -10.], 0.5, 0.01).expect("forward"),
        Steering::Forward
    );
    assert_eq!(
        play_physical::steer(pose, [0., 0.], 0.5, 0.01).expect("arrive"),
        Steering::Arrived
    );
    assert!(matches!(play_physical::steer(pose,[10.,0.],0.5,0.01).expect("turn"),Steering::Turn(n) if n<0));
    assert!(matches!(
        play_physical::steer(pose, [0., 10.], 0.5, 0.01).expect("behind"),
        Steering::Turn(_)
    ));
    assert!(
        matches!(play_physical::steer(pose,[10.,0.],0.5,-0.01).expect("signed sensitivity"),Steering::Turn(n) if n>0)
    );
    assert!(play_physical::steer(pose, [f64::NAN, 0.], 0.5, 0.01).is_err());
    assert!(play_physical::key_name("-P evil").is_err());
}
#[test]
fn walk_uses_fresh_pose_and_releases_on_transport_failure() {
    let start = "{\"play_pose\":{\"x\":0,\"z\":0,\"yaw\":0}}\n";
    let arrived = format!("{start}{{\"play_pose\":{{\"x\":0,\"z\":-10,\"yaw\":0}}}}\n");
    let mut h = Host {
        logs: vec![String::new(), start.into(), arrived],
        ..Host::default()
    };
    assert_eq!(
        play_physical::walk_to(&mut h, [0., -10.], 0.5, 0.01, 10, 3).expect("walk"),
        2
    );
    assert_eq!(h.events, ["key w true", "key w false"]);
    let mut h = Host {
        logs: vec![String::new(), start.into()],
        fail_wait_at: Some(2),
        ..Host::default()
    };
    assert!(play_physical::walk_to(&mut h, [0., -10.], 0.5, 0.01, 10, 3).is_err());
    assert_eq!(h.events, ["key w true", "key w false"]);
    assert!(play_physical::latest_pose("{\"play_pose\":{\"x\":0,\"z\":0,\"yaw\":0}}").is_none());
}
#[test]
fn stale_pose_cannot_drive_unbounded_movement() {
    let mut h = Host {
        logs: vec![
            String::new(),
            "{\"play_pose\":{\"x\":0,\"z\":0,\"yaw\":0}}\n".into(),
        ],
        ..Host::default()
    };
    assert!(play_physical::walk_to(&mut h, [0., -10.], 0.5, 0.01, 10, 3).is_err());
    assert_eq!(h.events, ["key w true", "key w false"]);
    assert_eq!(h.tick, 3);
}

#[test]
fn until_ignores_historical_matches_and_releases_on_timeout() {
    let mut h = Host {
        logs: vec![
            "done\n".into(),
            "done\nnot-yet\n".into(),
            "done\nnot-yet\ndone\n".into(),
        ],
        ..Host::default()
    };
    assert_eq!(
        play_physical::until(&mut h, &regex::Regex::new("^done").expect("regex"), "w", 10, 3).expect("fresh"),
        2
    );
    assert_eq!(h.events, ["key w true", "key w false"]);
    let mut h = Host {
        logs: vec!["done\n".into()],
        ..Host::default()
    };
    assert!(play_physical::until(&mut h, &regex::Regex::new("done").expect("regex"), "w", 10, 2).is_err());
    assert_eq!(h.events, ["key w true", "key w false"]);
}

#[test]
fn physical_cli_exposes_feedback_options_and_geometry_fix_requires_output() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["play-gate", "physical", "--help"])
        .output()
        .expect("help");
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for option in ["--until", "--walkto", "--radians-per-pixel", "--max-millis"] {
        assert!(help.contains(option), "{option}");
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["assets", "lint-geometry", "missing.glb", "--drop-coincident"])
        .output()
        .expect("parse");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--output"));
}

#[test]
fn geometry_fix_cli_writes_a_new_document_and_leaves_source_unchanged() {
    let dir = regia_test_utils::unique_temp_dir("geometry-fix-cli");
    let source = dir.join("source.glb");
    let out = dir.join("fixed.gltf");
    let bytes = regia_asset_pipeline::content_scale::generate::geometry_glb(2, 1, false);
    std::fs::write(&source, &bytes).expect("source");
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["assets", "lint-geometry"])
        .arg("source.glb")
        .arg("--project")
        .arg(&dir)
        .args(["--drop-coincident", "--output"])
        .arg("fixed.gltf")
        .arg("--json")
        .output()
        .expect("repair");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).expect("JSON");
    assert_eq!(report["dropped_triangles"], 1);
    assert!(out.is_file());
    assert_eq!(std::fs::read(source).expect("unchanged"), bytes);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn pointer_button_taps_emit_clicks_and_invalid_buttons_are_refused() {
    let track=PreparedTrack::parse(r#"(format_version:1,steps:[Tap(target:"mouse:Left",millis:1),TapN(target:"mouse:Right",count:2,gap_millis:200)])"#).expect("track");
    let mut host = Host::default();
    play_physical::run_track(&mut host, &track, 1000).expect("clicks");
    assert_eq!(
        host.events,
        ["click left", "click right", "click right", "capture 0"]
    );
    assert!(play_physical::mouse_button("wheel;bad").is_err());
}

#[test]
fn a_historical_arrival_pose_cannot_pass_a_new_walk_phase() {
    let mut host = Host {
        logs: vec!["{\"play_pose\":{\"x\":0,\"z\":10,\"yaw\":0}}\n".into()],
        ..Host::default()
    };
    assert!(play_physical::walk_to(&mut host, [0., 10.], 0.5, 0.01, 10, 2).is_err());
    assert!(host.events.is_empty());
}

#[test]
fn named_keys_resolve_to_fixed_evdev_codes() {
    for (name, code) in [
        ("key:KeyW", 17),
        ("a", 30),
        ("s", 31),
        ("d", 32),
        ("Escape", 1),
        ("Space", 57),
        ("ArrowLeft", 105),
        ("F12", 88),
        ("evdev_97", 97),
    ] {
        assert_eq!(play_physical::evdev_code(name).expect("code"), code);
    }
    assert!(play_physical::evdev_code("evdev_256").is_err());
    assert!(play_physical::evdev_code("input.confirm").is_err());
}
