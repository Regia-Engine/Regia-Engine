// SPDX-License-Identifier: MIT-0
//! Bundled house and Regia Editor line icons (ADR-16630, ADR-16863).
//!
//! Every SVG file is copied unmodified from `crates/regia_editor/assets/icons/` (no dependency on
//! `regia_editor`). Icons are parsed directly from the embedded 24 × 24 SVG text into `regia_quick`
//! vector paths and circles so `currentColor` is recolored cleanly through theme tokens at any DPI
//! without redrawing any icon.
//!
//! Elliptical arc endpoint-to-center parameterization follows W3C SVG 1.1 Appendix F.6.5
//! (`docs/provenance.md`).

use lyon::math::point;
use lyon::path::PathEvent;
use regia_quick::prelude::*;

/// SPDX-style licence identifier of the owner's house icon set (ADR-16630).
pub const LICENCE_HOUSE: &str = "LicenseRef-PiercingXX-owner";

/// SPDX-style licence identifier of the Regia Editor line icons (ADR-16630).
pub const LICENCE_EDITOR: &str = "LicenseRef-Regia-Engine";

/// Every icon bundled by Regia Companion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconId {
    /// `house/arrow-left.svg`
    ArrowLeft,
    /// `house/camera.svg`
    Camera,
    /// `house/check.svg`
    Check,
    /// `house/chevron-right.svg`
    ChevronRight,
    /// `house/close.svg`
    Close,
    /// `house/download.svg`
    Download,
    /// `house/error.svg`
    Error,
    /// `house/folder.svg`
    Folder,
    /// `house/home.svg`
    Home,
    /// `house/info.svg`
    Info,
    /// `house/key.svg`
    Key,
    /// `house/lock.svg`
    Lock,
    /// `house/ok.svg`
    Ok,
    /// `house/pause.svg`
    Pause,
    /// `house/phone.svg`
    Phone,
    /// `house/refresh.svg`
    Refresh,
    /// `house/send.svg`
    Send,
    /// `house/settings.svg`
    Settings,
    /// `house/share.svg`
    Share,
    /// `house/shield.svg`
    Shield,
    /// `house/sync.svg`
    Sync,
    /// `house/trash.svg`
    Trash,
    /// `house/warn.svg`
    Warn,
    /// `house/wifi.svg`
    Wifi,
    /// `editor/import.svg`
    Import,
    /// `editor/project.svg`
    Project,
    /// `editor/scan.svg`
    Scan,
}

/// Asset and licence record for one bundled icon file (ADR-16630).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconRecord {
    /// Logical icon identifier.
    pub id: IconId,
    /// Relative path under `samples/companion_app/assets/icons/`.
    pub path: &'static str,
    /// Licence identifier (`LicenseRef-PiercingXX-owner` or `LicenseRef-Regia-Engine`).
    pub licence: &'static str,
    /// Expected lowercase hex SHA-256 of the unmodified SVG bytes.
    pub expected_sha256: &'static str,
    /// Embedded unmodified SVG text.
    pub svg: &'static str,
}

