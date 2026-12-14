// SPDX-License-Identifier: MPL-2.0
//! Tests for the backdrop blur: the paint-list helpers, the split, the quads, the editor pass that
//! places the markers, the preference, the agent keys and the GPU blur.

use super::*;
use crate::brand_motion::{MotionSettings, apply_style, fade_overlays, overlay_status};

fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
}

fn marker(opacity: f32) -> BackdropMarker {
    BackdropMarker {
        opacity,
        blur_points: 8.0,
        corner_radius: [4.0; 4],
    }
}

/// A mesh job told apart by its texture id.
fn mesh(id: u64) -> ClippedPrimitive {
    ClippedPrimitive {
        clip_rect: rect(0.0, 0.0, 400.0, 300.0),
        primitive: Primitive::Mesh(egui::epaint::Mesh::with_texture(egui::TextureId::User(id))),
    }
}

fn marker_job(area: egui::Rect, clip: egui::Rect, m: BackdropMarker) -> ClippedPrimitive {
    ClippedPrimitive {
        clip_rect: clip,
        primitive: Primitive::Callback(egui::PaintCallback {
            rect: area,
            callback: Arc::new(m),
        }),
    }
}

/// The texture id of a mesh job, or `None` for a callback.
fn mesh_id(job: &ClippedPrimitive) -> Option<u64> {
    match &job.primitive {
        Primitive::Mesh(mesh) => match mesh.texture_id {
            egui::TextureId::User(id) => Some(id),
            egui::TextureId::Managed(_) => None,
        },
        Primitive::Callback(_) => None,
    }
}

fn ids(jobs: &[ClippedPrimitive]) -> Vec<Option<u64>> {
    jobs.iter().map(mesh_id).collect()
}

#[test]
fn insert_front_puts_the_shape_first_and_keeps_the_rest_in_order() {
    let mut list = egui::layers::PaintList::default();
    let fills = [egui::Color32::RED, egui::Color32::GREEN, egui::Color32::BLUE];
    for (i, fill) in fills.iter().enumerate() {
        let r = rect(i as f32, 0.0, i as f32 + 1.0, 1.0);
        list.add(r, egui::Shape::rect_filled(r, 0.0, *fill));
    }
    let area = rect(10.0, 10.0, 50.0, 50.0);
    insert_front(&mut list, area, marker_shape(area, marker(0.5)));
    let entries: Vec<&ClippedShape> = list.all_entries().collect();
    assert_eq!(entries.len(), 4, "one shape added, no filler left behind");
    assert_eq!(entries[0].clip_rect, area);
    match &entries[0].shape {
        egui::Shape::Callback(callback) => {
            assert_eq!(callback.rect, area);
            assert_eq!(marker_of(callback), Some(marker(0.5)));
        }
        other => panic!("marker first, got {other:?}"),
    }
    for (entry, fill) in entries[1..].iter().zip(fills) {
        match &entry.shape {
            egui::Shape::Rect(r) => assert_eq!(r.fill, fill),
            other => panic!("{other:?}"),
        }
    }

    // On an empty list it is the only shape.
    let mut empty = egui::layers::PaintList::default();
    insert_front(&mut empty, area, marker_shape(area, marker(1.0)));
    assert_eq!(empty.all_entries().count(), 1);
}

#[test]
fn a_paint_callback_that_is_not_a_marker_reads_as_none() {
    let callback = egui::PaintCallback {
        rect: rect(0.0, 0.0, 1.0, 1.0),
        callback: Arc::new(7u32),
    };
    assert_eq!(marker_of(&callback), None);
}

#[test]
fn a_frame_without_markers_is_one_unchanged_segment() {
    let other = ClippedPrimitive {
        clip_rect: rect(0.0, 0.0, 10.0, 10.0),
        primitive: Primitive::Callback(egui::PaintCallback {
            rect: rect(0.0, 0.0, 10.0, 10.0),
            callback: Arc::new(7u32),
        }),
    };
    let segments = split_at_backdrops(vec![mesh(1), other, mesh(2)]);
    assert_eq!(segments.len(), 1);
    assert!(segments[0].backdrops.is_empty());
    assert_eq!(ids(&segments[0].jobs), [Some(1), None, Some(2)]);
    assert_eq!(split_at_backdrops(Vec::new()).len(), 1);
}

