// SPDX-License-Identifier: MPL-2.0
//! Project browser (`docs/specs/19-editor.md` § 6).
//!
//! Launching the editor without a project shows the Projects screen: a toolbar (New project,
//! Import, Scan folder, search, Sort, Settings), the project list with the selected project's
//! actions beside it (`recent_meta`), and the **New project** dialog with template cards (Blank,
//! First Person, Third Person, Top Down; ADR-7234). Creating a project calls `scaffold::create`,
//! the editor's copy of `regia new` (the two Tools crates cannot depend on each other).

use std::path::{Path, PathBuf};

use regia_ecs::prelude::World;

thread_local! {
    /// Per-thread override so tests do not write the user's recent-projects file.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static RECENT_OVERRIDE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Stores the recent-projects list at `path` for this thread.
///
/// The editor process leaves this unset and uses the user config directory. Tests set it so
/// opening a project does not touch `$HOME/.config`.
#[doc(hidden)]
pub fn set_recent_file_for_tests(path: PathBuf) {
    RECENT_OVERRIDE.with(|slot| *slot.borrow_mut() = Some(path));
}

use crate::agent_ext::EditorProject;
use crate::autosave;
use crate::command::UndoStack;
use crate::level_io;

/// Form state for the project browser.
#[derive(Debug, Clone)]
pub struct ProjectBrowserState {
    /// Display name of the project to create.
    pub name: String,
    /// Directory the project folder is created in.
    pub parent: String,
    /// The last error or warning: a banner in the New project dialog when it is open, else above
    /// the project list.
    pub status: String,
    /// The template id New project creates from (one of [`BROWSER_TEMPLATES`]).
    pub template: String,
    /// Set up revision control in the new project (git, ignore and LFS attribute files, the first
    /// commit; ADR-13415).
    pub revision_control: bool,
}

/// The templates the project browser offers: `(id, label)`, the `regia new` ids minus `quick` and
/// `net_game` (those need the command line's options).
pub const BROWSER_TEMPLATES: &[(&str, &str)] = &[
    ("blank", "Blank"),
    ("first_person", "First Person"),
    ("third_person", "Third Person"),
    ("top_down", "Top Down"),
];

impl Default for ProjectBrowserState {
    fn default() -> Self {
        let parent = std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        Self {
            name: "My Game".into(),
            parent,
            status: String::new(),
            template: "blank".into(),
            revision_control: false,
        }
    }
}

/// What the browser's buttons asked for. The shell applies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserAction {
    /// Open this directory (it must contain `Regia.toml`).
    Open(PathBuf),
    /// Create a project from [`ProjectBrowserState`]'s name, parent and template.
    Create,
    /// Open this project and run it as a desktop build (the selected project's Run).
    Run(PathBuf),
}

/// A project the editor just opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedProject {
    /// The project root.
    pub root: PathBuf,
    /// Set when the project opened but its startup level did not.
    pub warning: Option<String>,
}

/// Draws the browser. Returns the button the user pressed this frame.
pub fn browser_panel(ui: &mut egui::Ui, state: &mut ProjectBrowserState) -> Option<BrowserAction> {
    draw_browser(ui, state, None)
}

/// Draws the browser with the editor world, as the shell does: adds the toolbar's Settings dialog
/// (language, theme, UI scale, default layout; [`crate::quick_settings`]), which writes the user
/// preferences in `world` and opens by itself on a first run. Returns the button the user pressed
/// this frame.
pub fn browser_panel_with_world(
    ui: &mut egui::Ui,
    state: &mut ProjectBrowserState,
    world: &mut World,
) -> Option<BrowserAction> {
    draw_browser(ui, state, Some(world))
}

/// The browser's dialogs and first-run check, kept in egui's memory so the public state is
/// unchanged.
#[derive(Debug, Clone, Copy, Default)]
struct ScreenUi {
    new_open: bool,
    settings_open: bool,
    /// The first-run Settings dialog was opened (or found unneeded) once this run.
    first_run_seen: bool,
}

fn screen_id() -> egui::Id {
    egui::Id::new("project-browser-screen")
}

/// Checks the New project form before Create project: the name makes a valid crate name, the
/// folder exists and holds no project of that name yet. Returns the folder the project would be
/// created in.
///
/// # Errors
///
/// A sentence for the dialog's error banner.
pub fn validate_new_project(name: &str, parent: &str) -> Result<PathBuf, String> {
    if name.trim().is_empty() {
        return Err(tr!("ed-project-name-required", "Give the project a name."));
    }
    let Ok(crate_name) = crate::scaffold::crate_name_for(name) else {
        return Err(tr!(
            "ed-project-name-invalid",
            "Use letters, digits, spaces, dashes or underscores, starting with a letter."
        ));
    };
    let parent = if parent.trim().is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        PathBuf::from(parent.trim())
    };
    if !parent.is_dir() {
        return Err(tr!(
            "ed-project-folder-missing",
            "The folder { $path } does not exist.",
            path = parent.display().to_string()
        ));
    }
    let root = parent.join(crate_name);
    if !regia_templates::project_dir_is_free(&root) {
        return Err(tr!(
            "ed-project-folder-taken",
            "{ $path } already exists and is not empty.",
            path = root.display().to_string()
        ));
    }
    Ok(root)
}

/// The product mark: the app icon, decoded once per egui context.
fn product_mark(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    #[derive(Clone)]
    struct Mark(Option<egui::TextureHandle>);
    let id = egui::Id::new("project-browser-mark");
    if let Some(Mark(mark)) = ctx.data(|d| d.get_temp::<Mark>(id)) {
        return mark;
    }
    let mark = image::load_from_memory(crate::app_icon::ICON_128_PNG)
        .ok()
        .map(|decoded| {
            let rgba = decoded.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            ctx.load_texture("project-browser-mark", image, egui::TextureOptions::LINEAR)
        });
    ctx.data_mut(|d| d.insert_temp(id, Mark(mark.clone())));
    mark
}

/// Import: picks a folder and opens it when it is a project; otherwise says why in the list's
/// status banner.
fn import_folder(ctx: &egui::Context) -> Option<BrowserAction> {
    let dir = crate::file_dialog::FileDialog::new().pick_folder()?;
    if regia_core::brand::is_project_root(&dir) {
        return Some(BrowserAction::Open(dir));
    }
    crate::recent_meta::set_list_status(
        ctx,
        crate::controls::BannerKind::Warning,
        tr!(
            "ed-project-not-a-project",
            "{ $path } holds no project. Use Scan folder to find the projects inside it.",
            path = dir.display().to_string()
        ),
    );
    None
}