/// Complete inventory of bundled SVG icons, each with its exact SHA-256 and licence identifier.
pub const ICON_INVENTORY: &[IconRecord] = &[
    IconRecord {
        id: IconId::ArrowLeft,
        path: "house/arrow-left.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "7bfac0b4e2c281f643675f38ced8836edd8f88d05521ac7a039e6d50802f8474",
        svg: include_str!("../assets/icons/house/arrow-left.svg"),
    },
    IconRecord {
        id: IconId::Camera,
        path: "house/camera.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "8e82c7bf912d393f3762eb4f6a019f8c010812fa0c7f1428c2e0a592edd5e17a",
        svg: include_str!("../assets/icons/house/camera.svg"),
    },
    IconRecord {
        id: IconId::Check,
        path: "house/check.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "dc85a8e88b077a476375773dd635850cd4c20fec4b774c30ab12461a3b8d3872",
        svg: include_str!("../assets/icons/house/check.svg"),
    },
    IconRecord {
        id: IconId::ChevronRight,
        path: "house/chevron-right.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "40a2408c54db3729a232d1de2595201f8bb3619f57cffd7f6a5c05b2cc6a2282",
        svg: include_str!("../assets/icons/house/chevron-right.svg"),
    },
    IconRecord {
        id: IconId::Close,
        path: "house/close.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "55db80d02580014ba76d28da776ff8c09acd670b6ed4e6487eb6534ebc148a87",
        svg: include_str!("../assets/icons/house/close.svg"),
    },
    IconRecord {
        id: IconId::Download,
        path: "house/download.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "d5df81983cf7e5f21d7c3ec0556f28ca272ee744514bdf4f729d708345e2e5b3",
        svg: include_str!("../assets/icons/house/download.svg"),
    },
    IconRecord {
        id: IconId::Error,
        path: "house/error.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "e2298ee181dbf219805a99c78b4d776dc89e968dbb8f6f05df7f44b34d839486",
        svg: include_str!("../assets/icons/house/error.svg"),
    },
    IconRecord {
        id: IconId::Folder,
        path: "house/folder.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "5873c233e8b2bdd7b6ec03608e8ced9fd2391345af62140f1ede826b0ac8fde9",
        svg: include_str!("../assets/icons/house/folder.svg"),
    },
    IconRecord {
        id: IconId::Home,
        path: "house/home.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "c9733a205d26955e080b6f4e52425a9287b56c3e006095a0a9e5e8eca668bebe",
        svg: include_str!("../assets/icons/house/home.svg"),
    },
    IconRecord {
        id: IconId::Info,
        path: "house/info.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "0195abaacfe1baa14726f9521f8f07a1e16189b5d3dd37a487bf03cc12db5c9c",
        svg: include_str!("../assets/icons/house/info.svg"),
    },
    IconRecord {
        id: IconId::Key,
        path: "house/key.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "dab5402ebf4fcff1a98dd3ae2a952be5e548f82a04e80be4cb49d1af9fa7223a",
        svg: include_str!("../assets/icons/house/key.svg"),
    },
    IconRecord {
        id: IconId::Lock,
        path: "house/lock.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "d66a51ddb5dc40c14e0d6b8b6ec59f6b8d90b1788a3a601907c001db3ee52d4e",
        svg: include_str!("../assets/icons/house/lock.svg"),
    },
    IconRecord {
        id: IconId::Ok,
        path: "house/ok.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "536965492982dee6e17da9c1b46fd5d4a595951a63e00899a8a86ef1ee1287c2",
        svg: include_str!("../assets/icons/house/ok.svg"),
    },
    IconRecord {
        id: IconId::Pause,
        path: "house/pause.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "87e37e41e9e2881583999c68ec216f7ef50b12a01315f267e85b2cae9ace07dc",
        svg: include_str!("../assets/icons/house/pause.svg"),
    },
    IconRecord {
        id: IconId::Phone,
        path: "house/phone.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "10cd1f72457f0e7d0f9668ac17c4e947353885f75127a31273e9b1f88d5f6865",
        svg: include_str!("../assets/icons/house/phone.svg"),
    },
    IconRecord {
        id: IconId::Refresh,
        path: "house/refresh.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "319d5efb5eb90bbf61b042409cb99a456651dd8959103e7a91b110a3c5175eab",
        svg: include_str!("../assets/icons/house/refresh.svg"),
    },
    IconRecord {
        id: IconId::Send,
        path: "house/send.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "e161c85f296421089fe8d66d9560a62a67bf93169313fd2feae27c313867f425",
        svg: include_str!("../assets/icons/house/send.svg"),
    },
    IconRecord {
        id: IconId::Settings,
        path: "house/settings.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "9bd03c500f3a2a6fe8d13fdc8be2ca19ad1b0ad5c370596932ee3ab40eae7a64",
        svg: include_str!("../assets/icons/house/settings.svg"),
    },
    IconRecord {
        id: IconId::Share,
        path: "house/share.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "203d30be6851ad8985baad4196856d3bb8f0d6c5a7d08a463418b49c69cd00e6",
        svg: include_str!("../assets/icons/house/share.svg"),
    },
    IconRecord {
        id: IconId::Shield,
        path: "house/shield.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "c20ca301b3e0e2ab96fb0c330d1f41d95a9108a5306c63b7991bede81561fdf5",
        svg: include_str!("../assets/icons/house/shield.svg"),
    },
    IconRecord {
        id: IconId::Sync,
        path: "house/sync.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "887522e911874ace1b83376bb30ef6628e13e0ca7c0084af084f117e581ec9f1",
        svg: include_str!("../assets/icons/house/sync.svg"),
    },
    IconRecord {
        id: IconId::Trash,
        path: "house/trash.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "8adba73aa3e2d32e0672a8c921d2b0c13c48e5d6bf01461e7aa8620d68785e83",
        svg: include_str!("../assets/icons/house/trash.svg"),
    },
    IconRecord {
        id: IconId::Warn,
        path: "house/warn.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "5402db15d70dab17dfbbf895c1f2e3f4f7a9243e1a4d31b1c442f34fe3adb0e2",
        svg: include_str!("../assets/icons/house/warn.svg"),
    },
    IconRecord {
        id: IconId::Wifi,
        path: "house/wifi.svg",
        licence: LICENCE_HOUSE,
        expected_sha256: "3b8a28c209914841e4edbdac656bbd08af3ab18fbde473504c73f1b83c58bf79",
        svg: include_str!("../assets/icons/house/wifi.svg"),
    },
    IconRecord {
        id: IconId::Import,
        path: "editor/import.svg",
        licence: LICENCE_EDITOR,
        expected_sha256: "fb5a74e590c30a3a44e99d61d1b559eb7760e9e9777bab9dc831c84a08b39bcd",
        svg: include_str!("../assets/icons/editor/import.svg"),
    },
    IconRecord {
        id: IconId::Project,
        path: "editor/project.svg",
        licence: LICENCE_EDITOR,
        expected_sha256: "59f3377d356c7b1649f07807057cb2a0949c7de61b0aeaf085f709c15be2e6a2",
        svg: include_str!("../assets/icons/editor/project.svg"),
    },
    IconRecord {
        id: IconId::Scan,
        path: "editor/scan.svg",
        licence: LICENCE_EDITOR,
        expected_sha256: "546c04ae8baca21e4a59959f0c225412ee2ae39e4949d29b015ae268213f92d0",
        svg: include_str!("../assets/icons/editor/scan.svg"),
    },
];

