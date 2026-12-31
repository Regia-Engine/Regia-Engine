// SPDX-License-Identifier: MPL-2.0
//! Small icons are averaged down to their final size (ADR-16019): a 256 px drawing shown at 16 px
//! equals the mean of the 16x16 source texels under each pixel, taken in premultiplied linear
//! light, with nothing from its page neighbors. Drawn on a software adapter (lavapipe) and read
//! back; the reference is computed here, so there is no golden image.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_app::prelude::*;
use regia_render::RenderDevice;
use regia_ui::icons::{Icon, IconAtlas, IconPage, IconSheet, IconSize, IconSprite, IconState, IconTint};
use regia_ui::prelude::*;
use regia_ui::{OffscreenTarget, SharedUiRenderer, UiScales};

const SRC: u32 = 256;
const DRAW: u32 = 16;
const TARGET: u32 = 32;

fn to_linear(v: u8) -> f64 {
    let c = f64::from(v) / 255.0;
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(v: f64) -> f64 {
    let v = v.clamp(0.0, 1.0);
    255.0
        * if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
}

/// Thin rings and diagonal strokes over a transparent ground: detail finer than a drawn pixel.
fn artwork(x: u32, y: u32) -> [u8; 4] {
    let (dx, dy) = (f64::from(x) - 127.5, f64::from(y) - 127.5);
    let r = dx.hypot(dy);
    if r < 110.0 && (r as u32).is_multiple_of(7) {
        [255, 255, 255, 255]
    } else if (x + 2 * y).is_multiple_of(23) {
        [230, 120, 40, 255]
    } else if x < 40 {
        [60, 200, 255, 128]
    } else {
        [0, 0, 0, 0]
    }
}

/// A page holding the artwork at the left and an opaque white neighbor at the right.
fn sheet() -> IconSheet {
    let mut rgba8 = Vec::new();
    for y in 0..SRC {
        for x in 0..SRC * 2 {
            rgba8.extend(if x < SRC { artwork(x, y) } else { [255; 4] });
        }
    }
    let sprite = |name: &str, x: u32| IconSprite {
        name: name.to_owned(),
        page: 0,
        rect: [x, 0, SRC, SRC],
    };
    IconSheet {
        pages: vec![IconPage {
            width: SRC * 2,
            height: SRC,
            rgba8,
        }],
        sprites: vec![sprite("art", 0), sprite("white", SRC)],
    }
}

/// The box average of the artwork under drawn pixel (x, y), over black, as sRGB levels.
fn reference(x: u32, y: u32) -> [f64; 3] {
    let cell = SRC / DRAW;
    let mut sum = [0.0f64; 3];
    for sy in y * cell..(y + 1) * cell {
        for sx in x * cell..(x + 1) * cell {
            let p = artwork(sx, sy);
            let a = f64::from(p[3]) / 255.0;
            for c in 0..3 {
                sum[c] += to_linear(p[c]) * a;
            }
        }
    }
    sum.map(|s| to_srgb(s / f64::from(cell * cell)))
}

#[test]
fn a_256_px_icon_at_16_px_matches_the_box_average() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe): {err}"),
    };
    let mut app = App::new();
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.update();
    app.insert_resource(UiScales {
        window_size: [TARGET as f32; 2],
        scale_factor: 1.0,
    });
    app.world_mut()
        .resource_mut::<IconAtlas>()
        .add_sheet(sheet())
        .expect("sheet");
    let root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            UiNode,
        ))
        .id();
    let icon = app
        .world_mut()
        .spawn((
            UiNode,
            Icon::new("art")
                .with_size(IconSize::Px(DRAW as f32))
                .with_tint(IconTint::Original),
            ChildOf(root),
        ))
        .id();
    for _ in 0..4 {
        app.update();
    }
    let state = *app.world().get::<IconState>(icon).expect("icon state");
    assert_eq!((state.variant_px, state.draw_px), (SRC, DRAW as f32));

    let target = OffscreenTarget::new(&device, TARGET, TARGET);
    target.clear(&device, [0.0, 0.0, 0.0, 1.0]);
    let rect = app.world().get::<ComputedNode>(icon).expect("layout").rect;
    assert_eq!([rect[2], rect[3]], [DRAW as f32; 2]);
    {
        let renderer = app.world().resource::<SharedUiRenderer>().clone();
        let mut ui = renderer.lock();
        // Plain linear blending: partly covered pixels compare with the linear reference.
        let mut settings = ui.settings;
        settings.blend_gamma = 1.0;
        ui.settings = settings;
        target.draw_ui(&device, &mut ui);
    }
    let img = target.read(&device).expect("readback");
    let (ox, oy) = (rect[0] as u32, rect[1] as u32);
    let mut worst = (0.0f64, [0; 2]);
    for y in 0..DRAW {
        for x in 0..DRAW {
            let i = (((oy + y) * TARGET + ox + x) * 4) as usize;
            let want = reference(x, y);
            for c in 0..3 {
                let d = (f64::from(img[i + c]) - want[c]).abs();
                if d > worst.0 {
                    worst = (d, [x, y]);
                }
            }
        }
    }
    assert!(
        worst.0 <= 2.0,
        "drawn icon is off the box average by {:.1} levels at {:?}",
        worst.0,
        worst.1
    );
}
