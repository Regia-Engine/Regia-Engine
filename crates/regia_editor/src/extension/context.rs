// SPDX-License-Identifier: MPL-2.0
//! What editor- and tool-audience extension code registers (`specs/57` § 3.2, § 3.3).
//!
//! An extension's `build` receives the runtime `ExtensionContext`. Editor code wraps it in
//! [`ToolExtensionContext`], which adds importers, panels, actions, asset tools, viewport tools,
//! overlays, typed settings, build hooks, localization gather sources, editor event handlers,
//! startup entries, Content Browser columns, badges, drop handlers and source roots, document
//! lifecycle hooks and inspector customizations; it derefs to the runtime context. Outside the
//! editor host the wrapper answers `not_supported`, so a crate that registers panels fails
//! loudly when it is listed for the wrong audience.

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use regia_asset_pipeline::extension_import::{Importer, ImporterRegistry};
use regia_asset_pipeline::validators::{Validator, valid_validator_name};
use regia_ecs::prelude::*;
use regia_framework::extension::registry::RegistrationKind;
use regia_framework::extension::{ExtensionContext, ExtensionError};

use regia_ecs::reflect::PartialReflect;

use super::actions::{ActionDesc, AssetToolDesc};
use super::browser::{
    BrowserBadgeDesc, BrowserColumnDesc, BrowserDropHandlerDesc, BrowserRegistrations, BrowserSourceRootDesc,
};
use super::document_hooks::DocumentHookDesc;
use super::events::{EventHandlerDesc, StartupDesc};
use super::hooks::BuildHookDesc;
use super::loc_sources::LocGatherSourceDesc;
use super::settings::SettingDesc;
use super::viewport_tools::{OverlayDesc, ViewportToolDesc};

/// Where a panel docks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockRegion {
    /// With the outliner.
    Left,
    /// With the inspector.
    Right,
    /// With the content browser and the log.
    #[default]
    Bottom,
    /// With the viewport.
    Center,
}

/// Draws an extension panel.
pub type PanelDraw = Arc<dyn Fn(&mut egui::Ui, &mut World) + Send + Sync>;

/// An editor panel an extension registers.
#[derive(Clone)]
pub struct PanelDesc {
    /// `<ext>.<panel>`.
    pub id: String,
    /// Tab title, a localization key or plain text.
    pub title_key: String,
    /// Default dock region.
    pub dock_region: DockRegion,
    /// The draw callback.
    pub draw: PanelDraw,
}

/// A named workspace supplied by an editor extension (ADR-8197).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceDesc {
    /// Namespaced registration id (`<extension>.<workspace>`).
    pub id: String,
    /// Switcher label.
    pub title: String,
    /// Initial dock layout using the existing layout format.
    pub layout: crate::editor_layout::LayoutDoc,
    /// Default tool mode; absent selects World.
    pub mode: Option<crate::workspaces::EditorMode>,
}

/// Draws a reflected value in place of the inspector's default widget; returns whether it changed
/// the value.
pub type InspectorDraw = Arc<dyn Fn(&mut egui::Ui, &mut dyn PartialReflect) -> bool + Send + Sync>;

/// Replaces the inspector's widget for one reflected type.
#[derive(Clone)]
pub struct InspectorCustomization {
    /// The type path (as `types.list` shows it).
    pub type_path: String,
    /// The draw callback.
    pub draw: InspectorDraw,
}

/// The editor's extension registries. An entry only counts while the extension registry still
/// records the owner's registration, so removing an extension's registrations hides its panels
/// and inspectors without touching this resource.
#[derive(Resource, Default)]
pub struct EditorExtensions {
    pub(crate) panels: BTreeMap<String, (String, PanelDesc)>,
    pub(crate) inspectors: BTreeMap<String, (String, InspectorCustomization)>,
    /// Importers extensions registered, consulted for files the built-in importers do not take.
    pub importers: ImporterRegistry,
    pub(crate) actions: BTreeMap<String, (String, ActionDesc)>,
    pub(crate) asset_tools: BTreeMap<String, (String, AssetToolDesc)>,
    pub(crate) tools: BTreeMap<String, (String, ViewportToolDesc)>,
    pub(crate) overlays: BTreeMap<String, (String, OverlayDesc)>,
    pub(crate) settings: BTreeMap<String, (String, SettingDesc)>,
    pub(crate) hooks: BTreeMap<String, (String, BuildHookDesc)>,
    pub(crate) workspaces: BTreeMap<String, (String, WorkspaceDesc)>,
    pub(crate) event_handlers: BTreeMap<String, (String, EventHandlerDesc)>,
    pub(crate) startup: BTreeMap<String, (String, StartupDesc)>,
    pub(crate) loc_sources: BTreeMap<String, (String, LocGatherSourceDesc)>,
    pub(crate) validators: BTreeMap<String, (String, Arc<dyn Validator>)>,
    pub(crate) browser: BrowserRegistrations,
    pub(crate) document_hooks: BTreeMap<String, (String, DocumentHookDesc)>,
    /// The reflect paths of the fields an extension's inspector draws, by type path
    /// ([`ToolExtensionContext::register_field_labels`]).
    pub(crate) field_labels: BTreeMap<String, (String, Vec<String>)>,
}

