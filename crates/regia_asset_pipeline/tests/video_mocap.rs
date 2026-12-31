// SPDX-License-Identifier: MPL-2.0
//! Video motion capture end to end on motion that is known exactly: our own walk clip, filmed by a
//! virtual camera, goes through every stage and comes back as a clip.

#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};
use regia_animation::{AnimationClip, RetargetSolver, Skeleton};
use regia_asset_pipeline::video_mocap::import::{self, MocapImport, PointInput};
use regia_asset_pipeline::video_mocap::synthetic::{Performer, SAMPLE, Shot};
use regia_asset_pipeline::video_mocap::weights::{NetworkKind, REFUSED_SOURCES, WeightsManifest};
use regia_asset_pipeline::video_mocap::{
    Body, KeypointFile, Lifter, MocapError, MocapReport, MocapResult, MocapSettings, PersonChoice, Watch,
    keypoints_to_clips,
};
use regia_core::glam::DVec3;

fn rig() -> Skeleton {
    demo_humanoid(&DemoRig::default()).unwrap()
}

fn gait(rig: &Skeleton, name: &str) -> AnimationClip {
    demo_locomotion(rig, &DemoGait::standard())
        .into_iter()
        .find(|c| c.name == name)
        .unwrap()
}

fn lift(mut file: KeypointFile, person: PersonChoice) -> MocapResult {
    let settings = MocapSettings {
        person,
        ..MocapSettings::new(Body::from_skeleton(&rig()).unwrap())
    };
    keypoints_to_clips(&mut file, &Lifter::Geometric, &settings, Watch::NONE).unwrap()
}

/// Yaw in degrees and mean joint distance in meters between a clip and the truth. The clip's
/// starting place and heading are its own, so the truth's start is laid over it: only drift, shape
/// and direction of travel relative to the facing remain.
fn compare(got: &AnimationClip, skeleton: &Skeleton, truth: &AnimationClip, start: f64) -> (f64, f64) {
    let rig = rig();
    let mut truth = Performer::new(&rig, truth).unwrap();
    let mut got_points = Performer::new(skeleton, got).unwrap();
    let frames = (f64::from(got.duration) * 30.0).floor() as usize;
    let pairs: Vec<_> = (0..frames)
        .map(|f| f as f64 / 30.0)
        .map(|t| (got_points.points(t), truth.points(start + t)))
        .collect();
    let middle = |p: &[DVec3; 17]| (p[11] + p[12]) * 0.5;
    let facing = |p: &[DVec3; 17]| (p[12] - p[11] + p[6] - p[5]).cross(DVec3::Y).normalize();
    let n = pairs.len() as f64;
    let flat = |v: DVec3| DVec3::new(v.x, 0.0, v.z);
    let shift = pairs
        .iter()
        .map(|(g, t)| flat(middle(t) - middle(g)))
        .sum::<DVec3>()
        / n;
    let yaw = pairs
        .iter()
        .map(|(g, t)| {
            facing(g)
                .cross(facing(t))
                .y
                .atan2(facing(g).dot(facing(t)))
                .to_degrees()
        })
        .sum::<f64>()
        / n;
    // Shoulders, elbows, wrists, hips, knees and ankles.
    let error = pairs
        .iter()
        .flat_map(|(g, t)| (5..17).map(move |j| (g[j] + shift - t[j]).length()))
        .sum::<f64>()
        / (n * 12.0);
    (yaw, error)
}

#[test]
fn keypoints_to_clip_recovers_known_motion() {
    let rig = rig();
    let walk = gait(&rig, "walk");
    for shot in [
        Shot::default(),
        Shot {
            around: -65.0,
            down: 5.0,
            ..Shot::default()
        },
    ] {
        let film = Performer::new(&rig, &walk).unwrap().film(&shot).unwrap();
        let result = lift(film, PersonChoice::Largest);
        assert_eq!(result.clips.len(), 1, "{:?}", result.report);
        assert_eq!(result.report.frames_used, 90);
        let clip = &result.clips[0].clip;
        let (yaw, error) = compare(clip, &result.skeleton, &walk, result.clips[0].start);
        eprintln!(
            "around {}: yaw {yaw:.2} deg, mean joint error {:.1} mm",
            shot.around,
            error * 1e3
        );
        assert!(yaw.abs() < 5.0, "facing is {yaw} degrees off");
        assert!(error < 0.06, "mean joint error is {error} m");
        // Forward travel: 1.3 m/s for the clip's length.
        let mut points = Performer::new(&result.skeleton, clip).unwrap();
        let hips = |p: [DVec3; 17]| (p[11] + p[12]) * 0.5;
        let last = f64::from(clip.duration) - 1e-3;
        let travel = hips(points.points(last)) - hips(points.points(0.0));
        assert!((-travel.z - 1.3 * last).abs() < 0.2, "travelled {travel}");
        assert!(clip.root_motion.is_some());
    }
}

