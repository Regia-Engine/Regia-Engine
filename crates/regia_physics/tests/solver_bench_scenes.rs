// SPDX-License-Identifier: MPL-2.0
//! Checks of the physics v2 baseline bench (ADR-14148): the metric helpers on synthetic data
//! with known answers, and every scene built and stepped for a few fixed steps so the counts,
//! the metrics and the report fields the bench prints are the ones described. No timing is
//! asserted: the step times are only checked to be recorded.

#[path = "../benches/solver_baseline/metrics.rs"]
mod metrics;
#[path = "../benches/solver_baseline/rapier_column.rs"]
mod rapier_column;
#[path = "../benches/solver_baseline/scenes.rs"]
mod scenes;

use std::time::Duration;

use metrics::{
    CollapseWatch, HOST_PROBE_TIMEOUT, HostLoad, JitterWindow, Percentiles, SwingTwistLimits, command_output,
    decode_output, joint_axis_angles, joint_frame_rotation, limit_excess, swing_twist_basis,
};
use regia_core::math::{Quat, Vec3};
use scenes::{
    COLLAPSE_THRESHOLD_M, FELL_THROUGH_Y, IMPACT_REACH_M, IMPACT_SPEED, IMPACT_WALL_HALF, JointError,
    LOT_CARS, MIXED_COUNTS, MIXED_RAYS, PILE_SETTLE_STEPS, PROJECTILE_ANGLES_DEG, PROJECTILE_RADIUS,
    PROJECTILE_SPEED, PROJECTILES, PYRAMID_ROWS, STEP_HZ, Scene, SceneReport, WALL_HALF_THICKNESS,
    count_at_wall, count_fell_through, count_off_plate, count_tunneled, json_number, lot_input,
    mover_position, pile_window_from,
};

fn metric(report: &SceneReport, key: &str) -> f64 {
    report
        .metric(key)
        .unwrap_or_else(|| panic!("{} records {key}", report.scene.name()))
}

/// Timing samples exist, one per measured step, each from an update that ran exactly one fixed
/// step; their values are not checked. No tracked body blew up.
fn assert_timed(report: &SceneReport, steps: u64) {
    assert!(report.is_valid(), "{report:?}");
    assert_eq!(report.steps, steps, "{}", report.scene.name());
    assert_eq!(report.tick_ms.count as u64, steps);
    assert_eq!(report.rapier_ms.count as u64, steps);
    assert_eq!(metric(report, "multi_step_updates"), 0.0, "{report:?}");
    assert_eq!(metric(report, "nonfinite"), 0.0, "{report:?}");
    let json = report.to_json();
    for key in [
        "\"scene\"",
        "\"tick_ms\"",
        "\"rapier_ms\"",
        "\"metrics\"",
        "\"p99\"",
    ] {
        assert!(json.contains(key), "{json}");
    }
}

#[test]
fn percentiles_use_the_nearest_rank() {
    let samples: Vec<f64> = (1..=100).map(f64::from).collect();
    let p = Percentiles::from_samples(&samples);
    assert_eq!(p.count, 100);
    assert_eq!(p.p50, 50.0);
    assert_eq!(p.p99, 99.0);
    assert_eq!(p.max, 100.0);
    assert!((p.mean - 50.5).abs() < 1e-12);
    // Order does not matter, non-finite samples are dropped, one sample is every percentile.
    let p = Percentiles::from_samples(&[3.0, f64::NAN, 1.0, 2.0, f64::INFINITY]);
    assert_eq!((p.count, p.p50, p.p99, p.max), (3, 2.0, 3.0, 3.0));
    assert_eq!(Percentiles::from_samples(&[]), Percentiles::default());
    assert!(
        Percentiles::from_samples(&[7.0])
            .to_json()
            .contains("\"p99\": 7.000000")
    );
}

#[test]
fn jitter_window_keeps_each_body_worst_displacement() {
    let start = [Vec3::ZERO, Vec3::new(5.0, 0.0, 0.0)];
    let mut window = JitterWindow::default();
    assert!(!window.is_open());
    window = JitterWindow::open(&start);
    assert!(window.is_open());
    window.record(&[Vec3::new(0.0, 0.002, 0.0), Vec3::new(5.0, 0.0, 0.0)]);
    window.record(&[Vec3::new(0.0, 0.001, 0.0), Vec3::new(5.0, 0.0, 0.0005)]);
    let mm = window.summary_mm().expect("the window is open");
    assert_eq!(mm.count, 2);
    assert_eq!(window.steps(), 2);
    assert_eq!(window.nonfinite(), 0);
    // Body 0 moved 2 mm at worst (not its last 1 mm), body 1 0.5 mm.
    assert!((mm.max - 2.0).abs() < 1e-3, "{mm:?}");
    assert!((mm.p50 - 0.5).abs() < 1e-3, "{mm:?}");

    // A body that blows up is counted as such and left out of the summary; it does not read as
    // a body that stayed still. Recovering to a finite position later does not clear it.
    let mut window = JitterWindow::open(&start);
    window.record(&[Vec3::new(f32::NAN, 0.0, 0.0), Vec3::new(5.0, 0.003, 0.0)]);
    window.record(&[Vec3::ZERO, Vec3::new(5.0, 0.0, 0.0)]);
    assert_eq!(window.nonfinite(), 1);
    let mm = window.summary_mm().expect("the window is open");
    assert_eq!(mm.count, 1, "{mm:?}");
    assert!((mm.max - 3.0).abs() < 1e-3, "{mm:?}");
    let window = JitterWindow::open(&[Vec3::splat(f32::INFINITY)]);
    assert_eq!(window.nonfinite(), 1);
    assert_eq!(
        metrics::count_nonfinite(&[
            Vec3::ZERO,
            Vec3::new(0.0, f32::NAN, 0.0),
            Vec3::splat(f32::NEG_INFINITY)
        ]),
        2
    );

    // A window never opened has measured nothing.
    assert_eq!(JitterWindow::default().summary_mm(), None);
}