/// One extension's editor registrations, set aside while a reload runs.
pub struct EditorSnapshot {
    panels: BTreeMap<String, (String, PanelDesc)>,
    inspectors: BTreeMap<String, (String, InspectorCustomization)>,
    importers: ImporterRegistry,
    actions: BTreeMap<String, (String, ActionDesc)>,
    asset_tools: BTreeMap<String, (String, AssetToolDesc)>,
    tools: BTreeMap<String, (String, ViewportToolDesc)>,
    overlays: BTreeMap<String, (String, OverlayDesc)>,
    settings: BTreeMap<String, (String, SettingDesc)>,
    hooks: BTreeMap<String, (String, BuildHookDesc)>,
    workspaces: BTreeMap<String, (String, WorkspaceDesc)>,
    event_handlers: BTreeMap<String, (String, EventHandlerDesc)>,
    startup: BTreeMap<String, (String, StartupDesc)>,
    loc_sources: BTreeMap<String, (String, LocGatherSourceDesc)>,
    validators: BTreeMap<String, (String, Arc<dyn Validator>)>,
    browser: BrowserRegistrations,
    document_hooks: BTreeMap<String, (String, DocumentHookDesc)>,
    field_labels: BTreeMap<String, (String, Vec<String>)>,
}

/// Moves `owner`'s entries of `map` out.
fn take<T>(map: &mut BTreeMap<String, (String, T)>, owner: &str) -> BTreeMap<String, (String, T)> {
    let (taken, rest) = std::mem::take(map)
        .into_iter()
        .partition(|(_, (o, _))| o == owner);
    *map = rest;
    taken
}

impl EditorExtensions {
    /// Takes `owner`'s registrations out, for [`Self::restore`] if the new copy fails to build.
    pub fn take_owner(&mut self, owner: &str) -> EditorSnapshot {
        let (panels, rest) = std::mem::take(&mut self.panels)
            .into_iter()
            .partition(|(_, (o, _))| o == owner);
        self.panels = rest;
        let (inspectors, rest) = std::mem::take(&mut self.inspectors)
            .into_iter()
            .partition(|(_, (o, _))| o == owner);
        self.inspectors = rest;
        let (actions, rest) = std::mem::take(&mut self.actions)
            .into_iter()
            .partition(|(_, (o, _))| o == owner);
        self.actions = rest;
        let (asset_tools, rest) = std::mem::take(&mut self.asset_tools)
            .into_iter()
            .partition(|(_, (o, _))| o == owner);
        self.asset_tools = rest;
        EditorSnapshot {
            panels,
            inspectors,
            importers: self.importers.take_owner(owner),
            actions,
            asset_tools,
            tools: take(&mut self.tools, owner),
            overlays: take(&mut self.overlays, owner),
            settings: take(&mut self.settings, owner),
            hooks: take(&mut self.hooks, owner),
            workspaces: take(&mut self.workspaces, owner),
            event_handlers: take(&mut self.event_handlers, owner),
            startup: take(&mut self.startup, owner),
            loc_sources: take(&mut self.loc_sources, owner),
            validators: take(&mut self.validators, owner),
            browser: self.browser.take_owner(owner),
            document_hooks: take(&mut self.document_hooks, owner),
            field_labels: take(&mut self.field_labels, owner),
        }
    }

