// SPDX-License-Identifier: MPL-2.0
//! Tests of `--record`: pages filmed in this process, through the real agent dispatcher, presenter
//! and video encoder. A flat picture stands in for the editor's window, since the presenter searches
//! the drawn texts, not the pixels, for private ones.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::tutorial::page::tutorial_page;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_app::prelude::{App, MinimalPlugins};
use regia_cli::walkthrough::{published, rerun};
use regia_media::container::{Demuxer, MkvDemuxer};
use regia_presenter::agent::agent_presenter;
use regia_presenter::{FilmClock, FilmStep, Picture, Presenter, RecordState, TargetKind, register_rect};
use regia_test_utils::TempDir;
use serde_json::{Value, json};

use super::footage::{self, Private, RecordingReport, private_texts};
use super::record::{Filming, RECORD_EDITOR_ENDED, RECORD_NO_EDITOR, RECORD_PRIVACY, StepSpan, Take};
use super::release::ReleaseId;
use super::retake::States;
use super::steps::{Driver, Limits, Status, StepError, StepReport, Stretch, run_stretch};
use super::tutorial::{Plan, Studio, Tutorial, film};
use super::*;

/// Three steps: a project, and two calls every agent host answers.
const PAGE: &str = r#"# Tutorial: three steps

Intro.

## Step 1: a project

Make a project for the demo.

```sh,tutorial=project
regia new "Demo"
cd demo
```

## Step 2: look it up

Ask what the first code means & read the <short> answer.

```sh,tutorial=first
regia agent call errors.explain '{"code":"F0012"}'
```

## Step 3: another one

Ask for a second code.

```sh,tutorial=second
regia agent call errors.explain '{"code":"F0002"}'
```
"#;

/// A bound on a hang: the encoder may be slow on a loaded machine.
const HANG: Duration = Duration::from_secs(600);

const LIMITS: Limits = Limits {
    until_calls: 10,
    until_eager: 10,
    until_pause: Duration::ZERO,
    until_bound: Duration::from_secs(60),
};

/// An app with the agent and a filmed presenter, driven frame by frame while a call waits.
struct Desk {
    app: App,
    ctx: egui::Context,
    presenter: Presenter,
    clock: FilmClock,
    inbox: Sender<Inbound>,
    replies: Receiver<Response>,
    reply: Sender<Response>,
    next_id: u64,
    projects: PathBuf,
    cwd: PathBuf,
    running: bool,
    commands: Vec<String>,
    /// Every call's method and the answer deadline it asks for.
    deadlines: Vec<(String, Option<u64>)>,
    /// Questions about the film since the last pause, and the most there were of them.
    questions: (usize, usize),
    /// How often the recorder paused.
    pauses: usize,
    /// The control of the pages' calls: where it is, and the gray it is painted in.
    control: Option<(egui::Rect, u8)>,
    /// Every so many frames of the loop the encoder is behind and the film stands still; 0: never.
    behind_every: usize,
    /// Frames of the loop so far.
    looped: usize,
    /// Whether the frames of the film are handed to the encoder. Their numbers do not need it.
    encodes: bool,
}

impl Desk {
    /// An app whose project is `projects/demo`, which the page's first step makes.
    fn new(projects: &Path) -> Self {
        let project = projects.join("demo");
        let (presenter, clock) = Presenter::filmed();
        let mut app = App::new();
        app.add_plugins(MinimalPlugins).add_plugins(AgentPlugin);
        app.finish_plugins();
        let (inbox, inbox_rx) = unbounded();
        app.insert_resource(AgentInbox(inbox_rx));
        app.insert_resource(AgentSettings {
            project_dir: Some(project),
        });
        app.insert_resource(AgentPermissions {
            config: AgentConfig {
                rate_limit_per_second: u32::MAX,
                ..AgentConfig::default()
            },
            source: None,
        });
        app.insert_resource(agent_presenter(&presenter, None));
        app.update();
        let (reply, replies) = unbounded();
        Self {
            app,
            ctx: egui::Context::default(),
            presenter,
            clock,
            inbox,
            replies,
            reply,
            next_id: 0,
            projects: projects.to_path_buf(),
            cwd: projects.to_path_buf(),
            running: false,
            commands: Vec::new(),
            deadlines: Vec::new(),
            questions: (0, 0),
            pauses: 0,
            control: None,
            behind_every: 0,
            looped: 0,
            encodes: true,
        }
    }

