// SPDX-License-Identifier: MPL-2.0
//! Draw faults of the 2D pass, each checked on what the frame shows: the draw order of a layer
//! that mixes y-sorted and unsorted quads, the smooth-scroll blit, and the light pass. The pixel
//! checks run on a real device (lavapipe in CI). No golden images.

use regia_2d::atlas::{ATLAS_TYPE_PATH, RgbaImage, SpriteAtlas};
use regia_2d::batch::{DrawHint, Frame2d};
use regia_2d::camera::Rect2;
use regia_2d::light::{GpuLight, SpriteNormalMap, visible_disk_area};
use regia_2d::render::{DrawSettings, render_offscreen};
use regia_2d::sprite::{GpuImage, LoadedAtlas, LoadedTileMap};
use regia_2d::tilemap::{
    CookedTileMap, FLIP_DIAGONAL_BIT, FLIP_X_BIT, FLIP_Y_BIT, MapLayer, Orientation, TileLayer, TileMapAsset,
    TilesetDef,
};
use regia_2d::{
    OrthoCamera, PixelPerfect, SPRITE_OVERLAY_ORDER, ScaleMode2d, Sprite, Sprite2dPlugin, SpriteAssets,
    SpritePass, TileMap, sprite_overlay,
};
use regia_app::prelude::*;
use regia_asset::{
    AssetId, AssetManifest, AssetServer, AssetServerSettings, COOKED_FORMAT_VERSION, CookedHeader,
    ManifestEntry, cooked_cache_dir, cooked_file_name, encode_cooked_file,
};
use regia_core::id::TypePathHash;
use regia_core::math::{Affine3A, UVec2, Vec2, Vec3};
use regia_render::RenderDevice;

fn at(x: f32, y: f32, z: f32) -> Affine3A {
    Affine3A::from_translation(Vec3::new(x, y, z))
}

fn solid(size: u32, rgba: [u8; 4]) -> RgbaImage {
    RgbaImage {
        width: size,
        height: size,
        rgba8: rgba.repeat((size * size) as usize),
    }
}

// ---- Draw order ----

/// The sort inputs of one quad. Its place in the slice is its submission order.
#[derive(Clone, Copy, Debug)]
struct Key {
    layer: u32,
    order: i32,
    y: Option<f32>,
    z: f32,
}

/// The rule for two quads, read back to front: layer, order, y (only when both sort by it; higher
/// y is further back), z, submission.
fn pair_before(keys: &[Key], a: usize, b: usize) -> bool {
    let (ka, kb) = (keys[a], keys[b]);
    let y = match (ka.y, kb.y) {
        (Some(ya), Some(yb)) => yb.total_cmp(&ya),
        _ => std::cmp::Ordering::Equal,
    };
    ka.layer
        .cmp(&kb.layer)
        .then(ka.order.cmp(&kb.order))
        .then(y)
        .then(ka.z.total_cmp(&kb.z))
        .then(a.cmp(&b))
        .is_lt()
}

/// The draw order of `keys`, as indices into it (the tint carries the index).
fn drawn(keys: &[Key]) -> Vec<usize> {
    let atlas = LoadedAtlas::new(SpriteAtlas::single("dot", solid(2, [255; 4])));
    let sprite = Sprite::named("a", "dot");
    let mut frame = Frame2d::new();
    for (index, key) in keys.iter().enumerate() {
        frame.set_draw_hint(DrawHint {
            layer: key.layer,
            order: key.order,
            y_key: key.y,
            ..DrawHint::default()
        });
        let tint = [index as f32, 1.0, 1.0, 1.0];
        assert!(frame.push_sprite(&atlas, &sprite, &at(0.0, 0.0, key.z), tint));
    }
    frame
        .prepare()
        .instances
        .iter()
        .map(|quad| quad.color[0] as usize)
        .collect()
}

