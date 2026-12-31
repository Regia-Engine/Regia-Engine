// SPDX-License-Identifier: MPL-2.0
//! The editor's 2D scene view (`docs/specs/86-2d-toolkit.md` §§ 17.1–17.5, 17.8; ADR-15329).
//!
//! A 2D project (a `[game2d]` table in `Regia.toml`), or `editor.set_viewport { layout: "2d" }`,
//! switches the viewport to one front orthographic pane looking down −Z (+X right, +Y up): no
//! perspective pane, no quad layout, no Z handles. The choice is remembered per project in
//! `.regia/view_layout.txt`; `editor.set_viewport { layout: "3d" }` (View ▸ 3D layout) goes back.
//!
//! `SceneView2d` holds the view: its center (world units), its zoom (pane pixels per
//! virtual pixel; whole numbers by default, any value in `MIN_ZOOM`..=`MAX_ZOOM`
//! with Ctrl+wheel or `editor.view2d_set`) and the pane size the agent methods map pixels with. The
//! picture is drawn through `regia_2d::render_offscreen` (`render_image`) with CPU overlays on top: the grid, the
//! game camera's virtual frame, the selection outline, collider outlines when Show ▸ Colliders is
//! on, and the selection's light radii and cones when Show ▸ light radii is on.
//!
//! Picking (`candidates`) mirrors the sprite batch's quad geometry: a point hits a sprite when
//! it falls inside one of its quads and the texel under it has alpha ≥ 0.5. Hits are ordered front
//! to back (higher z first, then the later entity); a repeated click on the same pane pixel steps
//! to the next hit. Locked and hidden entities are not pickable. `world.pick { view: "2d" }`
//! reaches `pick_hook` and answers the entity the next click would select.
//!
//! The 2D gizmo drag (`gizmo_drag_2d`) moves along X, Y or both, rotates about Z and
//! scales X and Y; a Z component is refused with `mode2d_axis_locked`. Translation snaps the anchor
//! entity to whole virtual pixels (`1 / pixels_per_unit`; on by default in pixel-art projects) or to
//! the 2D grid; rotation snaps to `SceneView2d::rotation2d_deg` (90° with Shift).
//!
//! Play (`sync_play`) draws through the game's first active `Camera2d` (its pixel-perfect
//! target and bars); Stop restores the edit view's center, zoom and selection.

use std::path::{Path, PathBuf};

use regia_2d::batch::{Frame2d, PreparedFrame};
use regia_2d::render::DrawSettings;
use regia_2d::sprite::LoadedAtlas;
use regia_2d::{Game2dConfig, OrthoCamera, PixelPerfect, Sprite, SpriteAssets, SpriteSource};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Quat, UVec2, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_framework::camera::ortho::Camera2d;
use regia_scene::GlobalTransform;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::selection::{SelectMode, Selection, SelectionSnapshot};
use crate::viewport_agent::Handler;

/// Smallest zoom (pane pixels per virtual pixel).
pub const MIN_ZOOM: f32 = 1.0 / 16.0;
/// Largest zoom.
pub const MAX_ZOOM: f32 = 64.0;
/// Pane size the agent methods map pixels with until a pane is drawn or set.
pub const DEFAULT_PANE: [u32; 2] = [640, 360];
/// Default rotation snap step, degrees.
pub const DEFAULT_ROTATION_STEP: f32 = 15.0;
/// Rotation snap step with Shift held, degrees.
pub const SHIFT_ROTATION_STEP: f32 = 90.0;
/// A repeated click within this many pane pixels of the last one cycles the hits.
const CYCLE_RADIUS_PX: f32 = 2.0;
/// Texel alpha at or above which a texel is solid for picking (0.5 of 255).
const PICK_ALPHA: u8 = 128;
/// File under the project root that remembers the chosen layout.
const LAYOUT_FILE: &str = ".regia/view_layout.txt";

/// The last click, so the next one on the same pixel cycles through the hits.
#[derive(Debug, Clone, PartialEq)]
struct PickCycle {
    pane_point: Vec2,
    hits: Vec<Entity>,
    index: usize,
}

/// The edit view as it was when play started, and the play world's last frame.
#[derive(Debug, Clone)]
struct PlayState {
    center: Vec2,
    zoom: f32,
    selection: SelectionSnapshot,
    frame: Option<(PreparedFrame, DrawSettings)>,
}

/// The pane layout before the 2D view replaced it.
#[derive(Debug, Clone, Copy)]
struct SavedLayout {
    quad: bool,
    kind: crate::views::ViewKind,
    active: usize,
}

/// State of the 2D scene view.
#[derive(Resource, Debug, Clone)]
pub struct SceneView2d {
    /// The viewport shows the 2D scene view.
    pub active: bool,
    /// World point at the center of the pane.
    pub center: Vec2,
    /// Pane pixels per virtual pixel.
    pub zoom: f32,
    /// Pane size in pixels.
    pub pane: [u32; 2],
    /// Pixel snap override; `None` follows the project (`pixel_art`).
    pub pixel_snap: Option<bool>,
    /// Snap translation to the 2D grid instead of whole pixels.
    pub grid2d: bool,
    /// Rotation snap step, degrees.
    pub rotation2d_deg: f32,
    cycle: Option<PickCycle>,
    seen_root: Option<PathBuf>,
    saved_layout: Option<SavedLayout>,
    play: Option<PlayState>,
    config: Option<(PathBuf, u64, Game2dConfig)>,
}

impl Default for SceneView2d {
    fn default() -> Self {
        Self {
            active: false,
            center: Vec2::ZERO,
            zoom: 1.0,
            pane: DEFAULT_PANE,
            pixel_snap: None,
            grid2d: false,
            rotation2d_deg: DEFAULT_ROTATION_STEP,
            cycle: None,
            seen_root: None,
            saved_layout: None,
            play: None,
            config: None,
        }
    }
}

impl SceneView2d {
    /// The zoom is a whole number of pane pixels per virtual pixel.
    #[must_use]
    pub fn integer_zoom(&self) -> bool {
        self.zoom >= 1.0 && self.zoom.fract() == 0.0
    }

    /// Output pixels per world unit for `ppu` source pixels per unit.
    #[must_use]
    pub fn scale(&self, ppu: f32) -> f32 {
        self.zoom * ppu
    }

    /// The world point under pane pixel `screen` (y down).
    #[must_use]
    pub fn world_at(&self, ppu: f32, screen: Vec2) -> Vec2 {
        let half = Vec2::new(self.pane[0] as f32, self.pane[1] as f32) * 0.5;
        self.center + Vec2::new(screen.x - half.x, half.y - screen.y) / self.scale(ppu).max(f32::MIN_POSITIVE)
    }

    /// The pane pixel over world point `point`.
    #[must_use]
    pub fn screen_of(&self, ppu: f32, point: Vec2) -> Vec2 {
        let half = Vec2::new(self.pane[0] as f32, self.pane[1] as f32) * 0.5;
        let d = (point - self.center) * self.scale(ppu);
        Vec2::new(half.x + d.x, half.y - d.y)
    }

    /// The next whole zoom step from `zoom` (`up` = closer): whole multiples above 1, halves below.
    #[must_use]
    pub fn zoom_step(zoom: f32, up: bool) -> f32 {
        let next = if zoom >= 1.0 {
            if up {
                zoom.floor() + 1.0
            } else if zoom.fract() > 0.0 {
                zoom.floor()
            } else {
                zoom - 1.0
            }
        } else if up {
            zoom * 2.0
        } else {
            zoom * 0.5
        };
        let next = if next < 1.0 && zoom >= 1.0 { 0.5 } else { next };
        next.clamp(MIN_ZOOM, MAX_ZOOM)
    }
}

/// Rejects a zoom outside [`MIN_ZOOM`]..=[`MAX_ZOOM`] (or not finite).
///
/// # Errors
///
/// `mode2d_bad_zoom`.
pub fn check_zoom(zoom: f64) -> Result<f32, RpcError> {
    let ok = zoom.is_finite() && (f64::from(MIN_ZOOM)..=f64::from(MAX_ZOOM)).contains(&zoom);
    if ok {
        Ok(zoom as f32)
    } else {
        Err(RpcError::new(
            INVALID_PARAMS,
            "mode2d_bad_zoom",
            format!("zoom {zoom} is outside {MIN_ZOOM}..={MAX_ZOOM} pane pixels per virtual pixel"),
            "pass a zoom from 0.0625 to 64; whole numbers keep pixels square",
        ))
    }
}

/// `mode2d_not_2d_view`: a 2D-only request while the viewport shows the 3D layout.
#[must_use]
pub fn not_2d_view(what: &str) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "mode2d_not_2d_view",
        format!("{what} needs the 2D scene view, and the viewport shows the 3D layout"),
        "call editor.set_viewport { layout: \"2d\" } first, or open a 2D project",
    )
}

/// `mode2d_axis_locked`: a Z component in a 2D drag.
#[must_use]
pub fn axis_locked(what: &str) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "mode2d_axis_locked",
        format!("{what} has a component the 2D view locks (Z translation, or rotation about X or Y)"),
        "pass [x, y] for translate and scale, and a number (degrees about Z) for rotate_deg",
    )
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

fn remembered_layout(root: &Path) -> Option<bool> {
    match std::fs::read_to_string(root.join(LAYOUT_FILE)).ok()?.trim() {
        "2d" => Some(true),
        "3d" => Some(false),
        _ => None,
    }
}

