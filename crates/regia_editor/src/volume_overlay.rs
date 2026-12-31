// SPDX-License-Identifier: MPL-2.0
//! Show ▸ Post volumes (ADR-7593): every post volume's outline in the viewport, the editor-side
//! view of the runtime's `post_volumes` debug overlay (ADR-2323).
//!
//! The segments are [`regia_render::post_volume_outline`], the data `render.post_volume_gizmos`
//! hands to agents and the runtime overlay draws: the shape in its priority color
//! ([`regia_render::post_volume_gizmos::priority_color`]) and the outer edge of its blend band
//! dimmed by [`regia_render::post_volume_gizmos::BAND_DIM`]. Disabled, unbound, newer-format and
//! degenerate volumes draw nothing, as in the runtime overlay; editor-internal entities
//! (`visibility::is_hidden`) draw nothing, as their icons. The flag is [`crate::views::ShowFlags::post_volumes`] (`editor.set_viewport
//! { post_volumes }`), off by default and hidden in game view.
//!
//! The live panel adds [`post_volume_shapes`] to its overlay shapes; captures paint them with
//! [`paint_capture_post_volumes`] after the other overlays.
//!
//! Weather volumes ([`regia_vfx::weather::WeatherVolume`]) are painted in the edit view on every
//! frame: a box is its twelve edges and a sphere is three circles. Game view and a possessed
//! camera draw none. A disabled volume, an unbound volume, an empty shape, a non-finite extent
//! and an editor-hidden entity draw nothing.

use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_render::post_volume_gizmos::{BAND_DIM, priority_color};
use regia_render::{PostVolume, PostVolumeShape};
use regia_scene::GlobalTransform;
use regia_vfx::weather::{WeatherVolume, WeatherVolumeShape};

use crate::overlays::OverlayShape;
use crate::render::PaneFrame;
use crate::views::{ViewCamera, ViewportLayout};

/// Most post-volume segments one pane draws (a scene full of convex hulls draws its first ones).
pub const MAX_POST_VOLUME_SEGMENTS: usize = 8192;

fn color32(c: regia_core::math::Color, scale: f32) -> egui::Color32 {
    let to = |v: f32| ((v * scale).clamp(0.0, 1.0) * 255.0).round() as u8;
    egui::Color32::from_rgb(to(c.r), to(c.g), to(c.b))
}

/// The shapes the runtime overlay draws too (its `drawable` rule): an unbound volume covers the
/// world, and a zero or non-finite box or sphere and an invalid hull contribute nothing.
fn drawable(shape: &PostVolumeShape) -> bool {
    match shape {
        PostVolumeShape::Unbound => false,
        PostVolumeShape::Box { half_extents } => half_extents.iter().all(|h| h.is_finite() && *h != 0.0),
        PostVolumeShape::Sphere { radius } => radius.is_finite() && *radius != 0.0,
        PostVolumeShape::ConvexHull { .. } => shape.is_valid(),
    }
}

/// Edit-view wire color of a weather volume. One color for every volume.
const WEATHER_VOLUME_COLOR: egui::Color32 = egui::Color32::from_rgb(126, 200, 227);

/// Segments in one weather-volume circle.
const WEATHER_SPHERE_STEPS: usize = 16;

/// The twelve edges of a box. Corner `n` has local sign bits `x = n & 1`, `y = n & 2`, `z = n & 4`.
const BOX_EDGES: [(usize, usize); 12] = [
    (0, 1),
    (0, 2),
    (0, 4),
    (1, 3),
    (1, 5),
    (2, 3),
    (2, 6),
    (3, 7),
    (4, 5),
    (4, 6),
    (5, 7),
    (6, 7),
];

/// Whether the viewport draws `volume`: enabled, finite, and a shape that encloses space.
fn weather_drawable(volume: &WeatherVolume) -> bool {
    if !volume.enabled {
        return false;
    }
    match volume.shape {
        WeatherVolumeShape::Unbound => false,
        WeatherVolumeShape::Box { half_extents } => half_extents
            .iter()
            .all(|extent| extent.is_finite() && *extent != 0.0),
        WeatherVolumeShape::Sphere { radius } => radius.is_finite() && radius != 0.0,
    }
}