#[test]
fn the_split_cuts_at_markers_shares_adjacent_ones_and_takes_them_out() {
    let screen = rect(0.0, 0.0, 400.0, 300.0);
    let a = rect(10.0, 10.0, 50.0, 50.0);
    let b = rect(60.0, 10.0, 90.0, 40.0);
    let c = rect(100.0, 100.0, 200.0, 200.0);
    let other = ClippedPrimitive {
        clip_rect: screen,
        primitive: Primitive::Callback(egui::PaintCallback {
            rect: screen,
            callback: Arc::new(7u32),
        }),
    };
    let jobs = vec![
        mesh(1),
        marker_job(a, screen, marker(1.0)),
        marker_job(b, screen, marker(0.5)),
        mesh(2),
        other,
        // Clipped: the backdrop is the part of the area inside the clip.
        marker_job(c, rect(150.0, 0.0, 400.0, 180.0), marker(1.0)),
        mesh(3),
    ];
    let segments = split_at_backdrops(jobs);
    assert_eq!(segments.len(), 3);
    assert!(segments[0].backdrops.is_empty());
    assert_eq!(ids(&segments[0].jobs), [Some(1)]);
    assert_eq!(
        segments[1].backdrops,
        [
            Backdrop {
                rect: a,
                marker: marker(1.0)
            },
            Backdrop {
                rect: b,
                marker: marker(0.5)
            }
        ]
    );
    assert_eq!(
        ids(&segments[1].jobs),
        [Some(2), None],
        "the other callback stays"
    );
    assert_eq!(segments[2].backdrops.len(), 1);
    assert_eq!(segments[2].backdrops[0].rect, rect(150.0, 100.0, 200.0, 180.0));
    assert_eq!(ids(&segments[2].jobs), [Some(3)]);
    let markers_left = segments
        .iter()
        .flat_map(|s| &s.jobs)
        .filter(|job| matches!(&job.primitive, Primitive::Callback(c) if marker_of(c).is_some()))
        .count();
    assert_eq!(markers_left, 0);
}

#[test]
fn a_leading_marker_leaves_an_empty_first_segment() {
    let screen = rect(0.0, 0.0, 400.0, 300.0);
    let a = rect(10.0, 10.0, 50.0, 50.0);
    let segments = split_at_backdrops(vec![marker_job(a, screen, marker(1.0)), mesh(1)]);
    assert_eq!(segments.len(), 2);
    assert!(segments[0].backdrops.is_empty() && segments[0].jobs.is_empty());
    assert_eq!(segments[1].backdrops.len(), 1);
    assert_eq!(ids(&segments[1].jobs), [Some(1)]);
}

#[test]
fn backdrop_quads_scale_to_pixels_cap_the_blur_and_skip_invisible_backdrops() {
    let backdrop = |r: egui::Rect, opacity: f32, blur_points: f32| Backdrop {
        rect: r,
        marker: BackdropMarker {
            opacity,
            blur_points,
            corner_radius: [3.0, 4.0, 5.0, 6.0],
        },
    };
    let quads = backdrop_quads(&[backdrop(rect(10.0, 20.0, 60.0, 50.0), 0.5, 8.0)], 2.0);
    assert_eq!(quads.len(), 1);
    let q = &quads[0];
    assert_eq!(q.texture, TextureRef::Backdrop);
    assert_eq!(q.pos, [20.0, 40.0]);
    assert_eq!(q.size, [100.0, 60.0]);
    assert_eq!(q.blur, 16.0);
    assert_eq!(q.corner_radius, [6.0, 8.0, 10.0, 12.0]);
    assert_eq!(q.color.0[3], 0.5);

    let capped = backdrop_quads(&[backdrop(rect(0.0, 0.0, 10.0, 10.0), 1.0, 40.0)], 2.0);
    assert_eq!(capped[0].blur, MAX_BLUR_PX);

    let none = backdrop_quads(
        &[
            backdrop(rect(0.0, 0.0, 10.0, 10.0), 0.0, 8.0),
            backdrop(rect(0.0, 0.0, 10.0, 10.0), 1.0, 0.0),
            backdrop(egui::Rect::NOTHING, 1.0, 8.0),
            backdrop(rect(5.0, 5.0, 5.0, 9.0), 1.0, 8.0),
            backdrop(rect(0.0, 0.0, 10.0, 10.0), f32::NAN, 8.0),
        ],
        1.0,
    );
    assert!(none.is_empty(), "{none:?}");

    // A broken scale factor falls back to 1.
    let unscaled = backdrop_quads(&[backdrop(rect(1.0, 2.0, 3.0, 4.0), 1.0, 8.0)], f32::NAN);
    assert_eq!(unscaled[0].pos, [1.0, 2.0]);
    assert_eq!(unscaled[0].blur, 8.0);
}

