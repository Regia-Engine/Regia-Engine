// SPDX-License-Identifier: MPL-2.0
//! What a viewer of a tutorial sees besides the app: the keys of a call and the pointer. Frames
//! are painted by egui on a manual clock and the painted shapes are looked at; no window, no GPU.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use egui::{Color32, Rect, Shape, pos2, vec2};
use regia_presenter::record::{RecordError, RecordPreset, RecordProfile, TUTORIAL_PROFILE};
use regia_presenter::{Admission, Call, Presenter, register_response};

/// Drawn frames per second of the manual clock.
const FPS: f64 = 30.0;
/// The id the demo button is registered under.
const BUTTON: &str = "scene.save";
/// What the key display shows for it.
const CHORD: &str = "Ctrl+Shift+S";
/// More frames than one call can need.
const MAX_FRAMES: usize = 600;

/// One painted frame.
#[derive(Default)]
struct Seen {
    pointer: bool,
    texts: Vec<String>,
}

impl Seen {
    fn has(&self, text: &str) -> bool {
        self.texts.iter().any(|painted| painted.contains(text))
    }

    fn look(&mut self, shape: &Shape) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| self.look(shape)),
            Shape::Text(text) => self.texts.push(text.galley.text().to_owned()),
            // The pointer's arrow is the one white four-cornered path in these frames.
            Shape::Path(path) => {
                self.pointer |= path.closed && path.points.len() == 4 && path.fill == Color32::WHITE;
            }
            _ => {}
        }
    }
}

struct Stage {
    ctx: egui::Context,
    presenter: Presenter,
    frames: Arc<AtomicU64>,
}

impl Stage {
    fn new(profile: RecordProfile) -> Self {
        let frames = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&frames);
        let presenter = Presenter::with_clock(move || clock.load(Ordering::Relaxed) as f64 / FPS);
        presenter.start(None).expect("start");
        presenter.set_record_profile(Some(profile)).expect("profile");
        Self {
            ctx: egui::Context::default(),
            presenter,
            frames,
        }
    }

    fn now_s(&self) -> f64 {
        self.frames.load(Ordering::Relaxed) as f64 / FPS
    }

    fn draw(&self) -> Seen {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0))),
            time: Some(self.now_s()),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            self.presenter.begin_frame(&ctx);
            egui::CentralPanel::default().show(ui, |ui| {
                register_response(BUTTON, &ui.button("Save"));
            });
            self.presenter.show(&ctx);
        });
        output.textures_delta.clear();
        let mut seen = Seen::default();
        output.shapes.iter().for_each(|clipped| seen.look(&clipped.shape));
        self.frames.fetch_add(1, Ordering::Relaxed);
        seen
    }

    /// Shows `call` until it may run; answers the frames painted while it was held.
    fn perform(&self, call: &Call) -> Vec<Seen> {
        let mut seen = vec![self.draw(), self.draw()];
        for _ in 0..MAX_FRAMES {
            if self.presenter.admit(call) == Admission::Now {
                return seen;
            }
            seen.push(self.draw());
        }
        panic!("the call is admitted within {MAX_FRAMES} frames");
    }
}

fn save(seq: u64) -> Call {
    Call {
        seq,
        what: "Save the level".into(),
        why: None,
        route: vec![BUTTON.into()],
        keys: Some(CHORD.into()),
    }
}

fn profile() -> RecordProfile {
    RecordProfile::named(TUTORIAL_PROFILE, RecordPreset::P1080).expect("the profile exists")
}

#[test]
fn idle_cursor_hides() {
    let profile = profile();
    let idle_s = f64::from(profile.overlay.idle_pointer_s.expect("an idle time"));
    let stage = Stage::new(profile);
    let shown = stage.perform(&save(1));
    assert!(
        shown.iter().any(|seen| seen.pointer),
        "the pointer goes to the button"
    );
    // The arrow has stopped by the time the call runs, so counting from here is generous.
    let stopped_s = stage.now_s();
    let mut last_seen_s = None;
    while stage.now_s() < stopped_s + 2.0 * idle_s {
        let at_s = stage.now_s();
        if stage.draw().pointer {
            last_seen_s = Some(at_s);
        }
    }
    let last_seen_s = last_seen_s.expect("a resting pointer stays for a while");
    assert!(
        last_seen_s <= stopped_s + idle_s,
        "last pointer at {last_seen_s} s, stopped by {stopped_s} s"
    );
    // The next call brings it back.
    let mut second = save(2);
    second.route = vec!["not on screen".into()];
    stage.perform(&second);
    assert!(!stage.draw().pointer, "a background step does not move it");
}

#[test]
fn key_display_shows_the_pressed_keys() {
    let stage = Stage::new(profile());
    let shown = stage.perform(&save(1));
    assert!(shown.iter().any(|seen| seen.has(CHORD)), "the chord is on screen");
    assert!(stage.draw().has(CHORD), "and still is when the call runs");
    let ran_s = stage.now_s();
    while stage.now_s() < ran_s + 2.0 {
        stage.draw();
    }
    assert!(!stage.draw().has(CHORD), "gone 2 s later");
}

#[test]
fn a_clean_plate_paces_the_calls_the_same() {
    let with = Stage::new(profile());
    let mut plain = profile();
    plain.overlay.captions = false;
    plain.overlay.keys = false;
    let without = Stage::new(plain);
    let (with_frames, without_frames) = (with.perform(&save(1)), without.perform(&save(1)));
    assert_eq!(with_frames.len(), without_frames.len());
    assert!(with_frames.iter().any(|seen| seen.has("Save the level")));
    for (index, (a, b)) in with_frames.iter().zip(&without_frames).enumerate() {
        assert_eq!(a.pointer, b.pointer, "frame {index}");
        assert!(!b.has(CHORD) && !b.has("Save the level"), "frame {index}");
    }
}

#[test]
fn a_profile_ends_with_its_lease_and_puts_the_overlay_back() {
    let presenter = Presenter::new();
    let before = presenter.overlay();
    presenter.start(None).expect("start");
    let profile = RecordProfile {
        lease: Duration::from_secs(5),
        ..profile()
    };
    presenter.set_record_profile(Some(profile)).expect("profile");
    assert_eq!(presenter.record_view(), Some(profile.view()));
    assert_ne!(presenter.overlay(), before);
    let now = Instant::now();
    presenter.check_profile(now + Duration::from_secs(1));
    assert_eq!(presenter.record_profile(), Some(profile), "the lease still runs");
    presenter.check_profile(now + Duration::from_secs(60));
    assert_eq!(presenter.record_profile(), None);
    assert_eq!(presenter.record_view(), None);
    assert_eq!(presenter.overlay(), before);
    assert!(!presenter.is_active(), "nobody is left to pace");
}

#[test]
fn stopping_the_presenter_ends_the_profile() {
    let presenter = Presenter::new();
    let before = presenter.overlay();
    presenter.start(None).expect("start");
    presenter.set_record_profile(Some(profile())).expect("profile");
    presenter.stop();
    assert_eq!(presenter.record_profile(), None);
    assert_eq!(presenter.overlay(), before);
}

#[test]
fn a_hold_needs_a_recording() {
    let presenter = Presenter::new();
    presenter.start(None).expect("start");
    assert_eq!(presenter.record_hold(1.0), Err(RecordError::NotRecording));
}
