// SPDX-License-Identifier: MPL-2.0
//! The engine's `core_2d` starter pack (`docs/specs/143` § 7.1): pixel art at one scale
//! ([`CORE_2D_TILE_SIZE`] px tiles, 32 px character cells), atlases as `.atlas.ron` v1, the
//! terrain rules as `.autotile.ron` v2, sound effects and music loops as 16-bit WAV and the UI
//! font as TrueType. Every asset comes from the generators in this crate with fixed seeds, so the
//! checked-in pack regenerates bit-identically, and every asset is CC0-1.0.

use super::audiogen::{self, Chord, MAJOR, MINOR, SUS2, Song, Tone, Wave, midi};
use super::fontgen;
use super::pixelgen::{CLEAR, Canvas, Rgba, bayer, blend, pal};
use super::texgen::{hash2, value};
use super::{
    ATTRIBUTION_FILE, CC0_LICENSE, COPYRIGHT_HOLDER, CorePackSummary, LICENSES_FILE, LicenseManifest,
    LicenseText, Origin, PACK_FILE, PROVENANCE_SUFFIX, PackBudget, PackManifest, Provenance,
    STARTER_FORMAT_VERSION, StarterError, content_hash, render_attribution, to_ron,
};
use std::collections::BTreeMap;
use std::path::Path;

/// The id of the 2D starter pack.
pub const CORE_2D_PACK_ID: &str = "core_2d";

/// Side of a terrain tile, in pixels; characters use 32 px cells at the same pixel scale.
pub const CORE_2D_TILE_SIZE: u32 = 16;

/// The `created` day of every record: the day the generators were frozen, so regeneration is
/// stable.
pub(crate) const CREATED: &str = "2026-12-12";

const CC0_TEXT: &str = include_str!("../../templates/LICENSE-CC0-1.0.txt");

pub(crate) const PIXEL_GEN: &str = "regia_templates:pixelgen";
pub(crate) const AUDIO_GEN: &str = "regia_templates:audiogen";
pub(crate) const FONT_GEN: &str = "regia_templates:fontgen";
const DATA_GEN: &str = "regia_templates:core2d_pack";

const CELL: i32 = 32;
const TILE: i32 = CORE_2D_TILE_SIZE as i32;

/// One generated asset.
pub(crate) struct Asset {
    pub(crate) class: &'static str,
    pub(crate) id: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) generator: &'static str,
    pub(crate) seed: u64,
    pub(crate) params: String,
}

impl Asset {
    fn new(
        class: &'static str,
        id: &str,
        bytes: Vec<u8>,
        generator: &'static str,
        seed: u64,
        params: &str,
    ) -> Self {
        Self {
            class,
            id: id.to_owned(),
            bytes,
            generator,
            seed,
            params: params.to_owned(),
        }
    }

    /// The CC0 provenance record of this asset.
    pub(crate) fn provenance(&self) -> Provenance {
        Provenance {
            format_version: STARTER_FORMAT_VERSION,
            asset: self.id.clone(),
            origin: Origin::Generated {
                generator: self.generator.to_owned(),
                seed: self.seed,
                params_hash: content_hash(self.params.as_bytes()),
            },
            license: CC0_LICENSE.into(),
            attribution_required: false,
            attribution_text: None,
            copyright_holder: Some(COPYRIGHT_HOLDER.into()),
            created: CREATED.into(),
            content_hash: content_hash(&self.bytes),
        }
    }
}

pub(crate) fn png(id: &str, canvas: &Canvas, opaque: bool) -> Result<Vec<u8>, StarterError> {
    canvas.png(opaque).map_err(|e| StarterError::Corrupt {
        path: id.to_owned(),
        reason: format!("png encode: {e}"),
    })
}

// ---------------------------------------------------------------------------------------------
// The player.

/// One pose of the player: offsets in pixels from the rest pose.
#[derive(Clone, Copy, Default)]
struct Pose {
    bob: i32,
    lean: i32,
    /// Foot positions relative to the hip (front leg, back leg); rest is `(0, 7)`.
    feet: [(i32, i32); 2],
    /// Hand positions relative to the shoulder (front arm, back arm); rest is `(0, 6)`.
    hands: [(i32, i32); 2],
    /// Sword tip relative to the front hand, when drawn.
    sword: Option<(i32, i32)>,
    eyes_closed: bool,
    flash: bool,
}

fn rest() -> Pose {
    Pose {
        feet: [(1, 7), (-1, 7)],
        hands: [(1, 6), (-1, 6)],
        ..Pose::default()
    }
}

/// The hero animations: name and frame poses.
fn side_animations() -> Vec<(&'static str, Vec<Pose>)> {
    let mut idle = Vec::new();
    for (i, bob) in [0, 0, 1, 1].into_iter().enumerate() {
        let mut p = rest();
        p.bob = bob;
        p.hands = [(1, 6 - bob), (-1, 6 - bob)];
        p.eyes_closed = i == 3;
        idle.push(p);
    }
    let stride = [(4, 6), (2, 7), (0, 7), (-3, 6), (-4, 5), (1, 5)];
    let mut run = Vec::new();
    for i in 0..6 {
        let mut p = rest();
        p.bob = [0, -1, -1, 0, -1, -1][i];
        p.lean = 1;
        p.feet = [stride[i], stride[(i + 3) % 6]];
        let swing = [(-3, 5), (-1, 6), (1, 6), (3, 5), (1, 6), (-1, 6)];
        p.hands = [swing[i], swing[(i + 3) % 6]];
        run.push(p);
    }
    let jump = vec![
        Pose {
            bob: -1,
            feet: [(3, 5), (-2, 6)],
            hands: [(3, -3), (-3, -2)],
            ..rest()
        },
        Pose {
            bob: -2,
            feet: [(4, 4), (-1, 5)],
            hands: [(2, -4), (-3, -3)],
            ..rest()
        },
    ];
    let fall = vec![
        Pose {
            feet: [(3, 7), (-3, 6)],
            hands: [(5, -1), (-5, -1)],
            ..rest()
        },
        Pose {
            feet: [(2, 7), (-3, 7)],
            hands: [(5, -2), (-5, -2)],
            ..rest()
        },
    ];
    let hurt = vec![
        Pose {
            lean: -2,
            feet: [(2, 7), (-3, 6)],
            hands: [(-4, -2), (-5, 0)],
            eyes_closed: true,
            flash: true,
            ..rest()
        },
        Pose {
            lean: -1,
            feet: [(2, 7), (-2, 7)],
            hands: [(-3, 1), (-4, 2)],
            eyes_closed: true,
            ..rest()
        },
    ];
    let attack = vec![
        Pose {
            lean: -1,
            hands: [(-3, -2), (-2, 5)],
            sword: Some((-3, -7)),
            ..rest()
        },
        Pose {
            lean: 1,
            feet: [(3, 7), (-2, 7)],
            hands: [(4, -1), (-2, 5)],
            sword: Some((7, -5)),
            ..rest()
        },
        Pose {
            lean: 2,
            feet: [(4, 6), (-3, 7)],
            hands: [(5, 3), (-2, 5)],
            sword: Some((6, 2)),
            ..rest()
        },
        Pose {
            lean: 1,
            feet: [(2, 7), (-2, 7)],
            hands: [(3, 5), (-1, 6)],
            sword: Some((4, 6)),
            ..rest()
        },
    ];
    vec![
        ("idle", idle),
        ("run", run),
        ("jump", jump),
        ("fall", fall),
        ("hurt", hurt),
        ("attack", attack),
    ]
}

fn draw_limb(c: &mut Canvas, from: (i32, i32), to: (i32, i32), size: i32, col: Rgba) {
    c.line(from.0, from.1, to.0, to.1, size, col);
}

/// Hair over the top and back of a head disc centred on `(cx, cy)`; `back` is -1 facing right,
/// 1 facing left, 0 facing the viewer (top only) and 2 facing away (all of it).
fn draw_head(c: &mut Canvas, cx: f32, cy: f32, back: i32) {
    c.disc(cx, cy, 5.0, pal::SKIN);
    for y in (cy - 6.0).floor() as i32..=(cy + 6.0).floor() as i32 {
        for x in (cx - 6.0).floor() as i32..=(cx + 6.0).floor() as i32 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy > 25.0 {
                continue;
            }
            let top = dy < -1.5;
            let side = match back {
                -1 => dx < -1.0 && dy < 2.0,
                1 => dx > 1.0 && dy < 2.0,
                2 => true,
                _ => false,
            };
            if top || side {
                c.set(
                    x,
                    y,
                    if dy < -3.5 || dx * (back as f32) > 3.0 {
                        pal::HAIR_SHADE
                    } else {
                        pal::HAIR
                    },
                );
            }
        }
    }
    // A highlight on the hair.
    c.set(cx.floor() as i32 - 1, (cy - 4.0).floor() as i32, pal::GOLD_LIGHT);
}

