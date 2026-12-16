// SPDX-License-Identifier: MPL-2.0
//! The viewport's UI preview (ADR-13377, `book/agents/editor-ui-preview.md`): the **UI preview** menu of a
//! viewport pane draws the runtime UI of the viewed world with a chosen theme and in a chosen language, without
//! touching project settings or the level.
//!
//! The theme pick ([`PreviewTheme`], an edit-world resource) writes `ActiveTheme::name` in the edit world and the
//! play world while it lasts, with the scheme follower (`ThemeMode::follow`) held off so it cannot pick another
//! theme. Each world keeps the theme selection it had before the preview ([`SavedTheme`]); clearing the pick puts
//! it back. The language pick is the main toolbar's preview locale ([`crate::loc_panel::preview`]). Both are
//! editor-session view state: they write no file, push no undo step and never mark the level dirty (the level's
//! dirty feed reads entity components and the level resources only, and these are neither).
//!
//! The viewport toolbar draws over the play world while a session runs, so the menu reads the mirror
//! [`UiPreviewMenu`] (copied into the play world each frame) and queues its picks there; [`sync_frame`] applies
//! them to the edit world.

use regia_ecs::prelude::*;
use regia_ui::ActiveTheme;
use regia_ui::UiThemes;
use regia_ui::theme_runtime::ThemeMode;
use serde_json::{Value, json};

use crate::data_panels::PanelError;

/// The theme the viewport's runtime UI previews (`None`: the game's own selection).
#[derive(Resource, Default, Clone, Debug, PartialEq, Eq)]
pub struct PreviewTheme {
    /// The previewed theme name; `None` leaves the game's selection alone.
    pub theme: Option<String>,
}

/// A world's theme selection from before the preview (a resource of that world), put back when the preview ends.
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct SavedTheme {
    /// `ActiveTheme` as the game had it.
    pub active: ActiveTheme,
    /// `ThemeMode::follow` as the game had it (`None` too when the world has no `ThemeMode`).
    pub follow: Option<regia_ui::theme_runtime::SchemePreference>,
}

/// One pick made in the pane menu, applied to the edit world by [`sync_frame`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiPreviewRequest {
    /// Preview this theme (`None`: the game's own).
    Theme(Option<String>),
    /// Preview this locale (`None`: Source).
    Locale(Option<String>),
    /// Turn the text picker on or off.
    Picker(bool),
}

/// What the pane menu shows and the picks it queued: kept current in the edit world and copied into the play world
/// each frame (the viewport draws over the play world while a session runs).
#[derive(Resource, Default, Clone, Debug, PartialEq)]
pub struct UiPreviewMenu {
    /// The previewed theme (`None`: the game's own).
    pub theme: Option<String>,
    /// The themes the menu offers.
    pub themes: Vec<String>,
    /// The previewed locale (`None`: Source).
    pub locale: Option<String>,
    /// The project's source locale.
    pub source: String,
    /// The locales the menu offers.
    pub locales: Vec<String>,
    /// Whether the text picker is on.
    pub picker: bool,
    /// Picks made since the last [`sync_frame`].
    pub requests: Vec<UiPreviewRequest>,
}

/// What a theme pick did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemePreviewOutcome {
    /// The preview theme now (`None`: the game's own).
    pub theme: Option<String>,
    /// The themes on offer.
    pub themes: Vec<String>,
    /// Whether the edit world has a runtime [`ActiveTheme`] to display.
    pub edit_world: bool,
}

/// The runtime theme set of the edit world, else of the play world.
fn loaded_themes<'w>(world: &'w World, play: Option<&'w World>) -> Option<&'w UiThemes> {
    world
        .get_resource::<UiThemes>()
        .or_else(|| play.and_then(|p| p.get_resource::<UiThemes>()))
}

/// Built-in theme names in sorted order, collected once from the static built-in list so steady frames
/// do not clone or parse the built-in theme files just to inspect their names.
fn builtin_theme_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<String> = regia_ui::theme_file::BUILTIN_THEME_SOURCES
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect();
        names.sort();
        names.dedup();
        names
    })
}