/// A 64-bit LCG (Knuth's MMIX constants); the high bits are used.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }

    fn key(&mut self, layers: usize, values: &[f32]) -> Key {
        Key {
            layer: self.below(layers) as u32,
            order: self.below(layers) as i32,
            y: (self.below(2) == 0).then(|| values[self.below(values.len())]),
            z: values[self.below(values.len())],
        }
    }
}

const VALUES: [f32; 6] = [0.0, 1.0, -2.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY];

/// Checks the order of `keys` against the pair rule. A pair may leave the rule only when a chain
/// of the other rules contradicts it (a cycle through a third quad), and then the unsorted quad is
/// the later one.
fn check_order(keys: &[Key]) {
    let order = drawn(keys);
    let mut sorted = order.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        (0..keys.len()).collect::<Vec<_>>(),
        "every quad once: {keys:?}"
    );
    for (at, &a) in order.iter().enumerate() {
        for &b in &order[at + 1..] {
            if pair_before(keys, a, b) {
                continue;
            }
            assert!(
                keys[a].y.is_some() && keys[b].y.is_none(),
                "{a} is drawn before {b} against the rule: {keys:?} drew {order:?}"
            );
            let cycle = (0..keys.len()).any(|c| pair_before(keys, a, c) && pair_before(keys, c, b));
            assert!(cycle, "{a} before {b} without a cycle: {keys:?} drew {order:?}");
        }
    }
}

#[test]
fn a_layer_mixing_y_sorted_and_unsorted_quads_has_one_total_order() {
    let mut rng = Lcg(6);
    for _ in 0..20_000 {
        let keys: [Key; 3] = std::array::from_fn(|_| rng.key(2, &VALUES));
        check_order(&keys);
    }
    // Enough quads for the merge sort: it reports a comparison that is not transitive.
    for round in 0..200 {
        let keys: Vec<Key> = (0..20 + round).map(|_| rng.key(1 + round % 2, &VALUES)).collect();
        check_order(&keys);
    }
}

/// A ground sprite behind y-sorted actors and a roof above them, none of them y-sorted: the orders
/// the pair rule already defines stay.
#[test]
fn unsorted_quads_stay_behind_and_in_front_of_y_sorted_ones_by_z() {
    let key = |y: Option<f32>, z: f32| Key {
        layer: 0,
        order: 0,
        y,
        z,
    };
    let keys = [
        key(None, 1.0),
        key(Some(0.0), 0.0),
        key(Some(100.0), 0.0),
        key(None, -1.0),
    ];
    assert_eq!(drawn(&keys), vec![3, 2, 1, 0]);
}

// ---- Pixels ----

fn device() -> RenderDevice {
    RenderDevice::shared_headless().expect("headless GPU (lavapipe)")
}

fn camera(center: Vec2) -> OrthoCamera {
    OrthoCamera {
        center,
        pixels_per_unit: 1.0,
        rotation: 0.0,
    }
}

fn render(frame: Frame2d, settings: DrawSettings, size: UVec2, clear: [f64; 4]) -> Vec<[u8; 4]> {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    render_offscreen(
        &device(),
        frame.prepare(),
        settings,
        size.x,
        size.y,
        format,
        clear,
    )
    .expect("offscreen")
    .as_chunks::<4>()
    .0
    .to_vec()
}

// ---- Smooth scrolling ----

const ART: u32 = 60;

/// A square of `ART` world units centred on the origin whose texel at column `x`, row `y` (from the
/// top) is `[4 x, 4 y, 255]`, so a drawn pixel names the texel it shows.
fn art_frame() -> Frame2d {
    let mut rgba8 = Vec::new();
    for y in 0..ART {
        for x in 0..ART {
            rgba8.extend_from_slice(&[(x * 4) as u8, (y * 4) as u8, 255, 255]);
        }
    }
    let page = RgbaImage {
        width: ART,
        height: ART,
        rgba8,
    };
    let atlas = LoadedAtlas::new(SpriteAtlas::single("art", page));
    let mut frame = Frame2d::new();
    assert!(frame.push_sprite(&atlas, &Sprite::named("a", "art"), &at(0.0, 0.0, 0.0), [1.0; 4]));
    frame
}

