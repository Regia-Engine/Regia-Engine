// SPDX-License-Identifier: MPL-2.0
//! Offscreen screenshots of the sequencer's timeline (keyed, audio, sub-sequence and event rows, a
//! marker, the Ripple / Drop / Stretch toolbar) and of the Render movie dialog, rendered headless
//! with `egui-wgpu` (`regia_editor::ui_capture`; lavapipe on CI). Tests drive the sequencer
//! panels without a screen; this puts a picture of each at
//! `target/evidence/seq_panels/` for a visual check, and asserts what the picture must hold (the
//! event row is a row, the panels paint). No golden image: the PNGs are evidence, not a pin.

use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::render_out_job::{RenderMovieDialog, RenderMovieSettings};
use regia_editor::seq_timeline::{SeqTimeline, rows, seq_timeline_panel};
use regia_editor::ui_capture::{png_bytes, render_ui_offscreen};
use regia_framework::sequencer::{
    AudioSection, Channel, Ease, EventKey, Marker, ScalarKey, Sequence, SequencePlayer, SubSection, Track,
};

fn track(name: &str, target: &str, keys: Channel) -> Track {
    Track {
        name: name.into(),
        target: target.into(),
        property: String::new(),
        keys,
        enabled: true,
        locked: false,
        folder: None,
        pre_extrap: Default::default(),
        post_extrap: Default::default(),
    }
}

fn sequence() -> Sequence {
    let mut fade = track(
        "fade",
        "ui",
        Channel::Float(vec![
            ScalarKey::new(0.0, 0.0, Ease::Bezier),
            ScalarKey::new(2.0, 1.0, Ease::Bezier),
            ScalarKey::new(5.0, 0.2, Ease::Bezier),
        ]),
    );
    fade.property = "opacity".into();
    Sequence {
        tracks: vec![
            fade,
            track(
                "music",
                "",
                Channel::Audio(vec![AudioSection::new("chime", 1.0, 3.5)]),
            ),
            track("fx", "", Channel::Sub(vec![SubSection::new("flash", 2.0, 4.0)])),
            track(
                "cues",
                "door",
                Channel::Event(vec![EventKey::new(1.0, "open"), EventKey::new(3.0, "close")]),
            ),
        ],
        markers: vec![Marker {
            name: "go".into(),
            time: 0.5,
            payload: String::new(),
        }],
        ..Sequence::default()
    }
}

fn evidence(name: &str, image: &egui::ColorImage) {
    let out = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/evidence/seq_panels")
        .join(name);
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&out, png_bytes(image).expect("encode")).expect("write the screenshot");
    eprintln!("wrote {}", out.display());
}

/// Pixels that are not the picture's background (the bottom-right corner, which is empty).
fn differing(image: &egui::ColorImage) -> usize {
    let background = image.pixels.last().copied();
    image.pixels.iter().filter(|p| Some(**p) != background).count()
}

fn bright(image: &egui::ColorImage) -> usize {
    image
        .pixels
        .iter()
        .filter(|p| u16::from(p.r()) + u16::from(p.g()) + u16::from(p.b()) > 300)
        .count()
}

#[test]
fn the_timeline_and_the_render_movie_dialog_draw_with_every_row_kind() {
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.init_resource::<UndoStack>();
    app.world_mut().spawn(SequencePlayer::new(sequence()));
    // The event track is a dope-sheet row of its own (KI-AU-017's "event keys are not drawn").
    let listed = rows(&sequence(), &Default::default());
    assert!(
        listed.iter().any(|r| r.label.starts_with("cues (")),
        "the event track has a row: {:?}",
        listed.iter().map(|r| r.label.as_str()).collect::<Vec<_>>()
    );
    assert_eq!(listed.len(), 4, "one row per track");
    let world = app.world_mut();
    let mut timeline = SeqTimeline::default();
    timeline.ripple = true;
    world.insert_resource(timeline);
    let image = render_ui_offscreen(&device, [1100, 420], 1.0, 3, |ui| {
        egui::Frame::central_panel(ui.style()).show(ui, |ui| seq_timeline_panel(ui, world));
    })
    .expect("the timeline renders offscreen");
    evidence("timeline.png", &image);
    assert!(bright(&image) > 3_000, "the timeline did not draw");

    world.insert_resource(RenderMovieDialog {
        open: true,
        whole: true,
        settings: RenderMovieSettings {
            sequence: "assets/cine/intro.seq.ron".into(),
            ..RenderMovieSettings::default()
        },
        error: None,
    });
    let image = render_ui_offscreen(&device, [520, 420], 1.0, 3, |ui| {
        let ctx = ui.ctx().clone();
        regia_editor::render_out_job::window(&ctx, world);
    })
    .expect("the dialog renders offscreen");
    evidence("render_movie_dialog.png", &image);
    // The dialog is dark-on-dark: count the pixels that differ from the empty background.
    assert!(differing(&image) > 6_000, "the Render movie dialog did not draw");
}