/// The themes on offer: those the edit world's (or else the play world's) runtime UI has loaded, else the built-in
/// set; sorted. A theme set is keyed by name, so its names come sorted and without repeats.
#[must_use]
pub fn theme_names(world: &World, play: Option<&World>) -> Vec<String> {
    match loaded_themes(world, play) {
        Some(t) => t.set.names().map(str::to_owned).collect(),
        None => builtin_theme_names().to_vec(),
    }
}

/// Whether `names` is what [`theme_names`] returns now, compared in place without building the list.
fn theme_names_are(world: &World, play: Option<&World>, names: &[String]) -> bool {
    match loaded_themes(world, play) {
        Some(t) => names.iter().map(String::as_str).eq(t.set.names()),
        None => names == builtin_theme_names(),
    }
}

/// The preview theme now, borrowed (`None`: the game's own).
fn current_ref(world: &World) -> Option<&str> {
    world
        .get_resource::<PreviewTheme>()
        .and_then(|p| p.theme.as_deref())
}

/// The preview theme now (`None`: the game's own).
#[must_use]
pub fn current(world: &World) -> Option<String> {
    current_ref(world).map(str::to_owned)
}

/// Whether `menu` already shows what [`sync_frame`] would put in it, compared field by field against the sources
/// in place, so a settled frame builds no names.
fn menu_is_current(menu: &UiPreviewMenu, world: &World, play: Option<&World>) -> bool {
    use crate::loc_panel::preview as loc;
    menu.requests.is_empty()
        && menu.theme.as_deref() == current_ref(world)
        && menu.locale.as_deref() == loc::current_ref(world)
        && menu.picker
            == world
                .get_resource::<crate::loc_panel::text_pick::TextPicker>()
                .is_some_and(|p| p.enabled)
        && loc::source_locale_is(world, &menu.source)
        && theme_names_are(world, play, &menu.themes)
        && loc::available_locales_are(world, &menu.locales)
}

/// Puts `world` on `theme`, saving its own selection the first time; whether it has a runtime theme.
fn apply(world: &mut World, theme: &str) -> bool {
    if !world.contains_resource::<SavedTheme>() {
        let Some(active) = world.get_resource::<ActiveTheme>().cloned() else {
            return false;
        };
        let follow = world.get_resource::<ThemeMode>().and_then(|m| m.follow);
        world.insert_resource(SavedTheme { active, follow });
    } else if !world.contains_resource::<ActiveTheme>() {
        return false;
    }
    // Written only when it differs: change detection re-resolves every themed node.
    if let Some(mut mode) = world.get_resource_mut::<ThemeMode>()
        && mode.follow.is_some()
    {
        mode.follow = None;
    }
    if let Some(mut active) = world.get_resource_mut::<ActiveTheme>()
        && active.name != theme
    {
        active.name = theme.to_owned();
    }
    true
}

/// Puts back the selection `world` had before the preview, once.
fn restore(world: &mut World) {
    let Some(saved) = world.remove_resource::<SavedTheme>() else {
        return;
    };
    if let Some(mut mode) = world.get_resource_mut::<ThemeMode>()
        && mode.follow != saved.follow
    {
        mode.follow = saved.follow;
    }
    if let Some(mut active) = world.get_resource_mut::<ActiveTheme>()
        && *active != saved.active
    {
        *active = saved.active;
    }
}

/// Sets the preview theme (`None` or an empty name: the game's own). The edit world follows now, `play` too when
/// given; otherwise the play world follows on the next [`sync_frame`].
///
/// # Errors
///
/// `ui_preview_theme_not_found` when no loaded theme has that name.
pub fn set_preview_theme(
    world: &mut World,
    play: Option<&mut World>,
    theme: Option<&str>,
) -> Result<ThemePreviewOutcome, PanelError> {
    let themes = theme_names(world, play.as_deref());
    let pick = theme.map(str::trim).filter(|t| !t.is_empty());
    if let Some(t) = pick
        && !themes.iter().any(|known| known == t)
    {
        return Err(PanelError::new(
            "ui_preview_theme_not_found",
            format!("no theme `{t}`; themes: {}", themes.join(", ")),
        ));
    }
    world.insert_resource(PreviewTheme {
        theme: pick.map(str::to_owned),
    });
    let edit_world = match pick {
        Some(t) => apply(world, t),
        None => {
            restore(world);
            world.contains_resource::<ActiveTheme>()
        }
    };
    if let Some(play) = play {
        match pick {
            Some(t) => {
                apply(play, t);
            }
            None => restore(play),
        }
    }
    Ok(ThemePreviewOutcome {
        theme: pick.map(str::to_owned),
        themes,
        edit_world,
    })
}

