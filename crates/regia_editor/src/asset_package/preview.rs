// SPDX-License-Identifier: MPL-2.0
//! The package import and export windows: every packaged file in a folder tree with an include box,
//! next to the project path it lands at; a file whose path or asset id the project already has is
//! marked and takes overwrite, skip or rename (ADR-15234, `book/agents/asset-packages.md`).
//!
//! Reading a package and scanning the project for clashes or references runs on a worker thread;
//! the window shows a waiting line until the plan arrives. The row list is virtualized, so a frame
//! draws only the visible rows. Choices are view state until **Import** or **Export** queues the
//! request that [`super::run_pending`] runs as a background job (a file operation, not an undoable
//! document edit).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::{ClashChoice, ImportOptions, ImportPlan, PackageError, PackageRequest, PendingPackageRequest};
use crate::engine::ecs::prelude::*;

/// A plan a worker thread computes; the window polls it each frame.
type Slot<T> = Arc<Mutex<Option<Result<T, PackageError>>>>;

enum Planned<T> {
    Waiting(Slot<T>),
    Ready(T),
    Failed(PackageError),
}

impl<T: Send + 'static> Planned<T> {
    fn start(work: impl FnOnce() -> Result<T, PackageError> + Send + 'static) -> Self {
        let slot: Slot<T> = Arc::new(Mutex::new(None));
        let out = Arc::clone(&slot);
        let spawned = std::thread::Builder::new()
            .name("regia-asset-package-plan".into())
            .spawn(move || {
                let result = work();
                if let Ok(mut guard) = out.lock() {
                    *guard = Some(result);
                }
            });
        match spawned {
            Ok(_) => Self::Waiting(slot),
            Err(e) => Self::Failed(PackageError::new(
                "pkg_io",
                format!("cannot start reading the package: {e}"),
            )),
        }
    }

    /// Moves a finished worker result in; returns `true` when it just arrived.
    fn poll(&mut self) -> bool {
        let Self::Waiting(slot) = self else {
            return false;
        };
        let taken = slot.lock().ok().and_then(|mut guard| guard.take());
        match taken {
            Some(Ok(value)) => *self = Self::Ready(value),
            Some(Err(err)) => *self = Self::Failed(err),
            None => return false,
        }
        true
    }
}

/// One line of the file tree: a folder heading or a packaged file (index into the plan's rows).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeLine {
    Folder { name: String, depth: usize },
    File { row: usize, name: String, depth: usize },
}

/// The tree lines of sorted-or-not `paths`: each file under headings for the folders it adds
/// below the previous file's folders.
fn tree_lines<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<TreeLine> {
    let mut sorted: Vec<(usize, &str)> = paths.into_iter().enumerate().collect();
    sorted.sort_by(|a, b| a.1.cmp(b.1));
    let mut lines = Vec::with_capacity(sorted.len());
    let mut open: Vec<&str> = Vec::new();
    for (row, path) in sorted {
        let mut parts: Vec<&str> = path.split('/').collect();
        let name = parts.pop().unwrap_or(path);
        let common = open.iter().zip(&parts).take_while(|(a, b)| a == b).count();
        open.truncate(common);
        for (depth, folder) in parts.iter().enumerate().skip(common) {
            lines.push(TreeLine::Folder {
                name: (*folder).to_string(),
                depth,
            });
            open.push(folder);
        }
        lines.push(TreeLine::File {
            row,
            name: name.to_string(),
            depth: parts.len(),
        });
    }
    lines
}

struct ImportWindow {
    package: PathBuf,
    plan: Planned<ImportPlan>,
    lines: Vec<TreeLine>,
    include: Vec<bool>,
    choices: Vec<ClashChoice>,
}

struct ExportWindow {
    roots: Vec<String>,
    plan: Planned<Vec<String>>,
    lines: Vec<TreeLine>,
    include: Vec<bool>,
}

/// The open package windows (view state; not on the undo stack).
#[derive(Resource, Default)]
pub struct PackageWindows {
    import: Option<ImportWindow>,
    export: Option<ExportWindow>,
}

impl PackageWindows {
    /// Whether the import window is open.
    #[must_use]
    pub fn import_open(&self) -> bool {
        self.import.is_some()
    }

    /// Whether the export window is open.
    #[must_use]
    pub fn export_open(&self) -> bool {
        self.export.is_some()
    }
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
}

/// Opens the import window for the package folder or archive `package` and starts reading it.
pub fn open_import_window(world: &mut World, package: PathBuf) {
    let Some(root) = project_root(world) else {
        return;
    };
    let from = package.clone();
    let plan = Planned::start(move || super::plan_import(&root, &from));
    world.get_resource_or_insert_with(PackageWindows::default).import = Some(ImportWindow {
        package,
        plan,
        lines: Vec::new(),
        include: Vec::new(),
        choices: Vec::new(),
    });
}