impl IconId {
    /// Looks up the inventory record for this icon.
    #[must_use]
    pub fn record(self) -> &'static IconRecord {
        for rec in ICON_INVENTORY {
            if rec.id == self {
                return rec;
            }
        }
        &ICON_INVENTORY[0]
    }

    /// Raw unmodified SVG source.
    #[must_use]
    pub fn svg(self) -> &'static str {
        self.record().svg
    }
}

/// Draws `icon` centered at `center` with logical square size `size`, recoloring `currentColor`
/// to `color` through theme tokens.
pub fn draw_icon(draw: &Draw, icon: IconId, center: Vec2, size: f32, color: Color) {
    let svg = icon.svg();
    let scale = size / 24.0;
    let stroke_weight = (1.5 * scale).max(1.0);
    let to_world =
        |x: f32, y: f32| -> Vec2 { Vec2::new(center.x + (x - 12.0) * scale, center.y + (12.0 - y) * scale) };

    let mut rest = svg;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else {
            break;
        };
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        let trimmed = tag.trim();
        let (tag_name, attrs) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
        match tag_name {
            "path" => {
                if let Some(d) = read_attr(attrs, "d") {
                    let events = parse_svg_path_events(d, &to_world);
                    if !events.is_empty() {
                        draw.path()
                            .stroke()
                            .weight(stroke_weight)
                            .caps_round()
                            .join_round()
                            .color(color)
                            .events(events);
                    }
                }
            }
            "circle" => {
                let cx = read_attr_f32(attrs, "cx").unwrap_or(12.0);
                let cy = read_attr_f32(attrs, "cy").unwrap_or(12.0);
                let r = read_attr_f32(attrs, "r").unwrap_or(0.0);
                let filled = read_attr(attrs, "fill").is_some_and(|v| v == "currentColor");
                let c = to_world(cx, cy);
                let radius = r * scale;
                if radius > 0.0 {
                    if filled {
                        draw.ellipse().xy(c).radius(radius).color(color);
                    } else {
                        const STEPS: usize = 24;
                        let ring = (0..STEPS).map(|i| {
                            let a = (i as f32 / STEPS as f32) * std::f32::consts::TAU;
                            Vec2::new(c.x + radius * a.cos(), c.y + radius * a.sin())
                        });
                        draw.path()
                            .stroke()
                            .weight(stroke_weight)
                            .caps_round()
                            .join_round()
                            .color(color)
                            .points_closed(ring);
                    }
                }
            }
            "rect" => {
                let x = read_attr_f32(attrs, "x").unwrap_or(0.0);
                let y = read_attr_f32(attrs, "y").unwrap_or(0.0);
                let w = read_attr_f32(attrs, "width").unwrap_or(0.0);
                let h = read_attr_f32(attrs, "height").unwrap_or(0.0);
                let rx = read_attr_f32(attrs, "rx")
                    .unwrap_or(0.0)
                    .min(w * 0.5)
                    .min(h * 0.5);
                if w > 0.0 && h > 0.0 {
                    let events = rounded_rect_events(x, y, w, h, rx, &to_world);
                    draw.path()
                        .stroke()
                        .weight(stroke_weight)
                        .caps_round()
                        .join_round()
                        .color(color)
                        .events(events);
                }
            }
            _ => {}
        }
    }
}