fn push_segment(out: &mut Vec<(Vec3, Vec3, egui::Color32)>, a: Vec3, b: Vec3) {
    if out.len() >= MAX_POST_VOLUME_SEGMENTS {
        return;
    }
    out.push((a, b, WEATHER_VOLUME_COLOR));
}

fn push_weather_box(
    out: &mut Vec<(Vec3, Vec3, egui::Color32)>,
    world_from_local: &GlobalTransform,
    half: [f32; 3],
) {
    let half = [half[0].abs(), half[1].abs(), half[2].abs()];
    let mut corners = [Vec3::ZERO; 8];
    for (index, corner) in corners.iter_mut().enumerate() {
        let x = if index & 1 == 0 { -half[0] } else { half[0] };
        let y = if index & 2 == 0 { -half[1] } else { half[1] };
        let z = if index & 4 == 0 { -half[2] } else { half[2] };
        *corner = world_from_local.0.transform_point3(Vec3::new(x, y, z));
    }
    for (a, b) in BOX_EDGES {
        push_segment(out, corners[a], corners[b]);
    }
}

fn push_weather_circle(
    out: &mut Vec<(Vec3, Vec3, egui::Color32)>,
    world_from_local: &GlobalTransform,
    radius: f32,
    axis: usize,
) {
    let radius = radius.abs();
    let point = |step: usize| {
        let turns = (step as f32) * std::f32::consts::TAU / (WEATHER_SPHERE_STEPS as f32);
        let (sin, cos) = turns.sin_cos();
        let local = match axis {
            0 => Vec3::new(0.0, cos * radius, sin * radius),
            1 => Vec3::new(cos * radius, 0.0, sin * radius),
            _ => Vec3::new(cos * radius, sin * radius, 0.0),
        };
        world_from_local.0.transform_point3(local)
    };
    let first = point(0);
    let mut previous = first;
    for step in 1..=WEATHER_SPHERE_STEPS {
        let next = if step == WEATHER_SPHERE_STEPS {
            first
        } else {
            point(step)
        };
        push_segment(out, previous, next);
        previous = next;
    }
}

/// World-space wire edges of weather volumes in `world`.
///
/// A box is its twelve edges and a sphere is three circles of 16 segments. A disabled volume, an
/// unbound volume, an empty shape, a non-finite extent and an editor-hidden entity draw nothing.
/// The edit view paints the result; game view does not.
#[must_use]
pub fn weather_volume_segments(world: &World) -> Vec<(Vec3, Vec3, egui::Color32)> {
    let Some(mut query) = world.try_query::<(Entity, &WeatherVolume, &GlobalTransform)>() else {
        return Vec::new();
    };
    let mut volumes: Vec<(Entity, &WeatherVolume, &GlobalTransform)> = query.iter(world).collect();
    volumes.sort_by_key(|(entity, _, _)| *entity);
    let mut out = Vec::new();
    for (entity, volume, world_from_local) in volumes {
        if !weather_drawable(volume) || crate::visibility::is_hidden(world, entity) {
            continue;
        }
        match volume.shape {
            WeatherVolumeShape::Box { half_extents } => {
                push_weather_box(&mut out, world_from_local, half_extents)
            }
            WeatherVolumeShape::Sphere { radius } => {
                for axis in 0..3 {
                    push_weather_circle(&mut out, world_from_local, radius, axis);
                }
            }
            WeatherVolumeShape::Unbound => {}
        }
    }
    out
}

