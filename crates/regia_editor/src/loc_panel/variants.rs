// SPDX-License-Identifier: MPL-2.0
//! Localized asset variants in the Localization panel (ADR-13389, spec 36 § 6): the per-locale
//! replacements of non-text assets the runtime resolves at `assets/localized/<L>/<rel>`
//! ([`regia_asset::localized`]).
//!
//! - **Scan** ([`scan_variants`]): walks `assets/localized/` only (never the whole project) and lists
//!   each base asset that has a variant, which target locales have one and which lack one, plus
//!   per-locale coverage. It runs on demand (the panel's Scan button, `editor.loc_variants`, and
//!   after a create), not per frame.
//! - **Create** ([`create_variant`]): copies the base to the convention path with a fresh `.meta`
//!   sidecar (same importer and settings, a new id), as one undo step whose undo removes the copy.
//! - **Move/rename**: `regia_asset::project_ops::move_asset` carries the variants along, so every
//!   content-browser and agent move (and its undo) keeps them with their base.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_asset::localized::{LOCALIZED_DIR, localized_of};
use regia_ecs::prelude::*;

use super::model::err;
use super::{LocPanel, with_panel};
use crate::data_panels::PanelError;

/// One base asset that has at least one localized variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantRow {
    /// The base's `assets/`-relative path (`ui/sign.png`).
    pub base: String,
    /// Whether the base itself is on disk (a variant without a base still resolves at runtime).
    pub base_exists: bool,
    /// Locales with a variant, sorted.
    pub present: Vec<String>,
    /// Target locales without one, sorted.
    pub missing: Vec<String>,
}

/// Per-locale variant coverage: how many of the scanned bases have a variant in the locale.
#[derive(Clone, Debug, PartialEq)]
pub struct VariantCoverage {
    /// The locale tag.
    pub locale: String,
    /// Bases with a variant in this locale.
    pub variants: usize,
    /// Bases scanned (rows of the report).
    pub bases: usize,
    /// `variants / bases` in percent (100 with no bases).
    pub percent: f64,
}

/// What [`scan_variants`] found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VariantReport {
    /// The project's source locale (it needs no variants).
    pub source: String,
    /// The locales a base can lack a variant in: the project's target locales plus any locale folder
    /// under `assets/localized/`, sorted.
    pub locales: Vec<String>,
    /// One row per base, sorted by path.
    pub rows: Vec<VariantRow>,
    /// One entry per locale of [`VariantReport::locales`].
    pub coverage: Vec<VariantCoverage>,
}

/// What [`create_variant`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantCreated {
    /// The variant's project-relative path (`assets/localized/fr/ui/sign.png`).
    pub variant: String,
    /// The base's project-relative path.
    pub base: String,
    /// The locale.
    pub locale: String,
    /// Whether a `.meta` sidecar was written next to the copy.
    pub meta: bool,
}

/// The `assets/`-relative form of an editor-style path (`assets/` prefix optional, `/` separators).
fn assets_rel(path: &str) -> Result<String, PanelError> {
    regia_asset::project_ops::asset_project_path(path)
        .map(|p| p.strip_prefix("assets/").unwrap_or(&p).to_owned())
        .map_err(|e| err("bad_path", e.to_string()))
}

/// Every file under `dir` (hidden entries, `.meta` sidecars and symlinks skipped), as `/` paths
/// relative to `dir`.
fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, prefix)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if kind.is_dir() {
                stack.push((entry.path(), rel));
            } else if kind.is_file() && !name.ends_with(".meta") {
                out.push(rel);
            }
        }
    }
    out
}

