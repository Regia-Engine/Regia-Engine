// SPDX-License-Identifier: MPL-2.0
//! Dock tab appearance (ADR-13317): tabs tinted by the kind of asset their panel edits, a
//! close-button policy and an icon/text label style, all read from the editor preferences.
//!
//! The settings are view state: they live in [`EditorPreferences`] and never touch the undo stack.
//! The dock reads them once per frame into a [`TabAppearance`], so a change applies on the next
//! frame without a restart.

use egui::Color32;
use egui_dock::{TabInteractionStyle, TabStyle};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::editor_prefs::EditorPreferences;
use crate::shell::{InstancedPanel, Panel};

/// The preference key: tint tabs by the kind of asset their panel edits.
pub const TINT_PREF: &str = "layout.tab_tint_by_kind";
/// The preference key: which tabs show a close button.
pub const CLOSE_PREF: &str = "layout.tab_close_button";
/// The choices of [`CLOSE_PREF`], in [`CloseButtons`] order.
pub const CLOSE_CHOICES: &[&str] = &["always", "active", "never"];
/// The preference key: whether a tab label shows the kind icon, the text or both.
pub const LABEL_PREF: &str = "layout.tab_label";
/// The choices of [`LABEL_PREF`], in [`TabLabel`] order.
pub const LABEL_CHOICES: &[&str] = &["text", "icon", "both"];

/// Which tabs show a close button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloseButtons {
    /// Every closeable tab.
    #[default]
    Always,
    /// Only the active tab of each group.
    Active,
    /// No tab; the group's close-all and the window's close buttons stay.
    Never,
}

impl CloseButtons {
    /// The preference value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Active => "active",
            Self::Never => "never",
        }
    }

    /// The policy a preference value names (the default for an unknown value).
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "active" => Self::Active,
            "never" => Self::Never,
            _ => Self::Always,
        }
    }
}

/// What a tab label shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabLabel {
    /// The panel's name.
    #[default]
    Text,
    /// The kind icon alone (the name stays the tab's accessible name and hover text).
    Icon,
    /// The kind icon, then the name.
    Both,
}

impl TabLabel {
    /// The preference value.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Icon => "icon",
            Self::Both => "both",
        }
    }

    /// The style a preference value names (the default for an unknown value).
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "icon" => Self::Icon,
            "both" => Self::Both,
            _ => Self::Text,
        }
    }
}

/// The three tab preferences, read once per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TabAppearance {
    /// Tint tabs by asset kind.
    pub tint_by_kind: bool,
    /// The close-button policy.
    pub close: CloseButtons,
    /// The label style.
    pub label: TabLabel,
}

impl TabAppearance {
    /// The effective settings in `prefs`.
    #[must_use]
    pub fn from_prefs(prefs: &EditorPreferences) -> Self {
        Self {
            tint_by_kind: prefs.bool(TINT_PREF),
            close: CloseButtons::parse(&prefs.text(CLOSE_PREF)),
            label: TabLabel::parse(&prefs.text(LABEL_PREF)),
        }
    }

    /// The effective settings in `world` (the defaults without an [`EditorPreferences`]).
    #[must_use]
    pub fn from_world(world: &World) -> Self {
        world
            .get_resource::<EditorPreferences>()
            .map(Self::from_prefs)
            .unwrap_or_default()
    }

    /// The text a tab for `panel` shows. An icon-only label falls back to the name for a panel
    /// with no kind icon, so no tab is ever blank.
    #[must_use]
    pub fn title(self, panel: Panel) -> String {
        let name = panel.display_title();
        let glyph = tab_kind(panel).glyph();
        match (self.label, glyph) {
            (TabLabel::Icon, Some(glyph)) => glyph.to_owned(),
            (TabLabel::Both, Some(glyph)) => format!("{glyph} {name}"),
            _ => name,
        }
    }

