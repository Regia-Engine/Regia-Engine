// SPDX-License-Identifier: MPL-2.0
//! Editor agent parity (ADR-7307): every button and menu item of the editor is reachable through
//! the agent protocol, and a test keeps it that way.
//!
//! Three pieces:
//!
//! - [`ACTIONS`], the action registry: one [`EditorAction`] per registered UI action (id, label,
//!   panel) with the agent path that performs it ([`ActionPath`]: an agent method, an
//!   `editor.command` palette id, or a class for actions that change no state an agent needs).
//!   UI code draws a registered action with [`action_button`], [`action_menu_item`],
//!   [`action_button_text`], [`action_enabled`] or [`action_toggle`], so the label and the agent
//!   path cannot drift apart.
//! - The allowlist `crates/regia_editor/agent-parity-allow.ron` ([`allowlist`]): every other
//!   `.button(`, `.small_button(`, `menu_button(`, `selectable_label(`, `.checkbox(`, `Button::new(`,
//!   `ImageButton::new(`, `radio_value(`, `toggle_value(`, `glyph_button(`, `bare_checkbox(`,
//!   `icon_button(`, `icon_only_button(`, `styled_button(`, `controls::button(`, `tool_button(` and
//!   `chip::chip(` site of non-test editor code, classified (see [`SiteClass`]). A site that changes
//!   state and has no agent path yet is class `gap`; the scan test fails on a `gap` row its
//!   `KNOWN_GAPS` list does not name (ADR-7452).
//! - Value editors (ADR-7747): every `DragValue::new(`, `ComboBox::`, `selectable_value(`,
//!   `Slider::new(`, `TextEdit::singleline(`/`multiline(`, `text_edit_singleline(`/`multiline(`,
//!   `controls::text_field(`, `drag_angle(` and `color_edit_button` site is classified the same way, in the allowlist's last
//!   section ([`is_value_call`]). A value-editor row of class `view_only` or `gap` carries a `note`:
//!   why the value needs no agent path, or what is missing and which follow-up adds it. The
//!   reflect-driven Inspector widgets are `method` rows via `editor.set_property`, the generic
//!   route that writes the same field.
//! - The source scan ([`scan_sites`], [`parity_report`]), run by the `agent_parity_scan`
//!   integration test: it fails on a site that is neither drawn through a helper nor listed, and on
//!   a listed site that no longer exists. `REGIA_AGENT_PARITY_UPDATE=1 cargo test -p regia_editor
//!   --test agent_parity_scan` rewrites the allowlist (known sites keep their class, new ones are
//!   added as `gap`), which is how new UI sites are registered.
//!
//! The agent surface is `editor.actions { panel?, class? }` (`book/agents/editor-command.md`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How an agent performs a UI action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionPath {
    /// The agent method that does what the control does.
    Method(&'static str),
    /// The `editor.command` palette id that does what the control does
    /// (`editor.command { run: "<id>" }`).
    Command(&'static str),
    /// Scroll, collapse, hover, tab or layout only: no state an agent needs.
    ViewOnly,
    /// The control opens an OS file dialog; the agent calls this method with the path instead.
    OsDialog(&'static str),
    /// A confirmation dialog; the agent states its choice as this method's parameters.
    Confirm(&'static str),
}

impl ActionPath {
    /// The class name the allowlist and `editor.actions` use: `method`, `command`, `view_only`,
    /// `os_dialog` or `confirm`.
    #[must_use]
    pub fn class(self) -> &'static str {
        match self {
            Self::Method(_) => "method",
            Self::Command(_) => "command",
            Self::ViewOnly => "view_only",
            Self::OsDialog(_) => "os_dialog",
            Self::Confirm(_) => "confirm",
        }
    }

    /// The method or command id, when the path names one.
    #[must_use]
    pub fn via(self) -> Option<&'static str> {
        match self {
            Self::Method(id) | Self::Command(id) | Self::OsDialog(id) | Self::Confirm(id) => Some(id),
            Self::ViewOnly => None,
        }
    }
}

/// One registered UI action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorAction {
    /// Stable id (`panel.action`).
    pub id: &'static str,
    /// The label the control shows (helpers may decorate it, see [`action_button_text`]).
    pub label: &'static str,
    /// The panel or menu the control lives in (`shell.file`, `shell.play`, ...).
    pub panel: &'static str,
    /// What an agent calls instead of clicking.
    pub path: ActionPath,
}

impl EditorAction {
    /// The label in the editor's language (`ed-action-<id>`, spec 126 § 5.2): the registry label
    /// is the English source text, so an editor in `en` shows exactly `label`.
    #[must_use]
    pub fn label_text(&self) -> String {
        crate::l10n::table_text_for("ed-action", self.id, self.label)
    }
}

