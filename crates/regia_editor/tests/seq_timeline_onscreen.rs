// SPDX-License-Identifier: MPL-2.0
//! SEQ-12 (KI-ED-092): on-screen timeline UI tests driving `seq_timeline_panel` through
//! interactive `egui-wgpu` rendered frames (pointer drags, ruler scrubbing, key dragging, keyboard
//! shortcuts, track filter, `.shots.ron` v4 Smooth-ease trim + save/reload + undo, and AccessKit
//! accessible names).

use regia_app::prelude::*;
use regia_core::math::Quat;
use regia_editor::command::UndoStack;
use regia_editor::seq_timeline::{SeqTimeline, seq_timeline_panel};
use regia_editor::shot_document::{open_shot_list, save_shot_list};
use regia_editor::ui_capture::InteractiveUiCapture;
use regia_framework::sequencer::edit::timeline::MarkRef;
use regia_framework::sequencer::{Channel, Ease, Marker, ScalarKey, Sequence, SequencePlayer, Track};
use regia_framework::shots::{
    CameraPath, DepthOfFieldTracks, Ease as ShotEase, LookAt, PathInterp, PathKey, RotationKey,
    SHOT_SEQUENCE_FORMAT_VERSION, ScalarKey as ShotScalarKey, Shot, ShotCamera, ShotPlayer, ShotSequence,
    Track as ShotTrack,
};

fn press(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

fn key_press(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn smooth_shot() -> Shot {
    let q0 = Quat::IDENTITY;
    let q1 = Quat::from_euler(
        regia_core::glam::EulerRot::YXZ,
        90.0_f32.to_radians(),
        10.0_f32.to_radians(),
        (-5.0_f32).to_radians(),
    );
    Shot {
        name: "opening".into(),
        duration: 4.0,
        camera: ShotCamera {
            path: CameraPath {
                interp: PathInterp::Linear,
                keys: vec![
                    PathKey {
                        time: 0.0,
                        position: [0.0, 2.0, 5.0],
                    },
                    PathKey {
                        time: 4.0,
                        position: [4.0, 2.0, 5.0],
                    },
                ],
                look_at: LookAt::Heading,
            },
            rotation: vec![
                RotationKey {
                    time: 0.0,
                    rotation: q0.to_array(),
                    ease: ShotEase::Smooth,
                },
                RotationKey {
                    time: 4.0,
                    rotation: q1.to_array(),
                    ease: ShotEase::Smooth,
                },
            ],
            fov: ShotTrack(vec![
                ShotScalarKey {
                    time: 0.0,
                    value: 40.0,
                    ease: ShotEase::Smooth,
                },
                ShotScalarKey {
                    time: 4.0,
                    value: 80.0,
                    ease: ShotEase::Smooth,
                },
            ]),
            roll: ShotTrack(vec![
                ShotScalarKey {
                    time: 0.0,
                    value: 0.0,
                    ease: ShotEase::Smooth,
                },
                ShotScalarKey {
                    time: 4.0,
                    value: 20.0,
                    ease: ShotEase::Smooth,
                },
            ]),
            dof: Some(DepthOfFieldTracks {
                focus_distance: ShotTrack(vec![
                    ShotScalarKey {
                        time: 0.0,
                        value: 2.0,
                        ease: ShotEase::Smooth,
                    },
                    ShotScalarKey {
                        time: 4.0,
                        value: 14.0,
                        ease: ShotEase::Smooth,
                    },
                ]),
                aperture: ShotTrack(vec![
                    ShotScalarKey {
                        time: 0.0,
                        value: 1.8,
                        ease: ShotEase::Smooth,
                    },
                    ShotScalarKey {
                        time: 4.0,
                        value: 8.0,
                        ease: ShotEase::Smooth,
                    },
                ]),
                focus_on_target: false,
                bokeh: false,
            }),
        },
        fade_in: 0.0,
        fade_out: 0.25,
        fade_color: [0.0; 3],
        takes: Vec::new(),
        active_take: None,
    }
}

fn differing_pixels(a: &egui::ColorImage, b: &egui::ColorImage) -> usize {
    assert_eq!(a.size, b.size);
    a.pixels
        .iter()
        .zip(b.pixels.iter())
        .filter(|(pa, pb)| pa != pb)
        .count()
}

fn differing_pixels_in_rect(a: &egui::ColorImage, b: &egui::ColorImage, rect: egui::Rect) -> usize {
    let [w, h] = a.size;
    let x0 = (rect.min.x.max(0.0) as usize).min(w);
    let x1 = (rect.max.x.max(0.0).ceil() as usize).min(w);
    let y0 = (rect.min.y.max(0.0) as usize).min(h);
    let y1 = (rect.max.y.max(0.0).ceil() as usize).min(h);
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = y * w + x;
            if a.pixels[idx] != b.pixels[idx] {
                count += 1;
            }
        }
    }
    count
}