fn scroll_settings(pp: PixelPerfect, center: Vec2, scale_mode: ScaleMode2d) -> DrawSettings {
    DrawSettings {
        camera: camera(center),
        pixel_perfect: Some(pp),
        smooth_scroll: true,
        scale_mode,
        clear: Some([0.0, 0.0, 0.0, 1.0]),
        ..DrawSettings::default()
    }
}

const BAR: [u8; 4] = [255, 0, 0, 255];

fn bars(width: u32, height: u32) -> PixelPerfect {
    PixelPerfect {
        bar_color: [1.0, 0.0, 0.0, 1.0],
        ..PixelPerfect::new(width, height)
    }
}

/// Every window pixel shows the texel the mouse mapping finds under its centre, and the bars stay
/// bars. `to_virtual` is the window-to-virtual step of the scale mode. A centre within a thousandth
/// of a texel edge may show either side.
fn check_against_the_mouse(
    pixels: &[[u8; 4]],
    window: UVec2,
    pp: PixelPerfect,
    center: Vec2,
    to_virtual: impl Fn(Vec2) -> Option<Vec2>,
) {
    let size = pp.virtual_size.as_vec2();
    let view = camera(center).view(size);
    for y in 0..window.y {
        for x in 0..window.x {
            let got = pixels[(y * window.x + x) as usize];
            let point = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
            let Some(local) = to_virtual(point) else {
                assert_eq!(got, BAR, "bar at {x},{y} of {window} for camera {center}");
                continue;
            };
            let world = view.screen_to_world(local, Rect2::new(0.0, 0.0, size.x, size.y));
            let texel = Vec2::new(world.x, -world.y) + Vec2::splat(ART as f32 * 0.5);
            let shows = |channel: u8, at: f32| {
                let texel = f32::from(channel) / 4.0;
                texel >= at.floor() - f32::from(u8::from(at.fract() < 1.0e-3))
                    && texel <= at.floor() + f32::from(u8::from(at.fract() > 0.999))
            };
            assert!(
                got[2] == 255 && got[0].is_multiple_of(4) && shows(got[0], texel.x) && shows(got[1], texel.y),
                "pixel {x},{y} of {window} shows {got:?}, the mouse finds texel {texel} for camera {center}"
            );
        }
    }
}

#[test]
fn smooth_scroll_shows_the_picture_the_mouse_mapping_finds() {
    // An exact fit, bars on both axes, odd virtual sizes, and a window smaller than the target.
    for (virtual_size, window) in [
        ([16, 12], [64, 48]),
        ([16, 12], [70, 53]),
        ([15, 11], [60, 44]),
        ([16, 12], [11, 9]),
    ] {
        let pp = bars(virtual_size[0], virtual_size[1]);
        let window = UVec2::from(window);
        for step in 0..18 {
            // Through two virtual pixel borders and through zero.
            let center = Vec2::new(-1.0 + step as f32 * 0.125, 1.0 - step as f32 * 0.125);
            let settings = scroll_settings(pp, center, ScaleMode2d::Integer);
            let pixels = render(art_frame(), settings, window, [0.0; 4]);
            check_against_the_mouse(&pixels, window, pp, center, |p| pp.window_to_virtual(window, p));
        }
    }
}

#[test]
fn smooth_scroll_with_a_fractional_scale_stays_in_the_letterbox() {
    let pp = bars(16, 12);
    let window = UVec2::new(41, 40);
    let lb = pp.fractional_letterbox(window);
    for center in [Vec2::ZERO, Vec2::new(0.3, 0.7), Vec2::new(-0.6, 5.2)] {
        let settings = scroll_settings(pp, center, ScaleMode2d::Fractional);
        let pixels = render(art_frame(), settings, window, [0.0; 4]);
        check_against_the_mouse(&pixels, window, pp, center, |p| {
            let local = (p - Vec2::new(lb.x, lb.y)) / lb.scale;
            let inside = local.cmpge(Vec2::ZERO).all() && local.cmplt(pp.virtual_size.as_vec2()).all();
            inside.then_some(local)
        });
    }
}