#[test]
fn collapse_watch_reports_the_first_step_past_the_threshold() {
    let start = [Vec3::ZERO, Vec3::Y];
    let mut watch = CollapseWatch::new(&start, 0.25);
    watch.record(0, &[Vec3::new(0.1, 0.0, 0.0), Vec3::Y]);
    assert_eq!(watch.collapsed_at(), None);
    watch.record(1, &[Vec3::ZERO, Vec3::new(0.0, 1.3, 0.0)]);
    watch.record(2, &[Vec3::new(9.0, 0.0, 0.0), Vec3::Y]);
    assert_eq!(watch.collapsed_at(), Some(1));
    // A NaN position counts as collapsed: the body left the stack.
    let mut watch = CollapseWatch::new(&start, 0.25);
    watch.record(4, &[Vec3::splat(f32::NAN), Vec3::Y]);
    assert_eq!(watch.collapsed_at(), Some(4));
}

#[test]
fn joint_angles_and_limit_excess_match_single_axis_rotations() {
    let limits = SwingTwistLimits {
        twist: (-0.5, 0.5),
        bend: (0.0, 2.0),
        side: (-0.2, 0.2),
    };
    let (twist, bend, side) = joint_axis_angles(Quat::from_rotation_x(0.3));
    assert!((twist - 0.3).abs() < 1e-5 && bend.abs() < 1e-6 && side.abs() < 1e-6);
    let (_, bend, _) = joint_axis_angles(Quat::from_rotation_y(-1.2));
    assert!((bend + 1.2).abs() < 1e-5);
    // The quaternion sign does not change the angle.
    let (_, _, side) = joint_axis_angles(-Quat::from_rotation_z(0.4));
    assert!((side - 0.4).abs() < 1e-5);
    assert_eq!(limit_excess(Quat::IDENTITY, &limits), 0.0);
    assert!((limit_excess(Quat::from_rotation_y(-0.1), &limits) - 0.1).abs() < 1e-5);
    assert!((limit_excess(Quat::from_rotation_z(0.5), &limits) - 0.3).abs() < 1e-5);
    assert!((limit_excess(Quat::from_rotation_x(-0.9), &limits) - 0.4).abs() < 1e-5);

    // Past the antipode of the range's middle the excess is measured to the nearer limit, as
    // the solver's limit row sees it. An elbow bending over (0°, 137.5°) has its middle at 68.75°
    // and its antipode at -111.25°: -179.99° and +179.99° are both 42.5° past the upper limit,
    // and -119.25° is 103.24° past it (not 179.99° and 119.25° below the lower limit).
    let elbow = SwingTwistLimits {
        twist: (-0.5, 0.5),
        bend: (0.0, 2.4),
        side: (-0.2, 0.2),
    };
    let excess_deg =
        |bend_deg: f32| limit_excess(Quat::from_rotation_y(bend_deg.to_radians()), &elbow).to_degrees();
    for (bend_deg, want_deg) in [
        (-179.99, 42.50),
        (179.99, 42.48),
        (-119.25, 103.24),
        (-30.0, 30.0),
        (150.0, 12.49),
    ] {
        let got = excess_deg(bend_deg);
        assert!(
            (got - want_deg).abs() < 0.02,
            "bend {bend_deg}°: excess {got}°, want {want_deg}°"
        );
    }
    // Every reading lies within half a turn of the range.
    for step in -180..=180 {
        let got = excess_deg(step as f32);
        assert!(
            got <= 180.0 - 2.4f32.to_degrees() / 2.0 + 1e-3,
            "bend {step}°: {got}°"
        );
    }
    // Directly on the range's middle and ends there is no excess; a range of a full turn or
    // more is unconstrained.
    assert_eq!(metrics::range_excess(1.2, (0.0, 2.4)), 0.0);
    assert!(metrics::range_excess(2.4, (0.0, 2.4)) < 1e-6);
    assert_eq!(metrics::range_excess(3.0, (-3.2, 3.2)), 0.0);
}

