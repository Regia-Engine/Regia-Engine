// SPDX-License-Identifier: MPL-2.0
//! The editor icon set: asset-kind and object icons drawn as vector shapes, in color families by
//! domain (2D, 3D, UI, audio, data, animation, and a neutral family in the theme's text color).
//!
//! Each icon is a short list of [`Prim`]s on a 16 × 16 grid, scaled to the rect it is painted in,
//! so it is as sharp at 300 % UI scale as at 100 % (no bitmaps). Colors are resolved per theme
//! by [`icon_color`]: the family's dark-theme color, its light partner on a light theme
//! ([`crate::icon_colors`]), the `appearance.icon_saturation` preference, then a readability
//! floor against the panel. `crate::kind_icons` maps the Outliner's kind and role icon names to
//! the set, and [`for_asset_kind`] maps the Content Browser's asset kinds.
//!
//! Agent surface: `editor.icon_set` (`book/agents/editor-icon-set.md`).

use egui::{Color32, Pos2, Rect, Shape, Stroke};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::a11y_audit::{contrast_ratio, over, relative_luminance};
use crate::icon_colors::{LIGHT_PAIRS, MIN_ICON_CONTRAST, light_variant, readable_on, saturate};
use crate::theme::ThemeTokens;
use crate::viewport_agent::Handler;

/// The preference holding the icon saturation (0 gray, 1 authored, 2 twice as vivid).
pub const SATURATION_PREF: &str = "appearance.icon_saturation";

/// The saturation range of [`SATURATION_PREF`].
pub const SATURATION_RANGE: (f64, f64) = (0.0, 2.0);

/// The side of the grid icon shapes are authored on.
pub const GRID: f32 = 16.0;

/// The color family of an icon: the domain it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconFamily {
    /// Generic and gameplay markers: drawn in the theme's text color.
    Neutral,
    /// 2D content: textures, video.
    TwoD,
    /// 3D content: meshes, lights, cameras, volumes, levels.
    ThreeD,
    /// UI layouts and widgets.
    Ui,
    /// Sounds and audio graphs.
    Audio,
    /// Data assets, tables, curves, materials and logic graphs.
    Data,
    /// Animation graphs, sequences, rigs.
    Animation,
}

impl IconFamily {
    /// Every family.
    pub const ALL: [Self; 7] = [
        Self::Neutral,
        Self::TwoD,
        Self::ThreeD,
        Self::Ui,
        Self::Audio,
        Self::Data,
        Self::Animation,
    ];

    /// The snake-case name the agent method reports.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::TwoD => "2d",
            Self::ThreeD => "3d",
            Self::Ui => "ui",
            Self::Audio => "audio",
            Self::Data => "data",
            Self::Animation => "animation",
        }
    }

    /// The dark-theme color (`None`: the theme's text color).
    #[must_use]
    pub fn dark_color(self) -> Option<Color32> {
        let index = match self {
            Self::Neutral => return None,
            Self::TwoD => 0,
            Self::ThreeD => 1,
            Self::Ui => 2,
            Self::Audio => 3,
            Self::Data => 4,
            Self::Animation => 5,
        };
        let [r, g, b] = LIGHT_PAIRS[index].0;
        Some(Color32::from_rgb(r, g, b))
    }
}

/// Where an icon is drawn: the panels follow the theme, the viewport stays dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconSurface {
    /// A panel, list, tree or tile on the theme's panel fill.
    Panel,
    /// Over the 3D or 2D viewport (always dark): the dark-theme colors are kept.
    Viewport,
}

/// One drawing primitive on the 16 × 16 grid (stroke width 1.25 grid units).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Prim {
    /// A line segment.
    Line([f32; 2], [f32; 2]),
    /// A rectangle outline (min, max).
    Rect([f32; 2], [f32; 2]),
    /// A filled rectangle (min, max).
    Fill([f32; 2], [f32; 2]),
    /// A circle outline (center, radius).
    Circle([f32; 2], f32),
    /// A filled circle (center, radius).
    Dot([f32; 2], f32),
    /// An open polyline.
    Path(&'static [[f32; 2]]),
    /// A closed outline.
    Loop(&'static [[f32; 2]]),
    /// A filled convex polygon.
    Solid(&'static [[f32; 2]]),
}

macro_rules! icon_ids {
    ($($variant:ident => $name:literal, $family:ident, $what:literal;)*) => {
        /// One icon of the set.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub enum IconId {
            $(
                #[doc = $what]
                $variant,
            )*
            /// The generic kind marker (also the fallback).
            #[default]
            Kind,
        }

        impl IconId {
            /// Every icon, in set order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)* Self::Kind];

            /// The snake-case name.
            #[must_use]
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                    Self::Kind => "kind",
                }
            }

            /// The color family.
            #[must_use]
            pub fn family(self) -> IconFamily {
                match self {
                    $(Self::$variant => IconFamily::$family,)*
                    Self::Kind => IconFamily::Neutral,
                }
            }
        }
    };
}