/// Counts parsed primitives/path events for an icon SVG (used by integrity tests).
#[must_use]
pub fn icon_event_count(icon: IconId) -> usize {
    let svg = icon.svg();
    let mut total = 0usize;
    let to_world = |x: f32, y: f32| Vec2::new(x, -y);
    let mut rest = svg;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else {
            break;
        };
        let tag = rest[..gt].trim();
        rest = &rest[gt + 1..];
        if let Some(attrs) = tag.strip_prefix("path")
            && let Some(d) = read_attr(attrs, "d")
        {
            total += parse_svg_path_events(d, &to_world).len();
        } else if tag.starts_with("circle") {
            total += 1;
        } else if let Some(attrs) = tag.strip_prefix("rect") {
            let x = read_attr_f32(attrs, "x").unwrap_or(0.0);
            let y = read_attr_f32(attrs, "y").unwrap_or(0.0);
            let w = read_attr_f32(attrs, "width").unwrap_or(0.0);
            let h = read_attr_f32(attrs, "height").unwrap_or(0.0);
            let rx = read_attr_f32(attrs, "rx").unwrap_or(0.0);
            total += rounded_rect_events(x, y, w, h, rx, &to_world).len();
        }
    }
    total
}

fn read_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let mut search = attrs;
    while let Some(pos) = search.find(&needle) {
        let boundary_ok = pos == 0
            || search.as_bytes()[pos - 1].is_ascii_whitespace()
            || search.as_bytes()[pos - 1] == b'/';
        let after = &search[pos + needle.len()..];
        if boundary_ok {
            let end = after.find('"')?;
            return Some(&after[..end]);
        }
        search = after;
    }
    None
}

fn read_attr_f32(attrs: &str, name: &str) -> Option<f32> {
    read_attr(attrs, name)?.trim().parse::<f32>().ok()
}

fn rounded_rect_events(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rx: f32,
    to_world: &impl Fn(f32, f32) -> Vec2,
) -> Vec<PathEvent> {
    let r = rx.clamp(0.0, (w * 0.5).min(h * 0.5));
    let mut pts = Vec::new();
    if r <= 0.01 {
        pts.push((x, y));
        pts.push((x + w, y));
        pts.push((x + w, y + h));
        pts.push((x, y + h));
    } else {
        let steps = 4;
        let corners = [
            (x + w - r, y + r, -std::f32::consts::FRAC_PI_2, 0.0),
            (x + w - r, y + h - r, 0.0, std::f32::consts::FRAC_PI_2),
            (
                x + r,
                y + h - r,
                std::f32::consts::FRAC_PI_2,
                std::f32::consts::PI,
            ),
            (x + r, y + r, std::f32::consts::PI, 1.5 * std::f32::consts::PI),
        ];
        for (cx, cy, a0, a1) in corners {
            for s in 0..=steps {
                let t = s as f32 / steps as f32;
                let a = a0 + (a1 - a0) * t;
                pts.push((cx + r * a.cos(), cy + r * a.sin()));
            }
        }
    }
    let mut events = Vec::with_capacity(pts.len() + 2);
    if let Some(&(x0, y0)) = pts.first() {
        let first = to_lyon(to_world(x0, y0));
        events.push(PathEvent::Begin { at: first });
        let mut prev = first;
        for &(px, py) in pts.iter().skip(1) {
            let next = to_lyon(to_world(px, py));
            events.push(PathEvent::Line { from: prev, to: next });
            prev = next;
        }
        events.push(PathEvent::End {
            last: prev,
            first,
            close: true,
        });
    }
    events
}

fn to_lyon(v: Vec2) -> lyon::math::Point {
    point(v.x, v.y)
}

