// SPDX-License-Identifier: MPL-2.0
//! Optional CJK and Indic script font pack controls in the Localization panel and
//! `editor.script_fonts` agent surface (ADR-15348).

use std::path::{Path, PathBuf};

use regia::ui::script_pack::{
    SCRIPT_PACK_ID, SCRIPT_PACK_MANIFEST_FILE, ScriptPackInstallReport, ScriptPackStatus,
    default_install_dir, inspect_pack_dir, install_pack, load_pack_into_text_system, missing_pack_message,
    required_families_for_locale, uninstall_pack,
};
use regia::ui::text::TextSystem;
use regia_agent::protocol::RpcError;
use regia_agent::schema::ParamSchema;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::model::err;
use super::{Action, LocPanel};
use crate::data_panels::PanelError;

/// Environment variable overriding the source directory of the optional script font pack.
pub const SCRIPT_PACK_SOURCE_ENV: &str = "REGIA_SCRIPT_FONT_PACK_SOURCE";

const HINT: &str = "see book/agents/script-font-coverage.md";

/// Parameter schema for `editor.script_fonts`.
pub const SCRIPT_FONTS_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "action",
        kind: "\"status\" | \"install\" | \"uninstall\"",
        required: false,
        description: "Action to perform (default: \"status\").",
    },
    ParamSchema {
        name: "locale",
        kind: "string",
        required: false,
        description: "Optional BCP 47 locale tag to check required pack fonts against.",
    },
    ParamSchema {
        name: "source_dir",
        kind: "string",
        required: false,
        description: "Optional source directory containing pack.ron for \"install\" (defaults to the engine's font-packs/script-coverage).",
    },
    ParamSchema {
        name: "install_dir",
        kind: "string",
        required: false,
        description: "Optional target installation directory (defaults to REGIA_SCRIPT_FONT_PACK_DIR or the user data directory).",
    },
];

/// Locates the bundled-on-disk optional script font pack source directory (`font-packs/script-coverage`).
#[must_use]
pub fn find_pack_source_dir() -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os(SCRIPT_PACK_SOURCE_ENV)
        && !env_dir.is_empty()
    {
        let p = PathBuf::from(env_dir);
        if p.join(SCRIPT_PACK_MANIFEST_FILE).is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cursor {
                let candidate = dir.join("font-packs").join(SCRIPT_PACK_ID);
                if candidate.join(SCRIPT_PACK_MANIFEST_FILE).is_file() {
                    return Some(candidate);
                }
                cursor = dir.parent();
            } else {
                break;
            }
        }
    }
    // Read at run time, not with `env!`: rustc does not remap that value, so a shipped editor would
    // carry the build machine's path (ADR-10354). Cargo sets it for `cargo run` and `cargo test`,
    // which covers a target directory outside the workspace.
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
    let candidate = manifest
        .parent()?
        .parent()?
        .join("font-packs")
        .join(SCRIPT_PACK_ID);
    candidate
        .join(SCRIPT_PACK_MANIFEST_FILE)
        .is_file()
        .then_some(candidate)
}

/// Resolves the target install directory from an explicit override or the default user location.
#[must_use]
pub fn resolve_install_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit.map(Path::to_path_buf).or_else(default_install_dir)
}

/// Inspects the installation status of the optional script font pack.
#[must_use]
pub fn status(install_dir: Option<&Path>) -> ScriptPackStatus {
    match resolve_install_dir(install_dir) {
        Some(dir) => inspect_pack_dir(&dir),
        None => ScriptPackStatus {
            pack_id: SCRIPT_PACK_ID.to_owned(),
            installed: false,
            install_dir: None,
            version: None,
            installed_fonts: Vec::new(),
            missing_files: vec![SCRIPT_PACK_MANIFEST_FILE.to_owned()],
            message: Some(missing_pack_message("cjk/indic", &[])),
        },
    }
}