#[test]
fn frost_layer_repaints_only_the_frame_fill_including_nested_shapes() {
    let from = egui::Color32::from_rgb(30, 32, 36);
    let to = crate::theme::frosted_overlay_fill(from);
    assert_eq!(
        to,
        egui::Color32::from_rgba_unmultiplied(30, 32, 36, crate::theme::FROSTED_OVERLAY_ALPHA)
    );
    assert_eq!(to.a(), crate::theme::FROSTED_OVERLAY_ALPHA);
    let r = rect(0.0, 0.0, 10.0, 10.0);
    let mut list = egui::layers::PaintList::default();
    list.add(r, egui::Shape::rect_filled(r, 0.0, from));
    list.add(r, egui::Shape::rect_filled(r, 0.0, egui::Color32::RED));
    list.add(
        r,
        egui::Shape::Vec(vec![
            egui::Shape::rect_filled(r, 0.0, from),
            egui::Shape::circle_filled(r.center(), 2.0, from),
        ]),
    );
    assert_eq!(frost_layer(&mut list, from, to), 2);
    let fills: Vec<egui::Color32> = list
        .all_entries()
        .flat_map(|c| match &c.shape {
            egui::Shape::Rect(r) => vec![r.fill],
            egui::Shape::Vec(v) => v
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Rect(r) => Some(r.fill),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(fills, [to, egui::Color32::RED, to]);
}

fn at(frame: u32) -> f64 {
    f64::from(frame) / 60.0
}

fn release() -> egui::Event {
    egui::Event::PointerButton {
        pos: egui::pos2(5.0, 5.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// One headless pass that shows `popups` framed popups (the first at 20, 20) and runs the fades.
fn pass(ctx: &egui::Context, frame: u32, events: Vec<egui::Event>, popups: usize) -> egui::FullOutput {
    let input = egui::RawInput {
        time: Some(at(frame)),
        screen_rect: Some(rect(0.0, 0.0, 800.0, 600.0)),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, |ui| {
        for i in 0..popups {
            egui::Area::new(egui::Id::new(("popup", i)))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(20.0 + 60.0 * i as f32, 20.0))
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
                    });
                });
        }
        fade_overlays(ui.ctx());
    });
    out.textures_delta.clear();
    out
}

fn blur_settings() -> MotionSettings {
    MotionSettings {
        overlay_blur: true,
        ..MotionSettings::default()
    }
}

/// The markers in a pass's output, in paint order, with their index among the output shapes.
fn markers(out: &egui::FullOutput) -> Vec<(usize, egui::Rect, BackdropMarker)> {
    out.shapes
        .iter()
        .enumerate()
        .filter_map(|(i, clipped)| match &clipped.shape {
            egui::Shape::Callback(callback) => marker_of(callback).map(|m| (i, callback.rect, m)),
            _ => None,
        })
        .collect()
}