    /// Puts back what [`Self::take_owner`] took, over anything the failed copy registered.
    pub fn restore(&mut self, owner: &str, snapshot: EditorSnapshot) {
        self.panels.retain(|_, (o, _)| o != owner);
        self.inspectors.retain(|_, (o, _)| o != owner);
        self.actions.retain(|_, (o, _)| o != owner);
        self.asset_tools.retain(|_, (o, _)| o != owner);
        self.tools.retain(|_, (o, _)| o != owner);
        self.overlays.retain(|_, (o, _)| o != owner);
        self.settings.retain(|_, (o, _)| o != owner);
        self.hooks.retain(|_, (o, _)| o != owner);
        self.workspaces.retain(|_, (o, _)| o != owner);
        self.event_handlers.retain(|_, (o, _)| o != owner);
        self.startup.retain(|_, (o, _)| o != owner);
        self.loc_sources.retain(|_, (o, _)| o != owner);
        self.document_hooks.retain(|_, (o, _)| o != owner);
        self.document_hooks.extend(snapshot.document_hooks);
        self.browser.restore(owner, snapshot.browser);
        self.event_handlers.extend(snapshot.event_handlers);
        self.startup.extend(snapshot.startup);
        self.validators.retain(|_, (o, _)| o != owner);
        self.field_labels.retain(|_, (o, _)| o != owner);
        self.field_labels.extend(snapshot.field_labels);
        self.tools.extend(snapshot.tools);
        self.overlays.extend(snapshot.overlays);
        self.settings.extend(snapshot.settings);
        self.hooks.extend(snapshot.hooks);
        self.workspaces.extend(snapshot.workspaces);
        self.loc_sources.extend(snapshot.loc_sources);
        self.validators.extend(snapshot.validators);
        self.panels.extend(snapshot.panels);
        self.inspectors.extend(snapshot.inspectors);
        self.actions.extend(snapshot.actions);
        self.asset_tools.extend(snapshot.asset_tools);
        self.importers.restore(owner, snapshot.importers);
    }

    /// `(owner, panel)` of every registered panel.
    pub fn panels(&self) -> impl Iterator<Item = (&str, &PanelDesc)> {
        self.panels.values().map(|(owner, desc)| (owner.as_str(), desc))
    }

    /// The panel `id`.
    #[must_use]
    pub fn panel(&self, id: &str) -> Option<&PanelDesc> {
        self.panels.get(id).map(|(_, desc)| desc)
    }

    /// The customization of `type_path` and the extension that registered it.
    #[must_use]
    pub fn inspector(&self, type_path: &str) -> Option<(&str, &InspectorCustomization)> {
        self.inspectors
            .get(type_path)
            .map(|(owner, desc)| (owner.as_str(), desc))
    }

    /// The field paths registered for `type_path`'s inspector and the extension that registered
    /// them.
    #[must_use]
    pub fn field_labels(&self, type_path: &str) -> Option<(&str, &[String])> {
        self.field_labels
            .get(type_path)
            .map(|(owner, paths)| (owner.as_str(), paths.as_slice()))
    }
}

/// The most field paths one [`ToolExtensionContext::register_field_labels`] call takes.
pub const MAX_FIELD_LABELS: usize = 256;

/// [`ExtensionContext`] plus the editor's registries.
pub struct ToolExtensionContext<'c, 'a> {
    cx: &'c mut ExtensionContext<'a>,
}

impl<'c, 'a> ToolExtensionContext<'c, 'a> {
    /// Wraps `cx`.
    ///
    /// # Errors
    ///
    /// `not_supported` when this host is not the editor.
    pub fn new(cx: &'c mut ExtensionContext<'a>) -> Result<Self, ExtensionError> {
        if !cx.world_mut().contains_resource::<EditorExtensions>() {
            return Err(ExtensionError::NotSupported(
                "editor registrations need the editor host; list this code entry for the `editor` audience"
                    .into(),
            ));
        }
        Ok(Self { cx })
    }

    /// Registers an importer for its file extensions (needs `asset_importer`).
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` when a file extension is taken.
    pub fn register_importer(&mut self, importer: Box<dyn Importer>) -> Result<(), ExtensionError> {
        self.cx.require("asset_importer", "an importer")?;
        let names: Vec<String> = importer
            .file_extensions()
            .iter()
            .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
            .collect();
        let id = self.cx.id().to_owned();
        for name in &names {
            self.cx.claim(RegistrationKind::Importer, name)?;
        }
        let importer: Arc<dyn Importer> = Arc::from(importer);
        let mut registries = self.cx.world_mut().resource_mut::<EditorExtensions>();
        for name in names {
            registries.importers.insert(&name, &id, Arc::clone(&importer));
        }
        Ok(())
    }

    /// Registers a panel (needs `editor_panel`). Its id must start with `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix.
    pub fn register_editor_panel(&mut self, panel: PanelDesc) -> Result<(), ExtensionError> {
        self.cx.require("editor_panel", format!("panel `{}`", panel.id))?;
        let id = self.cx.id().to_owned();
        if !panel
            .id
            .strip_prefix(&format!("{id}."))
            .is_some_and(|rest| !rest.is_empty())
        {
            return Err(ExtensionError::RegistrationConflict {
                kind: RegistrationKind::EditorPanel.name(),
                name: panel.id,
                owner: format!("(panel ids must be `{id}.<panel>`)"),
            });
        }
        self.cx.claim(RegistrationKind::EditorPanel, &panel.id)?;
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .panels
            .insert(panel.id.clone(), (id, panel));
        Ok(())
    }