fn remember_layout(root: &Path, two_d: bool) {
    let path = root.join(LAYOUT_FILE);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| crate::screenshot::write_atomic(&path, if two_d { b"2d\n" } else { b"3d\n" }));
    if let Err(err) = written {
        tracing::warn!(target: "regia_editor", "cannot remember the viewport layout in {}: {err}", path.display());
    }
}

/// Forgets the open project's layout so the next use re-reads it (called when a project opens).
pub fn on_project_open(world: &mut World) {
    let mut view = world.get_resource_or_insert_with(SceneView2d::default);
    view.seen_root = None;
    view.config = None;
}

/// The project's `[game2d]` settings (defaults when no project is open or it has none).
pub fn config(world: &mut World) -> Game2dConfig {
    let Some(root) = project_root(world) else {
        return Game2dConfig::default();
    };
    let revision = crate::closure_settings::manifest_revision();
    if let Some((cached_root, cached_rev, config)) =
        &world.get_resource_or_insert_with(SceneView2d::default).config
        && *cached_root == root
        && *cached_rev == revision
    {
        return config.clone();
    }
    let config = crate::project2d::read_game2d(&root).unwrap_or_default();
    world.resource_mut::<SceneView2d>().config = Some((root, revision, config.clone()));
    config
}

/// Applies the open project's remembered layout (or its 2D-ness) the first time it is seen.
fn sync_project(world: &mut World) {
    let root = project_root(world);
    let seen = world
        .get_resource_or_insert_with(SceneView2d::default)
        .seen_root
        .clone();
    let Some(root) = root else {
        return;
    };
    if seen.as_ref() == Some(&root) {
        return;
    }
    let two_d = remembered_layout(&root).unwrap_or_else(|| crate::project2d::is_2d(&root));
    world.resource_mut::<SceneView2d>().seen_root = Some(root);
    let config = config(world);
    {
        let mut view = world.resource_mut::<SceneView2d>();
        view.center = Vec2::ZERO;
        view.cycle = None;
        view.zoom = fit_zoom(
            view.pane,
            virtual_size(&config).map(|[w, h]| Vec2::new(w as f32, h as f32)),
        )
        .unwrap_or(1.0);
    }
    apply_layout(world, two_d);
}

/// The largest whole zoom at which `size` virtual pixels fit the pane (at least 1).
fn fit_zoom(pane: [u32; 2], size: Option<Vec2>) -> Option<f32> {
    let size = size?;
    if size.x <= 0.0 || size.y <= 0.0 {
        return None;
    }
    let fit = (pane[0] as f32 / size.x).min(pane[1] as f32 / size.y);
    Some(if fit >= 1.0 {
        fit.floor()
    } else {
        fit.clamp(MIN_ZOOM, 1.0)
    })
}

fn virtual_size(config: &Game2dConfig) -> Option<[u32; 2]> {
    config.virtual_resolution
}

/// Switches the viewport layout without remembering it.
fn apply_layout(world: &mut World, two_d: bool) {
    let mut layout = world
        .get_resource_or_insert_with(crate::views::ViewportLayout::default)
        .clone();
    let mut view = world.resource_mut::<SceneView2d>();
    if two_d && !view.active {
        view.saved_layout = Some(SavedLayout {
            quad: layout.quad,
            kind: layout.panes[0].kind,
            active: layout.active,
        });
        layout.quad = false;
        layout.active = 0;
        layout.panes[0].kind = crate::views::ViewKind::Front;
    } else if !two_d && view.active {
        if let Some(saved) = view.saved_layout.take() {
            layout.quad = saved.quad;
            layout.active = saved.active;
            layout.panes[0].kind = saved.kind;
        } else {
            layout.panes[0].kind = crate::views::ViewKind::Perspective;
        }
    }
    view.active = two_d;
    view.cycle = None;
    world.insert_resource(layout);
}

/// Shows the 2D scene view (`true`) or the 3D layout, and remembers the choice for the project.
pub fn set_layout(world: &mut World, two_d: bool) {
    sync_project(world);
    apply_layout(world, two_d);
    if let Some(root) = project_root(world) {
        remember_layout(&root, two_d);
    }
}

/// The viewport shows the 2D scene view.
pub fn is_active(world: &mut World) -> bool {
    sync_project(world);
    world.get_resource_or_insert_with(SceneView2d::default).active
}

/// Pixel snap is on (the override, else the project's `pixel_art`).
pub fn pixel_snap(world: &mut World) -> bool {
    let over = world.get_resource_or_insert_with(SceneView2d::default).pixel_snap;
    over.unwrap_or_else(|| config(world).pixel_art())
}

// ---------------------------------------------------------------------------
// Sprite geometry and picking
// ---------------------------------------------------------------------------

/// One drawn quad of a sprite in its local space (y up) and the page texels it shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpriteQuad {
    /// Bottom-left corner, local units.
    pub min: Vec2,
    /// Size, local units.
    pub size: Vec2,
    /// Source rectangle on the page `[x, y, w, h]`, y down.
    pub src: [u32; 4],
}

/// The quads `regia_2d`'s batch draws for `sprite` (same sizing, pivot, trim, flips and 9-slice
/// split), plus the sprite's local box (`min`, `size`). `None` when the source is not in the atlas.
#[must_use]
pub fn sprite_quads(atlas: &LoadedAtlas, sprite: &Sprite) -> Option<(usize, Vec<SpriteQuad>, Vec2, Vec2)> {
    let (page, rect, source_size, trim_offset, pivot, nine) = match &sprite.source {
        SpriteSource::Named(name) => {
            let s = atlas.atlas.sprite(name)?;
            (
                s.page,
                s.rect,
                s.source_size,
                s.trim_offset,
                s.pivot,
                s.nine_slice,
            )
        }
        SpriteSource::Rect { rect } => (0, *rect, [rect[2], rect[3]], [0, 0], [0.5, 0.5], None),
    };
    let source = Vec2::new(source_size[0] as f32, source_size[1] as f32);
    let size = sprite.size.map_or(source, |[w, h]| Vec2::new(w, h));
    let pivot = Vec2::from(sprite.anchor.unwrap_or(pivot));
    let base = -pivot * size;
    let mut quads = Vec::new();
    if let (Some(nine), Some(_)) = (nine, sprite.size) {
        let [rx, ry, rw, rh] = rect;
        let (l, r) = (nine.left.min(rw), nine.right.min(rw.saturating_sub(nine.left)));
        let (t, b) = (nine.top.min(rh), nine.bottom.min(rh.saturating_sub(nine.top)));
        let fit = |a: f32, c: f32, total: f32| {
            let sum = a + c;
            if sum > total && sum > 0.0 {
                (a * total / sum, c * total / sum)
            } else {
                (a, c)
            }
        };
        let (dl, dr) = fit(l as f32, r as f32, size.x);
        let (db, dt) = fit(b as f32, t as f32, size.y);
        let src_cols = [
            (rx, l),
            (rx + l, rw.saturating_sub(l + r)),
            ((rx + rw).saturating_sub(r), r),
        ];
        let src_rows = [
            (ry, t),
            (ry + t, rh.saturating_sub(t + b)),
            ((ry + rh).saturating_sub(b), b),
        ];
        let dst_cols = [(0.0, dl), (dl, size.x - dl - dr), (size.x - dr, dr)];
        let dst_rows = [(size.y - dt, dt), (db, size.y - db - dt), (0.0, db)];
        for (row, &(sy, sh)) in src_rows.iter().enumerate() {
            for (col, &(sx, sw)) in src_cols.iter().enumerate() {
                let (dx, dw) = dst_cols[col];
                let (dy, dh) = dst_rows[row];
                if sw == 0 || sh == 0 || dw <= 0.0 || dh <= 0.0 {
                    continue;
                }
                let mut min = Vec2::new(dx, dy);
                if sprite.flip_x {
                    min.x = size.x - (dx + dw);
                }
                if sprite.flip_y {
                    min.y = size.y - (dy + dh);
                }
                quads.push(SpriteQuad {
                    min: base + min,
                    size: Vec2::new(dw, dh),
                    src: [sx, sy, sw, sh],
                });
            }
        }
    } else {
        let scale = size / source.max(Vec2::ONE);
        let [tx, ty] = trim_offset.map(|v| v as f32);
        let (w, h) = (rect[2] as f32, rect[3] as f32);
        let mut min = Vec2::new(tx, source.y - (ty + h)) * scale;
        let quad = Vec2::new(w, h) * scale;
        if sprite.flip_x {
            min.x = size.x - (min.x + quad.x);
        }
        if sprite.flip_y {
            min.y = size.y - (min.y + quad.y);
        }
        quads.push(SpriteQuad {
            min: base + min,
            size: quad,
            src: rect,
        });
    }
    Some((page as usize, quads, base, size))
}

/// The texel alpha of `image` under local point `local` of `quad` (`None` outside the quad). The
/// quad's top edge shows the source rectangle's first row; flips mirror the lookup.
#[must_use]
pub fn quad_alpha(
    image: &regia_2d::RgbaImage,
    quad: &SpriteQuad,
    local: Vec2,
    flip_x: bool,
    flip_y: bool,
) -> Option<u8> {
    if quad.size.x <= 0.0 || quad.size.y <= 0.0 {
        return None;
    }
    let mut u = (local.x - quad.min.x) / quad.size.x;
    let mut v = (local.y - quad.min.y) / quad.size.y;
    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
        return None;
    }
    if flip_x {
        u = 1.0 - u;
    }
    if flip_y {
        v = 1.0 - v;
    }
    let [sx, sy, sw, sh] = quad.src;
    let tx = sx + ((u * sw as f32) as u32).min(sw.saturating_sub(1));
    let ty = sy + (((1.0 - v) * sh as f32) as u32).min(sh.saturating_sub(1));
    let index = (ty as usize * image.width as usize + tx as usize) * 4 + 3;
    // A page without pixel data (not yet decoded) counts as opaque.
    Some(image.rgba8.get(index).copied().unwrap_or(u8::MAX))
}