    /// One frame of the editor's loop.
    fn frame(&mut self) {
        self.looped += 1;
        let recording = self.presenter.record_status().state == RecordState::Recording;
        let behind = recording && self.behind_every > 0 && self.looped.is_multiple_of(self.behind_every);
        let step = if behind {
            FilmStep::Still
        } else {
            self.clock.advance(Duration::from_millis(16), false)
        };
        self.app.update();
        let (width, height) = self
            .presenter
            .record_view()
            .map_or((640, 360), |view| view.pixels());
        let size = egui::vec2(width as f32, height as f32);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(self.clock.seconds()),
            ..Default::default()
        };
        let presenter = &self.presenter;
        let control = self.control;
        let mut output = self.ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            presenter.begin_frame(&ctx);
            if let Some((rect, _)) = control {
                let layer = egui::LayerId::background();
                register_rect(&ctx, "errors.explain", rect, layer, TargetKind::Control);
            }
            presenter.show(&ctx);
        });
        output.textures_delta.clear();
        let slot = self.presenter.frame_due();
        if !self.encodes {
            return;
        }
        if let Some(slot) = slot {
            let mut pixels = vec![40; width as usize * height as usize * 4];
            if let Some((rect, gray)) = control {
                for y in rect.min.y as usize..rect.max.y as usize {
                    let row = y * width as usize;
                    let (left, right) = (rect.min.x as usize, rect.max.x as usize);
                    pixels[(row + left) * 4..(row + right) * 4].fill(gray);
                }
            }
            self.presenter.offer_frame(
                slot,
                Picture::Rgba {
                    width,
                    height,
                    pixels,
                },
            );
        } else if step == FilmStep::Still {
            // The encoder is behind.
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Driver for Desk {
    fn cli(&mut self, args: &[String]) -> Result<(), StepError> {
        self.commands.push(args.join(" "));
        if args.first().is_some_and(|a| a == "new") {
            let project = self.projects.join("demo");
            std::fs::create_dir_all(&project).expect("the project folder");
            std::fs::write(project.join("Regia.toml"), "").expect("the project file");
        }
        Ok(())
    }

    fn cd(&mut self, dir: &str) -> Result<(), StepError> {
        self.cwd = self.projects.join(dir);
        Ok(())
    }

    fn call(&mut self, method: &str, mut params: Value, caption: &str) -> Result<Value, StepError> {
        self.running = true;
        self.deadlines
            .push((method.to_owned(), params["timeout_ms"].as_u64()));
        if matches!(method, "presenter.record_hold" | "presenter.record_stop") {
            self.questions.0 += 1;
            self.questions.1 = self.questions.1.max(self.questions.0);
        }
        if method == "agent.shutdown" {
            self.running = false;
            return Ok(json!({}));
        }
        if let Some(object) = params.as_object_mut() {
            object.entry("reason").or_insert_with(|| json!(caption));
        }
        self.next_id += 1;
        let sent = self.inbox.send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(self.next_id)),
                method: method.into(),
                params,
            },
            reply: self.reply.clone(),
        });
        assert!(sent.is_ok(), "inbox open");
        let started = Instant::now();
        let answer = loop {
            self.frame();
            if let Ok(answer) = self.replies.try_recv() {
                break answer;
            }
            assert!(started.elapsed() < HANG, "{method} is answered");
        };
        if let Some(error) = answer.error {
            let code = error.data.as_ref().and_then(|d| d["code"].as_str());
            return Err(StepError::new(code.unwrap_or("rpc"), error.message.clone()));
        }
        Ok(answer.result.expect("a result"))
    }

    fn pause(&mut self, time: Duration) {
        self.questions.0 = 0;
        self.pauses += 1;
        for _ in 0..time.as_millis() / 16 {
            self.frame();
        }
    }

    fn mutating(&mut self, method: &str) -> Result<Option<bool>, StepError> {
        Ok(regia_agent::schema::method(method).map(|m| m.mutating))
    }

    fn screenshot(&mut self) -> Result<Option<Vec<u8>>, StepError> {
        Ok(None)
    }

    fn running(&self) -> bool {
        self.running
    }

    fn folder(&self) -> &Path {
        &self.cwd
    }

    fn mark_log(&mut self) {}

    fn log_since_mark(&self) -> Vec<String> {
        Vec::new()
    }
}

fn tutorial(text: &str) -> Tutorial {
    Tutorial {
        id: "demo".into(),
        page: "book/tutorials/demo.md".into(),
        content: tutorial_page(text).expect("parses").expect("has steps"),
    }
}

fn release() -> ReleaseId {
    ReleaseId {
        folder: "release".into(),
        version: "9.8.7".into(),
        commit: None,
        stamp_source: "none".into(),
        editor: "regia-editor".into(),
        regia: "regia".into(),
    }
}

/// The take of the default flags with `change` made to them.
fn take(change: impl FnOnce(&mut Args)) -> Take {
    let mut args = Args {
        record: true,
        fps: Some(5),
        reading_speed: Some(400),
        ..Args::default()
    };
    change(&mut args);
    Take::from_options(&args.options())
        .expect("valid")
        .expect("a take")
}

/// What a filmed page left.
struct Shoot {
    steps: Vec<StepReport>,
    result: Result<RecordingReport, StepError>,
    desk: Desk,
}

/// A folder for a run: `projects`, `home` and `out`.
fn folders(tag: &str) -> TempDir {
    let root = TempDir::new(tag);
    for name in ["projects", "home", "out"] {
        std::fs::create_dir_all(root.path().join(name)).expect("a folder");
    }
    root
}

