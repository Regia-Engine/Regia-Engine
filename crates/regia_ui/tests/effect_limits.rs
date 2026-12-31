// SPDX-License-Identifier: MPL-2.0
//! Offscreen effect images and the device's largest texture side (ADR-16019): a group layer wider
//! than the device allows is drawn reduced and stretched back, not cropped. Drawn on a software
//! adapter (lavapipe) and read back; numeric pixel assertions only, no golden images.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_app::prelude::*;
use regia_render::RenderDevice;
use regia_ui::prelude::*;
use regia_ui::{
    Background, BackgroundKind, GroupOpacity, OffscreenTarget, Shadow, SharedUiRenderer, TextureRef, UiQuad,
    UiRenderer, UiScales,
};

const TARGET_W: u32 = 512;
const TARGET_H: u32 = 16;

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe): {err}"),
    }
}

fn node(app: &mut App, parent: Entity, rect: [f32; 4], color: [f32; 4]) -> Entity {
    let e = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                position: PositionType::Absolute,
                inset: Edges {
                    left: Dimension::Points(rect[0]),
                    top: Dimension::Points(rect[1]),
                    right: Dimension::Auto,
                    bottom: Dimension::Auto,
                },
                size: [Dimension::Points(rect[2]), Dimension::Points(rect[3])],
                ..Default::default()
            }),
        ))
        .id();
    if color[3] > 0.0 {
        app.world_mut().entity_mut(e).insert(Background {
            kind: BackgroundKind::Color(UiColor(color)),
        });
    }
    app.world_mut().entity_mut(parent).add_child(e);
    e
}

/// An app whose window is `size` pixels, with one half-transparent group filling it.
fn grouped_app(size: [f32; 2]) -> (App, Entity) {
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
        window_size: size,
        scale_factor: 1.0,
    });
    let root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let group = node(&mut app, root, [0.0, 0.0, size[0], size[1]], [0.0; 4]);
    app.world_mut().entity_mut(group).insert(GroupOpacity(0.5));
    (app, group)
}

fn quads(app: &mut App) -> Vec<UiQuad> {
    for _ in 0..3 {
        app.update();
    }
    app.world().resource::<SharedUiRenderer>().lock().quads().to_vec()
}

/// Draws `quads`, laid out for a `view` px window, into a `TARGET_W` x `TARGET_H` image.
fn draw(renderer: &mut UiRenderer, quads: Vec<UiQuad>, view: [u32; 2]) -> Vec<u8> {
    let device = device();
    let target = OffscreenTarget::new(&device, TARGET_W, TARGET_H);
    target.clear(&device, [0.0, 0.0, 0.0, 1.0]);
    renderer.set_quads(quads);
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    renderer.draw_with_target(
        &device,
        &mut encoder,
        target.view(),
        Some(target.texture()),
        OffscreenTarget::FORMAT,
        view[0],
        view[1],
    );
    device.queue.submit([encoder.finish()]);
    target.read(&device).expect("readback")
}

fn px(img: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * TARGET_W + x) * 4) as usize;
    [img[i], img[i + 1], img[i + 2], img[i + 3]]
}

/// A group twice the device's largest texture side: red on its left half, green on its right.
#[test]
fn a_group_wider_than_the_device_allows_is_drawn_reduced() {
    let device = device();
    let side = device.device.limits().max_texture_dimension_2d;
    let (w, h) = (side * 2, 64);
    let (mut app, group) = grouped_app([w as f32, h as f32]);
    let half = side as f32;
    node(&mut app, group, [0.0, 0.0, half, h as f32], [1.0, 0.0, 0.0, 1.0]);
    node(&mut app, group, [half, 0.0, half, h as f32], [0.0, 1.0, 0.0, 1.0]);
    let list = quads(&mut app);
    let layer = list
        .iter()
        .find(|q| q.texture == TextureRef::LayerBegin)
        .expect("the group takes a layer");
    assert!(layer.size[0] > side as f32, "layer {:?} over {side}", layer.size);

    let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut renderer = UiRenderer::default();
    let img = draw(&mut renderer, list, [w, h]);
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "validation error: {error:?}");

    let (left, right) = (px(&img, 64, 8), px(&img, TARGET_W - 64, 8));
    assert!(left[0] > 100 && left[1] == 0, "left half is red: {left:?}");
    assert!(right[1] > 100 && right[0] == 0, "right half is green: {right:?}");
    // The right edge of the group is still inside its layer.
    let edge = px(&img, TARGET_W - 2, 8);
    assert!(edge[1] > 100 && edge[0] == 0, "right edge is green: {edge:?}");
}

/// A soft shadow inside a group, drawn with room for the whole layer and with layers held to 64
/// texels a side: the same shadow on screen, only softer.
#[test]
fn a_soft_shadow_shrinks_with_its_layer() {
    let shadowed = |side: Option<u32>| {
        let (mut app, group) = grouped_app([TARGET_W as f32, TARGET_H as f32]);
        let caster = node(&mut app, group, [200.0, 0.0, 100.0, 16.0], [0.0, 0.0, 1.0, 1.0]);
        app.world_mut().entity_mut(caster).insert(Shadow {
            color: UiColor([1.0, 0.0, 0.0, 1.0]),
            blur: 40.0,
            offset: [0.0, 0.0],
        });
        let list = quads(&mut app);
        let mut renderer = UiRenderer::default();
        renderer.set_max_effect_side(side);
        let img = draw(&mut renderer, list, [TARGET_W, TARGET_H]);
        (img, renderer.layer_stats().reduced)
    };
    let (full, none) = shadowed(None);
    let (small, reduced) = shadowed(Some(64));
    assert_eq!((none, reduced), (0, 1), "layers reduced");

    // Beside the caster the shadow fades out over the same distance.
    for x in [330, 320, 310] {
        let (a, b) = (px(&full, x, 8)[0], px(&small, x, 8)[0]);
        assert!(a > 0, "shadow at {x}: {a}");
        assert!(a.abs_diff(b) <= 24, "red at {x}: {a} full, {b} reduced");
    }
    assert_eq!(px(&small, 400, 8)[0], 0, "no shadow far from the caster");
    assert!(px(&small, 250, 8)[2] > 100, "the caster is drawn");
}

/// An image one texel row high and wider than any texture: left half red, right half green.
#[test]
fn an_image_over_the_limit_is_drawn_from_a_smaller_mip() {
    const ID: u64 = 0x16019;
    let device = device();
    let side = device.device.limits().max_texture_dimension_2d;
    let w = side * 2;
    let data: Vec<u8> = (0..w)
        .flat_map(|x| {
            if x < side {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            }
        })
        .collect();
    let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut renderer = UiRenderer::default();
    renderer.add_image_rgba(&device, ID, w, 1, &data);
    let mut quad = UiQuad::fill([0.0, 0.0], [TARGET_W as f32, TARGET_H as f32], UiColor::WHITE);
    quad.texture = TextureRef::Image(ID);
    let img = draw(&mut renderer, vec![quad], [TARGET_W, TARGET_H]);
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "validation error: {error:?}");
    let (left, right) = (px(&img, 64, 8), px(&img, TARGET_W - 64, 8));
    assert!(left[0] > 200 && left[1] < 20, "left half is red: {left:?}");
    assert!(right[1] > 200 && right[0] < 20, "right half is green: {right:?}");
}