/// `point` (world) hits `sprite` drawn with `affine`: inside a quad on an alpha ≥ 0.5 texel.
#[must_use]
pub fn sprite_hit(atlas: &LoadedAtlas, sprite: &Sprite, affine: &Affine3A, point: Vec2) -> bool {
    let Some((page, quads, _, _)) = sprite_quads(atlas, sprite) else {
        return false;
    };
    let Some(image) = atlas.pages.get(page) else {
        return false;
    };
    let local = affine
        .inverse()
        .transform_point3(Vec3::new(point.x, point.y, affine.translation.z));
    let local = Vec2::new(local.x, local.y);
    quads.iter().any(|quad| {
        quad_alpha(&image.image, quad, local, sprite.flip_x, sprite.flip_y).is_some_and(|a| a >= PICK_ALPHA)
    })
}

/// World-space bounds of a sprite's local box under `affine`.
fn world_bounds(affine: &Affine3A, min: Vec2, size: Vec2) -> (Vec2, Vec2) {
    let corners = [
        min,
        min + Vec2::new(size.x, 0.0),
        min + size,
        min + Vec2::new(0.0, size.y),
    ];
    let mut lo = Vec2::splat(f32::INFINITY);
    let mut hi = Vec2::splat(f32::NEG_INFINITY);
    for c in corners {
        let p = affine.transform_point3(Vec3::new(c.x, c.y, 0.0));
        lo = lo.min(Vec2::new(p.x, p.y));
        hi = hi.max(Vec2::new(p.x, p.y));
    }
    (lo, hi)
}

fn tint_drawable(color: [f32; 4]) -> bool {
    color[3].is_finite() && color[3] > 0.0
}

/// A sprite the view can pick: its entity, sprite, world matrix and atlas.
struct Pickable {
    entity: Entity,
    sprite: Sprite,
    affine: Affine3A,
    atlas: std::sync::Arc<LoadedAtlas>,
}

fn affine_of(global: Option<&GlobalTransform>, local: Option<&Transform>) -> Affine3A {
    match (global, local) {
        (Some(g), _) => g.0,
        (None, Some(t)) => Affine3A::from_scale_rotation_translation(t.scale, t.rotation, t.translation),
        (None, None) => Affine3A::IDENTITY,
    }
}

/// Every drawn sprite of `world`, with atlases from `assets`.
fn drawn_sprites(world: &World, assets: &SpriteAssets) -> Vec<Pickable> {
    let Some(mut query) =
        world.try_query::<(Entity, &Sprite, Option<&GlobalTransform>, Option<&Transform>)>()
    else {
        return Vec::new();
    };
    query
        .iter(world)
        .filter(|(_, sprite, _, _)| sprite.visible && tint_drawable(sprite.color))
        .filter_map(|(entity, sprite, global, local)| {
            Some(Pickable {
                entity,
                sprite: sprite.clone(),
                affine: affine_of(global, local),
                atlas: std::sync::Arc::clone(assets.atlas(&sprite.atlas)?),
            })
        })
        .collect()
}

fn pickable_sprites(world: &World) -> Vec<Pickable> {
    let Some(assets) = world.get_resource::<SpriteAssets>() else {
        return Vec::new();
    };
    drawn_sprites(world, assets)
        .into_iter()
        .filter(|p| {
            !crate::viewport_ops::is_locked(world, p.entity)
                && !crate::visibility::is_hidden(world, p.entity)
                && !crate::view_state::is_view_hidden(world, p.entity)
        })
        .collect()
}

fn front_to_back(items: &mut [(Entity, f32)]) {
    items.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.to_bits().cmp(&a.0.to_bits())));
}

/// Every pickable sprite under world point `point`, front to back.
#[must_use]
pub fn candidates(world: &World, point: Vec2) -> Vec<Entity> {
    let mut hits: Vec<(Entity, f32)> = pickable_sprites(world)
        .iter()
        .filter(|p| sprite_hit(&p.atlas, &p.sprite, &p.affine, point))
        .map(|p| (p.entity, p.affine.translation.z))
        .collect();
    front_to_back(&mut hits);
    hits.into_iter().map(|(e, _)| e).collect()
}

/// The index a click at `pane_point` on `hits` picks, given the last click.
fn next_index(cycle: Option<&PickCycle>, pane_point: Vec2, hits: &[Entity]) -> usize {
    match cycle {
        Some(c)
            if c.hits == hits && c.pane_point.distance(pane_point) <= CYCLE_RADIUS_PX && !hits.is_empty() =>
        {
            (c.index + 1) % hits.len()
        }
        _ => 0,
    }
}

/// Every pickable sprite whose world bounds meet the box between world points `a` and `b`.
#[must_use]
pub fn box_candidates(world: &World, a: Vec2, b: Vec2) -> Vec<Entity> {
    let (lo, hi) = (a.min(b), a.max(b));
    let mut hits: Vec<(Entity, f32)> = pickable_sprites(world)
        .iter()
        .filter_map(|p| {
            let (_, _, min, size) = sprite_quads(&p.atlas, &p.sprite)?;
            let (blo, bhi) = world_bounds(&p.affine, min, size);
            (blo.x <= hi.x && bhi.x >= lo.x && blo.y <= hi.y && bhi.y >= lo.y)
                .then_some((p.entity, p.affine.translation.z))
        })
        .collect();
    front_to_back(&mut hits);
    hits.into_iter().map(|(e, _)| e).collect()
}

fn pair(params: &Value, key: &str) -> Result<Option<Vec2>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v
            .as_array()
            .map(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>())
        {
            Some(Some(xy)) if xy.len() == 2 && xy.iter().all(|c| c.is_finite()) => {
                Ok(Some(Vec2::new(xy[0] as f32, xy[1] as f32)))
            }
            _ => Err(RpcError::invalid_params(format!("`{key}` is [x, y]"))),
        },
    }
}

fn pick_json(world: &World, entity: Option<Entity>, point: Vec2, hits: &[Entity]) -> Value {
    let mut out = match entity {
        Some(e) => crate::viewport_agent::entity_json(world, e),
        None => json!({ "entity": null, "name": null }),
    };
    out["point"] = json!([point.x, point.y]);
    out["candidates"] = json!(hits.iter().map(|e| e.to_bits()).collect::<Vec<_>>());
    out["view"] = json!("2d");
    out
}

/// `world.pick { view: "2d", point | screen }`: the entity the next click at that spot selects.
///
/// # Errors
///
/// `mode2d_not_2d_view` when the viewport shows the 3D layout; invalid params.
pub fn pick_hook(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !is_active(world) {
        return Err(not_2d_view("world.pick with view \"2d\""));
    }
    let ppu = config(world).pixels_per_unit();
    let view = world.resource::<SceneView2d>().clone();
    let (point, screen) = match (pair(params, "point")?, pair(params, "screen")?) {
        (Some(p), None) => (p, view.screen_of(ppu, p)),
        (None, Some(s)) => (view.world_at(ppu, s), s),
        _ => {
            return Err(RpcError::invalid_params(
                "view \"2d\" takes `point` (world [x, y]) or `screen` (pane pixels [x, y])",
            ));
        }
    };
    let hits = candidates(world, point);
    let index = next_index(view.cycle.as_ref(), screen, &hits);
    Ok(pick_json(world, hits.get(index).copied(), point, &hits))
}

/// `editor.pick` in the 2D view: a click at pane pixel (`x`, `y`) (cycling on a repeat), or with
/// `box: [x2, y2]` a box select.
///
/// # Errors
///
/// Invalid params.
pub fn pick_click(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let coord = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| v as f32)
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required")))
    };
    let mut screen = Vec2::new(coord("x")?, coord("y")?);
    let ppu = config(world).pixels_per_unit();
    let view = world.resource::<SceneView2d>().clone();
    // A pixel in a width×height frame maps onto the pane.
    let frame = (
        params.get("width").and_then(Value::as_f64),
        params.get("height").and_then(Value::as_f64),
    );
    let rescale = |p: Vec2| match frame {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Vec2::new(
            p.x * view.pane[0] as f32 / w as f32,
            p.y * view.pane[1] as f32 / h as f32,
        ),
        _ => p,
    };
    screen = rescale(screen);
    let select = params.get("select").and_then(Value::as_bool).unwrap_or(false);
    if let Some(corner) = pair(params, "box")? {
        let a = view.world_at(ppu, screen);
        let b = view.world_at(ppu, rescale(corner));
        let hits = box_candidates(world, a, b);
        if select {
            world
                .get_resource_or_insert_with(Selection::default)
                .select_only(&hits);
        }
        world.resource_mut::<SceneView2d>().cycle = None;
        return Ok(json!({
            "entity": hits.first().map(|e| e.to_bits()),
            "entities": hits.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
            "box": [[a.x.min(b.x), a.y.min(b.y)], [a.x.max(b.x), a.y.max(b.y)]],
            "method": "2d",
            "view": "2d",
        }));
    }
    let point = view.world_at(ppu, screen);
    let hits = candidates(world, point);
    let index = next_index(view.cycle.as_ref(), screen, &hits);
    let hit = hits.get(index).copied();
    world.resource_mut::<SceneView2d>().cycle = hit.map(|_| PickCycle {
        pane_point: screen,
        hits: hits.clone(),
        index,
    });
    if select && let Some(entity) = hit {
        world
            .get_resource_or_insert_with(Selection::default)
            .select(entity, SelectMode::Replace);
    }
    let mut out = pick_json(world, hit, point, &hits);
    out["method"] = json!("2d");
    Ok(out)
}