/// A quarter of a virtual pixel at scale 4 is one window pixel: each step to the right moves the
/// whole picture one window pixel to the left, also over a virtual pixel border.
#[test]
fn a_camera_moving_right_moves_the_picture_left_without_a_jump() {
    let pp = bars(16, 12);
    let window = UVec2::new(64, 48);
    let shot = |step: i32| {
        let center = Vec2::new(step as f32 * 0.25, 0.0);
        render(
            art_frame(),
            scroll_settings(pp, center, ScaleMode2d::Integer),
            window,
            [0.0; 4],
        )
    };
    let mut last = shot(-5);
    for step in -4..6 {
        let next = shot(step);
        for (before, after) in last.chunks(64).zip(next.chunks(64)) {
            assert_eq!(before[1..], after[..63], "step {step}");
        }
        last = next;
    }
}

/// A rotated camera is not floored onto the grid, so there is no remainder to shift by either.
#[test]
fn smooth_scroll_keeps_a_rotated_camera_centred() {
    let pp = bars(16, 16);
    let window = UVec2::new(64, 64);
    for center in [Vec2::ZERO, Vec2::new(0.5, 0.25)] {
        let mut settings = scroll_settings(pp, center, ScaleMode2d::Integer);
        // A quarter turn counter-clockwise: the world right of the centre is at the top.
        settings.camera.rotation = std::f32::consts::FRAC_PI_2;
        let mut frame = Frame2d::new();
        let atlas = LoadedAtlas::new(SpriteAtlas::single("dot", solid(1, [255; 4])));
        let mut dot = Sprite::named("a", "dot");
        dot.size = Some([4.0, 4.0]);
        // Its corner nearest the centre of the view is the centre itself.
        assert!(frame.push_sprite(&atlas, &dot, &at(center.x + 2.0, center.y + 2.0, 0.0), [1.0; 4]));
        let pixels = render(frame, settings, window, [0.0; 4]);
        let lit: Vec<(u32, u32)> = (0..64 * 64)
            .filter(|&i| pixels[i as usize][0] > 128)
            .map(|i| (i % 64, i / 64))
            .collect();
        let bounds = (
            lit.iter().map(|p| p.0).min(),
            lit.iter().map(|p| p.0).max(),
            lit.iter().map(|p| p.1).min(),
            lit.iter().map(|p| p.1).max(),
        );
        assert_eq!(
            bounds,
            (Some(16), Some(31), Some(16), Some(31)),
            "camera {center}"
        );
    }
}

// ---- Lights ----

const LIT: UVec2 = UVec2::new(32, 32);

fn lit_settings(light: GpuLight, clear: Option<[f32; 4]>) -> DrawSettings {
    DrawSettings {
        camera: camera(Vec2::ZERO),
        clear,
        lighting: true,
        lights: vec![light],
        ambient: [0.0; 3],
        ..DrawSettings::default()
    }
}

/// A 32 unit sprite of `page` on sort layer `layer`, over the whole view.
fn push_cover(frame: &mut Frame2d, page: RgbaImage, layer: u32) {
    let atlas = LoadedAtlas::new(SpriteAtlas::single("cover", page));
    let mut sprite = Sprite::named("a", "cover");
    sprite.size = Some([32.0, 32.0]);
    frame.set_draw_hint(DrawHint {
        layer,
        ..DrawHint::default()
    });
    assert!(frame.push_sprite(&atlas, &sprite, &at(0.0, 0.0, 0.0), [1.0; 4]));
}