/// Films the steps of `page` from number `first` on, the last one included.
fn shoot(root: &Path, page: &Tutorial, take: &Take, private: &[Private], first: usize) -> Shoot {
    let mut desk = Desk::new(&root.join("projects"));
    let texts: Vec<String> = private.iter().map(|p| p.text.clone()).collect();
    let out = root.join("out");
    let mut filming = Filming::new(&mut desk, take, &texts, &take.file_stem(&page.id), first, None);
    let stretch = Stretch {
        first: 0,
        last: usize::MAX,
        vars: BTreeMap::new(),
    };
    let steps = run_stretch(&page.content, &mut filming, &LIMITS, None, stretch);
    let passed = steps.iter().all(|s| s.status == Status::Pass);
    let result = match filming.finish(passed) {
        Ok(Some(film)) => footage::write(&out, page, &release(), take, &film, &steps, private),
        Ok(None) => Err(StepError::new(RECORD_NO_EDITOR, "nothing filmed")),
        Err(error) => Err(error),
    };
    Shoot { steps, result, desk }
}

fn side_file(root: &Path, recording: &RecordingReport) -> Value {
    let text = std::fs::read_to_string(root.join("out").join(&recording.side_file)).expect("the side file");
    serde_json::from_str(&text).expect("JSON")
}

/// Width, height, frame rate and number of pictures of a video.
fn shape(path: &Path) -> (u32, u32, f64, u64) {
    let mut file = MkvDemuxer::open(File::open(path).expect("the video")).expect("a WebM file");
    let info = file.probe().expect("its tracks");
    let track = info.video_track().expect("a video track").clone();
    let video = track.video.expect("its size");
    let mut pictures = 0;
    while let Some(packet) = file.next_packet().expect("a packet") {
        pictures += u64::from(packet.track == track.number);
    }
    (
        video.width,
        video.height,
        track.frame_rate.expect("a rate"),
        pictures,
    )
}