/// Opens the export window for `roots` and starts collecting their dependencies.
pub fn open_export_window(world: &mut World, roots: Vec<String>) {
    let Some(root) = project_root(world) else {
        return;
    };
    let mut unique: Vec<String> = Vec::with_capacity(roots.len());
    for rel in roots {
        if !unique.contains(&rel) {
            unique.push(rel);
        }
    }
    let picked = unique.clone();
    let plan = Planned::start(move || super::export_plan(&root, &picked));
    world.get_resource_or_insert_with(PackageWindows::default).export = Some(ExportWindow {
        roots: unique,
        plan,
        lines: Vec::new(),
        include: Vec::new(),
    });
}

/// The import options the window's boxes and choices stand for.
fn import_options(plan: &ImportPlan, include: &[bool], choices: &[ClashChoice]) -> ImportOptions {
    let mut options = ImportOptions::default();
    for (at, row) in plan.rows.iter().enumerate() {
        if !include.get(at).copied().unwrap_or(true) {
            options.exclude.insert(row.path.clone());
        } else if !row.clashes.is_empty() {
            options.choices.insert(
                row.path.clone(),
                choices.get(at).copied().unwrap_or(ClashChoice::Skip),
            );
        }
    }
    options
}

/// Draws the open package windows (call once per frame from the Content Browser).
pub fn show_windows(ctx: &egui::Context, world: &mut World) {
    let Some(mut windows) = world.remove_resource::<PackageWindows>() else {
        return;
    };
    if windows.import.is_some() || windows.export.is_some() {
        let _span = tracing::debug_span!(target: "regia_editor", "asset_package_windows").entered();
        if let Some(window) = windows.import.as_mut()
            && !show_import(ctx, world, window)
        {
            windows.import = None;
        }
        if let Some(window) = windows.export.as_mut()
            && !show_export(ctx, world, window)
        {
            windows.export = None;
        }
    }
    world.insert_resource(windows);
}

fn row_height(ui: &egui::Ui) -> f32 {
    ui.spacing().interact_size.y
}

fn indent(ui: &mut egui::Ui, depth: usize) {
    ui.add_space(ui.spacing().indent * depth as f32);
}