/// Installs the optional script font pack into the editor's install directory, loads the
/// installed faces into the viewport's [`TextSystem`] (when present), and refreshes the
/// editor's `egui::Context` font table (when provided).
///
/// # Errors
/// Returns [`PanelError`] if the source pack or target directory cannot be resolved or I/O fails.
pub fn install_into_editor(
    world: &mut World,
    ctx: Option<&egui::Context>,
    source_dir: Option<&Path>,
    install_dir: Option<&Path>,
) -> Result<ScriptPackInstallReport, PanelError> {
    let source = source_dir
        .map(Path::to_path_buf)
        .or_else(find_pack_source_dir)
        .ok_or_else(|| {
            err(
                "script_pack_source_missing",
                format!(
                    "could not locate the optional script font pack source directory \
                     (font-packs/{SCRIPT_PACK_ID}); set {SCRIPT_PACK_SOURCE_ENV} or pass `source_dir`"
                ),
            )
        })?;
    let target = resolve_install_dir(install_dir).ok_or_else(|| {
        err(
            "script_pack_install_dir_unavailable",
            "no user data directory is available for the script font pack; pass `install_dir` or \
             set REGIA_SCRIPT_FONT_PACK_DIR",
        )
    })?;
    let report =
        install_pack(&source, &target).map_err(|e| err("script_pack_install_failed", e.to_string()))?;
    if let Some(mut text) = world.get_resource_mut::<TextSystem>() {
        let _ = load_pack_into_text_system(&mut text, &target);
    }
    if let Some(ctx) = ctx {
        let fonts = crate::theme::tokens(world).fonts.clone();
        let locale = crate::l10n::language();
        crate::theme::apply_script_pack_fonts(ctx, &fonts, Some(&target), &locale);
    }
    Ok(report)
}

/// Removes the installed optional script font pack and refreshes the editor's `egui::Context`
/// font table when provided.
///
/// # Errors
/// Returns [`PanelError`] if the target directory cannot be resolved or removal fails.
pub fn uninstall_from_editor(
    world: &mut World,
    ctx: Option<&egui::Context>,
    install_dir: Option<&Path>,
) -> Result<bool, PanelError> {
    let target = resolve_install_dir(install_dir).ok_or_else(|| {
        err(
            "script_pack_install_dir_unavailable",
            "no user data directory is available for the script font pack; pass `install_dir` or \
             set REGIA_SCRIPT_FONT_PACK_DIR",
        )
    })?;
    let removed = uninstall_pack(&target).map_err(|e| err("script_pack_uninstall_failed", e.to_string()))?;
    if let Some(ctx) = ctx {
        let fonts = crate::theme::tokens(world).fonts.clone();
        let locale = crate::l10n::language();
        crate::theme::apply_script_pack_fonts(ctx, &fonts, None, &locale);
    }
    Ok(removed)
}

/// Draws the optional Script Font Pack bar inside the Localization panel.
pub(super) fn section(ui: &mut egui::Ui, panel: &LocPanel, action: &mut Option<Action>) {
    let pack = status(None);
    let project_locales: Vec<String> = panel
        .table
        .as_ref()
        .map(|t| t.locales.clone())
        .unwrap_or_default();
    let mut needed_locales: Vec<String> = Vec::new();
    let mut needed_fonts: Vec<String> = Vec::new();
    for loc in &project_locales {
        let fams = required_families_for_locale(loc);
        if !fams.is_empty() {
            needed_locales.push(loc.clone());
            for fam in fams {
                if !needed_fonts.iter().any(|f| f == fam) {
                    needed_fonts.push(fam.to_owned());
                }
            }
        }
    }

    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-loc-panel-script-font-pack", "Script Font Pack"));
        if pack.installed {
            let ver = pack.version.as_deref().unwrap_or("1.0.0");
            ui.label(tr!(
                "ed-loc-panel-script-pack-installed",
                "Installed (v{ $version } · { $count } fonts · OFL-1.1)",
                version = ver,
                count = pack.installed_fonts.len()
            ));
            if ui
                .button(tr!("ed-loc-panel-uninstall-script-pack", "Uninstall"))
                .clicked()
            {
                *action = Some(Action::UninstallScriptFontPack);
            }
        } else {
            ui.label(tr!(
                "ed-loc-panel-script-pack-not-installed",
                "Not installed (optional CJK & Indic OFL pack)"
            ));
            if ui
                .button(tr!(
                    "ed-loc-panel-install-script-pack",
                    "Install Script Font Pack"
                ))
                .clicked()
            {
                *action = Some(Action::InstallScriptFontPack);
            }
        }
    });

    if !pack.installed && !needed_fonts.is_empty() {
        let locale_list = needed_locales.join(", ");
        let msg = missing_pack_message(&locale_list, &needed_fonts);
        ui.colored_label(egui::Color32::from_rgb(230, 175, 70), msg);
    }
}