macro_rules! actions {
    ($($(#[$doc:meta])* $name:ident = ($id:literal, $label:literal, $panel:literal, $path:expr);)*) => {
        $( $(#[$doc])* pub const $name: EditorAction = EditorAction {
            id: $id,
            label: $label,
            panel: $panel,
            path: $path,
        }; )*
        /// Every registered UI action, in menu order.
        pub const ACTIONS: &[EditorAction] = &[$($name),*];
    };
}

use ActionPath::{Command, Confirm, Method, OsDialog};

actions! {
    /// File → New level… (opens the template dialog, so the label ends in an ellipsis; KI-ED-039).
    FILE_NEW_LEVEL = ("file.new_level", "New level…", "shell.file", Command("file.new_level"));
    /// File → Open level….
    FILE_OPEN_LEVEL = ("file.open_level", "Open level…", "shell.file", OsDialog("editor.open_level"));
    /// File → Open kit… (and the project browser's button).
    FILE_OPEN_KIT = ("file.open_kit", "Open kit…", "shell.file", OsDialog("editor.open_kit"));
    /// File → Save level.
    FILE_SAVE_LEVEL = ("file.save_level", "Save level", "shell.file", Method("editor.save_level"));
    /// File → Save level as….
    FILE_SAVE_LEVEL_AS = ("file.save_level_as", "Save level as…", "shell.file", OsDialog("editor.save_level"));
    /// File → Export selection to glTF….
    FILE_EXPORT_GLB = ("file.export_glb", "Export selection to glTF…", "shell.file", OsDialog("asset.export_glb"));
    /// File → Create entity.
    FILE_CREATE_ENTITY = ("file.create_entity", "Create entity", "shell.file", Method("editor.spawn"));
    /// Create → Shape → (one per kind): `editor.command { run: "create.<kind>" }`.
    CREATE_SHAPE = ("create.shape", "Shape", "shell.create", Command("create.cuboid"));
    /// Edit → Undo.
    EDIT_UNDO = ("edit.undo", "Undo", "shell.edit", Command("edit.undo"));
    /// Edit → Redo.
    EDIT_REDO = ("edit.redo", "Redo", "shell.edit", Command("edit.redo"));
    /// Edit → Preferences….
    EDIT_PREFERENCES = ("edit.preferences", "Preferences…", "shell.edit", Command("window.preferences"));
    /// Edit → Project settings….
    EDIT_PROJECT_SETTINGS = ("edit.project_settings", "Project settings…", "shell.edit", Command("window.project_settings"));
    /// Edit → World settings….
    EDIT_WORLD_SETTINGS = ("edit.world_settings", "World settings…", "shell.edit", Command("window.world_settings"));
    /// View → Grid.
    VIEW_GRID = ("view.grid", "Grid", "shell.view", Command("view.toggle_grid"));
    /// View → Selection labels.
    VIEW_LABELS = ("view.labels", "Selection labels", "shell.view", Command("view.toggle_labels"));
    /// View → Realtime viewport.
    VIEW_REALTIME = ("view.realtime", "Realtime viewport", "shell.view", Command("view.toggle_realtime"));
    /// View → Profiler.
    VIEW_PROFILER = ("view.profiler", "Profiler", "shell.view", Command("view.toggle_profiler"));
    /// Open the frame debugger.
    VIEW_FRAME_DEBUGGER = ("view.frame_debugger", "Frame Debugger", "shell.view", Command("view.toggle_frame_debugger"));
    /// Capture the next viewport frame.
    FRAME_CAPTURE = ("frame_debugger.capture", "Capture frame", "frame_debugger", Method("editor.frame_capture"));
    /// Resume live viewport rendering.
    FRAME_RESUME = ("frame_debugger.resume", "Resume", "frame_debugger", Method("editor.frame_capture"));
    /// View → Diagnostics.
    VIEW_DIAGNOSTICS = ("view.diagnostics", "Diagnostics", "shell.view", Command("view.toggle_diagnostics"));
    /// View → Frame selection.
    VIEW_FRAME_SELECTION = ("view.frame_selection", "Frame selection (F)", "shell.view", Command("view.frame_selection"));
    /// View → Reset zoom (ADR-7733: egui's Ctrl+0 zoom reset moved here; Ctrl+0 is camera bookmark 0).
    VIEW_RESET_ZOOM = ("view.reset_zoom", "Reset zoom", "shell.view", Command("view.reset_zoom"));
    /// View → Save layout to project.
    VIEW_LAYOUT_SAVE = ("view.layout_save", "Save layout to project", "shell.view", Command("layout.save"));
    /// View → Save layout as my default.
    VIEW_LAYOUT_SAVE_DEFAULT = ("view.layout_save_default", "Save layout as my default", "shell.view", Command("layout.save_default"));
    /// View → Reset layout.
    VIEW_LAYOUT_RESET = ("view.layout_reset", "Reset layout", "shell.view", Command("layout.reset"));
    /// View → 2D layout: the 2D scene view (ADR-15329).
    VIEW_LAYOUT_2D = ("view.layout_2d", "2D layout", "shell.view", Method("editor.set_viewport"));
    /// View → 3D layout: back to the 3D viewport layout (ADR-15329).
    VIEW_LAYOUT_3D = ("view.layout_3d", "3D layout", "shell.view", Method("editor.set_viewport"));
    /// Play toolbar → repeat the Play button's mode (`editor.play_mode { play: true }`).
    PLAY_PLAY = ("play.play", "▶ Play", "shell.play", Method("editor.play_mode"));
    /// Play toolbar → Pause.
    PLAY_PAUSE = ("play.pause", "⏸ Pause", "shell.play", Method("editor.pause"));
    /// Play toolbar → Resume (in place of Pause while paused, ADR-9810 E-1).
    PLAY_RESUME = ("play.resume", "▶ Resume", "shell.play", Method("editor.resume"));
    /// Play toolbar → Stop.
    PLAY_STOP = ("play.stop", "⏹ Stop", "shell.play", Method("editor.stop"));
    /// Play toolbar → Step (while paused).
    PLAY_STEP = ("play.step", "⏭ Step", "shell.play", Method("editor.step"));
    /// Play toolbar → Compile (rebuild and hot-reload the game code).
    PLAY_COMPILE = ("play.compile", "⚙ Compile", "shell.play", Method("agent.hot_reload"));
    /// Prefab banner → Save.
    PREFAB_SAVE = ("prefab.save", "Save", "shell.prefab", Method("editor.save_prefab"));
    /// Prefab banner → Save & Close.
    PREFAB_SAVE_CLOSE = ("prefab.save_close", "Save & Close", "shell.prefab", Method("editor.close_prefab"));
    /// Prefab banner → Discard & Close (`editor.close_prefab { save: false }`).
    PREFAB_DISCARD_CLOSE = ("prefab.discard_close", "Discard & Close", "shell.prefab", Method("editor.close_prefab"));
    /// Prefab banner, read-only model prefab → Create prefab from (writes an editable copy and opens
    /// it, `editor.prefab_from_model { open: true }`, P-166).
    PREFAB_CREATE_FROM_MODEL = ("prefab.create_from_model", "Create prefab from", "shell.prefab", Method("editor.prefab_from_model"));
    /// Prefab banner, read-only model prefab → Close (nothing to save).
    PREFAB_CLOSE_READ_ONLY = ("prefab.close_read_only", "Close", "shell.prefab", Method("editor.close_prefab"));
    /// Crash recovery window → Restore (the first pending autosave becomes the open level).
    RECOVERY_RESTORE = ("recovery.restore", "Restore", "shell.recovery", Command("recovery.restore"));
    /// Crash recovery window → Discard autosave.
    RECOVERY_DISCARD = ("recovery.discard", "Discard autosave", "shell.recovery", Command("recovery.discard"));
    /// Viewport toolbar → SpaceMouse moves selection (the SpaceMouse Object tool, specs/29 § 2.3b).
    VIEWPORT_SPACEMOUSE_OBJECT = ("viewport.spacemouse_object", "SpaceMouse moves selection", "viewport.toolbar", Command("viewport.toggle_spacemouse_object"));
    /// Material panel → Undo (the panel's own history).
    MATERIAL_UNDO = ("material.undo", "Undo", "material_editor", Command("material.undo"));
    /// Material panel → Redo.
    MATERIAL_REDO = ("material.redo", "Redo", "material_editor", Command("material.redo"));
    /// Material panel → Reload from disk (drops the panel's unsaved edits).
    MATERIAL_RELOAD = ("material.reload", "Reload from disk", "material_editor", Command("material.reload"));
    /// Terrain panel → Level terrain → Retry (rebuild after a failed load).
    TERRAIN_RETRY = ("terrain.retry_level_terrain", "Retry", "terrain_panel", Command("terrain.retry_level_terrain"));
    /// Shots panel → Open (the path row's `.shots.ron`, ADR-8730).
    SHOTS_OPEN = ("shots.open", "Open", "shot_panel", Method("editor.shot_panel_open"));
    /// Shots panel → Save (also Ctrl+S over the panel, ADR-8730).
    SHOTS_SAVE = ("shots.save", "Save", "shot_panel", Method("editor.shot_panel_save"));
    /// Shots panel → Edit player's shots (a sequence player's own list as the document, ADR-8940).
    SHOTS_ADOPT = ("shots.adopt", "Edit player's shots", "shot_panel", Method("editor.shot_panel_adopt"));
    /// Unsaved-changes prompt → Save and exit (an agent saves with `editor.save_level`, then
    /// `agent.shutdown`).
    CLOSE_SAVE_EXIT = ("close.save_and_exit", "Save and exit", "shell.close", Confirm("agent.shutdown"));
    /// Unsaved-changes prompt → Discard and exit.
    CLOSE_DISCARD_EXIT = ("close.discard_and_exit", "Discard and exit", "shell.close", Confirm("agent.shutdown"));
    /// Unsaved-changes prompt → Cancel.
    CLOSE_CANCEL = ("close.cancel", "Cancel", "shell.close", ActionPath::ViewOnly);
    /// Content Browser row menu → Import settings… (ADR-7469).
    CONTENT_IMPORT_SETTINGS = ("content.import_settings", "Import settings…", "content_browser", Method("editor.import_settings_open"));
    /// Import settings panel → Apply (write the `.meta` and cook once).
    IMPORT_SETTINGS_APPLY = ("import_settings.apply", "Apply", "import_settings", Method("editor.import_settings_apply"));
    /// Import settings panel → Revert (drop the unsaved edits).
    IMPORT_SETTINGS_REVERT = ("import_settings.revert", "Revert", "import_settings", Method("editor.import_settings_revert"));
    /// Import settings panel → a field's Reset button (the importer default in every edited source; ADR-7744).
    IMPORT_SETTINGS_FIELD_RESET = ("import_settings.field_reset", "Reset", "import_settings", Method("editor.import_settings_edit"));
    /// Asset viewer → UV0 overlay (`editor.view_asset { overlay: "uv" }`).
    VIEWER_OVERLAY_UV = ("asset_viewer.overlay_uv", "UV0", "asset_viewer", Method("editor.view_asset"));
    /// Asset viewer → UV1 overlay (`editor.view_asset { overlay: "uv1" }`).
    VIEWER_OVERLAY_UV1 = ("asset_viewer.overlay_uv1", "UV1", "asset_viewer", Method("editor.view_asset"));
    /// Asset viewer → vertex normals overlay (`editor.view_asset { overlay: "normals" }`).
    VIEWER_OVERLAY_NORMALS = ("asset_viewer.overlay_normals", "Normals", "asset_viewer", Method("editor.view_asset"));
    /// Asset viewer → collision overlay (`editor.view_asset { overlay: "collision" }`).
    VIEWER_OVERLAY_COLLISION = ("asset_viewer.overlay_collision", "Collision", "asset_viewer", Method("editor.view_asset"));
    /// Outliner row menu → Create prefab from selection… (opens the file dialog; ADR-7468).
    OUTLINER_CREATE_PREFAB = ("outliner.create_prefab", "Create prefab from selection…", "outliner", Method("editor.create_prefab"));
    /// Create prefab dialog → Create.
    OUTLINER_CREATE_PREFAB_CONFIRM = ("outliner.create_prefab_confirm", "Create prefab", "outliner.create_prefab", Method("editor.create_prefab"));
    /// Create prefab dialog → Cancel.
    OUTLINER_CREATE_PREFAB_CANCEL = ("outliner.create_prefab_cancel", "Cancel", "outliner.create_prefab", ActionPath::ViewOnly);
    /// Create → Player start (`editor.create_entity { kind: "player_start" }`; ADR-7468).
    CREATE_PLAYER_START = ("create.player_start", "Player start", "shell.create", Method("editor.create_entity"));
    /// Create → Trigger volume (a sensor box collider).
    CREATE_TRIGGER_VOLUME = ("create.trigger_volume", "Trigger volume", "shell.create", Method("editor.create_entity"));
    /// Create → Point light.
    CREATE_POINT_LIGHT = ("create.point_light", "Point light", "shell.create", Method("editor.create_entity"));
    /// Create → Spot light.
    CREATE_SPOT_LIGHT = ("create.spot_light", "Spot light", "shell.create", Method("editor.create_entity"));
    /// Create → Directional light.
    CREATE_DIRECTIONAL_LIGHT = ("create.directional_light", "Directional light", "shell.create", Method("editor.create_entity"));
    /// Create → Camera.
    CREATE_CAMERA = ("create.camera", "Camera", "shell.create", Method("editor.create_entity"));
    /// Viewport toolbar → Show → Navigation (`editor.set_viewport { navigation }`).
    VIEW_SHOW_NAVIGATION = ("viewport.show_navigation", "Navigation", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Resolution (the resolution preview frame; `editor.viewport_resolution_preview`, ADR-7744).
    VIEW_RESOLUTION_PREVIEW = ("viewport.resolution_preview", "Resolution", "viewport.toolbar", Method("editor.viewport_resolution_preview"));
    /// File → New script… (the New script wizard, `editor.script_wizard { open: true }`; ADR-7475).
    FILE_NEW_SCRIPT = ("file.new_script", "New script…", "shell.file", Method("editor.script_wizard"));
    /// File → Save all: opens the Save all dialog (`editor.save_all { dialog: true }`, ADR-7822).
    FILE_SAVE_ALL = ("file.save_all", "Save all", "shell.file", Method("editor.save_all"));
    /// File → Recent (`editor.menu_invoke { path: "File/Recent/<n>" }`).
    FILE_RECENT = ("file.recent", "Recent", "shell.file", Method("editor.menu_invoke"));
    /// File → Package for platform… (the dialog; `editor.package_start`).
    FILE_PACKAGE = ("file.package", "Package for platform…", "shell.file", Method("editor.package_start"));
    /// File → Exit (`editor.menu_invoke { path: "File/Exit" }`).
    FILE_EXIT = ("file.exit", "Exit", "shell.file", Method("editor.menu_invoke"));
    /// Edit → Cut (`editor.menu_invoke { path: "Edit/Cut" }`).
    EDIT_CUT = ("edit.cut", "Cut", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Copy.
    EDIT_COPY = ("edit.copy", "Copy", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Paste.
    EDIT_PASTE = ("edit.paste", "Paste", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Duplicate.
    EDIT_DUPLICATE = ("edit.duplicate", "Duplicate (Ctrl+D)", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Delete.
    EDIT_DELETE = ("edit.delete", "Delete", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Select all.
    EDIT_SELECT_ALL = ("edit.select_all", "Select all", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Paste as child (`editor.paste { into }`, or `editor.menu_invoke { path: "Edit/Paste as child" }`).
    EDIT_PASTE_AS_CHILD = ("edit.paste_as_child", "Paste as child", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Paste at original position (`editor.paste { at_original: true }`).
    EDIT_PASTE_AT_ORIGINAL = ("edit.paste_at_original", "Paste at original position", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Paste as sibling (`editor.paste { sibling_of }`, or `editor.menu_invoke { path: "Edit/Paste as sibling" }`).
    EDIT_PASTE_AS_SIBLING = ("edit.paste_as_sibling", "Paste as sibling", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Paste replacing selection (`editor.paste { replace }`, or `editor.menu_invoke { path: "Edit/Paste replacing selection" }`).
    EDIT_PASTE_REPLACING = ("edit.paste_replacing", "Paste replacing selection", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Copy attributes (`editor.copy_attributes`, or `editor.menu_invoke { path: "Edit/Copy attributes" }`).
    EDIT_COPY_ATTRIBUTES = ("edit.copy_attributes", "Copy attributes", "shell.edit", Method("editor.menu_invoke"));
    /// Edit → Paste attributes… (the dialog; `editor.menu_invoke { path: "Edit/Paste attributes" }`).
    EDIT_PASTE_ATTRIBUTES = ("edit.paste_attributes", "Paste attributes…", "shell.edit", Method("editor.menu_invoke"));
    /// Paste attributes dialog → Paste (`editor.paste_attributes`).
    PASTE_ATTRIBUTES_APPLY = ("paste_attributes.apply", "Paste", "paste_attributes", Method("editor.paste_attributes"));
    /// Paste attributes dialog → Cancel.
    PASTE_ATTRIBUTES_CANCEL = ("paste_attributes.cancel", "Cancel", "paste_attributes", ActionPath::ViewOnly);
    /// Tools → Rebuild asset database.
    TOOLS_REBUILD_ASSET_DB = ("tools.rebuild_asset_db", "Rebuild asset database", "shell.tools", Method("editor.rebuild_asset_db"));
    /// Tools → Open code editor (spec 19 § 5; `editor.open_code_editor`).
    TOOLS_OPEN_CODE_EDITOR = ("tools.open_code_editor", "Open code editor", "shell.tools", Method("editor.open_code_editor"));
    /// Tools → Clear caches… (opens the confirm window; `editor.clear_caches { confirm: true }`).
    TOOLS_CLEAR_CACHES = ("tools.clear_caches", "Clear caches…", "shell.tools", Confirm("editor.clear_caches"));
    /// Clear caches confirm window → Clear caches.
    TOOLS_CLEAR_CACHES_CONFIRM = ("tools.clear_caches_confirm", "Clear caches", "shell.tools", Confirm("editor.clear_caches"));
    /// Clear caches confirm window → Cancel.
    TOOLS_CLEAR_CACHES_CANCEL = ("tools.clear_caches_cancel", "Cancel", "shell.tools", ActionPath::ViewOnly);
    /// Play toolbar and menu → Simulate (`editor.play { mode: "simulate" }`).
    PLAY_SIMULATE = ("play.simulate", "▶ Simulate", "shell.play", Method("editor.play"));
    /// Play → Players → n players (`editor.play { players: n }`).
    PLAY_PLAYERS = ("play.players", "Players", "shell.play", Method("editor.play"));
    /// Help → Documentation (`editor.help_open { topic: "documentation" }`).
    HELP_DOCUMENTATION = ("help.documentation", "Documentation", "shell.help", Method("editor.help_open"));
    /// Help → Agent guide (`editor.help_open { topic: "agent_guide" }`).
    HELP_AGENT_GUIDE = ("help.agent_guide", "Agent guide", "shell.help", Method("editor.help_open"));
    /// Help → Glossary (`editor.help_open { topic: "glossary" }`).
    HELP_GLOSSARY = ("help.glossary", "Glossary", "shell.help", Method("editor.help_open"));
    /// Help → About Regia Engine (`editor.about { open: true }`).
    HELP_ABOUT = ("help.about", "About Regia Engine", "shell.help", Method("editor.about"));
    /// Help → Copy system information (`editor.system_info`; the UI copies its `text`).
    HELP_COPY_SYSTEM_INFO = ("help.copy_system_info", "Copy system information", "shell.help", Method("editor.system_info"));
    /// Help → Report a bug… (`editor.bug_report`: a local Markdown file; nothing is sent).
    HELP_REPORT_BUG = ("help.report_bug", "Report a bug…", "shell.help", Method("editor.bug_report"));
    /// About window → License (opens LICENSE in the OS viewer; `editor.about` answers its path).
    HELP_ABOUT_LICENSE = ("help.about_license", "License", "shell.help", ActionPath::ViewOnly);
    /// About window → Third-party notices (opens THIRD_PARTY_NOTICES.md; `editor.about` answers its path).
    HELP_ABOUT_NOTICES = ("help.about_notices", "Third-party notices", "shell.help", ActionPath::ViewOnly);
    /// Package for platform window → Package.
    PACKAGE_START = ("package.start", "Package", "package_dialog", Method("editor.package_start"));
    /// Package for platform window → Open log (the log path is `editor.package_status`'s `log`).
    PACKAGE_OPEN_LOG = ("package.open_log", "Open log", "package_dialog", ActionPath::ViewOnly);
    /// Package for platform window → Show in folder (the artifact is `editor.package_status`'s).
    PACKAGE_SHOW_OUTPUT = ("package.show_output", "Show in folder", "package_dialog", ActionPath::ViewOnly);
    /// Project Settings → Icon → Choose icon… (`editor.project_icon { path }`).
    PROJECT_ICON_CHOOSE = ("project_settings.icon_choose", "Choose icon…", "project_settings", OsDialog("editor.project_icon"));
    /// Icon pick confirm → Replace icon (`editor.project_icon { path }`; overwrites the current icon).
    ICON_PICK_REPLACE = ("project_settings.icon_replace", "Replace icon", "project_settings", Method("editor.project_icon"));
    /// Icon pick confirm → Keep current (the existing icon stays).
    ICON_PICK_KEEP = ("project_settings.icon_keep", "Keep current", "project_settings", ActionPath::ViewOnly);
    /// Inspector → a component header's context menu and body → `Remove <component>` (ADR-7472).
    INSPECTOR_REMOVE_COMPONENT = ("inspector.remove_component", "Remove component", "inspector", Method("editor.remove_component"));
    /// Inspector → a component's Manual button and its header menu item: the component's manual page at its section (`editor.help_context { field: { component }, open }`).
    INSPECTOR_OPEN_MANUAL = ("inspector.open_manual", "Open the manual", "inspector", Method("editor.help_context"));
    /// Preferences → Project tab → identity-key Revert confirmation → Reset (`editor.project_settings_set { reset_keys, confirm_identity: true }`).
    PREFS_IDENTITY_RESET_CONFIRM = ("prefs.identity_reset_confirm", "Reset", "preferences", Confirm("editor.project_settings_set"));
    /// Preferences → Project tab → identity-key Revert confirmation → Cancel.
    PREFS_IDENTITY_RESET_CANCEL = ("prefs.identity_reset_cancel", "Cancel", "preferences", ActionPath::ViewOnly);
    /// Abilities inspector → asset editor → Advanced: the raw RON text instead of the typed form (ADR-7472).
    ABILITIES_ASSET_ADVANCED = ("abilities.asset_advanced", "Advanced (raw text)", "abilities_panel", ActionPath::ViewOnly);
    /// Output Log launch bar → Launch standalone (ADR-8980).
    LAUNCH_STANDALONE = ("launch.standalone", "Launch standalone", "launch_bar", Method("editor.launch"));
    /// Output Log launch bar → Launch on device (`editor.launch { target: "android" }`).
    LAUNCH_ANDROID = ("launch.android", "Launch on device", "launch_bar", Method("editor.launch"));
    /// Output Log launch bar → Stop the launch.
    LAUNCH_STOP = ("launch.stop", "Stop launch", "launch_bar", Method("editor.launch_stop"));
    /// Output Log launch bar → Reload code into the launched game (spec 20 § 7, ADR-12506).
    LAUNCH_RELOAD_CODE = ("launch.reload_code", "Reload code", "launch_bar", Method("editor.launch_reload_code"));
    /// Output Log launch bar → Toggle automatic code reload on IDE saves (`editor.launch_code_watch`, COD-01, ADR-14892).
    LAUNCH_AUTO_RELOAD_CODE = ("launch.auto_reload_code", "Auto-reload code", "launch_bar", Method("editor.launch_code_watch"));
    /// Output Log launch bar → Open first code-reload diagnostic in the code editor (`editor.log_open_link`, COD-01, ADR-14892).
    LAUNCH_OPEN_RELOAD_ERROR = ("launch.open_reload_error", "Open reload error", "launch_bar", Method("editor.log_open_link"));
    /// Output Log launch bar → Refresh devices (`adb devices -l`).
    LAUNCH_REFRESH_DEVICES = ("launch.refresh_devices", "Refresh devices", "launch_bar", Method("editor.launch_devices"));
    /// Output Log launch bar (Android) → Device screen → Start mirror (ADR-7836).
    MIRROR_START = ("launch.mirror_start", "Start mirror", "launch_bar", Method("editor.device_mirror"));
    /// Output Log launch bar (Android) → Device screen → Stop mirror (ADR-7836).
    MIRROR_STOP = ("launch.mirror_stop", "Stop mirror", "launch_bar", Method("editor.device_mirror"));
    /// Output Log launch bar (Android) → Device screen → Send tap at the X and Y fields (ADR-7836).
    MIRROR_TAP = ("launch.mirror_tap", "Send tap", "launch_bar", Method("editor.device_mirror"));
    /// Output Log launch bar → Overlays: Colliders (`editor.launch { debug_overlays }`, ADR-13225).
    LAUNCH_OVERLAY_COLLIDERS = ("launch.overlay_colliders", "Colliders", "launch_bar", Method("editor.launch"));
    /// Output Log launch bar → Overlays: Nav paths (`editor.launch { debug_overlays }`, ADR-13225).
    LAUNCH_OVERLAY_NAV_PATHS = ("launch.overlay_nav_paths", "Nav paths", "launch_bar", Method("editor.launch"));
    /// Output Log launch bar → Overlays: Avoidance (`editor.launch { debug_overlays }`, ADR-13225).
    LAUNCH_OVERLAY_AVOIDANCE = ("launch.overlay_avoidance", "Avoidance", "launch_bar", Method("editor.launch"));
    /// Output Log launch bar → Overlays: Redraw regions (`editor.launch { debug_overlays }`, ADR-13273).
    LAUNCH_OVERLAY_REDRAW_REGIONS = ("launch.overlay_redraw_regions", "Redraw regions", "launch_bar", Method("editor.launch"));
    /// Viewport toolbar → Show → Colliders (`editor.set_viewport { colliders }`, ADR-7593).
    VIEW_SHOW_COLLIDERS = ("viewport.show_colliders", "Colliders", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Colliders → Selected only (`editor.set_viewport { colliders_selected }`, ADR-13310).
    VIEW_SHOW_COLLIDERS_SELECTED = ("viewport.show_colliders_selected", "Selected only", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Light radii (`editor.set_viewport { light_radii }`, ADR-7593).
    VIEW_SHOW_LIGHT_RADII = ("viewport.show_light_radii", "Light radii", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Post volumes (`editor.set_viewport { post_volumes }`, ADR-7593).
    VIEW_SHOW_POST_VOLUMES = ("viewport.show_post_volumes", "Post volumes", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Build navigation preview (`editor.nav_preview { action: "build" }`, ADR-7593).
    VIEW_NAV_PREVIEW_BUILD = ("viewport.nav_preview_build", "Build navigation preview", "viewport.toolbar", Method("editor.nav_preview"));
    /// Viewport toolbar → Show → Clear navigation preview (`editor.nav_preview { action: "clear" }`, ADR-7593).
    VIEW_NAV_PREVIEW_CLEAR = ("viewport.nav_preview_clear", "Clear navigation preview", "viewport.toolbar", Method("editor.nav_preview"));
    /// Layers panel → Layer definitions → Create layer (ADR-7614).
    LAYERS_CREATE = ("layers.create_layer", "Create layer", "layers_panel", Method("editor.layer_create"));
    /// Layers panel → Layer definitions → Editor only (the new layer's kind).
    LAYERS_NEW_EDITOR_ONLY = ("layers.new_editor_only", "Editor only", "layers_panel", Method("editor.layer_create"));
    /// Layers panel → Layer definitions → Bind (a definition file to the open level).
    LAYERS_BIND = ("layers.bind", "Bind", "layers_panel", Method("editor.layer_bind"));
    /// Layers panel → Layer definitions → Unbind.
    LAYERS_UNBIND = ("layers.unbind", "Unbind", "layers_panel", Method("editor.layer_bind"));
    /// Layers panel → Layer definitions → Refresh (rescans assets/ for .layers.ron files).
    LAYERS_REFRESH_DEFS = ("layers.refresh_defs", "Refresh", "layers_panel", ActionPath::ViewOnly);
    /// Layers panel → a layer row's initial state (the saved state the level starts in).
    LAYERS_INITIAL = ("layers.initial", "Initial state", "layers_panel", Method("editor.layer_initial"));
    /// Layers panel → a layer row → Delete layer.
    LAYERS_DELETE = ("layers.delete_layer", "Delete layer", "layers_panel", Method("editor.layer_delete"));
    /// Layers panel → the selected placed level → Edit placed level.
    LAYERS_EDIT_PLACED = ("layers.edit_placed", "Edit placed level", "layers_panel", Method("editor.placed_edit"));
    /// Layers panel → the selected placed level → Break placed level (one undo step).
    LAYERS_BREAK_PLACED = ("layers.break_placed", "Break placed level", "layers_panel", Method("editor.break_placed"));
    /// Outliner row menu → Edit placed level.
    OUTLINER_EDIT_PLACED = ("outliner.edit_placed", "Edit placed level", "outliner", Method("editor.placed_edit"));
    /// Outliner row menu → Break placed level.
    OUTLINER_BREAK_PLACED = ("outliner.break_placed", "Break placed level", "outliner", Method("editor.break_placed"));
    /// Outliner row menu → Create variant… (a prefab instance's overrides become a variant).
    OUTLINER_CREATE_VARIANT = ("outliner.create_variant", "Create variant…", "outliner", Method("editor.create_prefab_variant"));
    /// Content Browser → a prefab's menu → Create variant… (an empty variant of it).
    CONTENT_CREATE_VARIANT = ("content.create_variant", "Create variant…", "content_browser", Method("editor.create_prefab_variant"));
    /// Content Browser → a model's menu → Open generated prefab (read-only, `editor.open_prefab`, P-166).
    CONTENT_OPEN_MODEL_PREFAB = ("content.open_model_prefab", "Open generated prefab", "content_browser", Method("editor.open_prefab"));
    /// Content Browser → a model's menu → Create prefab from model (an editable `.prefab.ron` under
    /// `assets/prefabs/`, `editor.prefab_from_model`, P-166).
    CONTENT_PREFAB_FROM_MODEL = ("content.prefab_from_model", "Create prefab from model", "content_browser", Method("editor.prefab_from_model"));
    /// Create variant dialog → Create.
    VARIANT_CREATE_CONFIRM = ("prefab_variant.create_confirm", "Create variant", "prefab_variant_dialog", Method("editor.create_prefab_variant"));
    /// Create variant dialog → Cancel.
    VARIANT_CREATE_CANCEL = ("prefab_variant.create_cancel", "Cancel", "prefab_variant_dialog", ActionPath::ViewOnly);
    /// Inspector → the override marker beside a field → Revert override (`editor.prefab_override { action: "revert" }`; ADR-7744).
    INSPECTOR_OVERRIDE_REVERT = ("inspector.override_revert", "Revert override", "inspector", Method("editor.prefab_override"));
    /// Inspector → the override marker beside a field → Apply to prefab (`editor.prefab_override { action: "apply" }`; ADR-7744).
    INSPECTOR_OVERRIDE_APPLY = ("inspector.override_apply", "Apply to prefab", "inspector", Method("editor.prefab_override"));
    /// Inspector → a variant instance's overridden field → Clear override.
    INSPECTOR_CLEAR_VARIANT_OVERRIDE = ("inspector.clear_variant_override", "Clear override", "inspector", Method("editor.set_variant_override"));
    /// Create → Reflection capture (a `LocalCapture` box at the focus point; ADR-7592).
    CREATE_REFLECTION_CAPTURE = ("create.reflection_capture", "Reflection capture", "shell.create", Method("editor.create_entity"));
    /// Create → Audio emitter (a default `AudioEmitter`; ADR-7741).
    CREATE_AUDIO_EMITTER = ("create.audio_emitter", "Audio emitter", "shell.create", Method("editor.create_entity"));
    /// Create → Rect light (a default `RectLight`, aimed at the floor).
    CREATE_RECT_LIGHT = ("create.rect_light", "Rect light", "shell.create", Method("editor.create_entity"));
    /// Create → Tube light (a default `TubeLight`).
    CREATE_TUBE_LIGHT = ("create.tube_light", "Tube light", "shell.create", Method("editor.create_entity"));
    /// Create → Decal (a `StaticDecal` naming the built-in `scorch` prefab).
    CREATE_DECAL = ("create.decal", "Decal", "shell.create", Method("editor.create_entity"));
    /// Create → Post-process volume (a default `PostVolume`: a 2 m box with no overrides).
    CREATE_POST_PROCESS_VOLUME = ("create.post_process_volume", "Post-process volume", "shell.create", Method("editor.create_entity"));
    /// Create → Spline (a `Spline` of two points, 4 m apart along local X).
    CREATE_SPLINE = ("create.spline", "Spline", "shell.create", Method("editor.create_entity"));
    /// Create → Nav link (a default `NavLinkAnchor`).
    CREATE_NAV_LINK = ("create.nav_link", "Nav link", "shell.create", Method("editor.create_entity"));
    /// Create → Smart object (a default `SmartObject` with no definition).
    CREATE_SMART_OBJECT = ("create.smart_object", "Smart object", "shell.create", Method("editor.create_entity"));
    /// Create → Water plane (a still 10 x 10 m `WaterBody` plane centered on the focus point; ADR-12507).
    CREATE_WATER_PLANE = ("create.water_plane", "Water plane", "shell.create", Method("editor.create_entity"));
    /// Create → Fog volume (a default `FogVolumeComponent`: a 4 m box of density 0.05; ADR-12507).
    CREATE_FOG_VOLUME = ("create.fog_volume", "Fog volume", "shell.create", Method("editor.create_entity"));
    /// Tools → Bake reflection captures (a cancellable editor job writing the level's `.fcap`; ADR-7592).
    TOOLS_BAKE_CAPTURES = ("tools.bake_captures", "Bake reflection captures", "shell.tools", Method("editor.bake_captures"));
    /// The Bake reflection captures progress row's Cancel (`editor.cancel_task { id: "bake_captures" }`).
    TOOLS_BAKE_CAPTURES_CANCEL = ("tools.bake_captures_cancel", "Cancel", "capture_bake", Method("editor.cancel_task"));
    /// Import settings → the running Apply's Cancel (`editor.cancel_job { id: "import_settings:<n>" }`, ADR-7664).
    IMPORT_SETTINGS_APPLY_CANCEL = ("import_settings.apply_cancel", "Cancel", "import_settings", Method("editor.cancel_job"));
    /// Viewport toolbar → Show → Cancel navigation preview, while a bake runs (`editor.nav_preview { action: "cancel" }`, ADR-7664).
    VIEW_NAV_PREVIEW_CANCEL = ("viewport.nav_preview_cancel", "Cancel navigation preview", "viewport.toolbar", Method("editor.nav_preview"));
    /// Content Browser → a folder's menu → Validate folder (`editor.problems_panel { run: true, folder }`, ADR-7725).
    CONTENT_FOLDER_VALIDATE = ("content.folder_validate", "Validate folder", "content_browser", Method("editor.problems_panel"));
    /// Content Browser → a folder's menu → Reference graph (`editor.reference_graph_panel { action: "open", folder }`, ADR-7725).
    CONTENT_FOLDER_REFERENCE_GRAPH = ("content.folder_reference_graph", "Reference graph", "content_browser", Method("editor.reference_graph_panel"));
    /// Content Browser → a folder's menu → Size map (`editor.size_map_panel { folder }`, ADR-7725).
    CONTENT_FOLDER_SIZE_MAP = ("content.folder_size_map", "Size map", "content_browser", Method("editor.size_map_panel"));
    /// Content Browser → a folder's menu → Audit to CSV (`editor.asset_audit { source: "registry", folder }`, ADR-7725).
    CONTENT_FOLDER_AUDIT = ("content.folder_audit", "Audit to CSV", "content_browser", Method("editor.asset_audit"));
    /// Sequence → Render movie… (the dialog; ADR-7726).
    SEQUENCE_RENDER_MOVIE = ("sequence.render_movie", "Render movie…", "shell.sequence", Method("editor.render_movie"));
    /// Render movie dialog → Render (a cancellable editor job running `render.out_job`).
    RENDER_MOVIE_START = ("render_movie.start", "Render", "render_movie_dialog", Method("editor.render_movie"));
    /// Render movie dialog → Cancel, while it renders (`editor.cancel_task { id: "render_movie" }`).
    RENDER_MOVIE_CANCEL = ("render_movie.cancel", "Cancel", "render_movie_dialog", Method("editor.cancel_task"));
    /// Sequence → Render Queue (opens the dockable Render Queue panel, ADR-14896).
    SEQUENCE_RENDER_QUEUE = ("sequence.render_queue", "Render Queue", "shell.sequence", Method("editor.render_queue_state"));
    /// Render Queue panel → Load (`.render_queue.ron` into working copy).
    RENDER_QUEUE_LOAD = ("render_queue.load", "Load", "render_queue", Method("editor.render_queue_load"));
    /// Render Queue panel → Save (working copy atomically to `.render_queue.ron`).
    RENDER_QUEUE_SAVE = ("render_queue.save", "Save", "render_queue", Method("editor.render_queue_save"));
    /// Render Queue panel → Render all (run enabled jobs in order).
    RENDER_QUEUE_START = ("render_queue.start", "Render all", "render_queue", Method("editor.render_queue_start"));
    /// Render Queue panel → Cancel (stop running job at frame boundary and cancel remaining jobs).
    RENDER_QUEUE_CANCEL = ("render_queue.cancel", "Cancel", "render_queue", Method("editor.render_queue_cancel"));
    /// Render Queue panel → Add sequence (`.seq.ron`).
    RENDER_QUEUE_ADD_SEQUENCE = ("render_queue.add_sequence", "Add sequence", "render_queue", Method("editor.render_queue_edit"));
    /// Render Queue panel → Add job (`.render_job.ron`).
    RENDER_QUEUE_ADD_JOB = ("render_queue.add_job", "Add job", "render_queue", Method("editor.render_queue_edit"));
    /// Render Queue panel → Move job up.
    RENDER_QUEUE_MOVE_UP = ("render_queue.move_up", "Up", "render_queue", Method("editor.render_queue_edit"));
    /// Render Queue panel → Move job down.
    RENDER_QUEUE_MOVE_DOWN = ("render_queue.move_down", "Down", "render_queue", Method("editor.render_queue_edit"));
    /// Render Queue panel → Duplicate job.
    RENDER_QUEUE_DUPLICATE = ("render_queue.duplicate", "Duplicate", "render_queue", Method("editor.render_queue_edit"));
    /// Render Queue panel → Remove job.
    RENDER_QUEUE_REMOVE = ("render_queue.remove", "Remove", "render_queue", Method("editor.render_queue_edit"));
    /// Sequence Curves panel → Restore on stop (`.seq.ron` `restore_on_stop`, one undo step).
    SEQ_RESTORE_ON_STOP = ("seq.restore_on_stop", "Restore on stop", "seq_curve_panel", Method("editor.seq_restore_on_stop"));
    /// Shots panel → position or rotation track → Add key at playhead.
    SHOTS_POSE_KEY_ADD = ("shots.pose_key_add", "Add key at playhead", "shot_panel", Method("editor.shot_panel_edit"));
    /// Shots panel → position or rotation track → Delete key.
    SHOTS_POSE_KEY_DELETE = ("shots.pose_key_delete", "Delete key", "shot_panel", Method("editor.shot_panel_edit"));
    /// Abilities inspector → asset editor → Undo (`editor.abilities_panel_asset { undo: true }`).
    ABILITIES_ASSET_UNDO = ("abilities.asset_undo", "Undo", "abilities_panel", Method("editor.abilities_panel_asset"));
    /// Abilities inspector → asset editor → Redo (`editor.abilities_panel_asset { redo: true }`).
    ABILITIES_ASSET_REDO = ("abilities.asset_redo", "Redo", "abilities_panel", Method("editor.abilities_panel_asset"));
    /// Viewport toolbar → Tools → Surface snap while dragging (`editor.placement_options { surface_snap }`, ADR-7756).
    VIEW_SURFACE_SNAP = ("viewport.surface_snap", "Surface snap while dragging", "viewport.toolbar", Method("editor.placement_options"));
    /// Viewport toolbar → Tools → Align to surface while snapping (`editor.placement_options { surface_align }`, ADR-7756).
    VIEW_SURFACE_ALIGN = ("viewport.surface_align", "Align to surface while snapping", "viewport.toolbar", Method("editor.placement_options"));
    /// Viewport toolbar → Tools → Keep the resting offset while snapping (`editor.placement_options { surface_rest }`).
    VIEW_SURFACE_REST = ("viewport.surface_rest", "Keep the resting offset while snapping", "viewport.toolbar", Method("editor.placement_options"));
    /// Inspector header → the lock toggle: stay on this entity while the selection changes (`editor.inspector_lock`).
    INSPECTOR_LOCK = ("inspector.lock", "\u{1f512} Lock", "inspector", Method("editor.inspector_lock"));
    /// Inspector header → Open pinned inspector: a floating Inspector locked to the entity (`editor.inspector_open_pinned`).
    INSPECTOR_OPEN_PINNED = ("inspector.open_pinned", "Open pinned inspector", "inspector", Method("editor.inspector_open_pinned"));
    /// Pinned Inspector window → Move to own window / Move into the editor window: its own OS window or inside the editor window (`editor.inspector_open_pinned { os_window }`).
    INSPECTOR_PINNED_OS_WINDOW = ("inspector.pinned_os_window", "Move to own window", "inspector", Method("editor.inspector_open_pinned"));
    /// Pinned Inspector window → Compare / Differences only: align rows across two pinned Inspectors and highlight differing values (`editor.inspector_compare`, ADR-13690).
    INSPECTOR_PINNED_COMPARE = ("inspector.pinned_compare", "Compare", "inspector", Method("editor.inspector_compare"));
    /// Inspector header → Modified only: hide fields equal to their default (`editor.inspect_selection { modified_only }`).
    INSPECTOR_MODIFIED_ONLY = ("inspector.modified_only", "Modified only", "inspector", Method("editor.inspect_selection"));
    /// Inspector header → Differs only: with several entities selected, hide fields whose value is the same on every holder (`editor.inspect_selection { differs_only }`).
    INSPECTOR_DIFFERS_ONLY = ("inspector.differs_only", "Differs only", "inspector", Method("editor.inspect_selection"));
    /// Inspector category disclosure for advanced fields (`editor.inspect_selection { show_advanced }`).
    INSPECTOR_ADVANCED_FIELDS = ("inspector.advanced_fields", "Advanced fields", "inspector", Method("editor.inspect_selection"));
    /// Inspector → a field label's context menu → Pin to top / Unpin from top (`editor.inspector_pin`).
    INSPECTOR_PIN_FIELD = ("inspector.pin_field", "Pin to top", "inspector", Method("editor.inspector_pin"));
    /// Inspector → Add component… and the picker's rows (`editor.add_component`; the list is `editor.component_types`).
    INSPECTOR_ADD_COMPONENT = ("inspector.add_component", "Add component…", "inspector", Method("editor.add_component"));
    /// View → Maximize panel (Ctrl+Space; ADR-7753).
    VIEW_MAXIMIZE_PANEL = ("view.maximize_panel", "Maximize panel (Ctrl+Space)", "shell.view", Command("view.maximize_panel"));
    /// View → Full-screen viewport (F11; ADR-7753).
    VIEW_FULLSCREEN_VIEWPORT = ("view.fullscreen_viewport", "Full-screen viewport (F11)", "shell.view", Command("view.fullscreen_viewport"));
    /// View → Workspace → (one per workspace), and the toolbar switcher (ADR-7753).
    VIEW_WORKSPACE = ("view.workspace", "Workspace", "shell.view", Method("editor.workspace_set"));
    /// View → Layouts → Save, a layout, Rename, Delete (ADR-7753).
    VIEW_NAMED_LAYOUTS = ("view.named_layouts", "Layouts", "shell.view", Method("editor.layout_save_named"));
    /// View → Layouts → Export… beside each saved layout: writes it to a file (ADR-13290).
    VIEW_LAYOUT_EXPORT = ("view.layout_export", "Export…", "shell.view", OsDialog("editor.layout_export"));
    /// View → Layouts → Import…: saves a layout file under a name (ADR-13290).
    VIEW_LAYOUT_IMPORT = ("view.layout_import", "Import…", "shell.view", OsDialog("editor.layout_import"));
    /// View → Panels → (one per panel) (ADR-7753).
    VIEW_PANELS = ("view.panels", "Panels", "shell.view", Method("editor.layout_apply"));
    /// View → Feature profile → (one per profile) (ADR-7753).
    VIEW_FEATURE_PROFILE = ("view.feature_profile", "Feature profile", "shell.view", Method("editor.feature_profile_set"));
    /// Status bar → Content: toggles the content drawer (ADR-7754).
    STATUS_CONTENT_DRAWER = ("status.content_drawer", "Content", "status_bar", Command("view.content_drawer"));
    /// Status bar → Log: toggles the log drawer with the console line (ADR-7754).
    STATUS_LOG_DRAWER = ("status.log_drawer", "Log", "status_bar", Command("view.log_drawer"));
    /// Status bar → Unsaved: N: File ▸ Save all (ADR-7754).
    STATUS_SAVE_ALL = ("status.save_all", "Unsaved", "status_bar", Method("editor.menu_invoke"));
    /// Status bar → Jobs: N → Cancel on a job's row (ADR-7754; `bake_gi` is `editor.bake_gi_cancel`).
    STATUS_JOB_CANCEL = ("status.job_cancel", "Cancel", "status_bar", Method("editor.cancel_task"));
    /// Status bar → Trace: starts or stops the trace recording (ADR-7754).
    STATUS_TRACE = ("status.trace", "Trace", "status_bar", Method("editor.trace_record"));
    /// Status bar → Problems: N: opens the Problems tab (ADR-7754).
    STATUS_PROBLEMS = ("status.problems", "Problems", "status_bar", Command("window.open_problems"));
    /// Status bar → Asset jobs: N: opens the Asset Jobs window (KI-ED-046, ADR-10190).
    STATUS_ASSET_JOBS = ("status.asset_jobs", "Asset jobs", "status_bar", Command("window.asset_jobs"));
    /// A drawer's Dock: closes it and opens its panel as a tab (ADR-7754).
    DRAWER_DOCK = ("drawer.dock", "Dock", "drawer", Method("editor.drawer"));
    /// A drawer's Close (ADR-7754).
    DRAWER_CLOSE = ("drawer.close", "Close", "drawer", Method("editor.drawer"));
    /// Main toolbar → Quick settings → Snap (the viewport toolbar's Snap, ADR-7754).
    QUICK_SNAP = ("quick.snap", "Snap", "quick_settings", Method("editor.set_snap"));
    /// Main toolbar → Quick settings → Realtime viewport (ADR-7754).
    QUICK_REALTIME = ("quick.realtime", "Realtime viewport", "quick_settings", Command("view.toggle_realtime"));
    /// Main toolbar → Quick settings → Grid (the viewport's Show menu, ADR-7754).
    QUICK_SHOW_GRID = ("quick.show_grid", "Grid", "quick_settings", Method("editor.set_viewport"));
    /// Main toolbar → Quick settings → Icons (ADR-7754).
    QUICK_SHOW_ICONS = ("quick.show_icons", "Icons", "quick_settings", Method("editor.set_viewport"));
    /// Main toolbar → Quick settings → Bounds (ADR-7754).
    QUICK_SHOW_BOUNDS = ("quick.show_bounds", "Bounds", "quick_settings", Method("editor.set_viewport"));
    /// Main toolbar → Quick settings → Colliders (ADR-7754).
    QUICK_SHOW_COLLIDERS = ("quick.show_colliders", "Colliders", "quick_settings", Method("editor.set_viewport"));
    /// Main toolbar → Quick settings → Stats (ADR-7754).
    QUICK_SHOW_STATS = ("quick.show_stats", "Stats", "quick_settings", Method("editor.set_viewport"));
    /// Main toolbar → Quick settings → Preview sun and sky (ADR-7754).
    QUICK_PREVIEW_SUN = ("quick.preview_sun", "Preview sun and sky", "quick_settings", Method("editor.set_viewport"));
    /// Main toolbar → Quick settings → Autosave (Preferences ▸ Autosave interval, ADR-7754).
    QUICK_AUTOSAVE = ("quick.autosave", "Autosave", "quick_settings", Method("editor.prefs_set"));
    /// Main toolbar → Quick settings → Play button default (ADR-13366).
    QUICK_PLAY_DEFAULT = ("quick.play_default", "Play button default", "quick_settings", Method("editor.play_mode"));
    /// Quick settings and Show → Preview sun and sky… (ADR-13270): opens the popup that aims the
    /// preview sun, `editor.preview_sun { open: true }`.
    PREVIEW_SUN_OPEN = ("preview_sun.open", "Preview sun and sky…", "preview_sun", Method("editor.preview_sun"));
    /// Preview sun and sky popup → Reset: `editor.preview_sun { reset: true }`.
    PREVIEW_SUN_RESET = ("preview_sun.reset", "Reset", "preview_sun", Method("editor.preview_sun"));
    /// Preview sun and sky popup → Add to level (one undo step): `editor.preview_sun_add`.
    PREVIEW_SUN_ADD = ("preview_sun.add", "Add to level", "preview_sun", Method("editor.preview_sun_add"));
    /// Console Variables → move a variable up the list (ADR-13366).
    CONSOLE_VARS_MOVE_UP = ("console_vars.move_up", "Move up", "console_vars", Method("editor.console_var_edit"));
    /// Console Variables → move a variable down the list.
    CONSOLE_VARS_MOVE_DOWN = ("console_vars.move_down", "Move down", "console_vars", Method("editor.console_var_edit"));
    /// Console Variables → park or unpark a variable (its value set aside, the default in force).
    CONSOLE_VARS_PARK = ("console_vars.park", "Park", "console_vars", Method("editor.console_var_edit"));
    /// Content Browser → Edit UV layout on a `.model.ron` or mesh asset (ADR-14893).
    CONTENT_EDIT_UV_LAYOUT = ("content.edit_uv_layout", "Edit UV layout", "content.menu", Method("editor.uv_open"));
    /// UV Editor → convert read-only imported mesh to an editable model document (ADR-14893).
    UV_CONVERT_MODEL = ("uv.convert_model", "Convert to model document", "uv_editor", Method("editor.uv_open"));
    /// UV Editor → select active UV channel.
    UV_CHANNEL_SELECT = ("uv.channel_select", "Select UV channel", "uv_editor", Method("editor.uv_view"));
    /// UV Editor → add a new UV channel.
    UV_CHANNEL_ADD = ("uv.channel_add", "Add channel", "uv_editor", Method("editor.uv_channel"));
    /// UV Editor → copy active UV channel.
    UV_CHANNEL_COPY = ("uv.channel_copy", "Copy channel", "uv_editor", Method("editor.uv_channel"));
    /// UV Editor → delete active UV channel (channel 0 refused).
    UV_CHANNEL_DELETE = ("uv.channel_delete", "Delete channel", "uv_editor", Method("editor.uv_channel"));
    /// UV Editor → promote active UV channel to channel 0 (render channel).
    UV_CHANNEL_SET_RENDER = ("uv.channel_set_render", "Set render", "uv_editor", Method("editor.uv_channel"));
    /// UV Editor → save model document to `.model.ron`.
    UV_SAVE = ("uv.save", "Save .model.ron", "uv_editor", Method("editor.uv_save"));
    /// UV Editor → toggle 2D view display or selection mode.
    UV_VIEW_TOGGLE = ("uv.view_toggle", "UV view option", "uv_editor", Method("editor.uv_view"));
    /// UV Editor → cut seams along selected edges.
    UV_SEAM_CUT = ("uv.seam_cut", "Cut seams", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → sew split edges together.
    UV_SEAM_SEW = ("uv.seam_sew", "Sew seams", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → mark selected edges as seams.
    UV_SEAM_MARK = ("uv.seam_mark", "Mark seams", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → clear seams.
    UV_SEAM_CLEAR = ("uv.seam_clear", "Clear seams", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → extract seams from UV island boundaries.
    UV_SEAM_FROM_ISLANDS = ("uv.seam_from_islands", "Seams from islands", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → split selected triangles into their own island.
    UV_SPLIT_TRIANGLES = ("uv.split_triangles", "Split triangles", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → split bowtie vertices across islands.
    UV_SPLIT_BOWTIES = ("uv.split_bowties", "Split bowties", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → auto unwrap and pack active UV channel.
    UV_AUTO_UNWRAP = ("uv.auto_unwrap", "Auto unwrap", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → re-flatten selected islands keeping seams.
    UV_UNWRAP_ISLANDS = ("uv.unwrap_islands", "Unwrap islands", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → project selection (planar, box or cylinder).
    UV_PROJECT = ("uv.project", "Project UVs", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → pack islands (repack, fit or stack).
    UV_PACK = ("uv.pack", "Pack islands", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → align UV islands or vertices.
    UV_ALIGN = ("uv.align", "Align UVs", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → distribute UV islands evenly.
    UV_DISTRIBUTE = ("uv.distribute", "Distribute UVs", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → apply numeric UV transform.
    UV_TRANSFORM_APPLY = ("uv.transform_apply", "Apply transform", "uv_editor", Method("editor.uv_edit"));
    /// UV Editor → clear all editor-only level UV preview overrides.
    UV_PREVIEW_CLEAR = ("uv.preview_clear", "Clear previews", "uv_editor", Method("editor.preview_material"));
    /// Viewport toolbar → Orbit selection (ADR-7755): `editor.set_viewport { orbit_selection }`.
    VIEWPORT_ORBIT_SELECTION = ("viewport.orbit_selection", "Orbit selection", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Follow selection (ADR-14911): `editor.pane_camera_mode { follow_selection }`.
    VIEWPORT_FOLLOW_SELECTION = ("viewport.follow_selection", "Follow selection", "viewport.toolbar", Method("editor.pane_camera_mode"));
    /// Viewport toolbar → Camera → Lock view rotation (ADR-14911): `editor.pane_camera_mode { rotation_locked }`.
    VIEWPORT_ROTATION_LOCK = ("viewport.rotation_lock", "Lock view rotation", "viewport.toolbar", Method("editor.pane_camera_mode"));
    /// Viewport toolbar → Camera → Zoom toward cursor (`editor.set_viewport { zoom_to_cursor }`).
    VIEWPORT_ZOOM_TO_CURSOR = ("viewport.zoom_to_cursor", "Zoom toward cursor", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Speed scales with distance (`editor.set_viewport { speed_with_distance }`).
    VIEWPORT_SPEED_WITH_DISTANCE = ("viewport.speed_with_distance", "Speed scales with distance", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Invert → Orbit X (`editor.set_viewport { invert }`).
    VIEWPORT_INVERT_ORBIT_X = ("viewport.invert_orbit_x", "Orbit X", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Invert → Orbit Y.
    VIEWPORT_INVERT_ORBIT_Y = ("viewport.invert_orbit_y", "Orbit Y", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Invert → Pan X.
    VIEWPORT_INVERT_PAN_X = ("viewport.invert_pan_x", "Pan X", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Invert → Pan Y.
    VIEWPORT_INVERT_PAN_Y = ("viewport.invert_pan_y", "Pan Y", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Invert → Fly look Y.
    VIEWPORT_INVERT_FLY_Y = ("viewport.invert_fly_y", "Fly look Y", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Invert → Wheel.
    VIEWPORT_INVERT_WHEEL = ("viewport.invert_wheel", "Wheel", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Move camera to selection (`editor.camera_to_selection`).
    VIEWPORT_CAMERA_TO_SELECTION = ("viewport.camera_to_selection", "Move camera to selection", "viewport.toolbar", Command("view.camera_to_selection"));
    /// Viewport toolbar → Camera → Move selection to camera (`editor.selection_to_camera`).
    VIEWPORT_SELECTION_TO_CAMERA = ("viewport.selection_to_camera", "Move selection to camera", "viewport.toolbar", Command("view.selection_to_camera"));
    /// View → Move camera to selection (ADR-7755).
    VIEW_CAMERA_TO_SELECTION = ("view.camera_to_selection", "Move camera to selection", "shell.view", Command("view.camera_to_selection"));
    /// View → Move selection to camera (ADR-7755).
    VIEW_SELECTION_TO_CAMERA = ("view.selection_to_camera", "Move selection to camera", "shell.view", Command("view.selection_to_camera"));
    /// Viewport toolbar → Camera → Pilot selection, and Ctrl+Shift+L (`editor.pilot { entity }`, ADR-7768).
    VIEW_PILOT = ("viewport.pilot", "Pilot selection", "viewport.toolbar", Method("editor.pilot"));
    /// The pilot banner's and the Camera menu's Eject (`editor.pilot { entity: null }`, ADR-7768).
    VIEW_EJECT = ("viewport.eject", "Eject", "viewport.toolbar", Method("editor.pilot"));
    /// Viewport toolbar → Camera → a scene camera: look through it (`editor.look_through { entity }`, ADR-7768).
    VIEW_LOOK_THROUGH = ("viewport.look_through", "Look through", "viewport.toolbar", Method("editor.look_through"));
    /// Viewport toolbar → Camera → Pilot `<camera>` (`editor.pilot { entity }`, ADR-7768).
    VIEW_PILOT_CAMERA = ("viewport.pilot_camera", "Pilot camera", "viewport.toolbar", Method("editor.pilot"));
    /// Viewport toolbar → Camera → Editor camera, and the look-through banner's button (`editor.look_through { entity: null }`).
    VIEW_EDITOR_CAMERA = ("viewport.editor_camera", "Editor camera", "viewport.toolbar", Method("editor.look_through"));
    /// Viewport toolbar → Camera → preview size (`editor.camera_preview { size }`, ADR-7768).
    VIEW_CAMERA_PREVIEW = ("viewport.camera_preview", "Camera preview size", "viewport.toolbar", Method("editor.camera_preview"));
    /// Viewport toolbar → Camera → Rule of thirds (`editor.set_viewport { guides: { thirds } }`, ADR-7768).
    VIEW_GUIDE_THIRDS = ("viewport.guide_thirds", "Rule of thirds", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Center cross (`editor.set_viewport { guides: { center } }`).
    VIEW_GUIDE_CENTER = ("viewport.guide_center", "Center cross", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → Safe areas (`editor.set_viewport { guides: { safe_areas } }`).
    VIEW_GUIDE_SAFE = ("viewport.guide_safe_areas", "Safe areas", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Camera → a letterbox aspect (`editor.set_viewport { guides: { letterbox } }`).
    VIEW_GUIDE_LETTERBOX = ("viewport.guide_letterbox", "Letterbox", "viewport.toolbar", Method("editor.set_viewport"));
    /// File → Screenshot… (opens the dialog, `editor.command { run: "file.screenshot" }`; the capture
    /// itself is `editor.screenshot`, ADR-7768).
    FILE_SCREENSHOT = ("file.screenshot", "Screenshot…", "shell.file", Command("file.screenshot"));
    /// Screenshot dialog → Size by multiplier (off: an explicit width and height).
    SCREENSHOT_BY_MULTIPLIER = ("screenshot.by_multiplier", "Size by multiplier", "screenshot_dialog", Method("editor.screenshot"));
    /// Screenshot dialog → Editor helpers (`editor.screenshot { helpers }`).
    SCREENSHOT_HELPERS = ("screenshot.helpers", "Editor helpers", "screenshot_dialog", Method("editor.screenshot"));
    /// Screenshot dialog → Take screenshot (`editor.screenshot`).
    SCREENSHOT_TAKE = ("screenshot.take", "Take screenshot", "screenshot_dialog", Method("editor.screenshot"));
    /// Screenshot dialog → Cancel a tiled capture in progress (ADR-8378).
    SCREENSHOT_CANCEL = ("screenshot.cancel", "Cancel", "screenshot_dialog", ActionPath::ViewOnly);
    /// The screenshot toast → Open folder (opens the OS file manager; no editor state).
    SCREENSHOT_OPEN_FOLDER = ("screenshot.open_folder", "Open folder", "screenshot_dialog", ActionPath::ViewOnly);
    /// The screenshot toast → Dismiss (`editor.screenshot { close: true }`, ADR-8583).
    SCREENSHOT_DISMISS = ("screenshot.dismiss", "Dismiss", "screenshot_dialog", Method("editor.screenshot"));
    /// Edit → Select → All of the same kind (`editor.select_similar { by: "kind" }`, ADR-7769).
    EDIT_SIMILAR_KIND = ("edit.select_similar_kind", "All of the same kind", "shell.edit", Command("selection.similar_kind"));
    /// Edit → Select → All with the same components.
    EDIT_SIMILAR_COMPONENTS = ("edit.select_similar_components", "All with the same components", "shell.edit", Command("selection.similar_components"));
    /// Edit → Select → All using the same asset.
    EDIT_SIMILAR_ASSET = ("edit.select_similar_asset", "All using the same asset", "shell.edit", Command("selection.similar_asset"));
    /// Edit → Select → All in the same layer.
    EDIT_SIMILAR_LAYER = ("edit.select_similar_layer", "All in the same layer", "shell.edit", Command("selection.similar_layer"));
    /// Outliner row menu → Select similar → All of the same kind (the row's targets seed it).
    OUTLINER_SIMILAR_KIND = ("outliner.select_similar_kind", "All of the same kind", "outliner", Method("editor.select_similar"));
    /// Outliner row menu → Select similar → All with the same components.
    OUTLINER_SIMILAR_COMPONENTS = ("outliner.select_similar_components", "All with the same components", "outliner", Method("editor.select_similar"));
    /// Outliner row menu → Select similar → All using the same asset.
    OUTLINER_SIMILAR_ASSET = ("outliner.select_similar_asset", "All using the same asset", "outliner", Method("editor.select_similar"));
    /// Outliner row menu → Select similar → All in the same layer.
    OUTLINER_SIMILAR_LAYER = ("outliner.select_similar_layer", "All in the same layer", "outliner", Method("editor.select_similar"));
    /// Outliner row menu → Selection root (`editor.selection_root { entity, set }`, ADR-7769).
    OUTLINER_SELECTION_ROOT = ("outliner.selection_root", "Selection root (clicks on children select it)", "outliner", Method("editor.selection_root"));
    /// Viewport → Alt+click list → a row (`editor.pick_stack { x, y, select }`, ADR-7769).
    VIEWPORT_PICK_STACK_ROW = ("viewport.pick_stack_row", "Pick", "viewport.pick_stack", Method("editor.pick_stack"));
    /// View → Rendering Debug (view modes, render overrides, pass timings; ADR-7770).
    VIEW_RENDERING_DEBUG = ("view.rendering_debug", "Rendering Debug", "shell.view", Command("view.toggle_rendering_debug"));
    /// Preview scene → Floor toggle (`editor.preview_scene { floor }`, ADR-7771).
    PREVIEW_SCENE_FLOOR = ("preview_scene.floor", "Floor", "preview_scene", Method("editor.preview_scene"));
    /// Preview scene → Rotate toggle (`editor.preview_scene { rotate }`).
    PREVIEW_SCENE_ROTATE = ("preview_scene.rotate", "Rotate", "preview_scene", Method("editor.preview_scene"));
    /// Mesh viewer → Add simple collision (`editor.mesh_helper { action: "add_collision" }`).
    VIEWER_ADD_COLLISION = ("asset_viewer.add_collision", "Add simple collision", "asset_viewer", Method("editor.mesh_helper"));
    /// Mesh viewer → Generate lightmap UV (`editor.mesh_helper { action: "lightmap_uv" }`).
    VIEWER_LIGHTMAP_UV = ("asset_viewer.lightmap_uv", "Generate lightmap UV", "asset_viewer", Method("editor.mesh_helper"));
    /// Mesh viewer → Build nav preview here (`editor.mesh_helper { action: "nav_preview" }`).
    VIEWER_NAV_PREVIEW = ("asset_viewer.nav_preview", "Build nav preview here", "asset_viewer", Method("editor.mesh_helper"));
    /// Content Browser mesh menu → Add simple collision.
    CONTENT_ADD_COLLISION = ("content.add_collision", "Add simple collision", "content", Method("editor.mesh_helper"));
    /// Content Browser mesh menu → Generate lightmap UV.
    CONTENT_LIGHTMAP_UV = ("content.lightmap_uv", "Generate lightmap UV", "content", Method("editor.mesh_helper"));
    /// Content Browser mesh menu → Build nav preview here.
    CONTENT_NAV_PREVIEW = ("content.nav_preview", "Build nav preview here", "content", Method("editor.mesh_helper"));
    /// Inspector → a field's context menu → Copy value (the field label's Ctrl+C) (`editor.property_copy`).
    INSPECTOR_COPY_VALUE = ("inspector.copy_value", "Copy value", "inspector", Method("editor.property_copy"));
    /// Inspector → a field's context menu → Paste value (the field label's Ctrl+V) (`editor.property_paste`).
    INSPECTOR_PASTE_VALUE = ("inspector.paste_value", "Paste value", "inspector", Method("editor.property_paste"));
    /// Inspector → a field's context menu → Copy as RON (`editor.property_copy` answers `ron`).
    INSPECTOR_COPY_RON = ("inspector.copy_ron", "Copy as RON", "inspector", Method("editor.property_copy"));
    /// Inspector → a field's context menu → Copy agent path (`editor.property_copy` answers `agent_call`).
    INSPECTOR_COPY_AGENT_PATH = ("inspector.copy_agent_path", "Copy agent path", "inspector", Method("editor.property_copy"));
    /// Inspector → a field's reset arrow, or its context menu → Reset to default (`editor.reset_property`).
    INSPECTOR_RESET_FIELD = ("inspector.reset_field", "Reset to default", "inspector", Method("editor.reset_property"));
    /// Inspector → a component's header menu or tools row → Copy component (`editor.component_copy`).
    INSPECTOR_COPY_COMPONENT = ("inspector.copy_component", "Copy component", "inspector", Method("editor.component_copy"));
    /// Inspector → a component's header menu or tools row → Paste component values (`editor.component_paste`).
    INSPECTOR_PASTE_COMPONENT = ("inspector.paste_component", "Paste component values", "inspector", Method("editor.component_paste"));
    /// Inspector → Paste as new component (`editor.component_paste { as_new: true }`).
    INSPECTOR_PASTE_NEW_COMPONENT = ("inspector.paste_new_component", "Paste as new component", "inspector", Method("editor.component_paste"));
    /// Inspector → a component's header menu or tools row → Reset component (`editor.reset_property { all: true }`).
    INSPECTOR_RESET_COMPONENT = ("inspector.reset_component", "Reset component", "inspector", Method("editor.reset_property"));
    /// Inspector header → Raw: hidden fields and structural components, read-only (`editor.inspect_selection { raw }`).
    INSPECTOR_RAW_VIEW = ("inspector.raw_view", "Raw", "inspector", Method("editor.inspect_selection"));
    /// Inspector → the entity's name field (F2 with the Inspector focused; `editor.inspector_rename`, ADR-12781).
    INSPECTOR_RENAME = ("inspector.rename", "Name", "inspector", Method("editor.inspector_rename"));
    /// Inspector header → Expand all sections (`editor.inspector_sections { mode: "expand" }`, ADR-12781).
    INSPECTOR_EXPAND_ALL = ("inspector.expand_all", "Expand all", "inspector", Method("editor.inspector_sections"));
    /// Inspector header → Collapse all sections (`editor.inspector_sections { mode: "collapse" }`, ADR-12781).
    INSPECTOR_COLLAPSE_ALL = ("inspector.collapse_all", "Collapse all", "inspector", Method("editor.inspector_sections"));
    /// Inspector header → Open modified: only the sections holding changed values (`editor.inspector_sections { mode: "modified" }`, ADR-12781).
    INSPECTOR_OPEN_MODIFIED = ("inspector.open_modified", "Open modified", "inspector", Method("editor.inspector_sections"));
    /// Problems → a configuration warning's Show field: reveals the field in the Inspector (`editor.inspector_reveal`, ADR-12781).
    INSPECTOR_REVEAL_FIELD = ("asset_panels.show_field", "Show field", "asset_panels", Method("editor.inspector_reveal"));
    /// Inspector → an optional field's or @Toggle group's header checkbox (`editor.set_property`).
    INSPECTOR_TOGGLE_GROUP = ("inspector.toggle_group", "Enable", "inspector", Method("editor.set_property"));
    /// Inspector → a list item's Duplicate button (`editor.list_duplicate`).
    INSPECTOR_LIST_DUPLICATE = ("inspector.list_duplicate", "Duplicate item", "inspector", Method("editor.list_duplicate"));
    /// Inspector → a list's Clear (asks to confirm) (`editor.set_property` with `[]`).
    INSPECTOR_LIST_CLEAR = ("inspector.list_clear", "Clear", "inspector", Method("editor.set_property"));
    /// Inspector → a list element's drag grip (drag, or Alt+Up / Alt+Down with focus) (`editor.list_move`).
    INSPECTOR_LIST_MOVE = ("inspector.list_move", "Drag to reorder", "inspector", Method("editor.list_move"));
    /// View → Bulk Edit: the grid of the selection (`editor.bulk_edit_open`; ADR-7787).
    VIEW_BULK_EDIT = ("view.bulk_edit", "Bulk Edit", "shell.view", Method("editor.bulk_edit_open"));
    /// Outliner row menu → Edit in grid: the targets in the Bulk Edit grid (ADR-7787).
    OUTLINER_EDIT_IN_GRID = ("outliner.edit_in_grid", "Edit in grid", "outliner", Method("editor.bulk_edit_open"));
    /// Outliner row menu → Paste as sibling (`editor.paste { sibling_of }`).
    OUTLINER_PASTE_AS_SIBLING = ("outliner.paste_as_sibling", "Paste as sibling", "outliner", Method("editor.paste"));
    /// Outliner row menu → Paste replacing (`editor.paste { replace }`).
    OUTLINER_PASTE_REPLACING = ("outliner.paste_replacing", "Paste replacing", "outliner", Method("editor.paste"));
    /// Outliner row menu → Copy reference (guid) (`editor.entity_reference_copy { form: "guid" }`).
    OUTLINER_COPY_REFERENCE_GUID = ("outliner.copy_reference_guid", "Copy reference (guid)", "outliner", Method("editor.entity_reference_copy"));
    /// Outliner row menu → Copy reference (path) (`editor.entity_reference_copy { form: "path" }`).
    OUTLINER_COPY_REFERENCE_PATH = ("outliner.copy_reference_path", "Copy reference (path)", "outliner", Method("editor.entity_reference_copy"));
    /// Outliner row menu → Copy link (`editor.entity_reference_copy { form: "link" }`).
    OUTLINER_COPY_LINK = ("outliner.copy_link", "Copy link", "outliner", Method("editor.entity_reference_copy"));
    /// Content Browser → a data asset → Edit in grid: the folder's assets of its type (ADR-7787).
    CONTENT_EDIT_IN_GRID = ("content.edit_in_grid", "Edit in grid", "content_browser", Method("editor.bulk_edit_open"));
    /// View → Asset Jobs (the window of import, cook, thumbnail and package jobs; ADR-7788).
    VIEW_ASSET_JOBS = ("view.asset_jobs", "Asset Jobs", "shell.view", Command("window.asset_jobs"));
    /// Tools → Project Health: the panel's tab, brought forward (ADR-7789).
    TOOLS_PROJECT_HEALTH = ("tools.project_health", "Project Health", "shell.tools", Command("window.open_project_health"));
    /// Prefab overrides window → a row's Apply (into the "Apply to" target, ADR-7790).
    PREFAB_OVERRIDES_APPLY = ("prefab_overrides.apply", "Apply", "prefab_overrides", Method("editor.prefab_overrides_apply"));
    /// Prefab overrides window → a row's Revert.
    PREFAB_OVERRIDES_REVERT = ("prefab_overrides.revert", "Revert", "prefab_overrides", Method("editor.prefab_overrides_revert"));
    /// Prefab overrides window → Apply all (one undo step).
    PREFAB_OVERRIDES_APPLY_ALL = ("prefab_overrides.apply_all", "Apply all", "prefab_overrides", Method("editor.prefab_overrides_apply"));
    /// Prefab overrides window → Revert all (one undo step).
    PREFAB_OVERRIDES_REVERT_ALL = ("prefab_overrides.revert_all", "Revert all", "prefab_overrides", Method("editor.prefab_overrides_revert"));
    /// Prefab overrides window → Close.
    PREFAB_OVERRIDES_CLOSE = ("prefab_overrides.close", "Close", "prefab_overrides", ActionPath::ViewOnly);
    /// Prefab overrides window → Edit in place (the level stays drawn around the prefab).
    PREFAB_EDIT_IN_PLACE = ("prefab_overrides.edit_in_place", "Edit in place", "prefab_overrides", Method("editor.prefab_edit_in_place"));
    /// Inspector → an override row → Overrides… (opens the window).
    INSPECTOR_OPEN_OVERRIDES = ("inspector.open_overrides", "Overrides…", "inspector", Method("editor.prefab_overrides_open"));
    /// Outliner → a prefab instance's override dot (opens the Overrides window).
    OUTLINER_OPEN_OVERRIDES = ("outliner.open_overrides", "Overrides", "outliner", Method("editor.prefab_overrides_open"));
    /// Edit → Prefab overrides… (the Overrides window for the selected instance).
    EDIT_PREFAB_OVERRIDES = ("edit.prefab_overrides", "Prefab overrides…", "shell.edit", Command("prefab.overrides"));
    /// Edit → Edit prefab in place (the selected instance's prefab, the level drawn around it).
    EDIT_PREFAB_IN_PLACE = ("edit.prefab_in_place", "Edit prefab in place", "shell.edit", Command("prefab.edit_in_place"));
    /// Layers panel → a layer row → Lock (members cannot be picked in the viewport, ADR-7792).
    LAYERS_LOCK = ("layers.lock", "Lock", "layers_panel", Method("editor.layer_lock"));
    /// Layers panel → a layer row → Store in its own file (`<level>.<layer>.layer.ron`, ADR-7792).
    LAYERS_OWN_FILE = ("layers.own_file", "Store in its own file", "layers_panel", Method("editor.layer_file"));
    /// Layers panel → a layer row stored in its own file → Merge back into the level.
    LAYERS_MERGE_FILE = ("layers.merge_file", "Merge back into the level", "layers_panel", Method("editor.layer_file"));
    /// Layers panel → Open levels → Open beside (a level opened next to the host, ADR-7792).
    LEVELS_OPEN = ("levels.open", "Open beside", "layers_panel", Method("editor.levels_open"));
    /// Layers panel → Open levels → a document's Save (writes only its file).
    LEVELS_SAVE = ("levels.save", "Save", "layers_panel", Method("editor.levels_open"));
    /// Layers panel → Open levels → a level's Close (asks only about its own changes).
    LEVELS_CLOSE = ("levels.close", "Close", "layers_panel", Method("editor.levels_open"));
    /// Layers panel → Open levels → Active (new entities land in this level).
    LEVELS_ACTIVE = ("levels.active", "Active", "layers_panel", Method("editor.active_level"));
    /// Content Browser → a RON asset's menu → Diff against HEAD… (`editor.asset_diff`, ADR-7799).
    CONTENT_DIFF_HEAD = ("content.diff_head", "Diff against HEAD…", "content_browser", Method("editor.asset_diff"));
    /// Content Browser → a RON asset's menu → Diff against revision… (the picker lists `editor.asset_revisions`).
    CONTENT_DIFF_REVISION = ("content.diff_revision", "Diff against revision…", "content_browser", Method("editor.asset_revisions"));
    /// Material and animation graph panels → file row → Diff against HEAD… (the open graph's saved file).
    GRAPH_DIFF_HEAD = ("graph.diff_head", "Diff against HEAD…", "graph_panels", Method("editor.asset_diff"));
    /// Material and animation graph panels → file row → Diff against revision….
    GRAPH_DIFF_REVISION = ("graph.diff_revision", "Diff against revision…", "graph_panels", Method("editor.asset_revisions"));
    /// Diff window → Pick another revision… (back to the history list).
    DIFF_PICK_ANOTHER = ("asset_diff.pick_another", "Pick another revision…", "asset_diff", Method("editor.asset_revisions"));
    /// Diff window → Zoom in (both graph canvases).
    DIFF_ZOOM_IN = ("asset_diff.zoom_in", "Zoom in", "asset_diff", ActionPath::ViewOnly);
    /// Diff window → Zoom out (both graph canvases).
    DIFF_ZOOM_OUT = ("asset_diff.zoom_out", "Zoom out", "asset_diff", ActionPath::ViewOnly);
    /// Diff window → Fit (both graph canvases).
    DIFF_FIT = ("asset_diff.fit", "Fit", "asset_diff", ActionPath::ViewOnly);
    /// Diff window → Show unchanged fields (the tree view).
    DIFF_SHOW_UNCHANGED = ("asset_diff.show_unchanged", "Show unchanged fields", "asset_diff", ActionPath::ViewOnly);
    /// World Map → Open world (the path field's streamed level; ADR-7802).
    WORLD_OPEN = ("world_map.open", "Open world", "world_map", Method("editor.world_open"));
    /// World Map → Load selected (a cancellable `world_load:<n>` job).
    WORLD_LOAD_SELECTED = ("world_map.load_selected", "Load selected", "world_map", Method("editor.world_load"));
    /// World Map → Unload selected (asks first when a cell has unsaved edits).
    WORLD_UNLOAD_SELECTED = ("world_map.unload_selected", "Unload selected", "world_map", Method("editor.world_unload"));
    /// World Map → Clear selection (panel view state).
    WORLD_SELECT_NONE = ("world_map.select_none", "Clear selection", "world_map", ActionPath::ViewOnly);
    /// World Map → Load around camera (`editor.world_load { radius_m }`).
    WORLD_LOAD_AROUND = ("world_map.load_around_camera", "Load around camera", "world_map", Method("editor.world_load"));
    /// World Map → Cancel load, while a load runs (`editor.cancel_job { id: "world_load:<n>" }`).
    WORLD_LOAD_CANCEL = ("world_map.load_cancel", "Cancel load", "world_map", Method("editor.cancel_job"));
    /// World Map → unsaved edits prompt → Save and unload (`editor.world_unload { save: true }`).
    WORLD_UNLOAD_SAVE = ("world_map.unload_save", "Save and unload", "world_map", Confirm("editor.world_unload"));
    /// World Map → unsaved edits prompt → Discard and unload (`editor.world_unload { save: false }`).
    WORLD_UNLOAD_DISCARD = ("world_map.unload_discard", "Discard and unload", "world_map", Confirm("editor.world_unload"));
    /// World Map → unsaved edits prompt → Keep loaded (closes the prompt).
    WORLD_UNLOAD_KEEP = ("world_map.unload_keep", "Keep loaded", "world_map", ActionPath::ViewOnly);
    /// World Map → Check cells (the cook's partition over the edit world, `editor.world_membership`).
    WORLD_CHECK_CELLS = ("world_map.check_cells", "Check cells", "world_map", Method("editor.world_membership"));
    /// World Map → Cancel check (stops the running live-membership check, `editor.cancel_job`).
    WORLD_CHECK_CANCEL = ("world_map.check_cancel", "Cancel check", "world_map", Method("editor.cancel_job"));
    /// Remaining AI navigation paths, including in play.
    VIEW_SHOW_PATHS = ("viewport.show_paths", "Paths", "viewport.toolbar", Method("editor.set_viewport"));
    /// Terrain rectangle selection changes only the session's view state.
    TERRAIN_REGION_MODE = ("terrain.region_mode", "Region mode", "terrain_panel", ActionPath::ViewOnly);
    /// Copy the selected height and weight rectangle.
    TERRAIN_REGION_COPY = ("terrain.region_copy", "Copy region", "terrain_panel", Method("editor.terrain_region"));
    /// Paste the clipboard as one undo step.
    TERRAIN_REGION_PASTE = ("terrain.region_paste", "Paste region", "terrain_panel", Method("editor.terrain_region"));
    /// Export the selection through heightmap interchange.
    TERRAIN_REGION_EXPORT = ("terrain.region_export", "Export region", "terrain_panel", Method("editor.terrain_region"));
    /// Import a heightmap into the selection.
    TERRAIN_REGION_IMPORT = ("terrain.region_import", "Import region", "terrain_panel", Method("editor.terrain_region"));
    /// Start an erosion run with the panel's settings.
    TERRAIN_ERODE = ("terrain.erode", "Erode", "terrain_panel", Method("editor.terrain_erode"));
    /// Cancel the running erosion job; the terrain stays as it was.
    TERRAIN_ERODE_CANCEL = ("terrain.erode_cancel", "Cancel erosion", "terrain_panel", Method("editor.cancel_job"));
    /// Write the erosion maps as mask images.
    TERRAIN_EROSION_SAVE = ("terrain.erosion_save", "Save masks", "terrain_panel", Method("editor.terrain_erosion_save"));
    /// Viewport kit grid mode.
    KIT_PAINT_MODE = ("kit.paint_mode", "Kit painting", "viewport.toolbar", Method("editor.kit_paint"));
    /// Refresh the kit palette from the selected folder.
    KIT_PAINT_REFRESH = ("kit.paint_refresh", "Refresh pieces", "kit_paint", Method("editor.kit_paint"));
    /// Select one piece in the kit palette.
    KIT_PAINT_PIECE = ("kit.paint_piece", "Choose piece", "kit_paint", Method("editor.kit_paint"));
    /// Place at the keyboard cursor.
    KIT_PAINT_PLACE = ("kit.paint_place", "Place at cell", "kit_paint", Method("editor.kit_paint"));
    /// Erase at the keyboard cursor.
    KIT_PAINT_ERASE = ("kit.paint_erase", "Erase at cell", "kit_paint", Method("editor.kit_paint"));
    /// Byte order for region RAW interchange.
    TERRAIN_REGION_ENDIAN = ("terrain.region_endian", "Region RAW big-endian", "terrain_panel", Method("editor.terrain_region"));
    /// Create > Blockout brushes (ADR-7809).
    CREATE_BLOCKOUT = ("create.blockout", "Blockout brush", "blockout", Method("editor.blockout_add"));
    /// Bake the selected brush group (ADR-7809).
    BAKE_BLOCKOUT = ("blockout.bake", "Bake to mesh", "blockout", Method("editor.blockout_bake"));
    /// Object ▸ Enable virtual geometry: convert the selection's meshes to meshlets (ADR-15261).
    OBJECT_ENABLE_VIRTUAL_GEOMETRY = ("object.enable_virtual_geometry", "Enable Virtual Geometry", "shell.object", Method("editor.enable_virtual_geometry"));
    /// Tools ▸ Rendering ▸ Convert scene to virtual geometry (ADR-15261).
    TOOLS_CONVERT_SCENE_VIRTUAL_GEOMETRY = ("tools.convert_scene_virtual_geometry", "Convert Scene to Virtual Geometry", "shell.tools", Method("editor.enable_virtual_geometry"));
    /// Theme panel: create a variation with a base type.
    THEME_VARIATION = ("theme.variation", "New variation", "theme", Method("editor.theme_panel_set"));
    /// Theme panel: set a typed property.
    THEME_PROPERTY = ("theme.property", "Set property", "theme", Method("editor.theme_panel_set"));
    /// Theme panel: remove a property override.
    THEME_RESET = ("theme.reset", "Reset override", "theme", Method("editor.theme_panel_set"));
    /// Theme panel: pin a style box for copying.
    THEME_PIN = ("theme.pin", "Pin style", "theme", ActionPath::ViewOnly);
    /// Theme panel: copy a pinned style to every state.
    THEME_ALL_STATES = ("theme.all_states", "Apply to all states", "theme", Method("editor.theme_panel_set"));
    /// Theme panel: import selected items.
    THEME_IMPORT = ("theme.import", "Import items", "theme", Method("editor.theme_panel_import"));
    /// Theme panel: undo the last draft edit.
    THEME_UNDO = ("theme.undo", "Undo theme edit", "theme", Method("editor.theme_panel_set"));
    /// Theme panel: redo the last undone draft edit.
    THEME_REDO = ("theme.redo", "Redo theme edit", "theme", Method("editor.theme_panel_set"));

    /// Theme gallery: add a user UI document preview page.
    THEME_PREVIEW_DOCUMENT = ("theme.preview_document", "Add preview document", "theme", Method("editor.theme_panel_set"));

    /// Theme panel: author a widget type or part.
    THEME_TYPE = ("theme.type", "Add type", "theme", Method("editor.theme_panel_set"));

    /// Content Browser selection menu → Validate the selection (ADR-7822).
    CONTENT_BULK_VALIDATE = ("content.bulk_validate", "Validate selection", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser selection menu → Re-import the selection.
    CONTENT_BULK_REIMPORT = ("content.bulk_reimport", "Re-import selection", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser selection menu → Save the selection's unsaved documents.
    CONTENT_BULK_SAVE = ("content.bulk_save", "Save selection", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser selection menu → Move to… (the destination folder row).
    CONTENT_BULK_MOVE = ("content.bulk_move", "Move to…", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser selection menu → Delete… (one confirmation listing every referencer).
    CONTENT_BULK_DELETE = ("content.bulk_delete", "Delete selection…", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser selection menu → Add to collection (one item per static collection).
    CONTENT_BULK_COLLECTION = ("content.bulk_add_to_collection", "Add to collection", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser bulk delete confirmation → Delete all.
    CONTENT_BULK_DELETE_CONFIRM = ("content.bulk_delete_confirm", "Delete all", "content_browser", Confirm("editor.bulk_asset_action"));
    /// Content Browser bulk move row → Move.
    CONTENT_BULK_MOVE_CONFIRM = ("content.bulk_move_confirm", "Move here", "content_browser", Method("editor.bulk_asset_action"));
    /// Content Browser confirmations → Cancel (bulk delete, bulk move, delete).
    CONTENT_ACTION_CANCEL = ("content.action_cancel", "Cancel", "content_browser", ActionPath::ViewOnly);
    /// Content Browser delete confirmation → Replace references with… (`editor.delete_asset { replace_with }`).
    CONTENT_DELETE_REPLACE = ("content.delete_replace", "Replace references with…", "content_browser", Method("editor.delete_asset"));
    /// Reference graph / Problems missing reference → Retarget… (the asset picker).
    MISSING_RETARGET = ("asset_panels.retarget", "Retarget…", "asset_panels", Method("editor.retarget_references"));
    /// Reference graph / Problems missing reference → Find similar (`similar: true`).
    MISSING_FIND_SIMILAR = ("asset_panels.find_similar", "Find similar", "asset_panels", Method("editor.retarget_references"));
    /// Asset picker → Apply (retarget, or replace and delete).
    RETARGET_APPLY = ("retarget.apply", "Apply", "retarget_picker", Method("editor.retarget_references"));
    /// Asset picker → Cancel.
    RETARGET_CANCEL = ("retarget.cancel", "Cancel", "retarget_picker", ActionPath::ViewOnly);
    /// Save all dialog → Save selected (`editor.save_all { ids }`).
    SAVE_ALL_SAVE_SELECTED = ("save_all.save_selected", "Save selected", "save_all", Method("editor.save_all"));
    /// Save all dialog → Don't save (on close the agent calls `agent.shutdown`).
    SAVE_ALL_DONT_SAVE = ("save_all.dont_save", "Don't save", "save_all", Confirm("editor.save_all"));
    /// Save all dialog → Cancel, or Close with nothing unsaved (`editor.save_all { cancel: true }`, ADR-8583).
    SAVE_ALL_CANCEL = ("save_all.cancel", "Cancel", "save_all", Method("editor.save_all"));
    /// Missing references dialog → Fix (the picked asset replaces the selected row, ADR-13301).
    MISSING_REFS_FIX = ("missing_refs.fix", "Fix", "missing_refs", Method("editor.missing_references_fix"));
    /// Missing references dialog → Fix all of this kind (`editor.missing_references_fix { all: true }`).
    MISSING_REFS_FIX_ALL = ("missing_refs.fix_all", "Fix all of this kind", "missing_refs", Method("editor.missing_references_fix"));
    /// Missing references dialog → Open anyway (placeholders, the list in the log).
    MISSING_REFS_OPEN_ANYWAY = ("missing_refs.open_anyway", "Open anyway", "missing_refs", Method("editor.missing_references_open_anyway"));
    /// Outliner/Inspector source switch → Live link (`editor.live_link { on }`, ADR-7833).
    LIVE_LINK = ("remote.live_link", "Live link", "remote_world", Method("editor.live_link"));
    /// Remote Outliner → More (the next page of the runtime's entities; `editor.remote_select { pages }`, ADR-7833).
    REMOTE_MORE = ("remote.more", "More", "remote_world", Method("editor.remote_select"));
    /// Undo History → jump to a retained history boundary.
    HISTORY_JUMP = ("history.jump", "Jump to history entry", "undo_history", Method("editor.history_jump"));

    /// Window → Undo History.
    WINDOW_UNDO_HISTORY = ("window.undo_history", "Undo History", "shell.window", Command("window.open_undo_history"));

    /// Recovery banner → normal restart.
    SAFE_MODE_RESTART = ("safe_mode.restart", "Restart normally", "safe_mode", Method("editor.safe_mode_restart"));
    /// Startup recovery → dismiss the explanation and keep safe mode.
    SAFE_MODE_CONTINUE = ("safe_mode.continue", "Continue in safe mode", "safe_mode", ActionPath::ViewOnly);

    /// View → Revision Control (the git window, ADR-7837).
    VIEW_REVISION_CONTROL = ("view.revision_control", "Revision Control", "shell.view", Command("view.toggle_revision_control"));
    /// View → Color Vision → (one per filter): `editor.color_vision { mode, deficiency }` (ADR-7838).
    VIEW_COLOR_VISION = ("view.color_vision", "Color Vision", "shell.view", Method("editor.color_vision"));
    /// Window → Platforms.
    PLATFORMS_OPEN = ("platforms.open", "Platforms", "shell.window", Method("editor.platform_check"));
    /// Re-run platform diagnostics.
    PLATFORMS_RECHECK = ("platforms.recheck", "Re-check", "platforms", Method("editor.platform_check"));
    /// Window → Launch Profiles, also on the launch bar.
    LAUNCH_PROFILES_OPEN = ("launch_profiles.open", "Launch Profiles", "shell.window", Method("editor.launch_profiles"));
    /// Save the launch profile form.
    LAUNCH_PROFILE_SAVE = ("launch_profiles.save", "Save profile", "launch_profiles", Method("editor.launch_profiles"));
    /// Delete the selected saved launch profile.
    LAUNCH_PROFILE_DELETE = ("launch_profiles.delete", "Delete profile", "launch_profiles", Method("editor.launch_profiles"));
    /// Start a new unsaved profile form.
    LAUNCH_PROFILE_NEW = ("launch_profiles.new", "New profile", "launch_profiles", ActionPath::ViewOnly);
    /// Include the package step in a saved profile.
    LAUNCH_PROFILE_PACKAGE = ("launch_profiles.package", "Package before launch", "launch_profiles", Method("editor.launch_profiles"));
    /// Add an unsaved application argument field.
    LAUNCH_PROFILE_ADD_ARG = ("launch_profiles.add_arg", "Add argument", "launch_profiles", Method("editor.launch_profiles"));
    /// Remove an unsaved application argument field.
    LAUNCH_PROFILE_REMOVE_ARG = ("launch_profiles.remove_arg", "Remove argument", "launch_profiles", Method("editor.launch_profiles"));

    /// Window → Size Report.
    SIZE_REPORT_OPEN = ("size_report.open", "Size Report", "shell.window", Method("editor.package_size_report"));
    /// Refresh measured package contents.
    SIZE_REPORT_REFRESH = ("size_report.refresh", "Refresh report", "size_report", Method("editor.package_size_report"));

    /// Window → Notes.
    WINDOW_NOTES = ("window.notes", "Notes", "shell.window", Command("window.open_notes"));
    /// Window → Activity.
    WINDOW_ACTIVITY = ("window.activity", "Activity", "shell.window", Command("window.open_activity"));
    /// Notes → Add note.
    NOTE_ADD = ("notes.add", "Add note", "notes", Method("editor.note_add"));
    /// Notes → Reply.
    NOTE_REPLY = ("notes.reply", "Reply", "notes", Method("editor.note_reply"));
    /// Notes → Resolve.
    NOTE_RESOLVE = ("notes.resolve", "Resolve", "notes", Method("editor.note_resolve"));
    /// Notes → Reopen.
    NOTE_REOPEN = ("notes.reopen", "Reopen", "notes", Method("editor.note_resolve"));
    /// Notes and pins → Frame marker (selection has editor.select).
    NOTE_FRAME = ("notes.frame", "Frame note", "notes", Method("editor.focus"));
    /// Activity → Select entity.
    ACTIVITY_SELECT = ("activity.select", "Select entity", "activity", Method("editor.select"));
    /// Activity → Session archives → Refresh archives (`editor.collab_archive { action: "list" }`).
    ACTIVITY_ARCHIVE_REFRESH = ("activity.archive_refresh", "Refresh archives", "activity", Method("editor.collab_archive"));
    /// Activity → Session archives → Open archive (`editor.collab_archive { action: "open", epoch }`).
    ACTIVITY_ARCHIVE_OPEN = ("activity.archive_open", "Open archive", "activity", Method("editor.collab_archive"));
    /// Activity → Session archives → Close archive (`editor.collab_archive { action: "close" }`).
    ACTIVITY_ARCHIVE_CLOSE = ("activity.archive_close", "Close archive", "activity", Method("editor.collab_archive"));
    /// File → New level variant… (pick a base level, then the new `.levelvariant.ron`; ADR-7823).
    FILE_NEW_LEVEL_VARIANT = ("file.new_level_variant", "New level variant…", "shell.file", OsDialog("editor.new_level_variant"));
    /// Inspector → an entity of an open level variant → Revert entity to base.
    INSPECTOR_REVERT_LEVEL_VARIANT_ENTITY = ("inspector.revert_level_variant_entity", "Revert entity to base", "inspector", Method("editor.level_variant_revert"));
    /// Inspector → a field an open level variant overrides → Revert to base.
    INSPECTOR_REVERT_LEVEL_VARIANT_FIELD = ("inspector.revert_level_variant_field", "Revert to base", "inspector", Method("editor.level_variant_revert"));
    /// Terrain panel → Edit layers → Add layer (ADR-7825).
    TERRAIN_LAYER_ADD = ("terrain.edit_layer_add", "Add layer", "terrain_panel", Method("terrain.edit_layer_create"));
    /// Terrain panel → Edit layers → Set height layer (the next layer's blend).
    TERRAIN_LAYER_SET_HEIGHT = ("terrain.edit_layer_set_height", "Set height layer", "terrain_panel", Method("terrain.edit_layer_create"));
    /// Terrain panel → Edit layers → Base (strokes write the base heights).
    TERRAIN_LAYER_BASE = ("terrain.edit_layer_base", "Base", "terrain_panel", Method("terrain.edit_layer_set"));
    /// Terrain panel → Edit layers → a layer row (strokes write it).
    TERRAIN_LAYER_SELECT = ("terrain.edit_layer_select", "Select layer", "terrain_panel", Method("terrain.edit_layer_set"));
    /// Terrain panel → Edit layers → Hide / Show.
    TERRAIN_LAYER_VISIBLE = ("terrain.edit_layer_visible", "Hide", "terrain_panel", Method("terrain.edit_layer_set"));
    /// Terrain panel → Edit layers → Lock / Unlock.
    TERRAIN_LAYER_LOCK = ("terrain.edit_layer_lock", "Lock", "terrain_panel", Method("terrain.edit_layer_set"));
    /// Terrain panel → Edit layers → Move up.
    TERRAIN_LAYER_UP = ("terrain.edit_layer_up", "Move up", "terrain_panel", Method("terrain.edit_layer_reorder"));
    /// Terrain panel → Edit layers → Move down.
    TERRAIN_LAYER_DOWN = ("terrain.edit_layer_down", "Move down", "terrain_panel", Method("terrain.edit_layer_reorder"));
    /// Terrain panel → Edit layers → Delete.
    TERRAIN_LAYER_DELETE = ("terrain.edit_layer_delete", "Delete", "terrain_panel", Method("terrain.edit_layer_delete"));
    /// Terrain panel → Edit layers → Rename (the active layer).
    TERRAIN_LAYER_RENAME = ("terrain.edit_layer_rename", "Rename", "terrain_panel", Method("terrain.edit_layer_set"));
    /// Terrain panel → Edit layers → Flatten into base.
    TERRAIN_LAYER_FLATTEN = ("terrain.edit_layer_flatten", "Flatten into base", "terrain_panel", Method("terrain.edit_layer_flatten"));
    /// Terrain panel → Edit layers → Detach the procgen target (ADR-8381).
    TERRAIN_LAYER_DETACH = ("terrain.edit_layer_detach", "Detach procgen", "terrain_panel", Method("terrain.edit_layer_procgen"));
    /// Terrain panel → Edit layers → Attach a procgen graph and output (ADR-8381).
    TERRAIN_LAYER_ATTACH = ("terrain.edit_layer_attach", "Attach procgen", "terrain_panel", Method("terrain.edit_layer_procgen"));
    /// Terrain panel → Edit layers → Paint a material weight at sample (0, 0) (ADR-8381).
    TERRAIN_LAYER_PAINT_WEIGHT = ("terrain.edit_layer_paint_weight", "Paint weight", "terrain_panel", Method("terrain.edit_layer_paint_weights"));
    /// Terrain panel → Paint layers → a row's Paint (the brush paints that layer; ADR-13278).
    TERRAIN_PAINT_LAYER_PAINT = ("terrain.paint_layer_paint", "Paint", "terrain_panel", Method("editor.terrain_paint_layer_select"));
    /// Terrain panel → Paint layers → a row's Fill (the layer covers the terrain; ADR-13278).
    TERRAIN_PAINT_LAYER_FILL = ("terrain.paint_layer_fill", "Fill", "terrain_panel", Method("editor.terrain_paint_layer_fill"));
    /// Play toolbar → Start → From player start (`editor.play { start: "player_start" }`; ADR-7829).
    PLAY_START_PLAYER_START = ("play.start_player_start", "From player start", "shell.play", Method("editor.play"));
    /// Play toolbar → Start → From editor camera (`editor.play { start: "camera" }`; ADR-7829).
    PLAY_START_CAMERA = ("play.start_camera", "From editor camera", "shell.play", Method("editor.play"));
    /// Play toolbar → Start → one of the level's player starts (`editor.play { start: "entity", entity }`; ADR-7829).
    PLAY_START_ENTITY = ("play.start_entity", "From player start…", "shell.play", Method("editor.play"));
    /// Play toolbar → Mute the play world's audio (`editor.play_controls { mute }`; ADR-7829).
    PLAY_MUTE = ("play.mute", "Mute", "shell.play", Method("editor.play_controls"));
    /// Play toolbar → Viewing: Server (`editor.pie_view { role: "server" }`; ADR-7829).
    PIE_VIEW_SERVER = ("play.view_server", "Server", "shell.play", Method("editor.pie_view"));
    /// Play toolbar → Viewing: Client N (`editor.pie_view { role: "client", client }`; ADR-7829).
    PIE_VIEW_CLIENT = ("play.view_client", "Client", "shell.play", Method("editor.pie_view"));
    /// Play toolbar → Device → a device preset or none (`editor.play { window: true, device: { preset } }`; ADR-7829).
    PLAY_DEVICE = ("play.device", "Device", "shell.play", Method("editor.play"));
    /// Play toolbar → Device → Turn (`editor.play { device: { landscape } }`; ADR-7829).
    PLAY_DEVICE_ROTATE = ("play.device_rotate", "Turn device", "shell.play", Method("editor.play"));
    /// Play toolbar → Device → Touch emulation (`editor.play { device: { touch } }`; ADR-7829).
    PLAY_DEVICE_TOUCH = ("play.device_touch", "Touch emulation", "shell.play", Method("editor.play"));
    /// Play toolbar → Device → Virtual gamepad (`editor.play { device: { gamepad } }`; ADR-7829).
    PLAY_DEVICE_GAMEPAD = ("play.device_gamepad", "Virtual gamepad", "shell.play", Method("editor.play"));
    /// Play toolbar → Device → Safe-area outline (`editor.play { device: { safe_area_outline } }`).
    PLAY_DEVICE_SAFE_AREA = ("play.device_safe_area", "Safe-area outline", "shell.play", Method("editor.play"));
    /// Collaboration → Host.
    COLLAB_HOST = ("collab.host", "Host", "collaboration", Method("editor.collab_host"));
    /// Collaboration → Join.
    COLLAB_JOIN = ("collab.join", "Join", "collaboration", Method("editor.collab_join"));
    /// Collaboration → Leave.
    COLLAB_LEAVE = ("collab.leave", "Leave", "collaboration", Method("editor.collab_leave"));
    /// Collaboration → Accept a pending participant.
    COLLAB_ACCEPT = ("collab.accept", "Accept", "collaboration", Method("editor.collab_host"));
    /// Collaboration → Reject a pending participant.
    COLLAB_REJECT = ("collab.reject", "Reject", "collaboration", Method("editor.collab_host"));
    /// Collaboration → Jump to a remote participant.
    COLLAB_JUMP = ("collab.jump", "Jump to", "collaboration", Method("editor.collab_jump"));
    /// Collaboration → Export session log (host toggle).
    COLLAB_EXPORT_LOG = ("collab.export_log", "Export session log", "collaboration", Method("editor.collab_export_log"));
    /// Collaboration → session log author filter (agents filter `editor.collab_log` rows by `author`).
    COLLAB_LOG_AUTHOR = ("collab.log_author", "Log author", "collaboration", ActionPath::ViewOnly);
    /// Collaboration → one peer capability (Edit, Read assets, or Write assets). Observe stays granted.
    COLLAB_SCOPE = ("collab.scope", "Scope", "collaboration", Method("editor.collab_edit_scope"));

    /// Hosted Agent panel: Start.
    AGENT_START = ("agent.start", "Start", "agent", Method("editor.agent_sessions"));
    /// Hosted Agent panel: Stop.
    AGENT_STOP = ("agent.stop", "Stop", "agent", Method("editor.agent_sessions"));
    /// Hosted Agent panel: Send.
    AGENT_SEND = ("agent.send", "Send", "agent", Method("editor.agent_sessions"));
    /// Hosted Agent panel: acknowledge completion or question attention.
    AGENT_ACKNOWLEDGE = ("agent.acknowledge", "Acknowledge", "agent", Method("editor.agent_sessions"));
    /// Hosted Agent panel: Session mode.
    AGENT_MODE = ("agent.mode", "Session mode", "agent", Method("editor.agent_sessions"));
    /// Hosted Agent panel: Approve plan.
    AGENT_APPROVE = ("agent.approve", "Approve plan", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Reject plan.
    AGENT_REJECT = ("agent.reject", "Reject plan", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Reviewed step.
    AGENT_PLAN_CHECK = ("agent.plan_check", "Reviewed step", "agent", ActionPath::ViewOnly);
    /// Hosted Agent panel: Choose agent.
    AGENT_PICK = ("agent.pick", "Choose agent", "agent", ActionPath::ViewOnly);
    /// Hosted Agent panel: Open Preferences.
    AGENT_PREFERENCES = ("agent.preferences", "Open Preferences", "agent", Command("window.preferences"));
    /// Window → Agent.
    WINDOW_AGENT = ("window.agent", "Agent", "shell.window", Command("window.open_agent"));
    /// Import settings panel → Apply preset (the preset's settings replace the form; ADR-7904).
    IMPORT_PRESET_APPLY = ("import_settings.preset_apply", "Apply preset", "import_settings", Method("editor.import_presets"));
    /// Import settings panel → Delete preset.
    IMPORT_PRESET_DELETE = ("import_settings.preset_delete", "Delete preset", "import_settings", Method("editor.import_presets"));
    /// Import settings panel → Save as preset (the form as a named project preset).
    IMPORT_PRESET_SAVE = ("import_settings.preset_save", "Save as preset", "import_settings", Method("editor.import_presets"));
    /// Import dialog → Import (write each file's .meta, copy and cook once; ADR-7904).
    IMPORT_DIALOG_OK = ("import_dialog.ok", "Import", "import_dialog", Method("editor.import_with"));
    /// Import dialog → Apply to all (the shown settings for every remaining file of the importer, then Import).
    IMPORT_DIALOG_APPLY_ALL = ("import_dialog.apply_to_all", "Apply to all", "import_dialog", Method("editor.import_with"));
    /// Import dialog → Skip this file (leave it out of the import).
    IMPORT_DIALOG_SKIP = ("import_dialog.skip", "Skip file", "import_dialog", Method("editor.import_with"));
    /// Import dialog → Cancel (import nothing).
    IMPORT_DIALOG_CANCEL = ("import_dialog.cancel", "Cancel", "import_dialog", Method("editor.import_dialog_open"));
    /// Import dialog → Apply preset to the shown file.
    IMPORT_DIALOG_PRESET = ("import_dialog.preset_apply", "Apply preset", "import_dialog", Method("editor.import_with"));
    /// Import dialog → a clip's Import toggle (import or skip the animation).
    IMPORT_DIALOG_CLIP_IMPORT = ("import_dialog.clip_import", "Import clip", "import_dialog", Method("editor.import_with"));
    /// Import dialog → a clip's Add range (split the take into another clip).
    IMPORT_DIALOG_CLIP_ADD_RANGE = ("import_dialog.clip_add_range", "Add range", "import_dialog", Method("editor.import_with"));
    /// Import dialog → a range's Remove button.
    IMPORT_DIALOG_CLIP_REMOVE_RANGE = ("import_dialog.clip_remove_range", "Remove range", "import_dialog", Method("editor.import_with"));
    /// Content browser → Re-import with options… (the import dialog over an imported glTF/FBX/OBJ).
    CONTENT_REIMPORT_WITH_OPTIONS = ("content.reimport_with_options", "Re-import with options…", "content_browser", Method("editor.import_with"));
    /// Add the selected asset and dependencies to the user library.
    LIBRARY_ADD = ("library.add", "Add to library", "shell.content_library", Method("editor.asset_library"));
    /// Refresh the user's library entries.
    LIBRARY_LIST = ("library.list", "Refresh library", "shell.content_library", Method("editor.asset_library"));
    /// Copy a library entry into the project with remapped references.
    LIBRARY_USE = ("library.use", "Use in project", "shell.content_library", Method("editor.asset_library"));
    /// Content Browser selection menu and bar → Edit selection in grid: the selected data assets as Bulk Edit rows (P-145, ADR-8147).
    CONTENT_BULK_EDIT_IN_GRID = ("content.bulk_edit_in_grid", "Edit selection in grid", "content_browser", Method("editor.bulk_edit"));
    /// Content Browser selection menu and bar → Export selection with dependencies…: one package of the selection (P-145, ADR-8147).
    CONTENT_BULK_EXPORT = ("content.bulk_export", "Export selection with dependencies…", "content_browser", Method("editor.export_package"));

    /// Profiler ▸ Memory: Categories and snapshots / GPU resources (view-only switch; ADR-8142).
    PROFILER_MEMORY_VIEW = ("profiler.memory_view", "Memory view", "profiler", ActionPath::ViewOnly);
    /// Profiler ▸ Memory ▸ Take snapshot (`editor.memory_snapshot { action: "take", name }`).
    PROFILER_MEMORY_TAKE = ("profiler.memory_take", "Take snapshot", "profiler", Method("editor.memory_snapshot"));
    /// Profiler ▸ Memory ▸ Diff from (the focused snapshot; `editor.memory_snapshot { action: "diff", a, b }`).
    PROFILER_MEMORY_SET_A = ("profiler.memory_set_a", "Diff from", "profiler", Method("editor.memory_snapshot"));
    /// Profiler ▸ Memory ▸ Diff to (the focused snapshot; `editor.memory_snapshot { action: "diff", a, b }`).
    PROFILER_MEMORY_SET_B = ("profiler.memory_set_b", "Diff to", "profiler", Method("editor.memory_snapshot"));
    /// Profiler ▸ Memory ▸ Export JSON (`editor.memory_snapshot { action: "export", name }`).
    PROFILER_MEMORY_EXPORT = ("profiler.memory_export", "Export JSON", "profiler", Method("editor.memory_snapshot"));
    /// Profiler ▸ Memory ▸ GPU resources ▸ Previous mip (`editor.gpu_resources { action: "preview", mip }`).
    PROFILER_GPU_MIP_DOWN = ("profiler.gpu_mip_down", "Previous mip", "profiler", Method("editor.gpu_resources"));
    /// Profiler ▸ Memory ▸ GPU resources ▸ Next mip (`editor.gpu_resources { action: "preview", mip }`).
    PROFILER_GPU_MIP_UP = ("profiler.gpu_mip_up", "Next mip", "profiler", Method("editor.gpu_resources"));
    /// Profiler ▸ Memory ▸ GPU resources ▸ channel RGBA / R / G / B / A (`editor.gpu_resources { action: "preview", channel }`).
    PROFILER_GPU_CHANNEL = ("profiler.gpu_channel", "Channel", "profiler", Method("editor.gpu_resources"));
    /// Profiler ▸ Memory ▸ GPU resources ▸ Live preview (re-reads every 30 frames; an agent calls preview again).
    PROFILER_GPU_LIVE = ("profiler.gpu_live", "Live preview", "profiler", Method("editor.gpu_resources"));
    /// Profiler ▸ Memory ▸ GPU resources ▸ Refresh preview (`editor.gpu_resources { action: "preview" }`).
    PROFILER_GPU_REFRESH = ("profiler.gpu_refresh", "Refresh preview", "profiler", Method("editor.gpu_resources"));
    /// Window → New Outliner (P-003, ADR-8105 (a)).
    WINDOW_NEW_OUTLINER = ("window.new_outliner", "New Outliner", "shell.window", Method("editor.panel_new_instance"));
    /// Window → New Content Browser (P-003, ADR-8105 (a)).
    WINDOW_NEW_CONTENT = ("window.new_content", "New Content Browser", "shell.window", Method("editor.panel_new_instance"));
    /// Window → New Inspector (P-003, ADR-8105 (a)).
    WINDOW_NEW_INSPECTOR = ("window.new_inspector", "New Inspector", "shell.window", Method("editor.panel_new_instance"));
    /// Help → Samples… (opens the samples browser; `editor.samples { action: "list" }` lists what it shows).
    HELP_SAMPLES = ("help.samples", "Samples…", "shell.help", Method("editor.samples"));
    /// Help → Guided walk-through… (starts the guided first-hour walk-through; `editor.first_hour { action: "start", from: "help_menu" }`).
    HELP_FIRST_HOUR = ("help.first_hour", "Guided walk-through…", "shell.help", Method("editor.first_hour"));
    /// Samples window → Open (copies the selected sample into the chosen folder and opens the copy; `editor.samples { action: "create" }`).
    SAMPLES_OPEN = ("samples.open", "Open", "samples", Method("editor.samples"));
    /// Samples window → Start guided walk-through (`editor.first_hour { action: "start", from: "samples" }`).
    SAMPLES_FIRST_HOUR = ("samples.first_hour", "Start guided walk-through", "samples", Method("editor.first_hour"));
    /// Guided walk-through panel → Next step (`editor.first_hour { action: "next" }`).
    FIRST_HOUR_NEXT = ("first_hour.next", "Next", "first_hour", Method("editor.first_hour"));
    /// Guided walk-through panel → Back one step (`editor.first_hour { action: "back" }`).
    FIRST_HOUR_BACK = ("first_hour.back", "Back", "first_hour", Method("editor.first_hour"));
    /// Guided walk-through panel → Skip walk-through (`editor.first_hour { action: "skip" }`).
    FIRST_HOUR_SKIP = ("first_hour.skip", "Skip", "first_hour", Method("editor.first_hour"));
    /// Guided walk-through panel → Close the finished or skipped summary banner (view-only dismiss).
    FIRST_HOUR_CLOSE = ("first_hour.close", "Close", "first_hour", ActionPath::ViewOnly);
    /// Extensions panel → a bundled sample's Open (the same copy; `editor.samples { action: "create" }`).
    EXTENSIONS_SAMPLE_OPEN = ("extensions.sample_open", "Open sample", "extensions", Method("editor.samples"));
    /// Window → Utility Panels → a panel (ADR-8189).
    WINDOW_UTILITY_PANEL = ("window.utility_panel", "Utility panel", "shell.window", Method("editor.utility_panels"));
    /// Window → Tools → a tool's own dock tab (ADR-15350).
    WINDOW_TOOL_VIEW = ("window.tool_view", "Tool view", "shell.window", Method("editor.tool_view_open"));
    /// Workspace area menu: join a neighboring area.
    WORKSPACE_JOIN = ("workspace.join", "Join with neighbor", "shell.workspace", Method("editor.layout_join"));
    /// Workspace area menu: exchange two tab stacks.
    WORKSPACE_SWAP = ("workspace.swap", "Swap with", "shell.workspace", Method("editor.layout_swap"));
    /// Workspace area menu: Move to ▸, the dock map of accepting areas and New window (ADR-13290).
    WORKSPACE_MOVE = ("workspace.move", "Move to", "shell.workspace", Method("editor.panel_move"));
    /// Active workspace mode's tool panel buttons.
    WORKSPACE_TOOL = ("workspace.tool", "Open mode tool", "shell.workspace", Method("editor.layout_apply"));
    /// Hosted Agent panel: Approve every staged editor call (P-369, ADR-8375).
    AGENT_STAGED_APPROVE_ALL = ("agent.staged_approve_all", "Approve all staged calls", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Approve the checked staged calls.
    AGENT_STAGED_APPROVE = ("agent.staged_approve", "Approve checked calls", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Reject the checked staged calls.
    AGENT_STAGED_REJECT = ("agent.staged_reject", "Reject checked calls", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Reject every staged editor call.
    AGENT_STAGED_REJECT_ALL = ("agent.staged_reject_all", "Reject all staged calls", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Check a staged call for Approve or Reject checked.
    AGENT_STAGED_CHECK = ("agent.staged_check", "Include staged call", "agent", ActionPath::ViewOnly);
    /// Remote Outliner → Show or hide children of the selected row (`editor.remote_select { collapse, expand }`).
    REMOTE_TOGGLE_CHILDREN = ("remote.toggle_children", "Show or hide children", "remote_world", Method("editor.remote_select"));
    /// File → Version history… (ADR-7928): the window lists `editor.versions`.
    FILE_VERSION_HISTORY = ("file.version_history", "Version history…", "shell.file", Method("editor.versions"));
    /// File → Duplicate project… (ADR-7928): a folder dialog; the agent passes `dest`.
    FILE_DUPLICATE_PROJECT = ("file.duplicate_project", "Duplicate project…", "shell.file", OsDialog("editor.duplicate_project"));
    /// Version History → Preview (read-only).
    VERSIONS_PREVIEW = ("versions.preview", "Preview", "versions", Method("editor.version_preview"));
    /// Version History → Restore (a new undoable change).
    VERSIONS_RESTORE = ("versions.restore", "Restore", "versions", Method("editor.version_restore"));
    /// Viewport toolbar → Show → Fog of war: watchers, grid outline, texture and viewer team
    /// (`editor.set_viewport { fog }`).
    VIEW_SHOW_FOG = ("viewport.show_fog", "Fog of war", "viewport.toolbar", Method("editor.set_viewport"));
    /// Import dialog → a glTF mesh's Import toggle (import or skip the node's mesh, ADR-8376).
    IMPORT_DIALOG_MESH_IMPORT = ("import_dialog.mesh_import", "Import mesh", "import_dialog", Method("editor.import_with"));
    /// Frame Debugger → Previous draw (ADR-8224: the selected draw steps back and its entity is selected).
    FRAME_DRAW_PREVIOUS = ("frame_debugger.previous_draw", "Previous draw", "frame_debugger", Method("editor.frame_draw"));
    /// Frame Debugger → Next draw (ADR-8224: the selected draw steps forward and its entity is selected).
    FRAME_DRAW_NEXT = ("frame_debugger.next_draw", "Next draw", "frame_debugger", Method("editor.frame_draw"));
    /// Frame Debugger → Capture play window (ADR-8224: shown while an in-process play window is open).
    FRAME_CAPTURE_PLAY_WINDOW = ("frame_debugger.capture_play_window", "Capture play window", "frame_debugger", Method("editor.frame_capture"));
    /// Viewport → Show → Lockstep: the deterministic-index debug draw of play (ADR-8562).
    VIEW_SHOW_LOCKSTEP = ("viewport.show_lockstep", "Lockstep", "viewport.toolbar", Method("editor.set_viewport"));
    /// Profiler → Lockstep → Grid: draw the grid bounds and cells in use (ADR-8562).
    PROFILER_LOCKSTEP_GRID = ("profiler.lockstep_grid", "Grid", "profiler", Method("sim.det_debug_draw"));
    /// Profiler → Lockstep → Occupancy: draw each cell's body count.
    PROFILER_LOCKSTEP_OCCUPANCY = ("profiler.lockstep_occupancy", "Occupancy", "profiler", Method("sim.det_debug_draw"));
    /// Profiler → Lockstep → Candidates: draw the last pass's candidate pairs.
    PROFILER_LOCKSTEP_CANDIDATES = ("profiler.lockstep_candidates", "Candidates", "profiler", Method("sim.det_debug_draw"));
    /// Profiler → Lockstep → Contacts: draw the last pass's contacts.
    PROFILER_LOCKSTEP_CONTACTS = ("profiler.lockstep_contacts", "Contacts", "profiler", Method("sim.det_debug_draw"));
    /// Profiler → Lockstep → Queries: draw the last queries' shapes and hits.
    PROFILER_LOCKSTEP_QUERIES = ("profiler.lockstep_queries", "Queries", "profiler", Method("sim.det_debug_draw"));
    /// Profiler → Lockstep → Flow: draw the deterministic flow-field arrows (ADR-8839, ADR-13682).
    PROFILER_LOCKSTEP_FLOW = ("profiler.lockstep_flow", "Flow", "profiler", Method("sim.det_debug_draw"));
    /// Prefab banner → Open graph (the logic graph the prefab references, P-165).
    PREFAB_LOGIC_OPEN = ("prefab.logic_open", "Open graph", "shell.prefab", Method("editor.prefab_logic"));
    /// Prefab banner → New graph for this prefab (creates it next to the prefab and attaches it, P-165).
    PREFAB_LOGIC_NEW = ("prefab.logic_new", "New graph for this prefab", "shell.prefab", Method("editor.prefab_logic"));
    /// Viewport toolbar → Show → Behavior tree (`editor.set_viewport { ai_bt }`, ADR-8463).
    VIEW_SHOW_AI_BT = ("viewport.show_ai_bt", "Behavior tree", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → State tree (`editor.set_viewport { ai_state_tree }`, ADR-8463).
    VIEW_SHOW_AI_STATE_TREE = ("viewport.show_ai_state_tree", "State tree", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → GOAP (`editor.set_viewport { ai_goap }`, ADR-8463).
    VIEW_SHOW_AI_GOAP = ("viewport.show_ai_goap", "GOAP", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Squad (`editor.set_viewport { ai_squad }`, ADR-8463).
    VIEW_SHOW_AI_SQUAD = ("viewport.show_ai_squad", "Squad", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Formation (`editor.set_viewport { ai_formation }`, ADR-8463).
    VIEW_SHOW_AI_FORMATION = ("viewport.show_ai_formation", "Formation", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Move target (`editor.set_viewport { ai_move_to }`, ADR-8463).
    VIEW_SHOW_AI_MOVE_TO = ("viewport.show_ai_move_to", "Move target", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Blackboard (`editor.set_viewport { ai_blackboard }`, ADR-8463).
    VIEW_SHOW_AI_BLACKBOARD = ("viewport.show_ai_blackboard", "Blackboard", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Mesh normals: vertex normals of the selection (`editor.set_viewport { mesh_normals }`).
    VIEW_SHOW_MESH_NORMALS = ("viewport.show_mesh_normals", "Mesh normals", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Mesh tangents: vertex tangents of the selection (`editor.set_viewport { mesh_tangents }`).
    VIEW_SHOW_MESH_TANGENTS = ("viewport.show_mesh_tangents", "Mesh tangents", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Mesh vertices: vertex positions of the selection (`editor.set_viewport { mesh_vertices }`).
    VIEW_SHOW_MESH_VERTICES = ("viewport.show_mesh_vertices", "Mesh vertices", "viewport.toolbar", Method("editor.set_viewport"));
    /// Viewport toolbar → Show → Pivots: the selection's local axes (`editor.set_viewport { mesh_pivots }`).
    VIEW_SHOW_MESH_PIVOTS = ("viewport.show_mesh_pivots", "Pivots", "viewport.toolbar", Method("editor.set_viewport"));
    /// World Settings → Game Rules → Edit rules… (`editor.rules_open`, ADR-8738).
    MATCH_RULES_OPEN_PANEL = ("world_settings.match_rules", "Edit rules…", "world_settings", Method("editor.rules_open"));
    /// Tools → Navigation bake.
    TOOLS_NAV_BAKE = ("window.nav_bake", "Navigation bake", "nav_bake", Command("window.nav_bake"));
    /// Navigation bake → Bake.
    NAV_BAKE_LEVEL = ("nav_bake.level", "Bake", "nav_bake", Method("nav.bake"));
    /// Navigation bake → Bake dirty tiles.
    NAV_BAKE_TILES = ("nav_bake.tiles", "Bake dirty tiles", "nav_bake", Method("nav.bake"));
    /// Navigation bake → hull class.
    NAV_BAKE_HULL = ("nav_bake.hull", "Hull", "nav_bake", Method("nav.bake"));
    /// Tools → Write IDE debug files.
    TOOLS_IDE_FILES = ("tools.ide_files", "Write IDE debug files", "shell.tools", Method("editor.ide_files"));
    /// Viewport pane context menu → Play from here (ADR-13225): `editor.play { start: "point" }`.
    VIEW_PLAY_FROM_HERE = ("viewport.play_from_here", "Play from here", "viewport.context", Method("editor.play"));
    /// Status bar → Notifications: N: opens or closes the notification history
    /// (`editor.notifications_silence { history_open }`; the list is `editor.notifications`).
    STATUS_NOTIFICATIONS = ("status.notifications", "Notifications", "status_bar", Method("editor.notifications_silence"));
    /// A notification toast's or history row's Copy: the text to the clipboard (an agent reads
    /// it from `editor.notifications`).
    NOTIFY_COPY = ("notifications.copy", "Copy", "notifications", ActionPath::ViewOnly);
    /// A notification toast's Dismiss: closes the toast, the history keeps it.
    NOTIFY_DISMISS = ("notifications.dismiss", "Dismiss", "notifications", Method("editor.notifications_dismiss"));
    /// A notification's action button (`editor.notifications_action { id, action }`).
    NOTIFY_ACTION = ("notifications.action", "Action", "notifications", Method("editor.notifications_action"));
    /// Notification history → Silence: no toasts, the history still records.
    NOTIFY_SILENCE = ("notifications.silence", "Silence", "notifications", Method("editor.notifications_silence"));
    /// Notification history → Clear: empties the history.
    NOTIFY_CLEAR = ("notifications.clear", "Clear", "notifications", Method("editor.notifications_dismiss"));
    /// Outliner row menu → Use selected asset, including the field chooser.
    OUTLINER_USE_SELECTED_ASSET = ("outliner.use_selected_asset", "Use selected asset", "outliner", Method("editor.outliner_drop_asset"));
    /// Select every node in the active canvas.
    GRAPH_SELECT_ALL = ("graph.select_all", "Select all nodes", "graph", Method("editor.graph_clipboard"));
    /// Copy the selected nodes.
    GRAPH_COPY = ("graph.copy", "Copy nodes", "graph", Method("editor.graph_clipboard"));
    /// Cut the selected nodes.
    GRAPH_CUT = ("graph.cut", "Cut nodes", "graph", Method("editor.graph_clipboard"));
    /// Paste the clipboard at the canvas cursor.
    GRAPH_PASTE = ("graph.paste", "Paste nodes", "graph", Method("editor.graph_clipboard"));
    /// Duplicate the selected nodes.
    GRAPH_DUPLICATE = ("graph.duplicate", "Duplicate nodes", "graph", Method("editor.graph_clipboard"));
    /// Create another graph tab.
    GRAPH_NEW_TAB = ("graph.new_tab", "New graph tab", "graph", Method("editor.graph_clipboard"));
    /// Activate an open graph tab.
    GRAPH_SWITCH_TAB = ("graph.switch_tab", "Switch graph tab", "graph", Method("editor.graph_clipboard"));
    /// Close the active graph tab.
    GRAPH_CLOSE_TAB = ("graph.close_tab", "Close graph tab", "graph", Method("editor.graph_clipboard"));
    /// Graph toolbar → Arrange selected nodes, or the graph when nothing is selected.
    GRAPH_AUTO_ARRANGE = ("graph.auto_arrange", "Auto-arrange nodes", "graph", Method("editor.graph_clipboard"));
    /// Prefab → Create prefab from selection… (opens the Create prefab dialog, ADR-13419).
    PREFAB_MENU_CREATE = ("prefab_menu.create", "Create prefab from selection…", "shell.prefab_menu", Command("prefab.create"));
    /// Prefab → Open prefab (the selected instance's prefab file in prefab edit mode).
    PREFAB_MENU_OPEN = ("prefab_menu.open", "Open prefab", "shell.prefab_menu", Command("prefab.open"));
    /// Prefab → Apply all overrides (every row of the selected instance, one undo step).
    PREFAB_MENU_APPLY_ALL = ("prefab_menu.apply_all", "Apply all overrides", "shell.prefab_menu", Command("prefab.apply_all"));
    /// Prefab → Revert all overrides (every row of the selected instance, one undo step).
    PREFAB_MENU_REVERT_ALL = ("prefab_menu.revert_all", "Revert all overrides", "shell.prefab_menu", Command("prefab.revert_all"));
    /// Prefab → Break prefab link (the selected instance becomes plain entities, one undo step).
    PREFAB_MENU_BREAK_LINK = ("prefab_menu.break_link", "Break prefab link", "shell.prefab_menu", Command("prefab.break_link"));
    /// Prefab → Create variant… (the Create variant dialog for the selected instance).
    PREFAB_MENU_CREATE_VARIANT = ("prefab_menu.create_variant", "Create variant…", "shell.prefab_menu", Command("prefab.create_variant"));
    /// Session recovery → Reopen the saved documents.
    SESSION_REOPEN = ("session.reopen", "Reopen", "session_recovery", Method("editor.reopen_session"));
    /// Session recovery → Skip reopening the saved documents.
    SESSION_SKIP = ("session.skip", "Skip", "session_recovery", Method("editor.reopen_session"));

    /// 2D tab and the front pane's zoom row → zoom out (`editor.view2d_zoom { step: -1 }`,
    /// ADR-12771).
    VIEW2D_ZOOM_OUT = ("view2d.zoom_out", "Zoom out", "mode2d", Method("editor.view2d_zoom"));
    /// 2D tab and the front pane's zoom row → the percent readout, which resets to 100 %
    /// (`editor.view2d_zoom { reset: true }`, ADR-12771).
    VIEW2D_ZOOM_RESET = ("view2d.zoom_reset", "Reset zoom", "mode2d", Method("editor.view2d_zoom"));
    /// 2D tab and the front pane's zoom row → zoom in (`editor.view2d_zoom { step: 1 }`, ADR-12771).
    VIEW2D_ZOOM_IN = ("view2d.zoom_in", "Zoom in", "mode2d", Method("editor.view2d_zoom"));
    /// 2D tab and the front pane's zoom row → Integer (`editor.view2d_zoom { integer_only }`,
    /// ADR-12771).
    VIEW2D_INTEGER_ZOOM = ("view2d.integer_zoom", "Integer", "mode2d", Method("editor.view2d_zoom"));
    /// 2D tab → Center on selection (`editor.view2d_frame { fit: false }`, ADR-12771).
    VIEW2D_CENTER_SELECTION = ("view2d.center_selection", "Center on selection", "mode2d", Method("editor.view2d_frame"));
    /// 2D tab → Fit selection (`editor.view2d_frame { fit: true }`, ADR-12771).
    VIEW2D_FIT_SELECTION = ("view2d.fit_selection", "Fit selection", "mode2d", Method("editor.view2d_frame"));
    /// Go to position → Go (`editor.go_to_position`, ADR-12771).
    GO_TO_POSITION_GO = ("go_to_position.go", "Go", "go_to_position", Method("editor.go_to_position"));
    /// Go to position → Cancel: closes the form, nothing changes.
    GO_TO_POSITION_CANCEL = ("go_to_position.cancel", "Cancel", "go_to_position", ActionPath::ViewOnly);
    /// Outliner row menu → Collision from mesh…: opens the window on the targets (`editor.mesh_collision`, ADR-13310).
    OUTLINER_MESH_COLLISION = ("outliner.mesh_collision", "Collision from mesh…", "outliner", Method("editor.mesh_collision"));
    /// Collision from mesh → Box fit (`editor.mesh_collision { fit: "box" }`).
    MESH_COLLISION_FIT_BOX = ("mesh_collision.fit_box", "Box", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Sphere fit (`editor.mesh_collision { fit: "sphere" }`).
    MESH_COLLISION_FIT_SPHERE = ("mesh_collision.fit_sphere", "Sphere", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Capsule fit (`editor.mesh_collision { fit: "capsule" }`).
    MESH_COLLISION_FIT_CAPSULE = ("mesh_collision.fit_capsule", "Capsule", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Convex hull fit (`editor.mesh_collision { fit: "hull" }`).
    MESH_COLLISION_FIT_HULL = ("mesh_collision.fit_hull", "Convex hull", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Convex split fit (`editor.mesh_collision { fit: "convex_split" }`).
    MESH_COLLISION_FIT_SPLIT = ("mesh_collision.fit_convex_split", "Convex split", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Preview (`editor.mesh_collision { action: "preview" }`).
    MESH_COLLISION_PREVIEW = ("mesh_collision.preview", "Preview", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Apply: the preview as one undo step (`editor.mesh_collision { action: "apply" }`).
    MESH_COLLISION_APPLY = ("mesh_collision.apply", "Apply", "mesh_collision", Method("editor.mesh_collision"));
    /// Collision from mesh → Cancel: drops the preview (`editor.mesh_collision { action: "cancel" }`).
    MESH_COLLISION_CANCEL = ("mesh_collision.cancel", "Cancel", "mesh_collision", Method("editor.mesh_collision"));
    /// Viewport toolbar → Show → Rebuild navigation while editing (`editor.prefs_set { key: "nav.auto_rebuild" }`, ADR-13247).
    VIEW_NAV_AUTO_REBUILD = ("viewport.nav_auto_rebuild", "Rebuild navigation while editing", "viewport.toolbar", Method("editor.prefs_set"));
    /// Window → Scene Statistics (ADR-13396).
    SCENE_STATS_OPEN = ("scene_stats.open", "Scene Statistics", "shell.window", Method("editor.scene_stats"));
    /// Play toolbar → Level → Open level (`editor.play { level: "open" }`; ADR-13224).
    PLAY_TARGET_OPEN = ("play.target_open", "Open level", "shell.play", Method("editor.play"));
    /// Play toolbar → Level → Default level (`editor.play { level: "default" }`; ADR-13224).
    PLAY_TARGET_DEFAULT = ("play.target_default", "Default level", "shell.play", Method("editor.play"));
    /// Play toolbar → Level → one of the project's levels (`editor.play { level: "<path>" }`; ADR-13224).
    PLAY_TARGET_PICKED = ("play.target_picked", "Pick a level", "shell.play", Method("editor.play"));
    /// Default-level dialog → a level of the project (`editor.project_settings_set { project: { startup_level } }`; ADR-13224).
    PLAY_TARGET_DIALOG_LEVEL = ("play.default_level_pick", "Level", "shell.play", Method("editor.project_settings_set"));
    /// Default-level dialog → Save (`editor.project_settings_set { project: { startup_level } }`, then `editor.play`; ADR-13224).
    PLAY_TARGET_DIALOG_SAVE = ("play.default_level_save", "Save as default", "shell.play", Method("editor.project_settings_set"));
    /// Default-level dialog → Cancel: no default is saved and nothing plays (ADR-13224).
    PLAY_TARGET_DIALOG_CANCEL = ("play.default_level_cancel", "Cancel", "shell.play", Confirm("editor.play"));
    /// Content Browser asset menu and selection menu → Duplicate (Ctrl+D; ADR-12736).
    CONTENT_DUPLICATE = ("content.duplicate", "Duplicate", "content_browser", Method("editor.duplicate_assets"));
    /// Content Browser drop onto a folder → Move here (`editor.transfer_assets { mode: "move" }`).
    CONTENT_DROP_MOVE = ("content.drop_move", "Move here", "content_browser", Method("editor.transfer_assets"));
    /// Content Browser drop onto a folder → Copy here (`editor.transfer_assets { mode: "copy" }`).
    CONTENT_DROP_COPY = ("content.drop_copy", "Copy here", "content_browser", Method("editor.transfer_assets"));
    /// Content Browser name clash prompt → Replace (`editor.transfer_assets { clash: "replace" }`).
    CONTENT_CLASH_REPLACE = ("content.clash_replace", "Replace", "content_browser", Method("editor.transfer_assets"));
    /// Content Browser name clash prompt → Keep both (`editor.transfer_assets { clash: "keep_both" }`).
    CONTENT_CLASH_KEEP_BOTH = ("content.clash_keep_both", "Keep both", "content_browser", Method("editor.transfer_assets"));
    /// Content Browser name clash prompt → Skip (`editor.transfer_assets { clash: "skip" }`).
    CONTENT_CLASH_SKIP = ("content.clash_skip", "Skip", "content_browser", Method("editor.transfer_assets"));
    /// Outliner → Name from content (`editor.outliner_auto_name`, ADR-16857).
    OUTLINER_AUTO_NAME = ("outliner.auto_name", "Name from content", "outliner", Method("editor.outliner_auto_name"));
    /// Outliner → Rename selected… (`editor.outliner_rename_many`, ADR-13300).
    OUTLINER_RENAME_MANY = ("outliner.rename_many", "Rename selected…", "outliner", Method("editor.outliner_rename_many"));
    /// Rename selected → Rename (`editor.outliner_rename_many`, ADR-13300).
    RENAME_MANY_APPLY = ("outliner.rename_many_apply", "Rename", "outliner.rename_many", Method("editor.outliner_rename_many"));
    /// Rename selected → Cancel.
    RENAME_MANY_CANCEL = ("outliner.rename_many_cancel", "Cancel", "outliner.rename_many", ActionPath::ViewOnly);
    /// Delete warning → Delete and clear references (`editor.delete { clear_references: true }`, ADR-13300).
    DELETE_REFS_CLEAR = ("outliner.delete_refs_clear", "Delete and clear references", "outliner.delete_refs", Method("editor.delete"));
    /// Delete warning → Delete anyway (`editor.delete`, ADR-13300).
    DELETE_REFS_KEEP = ("outliner.delete_refs_keep", "Delete anyway", "outliner.delete_refs", Method("editor.delete"));
    /// Delete warning → Cancel.
    DELETE_REFS_CANCEL = ("outliner.delete_refs_cancel", "Cancel", "outliner.delete_refs", ActionPath::ViewOnly);
    /// Remote Outliner → Save branch as prefab (`editor.remote_save_prefab`; ADR-13624).
    REMOTE_SAVE_PREFAB = ("remote.save_prefab", "Save branch as prefab", "remote_world", Method("editor.remote_save_prefab"));
    /// Remote Outliner → Copy path (`editor.remote_copy_path`; ADR-13624).
    REMOTE_COPY_PATH = ("remote.copy_path", "Copy path", "remote_world", Method("editor.remote_copy_path"));
    /// Game view → Pick: a click selects the entity under the cursor (`editor.game_pick`; ADR-13624).
    GAME_PICK = ("game.pick", "Pick", "pie_process_view", Method("editor.game_pick"));
    /// Game view → the list of overlapping entities under a pick (`editor.game_pick { choose }`; ADR-13624).
    GAME_PICK_CHOICE = ("game.pick_choice", "Pick entity", "pie_process_view", Method("editor.game_pick"));
    /// Game view → the overlap list's Cancel: nothing is selected (ADR-13624).
    GAME_PICK_CANCEL = ("game.pick_cancel", "Cancel", "pie_process_view", Confirm("editor.game_pick"));
    /// Game view → Free camera: an editor camera over the game camera (`editor.game_free_camera`; ADR-13624).
    GAME_FREE_CAMERA = ("game.free_camera", "Free camera", "pie_process_view", Method("editor.game_free_camera"));
    /// Help → API reference: the offline API Reference panel (`editor.api_reference { open: true }`, HLP-05).
    HELP_API_REFERENCE = ("help.api_reference", "API reference", "shell.help", Method("editor.api_reference"));
    /// Inspector → a field label's context menu → API reference: the field's page (`editor.api_reference { field }`).
    INSPECTOR_API_REFERENCE = ("inspector.api_reference", "API reference", "inspector", Method("editor.api_reference"));
    /// API Reference → a result, a parent or a member link: opens its page (`editor.api_reference { page }`).
    API_REFERENCE_OPEN_ENTRY = ("api_reference.open_entry", "Open entry", "api_reference", Method("editor.api_reference"));
    /// API Reference → Back: the page a link was followed from (`editor.api_reference { page }`).
    API_REFERENCE_BACK = ("api_reference.back", "Back", "api_reference", Method("editor.api_reference"));
    /// API Reference → Copy example: the open page's example to the clipboard (`editor.api_reference_copy`).
    API_REFERENCE_COPY = ("api_reference.copy", "Copy example", "api_reference", Method("editor.api_reference_copy"));
    /// API Reference → find bar → Previous match (`editor.api_reference_find { previous: true }`).
    API_REFERENCE_FIND_PREVIOUS = ("api_reference.find_previous", "Previous match", "api_reference", Method("editor.api_reference_find"));
    /// API Reference → find bar → Next match (`editor.api_reference_find {}`).
    API_REFERENCE_FIND_NEXT = ("api_reference.find_next", "Next match", "api_reference", Method("editor.api_reference_find"));
    /// Outliner row menu → Move up: one place up among its siblings (Alt+Up, ADR-13586).
    OUTLINER_MOVE_UP = ("outliner.move_up", "Move up", "outliner", Method("editor.outliner_move_siblings"));
    /// Outliner row menu → Move down: one place down among its siblings (Alt+Down, ADR-13586).
    OUTLINER_MOVE_DOWN = ("outliner.move_down", "Move down", "outliner", Method("editor.outliner_move_siblings"));
    /// Edit → Select → Invert selection.
    EDIT_SELECT_INVERT = ("edit.select_invert", "Invert selection", "shell.edit", Command("selection.invert"));
    /// Edit → Select → Select descendants.
    EDIT_SELECT_DESCENDANTS = ("edit.select_descendants", "Select descendants", "shell.edit", Command("selection.descendants"));
    /// Edit → Select → Box select with the keyboard.
    EDIT_SELECT_KEYBOARD_BOX = ("edit.select_keyboard_box", "Box select with the keyboard", "shell.edit", Command("selection.keyboard_box"));
    /// Profiler ▸ Memory ▸ Allocation queries: start or stop the allocation trace (`editor.memory_allocations { action: "trace", on }`, ADR-13705).
    PROFILER_MEMORY_TRACE = ("profiler.memory_trace", "Trace allocations", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: pick the earlier mark snapshot (`editor.memory_allocations { action: "view", a }`, ADR-13705).
    PROFILER_MEMORY_MARK_A = ("profiler.memory_mark_a", "Mark A", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: pick the later mark snapshot (`editor.memory_allocations { action: "view", b }`, ADR-13705).
    PROFILER_MEMORY_MARK_B = ("profiler.memory_mark_b", "Mark B", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: swap Mark A and Mark B (`editor.memory_allocations { action: "view", a, b }`, ADR-13705).
    PROFILER_MEMORY_SWAP_MARKS = ("profiler.memory_swap_marks", "Swap marks", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: switch between Live (leaks) and Growth (`editor.memory_allocations { action: "view", kind }`, ADR-13705).
    PROFILER_MEMORY_QUERY_KIND = ("profiler.memory_query_kind", "Query mode", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: switch grouping between Callstack, Owner and Subsystem (`editor.memory_allocations { action: "view", group_by }`, ADR-13705).
    PROFILER_MEMORY_GROUP_BY = ("profiler.memory_group_by", "Group by", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: expand or collapse the selected callstack's frames (`editor.memory_allocations { action: "view", expand | collapse }`, ADR-13705).
    PROFILER_MEMORY_EXPAND_FRAMES = ("profiler.memory_expand_frames", "Expand frames", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: expand every callstack group (`editor.memory_allocations { action: "view", expand_all: true }`, ADR-13705).
    PROFILER_MEMORY_EXPAND_ALL = ("profiler.memory_expand_all", "Expand all", "profiler", Method("editor.memory_allocations"));
    /// Profiler ▸ Memory ▸ Allocation queries: collapse every callstack group (`editor.memory_allocations { action: "view", expand_all: false }`, ADR-13705).
    PROFILER_MEMORY_COLLAPSE_ALL = ("profiler.memory_collapse_all", "Collapse all", "profiler", Method("editor.memory_allocations"));
    /// Terrain ▸ Splines → Attach the selected spline as a road (`editor.terrain_spline { op: "attach" }`).
    TERRAIN_SPLINE_ATTACH = ("terrain.spline_attach", "Attach as road", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Apply width and falloff (`editor.terrain_spline { op: "set" }`).
    TERRAIN_SPLINE_SET = ("terrain.spline_set", "Apply width", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Insert a point after the chosen one (`editor.terrain_spline { op: "insert_point" }`).
    TERRAIN_SPLINE_INSERT = ("terrain.spline_insert", "Insert point", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Remove the chosen point (`editor.terrain_spline { op: "remove_point" }`).
    TERRAIN_SPLINE_REMOVE = ("terrain.spline_remove", "Remove point", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Paint the layer under the road (`editor.terrain_spline { op: "paint" }`).
    TERRAIN_SPLINE_PAINT = ("terrain.spline_paint", "Apply paint", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Place the prefab along the road (`editor.terrain_spline { op: "mesh" }`).
    TERRAIN_SPLINE_MESH = ("terrain.spline_mesh", "Apply meshes", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Split at the chosen point (`editor.terrain_spline { op: "split" }`).
    TERRAIN_SPLINE_SPLIT = ("terrain.spline_split", "Split at point", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Join the second selected spline (`editor.terrain_spline { op: "join" }`).
    TERRAIN_SPLINE_JOIN = ("terrain.spline_join", "Join selected", "terrain_panel", Method("editor.terrain_spline"));
    /// Terrain ▸ Splines → Detach, giving the ground back (`editor.terrain_spline { op: "detach" }`).
    TERRAIN_SPLINE_DETACH = ("terrain.spline_detach", "Detach road", "terrain_panel", Method("editor.terrain_spline"));
    /// Outliner row menu → Pin to top: keeps the row at the top of the tree across sorts and filters (`editor.outliner_pin`, ADR-14151).
    OUTLINER_PIN_ROW = ("outliner.pin_row", "Pin to top", "outliner", Method("editor.outliner_pin"));
    /// Outliner row menu / pin button → Unpin from top (`editor.outliner_pin`, ADR-14151).
    OUTLINER_UNPIN_ROW = ("outliner.unpin_row", "Unpin from top", "outliner", Method("editor.outliner_pin"));
    /// Outliner Columns menu → Unpin all rows (`editor.outliner_pin { clear: true }`, ADR-14151).
    OUTLINER_UNPIN_ALL = ("outliner.unpin_all", "Unpin all rows", "outliner", Method("editor.outliner_pin"));
    /// Terrain ▸ Region mask → Toggle mask painting in the viewport (`editor.terrain_mask { op: "mode" }`).
    TERRAIN_MASK_MODE = ("terrain.mask_mode", "Paint mask", "terrain_panel", Method("editor.terrain_mask"));
    /// Terrain ▸ Region mask → Show or hide the painted mask overlay (`editor.terrain_mask { op: "show" | "hide" }`).
    TERRAIN_MASK_VISIBLE = ("terrain.mask_visible", "Show mask", "terrain_panel", Method("editor.terrain_mask"));
    /// Terrain ▸ Region mask → Invert the terrain region mask (`editor.terrain_mask { op: "invert" }`).
    TERRAIN_MASK_INVERT = ("terrain.mask_invert", "Invert mask", "terrain_panel", Method("editor.terrain_mask"));
    /// Terrain ▸ Region mask → Clear the terrain region mask (`editor.terrain_mask { op: "clear" }`).
    TERRAIN_MASK_CLEAR = ("terrain.mask_clear", "Clear mask", "terrain_panel", Method("editor.terrain_mask"));
    /// Content Browser list column header and Sort menu (`editor.content_columns { sort_by }`, ADR-13687).
    CONTENT_SORT = ("content.sort", "Sort", "content_browser", Method("editor.content_columns"));
    /// Content Browser Sort menu → Ascending / Descending (`editor.content_columns { sort_direction }`, ADR-13687).
    CONTENT_SORT_DIRECTION = ("content.sort_direction", "Sort direction", "content_browser", Method("editor.content_columns"));
    /// Content Browser list Columns menu (`editor.content_columns { columns }`, ADR-13687).
    CONTENT_COLUMNS = ("content.columns", "Columns", "content_browser", Method("editor.content_columns"));
    /// Content Browser toolbar and View menu → Flat view (`editor.content_columns { flat }`, ADR-13687).
    CONTENT_FLAT_VIEW = ("content.flat_view", "Flat view", "content_browser", Method("editor.content_columns"));
    /// Content Browser View menu → Export CSV… (`editor.content_export_csv`, ADR-13687).
    CONTENT_EXPORT_CSV = ("content.export_csv", "Export CSV…", "content_browser", OsDialog("editor.content_export_csv"));
    /// Content Browser toolbar → Lock folder (`editor.content_lock`, ADR-13687).
    CONTENT_LOCK_FOLDER = ("content.lock_folder", "Lock folder", "content_browser", Method("editor.content_lock"));
    /// Content Browser View menu → New Content Browser (`editor.command { run: "window.new_content" }`, ADR-13687).
    CONTENT_NEW_BROWSER = ("content.new_browser", "New Content Browser", "content_browser", Command("window.new_content"));
    /// Viewport right-click menu → Place here (`editor.place_asset { x, y }`, ADR-14938).
    CONTENT_PLACE_AT_CLICK = ("content.place_at_click", "Place here", "viewport.place_menu", Method("editor.place_asset"));
    /// Viewport right-click menu → Replace selected (`editor.replace_with_asset`, ADR-14938).
    CONTENT_REPLACE_SELECTED = ("content.replace_selected", "Replace selected", "viewport.place_menu", Method("editor.replace_with_asset"));
    /// Texture drop offer → Make material (`editor.drop_asset { make_material: true }`, ADR-14938).
    CONTENT_MAKE_MATERIAL = ("content.make_material", "Make material", "viewport.texture_offer", Method("editor.drop_asset"));
    /// Texture drop offer → Cancel (closes the offer; nothing is written).
    CONTENT_MAKE_MATERIAL_CANCEL = ("content.make_material_cancel", "Cancel", "viewport.texture_offer", ActionPath::ViewOnly);
    /// Content Browser list header's column menu → an extension column (`editor.content_extension_columns`, ADR-14939).
    CONTENT_EXTENSION_COLUMNS = ("content.extension_columns", "Extension columns", "content_browser", Method("editor.content_extension_columns"));
    /// Create → River (a three-point water spline, 20 m long, 4 m wide, 1.5 m deep, flowing at 1 m/s; ADR-14915).
    CREATE_RIVER = ("create.river", "River", "shell.create", Method("editor.create_entity"));
    /// Create → Lake (a closed four-point water spline of 10 m radius, 2 m deep; ADR-14915).
    CREATE_LAKE = ("create.lake", "Lake", "shell.create", Method("editor.create_entity"));
    /// Create → Ocean edge (a two-point shore line at the focus height, water on its right; ADR-14915).
    CREATE_OCEAN_EDGE = ("create.ocean_edge", "Ocean edge", "shell.create", Method("editor.create_entity"));
    /// Terrain ▸ Water spline → Apply the point's width, depth and speed (`editor.water_spline { op: "set_point" }`).
    WATER_SPLINE_SET_POINT = ("water.spline_set_point", "Apply point", "terrain_panel", Method("editor.water_spline"));
    /// Terrain ▸ Water spline → Reverse the flow (`editor.water_spline { op: "reverse" }`).
    WATER_SPLINE_REVERSE = ("water.spline_reverse", "Reverse flow", "terrain_panel", Method("editor.water_spline"));
    /// Terrain ▸ Water spline → Apply the carve settings (`editor.water_spline { op: "carve" }`).
    WATER_SPLINE_CARVE = ("water.spline_carve", "Apply carve", "terrain_panel", Method("editor.water_spline"));
    /// Tools menu and Tools panel → Generative assets… (`window.generative_assets`; ADR-14231).
    TOOLS_GENERATIVE_ASSETS = ("window.generative_assets", "Generative assets…", "generative_asset", Command("window.generative_assets"));
    /// Generative assets → Configure (`editor.generative_asset { action: "configure" }`; ADR-14231).
    GENERATIVE_CONFIGURE = ("generative.configure", "Configure", "generative_asset", Method("editor.generative_asset"));
    /// Generative assets → Clear provider (`editor.generative_asset { action: "configure", clear: true }`; ADR-14231).
    GENERATIVE_CLEAR_PROVIDER = ("generative.clear_provider", "Clear provider", "generative_asset", Method("editor.generative_asset"));
    /// Generative assets → Generate texture (`editor.generative_asset { action: "start" }`; ADR-14231).
    GENERATIVE_START = ("generative.start", "Generate texture", "generative_asset", Method("editor.generative_asset"));
    /// Generative assets → Accept as new asset (`editor.generative_asset { action: "accept", confirm: true }`; ADR-14231).
    GENERATIVE_ACCEPT = ("generative.accept", "Accept as new asset", "generative_asset", Method("editor.generative_asset"));
    /// Generative assets → Discard request/result (`editor.generative_asset { action: "discard" }`; ADR-14231).
    GENERATIVE_DISCARD = ("generative.discard", "Discard request/result", "generative_asset", Method("editor.generative_asset"));
    /// Generative assets → Open Tools panel for a stopped provider tool (`editor.tool_panel { tool }`).
    GENERATIVE_OPEN_TOOLS = ("generative.open_tools", "Open Tools panel", "generative_asset", Method("editor.tool_panel"));
    /// Generative assets → Copy digest of the staged image (`editor.generative_asset` status `asset.digest`).
    GENERATIVE_COPY_DIGEST = ("generative.copy_digest", "Copy digest", "generative_asset", Method("editor.generative_asset"));
    /// Generative assets → history row → Reveal in Content Browser (`editor.generative_asset { action: "reveal", seq }`).
    GENERATIVE_REVEAL = ("generative.reveal", "Reveal in Content Browser", "generative_asset", Method("editor.generative_asset"));
    /// World Settings ▸ Level storage dirty confirmation → Save and convert (`editor.save_level` + `editor.level_storage_set`, ADR-15014).
    LEVEL_STORAGE_SAVE_AND_CONVERT = ("level_storage.save_and_convert", "Save and convert", "world_settings", Confirm("editor.level_storage_set"));
    /// World Settings ▸ Level storage dirty confirmation → Cancel (dismisses prompt, ADR-15014).
    LEVEL_STORAGE_CANCEL_CONVERT = ("level_storage.cancel_convert", "Cancel", "world_settings", ActionPath::ViewOnly);
    /// Content Browser ▸ `.level.ron` context menu → Convert to one file per entity (`editor.level_storage_set { mode: "dir_readable" }`, ADR-15014).
    CONTENT_CONVERT_LEVEL_DIR = ("content.convert_level_dir", "Convert to one file per entity", "content_browser", Method("editor.level_storage_set"));
    /// Profiler Timeline: keep the retained strip fitted to the view (`editor.profiler_select`, ADR-15101).
    PROFILER_RANGE_AUTO_FIT = ("profiler.range_auto_fit", "Auto fit", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: zoom to the picked range when it changes (`editor.profiler_select`, ADR-15101).
    PROFILER_RANGE_FOLLOW = ("profiler.range_follow", "Follow selection", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: clear the time range (`editor.profiler_select`, ADR-15101).
    PROFILER_RANGE_CLEAR = ("profiler.range_clear", "Clear range", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: stop dimming every span except one (`editor.profiler_select`, ADR-15101).
    PROFILER_RANGE_CLEAR_ISOLATION = ("profiler.range_clear_isolation", "Clear isolation", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: show two nesting levels (`editor.profiler_select`, ADR-15101).
    PROFILER_DEPTH_COMPACT = ("profiler.depth_compact", "Depth 2", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: show eight nesting levels (`editor.profiler_select`, ADR-15101).
    PROFILER_DEPTH_NORMAL = ("profiler.depth_normal", "Depth 8", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: show every nesting level (`editor.profiler_select`, ADR-15101).
    PROFILER_DEPTH_FULL = ("profiler.depth_full", "All depths", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: color bars by span name (`editor.profiler_select`, ADR-15101).
    PROFILER_COLOR_NAME = ("profiler.color_name", "Color by name", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: color bars by duration (`editor.profiler_select`, ADR-15101).
    PROFILER_COLOR_DURATION = ("profiler.color_duration", "Color by duration", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: one table row per span name (`editor.profiler_range_table`, ADR-15101).
    PROFILER_MODE_INSTANCE = ("profiler.mode_instance", "Per instance", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: one table row per span name per frame (`editor.profiler_range_table`, ADR-15101).
    PROFILER_MODE_FRAME = ("profiler.mode_frame", "Per frame", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: count frames that contain no matching span (`editor.profiler_range_table`, ADR-15101).
    PROFILER_INCLUDE_EMPTY = ("profiler.include_empty", "Include empty frames", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: clip span times to the selected range (`editor.profiler_range_table`, ADR-15101).
    PROFILER_CLIP_RANGE = ("profiler.clip_range", "Clip to range", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: do not group table rows (`editor.profiler_range_table`, ADR-15101).
    PROFILER_GROUP_FLAT = ("profiler.group_flat", "Group flat", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: group table rows by thread (`editor.profiler_range_table`, ADR-15101).
    PROFILER_GROUP_THREAD = ("profiler.group_thread", "Group by thread", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: group table rows by category (`editor.profiler_range_table`, ADR-15101).
    PROFILER_GROUP_CATEGORY = ("profiler.group_category", "Group by category", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: group table rows by count decade (`editor.profiler_range_table`, ADR-15101).
    PROFILER_GROUP_DECADE = ("profiler.group_decade", "Group by count", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: copy the range table as tab-separated text (`editor.profiler_range_table`, ADR-15101).
    PROFILER_COPY_TSV = ("profiler.copy_tsv", "Copy table", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: copy the highlighted row (`editor.profiler_range_table`, ADR-15101).
    PROFILER_COPY_ROW = ("profiler.copy_row", "Copy row", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: the span search field (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH = ("profiler.search", "Find spans", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: select the next search match (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH_NEXT = ("profiler.search_next", "Next match", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: select the previous search match (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH_PREV = ("profiler.search_prev", "Previous match", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: match the whole span name (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH_EXACT = ("profiler.search_exact", "Exact name", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: match letter case (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH_CASE = ("profiler.search_case", "Match case", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: search only inside the selected range (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH_IN_RANGE = ("profiler.search_in_range", "Inside range", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: wrap next and previous at the ends (`editor.profiler_find`, ADR-15101).
    PROFILER_SEARCH_WRAP = ("profiler.search_wrap", "Wrap search", "profiler", Method("editor.profiler_find"));
    /// Profiler Timeline: select the longest instance of the highlighted span (`editor.profiler_select`, ADR-15101).
    PROFILER_JUMP_LONGEST = ("profiler.jump_longest", "Jump to longest", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: select the shortest instance of the highlighted span (`editor.profiler_select`, ADR-15101).
    PROFILER_JUMP_SHORTEST = ("profiler.jump_shortest", "Jump to shortest", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: dim every span except the highlighted name (`editor.profiler_select`, ADR-15101).
    PROFILER_ISOLATE = ("profiler.isolate", "Isolate span", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: plot the highlighted span on the frame strip (`editor.profiler_select`, ADR-15101).
    PROFILER_PLOT_SPAN = ("profiler.plot_span", "Plot on strip", "profiler", Method("editor.profiler_select"));
    /// Profiler Timeline: sort the range table by name (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_NAME = ("profiler.sort_name", "Sort by name", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by count (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_COUNT = ("profiler.sort_count", "Sort by count", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by inclusive total (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_INCLUSIVE = ("profiler.sort_inclusive", "Sort by inclusive", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by exclusive total (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_EXCLUSIVE = ("profiler.sort_exclusive", "Sort by exclusive", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by minimum (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_MIN = ("profiler.sort_min", "Sort by minimum", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by maximum (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_MAX = ("profiler.sort_max", "Sort by maximum", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by mean (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_MEAN = ("profiler.sort_mean", "Sort by mean", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: sort the range table by median (`editor.profiler_range_table`, ADR-15101).
    PROFILER_SORT_MEDIAN = ("profiler.sort_median", "Sort by median", "profiler", Method("editor.profiler_range_table"));
    /// Profiler Timeline: show who called the highlighted span (`editor.profiler_call_trees`, ADR-15117).
    PROFILER_CALLERS = ("profiler.callers", "Callers", "profiler", Method("editor.profiler_call_trees"));
    /// Profiler Timeline: show what the highlighted span called (`editor.profiler_call_trees`, ADR-15117).
    PROFILER_CALLEES = ("profiler.callees", "Callees", "profiler", Method("editor.profiler_call_trees"));
    /// Profiler capture menu: write a capture without stopping recording (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_SNAPSHOT = ("profiler.capture_snapshot", "Snapshot", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: pin a bookmark on the frame strip (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_BOOKMARK = ("profiler.capture_bookmark", "Bookmark", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: write a screenshot marker (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_SCREENSHOT = ("profiler.capture_screenshot", "Screenshot", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: list recent captures (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_LIST = ("profiler.capture_list", "Recent captures", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: rename the path in the capture field (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_RENAME = ("profiler.capture_rename", "Rename capture", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: delete the path in the capture field (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_DELETE = ("profiler.capture_delete", "Delete capture", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: open a capture into the panel (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_OPEN = ("profiler.capture_open", "Open capture", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler capture menu: reveal a capture in the file manager (`editor.profiler_capture_menu`, ADR-15117).
    PROFILER_CAPTURE_REVEAL = ("profiler.capture_reveal", "Reveal capture", "profiler", Method("editor.profiler_capture_menu"));
    /// Profiler: write the focused table as CSV (`editor.profiler_export`, ADR-15116).
    PROFILER_EXPORT_CSV = ("profiler.export_csv", "Export CSV", "profiler", Method("editor.profiler_export"));
    /// Profiler Timeline: write the spans in the selected range as CSV (`editor.profiler_export`, ADR-15116).
    PROFILER_EXPORT_SPANS = ("profiler.export_spans", "Export span CSV", "profiler", Method("editor.profiler_export"));
    /// Profiler: write a table that asked for a size confirmation (`editor.profiler_export`, ADR-15116).
    PROFILER_EXPORT_CONFIRM = ("profiler.export_confirm", "Export anyway", "profiler", Method("editor.profiler_export"));
    /// Output Log: drop the kept lines and the unread counts (`editor.log_counts`, ADR-15116).
    LOG_CLEAR = ("log.clear", "Clear", "log", Method("editor.log_counts"));
    /// Shared material values → Add a scalar entry (`editor.shared_values_edit { op: "add" }`).
    SHARED_ADD_SCALAR = ("shared.add_scalar", "Add scalar", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Add a two-component entry.
    SHARED_ADD_VEC2 = ("shared.add_vec2", "Add vec2", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Add a three-component entry.
    SHARED_ADD_VEC3 = ("shared.add_vec3", "Add vec3", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Add a color entry.
    SHARED_ADD_COLOR = ("shared.add_color", "Add color", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Add a four-component entry.
    SHARED_ADD_VEC4 = ("shared.add_vec4", "Add vec4", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Save the open `.matparams.ron` (`editor.shared_values_save`).
    SHARED_SAVE = ("shared.save", "Save", "shared_material_values", Method("editor.shared_values_save"));
    /// Shared material values → Rescan materials that read the open set (`editor.shared_value_refs`).
    SHARED_REFRESH_REFS = ("shared.refresh_refs", "Refresh uses", "shared_material_values", Method("editor.shared_value_refs"));
    /// Shared material values → Delete the selected entry (`editor.shared_values_edit { op: "delete" }`).
    SHARED_DELETE_ENTRY = ("shared.delete_entry", "Delete entry", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Confirm delete: readers become constants (`editor.shared_values_edit`).
    SHARED_CONFIRM_DELETE = ("shared.confirm_delete", "Convert to constants", "shared_material_values", Confirm("editor.shared_values_edit"));
    /// Shared material values → Dismiss the delete confirmation. View state, not an undo step.
    SHARED_DELETE_CANCEL = ("shared.delete_cancel", "Cancel", "shared_material_values", ActionPath::ViewOnly);
    /// Shared material values → Project scope (`editor.shared_values_edit` scope).
    SHARED_SCOPE_PROJECT = ("shared.scope_project", "Project", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Level scope. The file does not store scope.
    SHARED_SCOPE_LEVEL = ("shared.scope_level", "Level", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Move the selected entry earlier in slot order.
    SHARED_MOVE_UP = ("shared.move_up", "Move up", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Move the selected entry later in slot order.
    SHARED_MOVE_DOWN = ("shared.move_down", "Move down", "shared_material_values", Method("editor.shared_values_edit"));
    /// Shared material values → Select an entry row. Selection stays off the undo stack.
    SHARED_SELECT_ENTRY = ("shared.select_entry", "Select entry", "shared_material_values", ActionPath::ViewOnly);
    /// Material graph → Add a shared-value node (`editor.matgraph_edit`).
    MATGRAPH_ADD_SHARED = ("matgraph.add_shared", "Shared value", "material_graph", Method("editor.matgraph_edit"));
    /// Material graph → Open the shared-value set this node reads (`editor.shared_values_open`).
    MATGRAPH_OPEN_SHARED = ("matgraph.open_shared", "Open set", "material_graph", Method("editor.shared_values_open"));
    /// Create → Blockout → Ground plane (`editor.grid_block`).
    BLOCKOUT_GRID_GROUND = ("blockout.grid_ground", "Ground plane", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → Front plane (`editor.grid_block`).
    BLOCKOUT_GRID_FRONT = ("blockout.grid_front", "Front plane", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → Side plane (`editor.grid_block`).
    BLOCKOUT_GRID_SIDE = ("blockout.grid_side", "Side plane", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the construction plane back one cell (`editor.grid_block`).
    BLOCKOUT_GRID_PLANE_BACK = ("blockout.grid_plane_back", "Plane back", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the construction plane forward one cell (`editor.grid_block`).
    BLOCKOUT_GRID_PLANE_FORWARD = ("blockout.grid_plane_forward", "Plane forward", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → halve the cell size (`editor.grid_block`).
    BLOCKOUT_GRID_FINER = ("blockout.grid_finer", "Finer cells", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → double the cell size (`editor.grid_block`).
    BLOCKOUT_GRID_COARSER = ("blockout.grid_coarser", "Coarser cells", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the cursor one cell toward -i (`editor.grid_block`).
    BLOCKOUT_GRID_CELL_LEFT = ("blockout.grid_cell_left", "Cell left", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the cursor one cell toward +i (`editor.grid_block`).
    BLOCKOUT_GRID_CELL_RIGHT = ("blockout.grid_cell_right", "Cell right", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the cursor one cell toward -j (`editor.grid_block`).
    BLOCKOUT_GRID_CELL_BACK = ("blockout.grid_cell_back", "Cell back", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the cursor one cell toward +j (`editor.grid_block`).
    BLOCKOUT_GRID_CELL_FORWARD = ("blockout.grid_cell_forward", "Cell forward", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the cursor one cell toward -k (`editor.grid_block`).
    BLOCKOUT_GRID_CELL_DOWN = ("blockout.grid_cell_down", "Cell down", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → move the cursor one cell toward +k (`editor.grid_block`).
    BLOCKOUT_GRID_CELL_UP = ("blockout.grid_cell_up", "Cell up", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → the +i face (`editor.grid_block`). The words keep the catalog key
    /// distinct: a sign character is not part of a table key.
    BLOCKOUT_GRID_FACE_POS_I = ("blockout.grid_face_pos_i", "Face plus I", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → the -i face (`editor.grid_block`).
    BLOCKOUT_GRID_FACE_NEG_I = ("blockout.grid_face_neg_i", "Face minus I", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → the +j face (`editor.grid_block`).
    BLOCKOUT_GRID_FACE_POS_J = ("blockout.grid_face_pos_j", "Face plus J", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → the -j face (`editor.grid_block`).
    BLOCKOUT_GRID_FACE_NEG_J = ("blockout.grid_face_neg_j", "Face minus J", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → the +k face (`editor.grid_block`).
    BLOCKOUT_GRID_FACE_POS_K = ("blockout.grid_face_pos_k", "Face plus K", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → the -k face (`editor.grid_block`).
    BLOCKOUT_GRID_FACE_NEG_K = ("blockout.grid_face_neg_k", "Face minus K", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → decrease how many cubes a push or pull covers (`editor.grid_block`).
    BLOCKOUT_GRID_FEWER = ("blockout.grid_fewer", "Fewer blocks", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → increase how many cubes a push or pull covers (`editor.grid_block`).
    BLOCKOUT_GRID_MORE = ("blockout.grid_more", "More blocks", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → push cubes along the chosen face (`editor.grid_block`).
    BLOCKOUT_GRID_PUSH = ("blockout.grid_push", "Push blocks", "blockout", Method("editor.grid_block"));
    /// Create → Blockout → pull cubes along the chosen face (`editor.grid_block`).
    BLOCKOUT_GRID_PULL = ("blockout.grid_pull", "Pull blocks", "blockout", Method("editor.grid_block"));
    /// Sequence timeline → Toggle shot thumbnails on the cut row (`editor.seq_shot_thumbs { op: "prefs", enabled }`, ADR-14895).
    SEQ_SHOT_THUMBS_TOGGLE = ("seq.shot_thumbs_toggle", "Shot thumbnails", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline → Small shot thumbnail row size (`editor.seq_shot_thumbs { op: "prefs", size: "small" }`, ADR-14895).
    SEQ_SHOT_THUMBS_SIZE_SMALL = ("seq.shot_thumbs_size_small", "Small", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline → Medium shot thumbnail row size (`editor.seq_shot_thumbs { op: "prefs", size: "medium" }`, ADR-14895).
    SEQ_SHOT_THUMBS_SIZE_MEDIUM = ("seq.shot_thumbs_size_medium", "Medium", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline → Large shot thumbnail row size (`editor.seq_shot_thumbs { op: "prefs", size: "large" }`, ADR-14895).
    SEQ_SHOT_THUMBS_SIZE_LARGE = ("seq.shot_thumbs_size_large", "Large", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline → Refresh all shot thumbnails on demand (`editor.seq_shot_thumbs { op: "refresh", all: true }`, ADR-14895).
    SEQ_SHOT_THUMBS_REFRESH_ALL = ("seq.shot_thumbs_refresh_all", "Refresh thumbnails", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline cut menu → Refresh one shot's thumbnail (`editor.seq_shot_thumbs { op: "refresh", shot }`, ADR-14895).
    SEQ_SHOT_THUMBS_REFRESH_ONE = ("seq.shot_thumbs_refresh_one", "Refresh thumbnail", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline cut menu → Refresh shot thumbnail at playhead (`editor.seq_shot_thumbs { op: "refresh", shot, use_playhead: true }`, ADR-14895).
    SEQ_SHOT_THUMBS_REFRESH_PLAYHEAD = ("seq.shot_thumbs_refresh_playhead", "Refresh at playhead", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline cut menu → Pin current playhead frame for shot thumbnail (`editor.seq_shot_thumbs { op: "pin_frame", shot, frame }`, ADR-14895).
    SEQ_SHOT_THUMBS_PIN_FRAME = ("seq.shot_thumbs_pin_frame", "Pin playhead frame", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline cut menu → Reset shot thumbnail to first frame (`editor.seq_shot_thumbs { op: "pin_frame", shot, frame: null }`, ADR-14895).
    SEQ_SHOT_THUMBS_RESET_FRAME = ("seq.shot_thumbs_reset_frame", "Reset thumbnail frame", "seq_timeline", Method("editor.seq_shot_thumbs"));
    /// Sequence timeline → Add a synthesis path track (`editor.seq_track_edit { op: "add", kind: "path" }`, ADR-15747).
    SEQ_PATH_ADD_TRACK = ("seq.path_add_track", "Add path track", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Add a speed profile knot (`editor.seq_track_edit { op: "path", action: "add_speed_point" }`, ADR-15747).
    SEQ_PATH_SPEED_ADD = ("seq.path_speed_add", "Add knot", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Remove the last speed profile knot (`editor.seq_track_edit { op: "path", action: "remove_speed_point" }`, ADR-15747).
    SEQ_PATH_SPEED_REMOVE = ("seq.path_speed_remove", "Remove knot", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Clear speed profile (`editor.seq_track_edit { op: "path", action: "set_speed_profile", value: [] }`, ADR-15747).
    SEQ_PATH_SPEED_CLEAR = ("seq.path_speed_clear", "Clear speed", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Set or add a typed verb entry (`editor.seq_track_edit { op: "path", action: "set_verb" }`, ADR-15747).
    SEQ_PATH_VERB_SET = ("seq.path_verb_set", "Set verb", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Remove a typed verb entry (`editor.seq_track_edit { op: "path", action: "remove_verb" }`, ADR-15747).
    SEQ_PATH_VERB_REMOVE = ("seq.path_verb_remove", "Remove verb", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Reset verb table to defaults (`editor.seq_track_edit { op: "path", action: "reset_verbs" }`, ADR-15747).
    SEQ_PATH_VERB_RESET = ("seq.path_verb_reset", "Reset verbs", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Add a timed verb cue at the playhead (`editor.seq_track_edit { op: "path", action: "add_verb_cue" }`, ADR-15747).
    SEQ_PATH_CUE_ADD = ("seq.path_cue_add", "Add cue", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Remove the last verb cue (`editor.seq_track_edit { op: "path", action: "remove_verb_cue" }`, ADR-15747).
    SEQ_PATH_CUE_REMOVE = ("seq.path_cue_remove", "Remove cue", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Save path constraints to `.synth.ron` (`editor.seq_track_edit { op: "path", action: "save_constraint" }`, ADR-15747).
    SEQ_PATH_SAVE_CONSTRAINT = ("seq.path_save_constraint", "Save constraints", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Load path constraints from `.synth.ron` (`editor.seq_track_edit { op: "path", action: "load_constraint" }`, ADR-15747).
    SEQ_PATH_LOAD_CONSTRAINT = ("seq.path_load_constraint", "Load constraints", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Preview motion synthesis without writing (`editor.seq_track_edit { op: "path", action: "preview" }`, ADR-15747).
    SEQ_PATH_PREVIEW = ("seq.path_preview", "Preview synth", "seq_timeline", Method("editor.seq_track_edit"));
    /// Sequence timeline → Synthesize clip from path track (`editor.seq_track_edit { op: "path", action: "synthesize" }`, ADR-15747).
    SEQ_PATH_SYNTHESIZE = ("seq.path_synthesize", "Synthesize clip", "seq_timeline", Method("editor.seq_track_edit"));
    /// Viewport pane → axis orientation widget: an axis end, the center, a drag
    /// (`editor.pane_view`, ADR-12769).
    VIEWPORT_AXIS_WIDGET = ("viewport.axis_widget", "Axis orientation widget", "viewport.pane", Method("editor.pane_view"));
    /// Sessions → LAN discovery (`editor.discovery`).
    SESSIONS_DISCOVERY = ("sessions.discovery", "LAN discovery", "sessions", Method("editor.discovery"));
    /// Sessions → Add a manual host:port (`editor.session_add`).
    SESSIONS_ADD = ("sessions.add", "Add", "sessions", Method("editor.session_add"));
    /// Sessions → Open the selected instance in Tracy (`editor.tracy_open`).
    SESSIONS_OPEN_TRACY = ("sessions.open_tracy", "Open in Tracy", "sessions", Method("editor.tracy_open"));
    /// Sessions → Claim the selected instance's device (`editor.device_claim`).
    SESSIONS_CLAIM = ("sessions.claim", "Claim", "sessions", Method("editor.device_claim"));
    /// Sessions → Release the selected instance's device (`editor.device_claim`).
    SESSIONS_RELEASE = ("sessions.release", "Release", "sessions", Method("editor.device_claim"));
    /// Sessions → toggle one instance in the selection (`editor.session_select`).
    SESSIONS_SELECT = ("sessions.select", "Select instance", "sessions", Method("editor.session_select"));
    /// Profiler → pin its targets to the current selection (`editor.session_select`).
    SESSIONS_PIN_PROFILER = ("sessions.pin_profiler", "Pin profiler", "sessions", Method("editor.session_select"));
    /// Output Log → pin its targets to the current selection (`editor.session_select`).
    SESSIONS_PIN_LOG = ("sessions.pin_log", "Pin log", "sessions", Method("editor.session_select"));
    /// Console → pin its targets to the current selection (`editor.session_select`).
    SESSIONS_PIN_CONSOLE = ("sessions.pin_console", "Pin console", "sessions", Method("editor.session_select"));
    /// Tests → pin its targets to the current selection (`editor.session_select`).
    SESSIONS_PIN_TESTS = ("sessions.pin_tests", "Pin tests", "sessions", Method("editor.session_select"));
    /// Profiler source list → choose a session instance (`editor.session_select`).
    SESSIONS_PICK_PROFILER = ("sessions.pick_profiler", "Session source", "sessions", Method("editor.session_select"));
    /// Launch Profiles → profiling off. View state on the session registry, not the profile file.
    SESSIONS_PROFILING_OFF = ("sessions.profiling_off", "Off", "launch_profiles", ActionPath::ViewOnly);
    /// Launch Profiles → editor profiler. View state on the session registry.
    SESSIONS_PROFILING_EDITOR = ("sessions.profiling_editor", "Editor profiler", "launch_profiles", ActionPath::ViewOnly);
    /// Launch Profiles → Tracy. View state on the session registry.
    SESSIONS_PROFILING_TRACY = ("sessions.profiling_tracy", "Tracy", "launch_profiles", ActionPath::ViewOnly);
    /// Material panel → Convert to graph (MAT-16).
    MATERIAL_CONVERT_TO_GRAPH = ("material.convert_to_graph", "Convert to graph", "material_editor", Method("editor.material_convert_to_graph"));
    /// Material panel → Analyze materials… (AST-22).
    MATERIAL_ANALYZE = ("material.analyze", "Analyze materials…", "material_editor", Method("editor.material_analyze"));
    /// Material analyzer → Analyze: scan the project's materials again.
    MATERIAL_ANALYZER_RUN = ("material_analyzer.run", "Analyze", "material_analyzer", Method("editor.material_analyze"));
    /// Material analyzer → a member row: open that material.
    MATERIAL_ANALYZER_OPEN_MEMBER = ("material_analyzer.open_member", "Open material", "material_analyzer", Method("editor.open_asset"));
    /// Inspector header → Back through what the Inspector showed (Alt+Left).
    INSPECTOR_HISTORY_BACK = ("inspector.history_back", "Back", "inspector", Method("editor.selection_history"));
    /// Inspector header → Forward through what the Inspector showed (Alt+Right).
    INSPECTOR_HISTORY_FORWARD = ("inspector.history_forward", "Forward", "inspector", Method("editor.selection_history"));
    /// Inspector header → History (docks the history list under the header).
    INSPECTOR_HISTORY_LIST = ("inspector.history_list", "History", "inspector", Method("editor.selection_history"));
    /// Inspector history list → one entry (goes to it).
    INSPECTOR_HISTORY_ENTRY = ("inspector.history_entry", "History entry", "inspector", Method("editor.selection_history"));
    /// Inspector asset card → Open (the asset's editor).
    INSPECTOR_ASSET_OPEN = ("inspector.asset_open", "Open", "inspector", Method("editor.open_asset"));
    /// Inspector asset card → Show in Content Browser.
    INSPECTOR_ASSET_SHOW = ("inspector.asset_show", "Show in Content Browser", "inspector", Method("editor.content_select"));
    /// Universal search → Apply while browsing (Alt+P).
    SEARCH_APPLY_WHILE_BROWSING = ("universal_search.apply", "Apply while browsing", "universal_search", Method("editor.search_view"));
    /// Universal search → Grid view of asset hits (Alt+G).
    SEARCH_GRID_VIEW = ("universal_search.grid", "Grid", "universal_search", Method("editor.search_view"));
    /// Universal search → one Recent pick row.
    SEARCH_RECENT_PICK = ("universal_search.recent", "Recent pick", "universal_search", Method("editor.search"));
    /// Universal search grid → one asset cell.
    SEARCH_GRID_CELL = ("universal_search.grid_cell", "Asset", "universal_search", Method("editor.search"));
    /// Frame Debugger → Replay this draw (ADR-12474, ADR-14117: the next capture replays this draw's pass up to and including it).
    FRAME_DRAW_REPLAY = ("frame_debugger.replay_draw", "Replay this draw", "frame_debugger", Method("editor.frame_capture"));
    /// Physics Recorder → Record. The panel resumes the open capture; `physics.record_start` replaces it.
    PHYSICS_RECORDER_RECORD = ("physics_recorder.record", "Record", "physics_recorder", Method("physics.record_start"));
    /// Physics Recorder → Stop.
    PHYSICS_RECORDER_STOP = ("physics_recorder.stop", "Stop", "physics_recorder", Method("physics.record_stop"));
    /// Physics Recorder → previous recorded step, including the previous segment.
    PHYSICS_RECORDER_STEP_BACK = ("physics_recorder.step_back", "Step back", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder → next recorded step, including the next segment.
    PHYSICS_RECORDER_STEP_FORWARD = ("physics_recorder.step_forward", "Step forward", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder → follow the latest step.
    PHYSICS_RECORDER_LIVE = ("physics_recorder.live", "Live", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder → hold the picked step.
    PHYSICS_RECORDER_SCRUB = ("physics_recorder.scrub", "Scrub", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder → play recorded steps forward.
    PHYSICS_RECORDER_PLAYBACK = ("physics_recorder.playback", "Playback", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder → open a `.physrec` file.
    PHYSICS_RECORDER_OPEN = ("physics_recorder.open", "Open", "physics_recorder", Method("physics.capture_open"));
    /// Physics Recorder → save the capture as a `.physrec` file.
    PHYSICS_RECORDER_SAVE = ("physics_recorder.save", "Save", "physics_recorder", Method("physics.capture_save"));
    /// Physics Recorder outliner → select one body.
    PHYSICS_RECORDER_SELECT_BODY = ("physics_recorder.select_body", "Select body", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder viewport → draw recorded bodies.
    PHYSICS_RECORDER_DRAW_BODIES = ("physics_recorder.draw_bodies", "Bodies", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder viewport → draw recorded contacts.
    PHYSICS_RECORDER_DRAW_CONTACTS = ("physics_recorder.draw_contacts", "Contacts", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder viewport → draw recorded joints.
    PHYSICS_RECORDER_DRAW_JOINTS = ("physics_recorder.draw_joints", "Joints", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder viewport → draw recorded scene queries.
    PHYSICS_RECORDER_DRAW_QUERIES = ("physics_recorder.draw_queries", "Queries", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder viewport → draw tagged user shapes.
    PHYSICS_RECORDER_DRAW_USER = ("physics_recorder.draw_user", "User draws", "physics_recorder", ActionPath::ViewOnly);
    /// Physics Recorder → open a second capture on the same step. View state, not a document edit.
    PHYSICS_RECORDER_COMPARE = ("physics_recorder.compare", "Compare", "physics_recorder", ActionPath::ViewOnly);
    /// Hosted Agent panel: reopen edits after the session budget is reached (ADR-16400).
    AGENT_BUDGET_CONTINUE = ("agent.continue_budget", "Continue", "agent", Method("editor.agent_sessions"));
    /// Generative assets → ask the provider for a cost estimate before generating (ADR-16400).
    GENERATIVE_QUOTE = ("generative.quote", "Quote", "generative_asset", Method("editor.generative_asset"));
    /// Agent panel → write brief.md from the eight suggested headings. An agent stages the same file with review.propose.
    AGENT_CREATE_BRIEF = ("agent.create_brief", "Create brief", "agent", Method("review.propose"));
    /// Agent panel → open brief.md in the text view.
    AGENT_OPEN_BRIEF = ("agent.open_brief", "Open brief", "agent", Method("editor.brief_open"));
    /// Agent panel → start a session whose first message is the typed task title.
    AGENT_TASK_SESSION = ("agent.task_session", "New session for a task…", "agent", Method("editor.agent_sessions"));
    /// Agent panel → run the checked staged calls and abort, so nothing is saved.
    AGENT_STAGED_PREVIEW = ("agent.staged_preview", "Preview checked calls", "agent", Method("editor.agent_sessions"));
    /// Playtest panel → mark the first manual item Works (Alt+W).
    PLAYTEST_WORKS = ("playtest.works", "Works", "playtest", Method("editor.playtest"));
    /// Playtest panel → mark the first manual item Broken (Alt+B).
    PLAYTEST_BROKEN = ("playtest.broken", "Broken", "playtest", Method("editor.playtest"));
    /// Playtest panel → attach the current frame to a manual item (Alt+S).
    PLAYTEST_ATTACH = ("playtest.attach", "Attach screenshot", "playtest", Method("editor.playtest"));
    /// Playtest panel → close the checklist (Alt+Enter).
    PLAYTEST_CLOSE = ("playtest.close", "Close", "playtest", Method("editor.playtest"));
    /// Playtest offer → ask the agent for a checklist. Does not start Play.
    PLAYTEST_CHOICE_CHECKLIST = ("playtest.choice_checklist", "Give me a checklist", "playtest", Method("editor.playtest"));
    /// Playtest offer → the agent tests with its own play methods. Does not start Play.
    PLAYTEST_CHOICE_SELF = ("playtest.choice_self", "Test it yourself", "playtest", Method("editor.playtest"));
    /// Playtest offer → dismiss the question. Does not start Play.
    PLAYTEST_CHOICE_SKIP = ("playtest.choice_skip", "Skip", "playtest", Method("editor.playtest"));
    /// Play-check hold dialog → Play anyway (`editor.play { ignore_check: true }`, spec 32 § 14, ADR-16449).
    PLAY_CHECK_DIALOG_ANYWAY = ("play.check_play_anyway", "Play anyway", "shell.play.check_dialog", Method("editor.play"));
    /// Play-check hold dialog → Cancel: nothing plays (spec 32 § 14, ADR-16449).
    PLAY_CHECK_DIALOG_CANCEL = ("play.check_cancel", "Cancel", "shell.play.check_dialog", Confirm("editor.play"));
    /// Hosted Agent panel: Undo a turn (`editor.agent_sessions { action: "undo_turn" }`).
    AGENT_UNDO_TURN = ("agent.undo_turn", "Undo turn", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Force-undo a turn including later edits by you or another session.
    AGENT_UNDO_TURN_FORCE = ("agent.undo_turn_force", "Undo them as well", "agent", Confirm("editor.agent_sessions"));
    /// Hosted Agent panel: Retry a turn (`editor.agent_sessions { action: "retry_turn" }`).
    AGENT_RETRY_TURN = ("agent.retry_turn", "Retry turn", "agent", Confirm("editor.agent_sessions"));
    /// Undo History panel: Create a named project history marker (`editor.history_mark`).
    HISTORY_MARK = ("history.mark", "Create marker", "undo_history", Method("editor.history_mark"));
    /// Undo History panel: Rename a project history marker (`editor.history_markers { action: "rename" }`).
    HISTORY_MARKER_RENAME = ("history.marker_rename", "Rename marker", "undo_history", Confirm("editor.history_markers"));
    /// Undo History panel: Delete a project history marker (`editor.history_markers { action: "delete" }`).
    HISTORY_MARKER_DELETE = ("history.marker_delete", "Delete marker", "undo_history", Confirm("editor.history_markers"));
    /// Undo History panel: Restore a project history marker (`editor.history_markers { action: "restore", confirm: true }`).
    HISTORY_MARKER_RESTORE = ("history.marker_restore", "Restore marker", "undo_history", Confirm("editor.history_markers"));
    /// Launch bar → run a saved external program (no cook, no build).
    LAUNCH_EXTERNAL = ("launch.external", "External program", "launch_bar", Method("editor.launch"));
    /// Window → Live Tuning. Opens the dock that drives a launched game's dials.
    LIVE_TUNING_OPEN = ("live_tuning.open", "Live Tuning", "window", Method("editor.tune_list"));
    /// Live Tuning → read the running game again.
    LIVE_TUNING_REFRESH = ("live_tuning.refresh", "Refresh", "live_tuning", Method("editor.tune_list"));
    /// Live Tuning → shown values against shipped.
    LIVE_TUNING_DIFF = ("live_tuning.diff", "Diff", "live_tuning", Method("editor.tune_diff"));
    /// Live Tuning → write the shown values into the project's data. Hidden when shipped values live in code.
    LIVE_TUNING_SAVE = ("live_tuning.save", "Save to data", "live_tuning", Method("editor.tune_save"));
    /// Live Tuning → write a patch of the shown values.
    LIVE_TUNING_EXPORT = ("live_tuning.export", "Export patch", "live_tuning", Method("editor.tune_export"));
    /// Live Tuning → put every dial back on its shipped value.
    LIVE_TUNING_REVERT = ("live_tuning.revert", "Revert to shipped", "live_tuning", Method("editor.tune_reset"));
    /// Live Tuning → store the shown values as a named preset.
    LIVE_TUNING_PRESET = ("live_tuning.preset", "Save as preset", "live_tuning", Method("editor.tune_preset_save"));
    /// Live Tuning → show what changed, when, and from where.
    LIVE_TUNING_JOURNAL = ("live_tuning.journal", "Journal", "live_tuning", Method("editor.tune_journal"));
    /// Live Tuning → attach an agent directory that was started outside the editor.
    LIVE_TUNING_ATTACH = ("live_tuning.attach", "Attach", "live_tuning", Method("editor.tune_attach"));
    /// Live Tuning → copy play-world pin changes onto the edit world, then stop.
    LIVE_TUNING_KEEP = ("live_tuning.keep", "Keep", "live_tuning", Method("editor.tune_pin_keep"));
    /// Live Tuning → stop play and drop the tuning changes.
    LIVE_TUNING_DISCARD = ("live_tuning.discard", "Discard", "live_tuning", Method("editor.stop"));
    /// Inspector field menu → pin the field into the Live Tuning dock.
    LIVE_TUNING_PIN_FIELD = ("live_tuning.pin_field", "Pin to Live Tuning", "inspector", Method("editor.tune_pin"));
    /// Show ▸ Agent changes: outline entities the current turn touched (`editor.agent_changes_highlight`).
    VIEW_SHOW_AGENT_CHANGES = ("view.show_agent_changes", "Agent changes", "view.show", Method("editor.agent_changes_highlight"));
    /// Follow the agent focus marker, or a collaborator from that person's row (`editor.collab_follow`).
    VIEW_FOLLOW = ("view.follow", "Follow", "view.show", Method("editor.collab_follow"));
    /// Stop copying a collaborator's camera or framing the agent focus (`editor.collab_follow { stop: true }`).
    VIEW_STOP_FOLLOWING = ("view.stop_following", "Stop following", "view.show", Method("editor.collab_follow"));
    /// Mesh viewer → Add static attachment point (`editor.mesh_attach_points { action: "add" }`, ADR-16599).
    VIEWER_ATTACH_ADD = ("asset_viewer.attach_add", "Add attach point", "asset_viewer", Method("editor.mesh_attach_points"));
    /// Mesh viewer → Rename static attachment point (`editor.mesh_attach_points { action: "rename" }`, ADR-16599).
    VIEWER_ATTACH_RENAME = ("asset_viewer.attach_rename", "Rename", "asset_viewer", Method("editor.mesh_attach_points"));
    /// Mesh viewer → Remove static attachment point (`editor.mesh_attach_points { action: "remove" }`, ADR-16599).
    VIEWER_ATTACH_REMOVE = ("asset_viewer.attach_remove", "Remove", "asset_viewer", Method("editor.mesh_attach_points"));
    /// Inspector → a component that raises entity events → + Rule: give the entity logic and a rule on the component's first event (`editor.logic_attach { entity, event }`).
    INSPECTOR_ADD_RULE = ("inspector.add_rule", "+ Rule", "inspector", Method("editor.logic_attach"));
    /// Project Settings ▸ Agent selects the maker's ceiling.
    PROJECT_SEAT = ("project.seat", "Agent seat", "project_settings", Method("project.seat_set"));
    /// Status bar ▸ Driving ▸ Stop lowers the ceiling to assist.
    SEAT_STOP = ("agent.seat_stop", "Stop", "shell.status", Method("project.seat_set"));
    /// Off-seat connection notification ▸ Disconnect.
    SEAT_DISCONNECT = ("agent.seat_disconnect", "Disconnect", "notifications", Method("editor.seat_client"));
    /// Off-seat connection notification ▸ Allow for this session.
    SEAT_ALLOW = ("agent.seat_allow", "Allow for this session", "notifications", Method("editor.seat_client"));
    /// Agent Changes ▸ Accept an editor proposal.
    SEAT_PROPOSAL_ACCEPT = ("agent_changes.session_accept", "Accept", "agent_changes", Confirm("editor.agent_sessions"));
    /// Agent Changes ▸ Reject an editor proposal.
    SEAT_PROPOSAL_REJECT = ("agent_changes.session_reject", "Reject", "agent_changes", Confirm("editor.agent_sessions"));
    /// Agent Changes ▸ Save level writes the reviewed scene through the save handler.
    SEAT_SAVE_LEVEL = ("agent_changes.save_level", "Save level", "agent_changes", Method("editor.save"));
    /// Viewport toolbar → Grow select (the tool and its window; the methods need no mode).
    GROW_MODE = ("grow.mode", "Grow select", "viewport.toolbar", ActionPath::ViewOnly);
    /// Grow select → Move group (`editor.grow_transform { op: "move" }`).
    GROW_MOVE = ("grow.move", "Move group", "grow_select", Method("editor.grow_transform"));
    /// Grow select → Copy group (`editor.grow_transform { op: "copy" }`).
    GROW_COPY = ("grow.copy", "Copy group", "grow_select", Method("editor.grow_transform"));
    /// Grow select → Clear group (`editor.select_grow { seed: null }`).
    GROW_CLEAR = ("grow.clear", "Clear group", "grow_select", Method("editor.select_grow"));
}

/// The registered action called `id`.
#[must_use]
pub fn find(id: &str) -> Option<&'static EditorAction> {
    ACTIONS.iter().find(|action| action.id == id)
}

/// One registered action a menu drew while [`record_menus`] ran (ADR-7496: the menu drift test
/// compares these with `crate::menus::menu_tree`, what `editor.menu_list` answers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnItem {
    /// The menu path it was drawn under (`File`, `Play/Players`).
    pub menu: String,
    /// The registered action id.
    pub action: &'static str,
    /// The text it showed.
    pub text: String,
}

#[derive(Debug, Default)]
struct MenuRecorder {
    path: Vec<String>,
    items: Vec<DrawnItem>,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static MENU_RECORDER: std::cell::RefCell<Option<MenuRecorder>> =
        const { std::cell::RefCell::new(None) };
}

fn recording_menus() -> bool {
    MENU_RECORDER.with(|recorder| recorder.borrow().is_some())
}

/// Notes a registered action drawn inside a [`menu`] while [`record_menus`] runs.
fn record_drawn(action: &EditorAction, text: &str) {
    MENU_RECORDER.with(|recorder| {
        if let Some(recorder) = recorder.borrow_mut().as_mut()
            && !recorder.path.is_empty()
        {
            let menu = recorder.path.join("/");
            recorder.items.push(DrawnItem {
                menu,
                action: action.id,
                text: text.to_string(),
            });
        }
    });
}

/// [`record_drawn`] for a control drawn in `ui`. Returns the text it shows when the presenter is
/// collecting controls, for [`note_response`].
fn note_drawn(ui: &egui::Ui, action: &EditorAction, text: &str) -> Option<String> {
    record_drawn(action, text);
    crate::ui_routes::collecting(ui.ctx()).then(|| text.to_string())
}

/// Notes where a registered action's control was drawn: for the first-hour guide, and for the
/// presenter (`text` from [`note_drawn`]).
fn note_response(action: &EditorAction, text: Option<String>, response: &egui::Response) {
    crate::first_hour_guide::note_action_rect(&response.ctx, action.id, response.rect, response.layer_id);
    if let Some(text) = text {
        crate::ui_routes::note_action(action.id, &text, response);
    }
}

/// Runs `draw` (one or more UI passes on this thread) and answers every registered action the
/// [`menu`]s drew, in draw order. While it runs, a menu draws its contents in place of its closed
/// popup, so every item of every menu and submenu is seen.
pub fn record_menus<R>(draw: impl FnOnce() -> R) -> (R, Vec<DrawnItem>) {
    MENU_RECORDER.with(|recorder| *recorder.borrow_mut() = Some(MenuRecorder::default()));
    let out = draw();
    let items = MENU_RECORDER
        .with(|recorder| recorder.borrow_mut().take())
        .map(|recorder| recorder.items)
        .unwrap_or_default();
    (out, items)
}

/// A menu-bar menu or a submenu (`ui.menu_button`). Items drawn inside it through the `action_*`
/// helpers are what [`record_menus`] sees under `title`.
pub fn menu<R>(
    ui: &mut egui::Ui,
    title: &'static str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
    if !recording_menus() {
        // The button shows the title in the editor's language; the recorded path stays English
        // (the menu tree and `editor.menu_list` answer English, spec 126 § 3.2).
        let menu = ui.menu_button(crate::menus::menu_title_text(title), add_contents);
        crate::first_hour_guide::note_menu_rect(ui.ctx(), title, menu.response.rect, menu.response.layer_id);
        crate::ui_routes::note_menu(title, &menu.response);
        return menu.inner;
    }
    MENU_RECORDER.with(|recorder| {
        if let Some(recorder) = recorder.borrow_mut().as_mut() {
            recorder.path.push(title.to_string());
        }
    });
    let out = ui.vertical(add_contents).inner;
    MENU_RECORDER.with(|recorder| {
        if let Some(recorder) = recorder.borrow_mut().as_mut() {
            recorder.path.pop();
        }
    });
    Some(out)
}

/// Notes a registered action drawn by a widget that is not a button (a drag grip), so the menu
/// recorder lists it like the buttons.
pub fn action_note(action: &EditorAction) {
    record_drawn(action, &action.label_text());
}

/// The Secondary control (`controls::styled_button`) the plain action buttons draw with, so a
/// restyle of the Secondary kind reaches every panel's action buttons. A Secondary button sets no
/// fill, outline or text color of its own, so the label keeps the theme's hover and pressed text
/// colors and any color a caller's `RichText` carries.
fn secondary_action_button<'a>(ui: &egui::Ui, atoms: impl egui::IntoAtoms<'a>) -> egui::Button<'a> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    crate::controls::styled_button(crate::controls::ButtonKind::Secondary, atoms, &tokens)
}

/// A button for a registered action, labeled with its registry label, in the Secondary style.
pub fn action_button(ui: &mut egui::Ui, action: &EditorAction) -> egui::Response {
    let label = action.label_text();
    let shown = note_drawn(ui, action, &label);
    let response = ui.add(secondary_action_button(ui, label));
    note_response(action, shown, &response);
    response
}

/// A menu item for a registered action (a button inside a `menu_button`).
pub fn action_menu_item(ui: &mut egui::Ui, action: &EditorAction) -> egui::Response {
    let label = action.label_text();
    let shown = note_drawn(ui, action, &label);
    let tip = crate::tooltips::menu_tooltip(ui, action);
    let response = crate::tooltips::attach(ui.button(label), &tip);
    note_response(action, shown, &response);
    response
}

/// A button for a registered action whose label carries live state (`Save level *`,
/// `Undo — Move`), in the Secondary style. The registry label stays the action's name.
pub fn action_button_text(
    ui: &mut egui::Ui,
    action: &EditorAction,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    let text = text.into();
    let shown = note_drawn(ui, action, text.text());
    let response = ui.add(secondary_action_button(ui, text));
    note_response(action, shown, &response);
    response
}

/// A `kind` button for a registered action whose label carries live state or a dialog's own
/// wording (`Close`); the registry label stays the action's name.
pub fn action_button_styled_text(
    ui: &mut egui::Ui,
    action: &EditorAction,
    kind: crate::controls::ButtonKind,
    text: &str,
) -> egui::Response {
    let shown = note_drawn(ui, action, text);
    let response = crate::controls::button(ui, kind, text);
    note_response(action, shown, &response);
    response
}

/// A `kind` button for a registered action, with `icon` (when given) before its label: the
/// brand's Primary for a panel's or dialog's main action, such as the Inspector's Add component.
pub fn action_button_styled(
    ui: &mut egui::Ui,
    action: &EditorAction,
    kind: crate::controls::ButtonKind,
    icon: Option<crate::icons::Icon>,
) -> egui::Response {
    let label = action.label_text();
    let shown = note_drawn(ui, action, &label);
    let response = match icon {
        Some(icon) => crate::icons::icon_button(ui, kind, icon, &label),
        None => crate::controls::button(ui, kind, &label),
    };
    note_response(action, shown, &response);
    response
}

/// [`action_button_text`] with an icon slot of `icon_size` before the text: the slot is a custom
/// atom of the button (id `icon`), so a click on the icon is a click on the button. Returns the
/// response and the slot's rect, where the caller paints the icon (none when the button is not
/// visible).
pub fn action_button_icon_text(
    ui: &mut egui::Ui,
    action: &EditorAction,
    icon: egui::Id,
    icon_size: egui::Vec2,
    text: impl Into<egui::WidgetText>,
) -> (egui::Response, Option<egui::Rect>) {
    let text = text.into();
    let shown = note_drawn(ui, action, text.text());
    let out = egui::Button::new((egui::Atom::custom(icon, icon_size), text)).atom_ui(ui);
    let rect = out.rect(icon);
    let response = out.response;
    note_response(action, shown, &response);
    (response, rect)
}

/// A button for a registered action that is greyed out unless `enabled`, in the Secondary style;
/// `text` overrides the label when given.
pub fn action_enabled(
    ui: &mut egui::Ui,
    enabled: bool,
    action: &EditorAction,
    text: Option<String>,
) -> egui::Response {
    let text = text.unwrap_or_else(|| action.label_text());
    let shown = note_drawn(ui, action, &text);
    let button = secondary_action_button(ui, text);
    let response = ui.add_enabled(enabled, button);
    note_response(action, shown, &response);
    response
}

/// [`action_enabled`] drawn as a main-toolbar button ([`crate::toolbar_chrome::tool_button`]):
/// `icon`, then the label without its leading symbol unless `show` is icon only. The accessible
/// name stays the full label (`text`, else the registry label), so screen readers, the agent tree
/// and label lookups find the button as before.
pub fn action_tool_button(
    ui: &mut egui::Ui,
    enabled: bool,
    action: &EditorAction,
    icon: crate::icons::Icon,
    show: crate::toolbar_chrome::Show,
    text: Option<String>,
) -> egui::Response {
    let text = text.unwrap_or_else(|| action.label_text());
    let shown = note_drawn(ui, action, &text);
    let response = crate::toolbar_chrome::tool_button(ui, enabled, icon, &text, show, None, &text);
    note_response(action, shown, &response);
    response
}

/// A button for a registered action placed at `rect` and filling it (the dock map's areas),
/// labeled `text`, drawn selected when `selected` and dimmed when not `enabled`.
pub fn action_button_at(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    enabled: bool,
    action: &EditorAction,
    text: &str,
    selected: bool,
) -> egui::Response {
    let shown = note_drawn(ui, action, text);
    let button = egui::Button::new(text)
        .selected(selected)
        .truncate()
        .min_size(rect.size());
    let response = ui.add_enabled_ui(enabled, |ui| ui.put(rect, button)).inner;
    note_response(action, shown, &response);
    response
}

/// A selectable menu entry for a registered action (`selectable_label`: the active choice of a
/// group draws selected), labeled `text` (ADR-7838: View ▸ Color Vision).
pub fn action_selectable(
    ui: &mut egui::Ui,
    action: &EditorAction,
    text: &str,
    selected: bool,
) -> egui::Response {
    let shown = note_drawn(ui, action, text);
    let response = ui.selectable_label(selected, text);
    note_response(action, shown, &response);
    response
}

/// A toggle (`toggle_value`) for a registered action.
pub fn action_toggle(ui: &mut egui::Ui, action: &EditorAction, on: &mut bool) -> egui::Response {
    let label = action.label_text();
    let shown = note_drawn(ui, action, &label);
    let response = ui.toggle_value(on, label);
    note_response(action, shown, &response);
    response
}

/// A checkbox without visible text for a registered action, named `spoken` (the row's label
/// beside it says what it enables).
pub fn action_bare_checkbox(
    ui: &mut egui::Ui,
    action: &EditorAction,
    on: &mut bool,
    spoken: &str,
) -> egui::Response {
    let shown = note_drawn(ui, action, spoken);
    let response = crate::a11y_audit::bare_checkbox(ui, on, spoken);
    note_response(action, shown, &response);
    response
}

// ---------------------------------------------------------------------------
// Allowlist
// ---------------------------------------------------------------------------

/// The checked-in allowlist, relative to the crate root.
pub const ALLOWLIST_FILE: &str = "agent-parity-allow.ron";

/// The allowlist as compiled into this build (what `editor.actions` reports).
const ALLOWLIST_TEXT: &str = include_str!("../agent-parity-allow.ron");

/// The class of an allowlisted UI site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteClass {
    /// An agent method (`via`) does what the control does.
    Method,
    /// An `editor.command` palette id (`via`) does what the control does.
    Command,
    /// Scroll, collapse, hover, tab or layout only.
    ViewOnly,
    /// Opens an OS file dialog; the agent calls `via` with the path.
    OsDialog,
    /// A confirmation dialog; `via` names the method whose parameters state the choice.
    Confirm,
    /// Changes state and has no agent path yet (a follow-up item).
    Gap,
}

impl SiteClass {
    /// The snake-case name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Method => "method",
            Self::Command => "command",
            Self::ViewOnly => "view_only",
            Self::OsDialog => "os_dialog",
            Self::Confirm => "confirm",
            Self::Gap => "gap",
        }
    }

    /// Whether the class requires a `via` (a `confirm` row names the method whose parameters
    /// state the choice, ADR-7747).
    #[must_use]
    pub fn needs_via(self) -> bool {
        matches!(
            self,
            Self::Method | Self::Command | Self::OsDialog | Self::Confirm
        )
    }
}

/// One allowlisted UI site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowEntry {
    /// Source file, relative to `crates/regia_editor/src`, `/`-separated.
    pub file: String,
    /// The line when the list was last written (informational: matching uses `text`).
    pub line: usize,
    /// Which control: `button`, `small_button`, `menu_button`, `selectable_label`, `checkbox`,
    /// `Button::new`, `ImageButton::new`, `radio_value`, `toggle_value`, `glyph_button` or
    /// `bare_checkbox` (the `a11y_audit` helpers), `icon_button`, `icon_only_button`,
    /// `styled_button` or `controls::button` (the themed buttons of `icons` and `controls`),
    /// `tool_button` or `chip` (the toolbar and chip helpers), or a value editor ([`VALUE_CALLS`]).
    pub call: String,
    /// The trimmed source line, the site's key.
    pub text: String,
    /// The class.
    pub class: SiteClass,
    /// The method or command id (empty when the class needs none).
    #[serde(default)]
    pub via: String,
    /// Why: required on a value-editor row of class `view_only` or `gap` (ADR-7747), optional
    /// elsewhere. Left out of the file when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl AllowEntry {
    /// The control's label: the first string literal after the call, when there is one.
    #[must_use]
    pub fn label(&self) -> String {
        site_label(&self.text, &self.call)
    }
}

/// Parses allowlist text.
pub fn parse_allowlist(text: &str) -> Result<Vec<AllowEntry>, String> {
    ron::from_str(text).map_err(|err| format!("{ALLOWLIST_FILE}: {err}"))
}

/// The allowlist compiled into this build.
pub fn allowlist() -> Result<Vec<AllowEntry>, String> {
    parse_allowlist(ALLOWLIST_TEXT)
}

/// Writes allowlist text: a header, then one entry per line (so contributors append and diff cleanly).
#[must_use]
pub fn allowlist_text(entries: &[AllowEntry]) -> String {
    let mut out = String::from(
        "// Editor agent parity allowlist (ADR-7307, crate docs of `regia_editor::agent_parity`).\n\
         // Every `.button(`, `.small_button(`, `menu_button(`, `selectable_label(`, `.checkbox(`, `Button::new(`,\n\
         // `ImageButton::new(`, `radio_value(`, `toggle_value(`, `glyph_button(`, `bare_checkbox(`,\n\
         // `icon_button(`, `icon_only_button(`, `styled_button(`, `controls::button(`, `tool_button(` and\n\
         // `chip::chip(` site of non-test editor code that is not drawn through an `action_*` helper.\n\
         // class: method | command (via = the method or editor.command id), os_dialog (via = the method\n\
         // that takes the path), confirm (via = the method whose params state the choice), view_only,\n\
         // gap (changes state, no agent path yet; the scan fails on one not in its KNOWN_GAPS list).\n\
         // `text` is the key; `line` is informational.\n\
         // Refresh: REGIA_AGENT_PARITY_UPDATE=1 cargo test -p regia_editor --test agent_parity_scan\n[\n",
    );
    let mut in_values = false;
    for entry in entries {
        if !in_values && is_value_call(&entry.call) {
            in_values = true;
            out.push_str(VALUE_SECTION_HEADER);
        }
        out.push_str("    ");
        out.push_str(
            &ron::to_string(entry).unwrap_or_else(|err| format!("/* unserializable entry: {err} */")),
        );
        out.push_str(",\n");
    }
    out.push_str("]\n");
    out
}

/// The comment that opens the allowlist's value-editor section.
const VALUE_SECTION_HEADER: &str = concat!(
    "    // Value editors (ADR-7747): `DragValue::new(`, `ComboBox::`, `selectable_value(`, `Slider::new(`,\n",
    "    // `TextEdit::singleline(`/`multiline(`, `text_edit_singleline(`/`multiline(`, `drag_angle(`,\n",
    "    // `controls::text_field(`, `color_edit_button`. method/command: the route that sets the same value; view_only and gap\n",
    "    // rows carry a `note` (why no route is needed; what is missing and the follow-up). Reflect-driven\n",
    "    // Inspector widgets: method via editor.set_property.\n",
);

// ---------------------------------------------------------------------------
// Source scan
// ---------------------------------------------------------------------------

/// The value-editor calls the scan looks for (ADR-7747), as [`AllowEntry::call`] names them.
pub const VALUE_CALLS: &[&str] = &[
    "DragValue::new",
    "ComboBox",
    "selectable_value",
    "Slider::new",
    "TextEdit::singleline",
    "TextEdit::multiline",
    "text_edit_singleline",
    "text_edit_multiline",
    "controls::text_field",
    "drag_angle",
    "color_edit_button",
];

/// The prefix of a custom value widget's [`AllowEntry::call`]: `Widget:<Type>` for a site that
/// builds a type the editor itself implements `egui::Widget` for (KI-ED-114, ADR-10216).
pub const CUSTOM_WIDGET_PREFIX: &str = "Widget:";

/// Whether `call` names a value editor (one of [`VALUE_CALLS`], or a custom widget,
/// [`CUSTOM_WIDGET_PREFIX`]) rather than a button.
#[must_use]
pub fn is_value_call(call: &str) -> bool {
    VALUE_CALLS.contains(&call) || call.starts_with(CUSTOM_WIDGET_PREFIX)
}

/// The names of the types the sources implement `Widget` for (`impl Widget for Name`, also
/// `egui::Widget`, a path, generics and a header split over lines), found in comment- and
/// string-masked text. A custom widget draws its own control, so none of the egui value-editor
/// calls need appear where it is used; its constructor sites are the scan's sites (KI-ED-114).
fn custom_widget_types(sources: &[SourceFile]) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for source in sources {
        let masked = &source.masked;
        let mut i = 0;
        while let Some(rel) = masked[i..].find("Widget") {
            let at = i + rel;
            i = at + "Widget".len();
            let bytes = masked.as_bytes();
            if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
                continue;
            }
            let rest = masked[i..].trim_start();
            let Some(rest) = rest.strip_prefix("for") else {
                continue;
            };
            if !rest.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let rest = rest.trim_start();
            let rest = rest.strip_prefix('&').unwrap_or(rest).trim_start();
            let rest = rest.strip_prefix("mut ").unwrap_or(rest).trim_start();
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                found.insert(name, source.file.clone());
            }
        }
    }
    found
}

/// The controls the scan looks for: (pattern, call name, whether the byte before the pattern must
/// not be an identifier character).
const PATTERNS: &[(&str, &str, bool)] = &[
    (".button(", "button", false),
    ("menu_button(", "menu_button", true),
    ("selectable_label(", "selectable_label", true),
    (".checkbox(", "checkbox", false),
    ("Button::new(", "Button::new", true),
    ("toggle_value(", "toggle_value", true),
    (".small_button(", "small_button", false),
    // `controls::floor_button` is the 24-point replacement for `Ui::small_button`.
    ("floor_button(", "small_button", true),
    ("radio_value(", "radio_value", true),
    // A bare radio button and a built checkbox widget.
    (".radio(", "radio", false),
    ("Checkbox::new(", "Checkbox::new", true),
    ("ImageButton::new(", "ImageButton::new", true),
    // The named-glyph helpers of `a11y_audit` (ADR-7452): their call sites are the controls.
    ("glyph_button(", "glyph_button", true),
    ("bare_checkbox(", "bare_checkbox", true),
    // The themed buttons of `icons` and `controls`: their call sites are the controls.
    ("icon_button(", "icon_button", true),
    ("icon_only_button(", "icon_only_button", true),
    ("styled_button(", "styled_button", true),
    ("controls::button(", "controls::button", true),
    // The toolbar and chip helpers (ADR-16180): their call sites are the controls.
    ("tool_button(", "tool_button", true),
    ("chip::chip(", "chip", true),
    // Value editors (ADR-7747, [`VALUE_CALLS`]).
    ("DragValue::new(", "DragValue::new", true),
    ("ComboBox::", "ComboBox", true),
    ("selectable_value(", "selectable_value", true),
    ("Slider::new(", "Slider::new", true),
    ("TextEdit::singleline(", "TextEdit::singleline", true),
    // `controls::floor_singleline` is that editor with the target-size floor.
    ("floor_singleline(", "TextEdit::singleline", true),
    ("TextEdit::multiline(", "TextEdit::multiline", true),
    ("text_edit_singleline(", "text_edit_singleline", true),
    // `controls::floor_text_line` is that editor with the target-size floor.
    ("floor_text_line(", "text_edit_singleline", true),
    ("text_edit_multiline(", "text_edit_multiline", true),
    ("controls::text_field(", "controls::text_field", true),
    ("drag_angle(", "drag_angle", true),
    ("color_edit_button", "color_edit_button", true),
];

/// Files the scan skips: the helpers themselves.
const EXEMPT_FILES: &[&str] = &["agent_parity.rs", "controls.rs", "icons.rs"];

/// One UI control site in non-test source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Site {
    /// File relative to the scanned `src`, `/`-separated.
    pub file: String,
    /// 1-based line.
    pub line: usize,
    /// The control (see [`AllowEntry::call`]).
    pub call: String,
    /// The trimmed source line.
    pub text: String,
}

/// Every UI control site of the non-test `.rs` files under `src` (an editor crate's `src`
/// directory). Test code is left out: items behind `#[cfg(test)]`, files whose first inner
/// attribute is `#![cfg(test)]`, and files pulled in by a `#[cfg(test)] mod name;` (and their
/// submodules).
pub fn scan_sites(src: &Path) -> std::io::Result<Vec<Site>> {
    let mut sites = Vec::new();
    let sources = non_test_sources(src)?;
    let widgets = custom_widget_types(&sources);
    for source in &sources {
        if EXEMPT_FILES.contains(&source.file.as_str()) {
            continue;
        }
        let (rel, text, masked) = (&source.file, &source.text, &source.masked);
        let lines: Vec<&str> = text.lines().collect();
        let mut found: Vec<(usize, String)> = Vec::new();
        // A custom `Widget`'s constructor sites, outside the file that defines it (KI-ED-114).
        for (name, defined_in) in &widgets {
            if defined_in == rel {
                continue;
            }
            for pattern in [format!("{name}::"), format!("{name} {{")] {
                let mut i = 0;
                while let Some(rel_at) = masked[i..].find(&pattern) {
                    let at = i + rel_at;
                    i = at + pattern.len();
                    let before = masked[..at].bytes().next_back();
                    if before.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
                        continue;
                    }
                    // A declaration, not a use: `struct Name {`, `impl ... for Name {`.
                    let head = masked[..at].trim_end();
                    if head.ends_with("struct") || head.ends_with("for") || head.ends_with("->") {
                        continue;
                    }
                    found.push((at, format!("{CUSTOM_WIDGET_PREFIX}{name}")));
                }
            }
        }
        for &(pattern, call, boundary) in PATTERNS {
            let mut i = 0;
            while let Some(rel_at) = masked[i..].find(pattern) {
                let at = i + rel_at;
                i = at + pattern.len();
                if boundary && at > 0 {
                    let before = masked.as_bytes()[at - 1];
                    if before.is_ascii_alphanumeric() || before == b'_' {
                        continue;
                    }
                }
                // A helper's own definition (`fn glyph_button(`) is not a call site.
                let head = masked[..at].trim_end();
                if head.ends_with("fn")
                    && !head[..head.len() - 2]
                        .bytes()
                        .next_back()
                        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    continue;
                }
                found.push((at, call.to_owned()));
            }
        }
        found.sort_unstable();
        for (at, call) in found {
            let line = masked[..at].bytes().filter(|b| *b == b'\n').count();
            sites.push(Site {
                file: rel.clone(),
                line: line + 1,
                call,
                text: lines
                    .get(line)
                    .map_or_else(String::new, |l| normalize_tr_calls(l.trim())),
            });
        }
    }
    sites.sort();
    Ok(sites)
}

/// `text` with every `tr!("<key>", "<English>" …)` (or `crate::tr!(…)`) call replaced by the
/// English literal as written, so keying a site (spec 126 § 15.4) leaves its allowlist row's `text`
/// unchanged: `ui.button(tr!("ed-x-save", "Save"))` reads as `ui.button("Save")`. A call whose
/// closing parenthesis is on another line keeps only up to its English literal.
#[must_use]
pub fn normalize_tr_calls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let boundary = i == 0 || {
            let before = bytes[i - 1];
            !(before.is_ascii_alphanumeric() || before == b'_')
        };
        let skip_path = ["crate::", "regia_editor::"]
            .iter()
            .find(|p| rest.starts_with(**p) && rest[p.len()..].starts_with("tr!("))
            .map_or(0, |p| p.len());
        if boundary
            && rest[skip_path..].starts_with("tr!(")
            && let Some((english, end)) = tr_call_english(text, i + skip_path + "tr!(".len())
        {
            out.push_str(english);
            i = end;
            continue;
        }
        let c = rest.chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// The source of a string literal that starts at `from` (after optional spaces): `(literal as
/// written, offset after it)`.
fn source_literal(text: &str, from: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut start = from;
    while bytes.get(start) == Some(&b' ') {
        start += 1;
    }
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut j = start + 1;
    while j < bytes.len() && bytes[j] != b'"' {
        j += if bytes[j] == b'\\' { 2 } else { 1 };
    }
    (j < bytes.len()).then(|| (&text[start..=j], j + 1))
}

/// For the arguments of a `tr!(` call that begin at `open`: the English literal and the offset
/// after the call's `)` (or after the literal when the line ends first).
fn tr_call_english(text: &str, open: usize) -> Option<(&str, usize)> {
    let (_key, after_key) = source_literal(text, open)?;
    let comma = text[after_key..].trim_start().strip_prefix(',')?;
    let comma_at = text.len() - comma.len();
    let (english, after_english) = source_literal(text, comma_at)?;
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut j = after_english;
    while j < bytes.len() {
        match bytes[j] {
            b'"' => {
                let (_, after) = source_literal(text, j)?;
                j = after;
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((english, j + 1));
                }
            }
            _ => {}
        }
        j += 1;
    }
    Some((english, after_english))
}

/// One non-test `.rs` file of an editor crate's `src`, as [`scan_sites`] and the UI text scan
/// (`tests/ui_text_scan.rs`, ADR-8586) read it.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// File relative to the scanned `src`, `/`-separated.
    pub file: String,
    /// The file's text.
    pub text: String,
    /// [`mask`]ed text with every `#[cfg(test)]` item blanked too (byte offsets and newlines kept),
    /// so a search over it only sees non-test code.
    pub masked: String,
}

/// The non-test `.rs` files under `src` (an editor crate's `src` directory), sorted by path. Test
/// code is left out: files whose first inner attribute is `#![cfg(test)]` and files pulled in by a
/// `#[cfg(test)] mod name;` (and their submodules) are skipped, and items behind `#[cfg(test)]` are
/// blanked in [`SourceFile::masked`].
pub fn non_test_sources(src: &Path) -> std::io::Result<Vec<SourceFile>> {
    let mut files = Vec::new();
    walk(src, &mut files)?;
    files.sort();
    let mut texts = BTreeMap::new();
    for path in &files {
        texts.insert(path.clone(), std::fs::read_to_string(path)?);
    }
    // Files that are test code as a whole.
    let mut test_only: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let mut pending: Vec<PathBuf> = Vec::new();
    for (path, text) in &texts {
        let masked = mask(text);
        if inner_cfg_test(&masked) {
            pending.push(path.clone());
        }
        for (start, end) in cfg_test_spans(&masked) {
            if let Some(name) = external_mod(&masked[start..end]) {
                pending.extend(resolve_mod(path, &name));
            }
        }
    }
    while let Some(path) = pending.pop() {
        if !test_only.insert(path.clone()) {
            continue;
        }
        if let Some(text) = texts.get(&path) {
            let masked = mask(text);
            let mut i = 0;
            while let Some(rel) = masked[i..].find("mod ") {
                let at = i + rel;
                if let Some(name) = external_mod(&masked[at..]) {
                    pending.extend(resolve_mod(&path, &name));
                }
                i = at + 4;
            }
        }
    }
    let mut out = Vec::new();
    for (path, text) in texts {
        if test_only.contains(&path) {
            continue;
        }
        let file = path
            .strip_prefix(src)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let mut masked = mask(&text).into_bytes();
        for (start, end) in cfg_test_spans(&String::from_utf8_lossy(&masked)) {
            for byte in &mut masked[start..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
        }
        let masked = String::from_utf8_lossy(&masked).into_owned();
        out.push(SourceFile { file, text, masked });
    }
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// `text` with comments and the insides of string and char literals replaced by spaces (newlines
/// and byte offsets kept), so pattern searches only see code.
#[must_use]
pub fn mask(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for byte in &mut out[from..to.min(bytes.len())] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let end = text[i..].find('\n').map_or(bytes.len(), |rel| i + rel);
            blank(&mut out, i, end);
            i = end;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1;
            let mut j = i + 2;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        // Raw strings: r"..", r#".."#, br"..".
        let prev_ident = i > 0 && ident(bytes[i - 1]);
        if !prev_ident && (b == b'r' || (b == b'b' && bytes.get(i + 1) == Some(&b'r'))) {
            let mut j = if b == b'b' { i + 2 } else { i + 1 };
            let mut hashes = 0;
            while bytes.get(j) == Some(&b'#') {
                hashes += 1;
                j += 1;
            }
            if bytes.get(j) == Some(&b'"') {
                let closer = format!("\"{}", "#".repeat(hashes));
                let body = j + 1;
                let end = text[body..].find(&closer).map_or(bytes.len(), |rel| body + rel);
                blank(&mut out, body, end);
                i = end + closer.len();
                continue;
            }
        }
        if b == b'"' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            blank(&mut out, i + 1, j);
            i = j + 1;
            continue;
        }
        if b == b'\'' && !prev_ident {
            // A char literal ('x', '\n', '\u{..}', a multi-byte char) or a lifetime ('a).
            if bytes.get(i + 1) == Some(&b'\\') && i + 3 <= bytes.len() {
                let end = text[i + 3..].find('\'').map_or(bytes.len(), |rel| i + 3 + rel);
                blank(&mut out, i + 1, end);
                i = end + 1;
                continue;
            }
            if let Some(ch) = text[i + 1..].chars().next() {
                let after = i + 1 + ch.len_utf8();
                if bytes.get(after) == Some(&b'\'') {
                    blank(&mut out, i + 1, after);
                    i = after + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn inner_cfg_test(masked: &str) -> bool {
    let mut rest = masked.trim_start();
    while rest.starts_with("#![") {
        let Some(close) = attr_close(rest.as_bytes(), 2) else {
            return false;
        };
        let body: String = rest[3..close].split_whitespace().collect();
        if body == "cfg(test)" {
            return true;
        }
        rest = rest[close + 1..].trim_start();
    }
    false
}

/// Byte ranges of the items behind a `#[cfg(test)]` attribute, attribute included.
fn cfg_test_spans(masked: &str) -> Vec<(usize, usize)> {
    let bytes = masked.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while let Some(rel) = masked[i..].find("#[") {
        let at = i + rel;
        let Some(close) = attr_close(bytes, at + 1) else {
            break;
        };
        let body: String = masked[at + 2..close].split_whitespace().collect();
        if body != "cfg(test)" {
            i = close + 1;
            continue;
        }
        // Skip further attributes, then take the item to its closing brace or `;`.
        let mut j = close + 1;
        loop {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'#') && bytes.get(j + 1) == Some(&b'[') {
                match attr_close(bytes, j + 1) {
                    Some(end) => j = end + 1,
                    None => break,
                }
            } else {
                break;
            }
        }
        let mut depth = 0i32;
        let mut end = bytes.len();
        while j < bytes.len() {
            match bytes[j] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = j + 1;
                        break;
                    }
                }
                b';' if depth == 0 => {
                    end = j + 1;
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        spans.push((at, end));
        i = end;
    }
    spans
}

/// The index of the `]` closing the attribute whose `[` is at `open`.
fn attr_close(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// `name` when `item` (attributes and visibility allowed before it) is `mod name;`.
fn external_mod(item: &str) -> Option<String> {
    let mut rest = item.trim_start();
    while rest.starts_with("#[") {
        let close = attr_close(rest.as_bytes(), 1)?;
        rest = rest[close + 1..].trim_start();
    }
    if let Some(after) = rest.strip_prefix("pub") {
        rest = after.trim_start();
        if rest.starts_with('(') {
            rest = rest[rest.find(')')? + 1..].trim_start();
        }
    }
    let after = rest.strip_prefix("mod ")?.trim_start();
    let end = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    let name = &after[..end];
    (!name.is_empty() && after[end..].trim_start().starts_with(';')).then(|| name.to_owned())
}

fn resolve_mod(parent: &Path, name: &str) -> Vec<PathBuf> {
    let stem = parent.file_stem().and_then(|stem| stem.to_str());
    let dir = if matches!(stem, Some("mod" | "lib" | "main")) {
        parent.parent().map(Path::to_path_buf)
    } else {
        Some(parent.with_extension(""))
    };
    let Some(dir) = dir else {
        return Vec::new();
    };
    [dir.join(format!("{name}.rs")), dir.join(name).join("mod.rs")]
        .into_iter()
        .filter(|path| path.is_file())
        .collect()
}

/// The first string literal after `call` on `text`, or empty.
fn site_label(text: &str, call: &str) -> String {
    let Some(at) = text.find(call) else {
        return String::new();
    };
    let rest = &text[at + call.len()..];
    let Some(open) = rest.find('"') else {
        return String::new();
    };
    let body = &rest[open + 1..];
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '"' => break,
            _ => out.push(c),
        }
    }
    out
}

/// What [`parity_report`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParityReport {
    /// Sites in the source that the allowlist does not list.
    pub unlisted: Vec<Site>,
    /// Allowlist entries no source site matches.
    pub stale: Vec<AllowEntry>,
    /// Entries whose class needs a `via` and has none, or whose class forbids one.
    pub malformed: Vec<AllowEntry>,
    /// Value-editor entries of class `view_only` or `gap` with no `note` (ADR-7747).
    pub unreasoned: Vec<AllowEntry>,
    /// The scanned sites matched to their entries (index into the allowlist), in site order.
    pub matched: Vec<(Site, usize)>,
}

impl ParityReport {
    /// Whether the source and the allowlist agree.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.unlisted.is_empty()
            && self.stale.is_empty()
            && self.malformed.is_empty()
            && self.unreasoned.is_empty()
    }
}

/// Matches scanned `sites` against `allow` by (file, text), as a multiset.
#[must_use]
pub fn parity_report(sites: &[Site], allow: &[AllowEntry]) -> ParityReport {
    let mut report = ParityReport::default();
    let mut used = vec![false; allow.len()];
    for site in sites {
        // Prefer the entry with the same line, then any unused one with the same key.
        let candidates: Vec<usize> = (0..allow.len())
            .filter(|&k| !used[k] && allow[k].file == site.file && allow[k].text == site.text)
            .collect();
        let pick = candidates
            .iter()
            .copied()
            .find(|&k| allow[k].line == site.line)
            .or_else(|| candidates.first().copied());
        match pick {
            Some(k) => {
                used[k] = true;
                report.matched.push((site.clone(), k));
            }
            None => report.unlisted.push(site.clone()),
        }
    }
    for (k, entry) in allow.iter().enumerate() {
        if !used[k] {
            report.stale.push(entry.clone());
        }
        let has_via = !entry.via.trim().is_empty();
        if entry.class.needs_via() != has_via {
            report.malformed.push(entry.clone());
        }
        if is_value_call(&entry.call)
            && matches!(entry.class, SiteClass::ViewOnly | SiteClass::Gap)
            && entry.note.trim().is_empty()
        {
            report.unreasoned.push(entry.clone());
        }
    }
    report
}

/// The allowlist rewritten for `sites`: matched entries keep their class, `via` and `note` (with
/// the line refreshed), new sites are added as `gap`, vanished entries are dropped. Button rows
/// come first, then the value-editor section ([`is_value_call`]).
#[must_use]
pub fn refreshed_allowlist(sites: &[Site], allow: &[AllowEntry]) -> Vec<AllowEntry> {
    let report = parity_report(sites, allow);
    let mut out: Vec<AllowEntry> = report
        .matched
        .iter()
        .map(|(site, k)| AllowEntry {
            line: site.line,
            ..allow[*k].clone()
        })
        .collect();
    out.extend(report.unlisted.iter().map(|site| AllowEntry {
        file: site.file.clone(),
        line: site.line,
        call: site.call.clone(),
        text: site.text.clone(),
        class: SiteClass::Gap,
        via: String::new(),
        note: String::new(),
    }));
    out.sort_by(|a, b| {
        is_value_call(&a.call)
            .cmp(&is_value_call(&b.call))
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
            .then(a.text.cmp(&b.text))
    });
    out
}

// ---------------------------------------------------------------------------
// `editor.actions`
// ---------------------------------------------------------------------------

pub(crate) type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const CLASSES: &[&str] = &["method", "command", "view_only", "os_dialog", "confirm", "gap"];

fn action_error(code: &'static str, message: String) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message,
        "editor.actions takes an optional panel (string) and class (method | command | view_only | os_dialog | confirm | gap)",
    )
}

/// `editor.actions { panel?, class? }`: the action registry and the classified allowlist.
fn editor_actions(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let panel = match params.get("panel") {
        None | Some(Value::Null) => None,
        Some(Value::String(panel)) => Some(panel.as_str()),
        Some(other) => {
            return Err(action_error(
                "bad_panel",
                format!("panel must be a string, got {other}"),
            ));
        }
    };
    let class = match params.get("class") {
        None | Some(Value::Null) => None,
        Some(Value::String(class)) if CLASSES.contains(&class.as_str()) => Some(class.as_str()),
        Some(other) => {
            return Err(action_error(
                "bad_class",
                format!("class must be one of {}, got {other}", CLASSES.join(", ")),
            ));
        }
    };
    let allow = allowlist().map_err(|err| action_error("allowlist_unreadable", err))?;
    let panel_matches = |name: &str| {
        panel.is_none_or(|want| {
            name == want || name.starts_with(&format!("{want}.")) || name.starts_with(&format!("{want}/"))
        })
    };
    let seat_off = regia_agent::seat::current(world) == regia_agent::seat::Seat::Off;
    let actions: Vec<Value> = ACTIONS
        .iter()
        .filter(|action| {
            !seat_off
                || !((action.id.starts_with("agent.")
                    && !matches!(action.id, "agent.seat_allow" | "agent.seat_disconnect"))
                    || action.id == "window.agent")
        })
        .filter(|action| panel_matches(action.panel))
        .filter(|action| class.is_none_or(|want| want == action.path.class()))
        .map(|action| {
            let mut row = json!({
                "id": action.id,
                "label": action.label,
                "panel": action.panel,
                "class": action.path.class(),
            });
            match action.path {
                ActionPath::Method(id) | ActionPath::OsDialog(id) | ActionPath::Confirm(id) => {
                    row["method"] = json!(id);
                }
                ActionPath::Command(id) => row["command"] = json!(id),
                ActionPath::ViewOnly => {}
            }
            row
        })
        .collect();
    let mut counts: BTreeMap<&str, usize> = CLASSES.iter().map(|c| (*c, 0)).collect();
    let sites: Vec<Value> = allow
        .iter()
        .filter(|entry| !seat_off || entry.file != "agent_panel.rs")
        .filter(|entry| panel_matches(entry.file.trim_end_matches(".rs")))
        .filter(|entry| class.is_none_or(|want| want == entry.class.name()))
        .map(|entry| {
            *counts.entry(entry.class.name()).or_default() += 1;
            let mut row = json!({
                "panel": entry.file.trim_end_matches(".rs"),
                "file": format!("crates/regia_editor/src/{}", entry.file),
                "line": entry.line,
                "call": entry.call,
                "label": entry.label(),
                "class": entry.class.name(),
            });
            if !entry.note.is_empty() {
                row["note"] = json!(entry.note);
            }
            match entry.class {
                SiteClass::Command => row["command"] = json!(entry.via),
                SiteClass::Method | SiteClass::OsDialog | SiteClass::Confirm if !entry.via.is_empty() => {
                    row["method"] = json!(entry.via);
                }
                _ => {}
            }
            row
        })
        .collect();
    Ok(json!({
        "actions": actions,
        "sites": sites,
        "counts": counts,
    }))
}

/// `editor.prefab_override { entity, component, path, action }`: the Inspector's per-override
/// Revert and Apply buttons (ADR-7307).
fn editor_prefab_override(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad = |code: &str, message: String| {
        RpcError::new(
            INVALID_PARAMS,
            code,
            message,
            "editor.prefab_override takes entity (number), component (string), path (string) and action (\"revert\" | \"apply\")",
        )
    };
    let bits = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| bad("bad_entity", "`entity` must be an entity id".into()))?;
    let entity = Entity::try_from_bits(bits)
        .ok_or_else(|| bad("bad_entity", format!("{bits} is not an entity id")))?;
    let text = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad("bad_params", format!("`{key}` must be a string")))
    };
    let component = text("component")?;
    let path = text("path")?;
    let action = text("action")?;
    let result = match action.as_str() {
        "revert" => crate::inspector::multi::revert_prefab_override(world, entity, &component, &path),
        "apply" => crate::inspector::multi::apply_prefab_override(world, entity, &component, &path),
        other => {
            return Err(bad(
                "bad_action",
                format!("action must be \"revert\" or \"apply\", got {other:?}"),
            ));
        }
    };
    match result {
        Ok(report) => Ok(json!({
            "action": action,
            "entity": bits,
            "component": component,
            "path": path,
            "edited": report.edited,
            "undo_depth": report.undo_depth,
        })),
        Err(err) => Err(RpcError::new(
            INVALID_PARAMS,
            err.code,
            err.message,
            "list an instance's overrides with scene.get_entity (PrefabInstance overrides)",
        )),
    }
}

/// Editor action inspection, prefab override and graph authoring methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    let mut out = crate::graph_kit::authoring::methods();
    out.extend([
        (
            MethodSchema {
                name: "editor.prefab_override",
                tool: "editor_prefab_override",
                description: "The Inspector's Revert and Apply of one prefab override on an instance: \
                    revert writes the template value back to the instance; apply writes the instance's \
                    live field into the loaded template (not the prefab file). One undo step. Errors: \
                    bad_entity, bad_params, bad_action, not_prefab_instance, override_absent, \
                    prefab_template_missing, path_unknown, feed_owned, prefab_apply_failed.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: true,
                        description: "The instance entity that carries the override.",
                    },
                    ParamSchema {
                        name: "component",
                        kind: "string",
                        required: true,
                        description: "The overridden component (short or full type name).",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "The overridden field path (as the override lists it).",
                    },
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "\"revert\" or \"apply\".",
                    },
                ],
                result: "{ action, entity, component, path, edited, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_prefab_override as Handler,
        ),
        (
            MethodSchema {
                name: "editor.actions",
                tool: "editor_actions",
                description: "List the editor's UI actions and how an agent performs each: the action \
                registry (id, label, panel, and the agent method or editor.command id) and every \
                other button, menu item, toggle and checkbox site, and every value editor (drag \
                value, combo box, selectable value, slider, text edit, angle and color edit), with \
                its class (method, command, view_only, os_dialog, confirm or gap) and, where given, \
                the note that says why. Errors: bad_panel, bad_class, allowlist_unreadable.",
                params: &[
                    ParamSchema {
                        name: "panel",
                        kind: "string",
                        required: false,
                        description: "Only this panel: a registry panel (`shell`, `shell.file`) or a source \
                        file stem (`ui_designer_panel`, `procgen/panel`).",
                    },
                    ParamSchema {
                        name: "class",
                        kind: "string",
                        required: false,
                        description: "Only this class: method | command | view_only | os_dialog | confirm | gap.",
                    },
                ],
                result: "{ actions: [{id, label, panel, class, method?, command?}], sites: [{panel, file, \
                line, call, label, class, method?, command?, note?}], counts: {class: n} }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_actions as Handler,
        ),
        crate::graph_kit::clipboard::agent_method(),
    ]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_hides_comments_and_strings_but_keeps_offsets() {
        let src = "let a = \"ui.button(\"; // ui.button(\nui.button(\"x\"); /* .checkbox( */ 'b';\n";
        let masked = mask(src);
        assert_eq!(masked.len(), src.len());
        assert_eq!(masked.matches(".button(").count(), 1, "{masked}");
        assert!(!masked.contains(".checkbox("), "{masked}");
    }

    #[test]
    fn cfg_test_items_and_test_files_are_skipped() {
        let dir = std::env::temp_dir().join(format!("regia-parity-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("lib")).expect("dir");
        std::fs::write(
            dir.join("lib.rs"),
            "fn ui(ui: &mut egui::Ui) { ui.button(\"Raw\"); }\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\nmod inner { fn t(ui: &mut egui::Ui) { ui.button(\"T\"); } }\n",
        )
        .expect("write");
        std::fs::write(
            dir.join("tests.rs"),
            "fn t(ui: &mut egui::Ui) { ui.button(\"T2\"); }\n",
        )
        .expect("write");
        let sites = scan_sites(&dir).expect("scan");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sites.len(), 1, "{sites:?}");
        assert_eq!(sites[0].text, "fn ui(ui: &mut egui::Ui) { ui.button(\"Raw\"); }");
        assert_eq!(site_label(&sites[0].text, "button"), "Raw");
    }

    #[test]
    fn report_matches_by_text_and_flags_unlisted_stale_and_malformed() {
        let site = |line, text: &str| Site {
            file: "a.rs".into(),
            line,
            call: "button".into(),
            text: text.into(),
        };
        let entry = |line, text: &str, class, via: &str| AllowEntry {
            file: "a.rs".into(),
            line,
            call: "button".into(),
            text: text.into(),
            class,
            via: via.into(),
            note: String::new(),
        };
        let sites = vec![site(3, "ui.button(\"A\")"), site(9, "ui.button(\"B\")")];
        let allow = vec![
            entry(1, "ui.button(\"A\")", SiteClass::ViewOnly, ""),
            entry(2, "ui.button(\"Gone\")", SiteClass::Gap, ""),
            entry(4, "ui.button(\"Bad\")", SiteClass::Method, ""),
        ];
        let report = parity_report(&sites, &allow);
        assert_eq!(report.unlisted, vec![site(9, "ui.button(\"B\")")]);
        assert_eq!(report.stale.len(), 2);
        assert_eq!(report.malformed.len(), 1);
        let refreshed = refreshed_allowlist(&sites, &allow);
        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed[0].line, 3, "line refreshed");
        assert_eq!(refreshed[1].class, SiteClass::Gap, "new site is a gap");
        let text = allowlist_text(&refreshed);
        assert_eq!(parse_allowlist(&text).expect("round trip"), refreshed);
    }

    #[test]
    fn action_buttons_keep_the_plain_button_footprint() {
        let ctx = egui::Context::default();
        let action = &ACTIONS[0];
        let mut rects = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            rects.push(ui.button(action.label_text()).rect.size());
            rects.push(action_button(ui, action).rect.size());
            rects.push(action_button_text(ui, action, "Probe").rect.size());
            rects.push(ui.button("Probe").rect.size());
            rects.push(action_enabled(ui, false, action, None).rect.size());
        });
        output.textures_delta.clear();
        assert_eq!(rects[0], rects[1], "action_button keeps ui.button's size");
        assert_eq!(rects[2], rects[3], "action_button_text keeps ui.button's size");
        assert_eq!(rects[0], rects[4], "action_enabled keeps ui.button's size");
    }

    #[test]
    fn play_filter_includes_the_confirmation_buttons_outside_the_menu() {
        let response = editor_actions(&mut World::new(), &json!({"panel": "shell.play"})).expect("actions");
        let actions = response["actions"].as_array().expect("Play actions");
        let menu = crate::menus::menu_tree();
        for (id, class) in [
            ("play.check_play_anyway", "method"),
            ("play.check_cancel", "confirm"),
        ] {
            let action = actions.iter().find(|row| row["id"] == id).expect("dialog action");
            assert_eq!(action["panel"], "shell.play.check_dialog");
            assert_eq!(action["class"], class);
            assert_eq!(action["method"], "editor.play");
            assert!(!menu.iter().any(|item| item.action.id == id));
        }
    }

    #[test]
    fn registry_ids_are_unique() {
        let mut ids: Vec<&str> = ACTIONS.iter().map(|a| a.id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(before, ids.len());
    }
}
