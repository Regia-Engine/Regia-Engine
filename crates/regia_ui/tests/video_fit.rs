// SPDX-License-Identifier: MPL-2.0
//! `UiVideo` fit, fill and stretch (specs/50 § 2.7): the node's `UiImage` letterboxes (fit), covers
//! the node by cropping the picture's overhang equally on both sides (fill), or stretches. Headless:
//! a mock `VideoFrameSource` with a 16:9 picture, fixed node rects, no GPU.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{
    DynamicTexture, VideoControl, VideoControlError, VideoFrameInfo, VideoFrameSource, VideoFrames,
    VideoPlayback,
};
use regia_ui::prelude::*;
use regia_ui::video::{UiVideo, UiVideoFit, UiVideoPlugin, fill_uv};

const PLAYER: u64 = 7;

/// A 16:9 picture (its display aspect).
struct Wide;

impl VideoFrameSource for Wide {
    fn frame(&self, player: u64) -> Option<VideoFrameInfo> {
        (player == PLAYER).then_some(VideoFrameInfo {
            width: 32,
            height: 18,
            aspect: 16.0 / 9.0,
            serial: 1,
            pts_ns: Some(0),
            fallback: false,
            playback: VideoPlayback::Playing,
            position: 0.0,
            duration: Some(1.0),
            looping: false,
            audio_clock: false,
        })
    }

    fn texture(&self, _player: u64) -> Option<DynamicTexture> {
        None
    }

    fn rgba(&self, _player: u64) -> Option<(u64, u32, u32, Arc<[u8]>)> {
        None
    }

    fn control(&self, _player: u64, _control: VideoControl) -> Result<(), VideoControlError> {
        Ok(())
    }

    fn players(&self) -> Vec<u64> {
        vec![PLAYER]
    }
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_message::<regia_ui::interaction::UiEvent>()
        .add_plugins(UiVideoPlugin);
    app.insert_resource(VideoFrames(Some(Arc::new(Wide))));
    app
}

fn node(app: &mut App, fit: UiVideoFit, w: f32, h: f32) -> Entity {
    app.world_mut()
        .spawn((
            UiVideo::new(PLAYER).with_fit(fit),
            ComputedNode {
                rect: [0.0, 0.0, w, h],
                clip_rect: [0.0, 0.0, w, h],
                scale: 1.0,
                ..Default::default()
            },
        ))
        .id()
}

fn image(app: &App, e: Entity) -> (bool, [f32; 4]) {
    let img = app.world().get::<UiImage>(e).expect("the node shows an image");
    (img.preserve_aspect, img.uv)
}

fn close(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6)
}

/// Fill crops a 16:9 picture to a square node by its width (keeps the middle 9/16), and to a
/// 21:9 node by its height; fit keeps the aspect with the whole picture; stretch neither.
#[test]
fn fit_fill_and_stretch_lay_out_the_picture() {
    let mut app = app();
    let square = node(&mut app, UiVideoFit::Fill, 100.0, 100.0);
    let ultra = node(&mut app, UiVideoFit::Fill, 210.0, 90.0);
    let fit = node(&mut app, UiVideoFit::Fit, 100.0, 100.0);
    let stretch = node(&mut app, UiVideoFit::Stretch, 100.0, 100.0);
    app.update();
    app.update();
    let (keep, uv) = image(&app, square);
    assert!(!keep, "fill covers the node: no letterbox");
    let side = (1.0 - 9.0 / 16.0) / 2.0;
    assert!(close(uv, [side, 0.0, 1.0 - side, 1.0]), "{uv:?}");
    let (keep, uv) = image(&app, ultra);
    assert!(!keep);
    let keep_v = (16.0 / 9.0) / (21.0 / 9.0);
    let top = (1.0 - keep_v) / 2.0;
    assert!(close(uv, [0.0, top, 1.0, 1.0 - top]), "{uv:?}");
    assert_eq!(image(&app, fit), (true, [0.0, 0.0, 1.0, 1.0]));
    assert_eq!(image(&app, stretch), (false, [0.0, 0.0, 1.0, 1.0]));
}

/// Switching a node from fill back to fit restores the whole picture.
#[test]
fn changing_the_fit_relays_the_image() {
    let mut app = app();
    let e = node(&mut app, UiVideoFit::Fill, 100.0, 100.0);
    app.update();
    app.update();
    assert!(!close(image(&app, e).1, [0.0, 0.0, 1.0, 1.0]));
    app.world_mut().get_mut::<UiVideo>(e).expect("node").fit = UiVideoFit::Fit;
    app.update();
    assert_eq!(image(&app, e), (true, [0.0, 0.0, 1.0, 1.0]));
}

/// The crop rule on its own: equal aspects and bad inputs show the whole picture.
#[test]
fn fill_uv_crops_the_overhang_equally() {
    assert_eq!(fill_uv(1.5, 1.5), [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(fill_uv(0.0, 1.5), [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(fill_uv(1.0, f32::NAN), [0.0, 0.0, 1.0, 1.0]);
    let uv = fill_uv(1.0, 2.0);
    assert!(close(uv, [0.25, 0.0, 0.75, 1.0]), "{uv:?}");
    let uv = fill_uv(2.0, 1.0);
    assert!(close(uv, [0.0, 0.25, 1.0, 0.75]), "{uv:?}");
}