/// Draws the import window; returns `false` when it closes.
fn show_import(ctx: &egui::Context, world: &mut World, window: &mut ImportWindow) -> bool {
    if window.plan.poll()
        && let Planned::Ready(plan) = &window.plan
    {
        window.lines = tree_lines(plan.rows.iter().map(|row| row.path.as_str()));
        window.include = plan.rows.iter().map(|row| !row.damaged).collect();
        window.choices = vec![ClashChoice::Skip; plan.rows.len()];
    }
    let tokens = crate::theme::ui_tokens(ctx);
    let mut open = true;
    let mut keep = true;
    egui::Window::new(tr!("ed-asset-package-import-window-title", "Import package"))
        .id(egui::Id::new("regia-asset-package-import"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(560.0)
        .show(ctx, |ui| {
            ui.label(egui::RichText::new(window.package.display().to_string()).weak());
            match &window.plan {
                Planned::Waiting(_) => {
                    let reading = tr!(
                        "ed-asset-package-reading-the-package",
                        "Reading the package and checking the project for clashes…"
                    );
                    crate::brand_motion::working(ui, "asset_package_import_plan", Some(&*reading));
                    // The plan worker does not wake the UI; repaint until it finishes.
                    ctx.request_repaint();
                }
                Planned::Failed(err) => {
                    ui.colored_label(tokens.accents.error_text, err.message.as_str());
                }
                Planned::Ready(plan) => {
                    let clashes = plan.rows.iter().filter(|row| !row.clashes.is_empty()).count();
                    let included = window.include.iter().filter(|on| **on).count();
                    ui.label(tr!(
                        "ed-asset-package-import-counts",
                        "{ $files } files, { $included } included, { $clashes } clash with the project",
                        files = plan.rows.len(),
                        included = included,
                        clashes = clashes
                    ));
                    ui.separator();
                    let height = row_height(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("regia-asset-package-import-rows")
                        .max_height(height * 18.0)
                        .auto_shrink([false, true])
                        .show_rows(ui, height, window.lines.len(), |ui, range| {
                            for line in &window.lines[range] {
                                ui.horizontal(|ui| match line {
                                    TreeLine::Folder { name, depth } => {
                                        indent(ui, *depth);
                                        ui.label(egui::RichText::new(format!("{name}/")).strong());
                                    }
                                    TreeLine::File { row, name, depth } => {
                                        let Some(entry) = plan.rows.get(*row) else {
                                            return;
                                        };
                                        indent(ui, *depth);
                                        if let Some(on) = window.include.get_mut(*row) {
                                            ui.checkbox(on, name.as_str()).on_hover_text(tr!(
                                                "ed-asset-package-include-hover",
                                                "Include this file; lands at { $dest }",
                                                dest = entry.path.as_str()
                                            ));
                                        }
                                        ui.label(egui::RichText::new(format!("→ {}", entry.path)).weak());
                                        if entry.damaged {
                                            ui.colored_label(
                                                tokens.accents.error_text,
                                                tr!("ed-asset-package-damaged", "damaged"),
                                            );
                                        }
                                        for clash in &entry.clashes {
                                            let text = match clash.existing.as_deref() {
                                                Some(owner) => tr!(
                                                    "ed-asset-package-id-clash",
                                                    "id used by { $owner }",
                                                    owner = owner
                                                ),
                                                None => tr!("ed-asset-package-path-clash", "path exists"),
                                            };
                                            ui.colored_label(tokens.accents.unsaved, text);
                                        }
                                        if !entry.clashes.is_empty()
                                            && window.include.get(*row).copied().unwrap_or(false)
                                            && let Some(choice) = window.choices.get_mut(*row)
                                        {
                                            choice_radios(ui, choice);
                                        }
                                    }
                                });
                            }
                        });
                    ui.separator();
                }
            }
            ui.horizontal(|ui| {
                let ready = matches!(window.plan, Planned::Ready(_));
                if ui
                    .add_enabled(
                        ready && window.include.iter().any(|on| *on),
                        egui::Button::new(tr!("ed-asset-package-import-confirm", "Import")),
                    )
                    .clicked()
                    && super::first_click_in_frame(world, ctx.cumulative_frame_nr())
                    && let Planned::Ready(plan) = &window.plan
                {
                    let options = import_options(plan, &window.include, &window.choices);
                    world.insert_resource(PendingPackageRequest(Some(PackageRequest::ImportWith(
                        window.package.clone(),
                        options,
                    ))));
                    keep = false;
                }
                if ui.button(tr!("ed-asset-package-cancel", "Cancel")).clicked() {
                    keep = false;
                }
            });
        });
    open && keep
}

/// The overwrite, skip and rename choice of one clashing file.
fn choice_radios(ui: &mut egui::Ui, choice: &mut ClashChoice) {
    for option in ClashChoice::ALL {
        let label = match option {
            ClashChoice::Overwrite => tr!("ed-asset-package-choice-overwrite", "Overwrite"),
            ClashChoice::Skip => tr!("ed-asset-package-choice-skip", "Skip"),
            ClashChoice::Rename => tr!("ed-asset-package-choice-rename", "Rename"),
        };
        ui.radio_value(choice, option, label);
    }
}

/// Draws the export window; returns `false` when it closes.
fn show_export(ctx: &egui::Context, world: &mut World, window: &mut ExportWindow) -> bool {
    if window.plan.poll()
        && let Planned::Ready(files) = &window.plan
    {
        window.lines = tree_lines(files.iter().map(String::as_str));
        window.include = vec![true; files.len()];
    }
    let tokens = crate::theme::ui_tokens(ctx);
    let mut open = true;
    let mut keep = true;
    egui::Window::new(tr!("ed-asset-package-export-window-title", "Export package"))
        .id(egui::Id::new("regia-asset-package-export"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(520.0)
        .show(ctx, |ui| {
            match &window.plan {
                Planned::Waiting(_) => {
                    let collecting = tr!(
                        "ed-asset-package-collecting-dependencies",
                        "Collecting the assets the selection uses…"
                    );
                    crate::brand_motion::working(ui, "asset_package_export_plan", Some(&*collecting));
                    // The plan worker does not wake the UI; repaint until it finishes.
                    ctx.request_repaint();
                }
                Planned::Failed(err) => {
                    ui.colored_label(tokens.accents.error_text, err.message.as_str());
                }
                Planned::Ready(files) => {
                    let included = window.include.iter().filter(|on| **on).count();
                    ui.label(tr!(
                        "ed-asset-package-export-counts",
                        "{ $files } files, { $included } included",
                        files = files.len(),
                        included = included
                    ));
                    ui.separator();
                    let height = row_height(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("regia-asset-package-export-rows")
                        .max_height(height * 18.0)
                        .auto_shrink([false, true])
                        .show_rows(ui, height, window.lines.len(), |ui, range| {
                            for line in &window.lines[range] {
                                ui.horizontal(|ui| match line {
                                    TreeLine::Folder { name, depth } => {
                                        indent(ui, *depth);
                                        ui.label(egui::RichText::new(format!("{name}/")).strong());
                                    }
                                    TreeLine::File { row, name, depth } => {
                                        indent(ui, *depth);
                                        let picked =
                                            files.get(*row).is_some_and(|rel| window.roots.contains(rel));
                                        if let Some(on) = window.include.get_mut(*row) {
                                            ui.checkbox(on, name.as_str());
                                        }
                                        if picked {
                                            ui.label(
                                                egui::RichText::new(tr!("ed-asset-package-picked", "picked"))
                                                    .weak(),
                                            );
                                        }
                                    }
                                });
                            }
                        });
                    ui.separator();
                }
            }
            ui.horizontal(|ui| {
                let exclude: Option<BTreeSet<String>> = match &window.plan {
                    Planned::Ready(files) => Some(
                        files
                            .iter()
                            .zip(&window.include)
                            .filter(|(_, on)| !**on)
                            .map(|(rel, _)| rel.clone())
                            .collect(),
                    ),
                    _ => None,
                };
                let any_root = match &window.plan {
                    Planned::Ready(files) => files
                        .iter()
                        .zip(&window.include)
                        .any(|(rel, on)| *on && window.roots.contains(rel)),
                    _ => false,
                };
                let folder = ui
                    .add_enabled(
                        any_root,
                        egui::Button::new(tr!("ed-asset-package-export-to-folder", "Export to folder…")),
                    )
                    .on_hover_text(tr!(
                        "ed-asset-package-export-to-folder-hover",
                        "Write the included files and their .meta files into a new or empty folder"
                    ))
                    .clicked();
                let archive = ui
                    .add_enabled(
                        any_root,
                        egui::Button::new(tr!("ed-asset-package-export-to-archive", "Export to archive…")),
                    )
                    .on_hover_text(tr!(
                        "ed-asset-package-export-to-archive-hover",
                        "Write the included files and their .meta files into one .fpak archive file"
                    ))
                    .clicked();
                if (folder || archive)
                    && super::first_click_in_frame(world, ctx.cumulative_frame_nr())
                    && let Some(exclude) = exclude
                {
                    let dest = if archive {
                        crate::file_dialog::FileDialog::new()
                            .set_title(tr!("ed-asset-package-save-archive", "Save package archive"))
                            .set_file_name("package.fpak")
                            .add_filter(
                                tr!("ed-asset-package-archive-filter", "Package archive"),
                                &[regia_asset_pipeline::asset_package::ASSET_PACKAGE_ARCHIVE_EXT],
                            )
                            .save_file()
                    } else {
                        crate::file_dialog::FileDialog::new()
                            .set_title(tr!("ed-asset-package-export-into", "Export package into"))
                            .pick_folder()
                    };
                    if let Some(dest) = dest {
                        world.insert_resource(PendingPackageRequest(Some(PackageRequest::ExportWith(
                            window.roots.clone(),
                            dest,
                            exclude,
                        ))));
                        keep = false;
                    }
                }
                if ui.button(tr!("ed-asset-package-cancel", "Cancel")).clicked() {
                    keep = false;
                }
            });
        });
    open && keep
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn tree_lines_put_each_file_under_its_folders_once() {
        let lines = tree_lines([
            "assets/b/x.png",
            "assets/a.ron",
            "assets/b/c/y.ron",
            "assets/b/z.png",
        ]);
        let shown: Vec<String> = lines
            .iter()
            .map(|line| match line {
                TreeLine::Folder { name, depth } => format!("{depth}:{name}/"),
                TreeLine::File { row, name, depth } => format!("{depth}:{name}#{row}"),
            })
            .collect();
        assert_eq!(
            shown,
            [
                "0:assets/",
                "1:a.ron#1",
                "1:b/",
                "2:c/",
                "3:y.ron#2",
                "2:x.png#0",
                "2:z.png#3",
            ]
        );
    }

    #[test]
    fn window_choices_become_import_options() {
        let row = |path: &str, clash: bool| super::super::PlanRow {
            path: path.to_string(),
            id: None,
            bytes: 1,
            clashes: if clash {
                vec![super::super::Clash {
                    path: path.to_string(),
                    kind: "path",
                    existing: None,
                }]
            } else {
                Vec::new()
            },
            damaged: false,
        };
        let plan = ImportPlan {
            archive: false,
            roots: Vec::new(),
            rows: vec![
                row("assets/a.png", false),
                row("assets/b.png", true),
                row("assets/c.png", true),
            ],
        };
        let options = import_options(
            &plan,
            &[true, true, false],
            &[ClashChoice::Skip, ClashChoice::Rename, ClashChoice::Overwrite],
        );
        assert_eq!(options.exclude, BTreeSet::from(["assets/c.png".to_string()]));
        assert_eq!(
            options.choices,
            BTreeMap::from([("assets/b.png".to_string(), ClashChoice::Rename)])
        );
        assert_eq!(options.on_clash, None);
    }
}