/// Scan folder: picks a folder and adds the projects in it and below to the list.
fn scan_folder(ctx: &egui::Context) {
    use crate::controls::BannerKind;
    let Some(dir) = crate::file_dialog::FileDialog::new().pick_folder() else {
        return;
    };
    let (kind, text) = match crate::recent_meta::add_scanned(&dir) {
        Ok(added) if added.is_empty() => (
            BannerKind::Info,
            tr!(
                "ed-project-scan-found-none",
                "No new projects in { $path }.",
                path = dir.display().to_string()
            ),
        ),
        Ok(added) => (
            BannerKind::Success,
            tr!(
                "ed-project-scan-added",
                "Projects added from { $path }: { $count }.",
                count = added.len(),
                path = dir.display().to_string()
            ),
        ),
        Err(err) => (BannerKind::Error, err.message),
    };
    crate::recent_meta::set_list_status(ctx, kind, text);
}

fn draw_browser(
    ui: &mut egui::Ui,
    state: &mut ProjectBrowserState,
    world: Option<&mut World>,
) -> Option<BrowserAction> {
    let _span = tracing::debug_span!("project_browser").entered();
    let ctx = ui.ctx().clone();
    let tokens = crate::theme::ui_tokens(&ctx);
    let mut screen = ctx
        .data(|d| d.get_temp::<ScreenUi>(screen_id()))
        .unwrap_or_default();
    if !screen.first_run_seen
        && let Some(world) = world.as_deref()
    {
        screen.first_run_seen = true;
        screen.settings_open = crate::quick_settings::first_run(&ctx, world);
    }
    let mut action = None;
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(tokens.ground))
        .show(ui, |ui| {
            egui::Panel::top("project-browser-toolbar")
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(tokens.raised)
                        .inner_margin(egui::Margin::symmetric(16, 10)),
                )
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(mark) = product_mark(&ctx) {
                            ui.add(
                                egui::Image::from_texture(&mark).fit_to_exact_size(egui::vec2(24.0, 24.0)),
                            );
                        }
                        let title = egui::TextStyle::Name(crate::theme::TITLE_STYLE.into());
                        let title = if ui.style().text_styles.contains_key(&title) {
                            title
                        } else {
                            egui::TextStyle::Heading
                        };
                        ui.label(
                            egui::RichText::new(tr!("ed-project-projects", "Projects"))
                                .text_style(title)
                                .color(tokens.strong),
                        );
                        ui.add_space(16.0);
                        let kind = crate::controls::ButtonKind::Primary;
                        let new_label = tr!("ed-project-new-project", "New project");
                        if crate::icons::icon_button(ui, kind, crate::icons::Icon::Plus, &new_label).clicked()
                        {
                            screen.new_open = true;
                            state.status.clear();
                        }
                        let kind = crate::controls::ButtonKind::Secondary;
                        let import = tr!("ed-project-import", "Import");
                        if crate::icons::icon_button(ui, kind, crate::icons::Icon::Import, &import).clicked()
                            && let Some(open) = import_folder(&ctx)
                        {
                            action = Some(open);
                        }
                        let scan = tr!("ed-project-scan-folder", "Scan folder");
                        if crate::icons::icon_button(ui, kind, crate::icons::Icon::Scan, &scan).clicked() {
                            scan_folder(&ctx);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if world.is_some() {
                                let settings = tr!("ed-project-settings", "Settings");
                                let kind = crate::controls::ButtonKind::Ghost;
                                let icon = crate::icons::Icon::Settings;
                                if crate::icons::icon_button(ui, kind, icon, &settings).clicked() {
                                    screen.settings_open = true;
                                }
                            }
                            crate::recent_meta::search_bar(ui);
                        });
                    });
                });
            // The list, its notices and the empty state sit inside the toolbar's side margin, so
            // rows and chips do not touch the window edge.
            let body = egui::Frame::new().inner_margin(egui::Margin::symmetric(16, 0));
            body.show(ui, |ui| {
                ui.add_space(12.0);
                if !state.status.is_empty() && !screen.new_open {
                    crate::controls::banner(ui, crate::controls::BannerKind::Error, &state.status);
                    ui.add_space(8.0);
                }
                // Thumbnails, tags, search and per-project actions (`recent_meta`).
                match crate::recent_meta::recent_section(ui) {
                    Some(crate::recent_meta::RecentAction::Open(path)) => {
                        action = Some(BrowserAction::Open(path))
                    }
                    Some(crate::recent_meta::RecentAction::Run(path)) => {
                        action = Some(BrowserAction::Run(path))
                    }
                    Some(crate::recent_meta::RecentAction::NewProject) => {
                        screen.new_open = true;
                        state.status.clear();
                    }
                    Some(crate::recent_meta::RecentAction::Import) => {
                        if let Some(open) = import_folder(&ctx) {
                            action = Some(open);
                        }
                    }
                    None => {}
                }
            });
        });
    if screen.new_open {
        let modal = egui::Modal::new(egui::Id::new("project-browser-new-dialog"))
            .frame(
                egui::Frame::new()
                    .fill(tokens.raised)
                    .stroke(egui::Stroke::new(1.0, tokens.line))
                    .corner_radius(egui::CornerRadius::same(tokens.metrics.control_radius))
                    .inner_margin(egui::Margin::same(20)),
            )
            .show(&ctx, |ui| new_project_dialog(ui, state));
        match modal.inner {
            Some(NewDialog::Create) => {
                screen.new_open = false;
                action = Some(BrowserAction::Create);
            }
            Some(NewDialog::Cancel) => screen.new_open = false,
            None if modal.should_close() => screen.new_open = false,
            None => {}
        }
    }
    if screen.settings_open
        && let Some(world) = world
    {
        let modal = egui::Modal::new(egui::Id::new("project-browser-settings-dialog"))
            .frame(
                egui::Frame::new()
                    .fill(tokens.raised)
                    .stroke(egui::Stroke::new(1.0, tokens.line))
                    .corner_radius(egui::CornerRadius::same(tokens.metrics.control_radius))
                    .inner_margin(egui::Margin::same(20)),
            )
            .show(&ctx, |ui| {
                crate::quick_settings::quick_settings_section(ui, world);
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    crate::controls::button(
                        ui,
                        crate::controls::ButtonKind::Primary,
                        &tr!("ed-project-done", "Done"),
                    )
                    .clicked()
                })
                .inner
            });
        if modal.inner || modal.should_close() {
            screen.settings_open = false;
        }
    }
    ctx.data_mut(|d| d.insert_temp(screen_id(), screen));
    action
}