// ---------------------------------------------------------------------------
// Snapping and the 2D gizmo drag
// ---------------------------------------------------------------------------

/// Snaps `value` to the nearest multiple of `step` (unchanged when `step` is not positive).
#[must_use]
pub fn snap_to(value: f32, step: f32) -> f32 {
    if step.is_finite() && step > 0.0 {
        (value / step).round() * step
    } else {
        value
    }
}

/// Applies `editor.set_snap`'s 2D fields (`pixel`, `grid2d`, `rotation2d_deg`).
///
/// # Errors
///
/// Invalid params; nothing changes then.
pub fn apply_snap_params(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let flag = |name: &str| -> Result<Option<bool>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_bool()
                .map(Some)
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a boolean"))),
        }
    };
    let (pixel, grid2d) = (flag("pixel")?, flag("grid2d")?);
    let rotation = match params.get("rotation2d_deg") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|d| d.is_finite() && *d > 0.0 && *d <= 360.0)
                .ok_or_else(|| {
                    RpcError::invalid_params("`rotation2d_deg` must be a number of degrees in (0, 360]")
                })? as f32,
        ),
    };
    let mut view = world.get_resource_or_insert_with(SceneView2d::default);
    if let Some(on) = pixel {
        view.pixel_snap = Some(on);
    }
    if let Some(on) = grid2d {
        view.grid2d = on;
    }
    if let Some(deg) = rotation {
        view.rotation2d_deg = deg;
    }
    Ok(())
}

/// The 2D snap fields of `editor.set_snap`'s result.
pub fn snap_json(world: &mut World) -> serde_json::Map<String, Value> {
    let pixel = pixel_snap(world);
    let config = config(world);
    let view = world.get_resource_or_insert_with(SceneView2d::default);
    let mut out = serde_json::Map::new();
    out.insert("pixel".into(), json!(pixel));
    out.insert("pixel_step".into(), json!(1.0 / config.pixels_per_unit()));
    out.insert("grid2d".into(), json!(view.grid2d));
    out.insert("grid2d_step".into(), json!(config.grid(None)));
    out.insert("rotation2d_deg".into(), json!(view.rotation2d_deg));
    out
}

fn vec_param(params: &Value, key: &str) -> Result<Option<Vec<f32>>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64().filter(|v| v.is_finite()).map(|v| vec![v as f32])),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_f64().filter(|v| v.is_finite()).map(|v| v as f32))
            .collect::<Option<Vec<f32>>>()
            .filter(|v| (2..=3).contains(&v.len()))
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`{key}` is [x, y] (or [x, y, z] with the locked part 0)"))
            }),
        Some(_) => Err(RpcError::invalid_params(format!("`{key}` is [x, y]"))),
    }
}

/// The 2D drag's translation (world X/Y, masked to `axis`), rotation about Z (degrees) and X/Y
/// scale, from `editor.gizmo_drag`'s params.
///
/// # Errors
///
/// `mode2d_axis_locked` for a Z component; invalid params.
pub fn parse_drag_2d(params: &Value) -> Result<(Vec2, f32, Vec2), RpcError> {
    let axis = match params.get("axis").and_then(Value::as_str) {
        None | Some("free" | "xy") => Vec2::ONE,
        Some("x") => Vec2::X,
        Some("y") => Vec2::Y,
        Some("z") => return Err(axis_locked("axis z")),
        Some(other) => return Err(RpcError::invalid_params(format!("axis `{other}` (x, y, free)"))),
    };
    let translate = match vec_param(params, "translate")?.as_deref() {
        None => Vec2::ZERO,
        Some([x, y]) => Vec2::new(*x, *y),
        Some([x, y, z]) if *z == 0.0 => Vec2::new(*x, *y),
        Some([_, _, _]) => return Err(axis_locked("translate")),
        Some(_) => return Err(RpcError::invalid_params("`translate` is [x, y]")),
    } * axis;
    let rotate = match vec_param(params, "rotate_deg")?.as_deref() {
        None => 0.0,
        Some([z]) => *z,
        Some([x, y, z]) if *x == 0.0 && *y == 0.0 => *z,
        Some(_) => return Err(axis_locked("rotate_deg")),
    };
    let scale = match vec_param(params, "scale")?.as_deref() {
        None => Vec2::ONE,
        Some([s]) => Vec2::splat(*s),
        Some([x, y]) => Vec2::new(*x, *y),
        Some([x, y, z]) if *z == 1.0 => Vec2::new(*x, *y),
        Some(_) => return Err(axis_locked("scale")),
    };
    Ok((translate, rotate, scale))
}