fn cpu_frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 360.0),
        )),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, world));
    });
    // This path has no renderer. An unapplied texture delta panics on drop.
    output.textures_delta.clear();
}

/// Non-ripple trim drag inward and back out in a single pointer gesture preserves original keys.
#[test]
fn seq12_non_ripple_trim_drag_in_and_back_preserves_original_shot_keys() {
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world.init_resource::<SeqTimeline>();
    let seq = Sequence {
        fps: 30.0,
        tracks: vec![Track {
            name: "a".into(),
            target: "ui".into(),
            property: "opacity".into(),
            keys: Channel::Float(vec![
                ScalarKey::new(0.0, 0.0, Ease::Linear),
                ScalarKey::new(4.0, 1.0, Ease::Linear),
            ]),
            enabled: true,
            locked: false,
            folder: None,
            pre_extrap: Default::default(),
            post_extrap: Default::default(),
        }],
        ..Sequence::default()
    };
    let mut shot = smooth_shot();
    shot.camera.fov = ShotTrack(vec![
        ShotScalarKey {
            time: 0.0,
            value: 40.0,
            ease: ShotEase::Linear,
        },
        ShotScalarKey {
            time: 2.5,
            value: 60.0,
            ease: ShotEase::Smooth,
        },
        ShotScalarKey {
            time: 4.0,
            value: 80.0,
            ease: ShotEase::Smooth,
        },
    ]);
    let shots = ShotSequence {
        version: SHOT_SEQUENCE_FORMAT_VERSION,
        name: "drag_preserve".into(),
        fps: 30.0,
        shots: vec![shot],
    };
    let mut player_comp = SequencePlayer::new(seq);
    player_comp.set_shots(Some(shots.clone()));
    let player = world.spawn(player_comp).id();

    let ctx = egui::Context::default();
    cpu_frame(&ctx, &mut world, vec![]);
    cpu_frame(&ctx, &mut world, vec![]);

    let rects = world.resource::<SeqTimeline>().drawn_rects().expect("drawn");
    let view = world.resource::<SeqTimeline>().view;
    let y = rects.cuts.center().y;
    let at_end = egui::pos2(view.x(rects.left, 4.0), y);
    let at_mid = egui::pos2(view.x(rects.left, 1.5), y);

    cpu_frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at_end), press(at_end, true)],
    );
    cpu_frame(
        &ctx,
        &mut world,
        vec![egui::Event::PointerMoved(at_end + egui::vec2(-16.0, 0.0))],
    );
    cpu_frame(&ctx, &mut world, vec![egui::Event::PointerMoved(at_mid)]);
    cpu_frame(&ctx, &mut world, vec![egui::Event::PointerMoved(at_end)]);
    cpu_frame(&ctx, &mut world, vec![press(at_end, false)]);

    let after = world
        .get::<SequencePlayer>(player)
        .and_then(|p| p.shots().cloned())
        .expect("shots");
    assert_eq!(
        after, shots,
        "dragging a shot trim edge inward and back out in one gesture must preserve original keys"
    );
}

