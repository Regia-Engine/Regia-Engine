// SPDX-License-Identifier: MPL-2.0
//! Shared project request validation, rendering and transactional file creation.

use std::path::{Path, PathBuf};

/// A project creation request shared by the CLI, editor and agent front ends.
///
/// Omitted gameplay and starter choices remain `None` until the descriptor resolves defaults.
/// Use [`Self::new`] or `..Default::default()` when constructing requests.
#[derive(Debug, Clone, Default)]
pub struct NewProjectRequest {
    /// Display name (`Regia.toml` `[project] name`). Also the source of the crate name.
    pub name: String,
    /// Template id or alias from the compiled-in descriptors.
    pub template: String,
    /// Directory the project folder is created in.
    pub parent: PathBuf,
    /// Gameplay variant; omission uses the template's first `gameplay` entry.
    pub gameplay: Option<crate::GameplayChoice>,
    /// Starter content; omission uses the template descriptor's `starter_default`.
    pub starter: Option<crate::StarterChoice>,
    /// Target platforms; empty selects the host when supported, otherwise the descriptor's list.
    pub platforms: Vec<crate::PlatformId>,
    /// Agent seat; default `assist`.
    pub seat: crate::AgentSeat,
}

impl NewProjectRequest {
    /// A request for `name` from `template` under `parent`, every other choice at its default.
    #[must_use]
    pub fn new(name: impl Into<String>, template: impl Into<String>, parent: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            template: template.into(),
            parent: parent.into(),
            ..Self::default()
        }
    }

    /// The choices after the template, as the shared resolver takes them.
    #[must_use]
    pub fn options(&self) -> crate::CreationOptions {
        crate::CreationOptions {
            gameplay: self.gameplay.unwrap_or_default(),
            starter: self.starter.clone().unwrap_or_default(),
            platforms: self.platforms.clone(),
            seat: self.seat,
        }
    }
}

/// A project directory `regia new` just wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedProject {
    /// The project root (contains `Regia.toml`).
    pub root: PathBuf,
    /// Rust package name of the game crate.
    pub crate_name: String,
    /// Reverse-DNS id written into `Regia.toml`.
    pub id: String,
    /// The choices the project was created with.
    pub options: crate::ResolvedOptions,
    /// Non-fatal notes (a choice the template cannot record, a starter pack not checked).
    pub warnings: Vec<String>,
}

/// Why `regia new` refused.
#[derive(Debug, thiserror::Error)]
pub enum NewProjectError {
    /// The template id or alias is not shipped.
    #[error(
        "unknown template `{0}` (available: {ids})",
        ids = crate::TEMPLATE_IDS
            .iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )]
    UnknownTemplate(String),
    /// The name cannot become a Rust package name, or it would break the TOML.
    #[error("name `{0}` is empty, not a valid crate name, or contains quotes")]
    BadName(String),
    /// The destination exists and is not an empty directory.
    #[error("project directory already exists: {0}")]
    Exists(String),
    /// A write failed, or the engine checkout could not be resolved.
    #[error("{0}")]
    Io(String),
    /// A gameplay, starter, platform or seat choice was refused (`docs/specs/143` § 3.7).
    #[error("{0}")]
    Option(#[from] crate::CreationError),
}

impl NewProjectError {
    /// The lowercase reason code an agent method reports for this refusal (`docs/specs/61` § 7,
    /// `docs/specs/143` § 3.7): `template_not_found`, `name_invalid`, `target_exists`,
    /// `location_not_writable` (a failed write, or no engine folder to depend on), or a choice's
    /// code (`gameplay_unavailable`, `platform_unknown`, `seat_invalid`, `starter_pack_missing`).
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::UnknownTemplate(_) => "template_not_found",
            Self::BadName(_) => "name_invalid",
            Self::Exists(_) => "target_exists",
            Self::Io(_) => "location_not_writable",
            Self::Option(err) => err.code(),
        }
    }
}

/// Checks the template, project name and descriptor choices before engine discovery or writing.
///
/// # Errors
///
/// An unknown template, invalid name or unsupported creation choice.
pub fn validate_project_request(
    request: &NewProjectRequest,
) -> Result<&'static crate::TemplateDescriptor, NewProjectError> {
    let descriptor = crate::descriptor(&request.template)
        .ok_or_else(|| NewProjectError::UnknownTemplate(request.template.clone()))?;
    crate_name_for(&request.name)?;
    crate::creation::resolve_options(descriptor, &request.options())?;
    Ok(descriptor)
}