/// `editor.gizmo_drag` in the 2D view: one undo step; the anchor lands on the pixel or grid snap.
///
/// # Errors
///
/// `mode2d_axis_locked`; the hierarchy errors of the 3D drag.
pub fn gizmo_drag_2d(
    world: &mut World,
    params: &Value,
    entities: &[Entity],
    active: Option<Entity>,
) -> Result<Value, RpcError> {
    let (mut translate, mut rotate, scale) = parse_drag_2d(params)?;
    let shift = params.get("shift").and_then(Value::as_bool).unwrap_or(false);
    let invert_grid = params
        .get("invert_grid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let duplicate = params.get("duplicate").and_then(Value::as_bool).unwrap_or(false);
    let gizmo = world
        .get_resource_or_insert_with(crate::viewport::GizmoState::default)
        .clone();
    let pixel = pixel_snap(world);
    let config = config(world);
    let view = world.resource::<SceneView2d>().clone();
    let anchor = active
        .or_else(|| {
            world
                .get_resource::<Selection>()
                .and_then(Selection::primary)
                .filter(|p| entities.contains(p))
        })
        .or_else(|| entities.last().copied());
    // Translation snaps the anchor's end position: the grid when grid snap (inverted by Ctrl) is
    // on, else whole virtual pixels when pixel snap is on.
    let use_grid = view.grid2d != invert_grid;
    let step = if use_grid {
        Some(Vec2::from(config.grid(None)))
    } else if pixel {
        Some(Vec2::splat(1.0 / config.pixels_per_unit()))
    } else {
        None
    };
    let parent = anchor.map_or(Affine3A::IDENTITY, |a| {
        crate::viewport_ops::parent_affine(world, a)
    });
    if let (Some(step), Some(anchor)) = (step, anchor)
        && translate != Vec2::ZERO
    {
        let local = world.get::<Transform>(anchor).copied().unwrap_or_default();
        let start = parent.transform_point3(local.translation);
        let mut end = Vec2::new(start.x, start.y) + translate;
        end = Vec2::new(
            if translate.x != 0.0 {
                snap_to(end.x, step.x)
            } else {
                start.x
            },
            if translate.y != 0.0 {
                snap_to(end.y, step.y)
            } else {
                start.y
            },
        );
        translate = end - Vec2::new(start.x, start.y);
    }
    if gizmo.snap && gizmo.angle_snap && rotate != 0.0 {
        rotate = snap_to(
            rotate,
            if shift {
                SHIFT_ROTATION_STEP
            } else {
                view.rotation2d_deg
            },
        );
    }
    // World X/Y into the parent's space (the 3D drag takes parent-space deltas).
    let world_delta = Vec3::new(translate.x, translate.y, 0.0);
    let parent_delta = parent.inverse().transform_vector3(world_delta);
    let delta = crate::viewport_ops::GizmoDelta {
        translation: parent_delta,
        rotation: Quat::from_rotation_z(rotate.to_radians()),
        scale: Vec3::new(scale.x, scale.y, 1.0),
        scale_basis: None,
    };
    let outcome = crate::viewport_ops::gizmo_drag(world, entities, active, &delta, duplicate, true)
        .map_err(|e| crate::hierarchy_agent::hierarchy_rpc_error(&e))?;
    Ok(json!({
        "moved": crate::viewport_ops_agent::drag_poses(world, &outcome.moved),
        "copies": outcome.copies.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "pivot": outcome.pivot.map(|p| p.to_array()),
        "view": "2d",
        "translate": [translate.x, translate.y],
        "rotate_deg": rotate,
        "snapped": step.is_some(),
    }))
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// The game camera's virtual frame: the first active `Camera2d` (center from its transform, size
/// from its pixel-perfect target), else the project's virtual resolution about the origin.
#[must_use]
pub fn virtual_frame(world: &World, config: &Game2dConfig) -> Option<(Vec2, Vec2)> {
    let camera = world
        .try_query::<(&Camera2d, Option<&GlobalTransform>, Option<&Transform>)>()
        .and_then(|mut q| {
            q.iter(world)
                .find(|(c, _, _)| c.active)
                .map(|(c, g, t)| (c.clone(), affine_of(g, t).translation))
        });
    let ppu = config.pixels_per_unit();
    match camera {
        Some((cam, at)) => {
            let size = cam
                .pixel_perfect
                .map(|v| [v.x, v.y])
                .or(config.virtual_resolution)?;
            let ppu = if cam.pixels_per_unit > 0.0 {
                cam.pixels_per_unit
            } else {
                ppu
            };
            let size = Vec2::new(size[0] as f32, size[1] as f32) / ppu;
            Some((Vec2::new(at.x, at.y) - size * 0.5, size))
        }
        None => {
            let [w, h] = config.virtual_resolution?;
            let size = Vec2::new(w as f32, h as f32) / ppu;
            Some((-size * 0.5, size))
        }
    }
}

/// The frame of `world`'s sprites, back to front as the batch sorts them.
fn sprite_frame(world: &World, assets: &SpriteAssets) -> PreparedFrame {
    let mut frame = Frame2d::new();
    let mut sprites = drawn_sprites(world, assets);
    sprites.sort_by_key(|p| p.entity.index());
    for p in &sprites {
        frame.push_sprite(&p.atlas, &p.sprite, &p.affine, p.sprite.color);
    }
    frame.prepare()
}

/// The play world's frame and draw settings: its sprites (atlases from the play world, else the
/// editor's) through its first active `Camera2d`.
fn play_frame(edit: &World, play: &World) -> Option<(PreparedFrame, DrawSettings)> {
    let assets = play
        .get_resource::<SpriteAssets>()
        .or_else(|| edit.get_resource::<SpriteAssets>())?;
    let frame = sprite_frame(play, assets);
    let camera = play
        .try_query::<(&Camera2d, Option<&GlobalTransform>, Option<&Transform>)>()
        .and_then(|mut q| {
            q.iter(play)
                .find(|(c, _, _)| c.active)
                .map(|(c, g, t)| (c.clone(), affine_of(g, t).translation))
        });
    let (camera, at) = camera?;
    Some((
        frame,
        DrawSettings {
            camera: OrthoCamera {
                center: Vec2::new(at.x, at.y),
                pixels_per_unit: camera.pixels_per_unit.max(f32::MIN_POSITIVE),
                rotation: 0.0,
            },
            pixel_perfect: camera.pixel_perfect.map(|v| PixelPerfect {
                virtual_size: v.max(UVec2::ONE),
                bar_color: camera.bar_color,
            }),
            snap: camera.snap,
            clear: camera.clear.or(Some([0.0, 0.0, 0.0, 1.0])),
            ..DrawSettings::default()
        },
    ))
}

/// Saves the active 2D view's center, zoom and selection for Stop, unless play already saved them.
/// Play start calls this before it clears the edit selection.
pub fn save_for_play(world: &mut World) {
    let Some(view) = world.get_resource::<SceneView2d>() else {
        return;
    };
    if !view.active || view.play.is_some() {
        return;
    }
    let selection = world
        .get_resource::<Selection>()
        .map_or_else(|| Selection::default().snapshot(), Selection::snapshot);
    let mut view = world.resource_mut::<SceneView2d>();
    let (center, zoom) = (view.center, view.zoom);
    view.play = Some(PlayState {
        center,
        zoom,
        selection,
        frame: None,
    });
}

/// Keeps the view in step with play-in-editor: saves the edit view when play starts, captures the
/// game camera's frame while it runs, and restores center, zoom and selection on Stop.
pub fn sync_play(world: &mut World, play: Option<&World>) {
    let _span = tracing::trace_span!("scene_view_2d_sync_play").entered();
    let Some(view) = world.get_resource::<SceneView2d>() else {
        return;
    };
    match play {
        Some(play_world) => {
            if !view.active {
                return;
            }
            let frame = play_frame(world, play_world);
            save_for_play(world);
            let mut view = world.resource_mut::<SceneView2d>();
            if let Some(state) = view.play.as_mut() {
                state.frame = frame;
            }
        }
        None => {
            if view.play.is_none() {
                return;
            }
            let Some(state) = world.resource_mut::<SceneView2d>().play.take() else {
                return;
            };
            {
                let mut view = world.resource_mut::<SceneView2d>();
                view.center = state.center;
                view.zoom = state.zoom;
                view.cycle = None;
            }
            world
                .get_resource_or_insert_with(Selection::default)
                .restore(&state.selection);
        }
    }
}

/// The edit view's sprites at the pane camera, scaled so `size` shows the same region as the pane.
fn edit_settings(view: &SceneView2d, ppu: f32, size: [u32; 2]) -> DrawSettings {
    let fit = size[0] as f32 / view.pane[0].max(1) as f32;
    DrawSettings {
        camera: OrthoCamera {
            center: view.center,
            pixels_per_unit: view.scale(ppu) * fit,
            rotation: 0.0,
        },
        pixel_perfect: None,
        snap: false,
        clear: None,
        ..DrawSettings::default()
    }
}

/// Overlay colors (sRGB RGBA8).
const GRID_COLOR: [u8; 4] = [255, 255, 255, 28];
const FRAME_COLOR: [u8; 4] = [255, 210, 64, 255];
const SELECTION_COLOR: [u8; 4] = [255, 150, 30, 255];
/// `Collider2d` outline. Distinct from the 3D collider wire color so both stay readable.
const COLLIDER2D_COLOR: [u8; 4] = [80, 220, 140, 220];
/// Selection light radius and cone.
const LIGHT_COLOR: [u8; 4] = [255, 214, 80, 210];
/// Segments in a circle or capsule cap.
const CURVE_STEPS: usize = 16;

/// One polyline in local or world space. `closed` joins the last point back to the first.
struct Polyline2d {
    points: Vec<Vec2>,
    closed: bool,
}

/// The show flags of the active pane. Missing layout means every helper is off.
fn show_flags(world: &World) -> crate::views::ShowFlags {
    world
        .get_resource::<crate::views::ViewportLayout>()
        .map(|layout| layout.pane_show(layout.active))
        .unwrap_or_default()
}

/// The selection and its descendants, for membership tests. Drawing walks queries in entity order.
fn selected_tree(world: &World) -> std::collections::HashSet<Entity> {
    world
        .get_resource::<Selection>()
        .map(|selection| {
            selection
                .entities()
                .iter()
                .flat_map(|root| crate::outliner::subtree_of(world, *root))
                .collect()
        })
        .unwrap_or_default()
}

fn circle_points(center: Vec2, radius: f32, steps: usize) -> Vec<Vec2> {
    let steps = steps.max(3);
    (0..steps)
        .map(|i| {
            let angle = (i as f32) * std::f32::consts::TAU / steps as f32;
            center + Vec2::new(angle.cos(), angle.sin()) * radius
        })
        .collect()
}

/// Local-space outline of a [`regia_physics::physics2d::Collider2d`] shape, shifted by `offset`.
fn collider2d_polylines(shape: &regia_physics::physics2d::ColliderShape2d, offset: Vec2) -> Vec<Polyline2d> {
    use regia_physics::physics2d::ColliderShape2d;
    let shift = |p: Vec2| p + offset;
    match shape {
        ColliderShape2d::Ball { radius } if radius.is_finite() && *radius > 0.0 => {
            vec![Polyline2d {
                points: circle_points(offset, *radius, CURVE_STEPS),
                closed: true,
            }]
        }
        ColliderShape2d::Cuboid { half_extents } => {
            let h = Vec2::new(half_extents.x.abs(), half_extents.y.abs());
            vec![Polyline2d {
                points: vec![
                    shift(Vec2::new(-h.x, -h.y)),
                    shift(Vec2::new(h.x, -h.y)),
                    shift(Vec2::new(h.x, h.y)),
                    shift(Vec2::new(-h.x, h.y)),
                ],
                closed: true,
            }]
        }
        ColliderShape2d::Capsule { half_height, radius } if radius.is_finite() && *radius > 0.0 => {
            let h = half_height.abs();
            let r = radius.abs();
            let n = CURVE_STEPS / 2;
            let mut points = Vec::with_capacity((n + 1) * 2);
            // Bottom cap, right to left through the bottom, then the top cap, left to right through the top.
            for i in 0..=n {
                let angle = -std::f32::consts::PI * (i as f32) / n as f32;
                points.push(shift(
                    Vec2::new(0.0, -h) + Vec2::new(angle.cos(), angle.sin()) * r,
                ));
            }
            for i in 0..=n {
                let angle = std::f32::consts::PI * (1.0 - (i as f32) / n as f32);
                points.push(shift(Vec2::new(0.0, h) + Vec2::new(angle.cos(), angle.sin()) * r));
            }
            vec![Polyline2d { points, closed: true }]
        }
        ColliderShape2d::Segment { a, b } => vec![Polyline2d {
            points: vec![shift(*a), shift(*b)],
            closed: false,
        }],
        ColliderShape2d::ConvexPolygon { points } if points.len() >= 2 => vec![Polyline2d {
            points: points.iter().copied().map(shift).collect(),
            closed: points.len() >= 3,
        }],
        ColliderShape2d::Polyline { points } if points.len() >= 2 => vec![Polyline2d {
            points: points.iter().copied().map(shift).collect(),
            closed: false,
        }],
        _ => Vec::new(),
    }
}

/// The selection's spot cone in the view plane: a circle when the spot faces the camera, otherwise
/// the two sides and the base of the cone. Same apex, range and outer angle as the 3D overlay.
fn spot_polylines(global: Affine3A, range: f32, outer: f32) -> Vec<Polyline2d> {
    let (_, rotation, apex3) = global.to_scale_rotation_translation();
    let apex = Vec2::new(apex3.x, apex3.y);
    let forward = rotation * Vec3::NEG_Z;
    let range = range.abs().max(0.01);
    let radius = (range * outer.clamp(0.0, 1.5).tan()).abs().max(0.01);
    let xy = Vec2::new(forward.x, forward.y);
    if xy.length_squared() < 1.0e-6 {
        return vec![Polyline2d {
            points: circle_points(apex, radius, CURVE_STEPS),
            closed: true,
        }];
    }
    let dir = xy.normalize();
    let base = apex + dir * range;
    let side = Vec2::new(-dir.y, dir.x) * radius;
    vec![
        Polyline2d {
            points: vec![apex, base + side],
            closed: false,
        },
        Polyline2d {
            points: vec![apex, base - side],
            closed: false,
        },
        Polyline2d {
            points: vec![base - side, base + side],
            closed: false,
        },
    ]
}

fn world_xy(affine: &Affine3A, point: Vec2) -> Vec2 {
    let p = affine.transform_point3(Vec3::new(point.x, point.y, 0.0));
    Vec2::new(p.x, p.y)
}

fn stroke(pixels: &mut [u8], size: [u32; 2], a: Vec2, b: Vec2, color: [u8; 4]) {
    let span = b - a;
    let len = span.length();
    if !len.is_finite() {
        return;
    }
    let cap = size[0].saturating_add(size[1]).max(1);
    let steps = (len.ceil() as u32).clamp(1, cap);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let p = a + span * t;
        blend(pixels, size, p.x.round() as i64, p.y.round() as i64, color);
    }
}

fn stroke_poly(pixels: &mut [u8], size: [u32; 2], screen: &[Vec2], closed: bool, color: [u8; 4]) {
    if screen.len() < 2 {
        return;
    }
    for pair in screen.windows(2) {
        stroke(pixels, size, pair[0], pair[1], color);
    }
    if closed {
        stroke(pixels, size, screen[screen.len() - 1], screen[0], color);
    }
}

fn stroke_world(
    pixels: &mut [u8],
    size: [u32; 2],
    view: &SceneView2d,
    ppu: f32,
    poly: &Polyline2d,
    color: [u8; 4],
) {
    let screen: Vec<Vec2> = poly.points.iter().map(|p| view.screen_of(ppu, *p)).collect();
    stroke_poly(pixels, size, &screen, poly.closed, color);
}

/// `Collider2d` outlines, plus the view-plane projection of the 3D collider wireframe.
fn draw_colliders(
    world: &World,
    pixels: &mut [u8],
    size: [u32; 2],
    view: &SceneView2d,
    ppu: f32,
    selected_only: bool,
) {
    let selected = selected_only.then(|| selected_tree(world));
    let keep = |entity: Entity| selected.as_ref().is_none_or(|set| set.contains(&entity));
    if let Some(mut query) = world.try_query::<(
        Entity,
        &regia_physics::physics2d::Collider2d,
        Option<&GlobalTransform>,
        Option<&Transform>,
    )>() {
        let mut found: Vec<_> = query
            .iter(world)
            .filter(|(entity, ..)| keep(*entity))
            .map(|(entity, collider, global, local)| {
                (entity.index(), affine_of(global, local), collider.clone())
            })
            .collect();
        found.sort_by_key(|(index, ..)| *index);
        for (_, affine, collider) in &found {
            for poly in collider2d_polylines(&collider.shape, collider.offset) {
                let world_poly = Polyline2d {
                    points: poly.points.iter().map(|p| world_xy(affine, *p)).collect(),
                    closed: poly.closed,
                };
                stroke_world(pixels, size, view, ppu, &world_poly, COLLIDER2D_COLOR);
            }
        }
    }
    let segments = regia_agent::seeing_overlays::collider_segments_filtered(world, keep, |_, sensor| {
        if sensor {
            regia_agent::seeing_overlays::SENSOR_COLOR
        } else {
            regia_agent::seeing_overlays::COLLIDER_COLOR
        }
    });
    for segment in segments {
        let a = Vec2::new(segment.a[0], segment.a[1]);
        let b = Vec2::new(segment.b[0], segment.b[1]);
        if (a - b).length_squared() < 1.0e-8 {
            continue;
        }
        stroke(
            pixels,
            size,
            view.screen_of(ppu, a),
            view.screen_of(ppu, b),
            segment.color,
        );
    }
}

/// Point-light circles and spot cones of the selection (spec 86 § 17.2).
fn draw_selection_lights(world: &World, pixels: &mut [u8], size: [u32; 2], view: &SceneView2d, ppu: f32) {
    let selected = selected_tree(world);
    if selected.is_empty() {
        return;
    }
    if let Some(mut query) = world.try_query::<(
        Entity,
        &regia_render::PointLight,
        Option<&GlobalTransform>,
        Option<&Transform>,
    )>() {
        let mut found: Vec<_> = query
            .iter(world)
            .filter(|(entity, light, ..)| selected.contains(entity) && light.radius.is_finite())
            .map(|(entity, light, global, local)| {
                (entity.index(), affine_of(global, local), light.radius.abs())
            })
            .collect();
        found.sort_by_key(|(index, ..)| *index);
        for (_, affine, radius) in found {
            if radius <= 0.0 {
                continue;
            }
            let center = Vec2::new(affine.translation.x, affine.translation.y);
            stroke_world(
                pixels,
                size,
                view,
                ppu,
                &Polyline2d {
                    points: circle_points(center, radius, CURVE_STEPS),
                    closed: true,
                },
                LIGHT_COLOR,
            );
        }
    }
    if let Some(mut query) = world.try_query::<(
        Entity,
        &regia_render::SpotLight,
        Option<&GlobalTransform>,
        Option<&Transform>,
    )>() {
        let mut found: Vec<_> = query
            .iter(world)
            .filter(|(entity, light, ..)| {
                selected.contains(entity) && light.range.is_finite() && light.outer_angle.is_finite()
            })
            .map(|(entity, light, global, local)| {
                (
                    entity.index(),
                    affine_of(global, local),
                    light.range,
                    light.outer_angle,
                )
            })
            .collect();
        found.sort_by_key(|(index, ..)| *index);
        for (_, affine, range, outer) in found {
            for poly in spot_polylines(affine, range, outer) {
                stroke_world(pixels, size, view, ppu, &poly, LIGHT_COLOR);
            }
        }
    }
}
/// Edit-view background (sRGB).
const EDIT_CLEAR: [f32; 4] = [0.16, 0.17, 0.19, 1.0];

fn blend(pixels: &mut [u8], size: [u32; 2], x: i64, y: i64, color: [u8; 4]) {
    if x < 0 || y < 0 || x >= i64::from(size[0]) || y >= i64::from(size[1]) {
        return;
    }
    let i = (y as usize * size[0] as usize + x as usize) * 4;
    let Some(px) = pixels.get_mut(i..i + 4) else {
        return;
    };
    let a = u32::from(color[3]);
    for c in 0..3 {
        px[c] = ((u32::from(color[c]) * a + u32::from(px[c]) * (255 - a)) / 255) as u8;
    }
    px[3] = 255;
}

fn rect_outline(pixels: &mut [u8], size: [u32; 2], lo: Vec2, hi: Vec2, color: [u8; 4]) {
    let (x0, y0, x1, y1) = (
        lo.x.round() as i64,
        lo.y.round() as i64,
        hi.x.round() as i64,
        hi.y.round() as i64,
    );
    // Only the pixels on the picture: the rectangle may be far larger.
    let on = |a: i64, b: i64, size: u32| a.min(b).max(0)..=a.max(b).min(i64::from(size) - 1);
    for x in on(x0, x1, size[0]) {
        blend(pixels, size, x, y0, color);
        blend(pixels, size, x, y1, color);
    }
    for y in on(y0, y1, size[1]) {
        blend(pixels, size, x0, y, color);
        blend(pixels, size, x1, y, color);
    }
}

/// The multiples of `step` from the last one at or before `lo` up to `hi`. Lines are counted, not
/// added up (far from the origin a step may be below the float spacing), and at most what `pixels`
/// holds at the 4 pixels a line keeps.
fn grid_lines(lo: f32, hi: f32, step: f32, pixels: u32) -> impl Iterator<Item = f32> {
    let step = f64::from(step);
    let first = (f64::from(lo) / step).floor();
    (0..=pixels / 4 + 2)
        .map(move |line| ((first + f64::from(line)) * step) as f32)
        .take_while(move |at| *at <= hi)
}

/// Draws the grid, the virtual frame and the selection outline over an edit-view picture.
fn draw_overlays(world: &mut World, pixels: &mut [u8], size: [u32; 2]) {
    let config = config(world);
    let ppu = config.pixels_per_unit();
    let mut view = world.resource::<SceneView2d>().clone();
    // Map world points to output pixels (the output may be larger than the pane).
    let fit = size[0] as f32 / view.pane[0].max(1) as f32;
    view.zoom *= fit;
    view.pane = size;
    let scale = view.scale(ppu);
    let [gx, gy] = config.grid(None);
    if gx * scale >= 4.0 && gy * scale >= 4.0 {
        let lo = view.world_at(ppu, Vec2::new(0.0, size[1] as f32));
        let hi = view.world_at(ppu, Vec2::new(size[0] as f32, 0.0));
        for x in grid_lines(lo.x, hi.x, gx, size[0]) {
            let sx = view.screen_of(ppu, Vec2::new(x, 0.0)).x.round() as i64;
            for y in 0..i64::from(size[1]) {
                blend(pixels, size, sx, y, GRID_COLOR);
            }
        }
        for y in grid_lines(lo.y, hi.y, gy, size[1]) {
            let sy = view.screen_of(ppu, Vec2::new(0.0, y)).y.round() as i64;
            for x in 0..i64::from(size[0]) {
                blend(pixels, size, x, sy, GRID_COLOR);
            }
        }
    }
    if let Some((min, extent)) = virtual_frame(world, &config) {
        let a = view.screen_of(ppu, min);
        let b = view.screen_of(ppu, min + extent);
        rect_outline(pixels, size, a, b, FRAME_COLOR);
    }
    let selected: Vec<Entity> = world
        .get_resource::<Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    if let Some(assets) = world.get_resource::<SpriteAssets>() {
        for p in drawn_sprites(world, assets)
            .iter()
            .filter(|p| selected.contains(&p.entity))
        {
            if let Some((_, _, min, extent)) = sprite_quads(&p.atlas, &p.sprite) {
                let (lo, hi) = world_bounds(&p.affine, min, extent);
                rect_outline(
                    pixels,
                    size,
                    view.screen_of(ppu, lo),
                    view.screen_of(ppu, hi),
                    SELECTION_COLOR,
                );
            }
        }
    }
    let show = show_flags(world);
    if show.colliders {
        draw_colliders(world, pixels, size, &view, ppu, show.colliders_selected);
    }
    if show.light_radii {
        draw_selection_lights(world, pixels, size, &view, ppu);
    }
}

/// The 2D view's picture at `size` pixels: in play, the game camera's frame; else the edit view
/// with its overlays.
///
/// # Errors
///
/// `RenderFailed` when the GPU readback fails.
pub fn render_image(
    device: &regia_render::RenderDevice,
    world: &mut World,
    size: [u32; 2],
) -> Result<egui::ColorImage, crate::screenshot::ShotError> {
    let _span = tracing::trace_span!("scene_view_2d_render").entered();
    let ppu = config(world).pixels_per_unit();
    let view = world.get_resource_or_insert_with(SceneView2d::default).clone();
    let playing = view.play.as_ref().and_then(|p| p.frame.clone());
    let (frame, settings, overlays) = match playing {
        Some((frame, settings)) => (frame, settings, false),
        None => {
            let frame = world
                .get_resource::<SpriteAssets>()
                .map(|assets| sprite_frame(world, assets))
                .unwrap_or_default();
            let mut settings = edit_settings(&view, ppu, size);
            settings.clear = Some(EDIT_CLEAR);
            (frame, settings, true)
        }
    };
    let mut pixels = regia_2d::render::render_offscreen(
        device,
        frame,
        settings,
        size[0],
        size[1],
        wgpu::TextureFormat::Rgba8UnormSrgb,
        [0.0, 0.0, 0.0, 1.0],
    )
    .map_err(|err| {
        tracing::warn!(target: "regia_editor", "2D view render failed: {err}");
        crate::screenshot::ShotError::RenderFailed
    })?;
    if pixels.len() != size[0] as usize * size[1] as usize * 4 {
        return Err(crate::screenshot::ShotError::RenderFailed);
    }
    if overlays {
        draw_overlays(world, &mut pixels, size);
    }
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [size[0] as usize, size[1] as usize],
        &pixels,
    ))
}