/// Applies the menu's queued picks, keeps both worlds on the preview theme and refreshes the menu mirror in both
/// worlds. Runs once per frame from the editor shell, after the preview locale's own sync. A world with no runtime
/// UI is left alone; a play session started later picks the preview up on its first frame.
pub fn sync_frame(world: &mut World, mut play: Option<&mut World>) {
    let _span = tracing::trace_span!(target: "regia_editor", "ui_theme_preview_sync").entered();
    let mut requests = world
        .get_resource_mut::<UiPreviewMenu>()
        .map(|mut m| std::mem::take(&mut m.requests))
        .unwrap_or_default();
    if let Some(p) = play.as_deref_mut()
        && let Some(mut m) = p.get_resource_mut::<UiPreviewMenu>()
    {
        requests.append(&mut m.requests);
    }
    for request in requests {
        match request {
            UiPreviewRequest::Theme(theme) => {
                let _ = set_preview_theme(world, play.as_deref_mut(), theme.as_deref());
            }
            UiPreviewRequest::Locale(locale) => {
                let _ = crate::loc_panel::preview::set_preview_locale(
                    world,
                    play.as_deref_mut(),
                    locale.as_deref(),
                );
            }
            UiPreviewRequest::Picker(on) => {
                world
                    .get_resource_or_insert_with::<crate::loc_panel::text_pick::TextPicker>(Default::default)
                    .enabled = on;
            }
        }
    }
    if world
        .get_resource::<PreviewTheme>()
        .and_then(|p| p.theme.as_deref())
        .is_some()
    {
        if let Some(theme) = current(world) {
            apply(world, &theme);
            if let Some(p) = play.as_deref_mut() {
                apply(p, &theme);
            }
        }
    } else {
        restore(world);
        if let Some(p) = play.as_deref_mut() {
            restore(p);
        }
    }
    // Check the resident set each frame (themes may be loaded after the menu initializes), but build the menu only
    // when a field differs: this runs every frame.
    if let Some(menu) = world.get_resource::<UiPreviewMenu>()
        && menu_is_current(menu, world, play.as_deref())
    {
        if let Some(p) = play
            && p.get_resource::<UiPreviewMenu>() != Some(menu)
        {
            p.insert_resource(menu.clone());
        }
        return;
    }
    let menu = UiPreviewMenu {
        theme: current(world),
        themes: theme_names(world, play.as_deref()),
        locale: crate::loc_panel::preview::current(world),
        source: crate::loc_panel::preview::source_locale(world),
        locales: crate::loc_panel::preview::available_locales(world),
        picker: world
            .get_resource::<crate::loc_panel::text_pick::TextPicker>()
            .is_some_and(|p| p.enabled),
        requests: Vec::new(),
    };
    if world.get_resource::<UiPreviewMenu>() != Some(&menu) {
        world.insert_resource(menu.clone());
    }
    if let Some(p) = play
        && p.get_resource::<UiPreviewMenu>() != Some(&menu)
    {
        p.insert_resource(menu);
    }
}

/// Queues `request` in `world`'s menu mirror.
fn queue(world: &mut World, request: UiPreviewRequest) {
    world
        .get_resource_or_insert_with::<UiPreviewMenu>(Default::default)
        .requests
        .push(request);
}

/// Records a widget's id for the keyboard test.
#[cfg(test)]
fn record_id(ui: &egui::Ui, key: &str, id: egui::Id) {
    ui.data_mut(|d| d.insert_temp(egui::Id::new(("ui-preview-test-id", key)), id));
}