icon_ids! {
    Star => "star", Neutral, "A star (favorites, objectives).";
    Gear => "gear", Neutral, "A gear (generic component or settings).";
    Flag => "flag", Neutral, "A flag (goals, checkpoints).";
    Key => "key", Neutral, "A key.";
    Coin => "coin", Neutral, "A coin.";
    Pickup => "pickup", Neutral, "A pickup (an upward arrow over a base).";
    Weapon => "weapon", Neutral, "A blade.";
    Spawn => "spawn", Neutral, "A spawn point (a cross in a ring).";
    Chest => "chest", Neutral, "A chest.";
    File => "file", Neutral, "A file of an unknown kind.";
    Cube => "cube", ThreeD, "A box or mesh.";
    Prefab => "prefab", ThreeD, "A prefab (a box with a link badge).";
    Collider => "collider", ThreeD, "A collision shape (nested squares).";
    Body => "body", ThreeD, "A physics body (a ball with motion lines).";
    Terrain => "terrain", ThreeD, "Terrain (mountain ridges).";
    Light => "light", ThreeD, "A point light (a bulb).";
    Sun => "sun", ThreeD, "A directional light (a sun).";
    Spot => "spot", ThreeD, "A spot light (a cone).";
    Camera => "camera", ThreeD, "A camera.";
    Probe => "probe", ThreeD, "A reflection or light probe (rings).";
    Volume => "volume", ThreeD, "A volume (a box with corner ticks).";
    Trigger => "trigger", ThreeD, "A trigger (corner brackets).";
    Decal => "decal", ThreeD, "A decal (a sheet with a folded corner).";
    Spline => "spline", ThreeD, "A spline (a curve with end points).";
    Level => "level", ThreeD, "A level (a map grid).";
    Character => "character", ThreeD, "A character or person.";
    Vehicle => "vehicle", ThreeD, "A vehicle.";
    Door => "door", ThreeD, "A door.";
    Tree => "tree", ThreeD, "A tree or foliage.";
    Rock => "rock", ThreeD, "A rock.";
    Water => "water", ThreeD, "Water (waves).";
    Fire => "fire", ThreeD, "Fire.";
    Cloth => "cloth", ThreeD, "Cloth or a soft body (a draped sheet).";
    Vfx => "vfx", ThreeD, "A visual effect (a sparkle).";
    Texture => "texture", TwoD, "A texture or image.";
    Video => "video", TwoD, "A video (a frame with a play mark).";
    UiLayout => "ui_layout", Ui, "A UI layout (a window).";
    UiMotion => "ui_motion", Ui, "A UI animation (a window with a motion line).";
    Viewer => "viewer", Ui, "A viewer (an eye).";
    Sound => "sound", Audio, "A sound (a speaker).";
    AudioGraph => "audio_graph", Audio, "An audio graph (a speaker over nodes).";
    Table => "table", Data, "A data table.";
    Curve => "curve", Data, "A curve or curve table.";
    Graph => "graph", Data, "A logic, procedural or AI graph (linked nodes).";
    DecisionTree => "decision_tree", Data, "A behavior, state or decision tree.";
    Material => "material", Data, "A material (a shaded ball).";
    Document => "document", Data, "A data asset or dialogue (a page).";
    Anim => "anim", Animation, "An animation graph or clip (keys on a line).";
    Sequence => "sequence", Animation, "A sequence, montage or shot list (a film strip).";
    Rig => "rig", Animation, "A rig or skeleton (a bone).";
}