#[test]
fn noisy_points_still_give_the_motion() {
    let rig = rig();
    let walk = gait(&rig, "walk");
    let mut film = Performer::new(&rig, &walk)
        .unwrap()
        .film(&Shot::default())
        .unwrap();
    // A repeatable spread of about 1.5 pixels.
    let mut state = 0x9e37_79b9_u32;
    let mut noise = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (f64::from(state) / f64::from(u32::MAX) - 0.5) * 5.2
    };
    for p in film.frames.iter_mut().flat_map(|f| &mut f.people[0].points) {
        p.x += noise();
        p.y += noise();
    }
    let result = lift(film, PersonChoice::Largest);
    let (yaw, error) = compare(
        &result.clips[0].clip,
        &result.skeleton,
        &walk,
        result.clips[0].start,
    );
    eprintln!("noise: yaw {yaw:.2} deg, mean joint error {:.1} mm", error * 1e3);
    assert!(yaw.abs() < 8.0 && error < 0.09, "yaw {yaw}, error {error}");
}

/// Two people who cross: the near one walks, the far one runs the other way, and the list order
/// changes from frame to frame.
fn crossing(ids: bool) -> (KeypointFile, AnimationClip, AnimationClip) {
    let rig = rig();
    let (walk, run) = (gait(&rig, "walk"), gait(&rig, "run"));
    let shot = Shot::default();
    let mut near = Performer::new(&rig, &walk).unwrap().film(&shot).unwrap();
    let far = Shot {
        around: shot.around + 180.0,
        distance: 9.0,
        ..shot
    };
    let far = Performer::new(&rig, &run).unwrap().film(&far).unwrap();
    for (i, (a, b)) in near.frames.iter_mut().zip(far.frames).enumerate() {
        a.people.extend(b.people);
        if ids {
            a.people[0].id = Some(7);
            a.people[1].id = Some(3);
        }
        if i % 3 == 0 {
            a.people.swap(0, 1);
        }
    }
    (near, walk, run)
}

#[test]
fn two_people_are_not_mixed() {
    for ids in [false, true] {
        let (film, walk, run) = crossing(ids);
        for (person, truth) in [(0, &walk), (1, &run)] {
            let result = lift(film.clone(), PersonChoice::Index(person));
            assert_eq!(result.report.people, 2);
            assert_eq!(result.report.frames_used, 90);
            assert_eq!(result.clips.len(), 1);
            let clip = &result.clips[0];
            let (yaw, error) = compare(&clip.clip, &result.skeleton, truth, clip.start);
            eprintln!(
                "ids {ids}, person {person}: yaw {yaw:.2}, error {:.1} mm",
                error * 1e3
            );
            assert!(
                yaw.abs() < 6.0 && error < 0.09,
                "person {person}: yaw {yaw}, error {error}"
            );
        }
    }
    let (film, ..) = crossing(false);
    let settings = MocapSettings {
        person: PersonChoice::Index(2),
        ..MocapSettings::new(Body::from_height(1.8).unwrap())
    };
    let error =
        keypoints_to_clips(&mut film.clone(), &Lifter::Geometric, &settings, Watch::NONE).unwrap_err();
    assert_eq!(error.code(), "mocap_person");
}

fn with_gap(from: usize, to: usize) -> (MocapResult, AnimationClip) {
    let rig = rig();
    let walk = gait(&rig, "walk");
    let mut film = Performer::new(&rig, &walk)
        .unwrap()
        .film(&Shot::default())
        .unwrap();
    for frame in &mut film.frames[from..to] {
        frame.people.clear();
    }
    (lift(film, PersonChoice::Largest), walk)
}

