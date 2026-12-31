// SPDX-License-Identifier: MPL-2.0
//! A demo script recorded headless (ADR-16768): agent requests go through the real dispatcher,
//! egui draws a panel full of things that must not be filmed, a small software rasterizer makes
//! the pictures, and the finished WebM is decoded again.
//!
//! The presenter's clock moves one frame per drawn frame, so the video has the same length on
//! every machine. No window and no GPU.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::epaint::{ImageData, Primitive, Vertex};
use egui::{Color32, ColorImage, Id, LayerId, Order, Shape, TextureId, pos2, vec2};
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_media::codec;
use regia_media::container::{Demuxer, MkvDemuxer};
use regia_media::encode::webm::VIDEO_TRACK;
use regia_presenter::agent::agent_presenter;
use regia_presenter::record::{Picture, is_clean};
use regia_presenter::{Presenter, View};
use regia_test_utils::TempDir;
use regia_test_utils::no_path_canary::Canary;
use serde_json::{Value, json};

/// Frames per second of the recording and of the drawn frames.
const FPS: u32 = 10;
/// Picture size of the demo.
const SIZE: (usize, usize) = (480, 270);
/// A key as a tool would print it.
const KEY: &str = "8f1c2d3e4f5a6b7c8d9e";
/// An address that belongs to nobody.
const EMAIL: &str = "someone.private@example.org";
/// The debug counter an app hides in clean mode.
const COUNTER: &str = "FPS 60";
/// Text in a layer no area owns.
const LOOSE: &str = "loose text from";
/// The longest the encoder may take to finish on a loaded machine.
const LIMIT: Duration = Duration::from_secs(60);
/// More drawn frames than the demo script can need.
const MAX_FRAMES: usize = 600;

/// What the panels and the script say about this machine.
struct Private {
    project: String,
    user: String,
}

impl Private {
    fn new(project: &Path) -> Self {
        let user = ["USER", "USERNAME", "LOGNAME"]
            .into_iter()
            .find_map(|var| std::env::var(var).ok())
            .unwrap_or_else(|| "nobody".to_owned());
        Self {
            project: project.display().to_string(),
            user,
        }
    }

    /// The strings of the demo panel. The last one is harmless and must stay as it is.
    fn panel(&self) -> Vec<String> {
        vec![
            format!("Saved {}/scenes/yard.scene.ron", self.project),
            format!("Log: /home/{}/logs/editor.log", self.user),
            format!("Shared: C:\\Users\\{}\\Pictures\\ref.png", self.user),
            format!("Upload token={KEY}"),
            format!("Signed in as {EMAIL}"),
            "12 objects, 3 lights".to_owned(),
        ]
    }

    /// The demo script: requests in order, one after the other.
    fn script(&self) -> Vec<(&'static str, Value)> {
        vec![
            (
                "presenter.caption",
                json!({
                    "text": format!("Open {}/scenes/yard.scene.ron", self.project),
                    "why": format!("the copy in /home/{}/old is out of date", self.user),
                }),
            ),
            (
                "errors.explain",
                json!({
                    "code": "F0012",
                    "reason": format!("the log in {}/logs names it", self.project),
                }),
            ),
            (
                "errors.explain",
                json!({ "code": "F0002", "reason": format!("retry with token={KEY}") }),
            ),
        ]
    }
}

struct Harness {
    app: App,
    ctx: egui::Context,
    presenter: Presenter,
    private: Private,
    /// Drawn frames: the presenter's clock.
    frames: Arc<AtomicU64>,
    textures: HashMap<TextureId, ColorImage>,
    /// Every text drawn, with how often frames were drawn when it was.
    drawn: Vec<(u64, String)>,
    /// Pictures handed over.
    offered: u64,
    inbox: Sender<Inbound>,
    replies: Receiver<Response>,
    reply: Sender<Response>,
    next_id: u64,
}

impl Harness {
    fn new(project: &Path) -> Self {
        let frames = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&frames);
        let presenter = Presenter::with_clock(move || clock.load(Ordering::Relaxed) as f64 / f64::from(FPS));
        let mut app = App::new();
        app.add_plugins(MinimalPlugins).add_plugins(AgentPlugin);
        app.finish_plugins();
        let (inbox, inbox_rx) = unbounded();
        app.insert_resource(AgentInbox(inbox_rx));
        app.insert_resource(AgentSettings {
            project_dir: Some(project.to_path_buf()),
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
            private: Private::new(project),
            frames,
            textures: HashMap::new(),
            drawn: Vec::new(),
            offered: 0,
            inbox,
            replies,
            reply,
            next_id: 0,
        }
    }