    /// Cached [`egui::WidgetText`] for [`Self::title`], backed by `Arc<RichText>` so steady frames
    /// reuse tab titles without allocating per dock tab.
    #[must_use]
    pub(crate) fn title_widget(self, panel: Panel) -> egui::WidgetText {
        struct Cache {
            generation: u64,
            label: TabLabel,
            entries: std::collections::HashMap<Panel, egui::WidgetText>,
        }
        thread_local! {
            static CACHE: std::cell::RefCell<Cache> = std::cell::RefCell::new(Cache {
                generation: u64::MAX,
                label: TabLabel::Text,
                entries: std::collections::HashMap::new(),
            });
        }
        let generation = crate::l10n::generation();
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.generation != generation || cache.label != self.label {
                cache.entries.clear();
                cache.generation = generation;
                cache.label = self.label;
            }
            cache
                .entries
                .entry(panel)
                .or_insert_with(|| egui::WidgetText::from(egui::RichText::new(self.title(panel))))
                .clone()
        })
    }

    /// Whether a tab shows its close button, given whether it is its group's active tab.
    #[must_use]
    pub fn closeable(self, active: bool) -> bool {
        match self.close {
            CloseButtons::Always => true,
            CloseButtons::Active => active,
            CloseButtons::Never => false,
        }
    }

    /// The index into the theme's `data_kinds` palette `panel`'s tab is tinted with, or `None`
    /// when tinting is off or the panel edits no particular kind of asset.
    #[must_use]
    pub fn tint_slot(self, panel: Panel) -> Option<usize> {
        if self.tint_by_kind {
            tab_kind(panel).tint_slot()
        } else {
            None
        }
    }
}

/// The kind of asset a panel edits, which picks its tab's tint and icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabKind {
    /// The open level: viewport, outliner, inspector and world tools.
    Level,
    /// Materials and look development.
    Material,
    /// Animation, rigs and skeletal physics.
    Animation,
    /// Audio mixes, cues and DSP graphs.
    Audio,
    /// Particle effects and destruction.
    Effects,
    /// Game UI.
    Interface,
    /// Gameplay logic graphs and AI.
    Logic,
    /// Tables, data assets, cameras and sequences.
    Data,
    /// Terrain, biomes and procedural generation.
    Terrain,
    /// Editor tools that edit no particular asset (logs, settings, bakes).
    Tool,
}

impl TabKind {
    /// Every kind, in declaration order.
    pub const ALL: [Self; 10] = [
        Self::Level,
        Self::Material,
        Self::Animation,
        Self::Audio,
        Self::Effects,
        Self::Interface,
        Self::Logic,
        Self::Data,
        Self::Terrain,
        Self::Tool,
    ];

    /// The stable name the agent reports.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Level => "level",
            Self::Material => "material",
            Self::Animation => "animation",
            Self::Audio => "audio",
            Self::Effects => "effects",
            Self::Interface => "interface",
            Self::Logic => "logic",
            Self::Data => "data",
            Self::Terrain => "terrain",
            Self::Tool => "tool",
        }
    }

    /// The icon an icon label shows (from the outliner's icon set), `None` for editor tools.
    #[must_use]
    pub fn glyph(self) -> Option<&'static str> {
        let icon = match self {
            Self::Level => "flag",
            Self::Material => "decal",
            Self::Animation => "character",
            Self::Audio => "sound",
            Self::Effects => "fire",
            Self::Interface => "ui",
            Self::Logic => "gear",
            Self::Data => "kind",
            Self::Terrain => "terrain",
            Self::Tool => return None,
        };
        Some(crate::kind_icons::glyph(icon))
    }

    /// The `data_kinds` palette entry the kind's tabs are tinted with. The level and editor tools
    /// stay untinted so asset editors stand out against them. The palette is the theme's
    /// colorblind-safe categorical set, so every tint has a themeable token.
    #[must_use]
    pub const fn tint_slot(self) -> Option<usize> {
        match self {
            Self::Level | Self::Tool => None,
            Self::Audio => Some(0),
            Self::Animation => Some(1),
            Self::Terrain => Some(2),
            Self::Logic => Some(3),
            Self::Interface => Some(4),
            Self::Effects => Some(5),
            Self::Material => Some(6),
            Self::Data => Some(8),
        }
    }
}