#[test]
fn short_gap_is_filled_and_long_gap_is_reported() {
    // Six frames are 0.23 s between the frames around them, under the limit of 0.25 s.
    let (short, walk) = with_gap(40, 46);
    assert_eq!(short.clips.len(), 1);
    assert!(short.report.gaps_long.is_empty(), "{:?}", short.report);
    assert!(
        short
            .report
            .gaps_filled
            .iter()
            .any(|g| (g.from - 39.0 / 30.0).abs() < 0.04)
    );
    let clip = &short.clips[0];
    let (_, error) = compare(&clip.clip, &short.skeleton, &walk, clip.start);
    assert!(error < 0.07, "{error}");

    let (long, _) = with_gap(40, 55);
    assert_eq!(long.clips.len(), 2, "{:?}", long.report);
    assert_eq!(long.report.clips, 2);
    let gap = long
        .report
        .gaps_long
        .iter()
        .find(|g| (g.from - 39.0 / 30.0).abs() < 0.04)
        .unwrap();
    assert!((gap.to - 55.0 / 30.0).abs() < 0.04, "{gap:?}");
    assert!((long.clips[1].start - 55.0 / 30.0).abs() < 0.04);
    assert!(f64::from(long.clips[0].clip.duration) < 1.34);
}

fn request(target: Skeleton) -> MocapImport {
    MocapImport {
        input: PointInput::Text(SAMPLE.into()),
        lifter: None,
        manifest: WeightsManifest::built_in().unwrap(),
        settings: MocapSettings::new(Body::from_skeleton(&rig()).unwrap()),
        target,
        solver: RetargetSolver::WholeBody,
        foot_plant: true,
        name: "walk capture".into(),
    }
}