/// The indices of the output shapes holding a rectangle filled with `fill` (nested or not).
fn filled_with(out: &egui::FullOutput, fill: egui::Color32) -> Vec<usize> {
    fn has(shape: &egui::Shape, fill: egui::Color32) -> bool {
        match shape {
            egui::Shape::Rect(r) => r.fill == fill,
            egui::Shape::Vec(v) => v.iter().any(|s| has(s, fill)),
            _ => false,
        }
    }
    out.shapes
        .iter()
        .enumerate()
        .filter(|(_, c)| has(&c.shape, fill))
        .map(|(i, _)| i)
        .collect()
}

/// Opens the popup by a click at frame 1, so it fades in from frame 2.
fn click_open(ctx: &egui::Context) {
    pass(ctx, 0, Vec::new(), 0);
    pass(ctx, 1, vec![release()], 0);
}

/// With the preference on and a renderer that can blur, an open popup gets a translucent window
/// fill and one marker over its area painted before the fill; the tessellated frame splits into
/// the part before the popup and the popup, with the popup's area as the backdrop; the status
/// reports the blur on. A popup fading in carries its opacity in the marker.
#[test]
fn an_open_popup_is_frosted_and_marked_for_the_blur() {
    let ctx = egui::Context::default();
    apply_style(&ctx, blur_settings());
    set_supported(&ctx, true);
    click_open(&ctx);
    let opening = pass(&ctx, 2, Vec::new(), 1);
    let opening_markers = markers(&opening);
    assert_eq!(opening_markers.len(), 1, "{opening_markers:?}");
    assert_eq!(
        opening_markers[0].2.opacity, 0.0,
        "opening sizing pass starts at 0"
    );

    let fading = pass(&ctx, 3, Vec::new(), 1);
    let fading_markers = markers(&fading);
    assert_eq!(fading_markers.len(), 1, "{fading_markers:?}");
    let opacity = fading_markers[0].2.opacity;
    assert!(opacity > 0.0 && opacity < 1.0, "fading in: {opacity}");

    let mut out = fading;
    for frame in 4..30 {
        out = pass(&ctx, frame, Vec::new(), 1);
    }
    let area = ctx
        .memory(|m| m.area_rect(egui::Id::new(("popup", 0usize))))
        .expect("the popup's area");
    let window_fill = ctx.global_style().visuals.window_fill;
    let frosted = crate::theme::frosted_overlay_fill(window_fill);
    let found = markers(&out);
    assert_eq!(found.len(), 1, "{found:?}");
    let (index, marked, m) = found[0];
    assert_eq!(marked, area);
    assert_eq!(m.opacity, 1.0);
    assert_eq!(m.blur_points, crate::brand_motion::BACKDROP_BLUR_POINTS);
    let menu_radius = ctx.global_style().visuals.menu_corner_radius;
    assert_eq!(m.corner_radius[0], f32::from(menu_radius.nw));
    let frosted_at = filled_with(&out, frosted);
    assert_eq!(frosted_at.len(), 1, "the popup frame: {frosted_at:?}");
    assert!(index < frosted_at[0], "the marker comes before the frame");
    assert!(
        filled_with(&out, window_fill).is_empty(),
        "no opaque frame fill left"
    );
    let status = overlay_status(&ctx);
    assert!(status.backdrop_blur, "{status:?}");

    let jobs = ctx.tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point);
    let segments = split_at_backdrops(jobs);
    assert_eq!(segments.len(), 2, "{segments:?}");
    assert!(segments[0].backdrops.is_empty());
    assert_eq!(segments[1].backdrops.len(), 1);
    assert_eq!(segments[1].backdrops[0].rect, area);
    assert!(!segments[1].jobs.is_empty(), "the popup draws after its blur");
}