    /// Checks that `name` is `<extension id>.<rest>` with a non-empty rest.
    fn own_name(&self, kind: RegistrationKind, name: &str) -> Result<(), ExtensionError> {
        let id = self.cx.id();
        if name
            .strip_prefix(&format!("{id}."))
            .is_some_and(|rest| !rest.is_empty())
        {
            return Ok(());
        }
        Err(ExtensionError::RegistrationConflict {
            kind: kind.name(),
            name: name.to_owned(),
            owner: format!("(ids must be `{id}.<name>`)"),
        })
    }

    /// Registers a menu action, and a toolbar button when `toolbar` is set (needs `editor_panel`;
    /// ADR-9850). It is also a palette command with an optional default shortcut, and may join
    /// context menus under selection predicates (ADR-7791). Its id must start with
    /// `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for a shortcut that does not parse.
    pub fn register_editor_action(&mut self, action: ActionDesc) -> Result<(), ExtensionError> {
        self.cx
            .require("editor_panel", format!("action `{}`", action.id))?;
        self.own_name(RegistrationKind::EditorAction, &action.id)?;
        if !action.shortcut.trim().is_empty()
            && crate::command_palette::KeyChord::parse(&action.shortcut).is_none()
        {
            return Err(ExtensionError::Invalid(format!(
                "action `{}`: shortcut `{}` is not a chord (e.g. Ctrl+Alt+G)",
                action.id, action.shortcut
            )));
        }
        self.cx.claim(RegistrationKind::EditorAction, &action.id)?;
        let id = self.cx.id().to_owned();
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .actions
            .insert(action.id.clone(), (id, action));
        Ok(())
    }

    /// Registers a tool for the asset types its suffixes name (needs `editor_panel`; ADR-9850). Its
    /// id must start with `<extension id>.` and it must name at least one suffix.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for a tool with no suffix.
    pub fn register_asset_tool(&mut self, tool: AssetToolDesc) -> Result<(), ExtensionError> {
        self.cx
            .require("editor_panel", format!("asset tool `{}`", tool.id))?;
        self.own_name(RegistrationKind::AssetTool, &tool.id)?;
        if tool.suffixes.iter().all(|suffix| suffix.trim().is_empty()) {
            return Err(ExtensionError::Invalid(format!(
                "asset tool `{}` names no file suffix",
                tool.id
            )));
        }
        self.cx.claim(RegistrationKind::AssetTool, &tool.id)?;
        let id = self.cx.id().to_owned();
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .asset_tools
            .insert(tool.id.clone(), (id, tool));
        Ok(())
    }

    /// Inserts `desc` under `name` into one of the editor maps after the naming and claim checks.
    fn register_owned<T>(
        &mut self,
        kind: RegistrationKind,
        name: &str,
        map: impl FnOnce(&mut EditorExtensions) -> &mut BTreeMap<String, (String, T)>,
        desc: T,
    ) -> Result<(), ExtensionError> {
        self.cx
            .require("editor_panel", format!("{} `{name}`", kind.name()))?;
        self.own_name(kind, name)?;
        self.cx.claim(kind, name)?;
        let id = self.cx.id().to_owned();
        let mut registries = self.cx.world_mut().resource_mut::<EditorExtensions>();
        map(&mut registries).insert(name.to_owned(), (id, desc));
        Ok(())
    }