/// What the New project dialog's buttons asked for.
enum NewDialog {
    Create,
    Cancel,
}

/// One template card: its icon and the line under its name.
fn template_card_text(id: &str) -> (crate::icons::Icon, String) {
    use crate::icons::Icon;
    match id {
        "first_person" => (
            Icon::Camera,
            tr!(
                "ed-project-template-first-person",
                "Walk a level through the player's eyes."
            ),
        ),
        "third_person" => (
            Icon::User,
            tr!(
                "ed-project-template-third-person",
                "A character with a camera that follows behind."
            ),
        ),
        "top_down" => (
            Icon::Grid,
            tr!(
                "ed-project-template-top-down",
                "A view from above for tactics and arenas."
            ),
        ),
        _ => (
            Icon::File,
            tr!(
                "ed-project-template-blank",
                "An empty level and the game crate, nothing else."
            ),
        ),
    }
}

/// A template card: a selectable tile with the template's icon, name and one-line description.
fn template_card(ui: &mut egui::Ui, id: &str, label: &str, selected: bool, width: f32) -> egui::Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 72.0), egui::Sense::click());
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label));
    if ui.is_rect_visible(rect) {
        let radius = egui::CornerRadius::same(tokens.metrics.control_radius);
        let painter = ui.painter_at(rect);
        let fill = if selected {
            tokens.signal.linear_multiply(0.18)
        } else if response.hovered() {
            tokens.widgets.hover
        } else {
            tokens.well
        };
        painter.rect_filled(rect, radius, fill);
        let edge = if selected { tokens.signal } else { tokens.line };
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(1.0, edge),
            egui::StrokeKind::Inside,
        );
        let (icon, line) = template_card_text(id);
        let icon_rect = egui::Rect::from_min_size(rect.min + egui::vec2(12.0, 12.0), egui::vec2(20.0, 20.0));
        let tint = if selected { tokens.signal } else { tokens.muted };
        if let Some(texture) = crate::icons::texture(ui.ctx(), icon, 20.0, tint) {
            painter.image(
                texture.id(),
                icon_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        let body = egui::TextStyle::Body.resolve(ui.style());
        painter.text(
            egui::pos2(icon_rect.right() + 10.0, icon_rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            body,
            tokens.strong,
        );
        let small = egui::TextStyle::Small.resolve(ui.style());
        let galley = painter.layout(line, small, tokens.muted, rect.width() - 24.0);
        painter.galley(
            egui::pos2(rect.left() + 12.0, icon_rect.bottom() + 8.0),
            galley,
            tokens.muted,
        );
    }
    response
}

/// The New project dialog: name, folder with Browse, template cards, revision control, and the
/// form's checks in an error banner. Returns the button pressed this frame.
fn new_project_dialog(ui: &mut egui::Ui, state: &mut ProjectBrowserState) -> Option<NewDialog> {
    use crate::controls::ButtonKind;
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let mut pressed = None;
    ui.set_width(520.0);
    ui.label(
        egui::RichText::new(tr!("ed-project-new-project", "New project"))
            .text_style(egui::TextStyle::Heading)
            .color(tokens.strong),
    );
    ui.add_space(12.0);
    ui.label(egui::RichText::new(tr!("ed-project-name", "Name")).color(tokens.muted));
    let field = crate::controls::text_field(
        ui,
        &mut state.name,
        &tr!("ed-project-project-name", "Project name"),
    );
    crate::a11y_audit::name(
        field,
        egui::WidgetType::TextEdit,
        &tr!("ed-project-project-name", "Project name"),
    );
    ui.add_space(8.0);
    ui.label(egui::RichText::new(tr!("ed-project-folder", "Folder")).color(tokens.muted));
    ui.horizontal(|ui| {
        let browse = tr!("ed-project-browse", "Browse…");
        let browse_width = 96.0;
        let field_width = (ui.available_width() - browse_width - ui.spacing().item_spacing.x).max(120.0);
        let field = ui.add_sized(
            egui::vec2(field_width, ui.spacing().interact_size.y),
            egui::TextEdit::singleline(&mut state.parent).font(egui::TextStyle::Monospace),
        );
        crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-project-project-folder", "Project folder"),
        );
        if crate::icons::icon_button(ui, ButtonKind::Secondary, crate::icons::Icon::Folder, &browse).clicked()
            && let Some(dir) = crate::file_dialog::FileDialog::new().pick_folder()
        {
            state.parent = dir.display().to_string();
        }
    });
    ui.add_space(12.0);
    ui.label(egui::RichText::new(tr!("ed-project-template", "Template")).color(tokens.muted));
    let gap = ui.spacing().item_spacing.x;
    let card_width = ((ui.available_width() - gap) / 2.0).floor();
    for pair in BROWSER_TEMPLATES.chunks(2) {
        ui.horizontal(|ui| {
            for (id, label) in pair {
                if template_card(ui, id, label, state.template == *id, card_width).clicked() {
                    state.template = (*id).to_owned();
                }
            }
        });
    }
    ui.add_space(8.0);
    ui.checkbox(
        &mut state.revision_control,
        tr!("ed-project-set-up-revision-control", "Set up revision control (git)"),
    )
    .on_hover_text(tr!(
        "ed-project-revision-control-hover",
        "Create a git repository with ignore rules for build output and per-user editor state, store binary assets with git LFS (lockable), and commit the new project"
    ));
    let check = validate_new_project(&state.name, &state.parent);
    // The form's own check, or what the last Create project reported. An empty name only keeps
    // Create disabled: the dialog does not open on an error.
    let problem = match &check {
        Err(_) if state.name.trim().is_empty() => None,
        Err(text) => Some(text.clone()),
        Ok(_) => (!state.status.is_empty()).then(|| state.status.clone()),
    };
    if let Some(problem) = problem {
        ui.add_space(8.0);
        crate::controls::banner(ui, crate::controls::BannerKind::Error, &problem);
    }
    ui.add_space(16.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let create = ui.add_enabled(
            check.is_ok(),
            crate::controls::styled_button(
                ButtonKind::Primary,
                egui::RichText::new(tr!("ed-project-create-project", "Create project"))
                    .color(crate::controls::button_colors(ButtonKind::Primary, &tokens).text),
                &tokens,
            ),
        );
        if create.clicked() {
            state.status.clear();
            pressed = Some(NewDialog::Create);
        }
        if crate::controls::button(ui, ButtonKind::Ghost, &tr!("ed-project-cancel", "Cancel")).clicked() {
            pressed = Some(NewDialog::Cancel);
        }
    });
    pressed
}