/// The ground of layer 0, whose normals all point along +X.
fn push_ground(frame: &mut Frame2d) {
    frame.set_normal_image(Some(GpuImage::new(solid(1, [255, 128, 128, 255]))));
    push_cover(frame, solid(1, [255; 4]), 0);
}

/// A flat sprite in front of a normal-mapped one is lit as itself: by its own (up) normal and by the
/// lights of its own layer. Where it is transparent the ground keeps its normal and its layer.
#[test]
fn a_flat_sprite_in_front_of_a_normal_mapped_one_keeps_its_normal_and_layer() {
    let mut front = solid(2, [255; 4]);
    for left in [0, 2] {
        front.rgba8[left * 4 + 3] = 0;
    }
    let shot = |layers: u32, x: f32, with_front: bool| {
        let light = GpuLight::point([x, 0.0], [1.0; 3], 1.0, 200.0, 0.0, 8.0, layers);
        let mut frame = Frame2d::new();
        push_ground(&mut frame);
        if with_front {
            push_cover(&mut frame, front.clone(), 1);
        }
        render(
            frame,
            lit_settings(light, Some([0.0, 0.0, 0.0, 1.0])),
            LIT,
            [0.0; 4],
        )
    };
    let (margin, body) = (16 * 32 + 4, 16 * 32 + 20);
    // A light of layer 1 only, over the sprite.
    let front_light = shot(1 << 1, 4.0, true);
    assert!(
        front_light[body][0] > 200,
        "the front sprite is lit: {:?}",
        front_light[body]
    );
    assert_eq!(front_light[margin][0], 0, "its light does not reach the ground");
    // A light of layer 0 only, far on the +X side the ground faces.
    let ground_light = shot(1 << 0, 60.0, true);
    assert_eq!(
        ground_light[body][0], 0,
        "the ground's light does not reach the front sprite"
    );
    assert_eq!(ground_light[margin], shot(1 << 0, 60.0, false)[margin]);
    assert!(
        ground_light[margin][0] > 200,
        "the ground is lit: {:?}",
        ground_light[margin]
    );
}

/// Lit sprites drawn over a frame that is already there (no clear color): the frame stays where no
/// sprite is, a half transparent sprite mixes with it, and nothing of the last frame is left.
#[test]
fn lit_sprites_without_a_clear_draw_over_the_frame_and_leave_no_trail() {
    let device = device();
    let light = GpuLight::point([0.0, 0.0], [1.0; 3], 1.0, 500.0, 0.0, 1.0e6, u32::MAX);
    let green = [0.0, 1.0, 0.0, 1.0];
    let pass = SpritePass::default();
    let mut overlay = regia_render::WindowOverlay::default();
    overlay.insert_shared(SPRITE_OVERLAY_ORDER, "sprites2d", sprite_overlay(&pass));
    let shot = |x: Option<f32>| {
        let mut frame = Frame2d::new();
        if let Some(x) = x {
            let atlas = LoadedAtlas::new(SpriteAtlas::single("dot", solid(8, [255; 4])));
            let tint = [1.0, 0.0, 0.0, 0.5];
            assert!(frame.push_sprite(&atlas, &Sprite::named("a", "dot"), &at(x, 0.0, 0.0), tint));
        }
        {
            let mut state = pass.0.lock().expect("pass");
            state.prepared = frame.prepare();
            state.prepared.generation = 0;
            state.settings = lit_settings(light, None);
        }
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let bytes = regia_render::clear_to_pixels_format(&device, green, 32, 32, format, Some(&overlay));
        bytes.expect("offscreen").as_chunks::<4>().0.to_vec()
    };
    let (left, right) = (16 * 32 + 8, 16 * 32 + 24);
    let mixed = |p: [u8; 4]| p[0].abs_diff(128) <= 2 && p[1].abs_diff(128) <= 2 && p[2] == 0;
    let first = shot(Some(-8.0));
    assert!(mixed(first[left]), "half red over green: {:?}", first[left]);
    assert_eq!(first[right], [0, 255, 0, 255], "the frame under the 2D view");
    let second = shot(Some(8.0));
    assert!(mixed(second[right]), "half red over green: {:?}", second[right]);
    assert_eq!(second[left], [0, 255, 0, 255], "no trail of the first frame");
    assert_eq!(shot(None), vec![[0, 255, 0, 255]; 32 * 32], "an empty lit frame");
}