    fn send(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = json!(self.next_id);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(id.clone()),
            method: method.into(),
            params,
        };
        let sent = self.inbox.send(Inbound {
            request,
            reply: self.reply.clone(),
        });
        assert!(sent.is_ok(), "inbox open");
        id
    }

    /// Sends one `presenter.*` call and answers its response, which comes in the same frame.
    fn call(&mut self, method: &str, params: Value) -> Response {
        let id = self.send(method, params);
        self.app.update();
        let response = self.replies.try_recv().expect("answered in its frame");
        assert_eq!(response.id, id);
        response
    }

    fn control(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params);
        match (response.result, response.error) {
            (Some(result), None) => result,
            other => panic!("{method} failed: {other:?}"),
        }
    }

    /// The error code a call is refused with.
    fn refused(&mut self, method: &str, params: Value) -> String {
        let response = self.call(method, params);
        let error = response.error.expect("refused");
        let data = error.data.expect("error data");
        data["code"].as_str().expect("a code").to_owned()
    }

    /// Draws one frame, the way an app that mounts the presenter does, and records its picture
    /// when one is due.
    fn draw(&mut self) {
        let now = self.frames.load(Ordering::Relaxed);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                pos2(0.0, 0.0),
                vec2(SIZE.0 as f32, SIZE.1 as f32),
            )),
            time: Some(now as f64 / f64::from(FPS)),
            ..Default::default()
        };
        let (presenter, private) = (&self.presenter, &self.private);
        let output = self.ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            presenter.begin_frame(&ctx);
            egui::CentralPanel::default().show(ui, |ui| {
                for line in private.panel() {
                    ui.label(line);
                }
                if !is_clean(&ctx) {
                    ui.label(COUNTER);
                }
            });
            let font = egui::FontId::proportional(10.0);
            ctx.layer_painter(LayerId::new(Order::Tooltip, Id::new("loose")))
                .text(
                    pos2(8.0, 200.0),
                    egui::Align2::LEFT_TOP,
                    format!("{LOOSE} {}", private.project),
                    font,
                    Color32::WHITE,
                );
            presenter.show(&ctx);
        });
        let egui::FullOutput {
            shapes,
            mut textures_delta,
            pixels_per_point,
            ..
        } = output;
        for (id, deltas) in &textures_delta.set {
            for delta in deltas {
                let ImageData::Color(image) = &delta.image;
                match delta.pos {
                    None => {
                        self.textures.insert(*id, ColorImage::clone(image));
                    }
                    Some([x, y]) => {
                        let texture = self.textures.get_mut(id).expect("a known texture");
                        for row in 0..image.height() {
                            let from = row * image.width();
                            let to = (y + row) * texture.width() + x;
                            texture.pixels[to..to + image.width()]
                                .copy_from_slice(&image.pixels[from..from + image.width()]);
                        }
                    }
                }
            }
        }
        textures_delta.clear();
        for clipped in &shapes {
            collect_text(&clipped.shape, &mut |text| {
                self.drawn.push((now, text.to_owned()))
            });
        }
        if let Some(slot) = self.presenter.frame_due() {
            let pixels = rasterize(&self.ctx.tessellate(shapes, pixels_per_point), &self.textures);
            self.offered += 1;
            self.presenter.offer_frame(
                slot,
                Picture::Rgba {
                    width: SIZE.0 as u32,
                    height: SIZE.1 as u32,
                    pixels,
                },
            );
        }
        self.frames.store(now + 1, Ordering::Relaxed);
    }

    /// Runs the script, drawing a frame after each update, until every request is answered.
    /// Answers the views the presenter had on the way.
    fn play(&mut self) -> Vec<View> {
        let mut views = Vec::new();
        for (method, params) in self.private.script() {
            let id = self.send(method, params);
            let mut answered = false;
            for _ in 0..MAX_FRAMES {
                self.app.update();
                self.draw();
                views.push(self.presenter.view());
                if let Ok(response) = self.replies.try_recv() {
                    assert_eq!(response.id, id);
                    assert!(response.error.is_none(), "{method}: {:?}", response.error);
                    answered = true;
                    break;
                }
            }
            assert!(answered, "{method} is answered");
        }
        views
    }

    /// Calls `presenter.record_stop` until the file is written.
    fn stop_recording(&mut self) -> Value {
        let start = Instant::now();
        loop {
            let answer = self.control("presenter.record_stop", json!({}));
            if answer["record"]["state"] != json!("finishing") {
                return answer;
            }
            assert!(start.elapsed() < LIMIT, "the encoder finishes: {answer}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn texts_since(&self, frame: u64) -> Vec<&str> {
        self.drawn
            .iter()
            .filter(|(at, _)| *at >= frame)
            .map(|(_, text)| text.as_str())
            .collect()
    }
}

fn collect_text(shape: &Shape, found: &mut impl FnMut(&str)) {
    match shape {
        Shape::Text(text) => found(text.galley.text()),
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_text(shape, found)),
        _ => {}
    }
}