impl IconId {
    /// The icon called `name` ([`Self::name`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|id| id.name() == name)
    }

    /// The icon's primitives on the 16 × 16 grid.
    #[must_use]
    pub fn prims(self) -> &'static [Prim] {
        use Prim::{Circle, Dot, Fill, Line, Loop, Path, Rect, Solid};
        match self {
            Self::Kind => &[Loop(&[[8.0, 2.0], [14.0, 8.0], [8.0, 14.0], [2.0, 8.0]])],
            Self::Star => &[Loop(&[
                [8.0, 1.5],
                [9.9, 6.0],
                [14.5, 6.2],
                [10.9, 9.2],
                [12.1, 14.0],
                [8.0, 11.3],
                [3.9, 14.0],
                [5.1, 9.2],
                [1.5, 6.2],
                [6.1, 6.0],
            ])],
            Self::Gear => &[
                Circle([8.0, 8.0], 4.0),
                Dot([8.0, 8.0], 1.5),
                Line([8.0, 1.5], [8.0, 4.0]),
                Line([8.0, 12.0], [8.0, 14.5]),
                Line([1.5, 8.0], [4.0, 8.0]),
                Line([12.0, 8.0], [14.5, 8.0]),
                Line([3.4, 3.4], [5.2, 5.2]),
                Line([10.8, 10.8], [12.6, 12.6]),
                Line([3.4, 12.6], [5.2, 10.8]),
                Line([10.8, 5.2], [12.6, 3.4]),
            ],
            Self::Flag => &[
                Line([4.0, 2.0], [4.0, 14.5]),
                Solid(&[[4.0, 2.5], [13.0, 5.0], [4.0, 8.5]]),
            ],
            Self::Key => &[
                Circle([5.0, 8.0], 3.0),
                Line([8.0, 8.0], [14.5, 8.0]),
                Line([12.5, 8.0], [12.5, 11.0]),
            ],
            Self::Coin => &[Circle([8.0, 8.0], 6.0), Line([8.0, 4.5], [8.0, 11.5])],
            Self::Pickup => &[
                Line([8.0, 2.0], [8.0, 10.0]),
                Path(&[[4.5, 5.5], [8.0, 2.0], [11.5, 5.5]]),
                Line([3.0, 13.5], [13.0, 13.5]),
            ],
            Self::Weapon => &[
                Loop(&[[13.5, 2.5], [12.5, 6.0], [6.0, 12.5], [3.5, 10.0], [10.0, 3.5]]),
                Line([2.5, 13.5], [5.0, 11.0]),
            ],
            Self::Spawn => &[
                Circle([8.0, 8.0], 5.5),
                Line([8.0, 1.0], [8.0, 15.0]),
                Line([1.0, 8.0], [15.0, 8.0]),
            ],
            Self::Chest => &[
                Rect([2.0, 6.0], [14.0, 13.5]),
                Path(&[[2.0, 6.0], [3.5, 3.0], [12.5, 3.0], [14.0, 6.0]]),
                Fill([7.0, 7.5], [9.0, 10.0]),
            ],
            Self::File => &[
                Loop(&[[3.5, 1.5], [10.0, 1.5], [12.5, 4.0], [12.5, 14.5], [3.5, 14.5]]),
                Path(&[[10.0, 1.5], [10.0, 4.0], [12.5, 4.0]]),
            ],
            Self::Cube => &[
                Loop(&[
                    [8.0, 1.5],
                    [14.0, 4.5],
                    [14.0, 11.5],
                    [8.0, 14.5],
                    [2.0, 11.5],
                    [2.0, 4.5],
                ]),
                Path(&[[2.0, 4.5], [8.0, 7.5], [14.0, 4.5]]),
                Line([8.0, 7.5], [8.0, 14.5]),
            ],
            Self::Prefab => &[
                Loop(&[
                    [7.0, 1.5],
                    [12.5, 4.2],
                    [12.5, 10.5],
                    [7.0, 13.2],
                    [1.5, 10.5],
                    [1.5, 4.2],
                ]),
                Path(&[[1.5, 4.2], [7.0, 7.0], [12.5, 4.2]]),
                Line([7.0, 7.0], [7.0, 13.2]),
                Dot([12.5, 12.5], 2.5),
            ],
            Self::Collider => &[Rect([2.0, 2.0], [14.0, 14.0]), Rect([5.0, 5.0], [11.0, 11.0])],
            Self::Body => &[
                Circle([9.5, 8.0], 4.5),
                Line([1.5, 5.5], [4.0, 5.5]),
                Line([1.0, 8.0], [4.0, 8.0]),
                Line([1.5, 10.5], [4.0, 10.5]),
            ],
            Self::Terrain => &[
                Path(&[[1.0, 13.0], [5.5, 5.0], [8.0, 9.0], [10.5, 4.0], [15.0, 13.0]]),
                Line([1.0, 13.0], [15.0, 13.0]),
            ],
            Self::Light => &[
                Circle([8.0, 6.5], 4.5),
                Line([6.0, 12.0], [10.0, 12.0]),
                Line([6.5, 14.0], [9.5, 14.0]),
            ],
            Self::Sun => &[
                Dot([8.0, 8.0], 3.0),
                Line([8.0, 1.0], [8.0, 3.0]),
                Line([8.0, 13.0], [8.0, 15.0]),
                Line([1.0, 8.0], [3.0, 8.0]),
                Line([13.0, 8.0], [15.0, 8.0]),
                Line([3.0, 3.0], [4.4, 4.4]),
                Line([11.6, 11.6], [13.0, 13.0]),
                Line([3.0, 13.0], [4.4, 11.6]),
                Line([11.6, 4.4], [13.0, 3.0]),
            ],
            Self::Spot => &[
                Fill([6.0, 1.5], [10.0, 4.5]),
                Loop(&[[6.0, 4.5], [10.0, 4.5], [14.0, 14.0], [2.0, 14.0]]),
            ],
            Self::Camera => &[
                Rect([1.5, 4.5], [10.5, 12.5]),
                Solid(&[[10.5, 8.5], [14.5, 5.0], [14.5, 12.0]]),
            ],
            Self::Probe => &[
                Circle([8.0, 8.0], 6.0),
                Circle([8.0, 8.0], 3.0),
                Dot([8.0, 8.0], 1.0),
            ],
            Self::Volume => &[
                Rect([3.0, 3.0], [13.0, 13.0]),
                Line([1.0, 3.0], [3.0, 3.0]),
                Line([13.0, 13.0], [15.0, 13.0]),
                Line([3.0, 13.0], [3.0, 15.0]),
                Line([13.0, 1.0], [13.0, 3.0]),
            ],
            Self::Trigger => &[
                Path(&[[2.0, 6.0], [2.0, 2.0], [6.0, 2.0]]),
                Path(&[[10.0, 2.0], [14.0, 2.0], [14.0, 6.0]]),
                Path(&[[14.0, 10.0], [14.0, 14.0], [10.0, 14.0]]),
                Path(&[[6.0, 14.0], [2.0, 14.0], [2.0, 10.0]]),
            ],
            Self::Decal => &[
                Loop(&[[2.0, 2.0], [14.0, 2.0], [14.0, 10.0], [10.0, 14.0], [2.0, 14.0]]),
                Path(&[[14.0, 10.0], [10.0, 10.0], [10.0, 14.0]]),
            ],
            Self::Spline => &[
                Path(&[
                    [2.5, 13.0],
                    [4.0, 8.0],
                    [7.0, 5.0],
                    [10.0, 7.0],
                    [12.0, 4.5],
                    [13.5, 3.0],
                ]),
                Dot([2.5, 13.0], 1.5),
                Dot([13.5, 3.0], 1.5),
            ],
            Self::Level => &[
                Rect([1.5, 1.5], [14.5, 14.5]),
                Line([1.5, 6.0], [14.5, 6.0]),
                Line([1.5, 10.0], [14.5, 10.0]),
                Line([6.0, 1.5], [6.0, 14.5]),
                Line([10.0, 1.5], [10.0, 14.5]),
            ],
            Self::Character => &[
                Circle([8.0, 4.5], 3.0),
                Path(&[[2.5, 15.0], [3.5, 10.0], [8.0, 8.5], [12.5, 10.0], [13.5, 15.0]]),
            ],
            Self::Vehicle => &[
                Loop(&[
                    [1.0, 11.0],
                    [1.0, 7.5],
                    [4.0, 4.0],
                    [11.0, 4.0],
                    [15.0, 7.5],
                    [15.0, 11.0],
                ]),
                Dot([4.5, 12.0], 2.0),
                Dot([11.5, 12.0], 2.0),
            ],
            Self::Door => &[Rect([3.5, 1.5], [12.5, 14.5]), Dot([10.0, 8.5], 1.0)],
            Self::Tree => &[
                Solid(&[[8.0, 1.0], [14.0, 11.0], [2.0, 11.0]]),
                Line([8.0, 11.0], [8.0, 15.0]),
            ],
            Self::Rock => &[Loop(&[
                [2.0, 13.0],
                [3.0, 7.0],
                [6.5, 3.5],
                [11.0, 4.5],
                [14.0, 9.0],
                [13.5, 13.0],
            ])],
            Self::Water => &[
                Path(&[[1.0, 5.0], [4.5, 3.5], [8.0, 5.0], [11.5, 3.5], [15.0, 5.0]]),
                Path(&[[1.0, 9.0], [4.5, 7.5], [8.0, 9.0], [11.5, 7.5], [15.0, 9.0]]),
                Path(&[[1.0, 13.0], [4.5, 11.5], [8.0, 13.0], [11.5, 11.5], [15.0, 13.0]]),
            ],
            Self::Fire => &[Loop(&[
                [8.0, 1.0],
                [12.5, 7.0],
                [13.0, 10.5],
                [10.5, 14.5],
                [5.5, 14.5],
                [3.0, 10.5],
                [4.5, 6.5],
                [6.5, 8.5],
            ])],
            Self::Cloth => &[
                Line([1.5, 2.0], [14.5, 2.0]),
                Path(&[
                    [2.5, 2.0],
                    [3.5, 9.0],
                    [2.0, 14.0],
                    [6.0, 12.5],
                    [10.0, 14.0],
                    [14.0, 12.5],
                    [12.5, 7.0],
                    [13.5, 2.0],
                ]),
            ],
            Self::Vfx => &[
                Loop(&[
                    [8.0, 1.0],
                    [9.5, 6.5],
                    [15.0, 8.0],
                    [9.5, 9.5],
                    [8.0, 15.0],
                    [6.5, 9.5],
                    [1.0, 8.0],
                    [6.5, 6.5],
                ]),
                Dot([13.0, 3.0], 1.0),
            ],
            Self::Texture => &[
                Rect([1.5, 2.5], [14.5, 13.5]),
                Path(&[[1.5, 12.0], [6.0, 7.0], [9.0, 10.0], [11.0, 8.0], [14.5, 11.5]]),
                Dot([11.0, 5.5], 1.5),
            ],
            Self::Video => &[
                Rect([1.5, 2.5], [14.5, 13.5]),
                Solid(&[[6.5, 5.5], [11.0, 8.0], [6.5, 10.5]]),
            ],
            Self::UiLayout => &[
                Rect([1.5, 2.0], [14.5, 14.0]),
                Line([1.5, 5.0], [14.5, 5.0]),
                Fill([4.0, 8.0], [9.0, 10.0]),
                Fill([4.0, 11.0], [12.0, 12.0]),
            ],
            Self::UiMotion => &[
                Rect([1.5, 2.0], [14.5, 14.0]),
                Line([1.5, 5.0], [14.5, 5.0]),
                Line([4.0, 10.0], [9.0, 10.0]),
                Dot([11.0, 10.0], 1.5),
            ],
            Self::Viewer => &[
                Loop(&[
                    [1.0, 8.0],
                    [4.5, 4.0],
                    [8.0, 3.0],
                    [11.5, 4.0],
                    [15.0, 8.0],
                    [11.5, 12.0],
                    [8.0, 13.0],
                    [4.5, 12.0],
                ]),
                Dot([8.0, 8.0], 2.5),
            ],
            Self::Sound => &[
                Solid(&[[1.5, 6.0], [4.5, 6.0], [4.5, 10.0], [1.5, 10.0]]),
                Solid(&[[4.5, 6.0], [8.5, 2.5], [8.5, 13.5], [4.5, 10.0]]),
                Path(&[[11.0, 5.0], [12.0, 8.0], [11.0, 11.0]]),
                Path(&[[13.0, 3.0], [14.5, 8.0], [13.0, 13.0]]),
            ],
            Self::AudioGraph => &[
                Solid(&[[1.5, 3.0], [3.5, 3.0], [3.5, 6.0], [1.5, 6.0]]),
                Solid(&[[3.5, 3.0], [6.0, 1.0], [6.0, 8.0], [3.5, 6.0]]),
                Rect([1.5, 11.0], [5.5, 14.5]),
                Rect([10.5, 11.0], [14.5, 14.5]),
                Path(&[[5.5, 12.75], [10.5, 12.75]]),
                Path(&[[9.0, 3.0], [12.5, 3.0], [12.5, 11.0]]),
            ],
            Self::Table => &[
                Rect([1.5, 2.5], [14.5, 13.5]),
                Line([1.5, 6.0], [14.5, 6.0]),
                Line([1.5, 9.75], [14.5, 9.75]),
                Line([6.0, 2.5], [6.0, 13.5]),
            ],
            Self::Curve => &[
                Path(&[[2.0, 1.5], [2.0, 14.0], [14.5, 14.0]]),
                Path(&[[3.5, 12.0], [6.0, 11.0], [8.0, 7.5], [10.0, 4.5], [13.5, 3.5]]),
            ],
            Self::Graph => &[
                Rect([1.0, 2.0], [5.5, 6.0]),
                Rect([1.0, 10.0], [5.5, 14.0]),
                Rect([10.5, 6.0], [15.0, 10.0]),
                Path(&[[5.5, 4.0], [8.0, 4.0], [8.0, 8.0], [10.5, 8.0]]),
                Path(&[[5.5, 12.0], [8.0, 12.0], [8.0, 8.0]]),
            ],
            Self::DecisionTree => &[
                Rect([5.5, 1.0], [10.5, 5.0]),
                Rect([1.0, 11.0], [6.0, 15.0]),
                Rect([10.0, 11.0], [15.0, 15.0]),
                Path(&[[8.0, 5.0], [8.0, 8.0], [3.5, 8.0], [3.5, 11.0]]),
                Path(&[[8.0, 8.0], [12.5, 8.0], [12.5, 11.0]]),
            ],
            Self::Material => &[
                Circle([8.0, 8.0], 6.0),
                Path(&[[4.5, 7.0], [5.5, 5.0], [7.5, 4.0]]),
            ],
            Self::Document => &[
                Loop(&[[3.0, 1.5], [10.0, 1.5], [13.0, 4.5], [13.0, 14.5], [3.0, 14.5]]),
                Line([5.5, 7.0], [10.5, 7.0]),
                Line([5.5, 9.5], [10.5, 9.5]),
                Line([5.5, 12.0], [8.5, 12.0]),
            ],
            Self::Anim => &[
                Line([1.0, 8.0], [15.0, 8.0]),
                Solid(&[[4.0, 5.0], [6.5, 8.0], [4.0, 11.0], [1.5, 8.0]]),
                Solid(&[[12.0, 5.0], [14.5, 8.0], [12.0, 11.0], [9.5, 8.0]]),
            ],
            Self::Sequence => &[
                Rect([1.5, 2.5], [14.5, 13.5]),
                Line([1.5, 5.0], [14.5, 5.0]),
                Line([1.5, 11.0], [14.5, 11.0]),
                Line([6.0, 5.0], [6.0, 11.0]),
                Line([10.0, 5.0], [10.0, 11.0]),
            ],
            Self::Rig => &[
                Dot([3.5, 12.5], 2.0),
                Dot([12.5, 3.5], 2.0),
                Loop(&[[3.5, 12.5], [7.0, 7.0], [12.5, 3.5], [9.0, 9.0]]),
            ],
        }
    }
}