/// Opens `root` as the editor project and, when `Regia.toml` names one, its startup level.
///
/// # Errors
///
/// When `root` has no `Regia.toml`. A startup level that fails to open is a warning on the
/// [`OpenedProject`], not an error: the project itself is open.
pub fn open_project(world: &mut World, root: &Path) -> Result<OpenedProject, String> {
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    if !regia_core::brand::is_project_root(root) {
        return Err(format!(
            "{} is not a Regia Engine project (no Regia.toml)",
            root.display()
        ));
    }
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    crate::project_upgrade::prepare(world, &root)?;
    world.insert_resource(EditorProject {
        root: Some(root.clone()),
    });
    world.remove_resource::<crate::window_state::ReopenQueue>();
    if !crate::safe_mode::enabled(world) {
        crate::extension::host::project_opened(world, &root);
    }
    // The project's `.kind.ron` declarations (spec 101 § 2.3, ADR-5609): the outliner shows data
    // kinds with their icon and color; the previous project's data kinds go away.
    let kinds = regia_scene::kind::load_project_kinds(world, &root);
    for (path, code, message) in &kinds.errors {
        tracing::warn!(target: "regia_editor", "{path}: {code}: {message}");
    }
    if let Some(mut settings) = world.get_resource_mut::<regia_procgen::world::ProcGenSettings>() {
        settings.terrain_edits = procgen_terrain_edits(&root);
    }
    // The previous project's level, undo history and selection do not carry over: start from an
    // empty level, then let the startup level (when there is one) replace it.
    level_io::reset_edit_state(world);
    if world.contains_resource::<regia_scene::prelude::LevelManager>() {
        let fresh = level_io::new_level(world);
        world.insert_resource(fresh);
    }
    let startup = if !crate::window_session::automatic_reopen_allowed(world) {
        None
    } else {
        startup_level(&root)
    };
    let warning = match startup {
        Some(level) => match level_io::open_level_file(world, &level) {
            Ok(open) => {
                world.insert_resource(open);
                world
                    .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
                    .mark_saved();
                None
            }
            Err(err) => Some(err),
        },
        None => None,
    };
    crate::window_session::prepare_offer(world, &root);
    remember_recent(&root);
    if world
        .get_resource::<crate::asset_watch::LiveAssetReload>()
        .is_some_and(|live| live.enabled)
    {
        // The project's cooked cache becomes the edit world's asset server.
        if let Ok(server) = regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
            project_root: root.clone(),
            platform: regia_asset::current_platform(),
            content_dir: None,
        }) {
            world.insert_resource(server);
        }
        if let Err(err) = crate::asset_watch::start_asset_watch(world, &root) {
            tracing::warn!(target: "regia_editor", "{err}");
        }
    }
    tracing::info!(target: "regia_editor", "opened project {}", crate::save_all_dialog::user_path(&root));
    Ok(OpenedProject { root, warning })
}

/// Creates a project from `template` under `parent` and opens it. Same scaffolding as `regia new`.
///
/// # Errors
///
/// The name, the template write, or opening the new project failed.
pub fn create_and_open(
    world: &mut World,
    name: &str,
    parent: &Path,
    template: &str,
) -> Result<OpenedProject, String> {
    let parent = if parent.as_os_str().is_empty() {
        std::env::current_dir().map_err(|err| format!("cannot read the current directory: {err}"))?
    } else {
        parent.to_path_buf()
    };
    let created = crate::scaffold::create(&crate::scaffold::NewProjectRequest {
        name: name.to_string(),
        template: template.to_string(),
        parent,
    })
    .map_err(|err| err.to_string())?;
    open_project(world, &created.root)
}

/// Sets up revision control in the project [`create_and_open`] just opened (New project's
/// option, ADR-13415). A failure becomes a line on the opened project's warning: the project stays
/// open, and the Revision Control window offers setup again.
pub fn set_up_revision_control(
    world: &mut World,
    opened: &mut OpenedProject,
) -> Option<crate::vcs::setup::SetupReport> {
    match crate::vcs::agent::set_up(world, None) {
        Ok(report) => Some(report),
        Err(error) => {
            let line = tr!(
                "ed-project-revision-control-was-not-set-up",
                "Revision control was not set up: { $reason }",
                reason = error.message
            );
            opened.warning = Some(match opened.warning.take() {
                Some(warning) => format!("{warning}\n{line}"),
                None => line,
            });
            None
        }
    }
}

/// `[procgen] terrain_edits` from `Regia.toml` (specs/64 § 7.3): whether graphs may change the
/// heightfield at bake time. Default false.
#[must_use]
pub fn procgen_terrain_edits(root: &Path) -> bool {
    regia_core::brand::project_manifest(root)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .and_then(|value| value.get("procgen")?.get("terrain_edits")?.as_bool())
        .unwrap_or(false)
}