// ---------------------------------------------------------------------------
// Agent methods
// ---------------------------------------------------------------------------

fn view_json(world: &mut World) -> Value {
    let active = is_active(world);
    let config = config(world);
    let tile_mode = super::is_active(world);
    let frame = virtual_frame(world, &config);
    let view = world.resource::<SceneView2d>();
    json!({
        "active": active,
        "layout": if active { "2d" } else { "3d" },
        "center": [view.center.x, view.center.y],
        "zoom": view.zoom,
        "integer_zoom": view.integer_zoom(),
        "virtual_frame": frame.map(|(min, size)| json!({ "min": [min.x, min.y], "size": [size.x, size.y] })),
        "tile_mode": tile_mode,
        "pane": view.pane,
        "pixels_per_unit": config.pixels_per_unit(),
        "playing": view.play.is_some(),
    })
}

/// `editor.view2d_get`.
fn view2d_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(view_json(world))
}

/// The box (world min, max) of `entities`' sprites.
fn sprites_box(world: &World, only: Option<&[Entity]>) -> Option<(Vec2, Vec2)> {
    let assets = world.get_resource::<SpriteAssets>()?;
    let mut lo = Vec2::splat(f32::INFINITY);
    let mut hi = Vec2::splat(f32::NEG_INFINITY);
    for p in drawn_sprites(world, assets) {
        if only.is_some_and(|set| !set.contains(&p.entity)) {
            continue;
        }
        if let Some((_, _, min, size)) = sprite_quads(&p.atlas, &p.sprite) {
            let (a, b) = world_bounds(&p.affine, min, size);
            lo = lo.min(a);
            hi = hi.max(b);
        }
    }
    (lo.x <= hi.x).then_some((lo, hi))
}