/// The icon of a Content Browser asset kind: a `crate::asset_search::asset_type` name or a
/// `crate::asset_open::OPEN_KINDS` kind name. An unknown kind gets [`IconId::File`].
#[must_use]
pub fn for_asset_kind(kind: &str) -> IconId {
    ASSET_KIND_ICONS
        .iter()
        .find(|(name, _)| *name == kind)
        .map_or(IconId::File, |(_, id)| *id)
}

/// The icon of a project-relative asset path: the specific authoring open kind
/// (`crate::asset_open::kind_of`) when it is not the generic `"viewer"` catch-all, else the
/// search asset type (`crate::asset_search::asset_type`), else `"viewer"`, else [`IconId::File`].
#[must_use]
pub fn for_asset_path(path: &str) -> IconId {
    let open = crate::asset_open::kind_of(path);
    if let Some(kind) = open
        && kind.name != "viewer"
    {
        return for_asset_kind(kind.name);
    }
    let ty = crate::asset_search::asset_type(path);
    if ty != "other" {
        return for_asset_kind(ty);
    }
    if let Some(kind) = open {
        return for_asset_kind(kind.name);
    }
    IconId::File
}

/// The asset kinds [`for_asset_kind`] maps, and their icons.
pub const ASSET_KIND_ICONS: &[(&str, IconId)] = &[
    // `asset_search::asset_type`.
    ("level", IconId::Level),
    ("prefab", IconId::Prefab),
    ("mesh", IconId::Cube),
    ("texture", IconId::Texture),
    ("material", IconId::Material),
    ("audio", IconId::Sound),
    ("other", IconId::File),
    // `asset_open::OPEN_KINDS` (those not above).
    ("material_graph", IconId::Material),
    ("material_function", IconId::Material),
    ("material_instance", IconId::Material),
    ("shared_material_values", IconId::Material),
    ("anim_graph", IconId::Anim),
    ("procgen_graph", IconId::Graph),
    ("ability", IconId::Star),
    ("behavior_tree", IconId::DecisionTree),
    ("state_tree", IconId::DecisionTree),
    ("montage", IconId::Sequence),
    ("sequence", IconId::Sequence),
    ("shot_list", IconId::Sequence),
    ("render_queue", IconId::Sequence),
    ("ui_layout", IconId::UiLayout),
    ("ui_animation", IconId::UiMotion),
    ("sound_cue", IconId::AudioGraph),
    ("data_asset", IconId::Document),
    ("data_table", IconId::Table),
    ("curve_table", IconId::Curve),
    ("chooser", IconId::DecisionTree),
    ("conversation", IconId::Document),
    ("vfx_system", IconId::Vfx),
    ("video", IconId::Video),
    ("cloth", IconId::Cloth),
    ("soft_body", IconId::Cloth),
    ("garment", IconId::Cloth),
    ("motion_database", IconId::Anim),
    ("biome", IconId::Tree),
    ("logic_graph", IconId::Graph),
    ("camera", IconId::Camera),
    ("smart_object", IconId::Gear),
    ("audio_patch", IconId::AudioGraph),
    ("utility_ai", IconId::Graph),
    ("goap", IconId::Graph),
    ("rig_graph", IconId::Rig),
    ("viewer", IconId::Viewer),
];