#[test]
fn nonfinite_joint_angles_read_nan_and_are_counted() {
    let limits = SwingTwistLimits {
        twist: (-0.5, 0.5),
        bend: (0.0, 2.4),
        side: (-0.2, 0.2),
    };
    // A NaN offset (a joint rotation with a NaN component) is not a joint inside its limits:
    // `f32::max` keeps its other operand, so without the check the excess would read 0.
    assert!(metrics::range_excess(f32::NAN, limits.bend).is_nan());
    assert!(metrics::range_excess(f32::INFINITY, limits.bend).is_nan());
    assert!(metrics::range_excess(f32::NEG_INFINITY, limits.bend).is_nan());
    assert!(metrics::range_excess(0.5, (f32::NAN, 2.4)).is_nan());
    // The largest of the three readings does not drop the NaN one.
    let nan_twist = Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0);
    let nan_side = Quat::from_xyzw(0.0, 0.0, f32::NAN, 1.0);
    assert!(limit_excess(nan_twist, &limits).is_nan());
    assert!(limit_excess(nan_side, &limits).is_nan());
    let nan_frame = joint_frame_rotation(nan_twist, Quat::IDENTITY, Quat::IDENTITY, Quat::IDENTITY);
    assert!(limit_excess(nan_frame, &limits).is_nan());
    // Finite readings are unchanged. (At rest the bend range, which is not centered on zero,
    // wraps through `rem_euclid` and keeps a residue of about 1e-5°.)
    assert!(limit_excess(Quat::IDENTITY, &limits) < 1e-3);
    assert!((limit_excess(Quat::from_rotation_y(-0.1), &limits) - 0.1).abs() < 1e-5);

    // A run counts such readings instead of summarizing them away, and keeps the gap: a NaN gap
    // on the last step is still a joint apart.
    let nan_excess = f64::from(limit_excess(nan_twist, &limits)).to_degrees();
    assert!(nan_excess.is_nan());
    let mut error = JointError::default();
    assert_eq!(error.nonfinite_angles(), 0);
    error.push(nan_excess, 0.25, 0, 2);
    error.push(nan_excess, f64::NAN, 1, 2);
    error.push(0.0, 0.5, 1, 2);
    assert_eq!(error.nonfinite_angles(), 2);
    let metrics = error.metrics();
    assert!(metrics.contains(&("nonfinite_angles", 2.0)), "{metrics:?}");
    assert!(metrics.contains(&("limit_err_max_deg", 0.0)), "{metrics:?}");
    assert!(metrics.contains(&("anchor_gap_max_mm", 0.5)), "{metrics:?}");
    assert!(metrics.contains(&("joints_apart_end", 1.0)), "{metrics:?}");
    // A finite reading alone counts nothing.
    let mut finite = JointError::default();
    finite.push(0.0, 0.5, 0, 1);
    assert_eq!(finite.nonfinite_angles(), 0);
}

#[test]
fn nonfinite_inputs_cannot_hide_behind_unconstrained_ranges_or_atan2() {
    use std::f32::consts::PI;
    for angle in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(metrics::range_excess(angle, (-PI, PI)).is_nan());
    }
    for range in [
        (0.0, f32::INFINITY),
        (f32::NEG_INFINITY, 0.0),
        (f32::NEG_INFINITY, f32::INFINITY),
        (f32::NAN, 0.0),
        (0.0, f32::NAN),
    ] {
        assert!(metrics::range_excess(0.0, range).is_nan(), "{range:?}");
    }
    let free = SwingTwistLimits {
        twist: (-PI, PI),
        bend: (-PI, PI),
        side: (-PI, PI),
    };
    let bounded = SwingTwistLimits {
        twist: (-0.5, 0.5),
        bend: (-0.5, 0.5),
        side: (-0.5, 0.5),
    };
    for component in 0..4 {
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut xyzw = [0.0, 0.0, 0.0, 1.0];
            xyzw[component] = value;
            let rotation = Quat::from_array(xyzw);
            for limits in [&free, &bounded] {
                assert!(limit_excess(rotation, limits).is_nan(), "{rotation:?}");
                let mut error = JointError::default();
                error.push(f64::from(limit_excess(rotation, limits)), 0.0, 0, 1);
                assert_eq!(error.nonfinite_angles(), 1);
            }
        }
    }
    assert_eq!(limit_excess(Quat::IDENTITY, &free), 0.0);
}

#[test]
fn nonfinite_joint_readings_fail_the_bench_validity_rule() {
    let mut error = JointError::default();
    error.push(f64::NAN, 0.0, 0, 1);
    error.push(f64::INFINITY, 0.0, 0, 1);
    let mut report = SceneReport {
        scene: Scene::RagdollPile100,
        bodies: 1,
        joints: 1,
        steps: 1,
        tick_ms: Percentiles::default(),
        rapier_ms: Percentiles::default(),
        metrics: error.metrics(),
    };
    // A finite position cannot hide a non-finite joint reading, even without the folded count.
    report
        .metrics
        .extend([("nonfinite", 0.0), ("multi_step_updates", 0.0)]);
    assert!(!report.is_valid());
    for key in ["nonfinite", "nonfinite_angles", "multi_step_updates"] {
        for value in [1.0, f64::NAN, f64::INFINITY] {
            report.metrics = vec![(key, value)];
            assert!(!report.is_valid(), "{key}={value}");
        }
    }
    report.metrics = vec![
        ("nonfinite", 0.0),
        ("nonfinite_angles", 0.0),
        ("multi_step_updates", 0.0),
    ];
    assert!(report.is_valid());
}