/// A light much larger than the view still counts, and by the part of the view it covers.
#[test]
fn a_light_larger_than_the_view_is_not_culled() {
    let view = Rect2::new(-160.0, -90.0, 320.0, 180.0);
    let covered = visible_disk_area([0.0, 0.0], 750.0, &view);
    assert!((covered - 320.0 * 180.0).abs() < 1.0, "the whole view: {covered}");
    // Moving the light never makes it blink while its disk covers the view.
    for step in 0..200 {
        let position = [step as f32 * 2.0, step as f32];
        let area = visible_disk_area(position, 750.0, &view);
        assert!(
            (area - 320.0 * 180.0).abs() < 1.0,
            "light at {position:?}: {area}"
        );
    }
    // Half of the view, a sliver at the rim, and a disk whose square overlaps while it does not.
    let half = visible_disk_area([100_000.0, 0.0], 100_000.0, &view);
    assert!((half / (160.0 * 180.0) - 1.0).abs() < 0.1, "{half}");
    assert!(visible_disk_area([-259.0, 0.0], 100.0, &view) > 0.0);
    assert_eq!(visible_disk_area([-250.0, -180.0], 100.0, &view), 0.0);
}

/// The lit side of a normal-mapped tile follows the tile in all eight Tiled orientations. The color
/// image is white in its top half, so where the bright half is drawn is where image-up points; the
/// normals all lean image-up, so a light on that side is the bright one.
#[test]
fn tile_normals_turn_with_the_tile_in_every_orientation() {
    let mut top_half = solid(16, [255; 4]);
    for texel in top_half.rgba8[16 * 8 * 4..].as_chunks_mut::<4>().0 {
        *texel = [0, 0, 0, 255];
    }
    let shot = |image: &RgbaImage, raw_gid: u32, light: Option<[f32; 2]>| {
        let set = TilesetDef {
            name: "t".into(),
            first_gid: 1,
            image: "t.png".into(),
            image_width: 16,
            image_height: 16,
            tile_width: 16,
            tile_height: 16,
            columns: 1,
            tile_count: 1,
            spacing: 0,
            margin: 0,
            tiles: Vec::new(),
            properties: Default::default(),
        };
        let layer = TileLayer {
            name: "ground".into(),
            visible: true,
            opacity: 1.0,
            offset: [0.0, 0.0],
            data: vec![raw_gid],
            properties: Default::default(),
        };
        let mut map = LoadedTileMap::new(CookedTileMap {
            version: 1,
            map: TileMapAsset {
                version: 1,
                orientation: Orientation::Orthogonal,
                width: 1,
                height: 1,
                tile_width: 16,
                tile_height: 16,
                background: None,
                tilesets: vec![set],
                layers: vec![MapLayer::Tiles(layer)],
                properties: Default::default(),
            },
            images: vec![image.clone()],
        });
        map.set_tileset_normal(0, solid(1, [128, 255, 128, 255]));
        let mut frame = Frame2d::new();
        let place = at(-8.0, -8.0, 0.0);
        assert_eq!(frame.push_tilemap(&map, &TileMap::new("m"), &place, [1.0; 4]), 1);
        let clear = Some([0.0, 0.0, 0.0, 1.0]);
        let settings = match light {
            Some(position) => lit_settings(
                GpuLight::point(position, [1.0; 3], 1.0, 500.0, 0.0, 8.0, u32::MAX),
                clear,
            ),
            None => DrawSettings {
                camera: camera(Vec2::ZERO),
                clear,
                ..DrawSettings::default()
            },
        };
        render(frame, settings, UVec2::splat(16), [0.0; 4])
    };
    let white = solid(16, [255; 4]);
    let bits = [FLIP_X_BIT, FLIP_Y_BIT, FLIP_DIAGONAL_BIT];
    for orientation in 0..8u32 {
        let raw_gid = (0..3).fold(1, |gid, bit| {
            gid | if orientation >> bit & 1 == 1 { bits[bit] } else { 0 }
        });
        let unlit = shot(&top_half, raw_gid, None);
        let mut up = Vec2::ZERO;
        for (index, pixel) in unlit.iter().enumerate() {
            if pixel[0] > 128 {
                up += Vec2::new((index % 16) as f32 - 7.5, 7.5 - (index / 16) as f32);
            }
        }
        let up = up.normalize() * 60.0;
        let center = 8 * 16 + 8;
        let facing = shot(&white, raw_gid, Some([up.x, up.y]))[center][0];
        let behind = shot(&white, raw_gid, Some([-up.x, -up.y]))[center][0];
        assert!(
            facing > 150 && behind < 20,
            "orientation {orientation:#b}, image-up {up}: {facing} from the front, {behind} from behind"
        );
    }
}