/// The files in the report folder and in the project's recording folder.
fn files_left(root: &Path) -> Vec<String> {
    let folders = [
        root.join("out"),
        root.join("projects/demo").join(super::record::TAKE_FOLDER),
    ];
    let entries = folders.iter().filter_map(|f| std::fs::read_dir(f).ok()).flatten();
    entries
        .map(|e| e.expect("an entry").file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn recording_has_the_requested_shape() {
    let root = folders("record_shape");
    let take = take(|args| args.fps = Some(30));
    let shoot = shoot(root.path(), &tutorial(PAGE), &take, &[], 0);
    let recording = shoot.result.expect("a recording");
    assert!(shoot.steps.iter().all(|s| s.status == Status::Pass));
    let (width, height, rate, pictures) = shape(&root.path().join("out").join(&recording.video));
    assert_eq!((width, height), (1920, 1080));
    assert!((rate - 30.0).abs() < 0.01, "{rate} frames per second");
    let side = side_file(root.path(), &recording);
    assert_eq!(side["fps"], json!(30));
    assert_eq!((&side["width"], &side["height"]), (&json!(1920), &json!(1080)));
    let last = side["steps"].as_array().expect("steps").last().expect("a step");
    for frames in [
        side["frames"].as_u64(),
        last["end_frame"].as_u64(),
        Some(recording.frames),
    ] {
        let frames = frames.expect("a number");
        assert!(
            frames.abs_diff(pictures) <= 1,
            "{frames} frames noted, {pictures} in the video"
        );
    }
}

#[test]
fn step_times_are_ordered_and_complete() {
    let root = folders("record_times");
    let (page, take) = (tutorial(PAGE), take(|_| {}));
    let shoot = shoot(root.path(), &page, &take, &[], 0);
    let recording = shoot.result.expect("a recording");
    let side = side_file(root.path(), &recording);
    let steps = side["steps"].as_array().expect("steps");
    let ids: Vec<_> = steps.iter().map(|s| s["id"].as_str().expect("an id")).collect();
    assert_eq!(ids, ["project", "first", "second"]);
    let captions = std::fs::read_to_string(root.path().join("out").join(&recording.captions)).expect("vtt");
    assert!(captions.starts_with("WEBVTT\n\n"));
    assert!(
        captions.contains("means &amp; read the &lt;short&gt; answer."),
        "{captions}"
    );
    assert_eq!(captions.matches(" --> ").count(), 3);
    let mut border = 0;
    for (step, source) in steps.iter().zip(&page.content.steps) {
        let frame = |key: &str| step[key].as_u64().expect("a frame");
        let (start, end) = (frame("start_frame"), frame("end_frame"));
        assert_eq!(start, border, "a step starts where the one before it ends");
        assert!(end - start >= take.reading_frames(source), "{step}");
        assert_eq!(step["text"], json!(source.text));
        let stamp = |key: &str| {
            let ms = (step[key].as_f64().expect("seconds") * 1000.0).round() as u64;
            format!("00:{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
        };
        let cue = format!("\n{}\n{} --> {}\n", source.id, stamp("start_s"), stamp("end_s"));
        assert!(captions.contains(&cue), "no cue {cue:?} in {captions}");
        assert!((step["start_s"].as_f64().expect("seconds") - start as f64 / 5.0).abs() < 0.001);
        border = end;
    }
    assert_eq!(side["frames"], json!(border));
}

#[test]
fn questions_about_the_film_are_paused_between() {
    let root = folders("record_pace");
    // Six words read at 60 a minute: the first step lasts 30 frames, and no call fills them.
    let take = take(|args| args.reading_speed = Some(60));
    let shoot = shoot(root.path(), &tutorial(PAGE), &take, &[], 0);
    shoot.result.expect("a recording");
    let Desk {
        questions, pauses, ..
    } = shoot.desk;
    // A pause and the question after it take four or five frames.
    assert!(pauses >= 6, "the film is waited for: {pauses} pauses");
    // The end of one step and the start of the next follow each other without a wait; a loop that
    // asks once per frame would use up the editor's calls per second.
    let most = questions.1;
    assert!(most <= 8, "{most} questions in a row");
}

/// The editor gives up on a call after 30 s unless it asks for more. Its first picture can take
/// longer than that, and so can the pictures of a call that the presenter shows.
#[test]
fn the_recorders_calls_wait_for_slow_pictures() {
    let root = folders("record_patience");
    let shoot = shoot(root.path(), &tutorial(PAGE), &take(|_| {}), &[], 0);
    shoot.result.expect("a recording");
    let (own, page): (Vec<_>, Vec<_>) = shoot
        .desk
        .deadlines
        .iter()
        .partition(|(method, _)| method.starts_with("presenter."));
    assert!(own.iter().any(|(method, _)| method == "presenter.record_profile"));
    for (method, deadline) in own {
        assert_eq!(*deadline, Some(600_000), "{method}");
    }
    assert!(!page.is_empty(), "the page calls the editor too");
    for (method, deadline) in page {
        assert_eq!(*deadline, Some(600_000), "{method}");
    }
}

#[test]
fn a_filmed_call_keeps_the_limit_its_page_sets() {
    let text = PAGE.replace(r#"{"code":"F0012"}"#, r#"{"code":"F0012","timeout_ms":5000}"#);
    assert_ne!(text, PAGE);
    let root = folders("record_own_limit");
    let shoot = shoot(root.path(), &tutorial(&text), &take(|_| {}), &[], 0);
    shoot.result.expect("a recording");
    let page = shoot.desk.deadlines.iter().filter(|(m, _)| m == "errors.explain");
    let limits: Vec<_> = page.map(|(_, deadline)| *deadline).collect();
    assert_eq!(limits, [Some(5000), Some(600_000)]);
}

#[test]
fn a_caption_of_the_page_leaves_nothing_unsaved() {
    let caption = "regia agent call presenter.caption '{\"text\":\"Look here\"}'\n```\n\n## Step 3";
    let text = PAGE.replace("```\n\n## Step 3", caption);
    assert_ne!(text, PAGE);
    let root = folders("record_caption");
    let page = tutorial(&text);
    let states = States::new(
        &root.path().join("states"),
        &page.content,
        &release(),
        &root.path().join("home"),
        &root.path().join("projects"),
    )
    .expect("states");
    let projects = std::fs::canonicalize(root.path().join("projects")).expect("resolves");
    let mut desk = Desk::new(&projects);
    let take = take(|_| {});
    let mut filming = Filming::new(&mut desk, &take, &[], "demo", 0, Some(states));
    let all = Stretch {
        first: 0,
        last: usize::MAX,
        vars: BTreeMap::new(),
    };
    let steps = run_stretch(&page.content, &mut filming, &LIMITS, None, all);
    assert!(steps.iter().all(|s| s.status == Status::Pass), "{steps:?}");
    filming.finish(true).expect("films").expect("a video");
    let again = States::new(
        &root.path().join("states"),
        &page.content,
        &release(),
        &root.path().join("home"),
        &root.path().join("projects"),
    )
    .expect("states");
    assert_eq!(
        again.find(&page.content, 2).index,
        2,
        "the state after the caption is kept"
    );
}

#[test]
fn clean_plate_is_aligned() {
    let filmed = |tag: &str, no_overlay: bool| {
        let root = folders(tag);
        let take = take(|args| args.no_overlay = no_overlay);
        let recording = shoot(root.path(), &tutorial(PAGE), &take, &[], 0)
            .result
            .expect("a recording");
        let side = side_file(root.path(), &recording);
        assert_eq!(side["overlay"], json!(!no_overlay));
        let borders: Vec<u64> = side["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|s| s["end_frame"].as_u64().expect("a frame"))
            .collect();
        let pictures = shape(&root.path().join("out").join(&recording.video)).3;
        (recording, borders, pictures)
    };
    let (with, borders, pictures) = filmed("record_overlay", false);
    let (without, clean_borders, clean_pictures) = filmed("record_clean", true);
    assert_eq!(with.video, "demo.webm");
    assert_eq!(without.video, "demo.no-overlay.webm");
    assert_eq!((with.frames, pictures), (without.frames, clean_pictures));
    assert_eq!(borders, clean_borders);
}

#[test]
fn an_encoder_that_falls_behind_changes_no_frame_number() {
    let frames = |behind_every: usize| {
        let root = folders("record_behind");
        let mut desk = Desk::new(&root.path().join("projects"));
        (desk.behind_every, desk.encodes) = (behind_every, false);
        let (page, take) = (tutorial(PAGE), take(|_| {}));
        let mut filming = Filming::new(&mut desk, &take, &[], "demo", 0, None);
        let stretch = Stretch {
            first: 0,
            last: usize::MAX,
            vars: BTreeMap::new(),
        };
        let steps = run_stretch(&page.content, &mut filming, &LIMITS, None, stretch);
        assert!(steps.iter().all(|s| s.status == Status::Pass), "{steps:?}");
        drop(filming);
        desk.presenter.record_status().frames
    };
    let steady = frames(0);
    assert!(steady > 0);
    let slowed: Vec<u64> = (2..=9).map(frames).collect();
    assert_eq!(slowed, [steady; 8]);
}

#[test]
fn privacy_canary_fails_the_run() {
    let caller = BTreeMap::from([("HOME".to_owned(), "/home/canary-person".to_owned())]);
    let private = private_texts(&caller, None);
    assert_eq!(private.len(), 1);
    let planted = PAGE.replace(
        "Ask for a second code.",
        "Open /home/canary-person/notes and read them.",
    );
    // With captions the text is drawn; without them it would stand in the files beside the video.
    for (tag, no_overlay) in [("record_privacy", false), ("record_privacy_clean", true)] {
        let root = folders(tag);
        let take = take(|args| args.no_overlay = no_overlay);
        let shoot = shoot(root.path(), &tutorial(&planted), &take, &private, 0);
        let error = shoot.result.expect_err("a private text");
        assert_eq!(error.code, RECORD_PRIVACY, "{error:?}");
        assert!(!error.message.contains("canary-person"), "{}", error.message);
        assert_eq!(files_left(root.path()), Vec::<String>::new());
        assert!(!shoot.desk.presenter.is_active());
    }
}

#[test]
fn profile_is_restored() {
    // After a success.
    let root = folders("record_restored");
    let shoot = shoot(root.path(), &tutorial(PAGE), &take(|_| {}), &[], 0);
    let before = Presenter::new().overlay();
    shoot.result.expect("a recording");
    let presenter = &shoot.desk.presenter;
    assert_eq!(presenter.record_view(), None);
    assert_eq!(presenter.record_profile(), None);
    assert_eq!(presenter.overlay(), before);
    assert!(!presenter.is_active());

    // After a step that failed; what was filmed until then is kept, and says that it is not whole.
    let root = folders("record_restored_failure");
    let failing = PAGE.replace("F0002\"}'", "F0002\"}'  # expect /code == \"other\"");
    let shoot = self::shoot(root.path(), &tutorial(&failing), &take(|_| {}), &[], 0);
    assert_eq!(shoot.steps[2].status, Status::Fail);
    let recording = shoot.result.expect("the part before the failure");
    assert_eq!(side_file(root.path(), &recording)["complete"], json!(false));
    assert_eq!(shoot.desk.presenter.record_view(), None);
    assert_eq!(shoot.desk.presenter.overlay(), before);

    // After a runner that was killed: nobody ends the profile, so its lease does.
    let root = folders("record_restored_kill");
    let mut desk = Desk::new(&root.path().join("projects"));
    let (page, take) = (tutorial(PAGE), take(|_| {}));
    let mut filming = Filming::new(&mut desk, &take, &[], "demo", 0, None);
    let stretch = Stretch {
        first: 0,
        last: 1,
        vars: BTreeMap::new(),
    };
    run_stretch(&page.content, &mut filming, &LIMITS, None, stretch);
    drop(filming);
    assert!(desk.presenter.record_view().is_some(), "still filming");
    let lease = desk.presenter.record_profile().expect("a profile").lease;
    desk.presenter.check_profile(Instant::now() + lease * 2);
    assert_eq!(desk.presenter.record_view(), None);
    assert_eq!(desk.presenter.overlay(), before);
    assert!(!desk.presenter.is_active());
}

#[test]
fn a_page_of_commands_alone_is_filmed_at_its_end() {
    let root = folders("record_commands");
    let end = PAGE.find("## Step 2").expect("a second step");
    let page = tutorial(&PAGE[..end]);
    let shoot = shoot(root.path(), &page, &take(|_| {}), &[], 0);
    let recording = shoot.result.expect("a recording");
    let side = side_file(root.path(), &recording);
    assert_eq!(side["steps"].as_array().map(Vec::len), Some(1));
    assert!(recording.frames >= 5);
}

#[test]
fn a_page_that_ends_its_editor_is_filmed_until_then() {
    let shutdown = "regia agent call agent.shutdown";
    let root = folders("record_shutdown");
    let text = PAGE.to_owned()
        + "\n## Step 4: close\n\nClose the editor.\n\n```sh,tutorial=close\n"
        + shutdown
        + "\n```\n\n## Step 5: list\n\nList the files.\n\n```sh,tutorial=list\nregia new \"Demo\"\n```\n";
    let filmed = shoot(root.path(), &tutorial(&text), &take(|_| {}), &[], 0);
    let recording = filmed.result.expect("a recording");
    let side = side_file(root.path(), &recording);
    let shown: Vec<_> = side["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|s| s["filmed"].as_bool())
        .collect();
    assert_eq!(shown, [true, true, true, true, false].map(Some));

    // A second editor cannot be part of the same video.
    let root = folders("record_second_editor");
    let text = text.replace(
        "regia new \"Demo\"\n```\n",
        "regia agent call errors.explain '{\"code\":\"F0012\"}'\n```\n",
    );
    assert_eq!(
        text.matches("F0012").count(),
        2,
        "steps 2 and 5 of the changed page"
    );
    let filmed = shoot(root.path(), &tutorial(&text), &take(|_| {}), &[], 0);
    let error = filmed.result.expect_err("two editors");
    assert_eq!(error.code, RECORD_EDITOR_ENDED);
}

#[test]
fn a_retake_starts_from_the_saved_state_and_films_one_step() {
    let root = folders("record_retake");
    let path = |name: &str| root.path().join(name);
    let page = tutorial(PAGE);
    let states = |home: &str, projects: &str| {
        States::new(
            &path("states"),
            &page.content,
            &release(),
            &path(home),
            &path(projects),
        )
        .expect("states")
    };
    // The full run keeps the project as it is before each step.
    let full = take(|_| {});
    let projects = std::fs::canonicalize(path("projects")).expect("resolves");
    let mut desk = Desk::new(&projects);
    let kept = Some(states("home", "projects"));
    let mut filming = Filming::new(&mut desk, &full, &[], "demo", 0, kept);
    let all = Stretch {
        first: 0,
        last: usize::MAX,
        vars: BTreeMap::new(),
    };
    run_stretch(&page.content, &mut filming, &LIMITS, None, all);
    filming.finish(true).expect("films").expect("a video");

    // The retake gets that project in new folders.
    for name in ["again/home", "again/projects"] {
        std::fs::create_dir_all(path(name)).expect("a folder");
    }
    let again = states("again/home", "again/projects");
    let start = again.find(&page.content, 2);
    assert_eq!((start.index, start.folder.as_str()), (2, "demo"));
    again.restore(&start).expect("restores");
    assert!(path("again/projects/demo/Regia.toml").is_file());
    let recordings = path("again/projects/demo").join(super::record::TAKE_FOLDER);
    assert!(!recordings.exists(), "a state holds no video");

    let retake = take(|args| {
        args.retake = Some("second".into());
        args.tutorials = vec!["demo".into()];
    });
    let projects = std::fs::canonicalize(path("again/projects")).expect("resolves");
    let mut desk = Desk::new(&projects);
    desk.cd(&start.folder).expect("the project");
    let mut filming = Filming::new(&mut desk, &retake, &[], "demo.take-second", 2, None);
    let one = Stretch {
        first: 2,
        last: 2,
        vars: start.vars.clone(),
    };
    let steps = run_stretch(&page.content, &mut filming, &LIMITS, None, one);
    let film = filming.finish(true).expect("films").expect("a video");
    let ran: Vec<_> = steps.iter().map(|s| s.status).collect();
    assert_eq!(ran, [Status::Skipped, Status::Skipped, Status::Pass]);
    assert_eq!(
        film.steps,
        [StepSpan {
            index: 2,
            start: 0,
            end: film.frames,
            filmed: true,
            highlight: None,
            corner: None,
        }]
    );
    assert!(desk.commands.is_empty(), "the project is not made again");
    let recording = footage::write(&path("out"), &page, &release(), &retake, &film, &steps, &[]);
    let side = side_file(root.path(), &recording.expect("the files"));
    assert_eq!(
        side["complete"],
        json!(true),
        "the skipped steps are not its work"
    );
    assert_eq!(side["retake"], json!("second"));

    // A changed page does not use the states of the old one, one with the same calls does.
    let changed = tutorial(&PAGE.replace("F0012", "F0011"));
    let other = |page: &Tutorial| {
        let folders = (path("again/home"), path("again/projects"));
        States::new(&path("states"), &page.content, &release(), &folders.0, &folders.1)
            .expect("states")
            .find(&page.content, 2)
            .index
    };
    assert_eq!(other(&changed), 1);
    let reworded = tutorial(&PAGE.replace("Intro.", "Intro.\n\nMore words."));
    assert_eq!(other(&reworded), 2);
}

#[test]
fn a_state_whose_values_are_used_later_is_passed_over() {
    let text = r#"# Tutorial: values

## Step 1: make

Make a project.

```sh,tutorial=make
regia new "Demo"
```

## Step 2: spawn

Place a crate.

```sh,tutorial=spawn
CRATE=$(regia agent call editor.spawn '{"name":"Crate"}' | jq .entity)
```

## Step 3: read

Read it.

```sh,tutorial=read
regia agent call editor.get '{"entity":'"$CRATE"'}'
```

## Step 4: play

Play.

```sh,tutorial=play
regia agent call editor.play_state
```

## Step 5: back

Take it back.

```sh,tutorial=back
regia agent call editor.undo
```
"#;
    let root = folders("record_states");
    let page = tutorial(text);
    let path = |name: &str| root.path().join(name);
    let states = States::new(
        &path("states"),
        &page.content,
        &release(),
        &path("home"),
        &path("projects"),
    )
    .expect("states");
    assert_eq!(states.find(&page.content, 3).index, 0, "nothing is kept yet");
    let projects = std::fs::canonicalize(path("projects")).expect("resolves");
    let crate_kept = BTreeMap::from([("CRATE".to_owned(), "7".to_owned())]);
    states.save(1, &projects, &BTreeMap::new()).expect("saves");
    for index in 2..5 {
        states.save(index, &projects, &crate_kept).expect("saves");
    }
    assert_eq!(states.find(&page.content, 2).index, 1, "the id is made again");
    let start = states.find(&page.content, 3);
    assert_eq!((start.index, &start.vars), (3, &crate_kept));
    assert_eq!(
        states.find(&page.content, 4).index,
        0,
        "an undo needs the edits before it"
    );
    states.clear().expect("clears");
    assert_eq!(states.find(&page.content, 3).index, 0);
}

#[test]
fn a_state_leaves_out_what_belongs_to_the_running_editor() {
    let root = folders("record_session");
    let page = tutorial(PAGE);
    let path = |name: &str| root.path().join(name);
    let state = path("projects/demo/.regia");
    for (folder, file) in [
        ("agent", "token"),
        ("autosave", "main.ron"),
        ("editor", "layout.ron"),
    ] {
        std::fs::create_dir_all(state.join(folder)).expect("a folder");
        std::fs::write(state.join(folder).join(file), "x").expect("a file");
    }
    let autosave = path("projects/demo/assets/autosave");
    std::fs::create_dir_all(&autosave).expect("a folder");
    std::fs::write(autosave.join("point.ron"), "x").expect("a file");
    let states = |home: &str, projects: &str| {
        let (home, projects) = (path(home), path(projects));
        States::new(&path("states"), &page.content, &release(), &home, &projects).expect("states")
    };
    let projects = std::fs::canonicalize(path("projects")).expect("resolves");
    states("home", "projects")
        .save(1, &projects, &BTreeMap::new())
        .expect("saves");

    for name in ["again/home", "again/projects"] {
        std::fs::create_dir_all(path(name)).expect("a folder");
    }
    let again = states("again/home", "again/projects");
    let start = again.find(&page.content, 1);
    assert_eq!(start.index, 1);
    again.restore(&start).expect("restores");
    let copy = path("again/projects/demo");
    assert!(copy.join(".regia/editor/layout.ron").is_file());
    assert!(
        !copy.join(".regia/agent").exists(),
        "the token is of the old editor"
    );
    assert!(
        !copy.join(".regia/autosave").exists(),
        "nothing is offered for recovery"
    );
    assert!(
        copy.join("assets/autosave/point.ron").is_file(),
        "only the editor's own folder"
    );
}

#[test]
fn record_flags_choose_the_take() {
    let vertical = take(|args| {
        args.size = Some("4K".into());
        args.vertical = true;
    });
    assert_eq!(vertical.preset, "vertical_2160p");
    let plain = Take::from_options(&Options {
        record: true,
        ..Options::default()
    });
    let plain = plain.expect("valid").expect("a take");
    assert_eq!(
        (plain.preset, plain.fps, plain.words_per_minute),
        ("1080p", 30, 150)
    );
    let mut step = tutorial(PAGE).content.steps.remove(0);
    step.text = ["word"; 25].join(" ");
    assert_eq!(plain.reading_frames(&step), 300, "25 words at 150 a minute");
    step.text.clear();
    assert_eq!(plain.reading_frames(&step), 30, "at least a second");

    let record = || Args {
        record: true,
        ..Args::default()
    };
    let refused = [
        Args {
            fps: Some(30),
            ..Args::default()
        },
        Args {
            no_overlay: true,
            ..Args::default()
        },
        Args {
            no_gpu: true,
            ..record()
        },
        Args {
            fps: Some(61),
            ..record()
        },
        Args {
            size: Some("720p".into()),
            ..record()
        },
        Args {
            reading_speed: Some(10),
            ..record()
        },
        Args {
            retake: Some("wait".into()),
            ..record()
        },
    ];
    for args in &refused {
        assert!(Take::from_options(&args.options()).is_err(), "{args:?}");
    }
}

/// Where the pages' control is.
fn control() -> egui::Rect {
    egui::Rect::from_min_size(egui::pos2(160.0, 240.0), egui::vec2(320.0, 80.0))
}

/// A published copy of [`PAGE`] with its recording and a manifest, in `root/published`. The control is
/// painted in `gray`.
fn publish(root: &Path, gray: u8) -> PathBuf {
    let page = tutorial(PAGE);
    let take = take(|_| {});
    let mut desk = Desk::new(&root.join("projects"));
    desk.control = Some((control(), gray));
    let out = root.join("published");
    std::fs::create_dir_all(&out).expect("a folder");
    let studio = Studio {
        take: take.clone(),
        private: Vec::new(),
    };
    let (steps, footage, error) = film(&page, &studio, Plan::whole(), &mut desk, &LIMITS, &out);
    assert_eq!(error, None);
    let footage = footage.expect("a video");
    footage::write(&out, &page, &release(), &take, &footage, &steps, &[]).expect("the files");
    std::fs::write(out.join("demo.md"), PAGE).expect("the page");
    let manifest = json!({
        "schema": 1,
        "kind": "regia_published_tutorials",
        "tutorials": [{
            "id": "demo",
            "page": "demo.md",
            "release": { "version": "9.8.7", "commit": null },
            "recording": "demo.webm",
            "side_file": "demo.json",
        }],
    });
    let path = out.join("published.json");
    std::fs::write(&path, manifest.to_string()).expect("the manifest");
    path
}

/// Runs the page of the manifest again with the control painted in `gray`, and compares.
fn play_again(root: &Path, manifest: &Path, gray: u8) -> Vec<StepReport> {
    let manifest = published::load(manifest, &[]).expect("a manifest");
    let entry = &manifest.tutorials[0];
    let (page, recording) = (
        entry.tutorial.as_ref().expect("a page"),
        entry.film.as_ref().expect("a recording"),
    );
    let mut desk = Desk::new(&root.join("projects"));
    desk.control = Some((control(), gray));
    let studio = Studio {
        take: recording.take.clone(),
        private: Vec::new(),
    };
    let out = root.join("out");
    let (mut steps, footage, error) = film(page, &studio, Plan::whole(), &mut desk, &LIMITS, &out);
    assert_eq!(error, None);
    let footage = footage.expect("a video");
    rerun::compare_steps(
        page,
        recording,
        &footage,
        &mut steps,
        manifest.picture_limit,
        &out,
    )
    .expect("compares");
    steps
}

#[test]
fn changed_picture_is_changed_not_failed() {
    let root = folders("rerun_picture");
    let manifest = publish(root.path(), 200);
    let again = root.path().join("same");
    for name in ["projects", "out"] {
        std::fs::create_dir_all(again.join(name)).expect("a folder");
    }

    let same = play_again(&again, &manifest, 200);
    assert!(same.iter().all(|s| s.status == Status::Pass), "{same:#?}");
    for step in &same[1..] {
        let picture = step.picture.as_ref().expect("a comparison");
        assert_eq!(picture.difference, Some(0.0), "{picture:?}");
        assert_eq!((&picture.recorded, &picture.rerun), (&None, &None));
        assert_eq!((picture.region.x, picture.region.y), (160, 240));
    }
    assert_eq!(files_left(&again), ["demo.webm"], "no pictures of an equal step");

    let changed = play_again(root.path(), &manifest, 90);
    // The first step is commands alone: it points at nothing, so there is nothing to compare.
    let statuses: Vec<_> = changed.iter().map(|s| s.status).collect();
    assert_eq!(statuses, [Status::Pass, Status::Changed, Status::Changed]);
    assert_eq!(changed[0].picture, None);
    for step in &changed[1..] {
        assert_eq!(step.error, None);
        assert!(step.checks.iter().all(|c| c.status == Status::Pass));
        let picture = step.picture.as_ref().expect("a comparison");
        assert!(picture.difference.expect("a share") > 0.9, "{picture:?}");
        // The two frames lie beside the report and show the control as it was and as it is.
        for (name, gray) in [(&picture.recorded, 200_u8), (&picture.rerun, 90)] {
            let name = name.as_ref().expect("a file");
            let frame = image::open(root.path().join("out").join(name))
                .expect("a picture")
                .into_rgba8();
            let pixel = frame.get_pixel(320, 280).0[0];
            assert!(pixel.abs_diff(gray) <= 6, "{name}: {pixel}, painted {gray}");
        }
    }
}

#[test]
fn corner_region_is_in_the_side_file() {
    let text = PAGE
        .replace("tutorial=project", "tutorial=project,corner=top-left:20")
        .replace("tutorial=second", "tutorial=second,corner=bottom-right")
        + "\n## Step 4: the end\n\nNo corner.\n\n```sh,tutorial=end,corner=off\n\
           regia agent call errors.explain '{\"code\":\"F0012\"}'\n```\n";
    // A clean plate leaves out the captions; the corner region is part of the picture.
    for (tag, no_overlay) in [("record_corner", false), ("record_corner_clean", true)] {
        let root = folders(tag);
        let take = take(|args| args.no_overlay = no_overlay);
        let shoot = shoot(root.path(), &tutorial(&text), &take, &[], 0);
        let side = side_file(root.path(), &shoot.result.expect("a recording"));
        let steps = side["steps"].as_array().expect("steps");
        let places: Vec<&Value> = steps.iter().map(|s| &s["corner"]["at"]).collect();
        // The second step names no corner and keeps the one before it.
        assert_eq!(
            places,
            [
                &json!("top_left"),
                &json!("top_left"),
                &json!("bottom_right"),
                &Value::Null
            ]
        );
        assert_eq!(steps[3]["corner"], Value::Null);
        assert_eq!(steps[0]["corner"]["percent"], json!(20));
        for step in &steps[..3] {
            let corner = |key: &str| step["corner"][key].as_f64().expect("a number");
            assert!(
                (corner("width") - 1920.0 * corner("percent") / 100.0).abs() <= 1.0,
                "{step}"
            );
            assert!(corner("height") > 0.0);
            assert!(
                corner("x") >= 0.0 && corner("x") + corner("width") <= 1920.0,
                "{step}"
            );
            assert!(
                corner("y") >= 0.0 && corner("y") + corner("height") <= 1080.0,
                "{step}"
            );
            assert!(step["end_s"].as_f64() > step["start_s"].as_f64(), "{step}");
        }
        assert!(steps[0]["corner"]["x"].as_f64() < Some(960.0));
        assert!(steps[2]["corner"]["x"].as_f64() > Some(960.0));
    }
}