/// With the preference off, under reduced motion, or without a renderer that can blur, no marker
/// is placed, the window fill stays opaque and the status reports the blur off.
#[test]
fn no_blur_without_the_preference_under_reduced_motion_or_without_support() {
    let cases = [
        ("preference off", MotionSettings::default(), true),
        (
            "reduced motion",
            MotionSettings {
                reduced_motion: true,
                ..blur_settings()
            },
            true,
        ),
        ("unsupported", blur_settings(), false),
    ];
    for (name, settings, supported) in cases {
        let ctx = egui::Context::default();
        apply_style(&ctx, settings);
        set_supported(&ctx, supported);
        let mut out = pass(&ctx, 0, Vec::new(), 1);
        for frame in 1..5 {
            out = pass(&ctx, frame, Vec::new(), 1);
        }
        assert!(markers(&out).is_empty(), "{name}");
        let window_fill = ctx.global_style().visuals.window_fill;
        assert_eq!(filled_with(&out, window_fill).len(), 1, "{name}: opaque fill");
        assert!(!overlay_status(&ctx).backdrop_blur, "{name}");
    }
}

/// A popup closed with the pointer keeps its blur while it fades out: its fading copy starts with
/// a marker over the popup's area carrying the fading opacity.
#[test]
fn a_closing_popup_keeps_a_fading_marker() {
    let ctx = egui::Context::default();
    apply_style(&ctx, blur_settings());
    set_supported(&ctx, true);
    click_open(&ctx);
    for frame in 2..30 {
        pass(&ctx, frame, Vec::new(), 1);
    }
    let area = ctx
        .memory(|m| m.area_rect(egui::Id::new(("popup", 0usize))))
        .expect("the popup's area");
    pass(&ctx, 30, vec![release()], 1);
    pass(&ctx, 31, Vec::new(), 0);
    let out = pass(&ctx, 32, Vec::new(), 0);
    let found = markers(&out);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1, area);
    assert!(found[0].2.opacity < 1.0, "{:?}", found[0].2);
    assert_eq!(overlay_status(&ctx).closing.len(), 1);
}

/// At most [`MAX_BACKDROPS`] overlays blur in one frame; the rest keep an opaque fill.
#[test]
fn at_most_max_backdrops_overlays_blur_in_a_frame() {
    let ctx = egui::Context::default();
    apply_style(&ctx, blur_settings());
    set_supported(&ctx, true);
    let count = MAX_BACKDROPS + 2;
    let mut out = pass(&ctx, 0, Vec::new(), count);
    for frame in 1..5 {
        out = pass(&ctx, frame, Vec::new(), count);
    }
    assert_eq!(markers(&out).len(), MAX_BACKDROPS);
    let window_fill = ctx.global_style().visuals.window_fill;
    assert_eq!(filled_with(&out, window_fill).len(), 2);
    let frosted = crate::theme::frosted_overlay_fill(window_fill);
    assert_eq!(filled_with(&out, frosted).len(), MAX_BACKDROPS);
}

/// `appearance.overlay_blur` is a basic appearance switch, off by default, that drives
/// [`MotionSettings::overlay_blur`]; a non-switch value is refused.
#[test]
fn the_overlay_blur_preference_drives_the_settings() {
    use crate::editor_prefs::{EditorPreferences, PrefValue};
    let mut prefs = EditorPreferences::default();
    assert!(!prefs.bool(OVERLAY_BLUR_PREF));
    assert!(!MotionSettings::from_prefs(&prefs).overlay_blur);
    prefs
        .set(OVERLAY_BLUR_PREF, &PrefValue::Bool(true))
        .expect("a switch");
    assert!(MotionSettings::from_prefs(&prefs).overlay_blur);
    let refused = prefs
        .set(OVERLAY_BLUR_PREF, &PrefValue::Text("yes".into()))
        .expect_err("not a switch");
    assert_eq!(refused.code(), "bad_pref_value");
    assert!(prefs.bool(OVERLAY_BLUR_PREF), "the refused value changed nothing");
}

