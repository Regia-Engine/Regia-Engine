// SPDX-License-Identifier: MPL-2.0
//! Localization gather sources extensions register for their own file formats (ADR-13147).
//!
//! An extension whose assets keep player-facing text in a format of its own (a quest script, a
//! dialogue table) registers a [`LocGatherSourceDesc`]: the file suffixes it reads and a scanner
//! that answers each localization key in a file's text with its 1-based line. The Localization
//! panel's gather and usage search (and `editor.loc_gather`, `editor.loc_usages`) pass the live sources to
//! `regia_ui::loc_gather::gather_project_with`, so the keys land in each locale's `gathered.ftl`
//! with the built-in `.ron`, `.rs`, conversation and dialogue keys. A file that matches a source's
//! suffix is read by that source in place of the built-in `.ron` scan; the longest suffix wins.
//!
//! The agent surface is `editor.extension_loc_sources` (`book/agents/editor-extensions.md`).

use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::registry::RegistrationKind;
use regia_ui::loc_gather::GatherFormat;
use serde_json::{Value, json};

use super::context::EditorExtensions;

/// A scanner: a file's text in, each localization key with its 1-based line out. It runs on the
/// thread that gathers, once per matching file.
pub type LocScanRun = Arc<dyn Fn(&str) -> Vec<(String, u32)> + Send + Sync>;

/// A localization gather source an extension registers.
#[derive(Clone)]
pub struct LocGatherSourceDesc {
    /// `<ext>.<name>`.
    pub id: String,
    /// The label the agent surface lists.
    pub title: String,
    /// The file-name endings the source reads, each with its leading dot (`.quest`, `.dlg.ron`).
    pub suffixes: Vec<String>,
    /// The scanner.
    pub scan: LocScanRun,
}

impl std::fmt::Debug for LocGatherSourceDesc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocGatherSourceDesc")
            .field("id", &self.id)
            .field("title", &self.title)
            .field("suffixes", &self.suffixes)
            .finish_non_exhaustive()
    }
}

/// Endings the built-in scans own outright: a source may not take every `.ron`, `.rs` or `.ftl`
/// file, though it may take a longer ending such as `.dlg.ron`.
const BUILT_IN: [&str; 3] = [".ron", ".rs", ".ftl"];

/// `suffix` lowercased when it is a valid source suffix: a leading `.`, 2 to 32 characters of
/// ASCII letters, digits, `.`, `_` and `-`, and not one of the built-in endings.
///
/// # Errors
///
/// Why the suffix is refused.
pub fn check_suffix(suffix: &str) -> Result<String, String> {
    let suffix = suffix.trim().to_ascii_lowercase();
    if !suffix.starts_with('.') || !(2..=32).contains(&suffix.len()) {
        return Err(format!(
            "`{suffix}`: a suffix starts with `.` and is 2 to 32 characters"
        ));
    }
    if !suffix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "`{suffix}`: a suffix is ASCII letters, digits, `.`, `_` and `-`"
        ));
    }
    if BUILT_IN.contains(&suffix.as_str()) {
        return Err(format!(
            "`{suffix}`: the built-in scan reads every `{suffix}` file; name a longer ending"
        ));
    }
    Ok(suffix)
}

/// Every live gather source, `(owner, source)` by id.
#[must_use]
pub fn sources(world: &World) -> Vec<(String, LocGatherSourceDesc)> {
    let (Some(editor), Some(registry)) = (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) else {
        return Vec::new();
    };
    editor
        .loc_sources
        .iter()
        .filter(|(id, (owner, _))| {
            registry.owner_of(RegistrationKind::LocGatherSource, id) == Some(owner.as_str())
        })
        .map(|(_, (owner, desc))| (owner.clone(), desc.clone()))
        .collect()
}

/// Runs `f` with the gather formats of `sources`, one per suffix.
pub fn with_formats<R>(
    sources: &[(String, LocGatherSourceDesc)],
    f: impl FnOnce(&[GatherFormat<'_>]) -> R,
) -> R {
    let formats: Vec<GatherFormat<'_>> = sources
        .iter()
        .flat_map(|(_, desc)| {
            desc.suffixes.iter().map(|suffix| GatherFormat {
                suffix: suffix.as_str(),
                scan: desc.scan.as_ref(),
            })
        })
        .collect();
    f(&formats)
}

// ---------------------------------------------------------------------------------------------
// Agent protocol

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn extension_loc_sources(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let rows: Vec<Value> = sources(world)
        .iter()
        .map(|(owner, desc)| {
            json!({
                "id": desc.id,
                "title": desc.title,
                "suffixes": desc.suffixes,
                "owner": owner,
                "extension": super::actions::display_name(world, owner),
            })
        })
        .collect();
    Ok(json!({ "sources": rows }))
}

/// The agent method of extension gather sources, installed with the other extension methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.extension_loc_sources",
            tool: "editor_extension_loc_sources",
            description: "Lists the localization gather sources loaded extensions register for their own file formats (id, title, file suffixes, owning extension). Gather (editor.loc_gather, the Localization panel's Gather) passes files with these suffixes to the source's scanner, so their keys reach each locale's gathered.ftl.",
            params: &[],
            result: "{ sources: [{ id, title, suffixes, owner, extension }] }",
            mutating: false,
            permission: Permission::Read,
        },
        extension_loc_sources as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes_are_checked_and_lowercased() {
        assert_eq!(check_suffix(".Quest").as_deref(), Ok(".quest"));
        assert_eq!(check_suffix(".dlg.ron").as_deref(), Ok(".dlg.ron"));
        for bad in [
            "quest",
            ".",
            ".ron",
            ".rs",
            ".ftl",
            ".a b",
            ".x/y",
            &".x".repeat(20),
        ] {
            assert!(check_suffix(bad).is_err(), "{bad} should be refused");
        }
    }
}