/// The kind of asset `panel` edits.
#[must_use]
pub fn tab_kind(panel: Panel) -> TabKind {
    match panel {
        Panel::Viewport
        | Panel::Outliner
        | Panel::Inspector
        | Panel::Instance(InstancedPanel::Outliner | InstancedPanel::Inspector, _)
        | Panel::WorldSettings
        | Panel::WorldMap
        | Panel::Layers
        | Panel::Mode2d => TabKind::Level,
        Panel::Material
        | Panel::MaterialGraph
        | Panel::LookDev
        | Panel::SharedMaterialValues
        | Panel::UvEditor => TabKind::Material,
        Panel::AnimGraph
        | Panel::AnimClip
        | Panel::AnimSkeleton
        | Panel::Montage
        | Panel::MotionMatching
        | Panel::Ragdoll
        | Panel::Retarget
        | Panel::RigGraph
        | Panel::SpriteClip
        | Panel::Cloth => TabKind::Animation,
        Panel::AudioMixer | Panel::CueEditor | Panel::DspGraph => TabKind::Audio,
        Panel::VfxEditor | Panel::Fracture => TabKind::Effects,
        Panel::UiDesigner | Panel::UiAnim | Panel::UiInspector => TabKind::Interface,
        Panel::LogicGraph
        | Panel::BehaviorTree
        | Panel::StateTrees
        | Panel::StateTreeEditor
        | Panel::Abilities
        | Panel::SmartObjects
        | Panel::SmartObjectDef
        | Panel::Conversation
        | Panel::UtilityAi
        | Panel::Goap
        | Panel::MatchRules => TabKind::Logic,
        Panel::Tables
        | Panel::DataAsset
        | Panel::VehicleTuning
        | Panel::Localization
        | Panel::Cameras
        | Panel::Shots
        | Panel::SeqCurves
        | Panel::RenderQueue => TabKind::Data,
        Panel::Terrain | Panel::Biome | Panel::ProcGraph | Panel::Kit | Panel::MeshMaps => TabKind::Terrain,
        _ => TabKind::Tool,
    }
}

/// Share of the tint mixed into a tab's fill. Small, so the theme's text color keeps its contrast
/// on the tinted fill; the outline carries the full tint.
const FILL_TINT: f32 = 0.22;

/// `global` with `tint` on the outline and mixed into the fill of every tab state.
#[must_use]
pub fn tinted_style(global: &TabStyle, tint: Color32) -> TabStyle {
    let tinted = |state: &TabInteractionStyle, outline: bool| TabInteractionStyle {
        outline_color: if outline { tint } else { state.outline_color },
        bg_fill: state.bg_fill.lerp_to_gamma(tint, FILL_TINT),
        ..state.clone()
    };
    TabStyle {
        active: tinted(&global.active, true),
        inactive: tinted(&global.inactive, false),
        focused: tinted(&global.focused, true),
        hovered: tinted(&global.hovered, true),
        active_with_kb_focus: tinted(&global.active_with_kb_focus, true),
        inactive_with_kb_focus: tinted(&global.inactive_with_kb_focus, true),
        focused_with_kb_focus: tinted(&global.focused_with_kb_focus, true),
        ..global.clone()
    }
}

/// The tab appearance for one dock draw: the settings, the theme's tints and each group's active
/// tab, gathered before the dock borrows its state.
///
/// The dock asks one question, "is this tab closeable", both for a tab's close button and for the
/// close-all and window-close actions. Only the close button follows the policy: the dock styles a
/// tab immediately before it asks about that tab's button, so the styled tab is remembered and
/// only that question gets the policy's answer. The marker clears when the tab's button or body is
/// done, so the close-all and window-close checks keep closing every tab.
#[derive(Debug, Clone)]
pub struct TabFrame {
    /// The settings in effect for this draw.
    pub appearance: TabAppearance,
    tints: [Color32; 10],
    active: Vec<Panel>,
    styling: std::cell::Cell<Option<Panel>>,
}

impl TabFrame {
    /// The appearance of `dock`'s tabs this frame.
    #[must_use]
    pub fn new(world: &World, ctx: &egui::Context, dock: &egui_dock::DockState<Panel>) -> Self {
        let _span = tracing::trace_span!("editor.tab_appearance").entered();
        let appearance = TabAppearance::from_world(world);
        // Every group's active tab: the close policy reads it, and the dock chrome marks it.
        let active = dock
            .iter_leaves()
            .filter_map(|(_, leaf)| leaf.tabs.get(leaf.active.0).copied())
            .collect();
        let tints = if appearance.tint_by_kind {
            crate::theme::ui_tokens(ctx).data_kinds
        } else {
            [Color32::TRANSPARENT; 10]
        };
        Self {
            appearance,
            tints,
            active,
            styling: std::cell::Cell::new(None),
        }
    }

    /// Whether the dock draws close buttons at all (off for the "never" policy; the close-all and
    /// window-close buttons stay).
    #[must_use]
    pub fn show_close_buttons(&self) -> bool {
        self.appearance.close != CloseButtons::Never
    }

    /// Whether `panel`'s tab is its group's active tab.
    #[must_use]
    pub fn is_active(&self, panel: Panel) -> bool {
        self.active.contains(&panel)
    }

    /// Whether `panel`'s tab shows a close button under the policy.
    #[must_use]
    pub fn shows_close_button(&self, panel: Panel) -> bool {
        self.appearance.closeable(self.is_active(panel))
    }