/// `editor.overlay_motion` reports the blur on for the pass and how many overlays the last
/// present blurred.
#[test]
fn the_overlay_motion_method_reports_the_backdrop_blur() {
    let call = |world: &mut World| {
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(m, _)| m.name == "editor.overlay_motion")
            .expect("registered");
        handler(world, &serde_json::json!({})).expect("read-only, no refusals")
    };
    let ctx = egui::Context::default();
    apply_style(&ctx, blur_settings());
    set_supported(&ctx, true);
    for frame in 0..5 {
        pass(&ctx, frame, Vec::new(), 1);
    }
    let mut world = World::new();
    world.insert_resource(blur_settings());
    crate::brand_motion::publish_status(&ctx, &mut world);
    let before = call(&mut world);
    assert_eq!(before["backdrop_blur"], true, "{before}");
    assert_eq!(before["backdrop_blur_drawn"], false, "{before}");
    assert_eq!(before["backdrops_drawn"], 0, "{before}");

    record_drawn(&ctx, &mut world, 1);
    assert_eq!(drawn(&ctx), 1);
    let after = call(&mut world);
    assert_eq!(after["backdrop_blur_drawn"], true, "{after}");
    assert_eq!(after["backdrops_drawn"], 1, "{after}");

    // The next pass carries the count too, so publishing it keeps it.
    pass(&ctx, 5, Vec::new(), 1);
    crate::brand_motion::publish_status(&ctx, &mut world);
    assert_eq!(call(&mut world)["backdrops_drawn"], 1);
}

#[test]
fn support_and_the_drawn_count_start_off() {
    let ctx = egui::Context::default();
    assert!(!supported(&ctx));
    assert_eq!(drawn(&ctx), 0);
    set_supported(&ctx, true);
    assert!(supported(&ctx));
    set_supported(&ctx, false);
    assert!(!supported(&ctx));
}

/// Tightly packed RGBA8 of `texture`.
fn read(device: &RenderDevice, texture: &wgpu::Texture) -> Vec<u8> {
    let (width, height) = (texture.width(), texture.height());
    let padded =
        (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("backdrop readback"),
        size: u64::from(padded) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        texture.size(),
    );
    device.queue.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    let mapped = buffer.slice(..).get_mapped_range().expect("map");
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for row in mapped.chunks(padded as usize) {
        out.extend_from_slice(&row[..(width * 4) as usize]);
    }
    out
}

/// The GPU blur on a target like the editor's surface: a 2-pixel black and white checker turns
/// mid-gray under the popup's backdrop and stays untouched everywhere else; an empty quad list
/// encodes nothing.
#[test]
fn the_gpu_blur_grays_the_frame_under_the_backdrop_and_nowhere_else() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe): {err}"),
    };
    let (width, height) = (200u32, 100u32);
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("frame"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let mut bytes = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let v = if (x / 2 + y / 2).is_multiple_of(2) { 255 } else { 0 };
            bytes.extend_from_slice(&[v, v, v, 255]);
        }
    }
    device.queue.write_texture(
        texture.as_image_copy(),
        &bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        texture.size(),
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut blur = BackdropBlur::default();

    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    assert_eq!(blur.draw(&device, &mut encoder, &texture, &view, Vec::new()), 0);
    device.queue.submit([encoder.finish()]);
    assert_eq!(read(&device, &texture), bytes, "no quads, no change");

    let backdrop = Backdrop {
        rect: rect(40.0, 20.0, 120.0, 70.0),
        marker: BackdropMarker {
            opacity: 1.0,
            blur_points: 4.0,
            corner_radius: [0.0; 4],
        },
    };
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    let quads = backdrop_quads(&[backdrop], 1.0);
    assert_eq!(blur.draw(&device, &mut encoder, &texture, &view, quads), 1);
    device.queue.submit([encoder.finish()]);
    let pixels = read(&device, &texture);
    let at = |x: u32, y: u32| pixels[((y * width + x) * 4) as usize];
    let was = |x: u32, y: u32| bytes[((y * width + x) * 4) as usize];
    for (x, y) in [(80, 45), (60, 30), (100, 60)] {
        assert!((70..190).contains(&at(x, y)), "blurred at {x},{y}: {}", at(x, y));
    }
    for (x, y) in [(10, 10), (150, 80), (30, 45), (130, 45), (80, 10), (80, 85)] {
        assert_eq!(at(x, y), was(x, y), "untouched at {x},{y}");
    }
}