/// Every drawable post volume's outline as world segments with their colors: the shape in its
/// priority color, the blend band's outer edge dimmed. Sorted by entity so the cap
/// ([`MAX_POST_VOLUME_SEGMENTS`]) is stable.
#[must_use]
pub fn post_volume_segments(world: &World) -> Vec<(Vec3, Vec3, egui::Color32)> {
    let _span = tracing::debug_span!(target: "regia_editor", "post_volume_overlay").entered();
    let Some(mut query) = world.try_query::<(Entity, &PostVolume, &GlobalTransform)>() else {
        return Vec::new();
    };
    let mut volumes: Vec<(Entity, &PostVolume, &GlobalTransform)> = query
        .iter(world)
        .filter(|(entity, volume, _)| {
            volume.enabled
                && volume.is_supported()
                && drawable(&volume.shape)
                && !crate::visibility::is_hidden(world, *entity)
        })
        .collect();
    volumes.sort_by_key(|(entity, _, _)| *entity);
    let mut out = Vec::new();
    for (_, volume, world_from_local) in volumes {
        let Some(outline) = regia_render::post_volume_outline(volume, world_from_local) else {
            continue;
        };
        let base = priority_color(volume.priority);
        let shape = color32(base, 1.0);
        let band = color32(base, BAND_DIM);
        let lines = outline
            .shape
            .iter()
            .map(|s| (s, shape))
            .chain(outline.band.iter().map(|s| (s, band)));
        for ([a, b], color) in lines {
            if out.len() >= MAX_POST_VOLUME_SEGMENTS {
                return out;
            }
            out.push((Vec3::from_array(*a), Vec3::from_array(*b), color));
        }
    }
    out
}

/// A world segment clipped in front of the eye and projected into the pane (the rule the other
/// viewport helpers use).
fn project_segment(view: &ViewCamera, size: Vec2, a: Vec3, b: Vec3) -> Option<(Vec2, Vec2)> {
    let near = if view.ortho {
        view.near * 0.5
    } else {
        view.near * 2.5
    };
    let (a, b) = crate::viewport::clip_segment_to_near(view.eye, view.forward(), near, a, b)?;
    Some((view.project(a, size)?, view.project(b, size)?))
}

/// [`weather_volume_segments`] as pane lines for a view of `size` pixels.
#[must_use]
pub fn weather_volume_shapes(world: &World, view: &ViewCamera, size: Vec2) -> Vec<OverlayShape> {
    weather_volume_segments(world)
        .into_iter()
        .filter_map(|(a, b, color)| {
            project_segment(view, size, a, b).map(|(a, b)| OverlayShape::Line {
                a,
                b,
                color,
                thickness: 0,
            })
        })
        .collect()
}

/// [`post_volume_segments`] as pane lines for a view of `size` pixels.
#[must_use]
pub fn post_volume_shapes(world: &World, view: &ViewCamera, size: Vec2) -> Vec<OverlayShape> {
    post_volume_segments(world)
        .into_iter()
        .filter_map(|(a, b, color)| {
            project_segment(view, size, a, b).map(|(a, b)| OverlayShape::Line {
                a,
                b,
                color,
                thickness: 0,
            })
        })
        .collect()
}

/// [`post_volume_shapes`] for the shown state of the volumes kind (VPD-05): with `depth`, only
/// the runs of each line no nearer surface covers.
#[must_use]
pub fn post_volume_shapes_with_depth(
    world: &World,
    view: &ViewCamera,
    size: Vec2,
    depth: Option<&crate::overlays::OverlayDepth>,
) -> Vec<OverlayShape> {
    let mut out = Vec::new();
    for (a, b, color) in post_volume_segments(world) {
        crate::overlays::push_line_depth(&mut out, view, size, (a, b), color, depth);
    }
    out
}

/// Paints the post-volume outlines into a captured pane when `layout`'s effective show flags for
/// its active pane ask for them (never through a possessed game camera). `None` reads the world's
/// [`ViewportLayout`].
pub fn paint_capture_post_volumes(frame: &mut PaneFrame, world: &World, layout: Option<&ViewportLayout>) {
    let pane = layout.map_or_else(
        || {
            world
                .get_resource::<ViewportLayout>()
                .map_or(0, ViewportLayout::active_pane)
        },
        ViewportLayout::active_pane,
    );
    paint_capture_post_volumes_for_pane(frame, world, layout, pane);
}