#[test]
fn joint_frame_rotation_is_the_bend_about_the_basis_y_axis() {
    // A knee-like joint: twist along −Y, bend axis −Y × +Z = −X.
    let basis = swing_twist_basis(Vec3::NEG_Y, Vec3::NEG_Y.cross(Vec3::Z));
    assert!((basis * Vec3::X - Vec3::NEG_Y).length() < 1e-5);
    assert!((basis * Vec3::Y - Vec3::NEG_X).length() < 1e-5);
    let parent = Quat::from_rotation_y(0.8);
    assert!(joint_frame_rotation(parent, parent, Quat::IDENTITY, basis).angle_between(Quat::IDENTITY) < 1e-4);
    // The child turned 0.6 rad about the bend axis (world −X under the shared parent rotation).
    let child = parent * Quat::from_axis_angle(Vec3::NEG_X, 0.6);
    let (twist, bend, side) = joint_axis_angles(joint_frame_rotation(child, parent, Quat::IDENTITY, basis));
    assert!((bend - 0.6).abs() < 1e-4, "{bend}");
    assert!(twist.abs() < 1e-4 && side.abs() < 1e-4);
}

#[test]
fn host_load_always_has_a_cpu_count() {
    let host = HostLoad::sample();
    assert!(host.logical_cpus >= 1);
    assert!(!host.cpu.is_empty());
    let json = host.to_json();
    assert!(
        json.contains("\"logical_cpus\"") && json.contains("\"load1\"") && json.contains("\"busy_pct\""),
        "{json}"
    );
    // Every host the bench runs on names its CPU and how busy it was: /proc on Linux, sysctl
    // on FreeBSD and macOS, PowerShell on Windows.
    if cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "macos"
    )) {
        assert!(host.load1.is_some(), "{host:?}");
    }
    // Arm Linux `/proc/cpuinfo` has no `model name` line, so only x86 Linux is checked.
    let names_its_cpu = cfg!(target_arch = "x86_64") || !cfg!(target_os = "linux");
    if names_its_cpu
        && cfg!(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "macos",
            windows
        ))
    {
        assert_ne!(host.cpu, "unknown", "{host:?}");
    }
}

/// A command line of this host that sleeps for `seconds`, the program first.
fn sleep_command(seconds: u64) -> Vec<String> {
    if cfg!(windows) {
        ["powershell", "-NoProfile", "-NonInteractive", "-Command"]
            .map(str::to_owned)
            .into_iter()
            .chain([format!("Start-Sleep -Seconds {seconds}")])
            .collect()
    } else {
        vec!["sleep".to_owned(), seconds.to_string()]
    }
}

#[test]
fn command_output_is_bounded_and_keeps_a_lossy_name() {
    // A program that exits in time is read; a failing exit status and a missing program are not.
    let (text, fail): (&[&str], &[&str]) = if cfg!(windows) {
        (&["cmd", "/C", "echo Intel(R) N150"], &["cmd", "/C", "exit 3"])
    } else {
        (&["sh", "-c", "printf 'Intel(R) N150'"], &["sh", "-c", "exit 3"])
    };
    let read = |cmd: &[&str], timeout: Duration| command_output(cmd[0], &cmd[1..], timeout);
    let output = read(text, HOST_PROBE_TIMEOUT).expect("a program that exits in time is read");
    assert!(output.contains("Intel(R) N150"), "{output:?}");
    assert!(read(fail, HOST_PROBE_TIMEOUT).is_none());
    assert!(read(&["regia-no-such-probe-program"], HOST_PROBE_TIMEOUT).is_none());

    // The sleeping program runs on this host, so the next check cannot pass because it is missing.
    let quick = sleep_command(0);
    let quick: Vec<&str> = quick.iter().map(String::as_str).collect();
    assert!(command_output(quick[0], &quick[1..], HOST_PROBE_TIMEOUT).is_some());
    // A child still running at the deadline reads as unknown; the caller is not held until it
    // exits.
    let slow = sleep_command(30);
    let slow: Vec<&str> = slow.iter().map(String::as_str).collect();
    let late = command_output(slow[0], &slow[1..], Duration::from_millis(300));
    assert!(late.is_none(), "{late:?}");

    // One ill-formed byte in a probe line is replaced, so the name and the busy percent survive it.
    assert_eq!(decode_output(b"AMD Ryzen \xFF 9"), "AMD Ryzen \u{FFFD} 9");
    let (name, busy) = metrics::parse_windows_probe(&decode_output(b"Intel(R) N150\xFF|37\r\n"));
    assert_eq!(name.as_deref(), Some("Intel(R) N150\u{FFFD}"));
    assert_eq!(busy, Some(37.0));
    if !cfg!(windows) {
        // The same through a real child.
        let line = read(
            &["sh", "-c", "printf 'Intel(R) N150\\377|37'"],
            HOST_PROBE_TIMEOUT,
        )
        .expect("the line is read");
        assert_eq!(
            metrics::parse_windows_probe(&line),
            (Some("Intel(R) N150\u{FFFD}".to_owned()), Some(37.0)),
            "{line:?}"
        );
    }
}