#[test]
fn mocap_feet_stay_planted() {
    let other = demo_humanoid(&DemoRig {
        size: 0.8,
        ..DemoRig::default()
    })
    .unwrap();
    for target in [rig(), other] {
        let built = import::build(&request(target), Watch::NONE).unwrap();
        // Three cycles: each foot lands about three times.
        assert!((5..=8).contains(&built.report().contacts), "{:?}", built.report());
        let quality = &built.clips[0].quality.whole_body;
        eprintln!("{quality:?}");
        assert!(quality.planted_frames > 60, "{quality:?}");
        assert!(quality.foot_slide < 0.01, "{quality:?}");
        assert!(built.clips[0].clip.duration > 2.8);
    }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn mocap_job_cancels_and_leaves_no_partial_asset() {
    let temp = regia_test_utils::unique_temp_dir("mocap-cancel");
    let folder = temp.join("clips");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("walk_capture.cooked"), b"before").unwrap();
    let request = request(rig());

    // How often a whole run asks, then stop at several of those places, the last one included.
    let asked = AtomicUsize::new(0);
    let count = || {
        asked.fetch_add(1, Ordering::Relaxed);
        false
    };
    let built = import::build(
        &request,
        Watch {
            cancelled: &count,
            progress: &|_, _| {},
        },
    )
    .unwrap();
    import::write(
        &request,
        &built,
        &temp.join("counted"),
        Watch {
            cancelled: &count,
            progress: &|_, _| {},
        },
    )
    .unwrap();
    let all = asked.load(Ordering::Relaxed);
    assert!(all > 20, "asked only {all} times");
    for stop in [0, 1, all / 4, all / 2, all - 2, all - 1] {
        let asked = AtomicUsize::new(0);
        let cancelled = || asked.fetch_add(1, Ordering::Relaxed) >= stop;
        let error = import::run(
            &request,
            &folder,
            Watch {
                cancelled: &cancelled,
                progress: &|_, _| {},
            },
        )
        .unwrap_err();
        assert_eq!(error, MocapError::Cancelled, "stop {stop} of {all}");
        assert_eq!(names(&folder), ["walk_capture.cooked"]);
        assert_eq!(
            std::fs::read(folder.join("walk_capture.cooked")).unwrap(),
            b"before"
        );
    }

    // Uncancelled, the clip replaces the old file, and progress only rises.
    let share = Cell::new(0.0);
    let progress = |now: f32, _: &str| {
        assert!(now >= share.get() && now <= 1.0, "{now} after {}", share.get());
        share.set(now);
    };
    let (_, files) = import::run(
        &request,
        &folder,
        Watch {
            cancelled: &|| false,
            progress: &progress,
        },
    )
    .unwrap();
    assert_eq!(files, [folder.join("walk_capture.cooked")]);
    assert_eq!(names(&folder), ["walk_capture.cooked"]);
    assert_eq!(share.get(), 1.0);
    let bytes = std::fs::read(&files[0]).unwrap();
    let cooked = regia_asset::decode_cooked_file(&bytes).unwrap();
    let clip = AnimationClip::from_cooked_payload(cooked.1).unwrap();
    assert_eq!(clip.name, "walk capture");
    assert!(clip.duration > 2.8);
    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn keypoint_file_refuses_bad_counts_times_and_values() {
    type Doc = serde_json::Value;
    type Damage<'a> = (&'a str, &'a dyn Fn(&mut Doc));
    let edit = |change: &dyn Fn(&mut Doc)| {
        let mut doc: Doc = serde_json::from_str(SAMPLE).unwrap();
        change(&mut doc);
        KeypointFile::parse(&doc.to_string())
            .map(|_| ())
            .map_err(|e| e.code())
    };
    assert_eq!(edit(&|_| {}), Ok(()));
    let points = |d: &mut Doc| d["frames"][3]["people"][0]["keypoints"].take();
    let cases: [Damage; 9] = [
        ("mocap_count", &|d| {
            let mut p = points(d);
            p.as_array_mut().unwrap().pop();
            d["frames"][3]["people"][0]["keypoints"] = p;
        }),
        ("mocap_time", &|d| {
            d["frames"][3]["time"] = d["frames"][2]["time"].clone()
        }),
        ("mocap_time", &|d| d["frames"][0]["time"] = (-1.0).into()),
        ("mocap_keypoint", &|d| {
            d["frames"][3]["people"][0]["keypoints"][0][2] = 1.5.into()
        }),
        ("mocap_version", &|d| d["version"] = 2.into()),
        ("mocap_layout", &|d| d["layout"] = "other".into()),
        ("mocap_empty", &|d| d["frames"] = Vec::<Doc>::new().into()),
        ("mocap_camera", &|d| d["image_size"][0] = 0.into()),
        ("mocap_json", &|d| d["format"] = "other".into()),
    ];
    for (i, (code, change)) in cases.iter().enumerate() {
        assert_eq!(edit(change), Err(*code), "case {i}");
    }
    // JSON has no NaN; a number too large for a double is the way a file can hold one.
    let huge = SAMPLE.replacen("\"time\":0.0", "\"time\":1e999", 1);
    assert_ne!(huge, SAMPLE);
    assert!(["mocap_json", "mocap_non_finite"].contains(&KeypointFile::parse(&huge).unwrap_err().code()));
    let mut film = KeypointFile::parse(SAMPLE).unwrap();
    film.frames[2].people[0].points[4].x = f64::NAN;
    let error = KeypointFile::new([1280.0, 720.0], None, film.frames).unwrap_err();
    assert_eq!(error.code(), "mocap_non_finite");
}

/// The committed sample is what the demo walk gives. `REGIA_WRITE_SAMPLE=1` writes it.
#[test]
fn sample_file_is_the_filmed_walk() {
    let rig = rig();
    let walk = gait(&rig, "walk");
    let mut film = Performer::new(&rig, &walk)
        .unwrap()
        .film(&Shot::default())
        .unwrap();
    for frame in &mut film.frames {
        frame.time = (frame.time * 1e4).round() / 1e4;
        for p in &mut frame.people[0].points {
            p.x = (p.x * 100.0).round() / 100.0;
            p.y = (p.y * 100.0).round() / 100.0;
        }
    }
    if std::env::var_os("REGIA_WRITE_SAMPLE").is_some() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/video_mocap/sample_walk.keypoints.json");
        std::fs::write(path, film.to_json().unwrap() + "\n").unwrap();
        return;
    }
    let sample = KeypointFile::parse(SAMPLE).unwrap();
    assert_eq!(sample.frames.len(), film.frames.len());
    for (a, b) in sample.frames.iter().zip(&film.frames) {
        assert_eq!(a.time, b.time);
        for (p, q) in a.people[0].points.iter().zip(&b.people[0].points) {
            assert!(
                (p.x - q.x).abs() < 0.03 && (p.y - q.y).abs() < 0.03,
                "{p:?} {q:?}"
            );
        }
    }
}