/// `editor.view2d_set`.
fn view2d_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !is_active(world) {
        return Err(not_2d_view("editor.view2d_set"));
    }
    let center = pair(params, "center")?;
    let zoom = match params.get("zoom") {
        None | Some(Value::Null) => None,
        Some(v) => Some(check_zoom(
            v.as_f64()
                .ok_or_else(|| RpcError::invalid_params("`zoom` is a number"))?,
        )?),
    };
    let pane = match params.get("pane") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let side = |i: usize| {
                v.get(i)
                    .and_then(Value::as_u64)
                    .and_then(|s| u32::try_from(s).ok())
                    .filter(|s| (16..=16384).contains(s))
            };
            match (side(0), side(1), v.as_array().map(Vec::len)) {
                (Some(w), Some(h), Some(2)) => Some([w, h]),
                _ => {
                    return Err(RpcError::invalid_params(
                        "`pane` is [width, height], 16 to 16384 pixels",
                    ));
                }
            }
        }
    };
    let ppu = config(world).pixels_per_unit();
    let config = config(world);
    let target = match params.get("frame").and_then(Value::as_str) {
        None => None,
        Some("selection") => {
            let selected: Vec<Entity> = world
                .get_resource::<Selection>()
                .map(|s| s.entities().to_vec())
                .unwrap_or_default();
            Some(sprites_box(world, Some(&selected)).ok_or_else(|| {
                RpcError::new(
                    INVALID_PARAMS,
                    "mode2d_nothing_to_frame",
                    "no selected sprite to frame",
                    "select a sprite first",
                )
            })?)
        }
        Some("level") => Some(sprites_box(world, None).ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "mode2d_nothing_to_frame",
                "the level has no sprite to frame",
                "place a sprite first",
            )
        })?),
        Some("camera") => Some(
            virtual_frame(world, &config)
                .map(|(min, size)| (min, min + size))
                .ok_or_else(|| {
                    RpcError::new(
                        INVALID_PARAMS,
                        "mode2d_nothing_to_frame",
                        "there is no game camera frame (no Camera2d and no virtual resolution)",
                        "add a Camera2d or set [game2d] virtual_resolution",
                    )
                })?,
        ),
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "frame `{other}` (selection, level, camera)"
            )));
        }
    };
    let mut view = world.resource_mut::<SceneView2d>();
    if let Some(pane) = pane {
        view.pane = pane;
    }
    if let Some((lo, hi)) = target {
        view.center = (lo + hi) * 0.5;
        let size = (hi - lo).max(Vec2::splat(1.0 / ppu)) * ppu;
        view.zoom = fit_zoom(view.pane, Some(size)).unwrap_or(1.0);
    }
    if let Some(center) = center {
        view.center = center;
    }
    if let Some(zoom) = zoom {
        view.zoom = zoom;
    }
    view.cycle = None;
    Ok(view_json(world))
}