/// Builds the report for the project at `root` with source locale `source` and target locales
/// `targets` (the source is dropped from them). Only `assets/localized/` is read.
#[must_use]
pub fn build_report(root: &Path, source: &str, targets: &[String]) -> VariantReport {
    let _span = tracing::info_span!(target: "regia_editor", "loc_variants_scan").entered();
    let dir = root.join("assets").join(LOCALIZED_DIR);
    let mut locales: BTreeSet<String> = targets
        .iter()
        .filter(|t| *t != source && !t.is_empty())
        .cloned()
        .collect();
    let mut by_base: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for rel in files_under(&dir) {
        let full = format!("{LOCALIZED_DIR}/{rel}");
        let Some((locale, base)) = localized_of(&full) else {
            continue;
        };
        locales.insert(locale.to_owned());
        by_base
            .entry(base.to_owned())
            .or_default()
            .insert(locale.to_owned());
    }
    let locales: Vec<String> = locales.into_iter().collect();
    let rows: Vec<VariantRow> = by_base
        .into_iter()
        .map(|(base, present)| VariantRow {
            base_exists: root.join("assets").join(&base).is_file(),
            missing: locales
                .iter()
                .filter(|l| !present.contains(*l))
                .cloned()
                .collect(),
            present: present.into_iter().collect(),
            base,
        })
        .collect();
    let coverage = locales
        .iter()
        .map(|locale| {
            let variants = rows.iter().filter(|r| r.present.contains(locale)).count();
            let bases = rows.len();
            let percent = if bases == 0 {
                100.0
            } else {
                variants as f64 * 100.0 / bases as f64
            };
            VariantCoverage {
                locale: locale.clone(),
                variants,
                bases,
                percent,
            }
        })
        .collect();
    VariantReport {
        source: source.to_owned(),
        locales,
        rows,
        coverage,
    }
}

/// Scans the open project's variants ([`build_report`]) and keeps the report on the panel.
///
/// # Errors
///
/// `loc_panel_no_project`, and the localization read's codes (`loc_panel_bad_config`,
/// `loc_panel_io_failed`).
pub fn scan_variants(world: &mut World) -> Result<VariantReport, PanelError> {
    with_panel(world, |panel, root| {
        let project = panel
            .project
            .as_ref()
            .ok_or_else(|| err("io_failed", "the localization files were not read"))?;
        let report = build_report(root, &project.source, &project.tags());
        panel.variants = Some(report.clone());
        Ok(report)
    })
}

/// The project's locales that can take a variant (every locale but the source), sorted.
///
/// # Errors
///
/// `loc_panel_no_project` and the localization read's codes.
pub fn variant_locales(world: &mut World) -> Result<Vec<String>, PanelError> {
    with_panel(world, |panel, _| {
        let project = panel
            .project
            .as_ref()
            .ok_or_else(|| err("io_failed", "the localization files were not read"))?;
        Ok(project
            .tags()
            .into_iter()
            .filter(|t| *t != project.source)
            .collect())
    })
}