/// Draws egui's meshes into an RGBA picture at one pixel per point: every triangle by its
/// barycentric weights, nearest texel, premultiplied blending.
fn rasterize(meshes: &[egui::ClippedPrimitive], textures: &HashMap<TextureId, ColorImage>) -> Vec<u8> {
    let (width, height) = SIZE;
    let mut out = vec![Color32::BLACK; width * height];
    for clipped in meshes {
        let Primitive::Mesh(mesh) = &clipped.primitive else {
            continue;
        };
        let texture = textures.get(&mesh.texture_id).expect("the mesh's texture");
        for corners in mesh.indices.as_chunks::<3>().0 {
            let corners = [0, 1, 2].map(|i| mesh.vertices[corners[i] as usize]);
            triangle(&mut out, clipped.clip_rect, &corners, texture);
        }
    }
    out.iter().flat_map(|pixel| pixel.to_array()).collect()
}

fn triangle(out: &mut [Color32], clip: egui::Rect, v: &[Vertex; 3], texture: &ColorImage) {
    let (width, height) = SIZE;
    let edge =
        |a: egui::Pos2, b: egui::Pos2, p: egui::Pos2| (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
    let area = edge(v[0].pos, v[1].pos, v[2].pos);
    if area == 0.0 {
        return;
    }
    let bounds = egui::Rect::from_points(&v.map(|v| v.pos))
        .intersect(clip)
        .intersect(egui::Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(width as f32, height as f32),
        ));
    if !bounds.is_positive() {
        return;
    }
    for y in bounds.top().floor() as usize..(bounds.bottom().ceil() as usize).min(height) {
        for x in bounds.left().floor() as usize..(bounds.right().ceil() as usize).min(width) {
            let p = pos2(x as f32 + 0.5, y as f32 + 0.5);
            let weights = [
                edge(v[1].pos, v[2].pos, p) / area,
                edge(v[2].pos, v[0].pos, p) / area,
                edge(v[0].pos, v[1].pos, p) / area,
            ];
            if weights.iter().any(|w| *w < 0.0) || !clip.contains(p) {
                continue;
            }
            let mix = |of: &dyn Fn(&Vertex) -> f32| -> f32 { (0..3).map(|i| of(&v[i]) * weights[i]).sum() };
            let texel = |uv: f32, size: usize| ((uv * size as f32) as usize).min(size - 1);
            let u = texel(mix(&|v| v.uv.x), texture.width());
            let w = texel(mix(&|v| v.uv.y), texture.height());
            let sample = texture.pixels[w * texture.width() + u].to_array();
            let tint = |channel: usize| {
                mix(&|v| f32::from(v.color.to_array()[channel])) * f32::from(sample[channel]) / 255.0
            };
            let alpha = tint(3);
            let below = &mut out[y * width + x];
            let old = below.to_array();
            let blend = |channel: usize| {
                (tint(channel) + f32::from(old[channel]) * (1.0 - alpha / 255.0)).round() as u8
            };
            *below = Color32::from_rgb(blend(0), blend(1), blend(2));
        }
    }
}

/// Decodes the video: each picture's size and the range of its brightness.
fn decode(bytes: Vec<u8>) -> Vec<(u32, u32, u8)> {
    let mut file = MkvDemuxer::open(Cursor::new(bytes)).expect("a WebM file");
    let info = file.probe().expect("its tracks");
    let track = info.video_track().expect("a video track").clone();
    assert_eq!(track.codec_id, codec::AV1);
    let mut decoder = codec::video_decoder_for(&track).expect("a decoder");
    let mut pictures = Vec::new();
    while let Some(packet) = file.next_packet().expect("a packet") {
        if packet.track == VIDEO_TRACK {
            pictures.extend(decoder.decode(&packet).expect("decodes"));
        }
    }
    pictures.extend(decoder.drain().expect("drains"));
    pictures
        .iter()
        .map(|picture| {
            let luma = &picture.planes[0];
            let low = luma.iter().min().copied().unwrap_or(0);
            let high = luma.iter().max().copied().unwrap_or(0);
            (picture.width, picture.height, high - low)
        })
        .collect()
}