/// The 2D scene view's agent methods.
pub(crate) fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.view2d_get",
                tool: "view2d_get",
                description: "The 2D scene view: whether it shows (layout 2d or 3d), its center (world units), zoom \
                    (pane pixels per virtual pixel) and whether that is a whole number, the game camera's \
                    virtual frame, whether tile mode is on, and the pane size picks map pixels with.",
                params: &[],
                result: "{ active, layout, center: [x, y], zoom, integer_zoom, virtual_frame: { min, size } | null, \
                    tile_mode, pane: [w, h], pixels_per_unit, playing }",
                mutating: false,
                permission: Permission::Read,
            },
            view2d_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.view2d_set",
                tool: "view2d_set",
                description: "Moves the 2D scene view: center, zoom (0.0625 to 64 pane pixels per virtual pixel; \
                    whole numbers keep pixels square), pane size, or frame the selection, the level's sprites or \
                    the game camera at the largest whole zoom that fits. Needs the 2D view \
                    (mode2d_not_2d_view); a zoom out of range is mode2d_bad_zoom.",
                params: &[
                    ParamSchema {
                        name: "center",
                        kind: "array",
                        required: false,
                        description: "World point [x, y] at the pane center.",
                    },
                    ParamSchema {
                        name: "zoom",
                        kind: "number",
                        required: false,
                        description: "Pane pixels per virtual pixel, 0.0625 to 64.",
                    },
                    ParamSchema {
                        name: "pane",
                        kind: "array",
                        required: false,
                        description: "Pane size [width, height] in pixels that pane-pixel picks and screenshots use.",
                    },
                    ParamSchema {
                        name: "frame",
                        kind: "string",
                        required: false,
                        description: "selection, level or camera: fit that box.",
                    },
                ],
                result: "{ active, layout, center, zoom, integer_zoom, virtual_frame, tile_mode, pane, \
                    pixels_per_unit, playing }",
                mutating: false,
                permission: Permission::Read,
            },
            view2d_set as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_mapping_round_trips() {
        let view = SceneView2d {
            center: Vec2::new(3.0, 2.0),
            zoom: 4.0,
            pane: [320, 180],
            ..SceneView2d::default()
        };
        let world = view.world_at(1.0, Vec2::new(144.0, 90.0));
        assert_eq!(world, Vec2::new(-1.0, 2.0));
        assert_eq!(view.screen_of(1.0, world), Vec2::new(144.0, 90.0));
        assert_eq!(view.world_at(2.0, Vec2::new(160.0, 82.0)), Vec2::new(3.0, 3.0));
    }

    #[test]
    fn zoom_steps_are_whole_multiples_above_one() {
        assert_eq!(SceneView2d::zoom_step(1.0, true), 2.0);
        assert_eq!(SceneView2d::zoom_step(2.5, true), 3.0);
        assert_eq!(SceneView2d::zoom_step(2.5, false), 2.0);
        assert_eq!(SceneView2d::zoom_step(1.0, false), 0.5);
        assert_eq!(SceneView2d::zoom_step(MAX_ZOOM, true), MAX_ZOOM);
        assert!(check_zoom(0.0).is_err());
        assert!(check_zoom(1.0e9).is_err());
        assert!(check_zoom(f64::NAN).is_err());
        assert_eq!(check_zoom(3.0).ok(), Some(3.0));
    }

    #[test]
    fn fit_zoom_takes_the_largest_whole_step() {
        assert_eq!(fit_zoom([640, 360], Some(Vec2::new(160.0, 90.0))), Some(4.0));
        assert_eq!(fit_zoom([600, 360], Some(Vec2::new(160.0, 90.0))), Some(3.0));
        assert_eq!(fit_zoom([100, 100], Some(Vec2::new(400.0, 400.0))), Some(0.25));
    }

    #[test]
    fn snap_to_rounds_to_the_step() {
        assert_eq!(snap_to(13.4, 1.0), 13.0);
        assert_eq!(snap_to(13.6, 0.5), 13.5);
        assert_eq!(snap_to(20.0, 16.0), 16.0);
        assert_eq!(snap_to(7.3, 0.0), 7.3);
    }

    #[test]
    fn a_z_component_is_refused() {
        let code = |v: Value| {
            parse_drag_2d(&v)
                .err()
                .and_then(|e| e.data.and_then(|d| d["code"].as_str().map(str::to_owned)))
        };
        assert_eq!(
            code(json!({ "translate": [0, 0, 1] })).as_deref(),
            Some("mode2d_axis_locked")
        );
        assert_eq!(
            code(json!({ "rotate_deg": [5, 0, 0] })).as_deref(),
            Some("mode2d_axis_locked")
        );
        assert_eq!(
            code(json!({ "scale": [1, 1, 2] })).as_deref(),
            Some("mode2d_axis_locked")
        );
        assert_eq!(
            code(json!({ "axis": "z" })).as_deref(),
            Some("mode2d_axis_locked")
        );
        let (t, r, s) =
            parse_drag_2d(&json!({ "axis": "y", "translate": [3, 4], "rotate_deg": 30, "scale": 2 }))
                .expect("parse");
        assert_eq!((t, r, s), (Vec2::new(0.0, 4.0), 30.0, Vec2::splat(2.0)));
    }

    fn image() -> regia_2d::RgbaImage {
        // 4×2: left column pair opaque, right pair transparent; top row red, bottom row green.
        let mut rgba8 = Vec::new();
        for y in 0..2 {
            for x in 0..4 {
                let a = if x < 2 { 255 } else { 0 };
                rgba8.extend_from_slice(&[if y == 0 { 255 } else { 0 }, if y == 1 { 255 } else { 0 }, 0, a]);
            }
        }
        regia_2d::RgbaImage {
            width: 4,
            height: 2,
            rgba8,
        }
    }

    #[test]
    fn quad_alpha_reads_the_texel_and_honours_flips() {
        let image = image();
        let quad = SpriteQuad {
            min: Vec2::new(-2.0, -1.0),
            size: Vec2::new(4.0, 2.0),
            src: [0, 0, 4, 2],
        };
        assert_eq!(
            quad_alpha(&image, &quad, Vec2::new(-1.5, 0.5), false, false),
            Some(255)
        );
        assert_eq!(
            quad_alpha(&image, &quad, Vec2::new(1.5, 0.5), false, false),
            Some(0)
        );
        assert_eq!(
            quad_alpha(&image, &quad, Vec2::new(1.5, 0.5), true, false),
            Some(255)
        );
        assert_eq!(quad_alpha(&image, &quad, Vec2::new(3.0, 0.5), false, false), None);
    }

    #[test]
    fn a_cuboid_collider_is_a_closed_box_around_its_offset() {
        let shape = regia_physics::physics2d::ColliderShape2d::Cuboid {
            half_extents: Vec2::new(1.0, 2.0),
        };
        let loops = collider2d_polylines(&shape, Vec2::new(3.0, 4.0));
        assert_eq!(loops.len(), 1);
        assert!(loops[0].closed);
        assert_eq!(
            loops[0].points,
            vec![
                Vec2::new(2.0, 2.0),
                Vec2::new(4.0, 2.0),
                Vec2::new(4.0, 6.0),
                Vec2::new(2.0, 6.0),
            ]
        );
    }

    #[test]
    fn a_spot_facing_the_camera_is_a_circle_and_a_spot_in_the_plane_is_a_cone() {
        let facing = spot_polylines(Affine3A::IDENTITY, 2.0, std::f32::consts::FRAC_PI_4);
        assert_eq!(facing.len(), 1);
        assert!(facing[0].closed);
        assert!(facing[0].points.iter().all(|p| (p.length() - 2.0).abs() < 1.0e-4));

        let turned = Quat::from_rotation_y(-std::f32::consts::FRAC_PI_2);
        let affine = Affine3A::from_quat(turned);
        let cone = spot_polylines(affine, 2.0, std::f32::consts::FRAC_PI_4);
        assert_eq!(cone.len(), 3);
        let far = cone
            .iter()
            .flat_map(|poly| poly.points.iter().copied())
            .map(|p| p.length())
            .fold(0.0_f32, f32::max);
        assert!((far - (8.0_f32).sqrt()).abs() < 1.0e-3, "{far}");
    }

    /// Runs `work` on its own thread and returns its value, or `None` when it did not finish in time.
    fn finishes<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(work());
        });
        receive.recv_timeout(std::time::Duration::from_secs(20)).ok()
    }

    /// Far from the origin a grid step is smaller than the float spacing of the view's edges, so
    /// adding it does not move the line: the grid still ends.
    #[test]
    fn the_grid_ends_for_a_view_far_from_the_origin() {
        for center in [Vec2::new(1.0e9, 0.0), Vec2::new(0.0, -1.0e9), Vec2::splat(1.0e30)] {
            let drawn = finishes(move || {
                let mut world = World::new();
                world.insert_resource(SceneView2d {
                    center,
                    zoom: 8.0,
                    pane: [64, 48],
                    ..SceneView2d::default()
                });
                draw_overlays(&mut world, &mut [0; 64 * 48 * 4], [64, 48]);
            });
            assert!(drawn.is_some(), "the grid at {center} did not end");
        }
    }

    /// Near the origin the grid lines sit on the multiples of the step, one column each.
    #[test]
    fn the_grid_lines_sit_on_the_steps() {
        let mut world = World::new();
        let grid = config(&mut world).grid(None)[0];
        let ppu = config(&mut world).pixels_per_unit();
        let zoom = 16.0 / (grid * ppu);
        world.insert_resource(SceneView2d {
            center: Vec2::ZERO,
            zoom,
            pane: [64, 64],
            ..SceneView2d::default()
        });
        let mut pixels = vec![0; 64 * 64 * 4];
        draw_overlays(&mut world, &mut pixels, [64, 64]);
        let lit: Vec<usize> = (0..64).filter(|x| pixels[(5 * 64 + x) * 4 + 3] != 0).collect();
        assert_eq!(lit, [0, 16, 32, 48]);
    }

    /// An outline that reaches far past the picture walks only the pixels the picture has, and its
    /// edges inside the picture are drawn where they were.
    #[test]
    fn an_outline_larger_than_the_picture_ends() {
        let pixels = finishes(|| {
            let mut pixels = vec![0; 16 * 16 * 4];
            let (lo, hi) = (Vec2::new(4.0, -1.0e18), Vec2::new(1.0e18, 6.0));
            rect_outline(&mut pixels, [16, 16], lo, hi, [255; 4]);
            rect_outline(
                &mut pixels,
                [16, 16],
                Vec2::splat(-1.0e18),
                Vec2::splat(1.0e18),
                [255; 4],
            );
            pixels
        })
        .expect("the outline did not end");
        let lit = |x: usize, y: usize| pixels[(y * 16 + x) * 4] != 0;
        for y in 0..16 {
            for x in 0..16 {
                assert_eq!(lit(x, y), (x == 4 && y <= 6) || (y == 6 && x >= 4), "{x}, {y}");
            }
        }
    }
}