fn workspace() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

/// The video pipeline and its network runtime stay out of every crate a game links.
#[test]
fn runtime_crates_do_not_link_video_mocap() {
    // Tools that run on the author's machine.
    const TOOLS: [&str; 7] = [
        "regia_asset_pipeline",
        "regia_project_upgrade",
        "regia_editor",
        "regia_cli",
        "regia_agent",
        "regia_launcher",
        "regia_test_utils",
    ];
    let mut runtime = 0;
    let mut linked = Vec::new();
    for entry in std::fs::read_dir(workspace().join("crates")).unwrap() {
        let folder = entry.unwrap().path();
        let name = folder.file_name().unwrap().to_string_lossy().into_owned();
        let Ok(text) = std::fs::read_to_string(folder.join("Cargo.toml")) else {
            continue;
        };
        if TOOLS.contains(&name.as_str()) {
            continue;
        }
        runtime += 1;
        let mut section = String::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line.to_owned();
            }
            let normal = section.contains("dependencies") && !section.contains("dev-dependencies");
            let dep = line.split(['=', '.', ' ']).next().unwrap_or_default();
            let pipeline = ["regia_asset_pipeline", "regia_project_upgrade"].contains(&dep);
            if normal && (pipeline || dep.starts_with("tract")) {
                linked.push(format!("{name}: {line}"));
            }
        }
    }
    assert!(runtime > 20, "found only {runtime} runtime crates");
    assert!(linked.is_empty(), "{linked:#?}");
}

fn weight_files(folder: &Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            weight_files(&path, found);
        } else if path.extension().is_some_and(|e| {
            ["onnx", "tflite", "pt", "pth", "safetensors", "npz", "rgmlift"]
                .iter()
                .any(|w| e.eq_ignore_ascii_case(w))
        }) {
            found.push(path);
        }
    }
}