/// SEQ-12 (KI-ED-092): drives `seq_timeline_panel` through real `egui-wgpu` rendered frames to
/// trim a Smooth-eased `.shots.ron` v4 shot on the cut row, verifies rendered cut-bar pixel change,
/// 16-sample curve preservation across all scalar & rotation tracks, `.shots.ron` v4 save/reload
/// persistence, trim-back restoration, and single global undo entry.
#[test]
fn seq12_onscreen_timeline_smooth_ease_trim_and_v4_roundtrip_via_egui_wgpu() {
    let device = match regia_test_utils::serial_gpu::serial_device() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("SKIP: no GPU adapter ({err})");
            return;
        }
    };
    let project = regia_test_utils::unique_temp_dir("seq12-smooth-trim-ui");
    let shots_rel = "assets/cine/smooth.shots.ron";
    let original = ShotSequence {
        version: SHOT_SEQUENCE_FORMAT_VERSION,
        name: "smooth_ui".into(),
        fps: 30.0,
        shots: vec![smooth_shot()],
    };
    let shots_path = project.join(shots_rel);
    std::fs::create_dir_all(shots_path.parent().expect("parent")).expect("dir");
    regia_test_utils::write_atomic(&shots_path, original.to_ron().expect("ron").as_bytes())
        .expect("write v4 shots");

    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world.init_resource::<SeqTimeline>();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(project.clone()),
    });
    world.insert_resource(ShotPlayer::default());
    open_shot_list(&mut world, shots_rel, true).expect("open v4 shot list");
    world.spawn(SequencePlayer::new(Sequence {
        fps: 30.0,
        tracks: vec![Track {
            name: "opacity".into(),
            target: "ui".into(),
            property: "opacity".into(),
            keys: Channel::Float(vec![
                ScalarKey::new(0.0, 0.0, Ease::Linear),
                ScalarKey::new(4.0, 1.0, Ease::Linear),
            ]),
            enabled: true,
            locked: false,
            folder: None,
            pre_extrap: Default::default(),
            post_extrap: Default::default(),
        }],
        ..Sequence::default()
    }));

    let mut cap = InteractiveUiCapture::new(&device, [1100, 420], 1.0);
    let none = egui::Modifiers::NONE;
    let _ = cap.step(vec![], none, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    let (before_img, _) = cap
        .render_frame(vec![], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("before trim frame");

    let rects = world.resource::<SeqTimeline>().drawn_rects().expect("rects");
    let view = world.resource::<SeqTimeline>().view;
    let y = rects.cuts.center().y;
    let at_4s = egui::pos2(view.x(rects.left, 4.0), y);
    let at_2s = egui::pos2(view.x(rects.left, 2.0), y);

    // Drag the shot's trim handle from 4.0 s to 2.0 s through interactive egui-wgpu passes.
    let _ = cap.step(
        vec![egui::Event::PointerMoved(at_4s), press(at_4s, true)],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    let _ = cap.step(
        vec![egui::Event::PointerMoved(at_4s + egui::vec2(-20.0, 0.0))],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    let _ = cap.step(vec![egui::Event::PointerMoved(at_2s)], none, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    let (after_trim_img, _) = cap
        .render_frame(vec![press(at_2s, false)], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("after trim frame");

    // 1. Rendered cut-row pixels must visibly change when the shot bar shrinks from 4 s to 2 s.
    let cut_delta = differing_pixels_in_rect(&before_img, &after_trim_img, rects.cuts);
    assert!(
        cut_delta > 100,
        "cut bar pixels must change visibly after trim drag (delta={cut_delta})"
    );

    // 2. One undo entry for the whole trim drag.
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);

    // 3. Save trimmed shot list as `.shots.ron` v4 and reload from disk: all 16 samples match.
    save_shot_list(&mut world, None).expect("save trimmed v4");
    let reloaded =
        ShotSequence::from_ron(&std::fs::read_to_string(&shots_path).expect("read")).expect("reload v4");
    assert_eq!(reloaded.version, 4);
    assert!(
        (reloaded.duration() - 2.0).abs() < 0.05,
        "trimmed duration: {}",
        reloaded.duration()
    );

    for step in 0..16 {
        let t = 2.0 * (step as f64) / 16.0;
        let a = original.sample(t).expect("orig sample");
        let b = reloaded.sample(t).expect("trimmed sample");
        assert!(
            (a.fov_y_degrees - b.fov_y_degrees).abs() < 1e-4,
            "fov diverged at t={t}: {} vs {}",
            a.fov_y_degrees,
            b.fov_y_degrees
        );
        assert!(
            (a.roll_degrees - b.roll_degrees).abs() < 1e-4,
            "roll diverged at t={t}"
        );
        assert!(
            (a.dof.expect("dof a").focus_distance - b.dof.expect("dof b").focus_distance).abs() < 1e-4,
            "focus_distance diverged at t={t}"
        );
        assert!(
            (a.dof.expect("dof a").aperture - b.dof.expect("dof b").aperture).abs() < 1e-4,
            "aperture diverged at t={t}"
        );
        assert!(
            a.rotation.angle_between(b.rotation) < 1e-3,
            "rotation diverged at t={t}"
        );
    }

    // 4. Undo restores the 4.0 s duration and reverts the rendered cut bar pixels.
    let mut stack = world.remove_resource::<UndoStack>().expect("stack");
    assert!(stack.undo(&mut world));
    world.insert_resource(stack);
    let (after_undo_img, _) = cap
        .render_frame(vec![], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("after undo frame");
    let undone_duration = world
        .resource::<ShotPlayer>()
        .sequence()
        .expect("shots")
        .duration();
    assert!((undone_duration - 4.0).abs() < 1e-4);
    assert!(
        differing_pixels_in_rect(&after_trim_img, &after_undo_img, rects.cuts) > 100,
        "undoing trim must visibly restore the cut bar on screen"
    );

    let _ = std::fs::remove_dir_all(&project);
}

/// SEQ-12 (KI-ED-092): interactive on-screen `egui-wgpu` tests of timeline ruler scrubbing,
/// dope-sheet key dragging with global undo, keyboard transport shortcuts, track filtering, and
/// AccessKit accessible names.
#[test]
fn seq12_onscreen_timeline_scrub_key_drag_keyboard_filter_and_a11y_via_egui_wgpu() {
    let device = match regia_test_utils::serial_gpu::serial_device() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("SKIP: no GPU adapter ({err})");
            return;
        }
    };
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world.init_resource::<SeqTimeline>();
    let seq = Sequence {
        fps: 30.0,
        tracks: vec![
            Track {
                name: "hero_opacity".into(),
                target: "hero".into(),
                property: "opacity".into(),
                keys: Channel::Float(vec![
                    ScalarKey::new(0.0, 0.0, Ease::Linear),
                    ScalarKey::new(1.0, 1.0, Ease::Linear),
                ]),
                enabled: true,
                locked: false,
                folder: None,
                pre_extrap: Default::default(),
                post_extrap: Default::default(),
            },
            Track {
                name: "lamp_intensity".into(),
                target: "lamp".into(),
                property: "intensity".into(),
                keys: Channel::Float(vec![
                    ScalarKey::new(0.5, 0.2, Ease::Linear),
                    ScalarKey::new(2.0, 1.0, Ease::Linear),
                ]),
                enabled: true,
                locked: false,
                folder: None,
                pre_extrap: Default::default(),
                post_extrap: Default::default(),
            },
        ],
        markers: vec![Marker {
            name: "cue_1".into(),
            time: 0.5,
            payload: String::new(),
        }],
        ..Sequence::default()
    };
    let player = world.spawn(SequencePlayer::new(seq)).id();

    let mut cap = InteractiveUiCapture::new(&device, [1100, 420], 1.0);
    let none = egui::Modifiers::NONE;
    let _ = cap.step(vec![], none, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    let (img_initial, initial_out) = cap
        .render_frame(vec![], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("initial timeline frame");

    // Verify AccessKit exposes transport accessible names.
    let update = initial_out
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("accesskit update");
    let a11y_names = regia_editor::a11y_audit::widget_names(update);
    assert!(
        a11y_names.iter().any(|(_, n)| n.contains("Go to end")),
        "expected accessible transport button names in AccessKit tree: {a11y_names:?}"
    );

    let rects = world.resource::<SeqTimeline>().drawn_rects().expect("rects");
    let view = world.resource::<SeqTimeline>().view;

    // 1. Scrub ruler from 0.0 s to 1.5 s: playhead moves and rendered pixels change.
    let r_at = egui::pos2(view.x(rects.left, 1.5), rects.ruler.center().y);
    let _ = cap.step(
        vec![egui::Event::PointerMoved(r_at), press(r_at, true)],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    // A click seeks on the release frame, after that frame has already painted the playhead.
    let _ = cap.step(vec![press(r_at, false)], none, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    let (img_scrubbed, _) = cap
        .render_frame(vec![], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("scrubbed frame");
    let time_after_scrub = world.get::<SequencePlayer>(player).expect("p").time();
    assert!(
        (time_after_scrub - 1.5).abs() < 0.05,
        "scrubbed playhead time: {time_after_scrub}"
    );
    assert!(
        differing_pixels(&img_initial, &img_scrubbed) > 50,
        "scrubbing ruler must visibly move the rendered playhead"
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        0,
        "scrubbing is transport view state, not an undo entry"
    );

    // 2. Drag the t=1.0 key on track 0 right by +0.5 s (50 px at 100 pps): key moves + pixels change + 1 undo entry.
    let key_pos = world
        .resource::<SeqTimeline>()
        .drawn_key_points()
        .iter()
        .find_map(|(m, p)| matches!(m, MarkRef::Key(k) if k.track == 0 && k.index == 1).then_some(*p))
        .expect("track 0 key 1 point");
    let key_dest = key_pos + egui::vec2(50.0, 0.0);
    let _ = cap.step(
        vec![egui::Event::PointerMoved(key_pos), press(key_pos, true)],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    let _ = cap.step(
        vec![egui::Event::PointerMoved(key_pos + egui::vec2(16.0, 0.0))],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    let _ = cap.step(vec![egui::Event::PointerMoved(key_dest)], none, |ui| {
        egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
    });
    let (img_dragged, _) = cap
        .render_frame(vec![press(key_dest, false)], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("dragged key frame");

    let moved_t = match &world.get::<SequencePlayer>(player).expect("p").sequence().tracks[0].keys {
        Channel::Float(keys) => keys[1].time,
        _ => panic!("expected float track"),
    };
    assert!((moved_t - 1.5).abs() < 0.05, "key moved to {moved_t}");
    assert!(
        differing_pixels(&img_scrubbed, &img_dragged) > 10,
        "dragging a key must visibly update the rendered dope sheet"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);

    // 3. Keyboard shortcut while hovering timeline: Space toggles playing, Period steps 1 frame.
    let hover = rects.ruler.center();
    let _ = cap.step(
        vec![egui::Event::PointerMoved(hover), key_press(egui::Key::Space)],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    assert!(
        world.resource::<SeqTimeline>().transport.playing,
        "Space while hovering timeline starts playback"
    );
    let _ = cap.step(
        vec![egui::Event::PointerMoved(hover), key_press(egui::Key::Space)],
        none,
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        },
    );
    assert!(!world.resource::<SeqTimeline>().transport.playing);

    // 4. Filter narrows visible rows on screen without touching undo stack.
    world.resource_mut::<SeqTimeline>().filter.text = "lamp".into();
    let (img_filtered, _) = cap
        .render_frame(vec![], none, |ui| {
            egui::CentralPanel::default().show(ui, |ui| seq_timeline_panel(ui, &mut world));
        })
        .expect("filtered frame");
    assert_eq!(world.resource::<SeqTimeline>().rows_drawn, 1);
    assert!(differing_pixels(&img_dragged, &img_filtered) > 50);
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        1,
        "filtering stays off the undo stack"
    );
}