/// The player seen from the side, facing right, in the 32 px cell at `(ox, oy)`.
fn draw_side(c: &mut Canvas, ox: i32, oy: i32, p: &Pose) {
    let hip = (ox + 16 + p.lean, oy + 21 + p.bob);
    let shoulder = (ox + 16 + p.lean, oy + 16 + p.bob);
    let [front_foot, back_foot] = p.feet.map(|(x, y)| (hip.0 + x, hip.1 + y));
    let [front_hand, back_hand] = p.hands.map(|(x, y)| (shoulder.0 + x, shoulder.1 + y));
    draw_limb(c, shoulder, back_hand, 2, pal::TEAL_SHADE);
    c.rect(back_hand.0 - 1, back_hand.1 - 1, 2, 2, pal::SKIN_SHADE);
    draw_limb(c, (hip.0 - 1, hip.1), back_foot, 3, pal::BLUE_SHADE);
    c.rect(back_foot.0 - 1, back_foot.1 - 1, 4, 2, pal::BOOT);
    c.rect(hip.0 - 3, shoulder.1 - 1, 7, 8, pal::TEAL);
    c.rect(hip.0 - 3, shoulder.1 - 1, 2, 7, pal::TEAL_LIGHT);
    c.rect(hip.0 + 2, shoulder.1, 2, 6, pal::TEAL_SHADE);
    c.rect(hip.0 - 3, hip.1 - 1, 7, 1, pal::BOOT);
    c.set(hip.0, hip.1 - 1, pal::GOLD);
    draw_limb(c, (hip.0 + 1, hip.1), front_foot, 3, pal::BLUE);
    c.rect(front_foot.0 - 1, front_foot.1 - 1, 4, 2, pal::BOOT);
    let (hx, hy) = (shoulder.0 as f32 + 0.5, shoulder.1 as f32 - 5.0);
    draw_head(c, hx, hy, -1);
    let (ex, ey) = (hx.floor() as i32 + 2, hy.floor() as i32);
    if p.eyes_closed {
        c.rect(ex - 1, ey + 1, 2, 1, pal::INK);
    } else {
        c.rect(ex, ey, 1, 2, pal::INK);
    }
    c.set(ex + 2, ey + 2, pal::SKIN_SHADE);
    if let Some((sx, sy)) = p.sword {
        let tip = (front_hand.0 + sx, front_hand.1 + sy);
        draw_limb(c, front_hand, tip, 2, pal::STONE_LIGHT);
        c.line(front_hand.0, front_hand.1, tip.0, tip.1, 1, pal::WHITE);
        c.rect(front_hand.0 - 1, front_hand.1 - 1, 3, 3, pal::GOLD_SHADE);
    }
    draw_limb(c, shoulder, front_hand, 2, pal::TEAL);
    c.rect(front_hand.0 - 1, front_hand.1 - 1, 2, 2, pal::SKIN);
    finish_cell(c, ox, oy, CELL, p.flash);
}

/// Outlines a cell's shapes and applies the hurt flash.
fn finish_cell(c: &mut Canvas, ox: i32, oy: i32, size: i32, flash: bool) {
    c.outline_region(ox, oy, size, size, pal::INK);
    if flash {
        c.map_region(ox, oy, size, size, &|p| blend(p, pal::WHITE, 0.6));
    }
}

/// The eight facings, in sheet row order.
const DIRS: [&str; 8] = ["s", "se", "e", "ne", "n", "nw", "w", "sw"];

/// The player in a facing that is not pure side view: `front` (toward the viewer) or away,
/// turned `turn` pixels toward the right (0 straight on, 2 three-quarter).
fn draw_facing(c: &mut Canvas, ox: i32, oy: i32, p: &Pose, front: bool, turn: i32) {
    let cx = ox + 16 + turn / 2;
    let hip_y = oy + 21 + p.bob;
    let sh_y = oy + 16 + p.bob;
    // Legs: left and right, lifted by the pose's foot height.
    let lift = |foot: (i32, i32)| 7 - foot.1;
    let legs = [(cx - 2, p.feet[1]), (cx + 1, p.feet[0])];
    for (i, (x, foot)) in legs.into_iter().enumerate() {
        let len = 7 - lift(foot).max(0);
        let col = if i == 0 { pal::BLUE_SHADE } else { pal::BLUE };
        c.rect(x, hip_y, 2, len, col);
        c.rect(
            x - if front { 0 } else { 1 } + turn / 2,
            hip_y + len - 1,
            3,
            2,
            pal::BOOT,
        );
    }
    c.rect(cx - 4, sh_y - 1, 8, 8, pal::TEAL);
    c.rect(
        cx - 4,
        sh_y - 1,
        2,
        7,
        if front { pal::TEAL_LIGHT } else { pal::TEAL_SHADE },
    );
    c.rect(cx + 2, sh_y, 2, 6, pal::TEAL_SHADE);
    c.rect(cx - 4, hip_y - 1, 8, 1, pal::BOOT);
    if front {
        c.set(cx + turn / 2, hip_y - 1, pal::GOLD);
    }
    // Arms swing up and down with the opposite leg.
    for (side, hand) in [(-1, p.hands[1]), (1, p.hands[0])] {
        let x = if side < 0 { cx - 6 } else { cx + 4 };
        let len = (hand.1).clamp(-4, 7);
        if len >= 0 {
            c.rect(x, sh_y, 2, len.max(2), pal::TEAL);
            c.rect(x, sh_y + len.max(2) - 1, 2, 2, pal::SKIN);
        } else {
            c.rect(x, sh_y + len, 2, -len + 1, pal::TEAL);
            c.rect(x, sh_y + len - 1, 2, 2, pal::SKIN);
        }
    }
    let (hx, hy) = (cx as f32 + 0.0 + turn as f32 * 0.25, sh_y as f32 - 5.0);
    draw_head(c, hx, hy, if front { 0 } else { 2 });
    if front {
        let ey = hy.floor() as i32;
        let (l, r) = if turn == 0 { (-2, 1) } else { (0, 3) };
        for dx in [l, r] {
            let ex = hx.floor() as i32 + dx;
            if p.eyes_closed {
                c.rect(ex, ey + 1, 1, 1, pal::INK);
            } else {
                c.rect(ex, ey, 1, 2, pal::INK);
            }
        }
    }
    if let Some((sx, sy)) = p.sword {
        let hand = (cx + 5, sh_y + 4);
        let tip = (hand.0 + sx / 2 + 2, hand.1 + sy.abs() / 2 + 3);
        c.line(hand.0, hand.1, tip.0, tip.1, 2, pal::STONE_LIGHT);
        c.rect(hand.0 - 1, hand.1 - 1, 3, 3, pal::GOLD_SHADE);
    }
    finish_cell(c, ox, oy, CELL, p.flash);
}

fn draw_dir(c: &mut Canvas, ox: i32, oy: i32, dir: usize, p: &Pose) {
    match dir {
        0 => draw_facing(c, ox, oy, p, true, 0),
        1 => draw_facing(c, ox, oy, p, true, 2),
        2 => draw_side(c, ox, oy, p),
        3 => draw_facing(c, ox, oy, p, false, 2),
        4 => draw_facing(c, ox, oy, p, false, 0),
        mirrored => {
            // West-facing rows mirror their east-facing counterparts.
            let mut cell = Canvas::new(CELL, CELL);
            draw_dir(&mut cell, 0, 0, 8 - mirrored, p);
            c.blit_mirrored(&cell, ox, oy);
        }
    }
}