/// The viewport pane's **UI preview** menu: the theme and the language the pane's runtime UI is drawn with, and the
/// text picker toggle. `world` is the viewed world (the play world while a session runs); picks apply on the next
/// [`sync_frame`].
pub fn ui_preview_menu(ui: &mut egui::Ui, world: &mut World) {
    // Borrowed, not cloned: the toolbar draws this button every frame and the lists are read only while it is open.
    static EMPTY: UiPreviewMenu = UiPreviewMenu {
        theme: None,
        themes: Vec::new(),
        locale: None,
        source: String::new(),
        locales: Vec::new(),
        picker: false,
        requests: Vec::new(),
    };
    let mut picks: Vec<UiPreviewRequest> = Vec::new();
    let response = ui
        .menu_button(tr!("ed-ui-theme-preview-menu", "UI preview"), |ui| {
            let menu = world.get_resource::<UiPreviewMenu>().unwrap_or(&EMPTY);
            ui.menu_button(tr!("ed-ui-theme-preview-theme", "Theme"), |ui| {
                let r = ui.selectable_label(
                    menu.theme.is_none(),
                    tr!("ed-ui-theme-preview-theme-game", "Game's own"),
                );
                #[cfg(test)]
                record_id(ui, "theme:none", r.id);
                if r.clicked() {
                    picks.push(UiPreviewRequest::Theme(None));
                    ui.close();
                }
                for name in &menu.themes {
                    let r = ui.selectable_label(menu.theme.as_deref() == Some(name.as_str()), name);
                    #[cfg(test)]
                    record_id(ui, &format!("theme:{name}"), r.id);
                    if r.clicked() {
                        picks.push(UiPreviewRequest::Theme(Some(name.clone())));
                        ui.close();
                    }
                }
            });
            ui.menu_button(tr!("ed-ui-theme-preview-language", "Language"), |ui| {
                let r = ui.selectable_label(
                    menu.locale.is_none(),
                    tr!(
                        "ed-ui-theme-preview-source",
                        "Source ({ $source })",
                        source = menu.source.clone()
                    ),
                );
                #[cfg(test)]
                record_id(ui, "locale:source", r.id);
                if r.clicked() {
                    picks.push(UiPreviewRequest::Locale(None));
                    ui.close();
                }
                for l in menu.locales.iter().filter(|l| **l != menu.source) {
                    let r = ui.selectable_label(menu.locale.as_deref() == Some(l.as_str()), l);
                    #[cfg(test)]
                    record_id(ui, &format!("locale:{l}"), r.id);
                    if r.clicked() {
                        picks.push(UiPreviewRequest::Locale(Some(l.clone())));
                        ui.close();
                    }
                }
            });
            ui.separator();
            let mut on = menu.picker;
            let r = ui.checkbox(&mut on, tr!("ed-ui-theme-preview-text-picker", "Text picker"));
            #[cfg(test)]
            record_id(ui, "picker", r.id);
            if r.changed() {
                picks.push(UiPreviewRequest::Picker(on));
            }
        })
        .response;
    #[cfg(test)]
    record_id(ui, "menu", response.id);
    response.on_hover_text(tr!(
        "ed-ui-theme-preview-hint",
        "Draw the pane's game UI with another theme or language, and pick text to see its localization key; changes no setting or level"
    ));
    for pick in picks {
        queue(world, pick);
    }
}

/// `editor.preview_theme`.
fn preview_theme(world: &mut World, params: &Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let requested = match params.get("theme") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(regia_agent::protocol::RpcError::invalid_params(
                "`theme` must be a string",
            ));
        }
    };
    let out = match requested.as_deref() {
        None => ThemePreviewOutcome {
            theme: current(world),
            themes: theme_names(world, None),
            edit_world: world.contains_resource::<ActiveTheme>(),
        },
        Some("") => set_preview_theme(world, None, None).map_err(|e| e.rpc(HINT))?,
        Some(t) => set_preview_theme(world, None, Some(t)).map_err(|e| e.rpc(HINT))?,
    };
    let shown = world.get_resource::<ActiveTheme>().map(|a| a.name.clone());
    Ok(json!({
        "theme": out.theme,
        "themes": out.themes,
        "edit_world": out.edit_world,
        "shown": shown,
    }))
}

const HINT: &str = "see book/agents/editor-ui-preview.md";