/// Everything that must not be filmed, on this machine and in this demo.
fn canary(project: &TempDir) -> Canary {
    Canary::from_env()
        .with_planted(project)
        .with_value("the panel's key", KEY)
        .with_value("the panel's address", EMAIL)
}

#[test]
fn the_recorded_demo_decodes_and_shows_nothing_private() {
    let project = Canary::plant();
    let canary = canary(&project);
    let mut harness = Harness::new(project.path());

    // Without a recording the same panel and script do show it all: the canary can fail here.
    harness.control("presenter.start", json!({}));
    harness.play();
    let shown = harness.texts_since(0).join("\n");
    assert!(canary.check("the unrecorded demo", &shown).is_err());
    for private in [KEY, EMAIL, harness.private.project.as_str(), COUNTER, LOOSE] {
        assert!(shown.contains(private), "the demo shows {private:?}");
    }

    // The recording.
    let answer = harness.control(
        "presenter.record_start",
        json!({ "path": "clips/demo.webm", "fps": FPS }),
    );
    canary.assert_clean("the start's answer", answer.to_string());
    assert_eq!(answer["record"]["state"], json!("recording"), "{answer}");
    assert_eq!(answer["record"]["path"], json!("clips/demo.webm"), "{answer}");
    let first = harness.frames.load(Ordering::Relaxed);
    let views = harness.play();
    let last = harness.frames.load(Ordering::Relaxed);

    let texts = harness.texts_since(first);
    for text in &texts {
        canary.assert_clean("a drawn text", text);
        assert!(!text.contains(COUNTER), "clean mode hides the counter");
        assert!(!text.contains(LOOSE), "unreachable text is blanked");
    }
    assert!(
        texts.iter().any(|text| text.contains("scenes/yard.scene.ron")),
        "project paths stay, project-relative: {texts:?}"
    );
    assert!(texts.contains(&"12 objects, 3 lights"), "{texts:?}");
    assert!(
        views
            .iter()
            .any(|view| view.caption.is_some() && !view.steps.is_empty()),
        "captions and steps were shown"
    );
    for view in &views {
        canary.assert_clean("the captions and the step list", format!("{view:?}"));
    }

    let answer = harness.stop_recording();
    canary.assert_clean("the stop's answer", answer.to_string());
    let record = &answer["record"];
    assert_eq!(record["state"], json!("saved"), "{answer}");
    // One video frame for each drawn one: the clock moves one frame at a time.
    assert_eq!(record["frames"], json!(last - first), "{answer}");
    assert_eq!(record["captured"], json!(harness.offered), "{answer}");
    assert_eq!(record["wrong_size"], json!(0), "{answer}");
    let bytes = std::fs::read(project.path().join("clips/demo.webm")).expect("the video");
    assert_eq!(record["bytes"], json!(bytes.len()), "{answer}");
    if let Err(hit) = canary.check_binary("the video file", &bytes) {
        panic!("{hit}");
    }
    let pictures = decode(bytes);
    assert_eq!(pictures.len() as u64, last - first, "every frame decodes");
    for (width, height, contrast) in &pictures {
        assert_eq!((*width as usize, *height as usize), SIZE);
        assert!(*contrast > 100, "the interface is in the picture: {contrast}");
    }

    // The overlays are back once the recording is over.
    let after = harness.frames.load(Ordering::Relaxed);
    harness.draw();
    assert!(harness.texts_since(after).contains(&COUNTER));
}