    /// Registers a named workspace (needs `editor_panel` and an id prefixed by this extension).
    /// The initial layout is validated before the registration is claimed.
    ///
    /// # Errors
    ///
    /// `manifest_invalid` for an empty title or invalid layout; `capability_not_granted` or
    /// `registration_conflict` for a missing grant or an unavailable id.
    pub fn register_workspace(&mut self, workspace: WorkspaceDesc) -> Result<(), ExtensionError> {
        if workspace.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(
                "workspace title must not be empty".into(),
            ));
        }
        if workspace.layout.format_version > crate::editor_layout::EDITOR_LAYOUT_FORMAT_VERSION {
            return Err(ExtensionError::Invalid(
                "workspace layout uses a newer format version".into(),
            ));
        }
        workspace
            .layout
            .to_dock()
            .map_err(|e| ExtensionError::Invalid(e.to_string()))?;
        let name = workspace.id.clone();
        self.register_owned(
            RegistrationKind::EditorWorkspace,
            &name,
            |e| &mut e.workspaces,
            workspace,
        )
    }

    /// Registers a viewport tool: a Tools menu entry whose handles the viewport draws and drags
    /// while it is active, each drag one undo step (needs `editor_panel`; ADR-7791). Its id must
    /// start with `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix.
    pub fn register_viewport_tool(&mut self, tool: ViewportToolDesc) -> Result<(), ExtensionError> {
        let name = tool.id.clone();
        self.register_owned(RegistrationKind::ViewportTool, &name, |e| &mut e.tools, tool)
    }

    /// Registers an overlay: a small panel drawn over the viewport in a corner (needs
    /// `editor_panel`; ADR-7791). Its id must start with `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix.
    pub fn register_overlay(&mut self, overlay: OverlayDesc) -> Result<(), ExtensionError> {
        let name = overlay.id.clone();
        self.register_owned(RegistrationKind::Overlay, &name, |e| &mut e.overlays, overlay)
    }

    /// Registers a typed setting shown in Preferences (user scope) or Project Settings (project
    /// scope) under the extension's name (needs `editor_panel`; ADR-7791). Its key must be
    /// `<extension id>.<name>` with `name` of ASCII letters, digits and `_`, and its default must
    /// fit its own range and choices.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken key or a foreign prefix;
    /// `manifest_invalid` for a bad name or a default that does not fit.
    pub fn register_setting(&mut self, setting: SettingDesc) -> Result<(), ExtensionError> {
        let name_ok = !setting.name().is_empty()
            && setting
                .name()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !name_ok {
            return Err(ExtensionError::Invalid(format!(
                "setting `{}`: the name after `<extension>.` is ASCII letters, digits and `_`",
                setting.key
            )));
        }
        if let Err(why) = setting.check(&setting.default) {
            return Err(ExtensionError::Invalid(format!(
                "setting `{}`: the default does not fit: {why}",
                setting.key
            )));
        }
        let name = setting.key.clone();
        self.register_owned(
            RegistrationKind::EditorSetting,
            &name,
            |e| &mut e.settings,
            setting,
        )
    }

    /// Registers an asset validator the editor runs with the built-in validators after a save, on
    /// demand and before a commit; its findings fill the Problems panel (needs `editor_panel`;
    /// ADR-13370). Its name must be `<extension id>.<name>` with `name` of lowercase ASCII, digits
    /// and `_`. It also registers the project setting `<extension id>.validate_<name>` (on by
    /// default), which switches it on or off from Project Settings.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken name, a foreign prefix or a
    /// setting of the extension's own already named `validate_<name>`; `manifest_invalid` for a
    /// name outside the rule.
    pub fn register_asset_validator(&mut self, validator: Box<dyn Validator>) -> Result<(), ExtensionError> {
        let name = validator.name().to_owned();
        self.own_name(RegistrationKind::AssetValidator, &name)?;
        let single = name.split_once('.').is_some_and(|(_, rest)| !rest.contains('.'));
        if !single || !valid_validator_name(&name) {
            return Err(ExtensionError::Invalid(format!(
                "asset validator `{name}`: the name after `<extension>.` is lowercase ASCII letters, digits and `_`"
            )));
        }
        let switch = super::validators::switch_setting(&name, validator.description())
            .ok_or_else(|| ExtensionError::Invalid(format!("asset validator `{name}`: no switch")))?;
        self.cx
            .require("editor_panel", format!("asset validator `{name}`"))?;
        for (kind, key) in [
            (RegistrationKind::AssetValidator, name.as_str()),
            (RegistrationKind::EditorSetting, switch.key.as_str()),
        ] {
            if let Some(owner) = self.cx.registration_owner(kind, key) {
                return Err(ExtensionError::RegistrationConflict {
                    kind: kind.name(),
                    name: key.to_owned(),
                    owner: owner.to_owned(),
                });
            }
        }
        self.register_owned(
            RegistrationKind::AssetValidator,
            &name,
            |e| &mut e.validators,
            Arc::from(validator),
        )?;
        self.register_setting(switch)
    }

    /// Registers a before-cook, after-package or before-launch hook (needs `editor_panel`;
    /// ADR-7791). Its id must start with `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix.
    pub fn register_build_hook(&mut self, hook: BuildHookDesc) -> Result<(), ExtensionError> {
        let name = hook.id.clone();
        self.register_owned(RegistrationKind::BuildHook, &name, |e| &mut e.hooks, hook)
    }

    /// Registers an editor event handler: it gets every editor event of the kinds it names (all
    /// kinds when it names none) once, in order, in the frame's event dispatch (needs
    /// `editor_panel`; ADR-13288, [`super::events`]). Its id must start with `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix.
    pub fn register_event_handler(&mut self, handler: EventHandlerDesc) -> Result<(), ExtensionError> {
        let name = handler.id.clone();
        self.register_owned(
            RegistrationKind::EditorEventHandler,
            &name,
            |e| &mut e.event_handlers,
            handler,
        )
    }

    /// Registers a startup entry: it runs once after the editor opens a project, in id order with
    /// the other entries, and again when another project opens (needs `editor_panel`; ADR-13288,
    /// [`super::events`]). Its id must start with `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title.
    pub fn register_startup(&mut self, entry: StartupDesc) -> Result<(), ExtensionError> {
        if entry.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "startup entry `{}`: the title must not be empty",
                entry.id
            )));
        }
        let name = entry.id.clone();
        self.register_owned(RegistrationKind::EditorStartup, &name, |e| &mut e.startup, entry)
    }

    /// Registers a localization gather source for the extension's own file format: gather passes
    /// every file whose name ends in one of its suffixes to its scanner (needs `editor_panel`;
    /// ADR-13147). Its id must start with `<extension id>.`; each suffix starts with `.`, is 2 to
    /// 32 ASCII letters, digits, `.`, `_` and `-`, and is not `.ron`, `.rs` or `.ftl` alone.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title, no suffix or a bad suffix.
    pub fn register_loc_gather_source(
        &mut self,
        mut source: LocGatherSourceDesc,
    ) -> Result<(), ExtensionError> {
        if source.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "gather source `{}`: the title must not be empty",
                source.id
            )));
        }
        if source.suffixes.is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "gather source `{}` names no file suffix",
                source.id
            )));
        }
        let mut suffixes = Vec::with_capacity(source.suffixes.len());
        for suffix in &source.suffixes {
            let suffix = super::loc_sources::check_suffix(suffix)
                .map_err(|why| ExtensionError::Invalid(format!("gather source `{}`: {why}", source.id)))?;
            if !suffixes.contains(&suffix) {
                suffixes.push(suffix);
            }
        }
        source.suffixes = suffixes;
        // The panel and the agent methods call the scanner synchronously, so a panicking
        // extension scanner skips the file's keys instead of taking the editor down.
        let id = source.id.clone();
        let scan = Arc::clone(&source.scan);
        source.scan = Arc::new(move |text: &str| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan(text))).unwrap_or_else(|_| {
                tracing::warn!(target: "regia_editor", "gather source {id} panicked; the file's keys are skipped");
                Vec::new()
            })
        });
        let name = source.id.clone();
        self.register_owned(
            RegistrationKind::LocGatherSource,
            &name,
            |e| &mut e.loc_sources,
            source,
        )
    }

    /// Registers a Content Browser list column (needs `editor_panel`; ADR-14939,
    /// [`super::browser`]). Its id must start with `<extension id>.`. The value function runs
    /// for the rows on screen only, its answers are kept until the asset index changes, and a
    /// panic shows `!` in the cell.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title.
    pub fn register_browser_column(&mut self, column: BrowserColumnDesc) -> Result<(), ExtensionError> {
        if column.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "browser column `{}`: the title must not be empty",
                column.id
            )));
        }
        let name = column.id.clone();
        self.register_owned(
            RegistrationKind::BrowserColumn,
            &name,
            |e| &mut e.browser.columns,
            column,
        )?;
        self.note_browser_order(&name);
        Ok(())
    }

    /// Registers a Content Browser tile badge (needs `editor_panel`; ADR-14939,
    /// [`super::browser`]). Its id must start with `<extension id>.`. Built-in tile marks keep
    /// their corners; extension badges share one corner, at most two per asset.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title.
    pub fn register_browser_badge(&mut self, badge: BrowserBadgeDesc) -> Result<(), ExtensionError> {
        if badge.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "browser badge `{}`: the title must not be empty",
                badge.id
            )));
        }
        let name = badge.id.clone();
        self.register_owned(
            RegistrationKind::BrowserBadge,
            &name,
            |e| &mut e.browser.badges,
            badge,
        )?;
        self.note_browser_order(&name);
        Ok(())
    }

    /// Registers a Content Browser drop handler for OS file kinds the editor does not import
    /// itself (needs `asset_importer`; ADR-14939, [`super::browser`]). Its id must start with
    /// `<extension id>.`. Files an importer takes never reach it; a file extension another
    /// handler already names stays with that handler (a warning is logged).
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title, no file extension, or one the editor imports.
    pub fn register_browser_drop_handler(
        &mut self,
        mut handler: BrowserDropHandlerDesc,
    ) -> Result<(), ExtensionError> {
        self.cx
            .require("asset_importer", format!("browser drop handler `{}`", handler.id))?;
        self.own_name(RegistrationKind::BrowserDropHandler, &handler.id)?;
        if handler.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "browser drop handler `{}`: the title must not be empty",
                handler.id
            )));
        }
        if handler.suffixes.is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "browser drop handler `{}` names no file extension",
                handler.id
            )));
        }
        let mut suffixes = Vec::with_capacity(handler.suffixes.len());
        for suffix in &handler.suffixes {
            let suffix = super::browser::check_drop_suffix(suffix).map_err(|why| {
                ExtensionError::Invalid(format!("browser drop handler `{}`: {why}", handler.id))
            })?;
            if !suffixes.contains(&suffix) {
                suffixes.push(suffix);
            }
        }
        handler.suffixes = suffixes;
        for suffix in &handler.suffixes {
            if let Some(holder) = super::browser::suffix_holder(self.cx.world_mut(), &handler.id, suffix) {
                tracing::warn!(
                    target: "regia_editor",
                    "browser drop handler {} names `.{suffix}`, which {holder} registered first; {holder} keeps it",
                    handler.id
                );
            }
        }
        self.cx.claim(RegistrationKind::BrowserDropHandler, &handler.id)?;
        let id = self.cx.id().to_owned();
        let name = handler.id.clone();
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .browser
            .drop_handlers
            .insert(name.clone(), (id, handler));
        self.note_browser_order(&name);
        Ok(())
    }

    /// Registers a folder outside the project that the Content Browser lists read-only (needs
    /// `editor_panel`; ADR-14939). Its id must start with `<extension id>.`; the path must be
    /// absolute.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title or a relative path.
    pub fn register_browser_source_root(
        &mut self,
        root: BrowserSourceRootDesc,
    ) -> Result<(), ExtensionError> {
        if root.title.trim().is_empty() || !root.path.is_absolute() {
            return Err(ExtensionError::Invalid(format!(
                "browser source root `{}`: it needs a title and an absolute path",
                root.id
            )));
        }
        let name = root.id.clone();
        self.register_owned(
            RegistrationKind::BrowserSourceRoot,
            &name,
            |e| &mut e.browser.source_roots,
            root,
        )
    }

    /// Registers document lifecycle hooks: flush pending edits before every level save, report
    /// unsaved state to the Save All dialog and the close prompt, keep state per level (needs
    /// `editor_panel`; ADR-14939, [`super::document_hooks`]). Its id must start with
    /// `<extension id>.`.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a taken id or a foreign prefix;
    /// `manifest_invalid` for an empty title or a hook with no callback.
    pub fn register_document_hook(&mut self, hook: DocumentHookDesc) -> Result<(), ExtensionError> {
        if hook.title.trim().is_empty() {
            return Err(ExtensionError::Invalid(format!(
                "document hook `{}`: the title must not be empty",
                hook.id
            )));
        }
        if hook.flush.is_none()
            && hook.unsaved.is_none()
            && hook.save_state.is_none()
            && hook.restore_state.is_none()
        {
            return Err(ExtensionError::Invalid(format!(
                "document hook `{}` has no callback",
                hook.id
            )));
        }
        let name = hook.id.clone();
        self.register_owned(
            RegistrationKind::DocumentHook,
            &name,
            |e| &mut e.document_hooks,
            hook,
        )
    }

    fn note_browser_order(&mut self, id: &str) {
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .browser
            .note_order(id);
    }

    /// Replaces the inspector's widget for one reflected type (needs `editor_panel`).
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` for a type already customized.
    pub fn register_inspector(
        &mut self,
        customization: InspectorCustomization,
    ) -> Result<(), ExtensionError> {
        self.cx.require(
            "editor_panel",
            format!("inspector for `{}`", customization.type_path),
        )?;
        let id = self.cx.id().to_owned();
        self.cx
            .claim(RegistrationKind::Inspector, &customization.type_path)?;
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .inspectors
            .insert(customization.type_path.clone(), (id, customization));
        Ok(())
    }
}

impl ToolExtensionContext<'_, '_> {
    /// Names the fields this extension's inspector for `component` (a type path it registered with
    /// [`Self::register_inspector`]) draws, as reflect paths (`intensity`, `light.color`), so the
    /// Inspector's search, **Modified only** and differs-only filters and field pins reach them:
    /// while a filter is on, or for pinned fields, those fields are drawn as reflected rows. Needs
    /// `editor_panel`. Registering again replaces the list; the list goes with the customization.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` when this extension does not own the
    /// type's customization; `manifest_invalid` for an empty list, an empty path or more than
    /// [`MAX_FIELD_LABELS`] paths.
    pub fn register_field_labels(
        &mut self,
        component: &str,
        paths: Vec<String>,
    ) -> Result<(), ExtensionError> {
        self.cx
            .require("editor_panel", format!("field labels for `{component}`"))?;
        let id = self.cx.id().to_owned();
        let owner = self
            .cx
            .world_mut()
            .resource::<EditorExtensions>()
            .inspector(component)
            .map(|(owner, _)| owner.to_owned());
        if owner.as_deref() != Some(id.as_str()) {
            return Err(ExtensionError::RegistrationConflict {
                kind: "field_labels",
                name: component.to_owned(),
                owner: owner.unwrap_or_else(|| "no inspector registered".to_owned()),
            });
        }
        if paths.is_empty() || paths.len() > MAX_FIELD_LABELS {
            return Err(ExtensionError::Invalid(format!(
                "field labels for `{component}`: 1 to {MAX_FIELD_LABELS} paths, got {}",
                paths.len()
            )));
        }
        let mut cleaned: Vec<String> = Vec::with_capacity(paths.len());
        for path in paths {
            let path = path.trim().trim_start_matches('.').to_owned();
            if path.is_empty() {
                return Err(ExtensionError::Invalid(format!(
                    "field labels for `{component}`: a path is empty"
                )));
            }
            if !cleaned.contains(&path) {
                cleaned.push(path);
            }
        }
        self.cx
            .world_mut()
            .resource_mut::<EditorExtensions>()
            .field_labels
            .insert(component.to_owned(), (id, cleaned));
        Ok(())
    }

    /// Registers a component action: an Inspector button (and `editor.run_component_action`)
    /// that runs on one entity's component as one undo step (needs `editor_panel`; ADR-7785,
    /// [`crate::inspector::actions`]). Registering the same action again replaces it.
    ///
    /// # Errors
    ///
    /// `capability_not_granted`; `registration_conflict` when another owner registered it.
    pub fn register_component_action(
        &mut self,
        action: crate::inspector::actions::ComponentAction,
    ) -> Result<(), ExtensionError> {
        let name = format!("{}.{}", action.component, action.id);
        self.cx
            .require("editor_panel", format!("component action `{name}`"))?;
        let id = self.cx.id().to_owned();
        let world = self.cx.world_mut();
        world.init_resource::<crate::inspector::actions::ComponentActions>();
        world
            .resource_mut::<crate::inspector::actions::ComponentActions>()
            .register(&id, action)
            .map_err(|owner| ExtensionError::RegistrationConflict {
                kind: "component_action",
                name,
                owner,
            })
    }
}

impl<'a> Deref for ToolExtensionContext<'_, 'a> {
    type Target = ExtensionContext<'a>;

    fn deref(&self) -> &Self::Target {
        self.cx
    }
}

impl DerefMut for ToolExtensionContext<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.cx
    }
}

/// Live workspace descriptors, excluding registrations removed during disable or reload.
pub fn live_workspaces(world: &World) -> impl Iterator<Item = (&str, &WorkspaceDesc)> {
    let registry = world.get_resource::<regia_framework::extension::ExtensionRegistry>();
    world
        .get_resource::<EditorExtensions>()
        .into_iter()
        .flat_map(|e| e.workspaces.values())
        .filter(move |(owner, desc)| {
            registry.is_some_and(|r| {
                r.owner_of(RegistrationKind::EditorWorkspace, &desc.id) == Some(owner.as_str())
            })
        })
        .map(|(owner, desc)| (owner.as_str(), desc))
}