#[test]
fn weights_manifest_lists_only_allowed_data() {
    let manifest = WeightsManifest::built_in().unwrap();
    assert!(manifest.networks.iter().any(|n| n.kind == NetworkKind::Detector));
    assert!(manifest.networks.iter().any(|n| n.kind == NetworkKind::Lifter));
    // Every weight file in the tree must be a shipped entry with this very hash.
    let mut found = Vec::new();
    for folder in ["crates", "tools", "assets"] {
        weight_files(&workspace().join(folder), &mut found);
    }
    for file in found {
        let hash = regia_asset_pipeline::video_mocap::weights::sha256_hex(&std::fs::read(&file).unwrap());
        let listed = manifest
            .networks
            .iter()
            .any(|n| n.shipped && n.sha256.as_deref() == Some(&hash));
        assert!(listed, "{} is not listed in the weights manifest", file.display());
    }

    let pin = "0".repeat(64);
    let entry = |license: &str, pin: &str, data: &str, shipped: bool| {
        let text = format!(
            "(version: 1, networks: [(name: \"net\", kind: Lifter, license: \"{license}\", sha256: {pin}, \
             trained_on: [{data}], shipped: {shipped})])"
        );
        WeightsManifest::parse(&text)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    let some = format!("Some(\"{pin}\")");
    let good = "(name: \"own rigs\", license: \"CC0-1.0\")";
    assert_eq!(entry("MIT", &some, good, true), Ok(()));
    // A shipped file without a data list, without a pin, or with other licenses.
    assert!(
        entry("MIT", &some, "", true)
            .unwrap_err()
            .contains("training data")
    );
    assert!(
        entry("MIT", &some, "", false)
            .unwrap_err()
            .contains("training data")
    );
    assert!(entry("MIT", "None", good, true).unwrap_err().contains("sha256"));
    assert!(
        entry("CC-BY-NC-4.0", &some, good, false)
            .unwrap_err()
            .contains("license")
    );
    assert!(entry("MIT", &some, "(name: \"x\", license: \"research only\")", false).is_err());
    for bad in REFUSED_SOURCES {
        let data = format!("(name: \"the {} set\", license: \"MIT\")", bad.to_uppercase());
        assert!(entry("MIT", &some, &data, false).unwrap_err().contains(bad));
    }
    assert!(
        entry(
            "MIT",
            &some,
            concat!("(name: \"SM", "PL-X fits\", license: \"MIT\")"),
            false
        )
        .is_err()
    );
}

#[test]
fn a_weight_file_is_used_only_with_its_pin() {
    let temp = regia_test_utils::unique_temp_dir("mocap-weights");
    std::fs::create_dir_all(&temp).unwrap();
    let file = temp.join("net.bin");
    std::fs::write(&file, b"abc").unwrap();
    let manifest = |pin: &str| {
        WeightsManifest::parse(&format!(
            "(version: 1, networks: [(name: \"net\", kind: Lifter, license: \"MIT\", sha256: Some(\"{pin}\"), \
             trained_on: [(name: \"own rigs\", license: \"MIT\")])])"
        ))
        .unwrap()
    };
    // The SHA-256 test vector for "abc".
    let right = manifest("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(right.load("net", NetworkKind::Lifter, &file).unwrap(), b"abc");
    let code =
        |m: &WeightsManifest, name: &str, kind, file: &Path| m.load(name, kind, file).unwrap_err().code();
    assert_eq!(code(&right, "net", NetworkKind::Detector, &file), "mocap_weights");
    assert_eq!(code(&right, "other", NetworkKind::Lifter, &file), "mocap_weights");
    assert_eq!(
        code(&right, "net", NetworkKind::Lifter, &temp.join("none")),
        "mocap_io"
    );
    assert_eq!(
        code(&manifest(&"1".repeat(64)), "net", NetworkKind::Lifter, &file),
        "mocap_weights"
    );
    let built_in = WeightsManifest::built_in().unwrap();
    assert_eq!(
        code(&built_in, "regia-lifter", NetworkKind::Lifter, &file),
        "mocap_weights"
    );
    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn the_same_points_give_the_same_clip() {
    let run = || {
        let mut file = KeypointFile::parse(SAMPLE).unwrap();
        let settings = MocapSettings::new(Body::from_height(1.8).unwrap());
        let result = keypoints_to_clips(&mut file, &Lifter::Geometric, &settings, Watch::NONE).unwrap();
        (result.clips, result.report)
    };
    let (first, report): (_, MocapReport) = run();
    assert_eq!((first, report), run());
}

#[test]
fn settings_out_of_range_and_empty_scenes_are_refused() {
    let parsed = KeypointFile::parse(SAMPLE).unwrap();
    let base = MocapSettings::new(Body::from_height(1.8).unwrap());
    let code = |file: &KeypointFile, settings: &MocapSettings| {
        keypoints_to_clips(&mut file.clone(), &Lifter::Geometric, settings, Watch::NONE)
            .unwrap_err()
            .code()
    };
    let slow = MocapSettings {
        smooth_hz: f64::NAN,
        ..base.clone()
    };
    assert_eq!(code(&parsed, &slow), "mocap_setting");
    assert_eq!(
        Body::from_height(f64::INFINITY).unwrap_err().code(),
        "mocap_performer"
    );
    let mut nobody = parsed.clone();
    for frame in &mut nobody.frames {
        frame.people.clear();
    }
    assert_eq!(code(&nobody, &base), "mocap_empty");
    // One frame, and points that all lie on each other, end in an error and not a panic.
    let mut single = parsed.clone();
    single.frames.truncate(1);
    let _ = keypoints_to_clips(&mut single, &Lifter::Geometric, &base, Watch::NONE);
    let mut heap = parsed;
    for p in heap.frames.iter_mut().flat_map(|f| &mut f.people[0].points) {
        (p.x, p.y) = (640.0, 360.0);
    }
    if let Ok(result) = keypoints_to_clips(&mut heap, &Lifter::Geometric, &base, Watch::NONE) {
        for clip in &result.clips {
            regia_asset_pipeline::motiondb_cook::scan_clip_finite(&clip.clip).unwrap();
        }
    }
}