/// Whether `tokens` is a light look (the same test `crate::theme::visuals` uses for egui's
/// `dark_mode`).
#[must_use]
pub fn is_light(tokens: &ThemeTokens) -> bool {
    relative_luminance(over(tokens.panel, Color32::BLACK)) >= 0.5
}

/// The color `id` is drawn in on `surface` under `tokens`, with icon saturation `saturation`.
#[must_use]
pub fn icon_color(id: IconId, tokens: &ThemeTokens, saturation: f32, surface: IconSurface) -> Color32 {
    family_color(id.family(), tokens, saturation, surface)
}

/// The color of `family` on `surface` under `tokens` (see [`icon_color`]).
#[must_use]
pub fn family_color(
    family: IconFamily,
    tokens: &ThemeTokens,
    saturation: f32,
    surface: IconSurface,
) -> Color32 {
    let panel = over(tokens.panel, Color32::BLACK);
    let Some(dark) = family.dark_color() else {
        return tokens.text;
    };
    match surface {
        IconSurface::Viewport => saturate(dark, saturation),
        IconSurface::Panel => {
            let authored = if is_light(tokens) {
                light_variant(dark)
            } else {
                dark
            };
            readable_on(saturate(authored, saturation), panel, over(tokens.text, panel))
        }
    }
}