fn player_sheets() -> Result<Vec<Asset>, StarterError> {
    let mut out = Vec::new();
    for (i, (name, poses)) in side_animations().into_iter().enumerate() {
        let n = poses.len() as i32;
        let mut side = Canvas::new(CELL * n, CELL);
        for (f, p) in poses.iter().enumerate() {
            draw_side(&mut side, f as i32 * CELL, 0, p);
        }
        let id = format!("sprites/player_side_{name}.png");
        out.push(Asset::new(
            "sprites",
            &id,
            png(&id, &side, false)?,
            PIXEL_GEN,
            100 + i as u64,
            &format!("player side {name} {n}x1 cells 32"),
        ));
        let mut eight = Canvas::new(CELL * n, CELL * 8);
        for dir in 0..8 {
            for (f, p) in poses.iter().enumerate() {
                draw_dir(&mut eight, f as i32 * CELL, dir as i32 * CELL, dir, p);
            }
        }
        let id = format!("sprites/player_8dir_{name}.png");
        out.push(Asset::new(
            "sprites",
            &id,
            png(&id, &eight, false)?,
            PIXEL_GEN,
            200 + i as u64,
            &format!("player 8dir {name} {n}x8 cells 32"),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Enemies: a hopping slime, a flapping bat and a walking beetle; frames 0-3 move, 4 hurt, 5 defeat.

fn draw_slime(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    let (rx, ry) = match frame {
        5 => (11.0, 3.0),
        _ => [(9.0, 7.0), (10.0, 6.0), (8.5, 8.0), (9.5, 6.5), (10.0, 6.0)][frame],
    };
    let lift = if frame == 2 { 2.0 } else { 0.0 };
    let (cx, cy) = (ox as f32 + 16.0, oy as f32 + 30.0 - ry - lift);
    c.ellipse(cx, cy, rx, ry, pal::PURPLE);
    c.ellipse(cx + 1.0, cy + ry * 0.45, rx - 1.5, ry * 0.5, pal::PURPLE_SHADE);
    c.ellipse(cx - rx * 0.45, cy - ry * 0.4, 2.0, 1.5, pal::PURPLE_LIGHT);
    c.set((cx - rx * 0.45) as i32, (cy - ry * 0.5) as i32, pal::WHITE);
    let ey = (cy - ry * 0.15).floor() as i32;
    if frame == 5 {
        for dx in [-3, 2] {
            c.set(cx as i32 + dx, ey, pal::INK);
            c.set(cx as i32 + dx + 1, ey + 1, pal::INK);
        }
    } else {
        for dx in [-3, 2] {
            c.rect(cx as i32 + dx, ey, 2, 3, pal::WHITE);
            c.rect(cx as i32 + dx + 1, ey + 1, 1, 2, pal::INK);
        }
    }
    finish_cell(c, ox, oy, CELL, frame == 4);
}

fn draw_bat(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    let bob = [0, -1, 0, 1, 0, 6][frame];
    let (cx, cy) = (ox as f32 + 16.0, oy as f32 + 14.0 + bob as f32);
    let tip = if frame == 5 {
        4.0
    } else {
        [-7.0, -2.0, 4.0, -2.0, -6.0][frame]
    };
    for side in [-1.0f32, 1.0] {
        let shoulder = (cx + side * 3.0, cy - 1.0);
        let wing_tip = (cx + side * 13.0, cy + tip);
        let low = (cx + side * 6.0, cy + 4.0);
        c.triangle(shoulder, wing_tip, low, pal::PURPLE_SHADE);
        c.triangle(
            shoulder,
            wing_tip,
            (cx + side * 9.0, cy + tip * 0.3 + 2.0),
            pal::PURPLE,
        );
        c.triangle(
            (cx + side * 2.0, cy - 4.0),
            (cx + side * 4.0, cy - 8.0),
            (cx + side * 4.5, cy - 3.0),
            pal::STONE_DARK,
        );
    }
    c.disc(cx, cy, 4.5, pal::STONE_DARK);
    c.disc(cx - 1.0, cy - 1.5, 2.0, pal::STONE_SHADE);
    let ey = cy.floor() as i32 - 1;
    if frame == 5 {
        c.set(cx as i32 - 2, ey, pal::WHITE);
        c.set(cx as i32 + 1, ey, pal::WHITE);
    } else {
        c.rect(cx as i32 - 2, ey, 1, 2, pal::RED_LIGHT);
        c.rect(cx as i32 + 1, ey, 1, 2, pal::RED_LIGHT);
        c.set(cx as i32 - 1, ey + 3, pal::WHITE);
        c.set(cx as i32, ey + 3, pal::WHITE);
    }
    finish_cell(c, ox, oy, CELL, frame == 4);
}

fn draw_beetle(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    let flipped = frame == 5;
    let (cx, base) = (ox as f32 + 15.0, oy as f32 + 27.0);
    let step = [0, 1, 0, -1, 0, 0][frame];
    // Legs first so the shell covers their roots.
    for (i, x) in [-5.0f32, 0.0, 5.0].into_iter().enumerate() {
        let swing = if i % 2 == 0 { step } else { -step };
        if flipped {
            c.line(
                (cx + x) as i32,
                (base - 6.0) as i32,
                (cx + x + swing as f32) as i32 - 1,
                (base - 11.0) as i32,
                1,
                pal::STONE_DARK,
            );
        } else {
            c.line(
                (cx + x) as i32,
                (base - 2.0) as i32,
                (cx + x) as i32 + swing,
                base as i32 + 2,
                1,
                pal::STONE_DARK,
            );
        }
    }
    if flipped {
        c.ellipse(cx, base - 2.0, 9.0, 4.5, pal::RED_SHADE);
        c.ellipse(cx, base - 4.0, 7.0, 2.0, pal::STONE_SHADE);
    } else {
        // Shell: the upper half of an ellipse, a seam and a highlight.
        for y in (base - 10.0) as i32..base as i32 {
            for x in (cx - 10.0) as i32..=(cx + 10.0) as i32 {
                let dx = (x as f32 + 0.5 - cx) / 9.5;
                let dy = (y as f32 + 0.5 - base) / 9.5;
                if dx * dx + dy * dy <= 1.0 {
                    c.set(x, y, if dy > -0.25 { pal::RED_SHADE } else { pal::RED });
                }
            }
        }
        c.line(
            cx as i32,
            (base - 9.0) as i32,
            cx as i32,
            base as i32 - 1,
            1,
            pal::RED_SHADE,
        );
        c.ellipse(cx - 4.0, base - 6.5, 2.5, 1.5, pal::RED_LIGHT);
        c.disc(cx + 10.0, base - 3.0, 3.0, pal::STONE_DARK);
        c.set(cx as i32 + 11, base as i32 - 4, pal::WHITE);
        c.line(
            cx as i32 + 11,
            base as i32 - 6,
            cx as i32 + 14,
            base as i32 - 9,
            1,
            pal::STONE_DARK,
        );
    }
    finish_cell(c, ox, oy, CELL, frame == 4);
}

fn enemy_sheets() -> Result<Vec<Asset>, StarterError> {
    type Draw = fn(&mut Canvas, i32, i32, usize);
    let enemies: [(&str, Draw); 3] = [("slime", draw_slime), ("bat", draw_bat), ("beetle", draw_beetle)];
    let mut out = Vec::new();
    for (i, (name, draw)) in enemies.into_iter().enumerate() {
        let mut sheet = Canvas::new(CELL * 6, CELL);
        for f in 0..6 {
            draw(&mut sheet, f as i32 * CELL, 0, f);
        }
        let id = format!("sprites/enemy_{name}.png");
        out.push(Asset::new(
            "sprites",
            &id,
            png(&id, &sheet, false)?,
            PIXEL_GEN,
            300 + i as u64,
            &format!("enemy {name} 6x1 cells 32"),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Pickups, 16 px cells: coin (6 frames), key, heart, chest, flag (4 frames each).

pub(crate) fn draw_coin(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    let rx = [6.0, 5.0, 3.0, 1.0, 3.0, 5.0][frame % 6];
    let (cx, cy) = (ox as f32 + 8.0, oy as f32 + 8.0);
    if rx <= 1.0 {
        c.rect(ox + 7, oy + 2, 2, 12, pal::GOLD_SHADE);
        c.rect(ox + 7, oy + 3, 1, 4, pal::GOLD_LIGHT);
    } else {
        c.ellipse(cx, cy, rx, 6.0, pal::GOLD_SHADE);
        c.ellipse(cx - 0.5, cy, rx - 1.0, 5.0, pal::GOLD);
        if rx > 3.0 {
            c.rect(ox + 7, oy + 5, 2, 6, pal::GOLD_SHADE);
        }
        c.rect((cx - rx * 0.5) as i32, oy + 4, 1, 3, pal::GOLD_LIGHT);
    }
    finish_cell(c, ox, oy, TILE, false);
}

pub(crate) fn draw_key(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    let bob = [0, -1, -1, 0][frame % 4];
    let (x, y) = (ox, oy + bob);
    c.disc(x as f32 + 5.0, y as f32 + 8.0, 3.5, pal::GOLD);
    c.disc(x as f32 + 5.0, y as f32 + 8.0, 1.2, CLEAR);
    c.rect(x + 8, y + 7, 6, 2, pal::GOLD);
    c.rect(x + 11, y + 9, 1, 2, pal::GOLD);
    c.rect(x + 13, y + 9, 1, 3, pal::GOLD);
    c.rect(x + 8, y + 8, 6, 1, pal::GOLD_SHADE);
    let shine = [(3, 6), (8, 7), (11, 7), (13, 7)][frame % 4];
    c.set(x + shine.0, y + shine.1, pal::GOLD_LIGHT);
    finish_cell(c, ox, oy, TILE, false);
}

pub(crate) fn draw_heart(c: &mut Canvas, ox: i32, oy: i32, frame: usize, fill: Rgba, shade: Rgba) {
    let s = [1.0, 1.12, 1.0, 0.92][frame % 4];
    let (cx, cy) = (ox as f32 + 8.0, oy as f32 + 7.0);
    let r = 3.2 * s;
    c.disc(cx - r * 0.85, cy - r * 0.3, r, fill);
    c.disc(cx + r * 0.85, cy - r * 0.3, r, fill);
    c.triangle((cx - r * 1.85, cy), (cx + r * 1.85, cy), (cx, cy + r * 2.0), fill);
    c.triangle(
        (cx + 0.5, cy + 0.5),
        (cx + r * 1.8, cy - 0.2),
        (cx, cy + r * 1.95),
        shade,
    );
    if fill != shade {
        c.rect((cx - r * 1.2) as i32, (cy - r * 0.7) as i32, 2, 1, pal::RED_LIGHT);
    }
    finish_cell(c, ox, oy, TILE, false);
}

fn draw_chest(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    let open = frame.min(3);
    c.rect(ox + 2, oy + 8, 12, 7, pal::WOOD);
    c.rect(ox + 2, oy + 13, 12, 2, pal::WOOD_SHADE);
    c.rect(ox + 2, oy + 8, 1, 7, pal::GOLD_SHADE);
    c.rect(ox + 13, oy + 8, 1, 7, pal::GOLD_SHADE);
    if open == 0 {
        c.rect(ox + 2, oy + 4, 12, 4, pal::WOOD_LIGHT);
        c.rect(ox + 2, oy + 7, 12, 1, pal::WOOD_SHADE);
        c.rect(ox + 7, oy + 6, 2, 3, pal::GOLD);
    } else {
        let lift = [0, 1, 3, 3][open];
        c.rect(ox + 3, oy + 8, 10, 2, pal::DIRT_DARK);
        if open >= 2 {
            c.rect(ox + 5, oy + 8, 6, 1, pal::GOLD);
            if frame == 3 {
                c.set(ox + 6, oy + 7, pal::GOLD_LIGHT);
                c.set(ox + 9, oy + 6, pal::WHITE);
            }
        }
        c.rect(ox + 2, oy + 6 - lift, 12, 2, pal::WOOD_LIGHT);
        c.rect(ox + 2, oy + 7 - lift, 12, 1, pal::WOOD_SHADE);
    }
    finish_cell(c, ox, oy, TILE, false);
}

fn draw_flag(c: &mut Canvas, ox: i32, oy: i32, frame: usize) {
    c.rect(ox + 3, oy + 1, 1, 14, pal::STONE_LIGHT);
    c.rect(ox + 2, oy + 14, 3, 1, pal::STONE_SHADE);
    c.set(ox + 3, oy, pal::GOLD);
    let wave = [0, 1, 1, 0];
    for col in 0..9 {
        let dy = wave[(col / 2 + 4 - frame % 4) % 4];
        let h = 6 - col / 3;
        let shade = if wave[(col / 2 + 5 - frame % 4) % 4] > dy {
            pal::RED_SHADE
        } else {
            pal::RED
        };
        c.rect(
            ox + 4 + col as i32,
            oy + 2 + dy + (6 - h as i32) / 2,
            1,
            h as i32,
            shade,
        );
    }
    finish_cell(c, ox, oy, TILE, false);
}

fn pickup_sheet() -> Result<Vec<Asset>, StarterError> {
    let mut out = Vec::new();
    let rows: [(&str, usize); 5] = [("coin", 6), ("key", 4), ("heart", 4), ("chest", 4), ("flag", 4)];
    for (i, (name, frames)) in rows.into_iter().enumerate() {
        let mut sheet = Canvas::new(TILE * frames as i32, TILE);
        for f in 0..frames {
            let ox = f as i32 * TILE;
            match name {
                "coin" => draw_coin(&mut sheet, ox, 0, f),
                "key" => draw_key(&mut sheet, ox, 0, f),
                "heart" => draw_heart(&mut sheet, ox, 0, f, pal::RED, pal::RED_SHADE),
                "chest" => draw_chest(&mut sheet, ox, 0, f),
                _ => draw_flag(&mut sheet, ox, 0, f),
            }
        }
        let id = format!("sprites/pickup_{name}.png");
        out.push(Asset::new(
            "sprites",
            &id,
            png(&id, &sheet, false)?,
            PIXEL_GEN,
            400 + i as u64,
            &format!("pickup {name} {frames}x1 cells 16"),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Terrain tiles: one 16-column tileset image.

/// The 47 reduced Blob47 masks in ascending order (`docs/formats/autotile-ron.md`).
pub(crate) fn blob47_masks() -> Vec<u8> {
    (0u16..256)
        .map(|m| m as u8)
        .filter(|&m| {
            let edge = |b: u8| m & b != 0;
            let corner_ok = |c: u8, a: u8, b: u8| !edge(c) || (edge(a) && edge(b));
            corner_ok(2, 1, 4) && corner_ok(8, 4, 16) && corner_ok(32, 16, 64) && corner_ok(128, 64, 1)
        })
        .collect()
}

const N: u8 = 1;
const NE: u8 = 2;
const E: u8 = 4;
const SE: u8 = 8;
const S: u8 = 16;
const SW: u8 = 32;
const W: u8 = 64;
const NW: u8 = 128;

/// Ground fill: dirt with darker flecks and a few pebbles, the same in every tile so neighbours
/// meet without seams.
fn dirt_texel(x: i32, y: i32) -> Rgba {
    let h = hash2(x, y, 0xd17);
    let pebble = hash2(x / 3, y / 3, 0x9eb);
    if pebble.is_multiple_of(23) && (x % 3 != 2) && (y % 3 != 2) {
        return if (x % 3 + y % 3) == 0 {
            pal::STONE_LIGHT
        } else {
            pal::STONE
        };
    }
    match h % 11 {
        0 | 1 => pal::DIRT_SHADE,
        2 if y % 2 == 0 => pal::DIRT_DARK,
        _ => pal::DIRT,
    }
}

/// The grass-and-dirt tile for one reduced neighbour mask.
fn blob_tile(c: &mut Canvas, ox: i32, oy: i32, m: u8, flowers: u32) {
    let open = |b: u8| m & b == 0;
    for y in 0..TILE {
        for x in 0..TILE {
            let mut col = dirt_texel(x, y);
            if open(S) && y >= TILE - 2 {
                col = if y == TILE - 1 {
                    pal::DIRT_DARK
                } else {
                    pal::DIRT_SHADE
                };
            }
            if open(W) && x < 2 {
                col = if x == 0 { pal::DIRT_DARK } else { pal::DIRT_SHADE };
            }
            if open(E) && x >= TILE - 2 {
                col = if x == TILE - 1 {
                    pal::DIRT_DARK
                } else {
                    pal::DIRT_SHADE
                };
            }
            if open(N) {
                let depth = 4 + (hash2(x, 0, 0x6a5) % 2) as i32 + i32::from(x % 5 == 2);
                if y == 0 {
                    col = pal::LEAF_DARK;
                } else if y == 1 {
                    col = pal::GRASS_LIGHT;
                } else if y < depth {
                    col = if hash2(x, y, 0x77).is_multiple_of(7) {
                        pal::GRASS_LIGHT
                    } else {
                        pal::GRASS
                    };
                } else if y == depth {
                    col = pal::GRASS_SHADE;
                }
                if (open(W) && x == 0 || open(E) && x == TILE - 1) && y > 0 && y <= depth {
                    col = pal::LEAF_DARK;
                }
            }
            // Inner corners: both edges solid, the diagonal open.
            let inner = [
                (N | W, NW, 0, 0),
                (N | E, NE, TILE - 1, 0),
                (S | W, SW, 0, TILE - 1),
                (S | E, SE, TILE - 1, TILE - 1),
            ];
            for (edges, diag, cx, cy) in inner {
                if m & edges == edges && open(diag) {
                    let d = (x - cx).abs() + (y - cy).abs();
                    if cy == 0 && d <= 1 {
                        col = if d == 0 { pal::LEAF_DARK } else { pal::GRASS_SHADE };
                    } else if d <= 1 {
                        col = pal::DIRT_DARK;
                    }
                }
            }
            // Rounded outer corners.
            let round = [
                (N | W, 0, 0),
                (N | E, TILE - 1, 0),
                (S | W, 0, TILE - 1),
                (S | E, TILE - 1, TILE - 1),
            ];
            if round
                .iter()
                .any(|&(edges, cx, cy)| m & edges == 0 && x == cx && y == cy)
            {
                col = CLEAR;
            }
            c.set(ox + x, oy + y, col);
        }
    }
    // Flower variants on fully surrounded tiles.
    for k in 0..flowers {
        let h = hash2(k as i32, flowers as i32, 0xf10);
        let (fx, fy) = (2 + (h % 12) as i32, 3 + ((h >> 8) % 10) as i32);
        let petal = if k % 2 == 0 {
            pal::GOLD_LIGHT
        } else {
            pal::STONE_LIGHT
        };
        c.set(ox + fx, oy + fy, petal);
        c.set(ox + fx + 1, oy + fy, pal::DIRT_DARK);
    }
}

/// The stone floor-and-wall tile for one Edge16 mask (N 1, E 2, S 4, W 8).
fn edge_tile(c: &mut Canvas, ox: i32, oy: i32, m: u8) {
    let open = |b: u8| m & b == 0;
    for y in 0..TILE {
        for x in 0..TILE {
            let row = y / 4;
            let joint = (x + if row % 2 == 0 { 0 } else { 4 }) % 8 == 0;
            let mut col = if y % 4 == 3 || joint {
                pal::STONE_SHADE
            } else if y % 4 == 0 {
                pal::STONE_LIGHT
            } else if hash2(x, y, 0x5701).is_multiple_of(9) {
                pal::STONE_SHADE
            } else {
                pal::STONE
            };
            if open(4) && y >= TILE - 4 {
                col = if y == TILE - 1 { pal::INK } else { pal::STONE_DARK };
            }
            if open(8) && x < 2 {
                col = if x == 0 { pal::INK } else { pal::STONE_SHADE };
            }
            if open(2) && x >= TILE - 2 {
                col = if x == TILE - 1 { pal::INK } else { pal::STONE_SHADE };
            }
            if open(1) && y < 3 {
                col = if y == 0 { pal::INK } else { pal::STONE_LIGHT };
            }
            c.set(ox + x, oy + y, col);
        }
    }
}

/// One-way platforms (left, middle, right, single), spikes, lava and water (two frames each).
fn hazard_tile(c: &mut Canvas, ox: i32, oy: i32, kind: usize) {
    match kind {
        0..=3 => {
            let (left, right) = (kind == 0 || kind == 3, kind == 2 || kind == 3);
            c.rect(ox, oy, TILE, 5, pal::WOOD);
            c.rect(ox, oy, TILE, 1, pal::WOOD_LIGHT);
            c.rect(ox, oy + 4, TILE, 1, pal::WOOD_SHADE);
            c.rect(ox + 5, oy + 1, 1, 3, pal::WOOD_SHADE);
            c.rect(ox + 12, oy + 1, 1, 3, pal::WOOD_SHADE);
            if left {
                c.rect(ox + 2, oy + 5, 2, 4, pal::WOOD_SHADE);
                c.rect(ox, oy, 1, 5, CLEAR);
            }
            if right {
                c.rect(ox + TILE - 4, oy + 5, 2, 4, pal::WOOD_SHADE);
                c.rect(ox + TILE - 1, oy, 1, 5, CLEAR);
            }
            c.outline_region(ox, oy, TILE, TILE, pal::INK);
        }
        4 => {
            for i in 0..4 {
                let x = ox as f32 + i as f32 * 4.0;
                c.triangle(
                    (x, oy as f32 + 16.0),
                    (x + 4.0, oy as f32 + 16.0),
                    (x + 2.0, oy as f32 + 7.0),
                    pal::STONE_LIGHT,
                );
                c.triangle(
                    (x + 2.0, oy as f32 + 16.0),
                    (x + 4.0, oy as f32 + 16.0),
                    (x + 2.0, oy as f32 + 7.0),
                    pal::STONE_SHADE,
                );
            }
            c.outline_region(ox, oy, TILE, TILE, pal::INK);
        }
        _ => {
            let lava = kind <= 6;
            let frame = (kind - 5) % 2;
            let (base, light, shade) = if lava {
                (pal::LAVA, pal::LAVA_LIGHT, pal::LAVA_SHADE)
            } else {
                (pal::WATER, pal::WATER_LIGHT, pal::WATER_SHADE)
            };
            for y in 0..TILE {
                for x in 0..TILE {
                    let crest = 3 + ((x / 4 + frame as i32) % 2);
                    let col = if y < crest - 1 {
                        CLEAR
                    } else if y < crest + 1 || hash2(x + frame as i32 * 7, y, 0x1a7a).is_multiple_of(13) {
                        light
                    } else if y > 11 {
                        shade
                    } else {
                        base
                    };
                    let col = if !lava && col[3] != 0 {
                        [col[0], col[1], col[2], 210]
                    } else {
                        col
                    };
                    c.set(ox + x, oy + y, col);
                }
            }
        }
    }
}

/// Tileset ids: Blob47 `0..=46`, flower and pebble variants `47..=48`, Edge16 `64..=79`,
/// platforms and hazards `80..=88`.
const TILES_PER_ROW: i32 = 16;
const EDGE16_FIRST: u32 = 64;
const HAZARD_FIRST: u32 = 80;

fn tile_origin(id: u32) -> (i32, i32) {
    (
        (id as i32 % TILES_PER_ROW) * TILE,
        (id as i32 / TILES_PER_ROW) * TILE,
    )
}

fn terrain_tiles() -> Result<Vec<Asset>, StarterError> {
    let mut c = Canvas::new(TILE * TILES_PER_ROW, TILE * 6);
    for (i, m) in blob47_masks().into_iter().enumerate() {
        let (x, y) = tile_origin(i as u32);
        blob_tile(&mut c, x, y, m, 0);
    }
    let (x, y) = tile_origin(47);
    blob_tile(&mut c, x, y, 255, 5);
    let (x, y) = tile_origin(48);
    blob_tile(&mut c, x, y, 255, 2);
    for m in 0..16u32 {
        let (x, y) = tile_origin(EDGE16_FIRST + m);
        edge_tile(&mut c, x, y, m as u8);
    }
    for k in 0..9u32 {
        let (x, y) = tile_origin(HAZARD_FIRST + k);
        hazard_tile(&mut c, x, y, k as usize);
    }
    let id = "tiles/terrain.png";
    Ok(vec![Asset::new(
        "tiles",
        id,
        png(id, &c, false)?,
        PIXEL_GEN,
        500,
        "terrain tileset 16x6 tiles 16: blob47 0-46, variants 47-48, edge16 64-79, platforms+hazards 80-88",
    )])
}

fn autotile_ron() -> String {
    let blob: Vec<String> = (0..47).map(|i| i.to_string()).collect();
    let edge: Vec<String> = (EDGE16_FIRST..EDGE16_FIRST + 16).map(|i| i.to_string()).collect();
    format!(
        "// Terrain rules for tiles/terrain.png (docs/formats/autotile-ron.md v2). Tile ids are\n\
         // positions in the tileset, 16 per row from the top left.\n\
         (\n    version: 2,\n    tileset: \"terrain\",\n    seed: 7,\n    border: Same,\n    terrains: [\n        (\n\
         \x20           // Grass over dirt: tile i is drawn for the i-th reduced neighbour mask.\n\
         \x20           name: \"grass\",\n            layout: Blob47([{}]),\n\
         \x20           // The fully surrounded tile sometimes shows flowers or pebbles.\n\
         \x20           variants: {{\n                46: [(tile: 46, weight: 8), (tile: 47, weight: 1), (tile: 48, weight: 1)],\n            }},\n        ),\n        (\n\
         \x20           // Stone floor-and-wall: index = N 1 + E 2 + S 4 + W 8.\n\
         \x20           name: \"stone\",\n            layout: Edge16([{}]),\n        ),\n    ],\n)\n",
        blob.join(", "),
        edge.join(", ")
    )
}

// ---------------------------------------------------------------------------------------------
// Parallax backgrounds, 320x180, tiling left to right.

pub(crate) const PARALLAX_W: i32 = 320;
pub(crate) const PARALLAX_H: i32 = 180;

/// A periodic height in `[0, 1]` across the layer width: value noise over `cells` columns.
fn ridge(x: i32, cells: i32, seed: u32) -> f32 {
    let u = x as f32 / PARALLAX_W as f32;
    0.65 * value(u, 0.3, cells, 1, seed) + 0.35 * value(u, 0.7, cells * 3, 1, seed ^ 0x55)
}

fn parallax(layer: usize) -> Canvas {
    let mut c = Canvas::new(PARALLAX_W, PARALLAX_H);
    match layer {
        0 => {
            // Far: sky gradient, a sun, soft clouds and pale mountains.
            let top = [0x6f, 0xb4, 0xe6, 255];
            let low = [0xd8, 0xee, 0xf4, 255];
            for y in 0..PARALLAX_H {
                for x in 0..PARALLAX_W {
                    let t = y as f32 / (PARALLAX_H as f32 * 0.8);
                    let steps = 6.0;
                    let q = ((t * steps) + bayer(x, y) - 0.5).floor().clamp(0.0, steps) / steps;
                    c.set(x, y, blend(top, low, q));
                }
            }
            c.disc(250.0, 38.0, 13.0, [0xff, 0xf3, 0xc4, 255]);
            c.disc(250.0, 38.0, 10.0, [0xff, 0xfb, 0xe6, 255]);
            for (cx, cy, w) in [
                (40.0, 30.0, 22.0),
                (130.0, 52.0, 30.0),
                (200.0, 24.0, 18.0),
                (300.0, 60.0, 24.0),
            ] {
                for k in 0..3 {
                    let kx = cx + (k as f32 - 1.0) * w * 0.6;
                    c.ellipse(
                        kx,
                        cy - if k == 1 { 4.0 } else { 0.0 },
                        w * 0.5,
                        6.0,
                        [0xf6, 0xfb, 0xfd, 255],
                    );
                }
                c.ellipse(cx, cy + 3.0, w * 1.1, 3.0, [0xe0, 0xef, 0xf6, 255]);
            }
            for x in 0..PARALLAX_W {
                let peak = 70.0 + ridge(x, 5, 11) * 60.0;
                for y in peak.floor() as i32..PARALLAX_H {
                    let snow = (y as f32) < peak + 5.0 && peak < 92.0;
                    c.set(
                        x,
                        y,
                        if snow {
                            [0xee, 0xf2, 0xfa, 255]
                        } else {
                            [0x9a, 0xb4, 0xd8, 255]
                        },
                    );
                }
            }
            for x in 0..PARALLAX_W {
                let peak = 110.0 + ridge(x, 7, 23) * 40.0;
                for y in peak.floor() as i32..PARALLAX_H {
                    c.set(x, y, [0x7c, 0x9c, 0xc8, 255]);
                }
            }
        }
        1 => {
            // Mid: rolling hills with a lighter rim and a dither band.
            for x in 0..PARALLAX_W {
                let top = 100.0 + ridge(x, 4, 37) * 45.0;
                for y in top.floor() as i32..PARALLAX_H {
                    let d = y as f32 - top;
                    let col = if d < 2.0 {
                        [0x8c, 0xc8, 0x78, 255]
                    } else if d < 10.0 && bayer(x, y) < (10.0 - d) / 10.0 {
                        [0x6a, 0xb0, 0x64, 255]
                    } else {
                        [0x4e, 0x94, 0x5a, 255]
                    };
                    c.set(x, y, col);
                }
            }
        }
        _ => {
            // Near: a band of round trees and bushes with trunks.
            for k in 0..10 {
                let h = hash2(k, 3, 0x7ee);
                let cx = k as f32 * 32.0 + 8.0 + (h % 16) as f32;
                let r = 12.0 + (h >> 8) as f32 % 8.0;
                let cy = 132.0 - r * 0.6 + ((h >> 16) % 10) as f32;
                c.rect(
                    cx as i32 - 2,
                    cy as i32,
                    4,
                    PARALLAX_H - cy as i32,
                    pal::WOOD_SHADE,
                );
                for dx in [-PARALLAX_W, 0, PARALLAX_W] {
                    c.disc(cx + dx as f32, cy, r, pal::LEAF_DARK);
                    c.disc(cx + dx as f32 - r * 0.3, cy - r * 0.3, r * 0.6, pal::GRASS_SHADE);
                }
            }
            for x in 0..PARALLAX_W {
                let top = 150.0 + ridge(x, 10, 51) * 12.0;
                for y in top.floor() as i32..PARALLAX_H {
                    c.set(
                        x,
                        y,
                        if (y as f32) < top + 2.0 {
                            pal::GRASS_SHADE
                        } else {
                            pal::LEAF_DARK
                        },
                    );
                }
            }
            c.outline_region(0, 0, PARALLAX_W, PARALLAX_H, [0x18, 0x30, 0x22, 255]);
        }
    }
    c
}

fn parallax_layers() -> Result<Vec<Asset>, StarterError> {
    let mut out = Vec::new();
    for (i, name) in ["far", "mid", "near"].into_iter().enumerate() {
        let id = format!("backgrounds/parallax_{name}.png");
        let c = parallax(i);
        out.push(Asset::new(
            "backgrounds",
            &id,
            png(&id, &c, i == 0)?,
            PIXEL_GEN,
            600 + i as u64,
            &format!("parallax {name} 320x180"),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Props: small (16 px) and tall (16x32) set pieces.

fn draw_prop(c: &mut Canvas, ox: i32, oy: i32, kind: usize) {
    let (x, y) = (ox as f32, oy as f32);
    match kind {
        0 => {
            // Bush.
            c.disc(x + 5.0, y + 11.0, 4.5, pal::GRASS_SHADE);
            c.disc(x + 11.0, y + 11.0, 4.5, pal::GRASS_SHADE);
            c.disc(x + 8.0, y + 8.5, 5.0, pal::GRASS);
            c.rect(ox + 1, oy + 13, 14, 3, pal::GRASS_SHADE);
            c.set(ox + 6, oy + 6, pal::GRASS_LIGHT);
            c.set(ox + 7, oy + 5, pal::GRASS_LIGHT);
        }
        1 => {
            // Rock.
            c.ellipse(x + 8.0, y + 12.0, 6.5, 4.5, pal::STONE_SHADE);
            c.ellipse(x + 7.0, y + 11.0, 5.0, 3.5, pal::STONE);
            c.rect(ox + 5, oy + 9, 3, 1, pal::STONE_LIGHT);
            c.rect(ox + 2, oy + 15, 12, 1, pal::STONE_DARK);
        }
        2 => {
            // Sign post with an arrow.
            c.rect(ox + 7, oy + 8, 2, 8, pal::WOOD_SHADE);
            c.rect(ox + 2, oy + 3, 12, 6, pal::WOOD);
            c.rect(ox + 2, oy + 8, 12, 1, pal::WOOD_SHADE);
            c.line(ox + 5, oy + 6, ox + 10, oy + 6, 1, pal::DIRT_DARK);
            c.set(ox + 9, oy + 5, pal::DIRT_DARK);
            c.set(ox + 9, oy + 7, pal::DIRT_DARK);
        }
        3 => {
            // Crate.
            c.rect(ox + 1, oy + 2, 14, 14, pal::WOOD);
            c.rect(ox + 1, oy + 2, 14, 2, pal::WOOD_LIGHT);
            c.rect(ox + 1, oy + 14, 14, 2, pal::WOOD_SHADE);
            c.line(ox + 3, oy + 4, ox + 12, oy + 13, 1, pal::WOOD_SHADE);
            c.line(ox + 12, oy + 4, ox + 3, oy + 13, 1, pal::WOOD_SHADE);
        }
        4 => {
            // Barrel.
            c.ellipse(x + 8.0, y + 9.0, 6.0, 7.0, pal::WOOD);
            c.rect(ox + 2, oy + 5, 12, 1, pal::STONE_SHADE);
            c.rect(ox + 2, oy + 12, 12, 1, pal::STONE_SHADE);
            c.rect(ox + 4, oy + 3, 1, 12, pal::WOOD_LIGHT);
            c.rect(ox + 11, oy + 3, 2, 12, pal::WOOD_SHADE);
        }
        5 => {
            // Mushroom.
            c.rect(ox + 6, oy + 9, 4, 7, pal::WHITE);
            c.rect(ox + 9, oy + 9, 1, 7, pal::STONE_LIGHT);
            c.ellipse(x + 8.0, y + 8.0, 7.0, 4.5, pal::RED);
            c.rect(ox + 1, oy + 8, 14, 2, pal::RED_SHADE);
            c.set(ox + 5, oy + 5, pal::WHITE);
            c.set(ox + 10, oy + 6, pal::WHITE);
            c.set(ox + 8, oy + 4, pal::WHITE);
        }
        6 => {
            // Grass tuft.
            for (i, h) in [5, 8, 6, 9, 4].into_iter().enumerate() {
                let bx = ox + 3 + i as i32 * 2;
                c.line(
                    bx,
                    oy + 15,
                    bx + (i as i32 % 2),
                    oy + 15 - h,
                    1,
                    if i % 2 == 0 { pal::GRASS } else { pal::GRASS_SHADE },
                );
            }
        }
        _ => {
            // Torch.
            c.rect(ox + 7, oy + 7, 2, 9, pal::WOOD_SHADE);
            c.rect(ox + 6, oy + 6, 4, 2, pal::STONE_SHADE);
            c.disc(x + 8.0, y + 4.0, 2.8, pal::LAVA);
            c.disc(x + 8.0, y + 4.5, 1.5, pal::LAVA_LIGHT);
        }
    }
    finish_cell(c, ox, oy, TILE, false);
}

fn draw_tall_prop(c: &mut Canvas, ox: i32, oy: i32, kind: usize) {
    match kind {
        0 | 1 => {
            // Door, closed and open.
            c.rect(ox + 1, oy + 4, 14, 28, pal::STONE_SHADE);
            c.rect(ox + 1, oy + 4, 14, 2, pal::STONE_LIGHT);
            if kind == 0 {
                c.rect(ox + 3, oy + 7, 10, 25, pal::WOOD);
                c.rect(ox + 7, oy + 7, 1, 25, pal::WOOD_SHADE);
                c.rect(ox + 3, oy + 12, 10, 1, pal::WOOD_SHADE);
                c.rect(ox + 3, oy + 24, 10, 1, pal::WOOD_SHADE);
                c.rect(ox + 10, oy + 19, 2, 2, pal::GOLD);
            } else {
                c.rect(ox + 3, oy + 7, 10, 25, pal::INK);
                c.rect(ox + 3, oy + 7, 3, 25, pal::WOOD_SHADE);
            }
        }
        _ => {
            // Checkpoint lamp post, unlit and lit.
            let lit = kind == 3;
            c.rect(ox + 7, oy + 10, 2, 21, pal::STONE_SHADE);
            c.rect(ox + 5, oy + 30, 6, 2, pal::STONE_DARK);
            c.rect(ox + 4, oy + 3, 8, 8, pal::STONE_DARK);
            c.rect(
                ox + 5,
                oy + 4,
                6,
                6,
                if lit { pal::GOLD_LIGHT } else { pal::STONE },
            );
            if lit {
                c.rect(ox + 6, oy + 5, 3, 3, pal::WHITE);
            }
            c.rect(ox + 3, oy + 2, 10, 1, pal::STONE_DARK);
        }
    }
    c.outline_region(ox, oy, TILE, CELL, pal::INK);
}

fn props() -> Result<Vec<Asset>, StarterError> {
    let mut small = Canvas::new(TILE * 8, TILE);
    for k in 0..8 {
        draw_prop(&mut small, k * TILE, 0, k as usize);
    }
    let mut tall = Canvas::new(TILE * 4, CELL);
    for k in 0..4 {
        draw_tall_prop(&mut tall, k * TILE, 0, k as usize);
    }
    Ok(vec![
        Asset::new(
            "props",
            "props/props_small.png",
            png("props/props_small.png", &small, false)?,
            PIXEL_GEN,
            700,
            "props 8x1 cells 16",
        ),
        Asset::new(
            "props",
            "props/props_tall.png",
            png("props/props_tall.png", &tall, false)?,
            PIXEL_GEN,
            701,
            "tall props 4x1 cells 16x32",
        ),
    ])
}

// ---------------------------------------------------------------------------------------------
// UI: HUD icons, screen frames and the font. Shared with the project templates.

/// The HUD icon strip: heart full, half, empty, coin, key, timer (16 px each).
pub(crate) fn hud_icons() -> Canvas {
    let mut c = Canvas::new(TILE * 6, TILE);
    draw_heart(&mut c, 0, 0, 0, pal::RED, pal::RED_SHADE);
    draw_heart(&mut c, TILE, 0, 0, pal::RED, pal::RED_SHADE);
    c.map_region(TILE + 8, 0, 8, TILE, &|p| {
        if p == pal::INK { p } else { pal::STONE_DARK }
    });
    draw_heart(&mut c, TILE * 2, 0, 0, pal::STONE_DARK, pal::STONE_DARK);
    draw_coin(&mut c, TILE * 3, 0, 0);
    draw_key(&mut c, TILE * 4, 0, 0);
    let (ox, oy) = (TILE * 5, 0);
    c.disc(ox as f32 + 8.0, oy as f32 + 9.0, 6.0, pal::WHITE);
    c.rect(ox + 6, oy + 1, 4, 2, pal::STONE);
    c.line(ox + 8, oy + 9, ox + 8, oy + 5, 1, pal::INK);
    c.line(ox + 8, oy + 9, ox + 11, oy + 9, 1, pal::RED);
    for (dx, dy) in [(0, -5), (5, 0), (0, 5), (-5, 0)] {
        c.set(ox + 8 + dx, oy + 9 + dy, pal::STONE_SHADE);
    }
    c.outline_region(ox, oy, TILE, TILE, pal::INK);
    c
}

/// Side of the screen frame images; their 9-slice borders are [`FRAME_BORDER`].
pub(crate) const FRAME_SIZE: i32 = 48;
/// The 9-slice border of the frames, in pixels.
pub(crate) const FRAME_BORDER: i32 = 8;

/// A screen frame: dark panel, a two-tone rim in `rim` colours and corner studs.
pub(crate) fn frame(rim: Rgba, rim_light: Rgba, rim_shade: Rgba) -> Canvas {
    let s = FRAME_SIZE;
    let mut c = Canvas::new(s, s);
    c.rect(0, 0, s, s, pal::INK);
    c.rect(1, 1, s - 2, s - 2, rim_shade);
    c.rect(1, 1, s - 3, s - 3, rim);
    c.rect(2, 2, s - 5, 1, rim_light);
    c.rect(2, 2, 1, s - 5, rim_light);
    c.rect(5, 5, s - 10, s - 10, pal::INK);
    c.rect(6, 6, s - 12, s - 12, [0x2a, 0x28, 0x40, 240]);
    for (x, y) in [(2, 2), (s - 5, 2), (2, s - 5), (s - 5, s - 5)] {
        c.rect(x, y, 3, 3, pal::GOLD);
        c.set(x, y, pal::GOLD_LIGHT);
    }
    c
}

/// The three screen frames by name.
pub(crate) fn frames() -> [(&'static str, Canvas); 3] {
    [
        ("pause", frame(pal::BLUE, pal::BLUE_LIGHT, pal::BLUE_SHADE)),
        ("win", frame(pal::GOLD, pal::GOLD_LIGHT, pal::GOLD_SHADE)),
        ("lose", frame(pal::RED, pal::RED_LIGHT, pal::RED_SHADE)),
    ]
}

fn ui() -> Result<Vec<Asset>, StarterError> {
    let mut out = vec![Asset::new(
        "ui",
        "ui/hud_icons.png",
        png("ui/hud_icons.png", &hud_icons(), false)?,
        PIXEL_GEN,
        800,
        "hud icons 6x1 cells 16",
    )];
    for (i, (name, c)) in frames().into_iter().enumerate() {
        let id = format!("ui/frame_{name}.png");
        out.push(Asset::new(
            "ui",
            &id,
            png(&id, &c, false)?,
            PIXEL_GEN,
            810 + i as u64,
            &format!("frame {name} 48 border 8"),
        ));
    }
    out.push(Asset::new(
        "fonts",
        "fonts/regia_pixel.ttf",
        fontgen::build_font(),
        FONT_GEN,
        0,
        "regia pixel 5x7 ascii",
    ));
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Atlases.

struct AtlasSprite {
    name: String,
    image: String,
    pivot: (f32, f32),
    nine_slice: Option<i32>,
    grid: Option<(i32, i32)>,
    note: String,
}

fn atlas_ron(comment: &str, sprites: &[AtlasSprite]) -> String {
    let mut out = format!(
        "// {comment}\n// docs/formats/atlas-ron.md v1; images are relative to this file.\n(\n    version: 1,\n    max_size: 1024,\n    padding: 1,\n    extrude: 1,\n    trim: true,\n    sprites: [\n"
    );
    for s in sprites {
        out.push_str(&format!("        // {}\n", s.note));
        out.push_str(&format!(
            "        (name: \"{}\", image: \"{}\", pivot: ({:.1}, {:.1})",
            s.name, s.image, s.pivot.0, s.pivot.1
        ));
        if let Some(b) = s.nine_slice {
            out.push_str(&format!(", nine_slice: Some(({b}, {b}, {b}, {b}))"));
        }
        if let Some((w, h)) = s.grid {
            out.push_str(&format!(", grid: Some(({w}, {h}))"));
        }
        out.push_str("),\n");
    }
    out.push_str("    ],\n)\n");
    out
}

fn sprite(name: &str, image: &str, pivot: (f32, f32), grid: (i32, i32), note: String) -> AtlasSprite {
    AtlasSprite {
        name: name.to_owned(),
        image: image.to_owned(),
        pivot,
        nine_slice: None,
        grid: Some(grid),
        note,
    }
}

fn atlases() -> Vec<Asset> {
    let mut player_side = Vec::new();
    let mut player_8 = Vec::new();
    for (name, poses) in side_animations() {
        let n = poses.len();
        player_side.push(sprite(
            &format!("player_side_{name}"),
            &format!("player_side_{name}.png"),
            (0.5, 0.06),
            (CELL, CELL),
            format!("{name}: {n} frames, left to right, facing right"),
        ));
        player_8.push(sprite(
            &format!("player_8dir_{name}"),
            &format!("player_8dir_{name}.png"),
            (0.5, 0.06),
            (CELL, CELL),
            format!("{name}: {n} frames per row; cell = row * {n} + frame"),
        ));
    }
    let enemies = ["slime", "bat", "beetle"]
        .iter()
        .map(|e| {
            sprite(
                &format!("enemy_{e}"),
                &format!("enemy_{e}.png"),
                (0.5, 0.06),
                (CELL, CELL),
                format!("{e}: cells 0-3 move, 4 hurt, 5 defeated"),
            )
        })
        .collect::<Vec<_>>();
    let pickups = [("coin", 6), ("key", 4), ("heart", 4), ("chest", 4), ("flag", 4)]
        .iter()
        .map(|(p, n)| {
            sprite(
                &format!("pickup_{p}"),
                &format!("pickup_{p}.png"),
                (0.5, 0.0),
                (TILE, TILE),
                format!("{p}: {n} frames"),
            )
        })
        .collect::<Vec<_>>();
    let mut sprites = player_side;
    sprites.extend(player_8);
    sprites.extend(enemies);
    sprites.extend(pickups);
    let rows = DIRS.join(", ");
    let character = atlas_ron(
        &format!(
            "Characters and pickups. Player cells are 32 px with the feet two pixels above the bottom edge; 8-direction sheets have one row per facing: {rows}."
        ),
        &sprites,
    );
    let tiles = atlas_ron(
        "The terrain tileset cut into 16 px tiles named terrain_<id>; ids: grass Blob47 0-46, its variants 47-48, stone Edge16 64-79, one-way platform left/middle/right/single 80-83, spikes 84, lava 85-86, water 87-88.",
        &[sprite(
            "terrain",
            "terrain.png",
            (0.5, 0.5),
            (TILE, TILE),
            "16 tiles per row".into(),
        )],
    );
    let props = atlas_ron(
        "Props, standing on the bottom edge of their cells.",
        &[
            sprite(
                "prop",
                "props_small.png",
                (0.5, 0.0),
                (TILE, TILE),
                "bush, rock, sign, crate, barrel, mushroom, grass tuft, torch".into(),
            ),
            sprite(
                "prop_tall",
                "props_tall.png",
                (0.5, 0.0),
                (TILE, CELL),
                "door closed, door open, checkpoint unlit, checkpoint lit".into(),
            ),
        ],
    );
    let mut ui_sprites = vec![sprite(
        "hud",
        "hud_icons.png",
        (0.5, 0.5),
        (TILE, TILE),
        "heart full, heart half, heart empty, coin, key, timer".into(),
    )];
    for (name, _) in frames() {
        ui_sprites.push(AtlasSprite {
            name: format!("frame_{name}"),
            image: format!("frame_{name}.png"),
            pivot: (0.5, 0.5),
            nine_slice: Some(FRAME_BORDER),
            grid: None,
            note: format!("{name} screen panel, 9-slice"),
        });
    }
    let ui = atlas_ron(
        "HUD icons and the pause, win and lose screen frames.",
        &ui_sprites,
    );
    vec![
        Asset::new(
            "sprites",
            "sprites/sprites.atlas.ron",
            character.into_bytes(),
            DATA_GEN,
            0,
            "sprites atlas",
        ),
        Asset::new(
            "tiles",
            "tiles/terrain.atlas.ron",
            tiles.into_bytes(),
            DATA_GEN,
            0,
            "terrain atlas",
        ),
        Asset::new(
            "tiles",
            "tiles/terrain.autotile.ron",
            autotile_ron().into_bytes(),
            DATA_GEN,
            0,
            "terrain autotile",
        ),
        Asset::new(
            "props",
            "props/props.atlas.ron",
            props.into_bytes(),
            DATA_GEN,
            0,
            "props atlas",
        ),
        Asset::new("ui", "ui/ui.atlas.ron", ui.into_bytes(), DATA_GEN, 0, "ui atlas"),
    ]
}

// ---------------------------------------------------------------------------------------------
// Sound.

fn sweep(at: f32, len: f32, f0: f32, f1: f32, wave: Wave, vol: f32) -> Tone {
    Tone {
        release: len * 0.6,
        ..Tone::hit(at, len, f0, f1, wave, vol)
    }
}

fn notes(start: f32, gap: f32, len: f32, keys: &[i32], wave: Wave, vol: f32) -> Vec<Tone> {
    keys.iter()
        .enumerate()
        .map(|(i, &k)| Tone::note(start + i as f32 * gap, len, midi(k), wave, vol))
        .collect()
}

/// The sound effects by name: tones and length in seconds.
pub(crate) fn sfx(name: &str) -> (Vec<Tone>, f32) {
    match name {
        "jump" => (vec![sweep(0.0, 0.18, 280.0, 720.0, Wave::Pulse(0.25), 0.5)], 0.2),
        "land" => (
            vec![
                Tone::hit(0.0, 0.1, 900.0, 300.0, Wave::Noise, 0.45).filtered(0.25),
                Tone::hit(0.0, 0.12, 130.0, 55.0, Wave::Sine, 0.6),
            ],
            0.14,
        ),
        "coin" => (
            vec![
                Tone::note(0.0, 0.07, midi(83), Wave::Pulse(0.5), 0.35),
                Tone {
                    release: 0.2,
                    ..Tone::note(0.07, 0.22, midi(88), Wave::Pulse(0.5), 0.35)
                },
            ],
            0.3,
        ),
        "pickup" => (
            vec![
                Tone::note(0.0, 0.08, midi(76), Wave::Sine, 0.5),
                Tone {
                    release: 0.2,
                    ..Tone::note(0.08, 0.22, midi(83), Wave::Sine, 0.5)
                },
            ],
            0.32,
        ),
        "hit" => (
            vec![
                Tone::hit(0.0, 0.12, 2400.0, 800.0, Wave::Noise, 0.5).filtered(0.5),
                sweep(0.0, 0.14, 420.0, 160.0, Wave::Pulse(0.5), 0.35),
            ],
            0.16,
        ),
        "hurt" => (
            vec![sweep(0.0, 0.3, 620.0, 180.0, Wave::Pulse(0.25), 0.45).wobble(0.05)],
            0.32,
        ),
        "death" => {
            let mut t = notes(0.0, 0.12, 0.14, &[67, 64, 60, 55, 52, 48], Wave::Pulse(0.5), 0.35);
            t.push(Tone::hit(0.7, 0.3, 300.0, 80.0, Wave::Noise, 0.25).filtered(0.2));
            (t, 1.0)
        }
        "door" => (
            vec![
                sweep(0.0, 0.35, 95.0, 70.0, Wave::Saw, 0.25)
                    .wobble(0.08)
                    .filtered(0.15),
                Tone::hit(0.36, 0.12, 160.0, 60.0, Wave::Sine, 0.6),
                Tone::hit(0.36, 0.1, 700.0, 200.0, Wave::Noise, 0.3).filtered(0.3),
            ],
            0.5,
        ),
        "checkpoint" => (notes(0.0, 0.09, 0.2, &[72, 76, 79, 84], Wave::Triangle, 0.5), 0.5),
        "win" => {
            let mut t = notes(0.0, 0.12, 0.13, &[60, 64, 67], Wave::Pulse(0.25), 0.3);
            t.push(Tone {
                release: 0.5,
                ..Tone::note(0.36, 0.8, midi(72), Wave::Pulse(0.25), 0.32)
            });
            t.push(Tone {
                release: 0.5,
                ..Tone::note(0.36, 0.8, midi(64), Wave::Triangle, 0.3)
            });
            t.push(Tone {
                release: 0.5,
                ..Tone::note(0.36, 0.8, midi(48), Wave::Triangle, 0.35)
            });
            (t, 1.2)
        }
        "lose" => {
            let mut t = notes(0.0, 0.22, 0.24, &[67, 66, 65], Wave::Pulse(0.5), 0.3);
            t.push(
                Tone {
                    release: 0.4,
                    ..Tone::note(0.66, 0.6, midi(64), Wave::Pulse(0.5), 0.3)
                }
                .wobble(0.02),
            );
            t.push(Tone {
                release: 0.4,
                ..Tone::note(0.66, 0.6, midi(40), Wave::Triangle, 0.35)
            });
            (t, 1.3)
        }
        "ui_click" => (
            vec![Tone::hit(0.0, 0.035, 1800.0, 1200.0, Wave::Pulse(0.5), 0.3)],
            0.045,
        ),
        _ => (
            // Footstep: a short, dull thud with a little grit.
            vec![
                Tone::hit(0.0, 0.08, 1400.0, 500.0, Wave::Noise, 0.35).filtered(0.18),
                Tone::hit(0.0, 0.09, 110.0, 60.0, Wave::Sine, 0.45),
            ],
            0.12,
        ),
    }
}

/// A sound effect as WAV bytes, peak-normalized.
pub(crate) fn sfx_wav(name: &str, seed: u32) -> Vec<u8> {
    let (tones, seconds) = sfx(name);
    let mut samples = audiogen::render(&tones, seconds, seed);
    audiogen::normalize(&mut samples, 0.85);
    audiogen::wav(&samples)
}

/// The 2D sound effect names.
pub(crate) const SFX_2D: [&str; 11] = [
    "jump",
    "land",
    "coin",
    "hit",
    "hurt",
    "death",
    "door",
    "checkpoint",
    "win",
    "lose",
    "ui_click",
];

/// The music loops: "bright" (C major, 128 BPM), "calm" (A minor, 96 BPM) and "explore" (D,
/// 104 BPM, for the 3D templates).
pub(crate) fn music(name: &str) -> Vec<u8> {
    let song = match name {
        "bright" => Song {
            samples_per_step: 2_584,
            chords: &[
                Chord(60, MAJOR),
                Chord(57, MINOR),
                Chord(65, MAJOR),
                Chord(67, MAJOR),
            ],
            lead: "E5 - G5 - C6 - B5 A5 G5 - E5 - D5 - E5 - \
                   C5 - E5 - A5 - G5 E5 C5 - D5 - E5 - . - \
                   F5 - A5 - C6 - A5 - G5 F5 E5 - D5 - C5 - \
                   D5 - G5 - B5 - D6 - C6 B5 A5 G5 - - . -",
            lead_wave: Wave::Pulse(0.25),
            drums: "k.h.s.h.k.k.s.hh",
            bass: "x...x.o.x...o...",
            arp_vol: 0.05,
            pad: false,
        },
        "calm" => Song {
            samples_per_step: 3_445,
            chords: &[
                Chord(57, MINOR),
                Chord(53, MAJOR),
                Chord(60, MAJOR),
                Chord(55, MAJOR),
            ],
            lead: "A4 - - - C5 - E5 - D5 - - - C5 - B4 - \
                   A4 - - - F4 - A4 - C5 - - - . - . - \
                   G4 - - - C5 - E5 - G5 - - - E5 - D5 - \
                   B4 - - - D5 - - - . - . - . - . -",
            lead_wave: Wave::Triangle,
            drums: "k.......s.......",
            bass: "x.......o.......",
            arp_vol: 0.04,
            pad: true,
        },
        _ => Song {
            samples_per_step: 3_180,
            chords: &[
                Chord(62, SUS2),
                Chord(60, MAJOR),
                Chord(58, MAJOR),
                Chord(60, SUS2),
            ],
            lead: "D5 - - - A4 - D5 - E5 - F5 - E5 - D5 - \
                   C5 - - - G4 - C5 - D5 - E5 - D5 - C5 - \
                   Bb4 - - - F4 - Bb4 - C5 - D5 - F5 - E5 - \
                   D5 - - - - - A4 - C5 - - - . - . -",
            lead_wave: Wave::Pulse(0.5),
            drums: "k...h...s...h..h",
            bass: "x.....o.x...o...",
            arp_vol: 0.035,
            pad: true,
        },
    };
    let mut samples = audiogen::render_song(&song, 0x5eed);
    audiogen::normalize(&mut samples, 0.8);
    audiogen::wav(&samples)
}

fn sounds() -> Vec<Asset> {
    let mut out = Vec::new();
    for (i, name) in SFX_2D.into_iter().enumerate() {
        out.push(Asset::new(
            "sfx",
            &format!("sfx/{name}.wav"),
            sfx_wav(name, 900 + i as u32),
            AUDIO_GEN,
            900 + i as u64,
            &format!("sfx {name}"),
        ));
    }
    for (i, name) in ["bright", "calm"].into_iter().enumerate() {
        out.push(Asset::new(
            "music",
            &format!("music/loop_{name}.wav"),
            music(name),
            AUDIO_GEN,
            950 + i as u64,
            &format!("music loop {name}"),
        ));
    }
    out
}

fn generate_all() -> Result<Vec<Asset>, StarterError> {
    let _span = tracing::info_span!("starter_core_2d_generate").entered();
    let mut assets = player_sheets()?;
    assets.extend(enemy_sheets()?);
    assets.extend(pickup_sheet()?);
    assets.extend(terrain_tiles()?);
    assets.extend(parallax_layers()?);
    assets.extend(props()?);
    assets.extend(ui()?);
    assets.extend(atlases());
    assets.extend(sounds());
    Ok(assets)
}

fn budget() -> PackBudget {
    let mut per_class = BTreeMap::new();
    for (class, mb) in [
        ("backgrounds", 1),
        ("fonts", 1),
        ("music", 2),
        ("props", 1),
        ("sfx", 1),
        ("sprites", 1),
        ("tiles", 1),
        ("ui", 1),
    ] {
        per_class.insert(class.to_owned(), mb);
    }
    PackBudget {
        source_mb: 8,
        cooked_mb: 4,
        per_class,
    }
}

pub(crate) fn write(
    root: &Path,
    rel: &str,
    bytes: &[u8],
    summary: &mut CorePackSummary,
) -> Result<(), StarterError> {
    let path = root.join(rel);
    let io = |source| StarterError::Io {
        path: path.display().to_string(),
        source,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    std::fs::write(&path, bytes).map_err(io)?;
    summary.files += 1;
    summary.bytes += bytes.len() as u64;
    Ok(())
}

/// Generates the `core_2d` pack into `out` (normally `<repo>/starter-content/core_2d`): every
/// asset, its CC0-1.0 provenance sidecar, `pack.ron`, `licenses.ron` and `ATTRIBUTION.md`. The
/// output depends only on the tables in this module.
///
/// # Errors
///
/// [`StarterError::Io`] when a file cannot be written, [`StarterError::Corrupt`] when an
/// encoder fails.
pub fn build_core_2d_pack(out: &Path) -> Result<CorePackSummary, StarterError> {
    let assets = generate_all()?;
    let mut summary = CorePackSummary {
        assets: assets.len(),
        files: 0,
        bytes: 0,
    };
    let mut classes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut entries = Vec::new();
    for asset in &assets {
        write(out, &asset.id, &asset.bytes, &mut summary)?;
        let record = asset.provenance();
        write(
            out,
            &format!("{}{PROVENANCE_SUFFIX}", asset.id),
            to_ron(&record)?.as_bytes(),
            &mut summary,
        )?;
        classes
            .entry(asset.class.to_owned())
            .or_default()
            .push(asset.id.clone());
        entries.push(record);
    }
    for ids in classes.values_mut() {
        ids.sort();
    }
    entries.sort_by(|a, b| a.asset.cmp(&b.asset));
    let manifest = PackManifest {
        format_version: STARTER_FORMAT_VERSION,
        id: CORE_2D_PACK_ID.into(),
        version: "0.9.4".into(),
        min_engine: "0.9".into(),
        budget: budget(),
        classes,
        locales_covered: vec!["en".into()],
    };
    write(out, PACK_FILE, to_ron(&manifest)?.as_bytes(), &mut summary)?;
    let mut licenses = BTreeMap::new();
    licenses.insert(
        CC0_LICENSE.to_owned(),
        LicenseText {
            name: "Creative Commons Zero v1.0 Universal".into(),
            url: "https://creativecommons.org/publicdomain/zero/1.0/legalcode".into(),
            text: CC0_TEXT.replace("\r\n", "\n"),
        },
    );
    let mut counts = BTreeMap::new();
    counts.insert(
        CC0_LICENSE.to_owned(),
        u32::try_from(entries.len()).unwrap_or(u32::MAX),
    );
    let license_manifest = LicenseManifest {
        format_version: STARTER_FORMAT_VERSION,
        entries,
        licenses,
        summary: counts,
    };
    write(
        out,
        LICENSES_FILE,
        to_ron(&license_manifest)?.as_bytes(),
        &mut summary,
    )?;
    write(
        out,
        ATTRIBUTION_FILE,
        render_attribution(&license_manifest).as_bytes(),
        &mut summary,
    )?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob47_has_the_documented_masks() {
        let masks = blob47_masks();
        assert_eq!(masks.len(), 47);
        assert_eq!(&masks[..8], &[0, 1, 4, 5, 7, 16, 17, 20]);
        assert_eq!(*masks.last().unwrap_or(&0), 255);
    }

    #[test]
    fn every_animation_has_its_frame_count() {
        let counts: Vec<(&str, usize)> = side_animations().iter().map(|(n, p)| (*n, p.len())).collect();
        assert_eq!(
            counts,
            [
                ("idle", 4),
                ("run", 6),
                ("jump", 2),
                ("fall", 2),
                ("hurt", 2),
                ("attack", 4)
            ]
        );
    }

    #[test]
    fn music_loops_are_whole_steps() {
        for name in ["bright", "calm", "explore"] {
            let bytes = music(name);
            let data = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
            assert_eq!(data % 2, 0);
            assert!(
                data / 2 > audiogen::SAMPLE_RATE as usize * 6,
                "{name} is a real loop"
            );
        }
    }

    #[test]
    fn character_cells_keep_inside_their_cell() {
        // Every opaque pixel of each side-view frame lies inside its own 32 px cell with the
        // outline: nothing bleeds into the next frame.
        for (name, poses) in side_animations() {
            for p in &poses {
                let mut c = Canvas::new(CELL * 3, CELL);
                draw_side(&mut c, CELL, 0, p);
                for y in 0..CELL {
                    for x in (0..CELL).chain(CELL * 2..CELL * 3) {
                        assert_eq!(c.get(x, y)[3], 0, "{name} bleeds at ({x}, {y})");
                    }
                }
            }
        }
    }
}