/// Makes the `locale` variant of the asset at `path` (editor-style, under `assets/`): a copy of the
/// file at `assets/localized/<locale>/<rel>` (the path the runtime resolves), plus a `.meta`
/// sidecar with the base's importer and settings and a new id when the base has one. One undo
/// step; its undo removes the copy and the sidecar.
///
/// # Errors
///
/// `loc_panel_no_project`, `loc_panel_bad_path` (outside `assets/`, or already a variant),
/// `loc_panel_bad_locale` (not one of the project's target locales), `loc_panel_not_found` (the
/// base is not a file), `loc_panel_variant_exists`, `loc_panel_io_failed`.
pub fn create_variant(world: &mut World, path: &str, locale: &str) -> Result<VariantCreated, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "loc_variant_create").entered();
    let rel = assets_rel(path)?;
    if localized_of(&rel).is_some() || rel == LOCALIZED_DIR {
        return Err(err(
            "bad_path",
            format!("assets/{rel} is already a localized variant; make variants of its base"),
        ));
    }
    let locales = variant_locales(world)?;
    if !locales.iter().any(|l| l == locale) {
        return Err(err(
            "bad_locale",
            format!(
                "`{locale}` is not a target locale of the project (target locales: {})",
                if locales.is_empty() {
                    "none".to_owned()
                } else {
                    locales.join(", ")
                }
            ),
        ));
    }
    let root =
        crate::mesh_source::project_root(world).ok_or_else(|| err("no_project", "no project is open"))?;
    // Both ends are confined to the project, symlinked folders included.
    let confine = |rel: &str| {
        regia_agent::req_path::project_path_in(&root, "path", &format!("assets/{rel}"))
            .map_err(|e| err("bad_path", e.message))
    };
    let base_full = confine(&rel)?;
    if !base_full.is_file() {
        return Err(err("not_found", format!("assets/{rel} is not a file")));
    }
    let variant_rel = format!("{LOCALIZED_DIR}/{locale}/{rel}");
    let variant_full = confine(&variant_rel)?;
    let variant_meta = regia_asset::meta_path_for(&variant_full);
    if variant_full.symlink_metadata().is_ok() || variant_meta.symlink_metadata().is_ok() {
        return Err(err(
            "variant_exists",
            format!("assets/{variant_rel} already exists"),
        ));
    }
    let bytes = regia_agent::confined_fs::read(&base_full)
        .map_err(|e| err("io_failed", format!("assets/{rel}: {e}")))?;
    let base_meta = confine(&format!("{rel}.meta"))?;
    let meta = fresh_meta(&base_meta)?;
    let mut step = VariantCreate {
        path: variant_full,
        bytes,
        meta,
        label: format!("Make {locale} variant of assets/{rel}"),
        created_dirs: Vec::new(),
    };
    step.write().map_err(|e| err("io_failed", e))?;
    let has_meta = step.meta.is_some();
    {
        let mut stack = world.get_resource_or_insert_with(crate::command::UndoStack::new);
        stack.push(Box::new(step));
        // A created variant is a discrete edit: the next one is its own step.
        stack.seal();
    }
    crate::content_index::invalidate(world);
    let report = scan_variants(world);
    if let Err(e) = report {
        tracing::warn!(target: "regia_editor", "variant rescan: {}", e.message);
    }
    Ok(VariantCreated {
        variant: format!("assets/{variant_rel}"),
        base: format!("assets/{rel}"),
        locale: locale.to_owned(),
        meta: has_meta,
    })
}

/// The sidecar bytes of a new variant: the base's importer and settings under a new id (sub-assets
/// are left for the import to list). `None` when the base has no sidecar.
fn fresh_meta(base_meta: &Path) -> Result<Option<Vec<u8>>, PanelError> {
    let bytes = match regia_agent::confined_fs::read(base_meta) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(err("io_failed", format!("{}: {e}", base_meta.display()))),
    };
    let mut meta = regia_asset::MetaSidecar::from_ron(&bytes)
        .map_err(|e| err("io_failed", format!("{}: {e}", base_meta.display())))?;
    meta.id = regia_asset::AssetId::new_random();
    meta.sub_assets.clear();
    let text = meta
        .to_ron_string()
        .map_err(|e| err("io_failed", format!("{}: {e}", base_meta.display())))?;
    Ok(Some(text.into_bytes()))
}

/// The undo entry of a created variant: the copy's bytes and its sidecar's.
struct VariantCreate {
    path: PathBuf,
    bytes: Vec<u8>,
    meta: Option<Vec<u8>>,
    label: String,
    /// Folders the write created, deepest first (removed again on undo when empty).
    created_dirs: Vec<PathBuf>,
}

impl VariantCreate {
    /// Writes the sidecar, then the copy (so the asset watcher never sees a copy without one).
    fn write(&mut self) -> Result<(), String> {
        self.created_dirs.clear();
        // Before the sidecar, so a refusal leaves neither file behind.
        crate::atomic_write::guard_direct_write(&self.path)?;
        let mut probe = self.path.parent();
        while let Some(dir) = probe {
            if dir.symlink_metadata().is_ok() {
                break;
            }
            self.created_dirs.push(dir.to_path_buf());
            probe = dir.parent();
        }
        if let Some(meta) = &self.meta {
            crate::atomic_write::write_atomic(&regia_asset::meta_path_for(&self.path), meta)?;
        }
        crate::atomic_write::write_atomic(&self.path, &self.bytes).inspect_err(|_| self.remove())
    }