/// `assets/<startup_level>` from `Regia.toml`, when that file exists.
#[must_use]
pub fn startup_level(root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(regia_core::brand::project_manifest(root)?).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let rel = value.get("project")?.get("startup_level")?.as_str()?;
    // Stay under `assets/`: no absolute paths, drive prefixes or `..` segments.
    let escapes = Path::new(rel).components().any(|part| {
        !matches!(
            part,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    });
    if escapes {
        tracing::warn!(target: "regia_editor", "ignoring startup_level `{rel}`: it leaves assets/");
        return None;
    }
    let path = root.join("assets").join(rel);
    path.is_file().then_some(path)
}

/// Recent project roots that still contain a `Regia.toml`, newest first.
#[must_use]
pub fn load_recents() -> Vec<PathBuf> {
    load_recent_list()
        .into_iter()
        .filter(|path| regia_core::brand::is_project_root(path))
        .take(RECENT_UNPINNED_CAP)
        .collect()
}

/// Most unpinned projects the recent list keeps; pinned ones are kept on top of these.
pub const RECENT_UNPINNED_CAP: usize = 12;

/// Most lines read from the recent-projects file, so a hand-edited list cannot make the browser
/// stat thousands of folders every frame.
pub const RECENT_LIST_MAX: usize = 64;

/// Every project on the recent list, newest first, including ones whose folder is gone (the
/// browser marks those missing). Duplicates are dropped; at most [`RECENT_LIST_MAX`] entries.
#[must_use]
pub fn load_recent_list() -> Vec<PathBuf> {
    let file = recent_file();
    // Until this editor writes its own list, read the one kept before the rename (ADR-1429) or
    // before the recents file joined the shared config resolution; the next `remember_recent`
    // writes it to the new location.
    // A test process never imports the user's list from the Windows launch-dependent bases.
    let windows = cfg!(windows) && regia_core::user_config::test_harness_config_dir().is_none();
    let Some(text) = read_recents_text(&file, |key| regia_core::brand::env_var_os(key), windows) else {
        return Vec::new();
    };
    let mut list: Vec<PathBuf> = Vec::new();
    for path in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
    {
        if !list.contains(&path) {
            list.push(path);
        }
        if list.len() == RECENT_LIST_MAX {
            break;
        }
    }
    list
}

/// Reads the recent-projects list, falling back across the locations an older build wrote:
/// the pre-rename directory name ([`legacy_recent_file`]), then the pre-ADR-4825 Windows
/// launch-dependent bases ([`legacy_launch_recent_files`]). `None` when no candidate reads.
fn read_recents_text(
    file: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    windows: bool,
) -> Option<String> {
    std::fs::read_to_string(file)
        .ok()
        .or_else(|| legacy_recent_file(file).and_then(|legacy| std::fs::read_to_string(legacy).ok()))
        .or_else(|| {
            legacy_launch_recent_files(file, env, windows)
                .into_iter()
                .find_map(|legacy| std::fs::read_to_string(legacy).ok())
        })
}

/// Read-miss candidates from before the recents file joined the shared per-OS config
/// resolution (ADR-4825): on Windows an editor launched from Explorer kept its list at
/// `%USERPROFILE%\<main crate>\recent_projects.txt`, and one launched from Git Bash kept it
/// at `%HOME%\.config\<main crate>\recent_projects.txt`, each also under the legacy crate
/// name before the rename. The migration reads each candidate once instead of dropping the
/// list. Empty off Windows, when the environment names no base, and for candidates that
/// resolve to `file` itself.
fn legacy_launch_recent_files(
    file: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    windows: bool,
) -> Vec<PathBuf> {
    if !windows {
        return Vec::new();
    }
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(userprofile) = env("USERPROFILE") {
        bases.push(PathBuf::from(userprofile));
    }
    if let Some(home) = env("HOME") {
        bases.push(PathBuf::from(home).join(".config"));
    }
    let Some(name) = file.file_name() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for base in bases {
        for dir in [
            regia_core::brand::MAIN_CRATE,
            regia_core::brand::LEGACY_MAIN_CRATE,
        ] {
            let candidate = base.join(dir).join(name);
            if candidate != file && !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Remembers `root` at the front of the recent-projects list. Pinned projects are always kept;
/// of the others the newest [`RECENT_UNPINNED_CAP`] are, including ones whose folder is gone, so
/// the browser can show them as missing.
pub fn remember_recent(root: &Path) {
    let mut list = load_recent_list();
    list.retain(|path| path != root);
    list.insert(0, root.to_path_buf());
    // Only cap unpinned entries when the sidecar loaded cleanly: on a torn or newer-version
    // sidecar we cannot tell which entries are pinned, so keep the reordered list uncapped.
    if let Ok(meta) = crate::recent_meta::load_meta() {
        let mut unpinned = 0;
        list.retain(|path| {
            let key = path.display().to_string();
            if meta.projects.get(&key).is_some_and(|entry| entry.pinned) {
                return true;
            }
            unpinned += 1;
            unpinned <= RECENT_UNPINNED_CAP
        });
    }
    let file = recent_file();
    if let Some(parent) = file.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(target: "regia_editor", "cannot create {}: {err}", parent.display());
        return;
    }
    let body: String = list.iter().map(|path| format!("{}\n", path.display())).collect();
    if let Err(err) = std::fs::write(&file, body) {
        tracing::warn!(target: "regia_editor", "cannot write {}: {err}", file.display());
    }
    crate::recent_meta::touch_opened(root);
}

/// Writes `list` as the recent-projects file (the browser's Remove from list).
///
/// # Errors
///
/// The directory or the file cannot be written.
pub(crate) fn write_recents(list: &[PathBuf]) -> Result<(), String> {
    let file = recent_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    let body: String = list.iter().map(|path| format!("{}\n", path.display())).collect();
    std::fs::write(&file, body).map_err(|err| format!("cannot write {}: {err}", file.display()))
}

/// Where recent projects are stored: `recent_projects.txt` in the per-user editor config
/// directory ([`crate::editor_prefs::user_config_dir`]), the same directory the prefs, keymap
/// and layout resolve, so the list cannot drift to a launch-dependent location. In a cargo test
/// process that directory is the process's own temporary one
/// ([`regia_core::user_config::test_harness_config_dir`]), so tests never touch the user's list.
#[must_use]
pub fn recent_file() -> PathBuf {
    recent_file_from(
        RECENT_OVERRIDE.with(|slot| slot.borrow().clone()),
        regia_core::brand::env_var_os("REGIA_RECENT_PROJECTS"),
        crate::editor_prefs::user_config_dir,
    )
}

/// Pure resolution of [`recent_file`]: the per-thread test override, then
/// `$REGIA_RECENT_PROJECTS`, then `config_dir` (the shared user-config resolver).
fn recent_file_from(
    overridden: Option<PathBuf>,
    recent_env: Option<std::ffi::OsString>,
    config_dir: impl FnOnce() -> PathBuf,
) -> PathBuf {
    if let Some(path) = overridden {
        return path;
    }
    if let Some(path) = recent_env {
        return PathBuf::from(path);
    }
    config_dir().join("recent_projects.txt")
}

/// The recent-projects list the editor kept before the rename to Regia Engine: the same file under
/// the legacy directory name (`<config>/<legacy main crate>/recent_projects.txt`). `None` when
/// `file` is not in a directory named after the engine, and before the rename.
fn legacy_recent_file(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    if dir.file_name()? != regia_core::brand::MAIN_CRATE {
        return None;
    }
    let legacy = dir
        .parent()?
        .join(regia_core::brand::LEGACY_MAIN_CRATE)
        .join(file.file_name()?);
    (legacy != file).then_some(legacy)
}

/// Reloads crash-recovery candidates for a project the shell just adopted.
#[must_use]
pub fn recovery_for(root: &Path) -> Vec<autosave::RecoveryCandidate> {
    autosave::recovery_candidates(root)
        .into_iter()
        .filter(autosave::should_offer_recovery)
        .collect()
}

/// Directories a project copy leaves out at the project root: build output, packaged builds, the
/// version-control store and the editor state (cooked cache, asset database, autosaves, version
/// history). Anywhere below the root, a directory holding a `CACHEDIR.TAG` (a cargo `target/`)
/// and any `.regia/` or `.ferrite/` is left out too.
pub const COPY_SKIP_ROOT_DIRS: &[&str] = &["target", "build", "dist", ".git", ".regia", ".ferrite"];

/// Why a project copy was refused or failed: an agent error code and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyError {
    /// `not_a_project`, `duplicate_dest_exists`, `duplicate_dest_inside` or `duplicate_failed`.
    pub code: &'static str,
    /// What happened.
    pub message: String,
}

/// What a project copy wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// The new project's root.
    pub root: PathBuf,
    /// Files copied.
    pub files: u64,
    /// Bytes copied.
    pub bytes: u64,
    /// What was left out, project-relative (`/`-separated): skipped directories and symbolic links.
    pub skipped: Vec<String>,
}

/// Whether the copy leaves the directory `rel` (project-relative) out.
fn skip_dir(dir: &Path, rel: &Path) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let at_root = rel.components().count() == 1;
    (at_root && COPY_SKIP_ROOT_DIRS.contains(&name))
        || name == regia_core::brand::PROJECT_STATE_DIR
        || name == regia_core::brand::LEGACY_PROJECT_STATE_DIR
        || dir.join("CACHEDIR.TAG").is_file()
}