// ---- Assets ----

/// The normal-map atlas of a sprite is loaded from the asset server like its color atlas, and stays
/// loaded while the component names it.
#[test]
fn the_atlas_of_a_sprite_normal_map_is_loaded() {
    let root = regia_test_utils::unique_temp_dir("sprite-normal-map-load");
    let cache = cooked_cache_dir(&root, "linux");
    std::fs::create_dir_all(&cache).expect("cache dir");
    let paths = ["hero.atlas.ron", "hero.normal.atlas.ron"];
    let mut entries = Vec::new();
    for (n, path) in paths.iter().enumerate() {
        let id = AssetId(regia_core::id::Guid::from_u128(0x2D00 + n as u128));
        let payload = SpriteAtlas::single("dot", solid(4, [128, 128, 255, 255]));
        let payload = payload.to_postcard().expect("atlas");
        let header = CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: TypePathHash::of(ATLAS_TYPE_PATH),
            asset_id: id,
            importer_version: 1,
            dependencies: Vec::new(),
            payload_len: payload.len() as u64,
        };
        let file = encode_cooked_file(&header, &payload).expect("cooked file");
        std::fs::write(cache.join(cooked_file_name(id)), file).expect("write");
        entries.push(ManifestEntry {
            id,
            path: (*path).into(),
            type_path: ATLAS_TYPE_PATH.into(),
        });
    }
    AssetManifest { entries }
        .write_to_cache(&cache)
        .expect("manifest");
    let server = AssetServer::open(AssetServerSettings {
        project_root: root.clone(),
        platform: "linux".into(),
        content_dir: None,
    });
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, regia_scene::ScenePlugin, Sprite2dPlugin));
    app.insert_resource(server.expect("asset server"));
    let sprite = app
        .world_mut()
        .spawn((
            Sprite::named(paths[0], "dot"),
            SpriteNormalMap {
                atlas: paths[1].into(),
            },
            regia_scene::Transform::IDENTITY,
        ))
        .id();
    for _ in 0..3 {
        app.update();
        let assets = app.world().resource::<SpriteAssets>();
        assert!(assets.atlas(paths[0]).is_some());
        assert!(assets.atlas(paths[1]).is_some(), "the normal atlas is loaded");
        let state = app.world().resource::<SpritePass>().0.lock().expect("pass");
        assert_eq!(state.prepared.normal_images.len(), 1, "and drawn");
    }
    app.world_mut().entity_mut(sprite).remove::<SpriteNormalMap>();
    app.update();
    assert!(
        app.world().resource::<SpriteAssets>().atlas(paths[1]).is_none(),
        "released"
    );
    let _ = std::fs::remove_dir_all(&root);
}