/// High-contrast fallback foreground for a background `bg` (opaque).
fn fallback_text(bg: Color32) -> Color32 {
    if relative_luminance(bg) >= 0.5 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

/// Resolves an authored icon or kind color against an actual surface fill `bg` and its foreground
/// `text`: swaps dark-authored colors to their light partner when `bg` is light, scales saturation
/// by `saturation`, and enforces [`crate::icon_colors::MIN_ICON_CONTRAST`] against `bg`.
#[must_use]
pub fn resolve_color_on(color: Color32, saturation: f32, bg: Color32, text: Color32) -> Color32 {
    let bg = over(bg, Color32::BLACK);
    let text = over(text, bg);
    let fallback = if contrast_ratio(text, bg) >= MIN_ICON_CONTRAST {
        text
    } else {
        fallback_text(bg)
    };
    let authored = if relative_luminance(bg) >= 0.5 {
        light_variant(color)
    } else {
        color
    };
    readable_on(saturate(authored, saturation), bg, fallback)
}

/// The color of `family` on a panel surface whose fill is `bg` (composited over `panel`, the
/// theme's [`ThemeTokens::panel`]) and whose foreground text is `text` (for example, a selected tile
/// on `selection.bg_fill` with `selection.stroke.color`, or a tinted Outliner row). It takes the
/// panel color rather than the tokens so a panel can read it once and then borrow the world
/// mutably while it lays out rows.
#[must_use]
pub fn family_color_on(
    family: IconFamily,
    panel: Color32,
    saturation: f32,
    bg: Color32,
    text: Color32,
) -> Color32 {
    let panel = over(panel, Color32::BLACK);
    let bg = over(bg, panel);
    let text = over(text, bg);
    let Some(dark) = family.dark_color() else {
        return readable_on(text, bg, fallback_text(bg));
    };
    resolve_color_on(dark, saturation, bg, text)
}

/// The color of `id` on a panel surface with fill `bg` and foreground `text` (see
/// [`family_color_on`]).
#[must_use]
pub fn icon_color_on(id: IconId, panel: Color32, saturation: f32, bg: Color32, text: Color32) -> Color32 {
    family_color_on(id.family(), panel, saturation, bg, text)
}

/// The square edge (points) for an icon inside a list or tree row of `row_height`, scaled with
/// the current text style so it tracks `appearance.ui_scale`.
#[must_use]
pub fn row_icon_side(ui: &egui::Ui, row_height: f32) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body)
        .min(row_height)
        .max(12.0)
}