/// [`paint_capture_post_volumes`] for an explicit `pane` index (0-3), using that pane's own show
/// flags and icon filters (ADR-14089).
pub fn paint_capture_post_volumes_for_pane(
    frame: &mut PaneFrame,
    world: &World,
    layout: Option<&ViewportLayout>,
    pane: usize,
) {
    if frame.info.possessed {
        return;
    }
    let show = match layout {
        Some(layout) => layout.pane_show(pane),
        None => world
            .get_resource::<ViewportLayout>()
            .map(|layout| layout.pane_show(pane))
            .unwrap_or_default(),
    };
    if !show.post_volumes {
        return;
    }
    let size = Vec2::new(frame.image.width() as f32, frame.image.height() as f32);
    let shapes = if show.icon_filter.is_depth_tested("volumes") {
        let depth = frame
            .ids
            .as_ref()
            .and_then(|ids| crate::overlays::OverlayDepth::new(ids, size));
        post_volume_shapes_with_depth(world, &frame.view, size, depth.as_ref())
    } else {
        post_volume_shapes(world, &frame.view, size)
    };
    crate::overlays::paint_shapes(&mut frame.image, &shapes);
}

/// Paints weather-volume wires into a captured pane. Game view and a possessed camera draw none.
/// `None` reads the world's [`ViewportLayout`] for the game-view flag.
pub fn paint_capture_weather_volumes_for_pane(
    frame: &mut PaneFrame,
    world: &World,
    layout: Option<&ViewportLayout>,
) {
    if frame.info.possessed {
        return;
    }
    let game_view = match layout {
        Some(layout) => layout.game_view,
        None => world
            .get_resource::<ViewportLayout>()
            .is_some_and(|layout| layout.game_view),
    };
    if game_view {
        return;
    }
    let size = Vec2::new(frame.image.width() as f32, frame.image.height() as f32);
    let shapes = weather_volume_shapes(world, &frame.view, size);
    crate::overlays::paint_shapes(&mut frame.image, &shapes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewport::EditorCamera;
    use crate::views::{ShowFlags, ViewKind};
    use regia_scene::prelude::Transform;

    fn spawn_volume(world: &mut World, at: Vec3, volume: PostVolume) -> Entity {
        let transform = Transform::from_translation(at);
        world
            .spawn((transform, GlobalTransform(transform.compute_affine()), volume))
            .id()
    }

    fn boxed(blend: f32) -> PostVolume {
        PostVolume {
            shape: PostVolumeShape::Box {
                half_extents: [1.0, 1.0, 1.0],
            },
            blend_distance: blend,
            ..PostVolume::default()
        }
    }

    #[test]
    fn a_box_is_twelve_edges_and_its_band_twelve_more() {
        let mut world = World::new();
        spawn_volume(&mut world, Vec3::ZERO, boxed(0.0));
        let hard = post_volume_segments(&world);
        assert_eq!(hard.len(), 12, "a box is twelve edges");
        assert!(hard.iter().all(|(_, _, c)| *c == color32(priority_color(0), 1.0)));

        let mut world = World::new();
        spawn_volume(&mut world, Vec3::ZERO, boxed(0.5));
        let banded = post_volume_segments(&world);
        assert_eq!(banded.len(), 24, "shape plus band");
        let reach = banded
            .iter()
            .flat_map(|(a, b, _)| [a.x, b.x])
            .fold(f32::MIN, f32::max);
        assert!(
            (reach - 1.5).abs() < 1e-4,
            "the band reaches blend_distance out: {reach}"
        );
    }

    #[test]
    fn disabled_unbound_and_editor_internal_volumes_draw_nothing() {
        let mut world = World::new();
        spawn_volume(
            &mut world,
            Vec3::ZERO,
            PostVolume {
                enabled: false,
                ..boxed(0.0)
            },
        );
        spawn_volume(
            &mut world,
            Vec3::ZERO,
            PostVolume {
                shape: PostVolumeShape::Unbound,
                ..PostVolume::default()
            },
        );
        assert!(
            post_volume_segments(&world).is_empty(),
            "disabled and unbound volumes draw nothing"
        );
        let shown = spawn_volume(&mut world, Vec3::ZERO, boxed(0.0));
        assert_eq!(post_volume_segments(&world).len(), 12);
        world.entity_mut(shown).insert(crate::visibility::EditorHidden);
        assert!(
            post_volume_segments(&world).is_empty(),
            "an editor-internal volume draws nothing"
        );
    }

    #[test]
    fn kib_terrain_live_revisions_weather_volume_gizmo_box_is_twelve_edges() {
        use regia_vfx::weather::{WeatherVolume, WeatherVolumeShape};

        let mut world = World::new();
        let transform = Transform::from_translation(Vec3::new(4.0, 0.0, 0.0));
        world.spawn((
            transform,
            GlobalTransform(transform.compute_affine()),
            WeatherVolume {
                shape: WeatherVolumeShape::Box {
                    half_extents: [2.0, 3.0, 4.0],
                },
                ..WeatherVolume::default()
            },
        ));
        let segments = weather_volume_segments(&world);
        assert_eq!(segments.len(), 12, "a weather box is twelve edges");
        let reach_x = segments
            .iter()
            .flat_map(|(a, b, _)| [a.x, b.x])
            .fold(f32::MIN, f32::max);
        assert!(
            (reach_x - 6.0).abs() < 1.0e-3,
            "the box face is the translated half extent: {reach_x}"
        );
    }

    #[test]
    fn kib_terrain_live_revisions_weather_volume_gizmo_sphere_is_three_circles() {
        use regia_vfx::weather::{WeatherVolume, WeatherVolumeShape};

        let mut world = World::new();
        world.spawn((
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            WeatherVolume {
                shape: WeatherVolumeShape::Sphere { radius: 5.0 },
                ..WeatherVolume::default()
            },
        ));
        let segments = weather_volume_segments(&world);
        assert!(
            segments.len().is_multiple_of(3),
            "three circles, {} segments",
            segments.len()
        );
        assert_eq!(segments.len(), 16 * 3);
        let reach = segments
            .iter()
            .flat_map(|(a, b, _)| [a.length(), b.length()])
            .fold(0.0_f32, f32::max);
        assert!((reach - 5.0).abs() < 1.0e-3, "sphere radius {reach}");
    }

    #[test]
    fn kib_terrain_live_revisions_weather_volume_gizmo_skips_empty_shapes() {
        use regia_vfx::weather::{WeatherVolume, WeatherVolumeShape};

        let hidden = |volume: WeatherVolume| {
            let mut world = World::new();
            let entity = world
                .spawn((Transform::IDENTITY, GlobalTransform::IDENTITY, volume))
                .id();
            world.entity_mut(entity).insert(crate::visibility::EditorHidden);
            assert!(
                weather_volume_segments(&world).is_empty(),
                "a hidden volume draws nothing"
            );
        };
        let cases = [
            WeatherVolume {
                enabled: false,
                shape: WeatherVolumeShape::Box {
                    half_extents: [1.0, 1.0, 1.0],
                },
                ..WeatherVolume::default()
            },
            WeatherVolume {
                shape: WeatherVolumeShape::Unbound,
                ..WeatherVolume::default()
            },
            WeatherVolume {
                shape: WeatherVolumeShape::Box {
                    half_extents: [0.0, 1.0, 1.0],
                },
                ..WeatherVolume::default()
            },
            WeatherVolume {
                shape: WeatherVolumeShape::Sphere { radius: 0.0 },
                ..WeatherVolume::default()
            },
            WeatherVolume {
                shape: WeatherVolumeShape::Box {
                    half_extents: [f32::NAN, 1.0, 1.0],
                },
                ..WeatherVolume::default()
            },
            WeatherVolume {
                shape: WeatherVolumeShape::Sphere {
                    radius: f32::INFINITY,
                },
                ..WeatherVolume::default()
            },
        ];
        for volume in cases {
            let mut world = World::new();
            world.spawn((Transform::IDENTITY, GlobalTransform::IDENTITY, volume));
            assert!(
                weather_volume_segments(&world).is_empty(),
                "this shape draws nothing: {volume:?}"
            );
            hidden(volume);
        }
    }

    #[test]
    fn kib_terrain_live_revisions_weather_volume_gizmo_hidden_in_game_view_and_possessed() {
        use crate::render::PaneInfo;
        use regia_vfx::weather::{WeatherVolume, WeatherVolumeShape};

        let mut world = World::new();
        let transform = Transform::from_translation(Vec3::new(0.0, 1.0, 0.0));
        world.spawn((
            transform,
            GlobalTransform(transform.compute_affine()),
            WeatherVolume {
                shape: WeatherVolumeShape::Box {
                    half_extents: [1.0, 1.0, 1.0],
                },
                ..WeatherVolume::default()
            },
        ));
        let view = ViewCamera::of(ViewKind::Perspective, &EditorCamera::default());
        let blank = |possessed: bool| PaneFrame {
            image: egui::ColorImage::new([160, 120], vec![egui::Color32::BLACK; 160 * 120]),
            view,
            ids: None,
            info: PaneInfo {
                possessed,
                ..PaneInfo::default()
            },
        };
        let count_lit = |frame: &PaneFrame| {
            frame
                .image
                .pixels
                .iter()
                .filter(|p| **p == WEATHER_VOLUME_COLOR)
                .count()
        };

        let edit_layout = ViewportLayout::default();
        let mut edit_frame = blank(false);
        paint_capture_weather_volumes_for_pane(&mut edit_frame, &world, Some(&edit_layout));
        assert!(
            count_lit(&edit_frame) > 20,
            "edit view paints weather volume gizmo"
        );

        let game_layout = ViewportLayout {
            game_view: true,
            ..ViewportLayout::default()
        };
        let mut game_frame = blank(false);
        paint_capture_weather_volumes_for_pane(&mut game_frame, &world, Some(&game_layout));
        assert_eq!(
            count_lit(&game_frame),
            0,
            "game view draws no weather volume gizmo"
        );

        let mut possessed_frame = blank(true);
        paint_capture_weather_volumes_for_pane(&mut possessed_frame, &world, Some(&edit_layout));
        assert_eq!(
            count_lit(&possessed_frame),
            0,
            "possessed camera draws no weather volume gizmo"
        );
    }

    #[test]
    fn the_flag_is_off_by_default_and_game_view_hides_it() {
        assert!(!ShowFlags::default().post_volumes);
        let mut layout = ViewportLayout {
            game_view: true,
            ..ViewportLayout::default()
        };
        layout.active_display_mut().show.post_volumes = true;
        assert!(!layout.effective_show().post_volumes);
    }

    #[test]
    fn the_outline_projects_into_the_pane() {
        let mut world = World::new();
        spawn_volume(&mut world, Vec3::new(0.0, 1.0, 0.0), boxed(0.25));
        let view = ViewCamera::of(ViewKind::Perspective, &EditorCamera::default());
        let size = Vec2::new(160.0, 120.0);
        let shapes = post_volume_shapes(&world, &view, size);
        assert_eq!(shapes.len(), 24);
        let mut image = egui::ColorImage::new([160, 120], vec![egui::Color32::BLACK; 160 * 120]);
        crate::overlays::paint_shapes(&mut image, &shapes);
        let lit = image
            .pixels
            .iter()
            .filter(|p| **p == color32(priority_color(0), 1.0))
            .count();
        assert!(lit > 40, "the box's edges paint: {lit}");
    }
}