#[test]
fn the_vertical_preset_records_its_own_size_only() {
    let project = Canary::plant();
    let mut harness = Harness::new(project.path());
    harness.control("presenter.start", json!({}));
    let answer = harness.control(
        "presenter.record_preset",
        json!({ "preset": "vertical", "scale": 2 }),
    );
    assert_eq!(
        answer["view"],
        json!({ "preset": "vertical", "width": 1080, "height": 1920, "scale": 2.0 })
    );

    // The harness draws at another size, so nothing it hands over is taken.
    harness.control("presenter.record_start", json!({ "fps": FPS }));
    assert_eq!(
        harness.refused("presenter.record_preset", json!({ "preset": "1080p" })),
        regia_agent::presenter::RECORDING
    );
    for _ in 0..3 {
        harness.draw();
    }
    assert_eq!(
        harness.refused("presenter.record_stop", json!({})),
        regia_agent::presenter::RECORD_NO_FRAMES
    );
    let file = project.path().join("recordings/recording-1.webm");
    assert!(!file.exists(), "no empty file is left behind");

    // Pictures of the preset's size are. The harness's own frames start the recording only.
    harness.control("presenter.record_start", json!({ "fps": FPS }));
    harness.draw();
    let (width, height) = (1080, 1920);
    for shade in [40u8, 120, 200] {
        let slot = harness.presenter.frame_due().expect("a frame is due");
        let pixels = [shade, 90, 160, 255].repeat((width * height) as usize);
        harness.presenter.offer_frame(
            slot,
            Picture::Rgba {
                width,
                height,
                pixels,
            },
        );
        harness.frames.fetch_add(1, Ordering::Relaxed);
    }
    let answer = harness.stop_recording();
    let record = &answer["record"];
    assert_eq!(record["state"], json!("saved"), "{answer}");
    assert_eq!(record["frames"], json!(4), "{answer}");
    let pictures = decode(std::fs::read(&file).expect("the video"));
    let sizes: Vec<_> = pictures.iter().map(|(w, h, _)| (*w, *h)).collect();
    assert_eq!(sizes, [(width, height); 4]);
}

#[test]
fn recordings_are_refused_with_their_reasons() {
    let project = Canary::plant();
    let canary = canary(&project);
    let mut harness = Harness::new(project.path());
    assert_eq!(
        harness.refused("presenter.record_stop", json!({})),
        regia_agent::presenter::NOT_RECORDING
    );
    assert_eq!(
        harness.refused("presenter.record_start", json!({})),
        regia_agent::presenter::OFF
    );
    harness.control("presenter.start", json!({}));
    std::fs::write(project.path().join("kept.webm"), b"kept").expect("a file");
    let response = harness.call("presenter.record_start", json!({ "path": "kept.webm" }));
    let error = response.error.expect("refused");
    canary.assert_clean("the refusal", format!("{error:?}"));
    let kept = std::fs::read(project.path().join("kept.webm")).expect("the file");
    assert_eq!(kept, b"kept", "an existing file is never touched");
    assert_eq!(
        error.data.as_ref().map(|data| data["code"].clone()),
        Some(json!(regia_agent::presenter::RECORD_FILE_EXISTS))
    );

    // Stopping the presenter ends a recording too.
    harness.control(
        "presenter.record_start",
        json!({ "path": "short.webm", "fps": FPS }),
    );
    harness.draw();
    harness.control("presenter.stop", json!({}));
    assert!(!harness.presenter.is_recording());
    let answer = harness.stop_recording();
    assert_eq!(answer["record"]["state"], json!("saved"), "{answer}");
    assert_eq!(answer["record"]["frames"], json!(1), "{answer}");
}

#[test]
fn a_drawn_private_text_ends_the_recording_and_leaves_no_file() {
    let project = Canary::plant();
    let mut harness = Harness::new(project.path());
    harness.control("presenter.start", json!({}));
    let file = project.path().join("secret.webm");

    // A text that is never drawn does no harm.
    let start = json!({ "path": "secret.webm", "fps": FPS, "private": ["7 OBJECTS"] });
    let answer = harness.control("presenter.record_start", start);
    assert!(!answer.to_string().contains("OBJECTS"), "{answer}");
    harness.draw();
    harness.draw();
    let answer = harness.stop_recording();
    assert_eq!(answer["record"]["state"], json!("saved"), "{answer}");
    std::fs::remove_file(&file).expect("the first video");

    // The panel says "12 objects, 3 lights"; case makes no difference.
    let start = json!({ "path": "secret.webm", "fps": FPS, "private": ["12 OBJECTS"] });
    harness.control("presenter.record_start", start);
    harness.draw();
    assert!(!harness.presenter.is_recording());
    let begun = Instant::now();
    let error = loop {
        let response = harness.call("presenter.record_stop", json!({}));
        if let Some(error) = response.error {
            break error;
        }
        assert!(begun.elapsed() < LIMIT, "the encoder ends");
        std::thread::sleep(Duration::from_millis(10));
    };
    let data = error.data.as_ref().expect("error data");
    assert_eq!(data["code"], json!(regia_agent::presenter::RECORD_PRIVACY));
    assert!(
        !format!("{error:?}").to_lowercase().contains("12 objects"),
        "{error:?}"
    );
    assert!(!file.exists(), "no video is left");
}