const PREVIEW_THEME_PARAMS: &[regia_agent::schema::ParamSchema] = &[regia_agent::schema::ParamSchema {
    name: "theme",
    kind: "string",
    required: false,
    description: "The theme to draw the viewport's game UI and play with; an empty string is the game's own; omitted: report.",
}];

/// The UI preview's agent surface.
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        regia_agent::schema::MethodSchema {
            name: "editor.preview_theme",
            tool: "preview_theme",
            description: "Set (or read) the theme the viewport's game UI and play are drawn with: ActiveTheme in both \
                worlds, kept each frame, the scheme follower held off; an empty theme puts back the game's own \
                selection. View state: changes no file, no undo step, never dirties the level.",
            params: PREVIEW_THEME_PARAMS,
            result: "{ theme, themes, edit_world, shown }",
            mutating: true,
            permission: regia_agent::schema::Permission::EditScene,
        },
        preview_theme as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A world with the runtime theme resources, as a world running the UI plugin has them.
    fn ui_world() -> World {
        let mut world = World::new();
        world.insert_resource(UiThemes::default());
        world.insert_resource(ActiveTheme::default());
        world.insert_resource(ThemeMode {
            follow: Some(regia_ui::theme_runtime::SchemePreference::System),
            ..Default::default()
        });
        world
    }

    fn other_theme(world: &World) -> String {
        let shown = world.resource::<ActiveTheme>().name.clone();
        theme_names(world, None)
            .into_iter()
            .find(|n| *n != shown)
            .expect("the built-in set has more than one theme")
    }

    fn call(
        world: &mut World,
        method: &str,
        params: Value,
    ) -> Result<Value, regia_agent::protocol::RpcError> {
        match regia_agent::call_local(world, method, params, None) {
            regia_agent::LocalReply::Done(result) => result,
            regia_agent::LocalReply::Pending(_) => panic!("preview methods answer synchronously"),
        }
    }

    /// The registered preview method sets, reports and clears the theme through protocol dispatch.
    #[test]
    fn vpd12_agent_dispatch_sets_reports_and_clears_theme() {
        let mut world = ui_world();
        world.init_resource::<regia_app::prelude::Time>();
        world.init_resource::<crate::command::UndoStack>();
        crate::agent_ext::install(&mut world);
        let before = world.resource::<ActiveTheme>().clone();
        let pick = other_theme(&world);
        let set = call(&mut world, "editor.preview_theme", json!({ "theme": pick })).expect("set");
        assert_eq!(set["theme"], pick);
        assert_eq!(set["shown"], pick);
        assert_eq!(set["edit_world"], true);
        let read = call(&mut world, "editor.preview_theme", json!({})).expect("report");
        assert_eq!(read, set);
        let error = call(
            &mut world,
            "editor.preview_theme",
            json!({ "theme": "no-such-theme" }),
        )
        .expect_err("unknown theme");
        assert_eq!(
            error.data.as_ref().expect("error data")["reason"],
            "ui_preview_theme_not_found"
        );
        assert_eq!(current(&world).as_deref(), Some(pick.as_str()));
        call(&mut world, "editor.preview_theme", json!({ "theme": false })).expect_err("bad type");
        assert_eq!(current(&world).as_deref(), Some(pick.as_str()));
        let reset = call(&mut world, "editor.preview_theme", json!({ "theme": "" })).expect("clear");
        assert_eq!(reset["theme"], Value::Null);
        assert_eq!(reset["shown"], before.name);
        assert_eq!(reset["edit_world"], true, "clearing keeps the runtime UI present");
        assert_eq!(*world.resource::<ActiveTheme>(), before);
        assert_eq!(
            world.resource::<ThemeMode>().follow,
            Some(regia_ui::theme_runtime::SchemePreference::System)
        );
        assert!(!world.contains_resource::<SavedTheme>());
    }

    /// A world without runtime UI can keep a preview choice while reporting no active UI theme.
    #[test]
    fn vpd12_agent_dispatch_without_runtime_ui_reports_false() {
        let mut world = World::new();
        world.init_resource::<regia_app::prelude::Time>();
        world.init_resource::<crate::command::UndoStack>();
        crate::agent_ext::install(&mut world);
        let set = call(
            &mut world,
            "editor.preview_theme",
            json!({ "theme": "regia-light" }),
        )
        .expect("set");
        assert_eq!(set["edit_world"], false);
        assert_eq!(set["shown"], Value::Null);
        let clear = call(&mut world, "editor.preview_theme", json!({ "theme": "" })).expect("clear");
        assert_eq!(clear["edit_world"], false);
        assert_eq!(clear["shown"], Value::Null);
        assert!(!world.contains_resource::<ActiveTheme>());
    }

    /// VPD-12: the theme preview draws both worlds with the pick and puts back each world's own selection (the
    /// scheme follower included) when cleared; an unknown theme is refused and changes nothing.
    #[test]
    fn vpd12_theme_preview_applies_to_both_worlds_and_restores() {
        let mut edit = ui_world();
        let mut play = ui_world();
        let before = edit.resource::<ActiveTheme>().clone();
        let pick = other_theme(&edit);
        let out = set_preview_theme(&mut edit, Some(&mut play), Some(&pick)).expect("known theme");
        assert_eq!(out.theme.as_deref(), Some(pick.as_str()));
        assert!(out.edit_world);
        assert_eq!(edit.resource::<ActiveTheme>().name, pick);
        assert_eq!(play.resource::<ActiveTheme>().name, pick);
        assert_eq!(
            edit.resource::<ThemeMode>().follow,
            None,
            "the scheme follower is held off"
        );
        // A play session started later follows on the next frame.
        let mut later = ui_world();
        sync_frame(&mut edit, Some(&mut later));
        assert_eq!(later.resource::<ActiveTheme>().name, pick);
        let err = set_preview_theme(&mut edit, None, Some("no-such-theme")).expect_err("unknown theme");
        assert_eq!(err.code, "ui_preview_theme_not_found");
        assert_eq!(current(&edit).as_deref(), Some(pick.as_str()));
        set_preview_theme(&mut edit, Some(&mut play), None).expect("clear");
        assert_eq!(*edit.resource::<ActiveTheme>(), before);
        assert_eq!(
            edit.resource::<ThemeMode>().follow,
            Some(regia_ui::theme_runtime::SchemePreference::System)
        );
        assert_eq!(play.resource::<ActiveTheme>().name, before.name);
        sync_frame(&mut edit, Some(&mut later));
        assert_eq!(later.resource::<ActiveTheme>().name, before.name);
        assert!(!edit.contains_resource::<SavedTheme>());
    }

    /// A theme loaded after the menu was initialized appears on the next sync.
    #[test]
    fn vpd12_menu_refreshes_late_loaded_themes() {
        let mut world = ui_world();
        sync_frame(&mut world, None);
        assert!(
            !world
                .resource::<UiPreviewMenu>()
                .themes
                .contains(&"project-late-theme".to_owned())
        );
        let mut theme = world
            .resource::<UiThemes>()
            .set
            .get("regia-light")
            .expect("built-in light theme")
            .clone();
        theme.name = "project-late-theme".to_owned();
        world
            .resource_mut::<UiThemes>()
            .set
            .insert(theme)
            .expect("valid theme");
        sync_frame(&mut world, None);
        assert_eq!(
            world.resource::<UiPreviewMenu>().themes,
            theme_names(&world, None)
        );
        assert!(
            world
                .resource::<UiPreviewMenu>()
                .themes
                .iter()
                .any(|name| name == "project-late-theme")
        );
        queue(
            &mut world,
            UiPreviewRequest::Theme(Some("project-late-theme".to_owned())),
        );
        sync_frame(&mut world, None);
        assert_eq!(world.resource::<ActiveTheme>().name, "project-late-theme");
    }

    /// VPD-12: the pane menu's picks (queued in the viewed world, here the play world) reach the edit world on the
    /// next frame, and the mirror tells the menu what is picked.
    #[test]
    fn vpd12_pane_menu_requests_apply_from_the_play_world() {
        let mut edit = ui_world();
        let mut play = ui_world();
        sync_frame(&mut edit, Some(&mut play));
        let menu = play.resource::<UiPreviewMenu>().clone();
        assert!(!menu.themes.is_empty(), "the mirror lists the themes");
        let pick = other_theme(&edit);
        queue(&mut play, UiPreviewRequest::Theme(Some(pick.clone())));
        queue(&mut play, UiPreviewRequest::Picker(true));
        sync_frame(&mut edit, Some(&mut play));
        assert_eq!(current(&edit).as_deref(), Some(pick.as_str()));
        assert_eq!(play.resource::<ActiveTheme>().name, pick);
        assert_eq!(
            play.resource::<UiPreviewMenu>().theme.as_deref(),
            Some(pick.as_str())
        );
        assert!(play.resource::<UiPreviewMenu>().picker);
        assert!(
            edit.resource::<crate::loc_panel::text_pick::TextPicker>().enabled,
            "the picker toggle lands in the edit world"
        );
    }

    /// VPD-12: the menu is a keyboard-reachable button with an accessible name, and no widget of it is unnamed.
    #[test]
    fn vpd12_pane_menu_is_named_and_focusable() {
        use crate::canvas_keys::test_input::{frame, tab_to};
        let ctx = egui::Context::default();
        let mut world = ui_world();
        sync_frame(&mut world, None);
        let size = [800.0, 600.0];
        let update = frame(&ctx, size, vec![], |ui| ui_preview_menu(ui, &mut world));
        assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
        let update = tab_to(&ctx, size, "UI preview", false, 8, |ui| {
            ui_preview_menu(ui, &mut world)
        });
        assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
    }

    /// VPD-12: previewing a theme, a language and turning the text picker on and off never marks the open level
    /// dirty and pushes no undo step.
    #[test]
    fn vpd12_preview_never_dirties_the_level() {
        use regia_scene::level_dir::LevelDirtyTracker;
        let root = regia_test_utils::unique_temp_dir("vpd12-preview-clean");
        let text = format!(
            r#"SceneFile(format_version: {v}, entities: [
                (guid: "{a}", name: "hud", components: {{ "regia_scene::transform::Transform": () }}),
            ], resources: {{}})"#,
            v = regia_scene::format::SCENE_FORMAT_VERSION,
            a = regia_core::id::Guid::from_u128(0x5a00_0000_0000_4000_8000_0000_0000_0d12),
        );
        let scene = regia_scene::prelude::SceneFile::from_ron_str(&text).expect("scene");
        let dir = root.join("menu.level.d");
        regia_scene::level_dir::write_level_dir(&dir, &scene).expect("write");
        let mut app = regia_app::prelude::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(crate::command::UndoStack::new());
        let open = crate::level_io::open_level_file(app.world_mut(), &dir).expect("open");
        app.world_mut().insert_resource(open);
        let world = app.world_mut();
        world.insert_resource(UiThemes::default());
        world.insert_resource(ActiveTheme::default());
        world.insert_resource(ThemeMode::default());
        world.resource_mut::<crate::command::UndoStack>().mark_saved();
        crate::level_dirty::feed_level_dirty(world);
        let tracked = |w: &World| {
            w.get_resource::<LevelDirtyTracker>()
                .and_then(|t| t.get(&dir).cloned())
        };
        let before = tracked(world);
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        let mut play = ui_world();
        let pick = other_theme(world);
        queue(world, UiPreviewRequest::Theme(Some(pick.clone())));
        queue(world, UiPreviewRequest::Locale(None));
        queue(world, UiPreviewRequest::Picker(true));
        sync_frame(world, Some(&mut play));
        crate::loc_panel::text_pick::sync_frame(world, Some(&mut play));
        let out = preview_theme(world, &json!({ "theme": "" })).expect("agent clears");
        assert_eq!(out["theme"], Value::Null);
        set_preview_theme(world, Some(&mut play), Some(&pick)).expect("pick again");
        sync_frame(world, Some(&mut play));
        crate::level_dirty::feed_level_dirty(world);
        assert_eq!(
            current(world).as_deref(),
            Some(pick.as_str()),
            "the preview is on"
        );
        assert_eq!(tracked(world), before, "the level's dirty set is unchanged");
        let undo = world.resource::<crate::command::UndoStack>();
        assert_eq!(undo.undo_depth(), depth, "no undo step");
        assert!(!undo.is_dirty(), "the document is not dirty");
    }
}