/// Parses the subset of W3C SVG 1.1 path data (`M/m`, `L/l`, `H/h`, `V/v`, `C/c`, `A/a`, `Z/z`)
/// used by the 24 × 24 house and editor icons into `lyon::path::PathEvent` sequences.
fn parse_svg_path_events(d: &str, to_world: &impl Fn(f32, f32) -> Vec2) -> Vec<PathEvent> {
    let mut cursor = PathCursor::new(d);
    let mut events = Vec::new();
    let mut cur = Vec2::ZERO;
    let mut start = Vec2::ZERO;
    let mut open = false;
    let mut cmd = b'\0';

    while let Some(next_cmd) = cursor.next_command(cmd) {
        cmd = next_cmd;
        match cmd {
            b'M' | b'm' => {
                if open {
                    events.push(PathEvent::End {
                        last: to_lyon(to_world(cur.x, cur.y)),
                        first: to_lyon(to_world(start.x, start.y)),
                        close: false,
                    });
                }
                let Some((x, y)) = cursor.next_pair() else {
                    break;
                };
                cur = if cmd == b'm' {
                    cur + Vec2::new(x, y)
                } else {
                    Vec2::new(x, y)
                };
                start = cur;
                events.push(PathEvent::Begin {
                    at: to_lyon(to_world(cur.x, cur.y)),
                });
                open = true;
                // Subsequent coordinate pairs after M/m are implicit L/l commands per SVG 1.1 § 8.3.2.
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let Some((x, y)) = cursor.next_pair() else {
                    break;
                };
                let prev = cur;
                cur = if cmd == b'l' {
                    cur + Vec2::new(x, y)
                } else {
                    Vec2::new(x, y)
                };
                events.push(PathEvent::Line {
                    from: to_lyon(to_world(prev.x, prev.y)),
                    to: to_lyon(to_world(cur.x, cur.y)),
                });
            }
            b'H' | b'h' => {
                let Some(x) = cursor.next_number() else {
                    break;
                };
                let prev = cur;
                cur.x = if cmd == b'h' { cur.x + x } else { x };
                events.push(PathEvent::Line {
                    from: to_lyon(to_world(prev.x, prev.y)),
                    to: to_lyon(to_world(cur.x, cur.y)),
                });
            }
            b'V' | b'v' => {
                let Some(y) = cursor.next_number() else {
                    break;
                };
                let prev = cur;
                cur.y = if cmd == b'v' { cur.y + y } else { y };
                events.push(PathEvent::Line {
                    from: to_lyon(to_world(prev.x, prev.y)),
                    to: to_lyon(to_world(cur.x, cur.y)),
                });
            }
            b'C' | b'c' => {
                let (Some((x1, y1)), Some((x2, y2)), Some((x, y))) =
                    (cursor.next_pair(), cursor.next_pair(), cursor.next_pair())
                else {
                    break;
                };
                let prev = cur;
                let (c1, c2, end) = if cmd == b'c' {
                    (
                        prev + Vec2::new(x1, y1),
                        prev + Vec2::new(x2, y2),
                        prev + Vec2::new(x, y),
                    )
                } else {
                    (Vec2::new(x1, y1), Vec2::new(x2, y2), Vec2::new(x, y))
                };
                cur = end;
                events.push(PathEvent::Cubic {
                    from: to_lyon(to_world(prev.x, prev.y)),
                    ctrl1: to_lyon(to_world(c1.x, c1.y)),
                    ctrl2: to_lyon(to_world(c2.x, c2.y)),
                    to: to_lyon(to_world(end.x, end.y)),
                });
            }
            b'A' | b'a' => {
                let (Some((rx, ry)), Some(x_rot), Some(large), Some(sweep), Some((ex, ey))) = (
                    cursor.next_pair(),
                    cursor.next_number(),
                    cursor.next_flag(),
                    cursor.next_flag(),
                    cursor.next_pair(),
                ) else {
                    break;
                };
                let prev = cur;
                let end = if cmd == b'a' {
                    prev + Vec2::new(ex, ey)
                } else {
                    Vec2::new(ex, ey)
                };
                append_arc_segments(&mut events, prev, end, rx, ry, x_rot, large, sweep, to_world);
                cur = end;
            }
            b'Z' | b'z' => {
                if open {
                    events.push(PathEvent::End {
                        last: to_lyon(to_world(cur.x, cur.y)),
                        first: to_lyon(to_world(start.x, start.y)),
                        close: true,
                    });
                    cur = start;
                    open = false;
                }
            }
            _ => break,
        }
    }

    if open {
        events.push(PathEvent::End {
            last: to_lyon(to_world(cur.x, cur.y)),
            first: to_lyon(to_world(start.x, start.y)),
            close: false,
        });
    }
    events
}