/// The icon saturation the preferences hold ([`SATURATION_PREF`]; 1 without preferences).
#[must_use]
pub fn saturation(world: &World) -> f32 {
    world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map_or(1.0, |prefs| prefs.float(SATURATION_PREF) as f32)
}

/// The shapes of `id` scaled into `rect` (a square is expected; a wider rect centers the icon).
#[must_use]
pub fn shapes(id: IconId, rect: Rect, color: Color32) -> Vec<Shape> {
    let side = rect.width().min(rect.height());
    let unit = side / GRID;
    let origin = rect.center() - egui::vec2(side, side) * 0.5;
    let at = |p: [f32; 2]| Pos2::new(origin.x + p[0] * unit, origin.y + p[1] * unit);
    let stroke = Stroke::new(1.25 * unit, color);
    let mut out = Vec::with_capacity(id.prims().len());
    for prim in id.prims() {
        out.push(match *prim {
            Prim::Line(a, b) => Shape::line_segment([at(a), at(b)], stroke),
            Prim::Rect(a, b) => Shape::rect_stroke(
                Rect::from_two_pos(at(a), at(b)),
                0.0,
                stroke,
                egui::StrokeKind::Middle,
            ),
            Prim::Fill(a, b) => Shape::rect_filled(Rect::from_two_pos(at(a), at(b)), 0.0, color),
            Prim::Circle(c, r) => Shape::circle_stroke(at(c), r * unit, stroke),
            Prim::Dot(c, r) => Shape::circle_filled(at(c), r * unit, color),
            Prim::Path(points) => Shape::line(points.iter().map(|p| at(*p)).collect(), stroke),
            Prim::Loop(points) => Shape::closed_line(points.iter().map(|p| at(*p)).collect(), stroke),
            Prim::Solid(points) => {
                Shape::convex_polygon(points.iter().map(|p| at(*p)).collect(), color, Stroke::NONE)
            }
        });
    }
    out
}

/// Paints `id` into `rect` with `color`.
pub fn paint(painter: &egui::Painter, rect: Rect, id: IconId, color: Color32) {
    painter.extend(shapes(id, rect, color));
}