    /// The dock's closeable question for `panel`: the button policy right after the dock styled
    /// that tab's button, otherwise `true` so group and window close actions are not blocked.
    #[must_use]
    pub fn is_closeable(&self, panel: Panel) -> bool {
        if self.styling.get() == Some(panel) {
            self.shows_close_button(panel)
        } else {
            true
        }
    }

    /// The style override of `panel`'s tab (its tint, if any), and the marker for
    /// [`Self::is_closeable`].
    #[must_use]
    pub fn style(&self, panel: Panel, global: &TabStyle) -> Option<TabStyle> {
        self.styling.set(Some(panel));
        let slot = self.appearance.tint_slot(panel)?;
        self.tints.get(slot).map(|tint| tinted_style(global, *tint))
    }

    /// Marks the current tab's button or body as drawn.
    pub fn drawn(&self) {
        self.styling.set(None);
    }
}

/// One tab's effective appearance as the agent reports it.
fn tab_json(appearance: TabAppearance, panel: Panel) -> Value {
    let kind = tab_kind(panel);
    json!({
        "panel": panel.id(),
        "kind": kind.name(),
        "title": appearance.title(panel),
        "name": panel.display_title(),
        "close_active": appearance.closeable(true),
        "close_inactive": appearance.closeable(false),
        "tint_slot": appearance.tint_slot(panel),
    })
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn rpc_bad(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(regia_agent::protocol::INVALID_PARAMS, code, message, hint)
}

/// `editor.tab_appearance { panels? }`: the effective tab settings and, per panel, the label the
/// tab shows, whether it shows a close button when active and inactive, and its tint slot. Without
/// `panels` it reports every open tab.
fn tab_appearance(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let appearance = TabAppearance::from_world(world);
    let panels: Vec<Panel> = match params.get("panels").filter(|v| !v.is_null()) {
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|id| {
                let id = id.as_str().unwrap_or_default();
                Panel::from_id(id).ok_or_else(|| {
                    rpc_bad(
                        "unknown_panel",
                        format!("no panel has the id {id:?}"),
                        "ids such as viewport, material, audio_mixer",
                    )
                })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(rpc_bad(
                "bad_panels",
                "`panels` must be an array of panel ids",
                "for example [\"viewport\", \"material\"]",
            ));
        }
        None => world
            .get_resource::<crate::workspaces::DockGroups>()
            .map(|groups| groups.groups.values().flatten().copied().collect())
            .unwrap_or_default(),
    };
    Ok(json!({
        "tint_by_kind": appearance.tint_by_kind,
        "close_buttons": appearance.close.name(),
        "label": appearance.label.name(),
        "tabs": panels.into_iter().map(|panel| tab_json(appearance, panel)).collect::<Vec<_>>(),
    }))
}

/// The tab-appearance agent method, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.tab_appearance",
            tool: "tab_appearance",
            description: "The dock tab settings (tint by asset kind, close buttons, label style) and each tab's effective label, close buttons and tint slot. Change the settings with editor.prefs_set on layout.tab_tint_by_kind, layout.tab_close_button and layout.tab_label; they apply on the next frame.",
            params: &[ParamSchema {
                name: "panels",
                kind: "array",
                required: false,
                description: "Panel ids to report, such as [\"material\", \"output_log\"]. Default: every open tab.",
            }],
            result: "{ tint_by_kind, close_buttons, label, tabs: [{ panel, kind, title, name, close_active, close_inactive, tint_slot }] }",
            mutating: false,
            permission: Permission::Read,
        },
        tab_appearance as Handler,
    )]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::editor_prefs::{PREFS, PrefValue};

    #[test]
    fn tab_prefs_are_registered_and_apply_live() {
        for key in [TINT_PREF, CLOSE_PREF, LABEL_PREF] {
            assert!(
                PREFS.iter().any(|def| def.key == key),
                "{key} is not in the registry"
            );
        }
        let mut prefs = EditorPreferences::default();
        let defaults = TabAppearance::from_prefs(&prefs);
        assert_eq!(defaults, TabAppearance::default());
        assert_eq!(defaults.title(Panel::Material), Panel::Material.display_title());
        assert!(defaults.closeable(false));
        assert_eq!(defaults.tint_slot(Panel::Material), None);

        // Each change shows on the very next read, with no restart.
        prefs.set(TINT_PREF, &PrefValue::Bool(true)).unwrap();
        let tinted = TabAppearance::from_prefs(&prefs);
        assert_eq!(tinted.tint_slot(Panel::Material), Some(6));
        assert_eq!(tinted.tint_slot(Panel::AudioMixer), Some(0));
        assert_eq!(tinted.tint_slot(Panel::Viewport), None);
        assert_eq!(tinted.tint_slot(Panel::OutputLog), None);

        prefs.set(CLOSE_PREF, &PrefValue::Text("active".into())).unwrap();
        let active = TabAppearance::from_prefs(&prefs);
        assert!(active.closeable(true));
        assert!(!active.closeable(false));
        prefs.set(CLOSE_PREF, &PrefValue::Text("never".into())).unwrap();
        assert!(!TabAppearance::from_prefs(&prefs).closeable(true));

        prefs.set(LABEL_PREF, &PrefValue::Text("icon".into())).unwrap();
        let icon = TabAppearance::from_prefs(&prefs);
        let material_glyph = TabKind::Material.glyph().unwrap_or_default();
        assert_eq!(icon.title(Panel::Material), material_glyph);
        // A tool panel has no icon, so an icon-only label still names it.
        assert_eq!(icon.title(Panel::OutputLog), Panel::OutputLog.display_title());
        prefs.set(LABEL_PREF, &PrefValue::Text("both".into())).unwrap();
        assert_eq!(
            TabAppearance::from_prefs(&prefs).title(Panel::Material),
            format!("{material_glyph} {}", Panel::Material.display_title())
        );

        // A value outside the choices is refused, so the policy never reads garbage.
        assert!(
            prefs
                .set(CLOSE_PREF, &PrefValue::Text("sometimes".into()))
                .is_err()
        );
    }

    #[test]
    fn tinted_style_marks_the_outline_and_keeps_text() {
        let global = TabStyle::from_egui(&egui::Style::default());
        let tint = Color32::from_rgb(200, 40, 40);
        let style = tinted_style(&global, tint);
        assert_eq!(style.active.outline_color, tint);
        assert_eq!(style.active.text_color, global.active.text_color);
        assert_ne!(style.active.bg_fill, global.active.bg_fill);
        assert_eq!(style.inactive.outline_color, global.inactive.outline_color);
    }

    #[test]
    fn every_kind_but_level_and_tools_has_a_distinct_tint_and_an_icon() {
        let mut slots: Vec<usize> = TabKind::ALL.iter().filter_map(|kind| kind.tint_slot()).collect();
        let count = slots.len();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), count, "two kinds share a tint");
        assert!(slots.iter().all(|slot| *slot < 10));
        for kind in TabKind::ALL {
            assert_eq!(kind.glyph().is_none(), kind == TabKind::Tool, "{kind:?}");
        }
    }

    #[test]
    fn close_policy_reaches_only_the_tab_button_question() {
        let mut world = World::new();
        let mut prefs = EditorPreferences::default();
        prefs.set(CLOSE_PREF, &PrefValue::Text("active".into())).unwrap();
        prefs.set(TINT_PREF, &PrefValue::Bool(true)).unwrap();
        world.insert_resource(prefs);
        // A new group's active tab is its first.
        let dock = egui_dock::DockState::new(vec![Panel::AudioMixer, Panel::OutputLog, Panel::Material]);
        let ctx = egui::Context::default();
        let frame = TabFrame::new(&world, &ctx, &dock);
        let global = TabStyle::from_egui(&egui::Style::default());
        assert!(frame.show_close_buttons());
        // The active tab keeps its button; an inactive one loses it.
        assert!(frame.style(Panel::AudioMixer, &global).is_some());
        assert!(frame.is_closeable(Panel::AudioMixer));
        frame.drawn();
        assert!(
            frame.style(Panel::OutputLog, &global).is_none(),
            "a tool tab is not tinted"
        );
        assert!(!frame.is_closeable(Panel::OutputLog));
        frame.drawn();
        // Group and window close actions ask outside a tab's button: every tab still closes.
        assert!(frame.is_closeable(Panel::OutputLog));
        assert!(frame.is_closeable(Panel::Material));
    }

    #[test]
    fn agent_reports_effective_tabs() {
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        let out = tab_appearance(&mut world, &json!({ "panels": ["material", "output_log"] })).unwrap();
        assert_eq!(out["close_buttons"], "always");
        assert_eq!(out["tabs"][0]["kind"], "material");
        assert_eq!(out["tabs"][1]["kind"], "tool");
        let err = tab_appearance(&mut world, &json!({ "panels": ["nope"] })).err();
        assert!(err.is_some());
    }
}