/// Converts an SVG elliptical arc into line segments using W3C SVG 1.1 Appendix F.6.5 endpoint-to-center
/// parameterization.
#[allow(clippy::too_many_arguments)]
fn append_arc_segments(
    events: &mut Vec<PathEvent>,
    p0: Vec2,
    p1: Vec2,
    rx_in: f32,
    ry_in: f32,
    x_axis_rot_deg: f32,
    large_arc: bool,
    sweep: bool,
    to_world: &impl Fn(f32, f32) -> Vec2,
) {
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if (p0 - p1).length_squared() < 1e-8 || rx < 1e-6 || ry < 1e-6 {
        events.push(PathEvent::Line {
            from: to_lyon(to_world(p0.x, p0.y)),
            to: to_lyon(to_world(p1.x, p1.y)),
        });
        return;
    }
    let phi = x_axis_rot_deg.to_radians();
    let (sin_p, cos_p) = phi.sin_cos();
    let dx = (p0.x - p1.x) * 0.5;
    let dy = (p0.y - p1.y) * 0.5;
    let x1p = cos_p * dx + sin_p * dy;
    let y1p = -sin_p * dx + cos_p * dy;

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let denom = rx2 * y1p2 + ry2 * x1p2;
    let num = (rx2 * ry2 - denom).max(0.0);
    let factor = if denom > 1e-10 { (num / denom).sqrt() } else { 0.0 };
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let cxp = sign * factor * (rx * y1p / ry);
    let cyp = sign * factor * (-ry * x1p / rx);

    let cx = cos_p * cxp - sin_p * cyp + (p0.x + p1.x) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (p0.y + p1.y) * 0.5;

    let v1 = Vec2::new((x1p - cxp) / rx, (y1p - cyp) / ry);
    let v2 = Vec2::new((-x1p - cxp) / rx, (-y1p - cyp) / ry);
    let theta1 = angle_between(Vec2::X, v1);
    let mut dtheta = angle_between(v1, v2);
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f32::consts::TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += std::f32::consts::TAU;
    }

    let steps = ((dtheta.abs() / std::f32::consts::FRAC_PI_8).ceil() as usize).clamp(4, 24);
    let mut prev = p0;
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let angle = theta1 + dtheta * t;
        let (sa, ca) = angle.sin_cos();
        let ex = rx * ca;
        let ey = ry * sa;
        let next = Vec2::new(cos_p * ex - sin_p * ey + cx, sin_p * ex + cos_p * ey + cy);
        events.push(PathEvent::Line {
            from: to_lyon(to_world(prev.x, prev.y)),
            to: to_lyon(to_world(next.x, next.y)),
        });
        prev = next;
    }
}

fn angle_between(u: Vec2, v: Vec2) -> f32 {
    let dot = u.dot(v);
    let det = u.x * v.y - u.y * v.x;
    det.atan2(dot)
}

struct PathCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PathCursor<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_sep(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn next_command(&mut self, prev: u8) -> Option<u8> {
        self.skip_sep();
        let &b = self.bytes.get(self.pos)?;
        if b.is_ascii_alphabetic() {
            self.pos += 1;
            Some(b)
        } else if prev != b'\0' && prev != b'Z' && prev != b'z' {
            Some(prev)
        } else {
            None
        }
    }

    fn next_number(&mut self) -> Option<f32> {
        self.skip_sep();
        let start = self.pos;
        if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        let mut saw_digit = false;
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            saw_digit = true;
            self.pos += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                saw_digit = true;
                self.pos += 1;
            }
        }
        if !saw_digit {
            self.pos = start;
            return None;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        text.parse::<f32>().ok()
    }

    fn next_pair(&mut self) -> Option<(f32, f32)> {
        let x = self.next_number()?;
        let y = self.next_number()?;
        Some((x, y))
    }

    fn next_flag(&mut self) -> Option<bool> {
        self.skip_sep();
        let &b = self.bytes.get(self.pos)?;
        match b {
            b'0' => {
                self.pos += 1;
                Some(false)
            }
            b'1' => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }
}