/// The bounding box of every point of `id`'s primitives on the grid (radii included).
#[must_use]
pub fn grid_bounds(id: IconId) -> Rect {
    let mut bounds = Rect::NOTHING;
    let mut add = |p: [f32; 2], r: f32| {
        bounds = bounds.union(Rect::from_center_size(
            Pos2::new(p[0], p[1]),
            egui::vec2(2.0 * r, 2.0 * r),
        ));
    };
    for prim in id.prims() {
        match *prim {
            Prim::Line(a, b) | Prim::Rect(a, b) | Prim::Fill(a, b) => {
                add(a, 0.0);
                add(b, 0.0);
            }
            Prim::Circle(c, r) | Prim::Dot(c, r) => add(c, r),
            Prim::Path(points) | Prim::Loop(points) | Prim::Solid(points) => {
                for p in points {
                    add(*p, 0.0);
                }
            }
        }
    }
    bounds
}

/// `#rrggbb` of an opaque color.
fn hex(color: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(RpcError::wrong_type(key, "string")),
    }
}

/// The `editor.icon_set` report under `tokens` (theme name `theme`) at `saturation`.
#[must_use]
pub fn report(tokens: &ThemeTokens, theme: &str, saturation: f32, surface: IconSurface) -> Value {
    let panel = over(tokens.panel, Color32::BLACK);
    let families: Vec<Value> = IconFamily::ALL
        .iter()
        .map(|family| {
            let color = family_color(*family, tokens, saturation, surface);
            json!({
                "family": family.name(),
                "color": hex(color),
                "contrast": round2(contrast_ratio(color, panel)),
            })
        })
        .collect();
    let icons: Vec<Value> = IconId::ALL
        .iter()
        .map(|id| {
            json!({
                "name": id.name(),
                "family": id.family().name(),
                "color": hex(icon_color(*id, tokens, saturation, surface)),
            })
        })
        .collect();
    let kinds: Vec<Value> = crate::kind_icons::ICONS
        .iter()
        .map(|(name, _)| json!({ "name": name, "icon": crate::kind_icons::icon_id(name).name() }))
        .collect();
    let assets: Vec<Value> = ASSET_KIND_ICONS
        .iter()
        .map(|(name, id)| json!({ "kind": name, "icon": id.name() }))
        .collect();
    json!({
        "theme": theme,
        "light": is_light(tokens),
        "surface": match surface { IconSurface::Panel => "panel", IconSurface::Viewport => "viewport" },
        "saturation": saturation,
        "min_contrast": MIN_ICON_CONTRAST,
        "panel": hex(panel),
        "families": families,
        "icons": icons,
        "kind_icons": kinds,
        "asset_kinds": assets,
    })
}

fn round2(value: f32) -> f64 {
    (f64::from(value) * 100.0).round() / 100.0
}

fn icon_set_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let surface = match opt_str(params, "surface")? {
        None | Some("panel") => IconSurface::Panel,
        Some("viewport") => IconSurface::Viewport,
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "`surface` must be \"panel\" or \"viewport\", not {other:?}"
            )));
        }
    };
    let saturation = match params.get("saturation") {
        None | Some(Value::Null) => saturation(world),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(s) if (SATURATION_RANGE.0..=SATURATION_RANGE.1).contains(&s) => s as f32,
            _ => {
                return Err(RpcError::invalid_params(format!(
                    "`saturation` must be between {} and {}",
                    SATURATION_RANGE.0, SATURATION_RANGE.1
                )));
            }
        },
        Some(_) => return Err(RpcError::wrong_type("saturation", "number")),
    };
    match opt_str(params, "theme")? {
        None => Ok(report(
            crate::theme::tokens(world),
            "current",
            saturation,
            surface,
        )),
        Some(name) => {
            let (tokens, _) = crate::theme::builtin_editor_theme(name).map_err(RpcError::invalid_params)?;
            Ok(report(&tokens, name, saturation, surface))
        }
    }
}

/// The icon-set agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.icon_set",
            tool: "icon_set",
            description: "The editor icon set as drawn under a theme: each color family's resolved color and its contrast against the panel, each icon's family and color, and the icon the Outliner's kind and role names and the Content Browser's asset kinds map to. Read-only; theme and saturation default to the current ones.",
            params: &[
                ParamSchema {
                    name: "theme",
                    kind: "string",
                    required: false,
                    description: "A built-in Theme choice (default, amoled-night, paper, high-contrast, regia-dark, regia-light) to resolve against instead of the current theme.",
                },
                ParamSchema {
                    name: "saturation",
                    kind: "number",
                    required: false,
                    description: "Icon saturation 0-2 instead of the appearance.icon_saturation preference.",
                },
                ParamSchema {
                    name: "surface",
                    kind: "string",
                    required: false,
                    description: "\"panel\" (default) or \"viewport\" (dark colors kept, no readability floor).",
                },
            ],
            result: "{ theme, light, surface, saturation, min_contrast, panel, families: [{ family, color, contrast }], icons: [{ name, family, color }], kind_icons: [{ name, icon }], asset_kinds: [{ kind, icon }] }",
            mutating: false,
            permission: Permission::Read,
        },
        icon_set_method as Handler,
    )]
}

#[cfg(test)]
mod tests;