/// `editor.script_fonts` agent method: inspects, installs, or uninstalls the optional CJK/Indic
/// script font pack.
pub(super) fn script_fonts_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        None | Some(Value::Null) => "status",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(err(
                "bad_action",
                "`action` must be \"status\", \"install\" or \"uninstall\"",
            )
            .rpc(HINT));
        }
    };
    let locale = match params.get("locale") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
        Some(_) => {
            return Err(err("bad_locale", "`locale` must be a non-empty string").rpc(HINT));
        }
    };
    let source_dir = match params.get("source_dir") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s)),
        Some(_) => {
            return Err(err("bad_path", "`source_dir` must be a non-empty string").rpc(HINT));
        }
    };
    let install_dir = match params.get("install_dir") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s)),
        Some(_) => {
            return Err(err("bad_path", "`install_dir` must be a non-empty string").rpc(HINT));
        }
    };

    match action {
        "status" => {
            let st = status(install_dir.as_deref());
            let locale_check = locale.map(|loc| {
                let required: Vec<String> = required_families_for_locale(loc)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                let missing: Vec<String> = required
                    .iter()
                    .filter(|f| !st.installed_fonts.iter().any(|i| i.eq_ignore_ascii_case(f)))
                    .cloned()
                    .collect();
                let message = (!missing.is_empty()).then(|| missing_pack_message(loc, &missing));
                json!({
                    "locale": loc,
                    "pack_required": !required.is_empty(),
                    "required_fonts": required,
                    "missing_fonts": missing,
                    "message": message,
                })
            });
            Ok(json!({
                "action": "status",
                "pack_id": st.pack_id,
                "installed": st.installed,
                "install_dir": st.install_dir.map(|p| p.display().to_string()),
                "source_available": find_pack_source_dir().is_some(),
                "version": st.version,
                "installed_fonts": st.installed_fonts,
                "missing_files": st.missing_files,
                "message": st.message,
                "locale_check": locale_check,
            }))
        }
        "install" => {
            let report = install_into_editor(world, None, source_dir.as_deref(), install_dir.as_deref())
                .map_err(|e| e.rpc(HINT))?;
            let st = status(Some(&report.install_dir));
            Ok(json!({
                "action": "install",
                "pack_id": report.pack_id,
                "installed": st.installed,
                "install_dir": report.install_dir.display().to_string(),
                "version": report.version,
                "installed_files": report.installed_files,
                "installed_fonts": st.installed_fonts,
                "total_bytes": report.total_bytes,
            }))
        }
        "uninstall" => {
            let removed =
                uninstall_from_editor(world, None, install_dir.as_deref()).map_err(|e| e.rpc(HINT))?;
            let st = status(install_dir.as_deref());
            Ok(json!({
                "action": "uninstall",
                "pack_id": st.pack_id,
                "removed": removed,
                "installed": st.installed,
                "install_dir": st.install_dir.map(|p| p.display().to_string()),
                "message": st.message,
            }))
        }
        _ => Err(err(
            "bad_action",
            format!("unknown action `{action}`; expected \"status\", \"install\" or \"uninstall\""),
        )
        .rpc(HINT)),
    }
}