/// Copies the project's source files from `source` into `dest` (created), leaving out
/// [`COPY_SKIP_ROOT_DIRS`] and caches. Symbolic links are not followed (they are listed as
/// skipped). Returns what was copied.
///
/// # Errors
///
/// A directory could not be read or a file could not be copied.
pub fn copy_project_files(source: &Path, dest: &Path) -> std::io::Result<CopyReport> {
    let mut report = CopyReport {
        root: dest.to_path_buf(),
        ..CopyReport::default()
    };
    std::fs::create_dir_all(dest)?;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let mut entries: Vec<std::fs::DirEntry> =
            std::fs::read_dir(source.join(&rel))?.collect::<Result<_, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let child = rel.join(entry.file_name());
            let shown = child.to_string_lossy().replace('\\', "/");
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                report.skipped.push(shown);
            } else if kind.is_dir() {
                if skip_dir(&entry.path(), &child) {
                    report.skipped.push(format!("{shown}/"));
                } else {
                    std::fs::create_dir_all(dest.join(&child))?;
                    stack.push(child);
                }
            } else {
                report.bytes += std::fs::copy(entry.path(), dest.join(&child))?;
                report.files += 1;
            }
        }
    }
    report.skipped.sort();
    Ok(report)
}

/// File ▸ Duplicate project…: copies the project at `source` to the new folder `dest` (source files
/// only, see [`copy_project_files`]). The copy goes to a staging folder beside `dest` and is renamed
/// into place, so a failed copy leaves no half project behind. The open project stays open.
///
/// # Errors
///
/// `source` is not a project, `dest` exists (and is not an empty folder) or lies inside `source`,
/// or the copy failed.
pub fn duplicate_project(source: &Path, dest: &Path) -> Result<CopyReport, CopyError> {
    let fail = |code, message: String| CopyError { code, message };
    if !regia_core::brand::is_project_root(source) {
        return Err(fail(
            "not_a_project",
            format!(
                "{} is not a Regia Engine project (no Regia.toml)",
                source.display()
            ),
        ));
    }
    let source = source.canonicalize().unwrap_or_else(|_| source.to_path_buf());
    let empty_dir = std::fs::read_dir(dest).is_ok_and(|mut d| d.next().is_none());
    if dest.exists() && !empty_dir {
        return Err(fail(
            "duplicate_dest_exists",
            format!("{} already exists; choose a new folder", dest.display()),
        ));
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    std::fs::create_dir_all(&parent).map_err(|e| {
        fail(
            "duplicate_failed",
            format!("cannot create {}: {e}", parent.display()),
        )
    })?;
    let parent = parent.canonicalize().unwrap_or(parent);
    if parent.starts_with(&source) {
        return Err(fail(
            "duplicate_dest_inside",
            format!(
                "{} is inside the project; choose a folder outside it",
                dest.display()
            ),
        ));
    }
    let name = dest
        .file_name()
        .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
    let staging = parent.join(format!(".{name}.copy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let copied = copy_project_files(&source, &staging).and_then(|mut report| {
        if empty_dir {
            std::fs::remove_dir(dest)?;
        }
        std::fs::rename(&staging, dest)?;
        report.root = dest.to_path_buf();
        Ok(report)
    });
    copied.map_err(|e| {
        let _ = std::fs::remove_dir_all(&staging);
        fail(
            "duplicate_failed",
            format!("copying {} to {}: {e}", source.display(), dest.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::App;
    use regia_scene::prelude::Name;

    fn unique_dir(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("regia-project-{label}-{n}-{}", std::process::id()))
    }

    fn temp_project(label: &str, manifest_extra: &str) -> PathBuf {
        let dir = unique_dir(label);
        std::fs::create_dir_all(dir.join("assets/levels")).expect("dirs");
        std::fs::write(
            dir.join("Regia.toml"),
            format!("[project]\nname = \"t\"\n{manifest_extra}\n"),
        )
        .expect("manifest");
        dir
    }

    fn recent_file_windows_env() -> impl Fn(&str) -> Option<std::ffi::OsString> {
        |key| match key {
            "APPDATA" => Some(std::ffi::OsString::from(r"C:\Users\dev\AppData\Roaming")),
            "HOME" => Some(std::ffi::OsString::from(r"C:\Users\dev")),
            "XDG_CONFIG_HOME" => Some(std::ffi::OsString::from(r"C:\Users\dev\.config")),
            _ => None,
        }
    }

    fn recent_file_xdg_env() -> impl Fn(&str) -> Option<std::ffi::OsString> {
        |key| match key {
            "XDG_CONFIG_HOME" => Some(std::ffi::OsString::from("/home/dev/.xdg")),
            "HOME" => Some(std::ffi::OsString::from("/home/dev")),
            _ => None,
        }
    }

    #[test]
    fn recent_file_uses_the_same_per_os_resolver_as_the_prefs() {
        // Regression: a recent_file chain that resolves XDG_CONFIG_HOME/HOME first and has no
        // APPDATA keeps a Windows editor's recents (started from Git Bash) next to that shell's
        // HOME while prefs are in APPDATA. Both resolve through editor_prefs::user_config_dir.
        assert_eq!(
            recent_file_from(None, None, || {
                crate::editor_prefs::user_config_dir_from(recent_file_windows_env(), true)
            }),
            PathBuf::from(r"C:\Users\dev\AppData\Roaming")
                .join("regia")
                .join("recent_projects.txt")
        );
        // The same env elsewhere keeps the XDG order and agrees with user_config_dir.
        let recent = recent_file_from(None, None, || {
            crate::editor_prefs::user_config_dir_from(recent_file_xdg_env(), false)
        });
        assert_eq!(recent, PathBuf::from("/home/dev/.xdg/regia/recent_projects.txt"));
        assert_eq!(
            recent,
            crate::editor_prefs::user_config_dir_from(recent_file_xdg_env(), false)
                .join("recent_projects.txt")
        );
        // The per-thread test override and REGIA_RECENT_PROJECTS still win.
        // A cargo test process resolves its own directory, never the user's.
        assert!(
            recent_file().starts_with(std::env::temp_dir())
                || std::env::var_os("REGIA_RECENT_PROJECTS").is_some()
        );
        assert_eq!(
            recent_file_from(Some(PathBuf::from("/tmp/override.txt")), None, || {
                PathBuf::from("/unused")
            }),
            PathBuf::from("/tmp/override.txt")
        );
        assert_eq!(
            recent_file_from(None, Some(std::ffi::OsString::from("/tmp/recent.txt")), || {
                PathBuf::from("/unused")
            }),
            PathBuf::from("/tmp/recent.txt")
        );
    }

    #[test]
    fn legacy_launch_miss_reads_the_old_windows_locations() {
        // Regression: a pre-ADR-4825 Windows build launched from Git Bash kept its recents at
        // %HOME%\.config\regia\recent_projects.txt (from Explorer at
        // %USERPROFILE%\regia\recent_projects.txt); the read falls back there once so the list is
        // not lost, where an empty list would be returned otherwise.
        let dir = unique_dir("recents-legacy-launch");
        let current = dir.join("appdata").join("regia").join("recent_projects.txt");
        std::fs::create_dir_all(current.parent().expect("parent")).expect("dirs");
        let git_bash_old = dir.join("home").join(".config").join("regia");
        std::fs::create_dir_all(&git_bash_old).expect("dirs");
        std::fs::write(git_bash_old.join("recent_projects.txt"), "/old/project\n").expect("write");
        let env = |key: &str| match key {
            "USERPROFILE" => Some(dir.join("profile").into_os_string()),
            "HOME" => Some(dir.join("home").into_os_string()),
            _ => None,
        };
        // (Windows behavior exercised on every host: the candidates themselves are pure, and
        // the fs fallback just reads them in order.)
        assert_eq!(
            read_recents_text(&current, env, true),
            Some("/old/project\n".to_string())
        );
    }

    #[test]
    fn legacy_launch_candidates_cover_both_old_bases_and_names() {
        let dir = unique_dir("recents-legacy-candidates");
        let current = dir.join("appdata").join("regia").join("recent_projects.txt");
        let env = |key: &str| match key {
            "USERPROFILE" => Some(dir.join("profile").into_os_string()),
            "HOME" => Some(dir.join("home").into_os_string()),
            _ => None,
        };
        let recent = "recent_projects.txt";
        assert_eq!(
            legacy_launch_recent_files(&current, env, true),
            vec![
                dir.join("profile").join("regia").join(recent),
                dir.join("profile").join("ferrite").join(recent), // rename-keep: legacy config dir
                dir.join("home").join(".config").join("regia").join(recent),
                dir.join("home").join(".config").join("ferrite").join(recent), // rename-keep: legacy config dir
            ]
        );
        // Off Windows the migration is a no-op, even with the variables set.
        assert!(legacy_launch_recent_files(&current, env, false).is_empty());
        // A candidate that resolves to the current file is dropped.
        let profile_current = dir.join("profile").join("regia").join(recent);
        let env = |key: &str| (key == "USERPROFILE").then(|| dir.join("profile").into_os_string());
        assert_eq!(
            legacy_launch_recent_files(&profile_current, env, true),
            vec![dir.join("profile").join("ferrite").join(recent)] // rename-keep: legacy config dir
        );
    }

    #[test]
    fn startup_level_stays_under_assets() {
        let dir = temp_project("startup-level", "startup_level = \"levels/main.level.ron\"");
        std::fs::write(
            dir.join("assets/levels/main.level.ron"),
            "( format_version: 1, entities: [] )",
        )
        .expect("level");
        assert_eq!(
            startup_level(&dir),
            Some(dir.join("assets").join("levels/main.level.ron"))
        );
        let outside = unique_dir("outside").with_extension("level.ron");
        std::fs::write(&outside, "x").expect("outside");
        for bad in [outside.display().to_string(), "../outside.level.ron".to_string()] {
            std::fs::write(
                dir.join("Regia.toml"),
                format!("[project]\nname = \"t\"\nstartup_level = {bad:?}\n"),
            )
            .expect("manifest");
            assert_eq!(startup_level(&dir), None, "{bad}");
        }
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_recent_list_kept_before_the_rename_is_read_then_rewritten() {
        let config = unique_dir("recent-legacy");
        let file = config
            .join(regia_core::brand::MAIN_CRATE)
            .join("recent_projects.txt");
        let legacy = config
            .join(regia_core::brand::LEGACY_MAIN_CRATE)
            .join("recent_projects.txt");
        set_recent_file_for_tests(file.clone());
        let project = temp_project("recent-legacy-project", "");
        if file == legacy {
            // Before the rename both names are the same file.
            assert_eq!(legacy_recent_file(&file), None);
            return;
        }
        std::fs::create_dir_all(legacy.parent().expect("parent")).expect("legacy dir");
        std::fs::write(&legacy, format!("{}\n", project.display())).expect("legacy list");
        assert_eq!(legacy_recent_file(&file), Some(legacy.clone()));
        assert_eq!(load_recents(), vec![project.clone()], "the old list is read");
        let other = temp_project("recent-legacy-other", "");
        remember_recent(&other);
        assert_eq!(
            std::fs::read_to_string(&file).expect("new list written"),
            format!("{}\n{}\n", other.display(), project.display()),
            "the old entries carry over to the new file"
        );
        assert!(legacy.is_file(), "the old list is left for older editors");
        assert_eq!(legacy_recent_file(Path::new("/tmp/elsewhere/recent.txt")), None);
        for dir in [config, project, other] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn opening_a_project_drops_the_previous_level_and_its_undo_stack() {
        set_recent_file_for_tests(unique_dir("recent").join("recent.txt"));
        let dir = temp_project("open-fresh", "");
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        app.world_mut().insert_resource(UndoStack::new());
        let mut cmd = crate::command::SpawnEntities::new_entity(
            app.world(),
            regia_core::id::Guid::new_random(),
            "Old",
            regia_scene::prelude::Transform::default(),
        )
        .expect("spawn");
        crate::command::EditorCommand::apply(&mut cmd, app.world_mut());
        app.world_mut().resource_mut::<UndoStack>().push(Box::new(cmd));

        let opened = open_project(app.world_mut(), &dir).expect("open");
        assert!(opened.warning.is_none());
        let world = app.world_mut();
        let names: Vec<String> = world
            .query::<&Name>()
            .iter(world)
            .map(|name| name.as_str().to_string())
            .collect();
        assert!(!names.iter().any(|n| n == "Old"), "{names:?}");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        assert!(world.resource::<level_io::OpenLevel>().path.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spec 101 § 4.1, ADR-5609: opening a project loads its `.kind.ron` declarations, so a tagged
    /// entity's outliner row shows the kind's icon and color, not the "not declared" generic icon.
    #[test]
    fn opening_a_project_loads_its_data_kinds_for_the_outliner() {
        set_recent_file_for_tests(unique_dir("recent-kinds").join("recent.txt"));
        let dir = temp_project("open-kinds", "");
        std::fs::create_dir_all(dir.join("assets/kinds")).expect("kinds dir");
        std::fs::write(
            dir.join("assets/kinds/pickup.kind.ron"),
            r##"(format_version: 1, name: "Pickup", icon: "coin", color: "#30c050", description: "Something to pick up", category: Some("Items"))"##,
        )
        .expect("kind");
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        open_project(app.world_mut(), &dir).expect("open");
        let tagged = app
            .world_mut()
            .spawn(regia_scene::kind::KindTag("Pickup".into()))
            .id();
        let icon = crate::kind_icons::row_icon(app.world(), tagged);
        assert_eq!(icon.kind.as_deref(), Some("Pickup"));
        assert_eq!(icon.glyph, crate::kind_icons::glyph("coin"));
        assert_eq!(icon.color, Some([0x30, 0xc0, 0x50]));
        assert_eq!(icon.category, "Items");
        assert!(
            icon.tooltip.starts_with("kind: Pickup\nSomething to pick up"),
            "{}",
            icon.tooltip
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tree(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, file.as_bytes()).expect("file");
        }
    }

    fn listing(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read").flatten() {
                if entry.path().is_dir() {
                    stack.push(entry.path());
                } else {
                    out.push(
                        entry
                            .path()
                            .strip_prefix(root)
                            .expect("inside")
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
        out.sort();
        out
    }

    /// P-327: File ▸ Duplicate project… copies the source files and leaves out build output,
    /// version control, editor state and caches.
    #[test]
    fn duplicate_copies_sources_and_skips_targets_and_caches() {
        let source = unique_dir("dup-source");
        tree(
            &source,
            &[
                "Regia.toml",
                "assets/maps/main.level.ron",
                "assets/build/kept.txt",
                "src/lib.rs",
                "target/debug/game.so",
                "build/android/app.apk",
                "dist/game.pak",
                ".git/HEAD",
                ".regia/history/x/target.ron",
                ".regia/cache/blob",
                "assets/.regia/stray",
                "tools/helper/target/CACHEDIR.TAG",
                "tools/helper/target/out.o",
                "tools/helper/src/main.rs",
            ],
        );
        let dest = unique_dir("dup-dest");
        let report = duplicate_project(&source, &dest).expect("duplicate");
        assert_eq!(
            listing(&dest),
            vec![
                "Regia.toml",
                "assets/build/kept.txt",
                "assets/maps/main.level.ron",
                "src/lib.rs",
                "tools/helper/src/main.rs",
            ],
            "{report:?}"
        );
        assert_eq!(report.files, 5);
        assert!(report.skipped.contains(&"target/".to_string()), "{report:?}");
        assert!(
            report.skipped.contains(&"tools/helper/target/".to_string()),
            "{report:?}"
        );
        assert!(report.skipped.contains(&".regia/".to_string()), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(dest.join("src/lib.rs")).expect("copied"),
            "src/lib.rs"
        );
        // No staging folder is left beside the copy.
        let parent = dest.parent().expect("parent");
        let name = dest.file_name().and_then(|n| n.to_str()).expect("name");
        assert!(
            !parent
                .join(format!(".{name}.copy-{}", std::process::id()))
                .exists()
        );

        // An existing folder with files, a folder inside the project and a non-project are refused.
        assert_eq!(
            duplicate_project(&source, &dest).expect_err("exists").code,
            "duplicate_dest_exists"
        );
        assert_eq!(
            duplicate_project(&source, &source.join("assets/copy"))
                .expect_err("inside")
                .code,
            "duplicate_dest_inside"
        );
        assert_eq!(
            duplicate_project(&source.join("assets"), &unique_dir("dup-other"))
                .expect_err("not a project")
                .code,
            "not_a_project"
        );
        // An empty folder is fine.
        let empty = unique_dir("dup-empty");
        std::fs::create_dir_all(&empty).expect("empty");
        assert_eq!(duplicate_project(&source, &empty).expect("into empty").files, 5);
        for dir in [&source, &dest, &empty] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn validate_new_project_checks_name_and_folder() {
        let parent = unique_dir("validate");
        std::fs::create_dir_all(&parent).expect("parent");
        let parent_text = parent.display().to_string();
        assert_eq!(
            validate_new_project("My Game", &parent_text),
            Ok(parent.join("my_game"))
        );
        assert!(validate_new_project("", &parent_text).is_err());
        assert!(validate_new_project("   ", &parent_text).is_err());
        assert!(validate_new_project("9lives", &parent_text).is_err());
        assert!(validate_new_project("fn", &parent_text).is_err());
        let missing = parent.join("absent").display().to_string();
        let err = validate_new_project("My Game", &missing).expect_err("missing folder");
        assert!(err.contains(&missing), "{err}");
        // An empty folder of that name is reused; one holding files is refused.
        std::fs::create_dir_all(parent.join("my_game")).expect("empty project dir");
        assert!(validate_new_project("My Game", &parent_text).is_ok());
        std::fs::write(parent.join("my_game/keep.txt"), "x").expect("file");
        let err = validate_new_project("My Game", &parent_text).expect_err("taken");
        assert!(err.contains("my_game"), "{err}");
        let _ = std::fs::remove_dir_all(&parent);
    }
}