#[test]
fn command_output_reads_a_full_pipe_and_is_not_held_by_an_open_stream() {
    // A program that writes more than a pipe holds is read whole: the stream is drained while
    // the program runs, so the program never blocks on a full pipe.
    let big: &[&str] = if cfg!(windows) {
        &[
            "powershell",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Out.Write('x' * 300000)",
        ]
    } else {
        &["sh", "-c", "yes | head -c 300000"]
    };
    let output = command_output(big[0], &big[1..], Duration::from_secs(5)).expect("the output is read whole");
    assert_eq!(output.len(), 300_000, "{} bytes were read", output.len());
    if !cfg!(windows) {
        // The shared deadline includes output closure, so inherited stdout cannot extend the
        // probe after its direct child exits.
        let holds: &[&str] = &["sh", "-c", "sleep 30 &"];
        let late = command_output(holds[0], &holds[1..], Duration::from_secs(5));
        assert!(late.is_none(), "{late:?}");
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
#[ignore = "subprocess fixture for the host-probe cleanup test"]
fn host_probe_descendant_fixture() {
    let Ok(directory) = std::env::var("REGIA_HOST_PROBE_FIXTURE") else {
        return;
    };
    let directory = std::path::Path::new(&directory);
    regia_test_utils::write_atomic(&directory.join("ready"), b"ready").expect("publish readiness");
    // This is the stalled workload: natural completion must be distinguishable from cleanup.
    std::thread::sleep(Duration::from_secs(30));
    regia_test_utils::write_atomic(&directory.join("natural_exit"), b"finished")
        .expect("publish natural completion");
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn command_output_stops_descendants_on_timeout_and_failed_exit() {
    use regia_test_utils::TempDir;
    use std::process::{Command, Stdio};

    struct Descendant(u32);
    impl Drop for Descendant {
        fn drop(&mut self) {
            let _ = Command::new("sh")
                .args(["-c", "kill -KILL \"$1\"", "cleanup", &self.0.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    assert!(command_output("sleep", &["0"], HOST_PROBE_TIMEOUT).is_some());
    let dir = TempDir::new("host-probe-descendants");
    let executable = std::env::current_exe().expect("test executable");
    // The pid guard stops a surviving descendant even when a cleanup assertion fails.
    for ending in ["wait", "exit 0", "exit 3"] {
        let directory = dir.join(ending.replace(' ', "_"));
        std::fs::create_dir(&directory).expect("fixture directory");
        let pid_file = directory.join("pid");
        let script = format!(
            "REGIA_HOST_PROBE_FIXTURE=\"$2\" \"$1\" --exact host_probe_descendant_fixture --ignored --nocapture & \
             pid=$!; printf '%s' \"$pid\" > \"$3.tmp\"; mv \"$3.tmp\" \"$3\"; {ending}"
        );
        let result = command_output(
            "sh",
            &[
                "-c",
                &script,
                "probe",
                executable.to_str().expect("UTF-8 executable path"),
                directory.to_str().expect("UTF-8 temp path"),
                pid_file.to_str().expect("UTF-8 pid path"),
            ],
            Duration::from_secs(2),
        );
        let pid = std::fs::read_to_string(&pid_file).expect("the child published its descendant pid");
        let pid: u32 = pid.parse().expect("a process id");
        // Held while the process is inspected, so a failed inspection still ends it. A process
        // that is gone must not be signalled: its id may belong to another one by now.
        let cleanup = Descendant(pid);
        // A zombie has exited and no longer holds stdout; init owns its final reap.
        let live = regia_test_utils::process::process_running(pid);
        let _cleanup = if live {
            Some(cleanup)
        } else {
            std::mem::forget(cleanup);
            None
        };
        assert!(directory.join("ready").is_file(), "the descendant actually ran");
        assert!(result.is_none(), "{ending}: {result:?}");
        assert!(
            !directory.join("natural_exit").exists(),
            "{ending}: the descendant reached its natural exit"
        );
        assert!(
            !live,
            "{ending}: descendant {pid} still runs after the probe returned"
        );
    }
}

#[test]
fn host_sources_parse() {
    let cpuinfo =
        "processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD Ryzen 9 7950X 16-Core Processor\n";
    assert_eq!(
        metrics::parse_cpuinfo_model(cpuinfo).as_deref(),
        Some("AMD Ryzen 9 7950X 16-Core Processor")
    );
    assert_eq!(metrics::parse_cpuinfo_model("Processor\t: AArch64\n"), None);
    assert_eq!(metrics::parse_load1("0.52 0.58 0.59 1/389 12345\n"), Some(0.52));
    // macOS `sysctl -n vm.loadavg`.
    assert_eq!(metrics::parse_load1("{ 6.91 5.10 3.00 }\n"), Some(6.91));
    assert_eq!(metrics::parse_load1(""), None);
    // The Windows probe: name and busy percent, either of which may be missing.
    assert_eq!(
        metrics::parse_windows_probe("Intel(R) N150|37\r\n"),
        (Some("Intel(R) N150".to_owned()), Some(37.0))
    );
    assert_eq!(
        metrics::parse_windows_probe("Intel(R) N150|\r\n"),
        (Some("Intel(R) N150".to_owned()), None)
    );
    assert_eq!(metrics::parse_windows_probe(""), (None, None));
    let windows = HostLoad {
        cpu: "Intel(R) N150".to_owned(),
        logical_cpus: 4,
        load1: None,
        busy_pct: Some(37.0),
    };
    assert_eq!(windows.load_text(), "busy=37%");
    assert!(
        windows.to_json().contains("\"busy_pct\": 37"),
        "{}",
        windows.to_json()
    );
    assert_eq!(HostLoad::default().load_text(), "load1=n/a");
}

#[test]
fn scene_names_round_trip_and_steps_are_fixed() {
    for scene in Scene::ALL {
        assert_eq!(Scene::from_name(scene.name()), Some(scene));
        assert!(scene.default_steps() >= 120);
    }
    assert_eq!(Scene::from_name("nope"), None);
    assert_eq!(
        Scene::Pyramid20.default_steps() as f64,
        600.0 * STEP_HZ,
        "10 simulated minutes"
    );
    assert_eq!(json_number(f64::NAN), "null");
    assert_eq!(json_number(1.5), "1.5");
}

#[test]
fn boxes_2k_spawns_two_thousand_bodies() {
    let report = Scene::Boxes2k.run(3);
    assert_timed(&report, 3);
    assert_eq!(metric(&report, "tracked"), 2_000.0);
    // The ground plate is the extra body.
    assert_eq!(report.bodies, 2_001);
    assert_eq!(metric(&report, "fell_through"), 0.0);
    assert_eq!(metric(&report, "off_plate"), 0.0);
    // Sleeping is off, so every box is still awake.
    assert_eq!(metric(&report, "awake_end"), 2_000.0);
    // Three steps end long before the pile lands, so no jitter is measured: the falling boxes
    // must not be reported as millimeters of resting jitter.
    assert_eq!(metric(&report, "jitter_steps"), 0.0);
    assert!(metric(&report, "jitter_max_mm").is_nan(), "{report:?}");
    // JSON has no NaN; an unmeasured value is null.
    assert!(
        report.to_json().contains("\"jitter_max_mm\": null"),
        "{}",
        report.to_json()
    );
}

#[test]
fn pile_jitter_window_opens_only_after_the_pile_lands() {
    // Full runs measure their last 2 s.
    assert_eq!(pile_window_from(600), 480);
    // Short runs never open the window during the drop: it opens at the settle time or not at
    // all (a window opening on the last step records nothing).
    assert_eq!(pile_window_from(60), PILE_SETTLE_STEPS);
    assert_eq!(pile_window_from(3), PILE_SETTLE_STEPS);
    assert_eq!(pile_window_from(PILE_SETTLE_STEPS + 6), PILE_SETTLE_STEPS);
    for steps in [1, 60, 120, 300, 600, 6_000] {
        assert!(pile_window_from(steps) >= PILE_SETTLE_STEPS, "{steps}");
    }
}

#[test]
fn plate_counters_count_bodies_through_and_off_the_plate() {
    let half = 10.0;
    let positions = [
        Vec3::new(0.0, 0.5, 0.0),                   // resting on the plate
        Vec3::new(3.0, FELL_THROUGH_Y - 0.1, -4.0), // under the plate: fell through
        Vec3::new(12.0, -30.0, 0.0),                // fell past the edge: off, not through
        Vec3::new(0.0, 0.5, -10.0),                 // on the edge line: off
        Vec3::new(f32::NAN, f32::NAN, f32::NAN),    // blown up: neither
        Vec3::new(9.9, FELL_THROUGH_Y + 0.1, 9.9),  // sunk into the plate, not through
    ];
    assert_eq!(count_fell_through(&positions, half), 1);
    assert_eq!(count_off_plate(&positions, half), 2);
    assert_eq!(metrics::count_nonfinite(&positions), 1);
    // Without a plate (infinite half extent) nothing is off it.
    assert_eq!(count_off_plate(&positions, f32::INFINITY), 0);
    assert_eq!(count_fell_through(&positions, f32::INFINITY), 2);
}

#[test]
fn boxes_20k_spawns_twenty_thousand_bodies() {
    let report = Scene::Boxes20k.run(1);
    assert_timed(&report, 1);
    assert_eq!(metric(&report, "tracked"), 20_000.0);
}

#[test]
fn pyramid_stands_through_its_first_second() {
    let report = Scene::Pyramid20.run(60);
    assert_timed(&report, 60);
    assert_eq!(
        metric(&report, "tracked") as usize,
        PYRAMID_ROWS * (PYRAMID_ROWS + 1) / 2
    );
    // Boxes start resting on each other, so nothing moves a quarter metre in 1 s.
    assert_eq!(metric(&report, "collapse_step"), -1.0);
    assert!(metric(&report, "drift_max_mm") < f64::from(COLLAPSE_THRESHOLD_M) * 1000.0);
    // The jitter window spans the run when it is shorter than the window.
    assert!(metric(&report, "jitter_max_mm").is_finite());
    let report = Scene::Pyramid20NoSleep.run(2);
    assert_eq!(metric(&report, "tracked"), 210.0);
}

#[test]
fn ragdoll_pile_has_eleven_bodies_and_ten_joints_each() {
    let report = Scene::RagdollPile100.run(2);
    assert_timed(&report, 2);
    assert_eq!(metric(&report, "segments"), 1_100.0);
    assert_eq!(metric(&report, "joints_measured"), 1_000.0);
    assert_eq!(report.joints, 1_000);
    // Built at rest inside every limit; two steps of falling do not bend a joint.
    assert!(metric(&report, "limit_err_max_deg") < 0.5, "{report:?}");
    // Each joint is built with its two anchors on the same point, so they stay together.
    assert!(metric(&report, "anchor_gap_max_mm") < 2.0, "{report:?}");
    // Both steps are inside the end window, and no joint has come apart.
    assert!(metric(&report, "end_anchor_gap_max_mm") <= metric(&report, "anchor_gap_max_mm"));
    assert!(metric(&report, "end_limit_err_max_deg") < 0.5, "{report:?}");
    assert_eq!(metric(&report, "joints_apart_end"), 0.0);
    // Every joint angle stayed finite, and the scene records that it checked.
    assert_eq!(metric(&report, "nonfinite_angles"), 0.0, "{report:?}");
}

#[test]
fn ragdoll_impact_reaches_the_wall() {
    let report = Scene::RagdollImpact20.run(12);
    assert_timed(&report, 12);
    assert_eq!(metric(&report, "segments"), 220.0);
    assert_eq!(report.joints, 200);
    // Every segment was thrown at the wall at the scene's speed (one step of gravity does not
    // change the speed toward the wall).
    let speed = f64::from(IMPACT_SPEED);
    for key in ["approach_min_mps", "approach_max_mps"] {
        assert!((metric(&report, key) - speed).abs() < 0.5, "{key}: {report:?}");
    }
    // From 5 m out at 50 m/s every segment meets the wall within 6 steps, and none passes it.
    const { assert!(IMPACT_REACH_M > 0.15 && IMPACT_WALL_HALF > 0.0) };
    assert_eq!(metric(&report, "segments_reached_wall"), 220.0, "{report:?}");
    assert_eq!(metric(&report, "segments_through_wall"), 0.0, "{report:?}");
    assert!(metric(&report, "limit_err_p99_deg").is_finite());
    assert_eq!(metric(&report, "nonfinite_angles"), 0.0, "{report:?}");
}

#[test]
fn vehicle_lot_drives_forty_cars_without_errors() {
    for index in [0, 7, 39] {
        let a = lot_input(index, 90);
        assert_eq!(a, lot_input(index, 90), "inputs are a function of the step");
        assert!((0.5..=0.9).contains(&a.throttle) && a.steer.abs() <= 0.5);
    }
    let report = Scene::VehicleLot40.run(30);
    assert_timed(&report, 30);
    assert_eq!(metric(&report, "cars") as usize, LOT_CARS);
    assert_eq!(metric(&report, "spawn_errors"), 0.0);
    assert_eq!(metric(&report, "error_car_steps"), 0.0);
    assert_eq!(metric(&report, "flipped"), 0.0);
    assert!(metric(&report, "mean_speed_mps") > 0.0, "the cars pull away");
}

#[test]
fn mixed_scene_has_nine_hundred_entities_and_casts_its_rays() {
    assert_eq!(MIXED_COUNTS.iter().sum::<usize>(), 900);
    let a = mover_position(3, 0);
    let b = mover_position(3, 60);
    assert!(
        (a.y - 1.0).abs() < 1e-6 && a.distance(b) > 1.0,
        "movers move along their circle"
    );
    let report = Scene::Mixed900.run(5);
    assert_timed(&report, 5);
    let [boxes, spheres, capsules, movers, sensors, buildings] = MIXED_COUNTS;
    assert_eq!(metric(&report, "dynamic") as usize, boxes + spheres + capsules);
    assert_eq!(metric(&report, "kinematic") as usize, movers);
    assert_eq!(metric(&report, "sensors") as usize, sensors);
    // Every entity plus the ground plate is a body.
    assert_eq!(report.bodies, 900 + 1);
    assert_eq!(buildings, 100);
    assert_eq!(metric(&report, "rays_per_step") as usize, MIXED_RAYS);
    // Every ray points down at the ground plate inside its extent, so all hit.
    assert_eq!(metric(&report, "ray_hits") as usize, MIXED_RAYS * 5);
}

#[test]
fn tunnel_counter_counts_shots_wholly_behind_the_wall_by_angle() {
    let back = -(WALL_HALF_THICKNESS + PROJECTILE_RADIUS);
    let positions = [
        Vec3::new(0.0, 0.0, back - 0.01), // 0°: just clear of the back face
        Vec3::new(0.0, 3.0, back + 0.01), // 30°: still touching the wall
        Vec3::new(0.0, 6.0, 0.07),        // 60°: stopped in front
        Vec3::new(0.0, 9.0, -50.0),       // 75°: far behind
        Vec3::new(0.0, 12.0, -1.0),       // 0°
        Vec3::new(0.0, 15.0, f32::NAN),   // 30°: a blown-up shot is not counted
    ];
    assert_eq!(count_tunneled(&positions), [2, 0, 0, 1]);
    assert_eq!(count_tunneled(&[]), [0; 4]);
    // Shots 1 and 2 are at their walls; the tunneled ones, the blown-up one, and a shot that
    // never left its 10 m start are not.
    let mut with_unfired = positions.to_vec();
    with_unfired.push(Vec3::new(0.0, 18.0, 10.0));
    assert_eq!(count_at_wall(&with_unfired), 2);
}

#[test]
fn projectiles_fly_and_ccd_lets_no_more_through() {
    assert_eq!(PROJECTILE_ANGLES_DEG.len(), 4);
    // At 500 m/s one 60 Hz step moves 8.3 m, far more than a 0.1 m wall plus the shot.
    let per_step = f64::from(PROJECTILE_SPEED) / STEP_HZ;
    assert!(per_step > 10.0 * f64::from(2.0 * WALL_HALF_THICKNESS + 2.0 * PROJECTILE_RADIUS));
    let off = Scene::Projectiles500NoCcd.run(10);
    assert_timed(&off, 10);
    let on = Scene::Projectiles500Ccd.run(10);
    assert_timed(&on, 10);
    for report in [&off, &on] {
        assert_eq!(metric(report, "shots") as usize, PROJECTILES);
        // Every shot left its start, so its tunnel count is about shots that reached a wall.
        assert_eq!(metric(report, "moved") as usize, PROJECTILES, "{report:?}");
        // Every shot is stopped at its wall and none is behind it: rapier 0.36 sweeps fast
        // bodies against fixed colliders with or without the CCD flag.
        assert_eq!(metric(report, "at_wall") as usize, PROJECTILES, "{report:?}");
        assert_eq!(metric(report, "tunneled"), 0.0, "{report:?}");
        let by_angle: f64 = [
            "tunneled_0deg",
            "tunneled_30deg",
            "tunneled_60deg",
            "tunneled_75deg",
        ]
        .iter()
        .map(|key| metric(report, key))
        .sum();
        assert_eq!(by_angle, metric(report, "tunneled"));
    }
    assert!(
        metric(&on, "tunneled") <= metric(&off, "tunneled"),
        "{on:?} {off:?}"
    );
}

#[test]
fn rapier_column_maps_box_scenes_and_keeps_a_tiny_grid_finite() {
    assert_eq!(
        rapier_column::Engine::from_name("phys_v2"),
        Some(rapier_column::Engine::PhysV2)
    );
    assert_eq!(
        rapier_column::Engine::from_name("rapier"),
        Some(rapier_column::Engine::Rapier)
    );
    assert_eq!(rapier_column::Engine::from_name("other"), None);
    assert_eq!(rapier_column::Engine::PhysV2.label(), "phys_v2 (Regia solver)");
    assert_eq!(
        rapier_column::Engine::Rapier.label(),
        "rapier3d pipeline (bench column)"
    );
    assert_eq!(rapier_column::grid_for("boxes_2k"), Some(("boxes_1k", 1_000)));
    assert_eq!(rapier_column::grid_for("boxes_20k"), Some(("boxes_10k", 10_000)));
    assert_eq!(rapier_column::grid_for("pyramid_20"), None);
    assert!(rapier_column::skip_reason("boxes_2k").is_none());
    assert_eq!(
        rapier_column::skip_reason("vehicle_lot_40"),
        Some("the rapier column times box grids (1k, 10k) only (facade-only scene)")
    );
    assert_eq!(
        rapier_column::skip_reason("pyramid_20"),
        Some("the rapier column times box grids (1k, 10k) only")
    );
    let one = rapier_column::percentile(&[3.0, 1.0, 2.0], 0.5);
    assert!((one - 2.0).abs() < 1e-9, "{one}");
    // Four dynamic cubes plus the ground plate, three pipeline steps. No elapsed bound.
    let report = rapier_column::step_box_grid(4, 3);
    assert_eq!(report.bodies, 5);
    assert_eq!(report.steps, 3);
    assert_eq!(report.step_ms.len(), 3);
    assert!(report.finite, "{report:?}");
    assert!(report.step_ms.iter().all(|ms| ms.is_finite()));
    let json = rapier_column::grid_json("boxes_1k", &report, 1.5, 2.5);
    assert!(json.contains("\"scene\": \"boxes_1k\""), "{json}");
    assert!(json.contains("\"bodies\": 5"), "{json}");
    assert!(json.contains("\"finite\": true"), "{json}");
    assert!(json.contains("\"p50\": 1.500000"), "{json}");
    let missing = rapier_column::grid_json("boxes_1k", &report, f64::NAN, f64::NAN);
    assert!(missing.contains("\"p50\": null"), "{missing}");
    assert!(missing.contains("\"p99\": null"), "{missing}");
}