    /// Removes the copy, its sidecar and the folders the write created.
    fn remove(&self) {
        // The copy and its `.meta` stay together when someone else locks the copy.
        if let Err(e) = crate::atomic_write::guard_remove(&self.path) {
            tracing::error!(target: "regia_editor", "undo variant: {e}");
            return;
        }
        for path in [self.path.clone(), regia_asset::meta_path_for(&self.path)] {
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::error!(target: "regia_editor", path = %path.display(), "undo variant: {e}");
            }
        }
        for dir in &self.created_dirs {
            // Only an empty folder goes; anything put there since stays.
            let _ = std::fs::remove_dir(dir);
        }
    }
}

impl crate::command::EditorCommand for VariantCreate {
    fn apply(&mut self, world: &mut World) {
        if let Err(e) = self.write() {
            tracing::error!(target: "regia_editor", path = %self.path.display(), "redo variant: {e}");
        }
        crate::content_index::invalidate(world);
        refresh_report(world);
    }

    fn revert(&mut self, world: &mut World) {
        self.remove();
        crate::content_index::invalidate(world);
        refresh_report(world);
    }

    fn merge(&mut self, _next: &dyn crate::command::EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (Vec::new(), vec![self.path.to_string_lossy().into_owned()])
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

/// Rescans the variants when the panel shows a report (after an undo or redo changed the files).
fn refresh_report(world: &mut World) {
    if world
        .get_resource::<LocPanel>()
        .is_some_and(|p| p.variants.is_some())
        && let Err(e) = scan_variants(world)
    {
        tracing::warn!(target: "regia_editor", "variant rescan: {}", e.message);
    }
}

/// The content browser's **Localized variants** submenu for the file at `rel` (editor-style,
/// under `assets/`): each target locale, whether it has a variant, and a button that makes a
/// missing one ([`create_variant`]). Nothing is shown for a path that is itself under
/// `assets/localized/`. The submenu body runs only while it is open: a project read (cached on
/// the panel) and one file check per locale. Returns a status line for the browser's toast.
pub fn content_menu_items(ui: &mut egui::Ui, world: &mut World, rel: &str) -> Option<String> {
    let rel = rel.strip_prefix("assets/").unwrap_or(rel);
    if rel == LOCALIZED_DIR || rel.starts_with(&format!("{LOCALIZED_DIR}/")) {
        return None;
    }
    let mut toast = None;
    ui.menu_button(tr!("ed-loc-panel-variants-menu", "Localized variants"), |ui| {
        let _span = tracing::info_span!(target: "regia_editor", "loc_variants_menu").entered();
        let locales = match variant_locales(world) {
            Ok(locales) => locales,
            Err(e) => {
                ui.label(e.message);
                return;
            }
        };
        if locales.is_empty() {
            ui.label(tr!(
                "ed-loc-panel-variants-menu-no-locales",
                "The project has no target locales; add one in the Localization panel."
            ));
            return;
        }
        let Some(root) = crate::mesh_source::project_root(world) else {
            return;
        };
        for locale in &locales {
            let variant = root.join("assets").join(LOCALIZED_DIR).join(locale).join(rel);
            if variant.symlink_metadata().is_ok() {
                ui.label(tr!(
                    "ed-loc-panel-variants-menu-has",
                    "{ $locale }: has a variant",
                    locale = locale
                ));
                continue;
            }
            if ui
                .button(tr!(
                    "ed-loc-panel-variants-menu-make",
                    "Make { $locale } variant",
                    locale = locale
                ))
                .on_hover_text(tr!(
                    "ed-loc-panel-variants-menu-make-hint",
                    "Copy this asset to the path the runtime loads for this locale"
                ))
                .clicked()
                && crate::asset_package::first_click_in_frame(world, ui.ctx().cumulative_frame_nr())
            {
                toast = Some(match create_variant(world, &format!("assets/{rel}"), locale) {
                    Ok(made) => tr!(
                        "ed-loc-panel-variants-menu-made",
                        "Made { $path }",
                        path = made.variant
                    ),
                    Err(e) => e.message,
                });
                ui.close();
            }
        }
    });
    toast
}