/// Converts a project display name into its portable Rust package name.
///
/// # Errors
///
/// [`NewProjectError::BadName`] if the name cannot be represented safely in a project.
pub fn crate_name_for(name: &str) -> Result<String, NewProjectError> {
    crate::project_crate_name(name).ok_or_else(|| NewProjectError::BadName(name.to_owned()))
}

fn substitute(
    text: &str,
    request: &NewProjectRequest,
    id: &str,
    crate_name: &str,
    engine: &str,
    engine_line: &str,
) -> String {
    text.replace("{{crate_name}}", crate_name)
        .replace("{{engine_line}}", engine_line)
        .replace("{{engine}}", engine)
        .replace("{{name}}", request.name.trim())
        .replace("{{id}}", id)
}

/// Creates a project through the shared template renderer and transactional directory writer.
///
/// `engine` is dependency text normalized by the front end, `engine_line` is its manifest release
/// line, and `engine_root` is a validated local engine directory when available. Local starter
/// packs are checked there. With `seed_lock`, its `Cargo.lock`, when present, joins the same write
/// and progress sequence. A front end that must re-pin dependencies first can seed afterward
/// inside its own finalization transaction. The callback observes each completed file.
///
/// # Errors
///
/// A request fails validation, the target is occupied, rendering or a local lockfile cannot be
/// read, or a project file cannot be written. Failed writes restore an absent or empty target.
pub fn create_project(
    request: &NewProjectRequest,
    engine: &str,
    engine_line: &str,
    engine_root: Option<&Path>,
    seed_lock: bool,
    progress: &mut dyn FnMut(crate::ProjectWriteProgress<'_>),
) -> Result<CreatedProject, NewProjectError> {
    let descriptor = validate_project_request(request)?;
    let files = crate::template_files(&request.template)
        .ok_or_else(|| NewProjectError::UnknownTemplate(request.template.clone()))?;
    let crate_name = crate_name_for(&request.name)?;
    if engine.contains('"') {
        return Err(NewProjectError::Io(format!(
            "engine path {engine} cannot be written into Cargo.toml"
        )));
    }
    let id = format!("com.regiaengine.{crate_name}");
    let root = request.parent.join(&crate_name);
    if !crate::project_dir_is_free(&root) {
        return Err(NewProjectError::Exists(root.display().to_string()));
    }
    let mut rendered = Vec::with_capacity(files.len() + usize::from(engine_root.is_some()));
    for (relative, text) in files {
        let mut body = substitute(text, request, &id, &crate_name, engine, engine_line);
        if body.contains("{{") {
            return Err(NewProjectError::Io(format!(
                "template {relative} still has an unsubstituted placeholder"
            )));
        }
        if *relative == ".cargo/config.toml" {
            let home = crate::user_home_dir().ok_or_else(|| {
                NewProjectError::Io(
                    "HOME (or USERPROFILE) is unset, so the home path remap cannot be written (ADR-10370)"
                        .into(),
                )
            })?;
            body = crate::with_home_path_remap(&body, &home).map_err(NewProjectError::Io)?;
        }
        rendered.push((*relative, body));
    }
    let applied = crate::creation::apply_options(descriptor, &request.options(), engine_root, &mut rendered)?;
    if let Some(engine_root) = engine_root.filter(|_| seed_lock) {
        let lock = engine_root.join("Cargo.lock");
        if lock.is_file() {
            let body = std::fs::read_to_string(&lock)
                .map_err(|error| NewProjectError::Io(format!("cannot read {}: {error}", lock.display())))?;
            rendered.push(("Cargo.lock", body));
        }
    }
    crate::write_project_dir_with_progress(&root, &rendered, progress).map_err(|error| match error {
        crate::ProjectDirError::Exists(path) => NewProjectError::Exists(path.display().to_string()),
        crate::ProjectDirError::Io(message) => NewProjectError::Io(message),
    })?;
    tracing::info!(target: "regia_templates", "created project {} ({crate_name})", root.display());
    Ok(CreatedProject {
        root,
        crate_name,
        id,
        options: applied.resolved,
        warnings: applied.warnings,
    })
}
