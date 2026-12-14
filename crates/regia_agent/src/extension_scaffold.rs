// SPDX-License-Identifier: MPL-2.0
//! Scaffolding a new extension: `regia plugin new`, the editor's New extension dialog and
//! `editor.extension_new` share these checks and templates (ADR-13147).
//!
//! A [`ScaffoldRequest`] names the id, the display name, the kind (code or content) and the
//! project-relative folder the extension directory is made in. [`check`] answers every field's
//! problem at once, so a form can show them as the user types; [`scaffold`] runs the same checks
//! and writes `<folder>/<id>/regia_extension.toml`, plus `Cargo.toml` and `src/lib.rs` for code or
//! an empty `content/` for content. The folder must sit inside a discovery root (`extensions` or
//! an `[extensions] extension_paths` entry), so the new directory is found by the next discovery.

use std::path::{Path, PathBuf};

use regia_framework::extension::discover::{MANIFEST_FILE, MAX_DEPTH};
use regia_framework::extension::stamp;

/// The folder a new extension goes in unless the request names another.
pub const DEFAULT_FOLDER: &str = "extensions";

/// The longest display name, in characters.
pub const NAME_MAX: usize = 64;

/// What a new extension holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScaffoldKind {
    /// A crate (`Cargo.toml`, `src/lib.rs`) loaded as game code.
    #[default]
    Code,
    /// A `content/` directory and no code.
    Content,
}

impl ScaffoldKind {
    /// `code` or `content`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Content => "content",
        }
    }

    /// The kind named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "code" => Some(Self::Code),
            "content" => Some(Self::Content),
            _ => None,
        }
    }
}

/// The request field a [`ScaffoldError`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaffoldField {
    /// The extension id.
    Id,
    /// The display name.
    Name,
    /// The folder.
    Folder,
}

impl ScaffoldField {
    /// `id`, `name` or `folder`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Name => "name",
            Self::Folder => "folder",
        }
    }
}

/// Why a scaffold was refused or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldError {
    /// `extension_new_bad_id`, `extension_new_reserved_id`, `extension_new_taken_id`,
    /// `extension_new_bad_name`, `extension_new_bad_folder`, `extension_new_exists` or
    /// `extension_new_write_failed`.
    pub code: &'static str,
    /// The field at fault (`None` for a write failure).
    pub field: Option<ScaffoldField>,
    /// What is wrong, for a person.
    pub message: String,
}

impl ScaffoldError {
    fn new(code: &'static str, field: Option<ScaffoldField>, message: String) -> Self {
        Self { code, field, message }
    }
}

impl std::fmt::Display for ScaffoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ScaffoldError {}

/// A new extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldRequest {
    /// The id: 2 to 32 of `a-z`, `0-9` and `_`, starting with a letter.
    pub id: String,
    /// The display name (empty: the id).
    pub name: String,
    /// Code or content.
    pub kind: ScaffoldKind,
    /// The project-relative folder the extension directory is made in.
    pub folder: String,
}

impl ScaffoldRequest {
    /// A request for `id` of `kind` in [`DEFAULT_FOLDER`], named after its id.
    #[must_use]
    pub fn new(id: &str, kind: ScaffoldKind) -> Self {
        Self {
            id: id.to_owned(),
            name: String::new(),
            kind,
            folder: DEFAULT_FOLDER.to_owned(),
        }
    }

    /// The name written to the manifest: the trimmed name, else the id.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self.name.trim() {
            "" => self.id.as_str(),
            name => name,
        }
    }
}

/// Checks `id`: the id rule, the engine's reserved namespaces, and `taken` (ids already
/// discovered in the project).
///
/// # Errors
///
/// `extension_new_bad_id`, `extension_new_reserved_id` or `extension_new_taken_id`.
pub fn check_id(id: &str, taken: &[String]) -> Result<(), ScaffoldError> {
    let field = Some(ScaffoldField::Id);
    if !regia_framework::extension::manifest::valid_id(id) {
        return Err(ScaffoldError::new(
            "extension_new_bad_id",
            field,
            format!(
                "`{id}` is not an extension id: lowercase, 2-32 of a-z, 0-9 and _, starting with a letter"
            ),
        ));
    }
    if crate::plugins::reserved_namespaces()
        .iter()
        .any(|reserved| reserved == id)
    {
        return Err(ScaffoldError::new(
            "extension_new_reserved_id",
            field,
            format!("`{id}` is an engine namespace"),
        ));
    }
    if taken.iter().any(|known| known == id) {
        return Err(ScaffoldError::new(
            "extension_new_taken_id",
            field,
            format!("the project already has an extension `{id}`"),
        ));
    }
    Ok(())
}

/// Checks the display name: at most [`NAME_MAX`] characters and no control characters (empty is
/// allowed: the id is used).
///
/// # Errors
///
/// `extension_new_bad_name`.
pub fn check_name(name: &str) -> Result<(), ScaffoldError> {
    let name = name.trim();
    if name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
        return Err(ScaffoldError::new(
            "extension_new_bad_name",
            Some(ScaffoldField::Name),
            format!("a display name is at most {NAME_MAX} characters with no control characters"),
        ));
    }
    Ok(())
}

/// Checks `folder` and answers it as a relative path: it must be project-relative (no absolute
/// path, no `..`), and be `extensions`, an `extension_paths` entry of `roots`, or a folder inside
/// one shallow enough for discovery to reach the new directory.
///
/// # Errors
///
/// `extension_new_bad_folder`.
pub fn check_folder(folder: &str, roots: &[String]) -> Result<PathBuf, ScaffoldError> {
    let bad = |message: String| {
        ScaffoldError::new("extension_new_bad_folder", Some(ScaffoldField::Folder), message)
    };
    let folder = folder.trim().replace('\\', "/");
    let folder = folder.trim_end_matches('/');
    if folder.is_empty() {
        return Err(bad(
            "name a folder inside the project, such as `extensions`".to_owned()
        ));
    }
    let rel = regia_core::project_path::check_relative(folder)
        .map_err(|e| bad(format!("`{folder}` is not a path inside the project ({e})")))?;
    let mut allowed: Vec<PathBuf> = vec![PathBuf::from(DEFAULT_FOLDER)];
    allowed.extend(
        roots
            .iter()
            .filter_map(|root| regia_core::project_path::check_relative(root).ok()),
    );
    let depth = allowed
        .iter()
        .filter(|root| !root.as_os_str().is_empty())
        .filter_map(|root| rel.strip_prefix(root).ok())
        .map(|below| below.components().count())
        .min();
    let listed = || {
        let mut names = vec![DEFAULT_FOLDER.to_owned()];
        names.extend(roots.iter().cloned());
        names.join("`, `")
    };
    match depth {
        None => Err(bad(format!(
            "`{folder}` is not searched for extensions; use `{}` or a folder inside one",
            listed()
        ))),
        Some(depth) if depth + 1 > MAX_DEPTH => Err(bad(format!(
            "`{folder}` is deeper than discovery searches ({MAX_DEPTH} levels)"
        ))),
        Some(_) => Ok(rel),
    }
}

/// Every problem of `request` in project `project`, field by field: the id against `taken`, the
/// name, the folder against `roots`, and an existing directory at `<folder>/<id>`.
#[must_use]
pub fn check(
    project: &Path,
    request: &ScaffoldRequest,
    roots: &[String],
    taken: &[String],
) -> Vec<ScaffoldError> {
    let mut problems = Vec::new();
    let id = check_id(&request.id, taken);
    if let Err(error) = &id {
        problems.push(error.clone());
    }
    if let Err(error) = check_name(&request.name) {
        problems.push(error);
    }
    match check_folder(&request.folder, roots) {
        Err(error) => problems.push(error),
        Ok(rel) => {
            let dir = project.join(rel).join(&request.id);
            if id.is_ok() && dir.exists() {
                problems.push(ScaffoldError::new(
                    "extension_new_exists",
                    Some(ScaffoldField::Id),
                    format!("{} already exists", dir.display()),
                ));
            }
        }
    }
    problems
}

/// Makes the extension `request` describes and returns its directory. Nothing is written when a
/// check fails, and a failed write removes the directory it made.
///
/// # Errors
///
/// The first of [`check`]'s problems, or `extension_new_write_failed`.
pub fn scaffold(
    project: &Path,
    request: &ScaffoldRequest,
    roots: &[String],
    taken: &[String],
) -> Result<PathBuf, ScaffoldError> {
    if let Some(problem) = check(project, request, roots, taken).into_iter().next() {
        return Err(problem);
    }
    let rel = check_folder(&request.folder, roots)?;
    let dir = project.join(&rel).join(&request.id);
    let written = write_files(project, &rel, &dir, request);
    if let Err(error) = written {
        // The directory did not exist before (checked above), so all of it is this call's.
        let _ = std::fs::remove_dir_all(&dir);
        return Err(ScaffoldError::new(
            "extension_new_write_failed",
            None,
            format!("{}: {error}", dir.display()),
        ));
    }
    Ok(dir)
}

fn write_files(project: &Path, rel: &Path, dir: &Path, request: &ScaffoldRequest) -> std::io::Result<()> {
    let id = request.id.as_str();
    std::fs::create_dir_all(dir)?;
    let content = request.kind == ScaffoldKind::Content;
    write_atomic(
        &dir.join(MANIFEST_FILE),
        &manifest_template(id, request.display_name(), content),
    )?;
    if content {
        std::fs::create_dir_all(dir.join("content"))?;
    } else {
        std::fs::create_dir_all(dir.join("src"))?;
        // The crate sits one level below the folder, so the project is that many `..` up.
        let up = "../".repeat(rel.components().count() + 1);
        write_atomic(
            &dir.join("Cargo.toml"),
            &cargo_template(id, &engine_dependency(project, &up)),
        )?;
        write_atomic(&dir.join("src/lib.rs"), &source_template(id))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp-new");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// The `regia` dependency of the new crate: the project's own, with a relative path rewritten from
/// the new crate's directory (`up` leads back to the project), else the engine version.
fn engine_dependency(project: &Path, up: &str) -> String {
    let dependency = std::fs::read_to_string(project.join("Cargo.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|table| table.get("dependencies")?.get("regia").cloned());
    if let Some(toml::Value::Table(mut table)) = dependency {
        if let Some(path) = table.get("path").and_then(toml::Value::as_str).map(str::to_owned)
            && Path::new(&path).is_relative()
        {
            table.insert("path".into(), toml::Value::String(format!("{up}{path}")));
        }
        let fields: Vec<String> = table
            .iter()
            .map(|(key, value)| format!("{key} = {value}"))
            .collect();
        return format!("{{ {} }}", fields.join(", "));
    }
    format!("\"{}\"", stamp::ENGINE_VERSION)
}

fn dylib_dependency(regia: &str) -> String {
    if regia.contains("path") {
        // The engine's path dependency names `crates/regia`; the dylib crate sits beside it.
        format!(
            "{}, optional = true }}",
            regia
                .replace("crates/regia\"", "crates/regia_dylib\"")
                .trim_end_matches(" }")
        )
    } else {
        format!("{{ version = {regia}, optional = true }}")
    }
}

fn manifest_template(id: &str, name: &str, content: bool) -> String {
    let name = toml::Value::String(name.to_owned());
    let mut text = format!(
        "format_version = 1\nid = \"{id}\"\nname = {name}\nversion = \"0.1.0\"\npublisher = \"\"\nlicence = \"LicenseRef-Proprietary\"\ndescription = \"\"\n"
    );
    text.push_str(if content {
        "\n[[content]]\nroot = \"content\"\n"
    } else {
        "capabilities = [\"systems\"]\n\n[[code]]\n"
    });
    if !content {
        text.push_str(&format!("crate = \"{id}\"\naudience = [\"game\"]\n"));
    }
    text
}

fn cargo_template(id: &str, regia: &str) -> String {
    format!(
        "[package]\nname = \"{id}\"\nversion = \"0.1.0\"\nedition = \"2024\"\ninclude = [\"src/**\", \"Cargo.toml\", \"{MANIFEST_FILE}\"]\n\n\
         [package.metadata.regia]\nid = \"{id}\"\n\n[features]\n\
         # `regia plugin build` turns this on: the stamp and entry symbols (specs/57 § 2.8).\n\
         dynamic-extension = [\"dep:regia_dylib\"]\n\n[dependencies]\nregia = {regia}\nregia_dylib = {}\n",
        dylib_dependency(regia)
    )
}

fn source_template(id: &str) -> String {
    let ty: String = id
        .split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        })
        .collect();
    format!(
        "//! The `{id}` extension.\n\nuse regia::extension::prelude::*;\n\n/// Registers this extension's content.\n#[derive(Default)]\npub struct {ty};\n\n\
         impl RegiaExtension for {ty} {{\n    fn id(&self) -> &str {{\n        \"{id}\"\n    }}\n\n    \
         fn build(&self, _cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {{\n        Ok(())\n    }}\n}}\n\n\
         regia::extension!({ty});\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(problems: &[ScaffoldError]) -> Vec<&'static str> {
        problems.iter().map(|p| p.code).collect()
    }

    #[test]
    fn fields_are_checked_one_by_one() {
        let project = regia_test_utils::unique_temp_dir("scaffold-check");
        let mut request = ScaffoldRequest::new("quests", ScaffoldKind::Content);
        assert!(check(&project, &request, &[], &[]).is_empty());
        request.id = "Bad-Id".into();
        request.name = "tab\there".into();
        request.folder = "../outside".into();
        assert_eq!(
            codes(&check(&project, &request, &[], &[])),
            [
                "extension_new_bad_id",
                "extension_new_bad_name",
                "extension_new_bad_folder"
            ]
        );
        request.id = "scene".into();
        assert_eq!(
            codes(&check(&project, &request, &[], &[]))[0],
            "extension_new_reserved_id"
        );
        request.id = "quests".into();
        assert_eq!(
            codes(&check(&project, &request, &[], &["quests".into()]))[0],
            "extension_new_taken_id"
        );
        for (folder, roots, ok) in [
            ("extensions", vec![], true),
            ("extensions/tools", vec![], true),
            ("assets", vec![], false),
            ("mods", vec!["mods".to_owned()], true),
            ("/abs", vec![], false),
            ("extensions/a/b/c/d/e", vec![], true),
            ("extensions/a/b/c/d/e/f", vec![], false),
            ("", vec![], false),
        ] {
            assert_eq!(check_folder(folder, &roots).is_ok(), ok, "{folder}");
        }
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn a_nested_folder_keeps_the_engine_path_and_the_name_is_escaped() {
        let project = regia_test_utils::unique_temp_dir("scaffold-nested");
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"g\"\n\n[dependencies]\nregia = { path = \"../engine/crates/regia\" }\n",
        )
        .expect("write");
        let mut request = ScaffoldRequest::new("quest_tools", ScaffoldKind::Code);
        request.folder = "extensions/tools".into();
        request.name = "Quest \"Tools\"".into();
        let dir = scaffold(&project, &request, &[], &[]).expect("scaffold");
        assert_eq!(dir, project.join("extensions/tools/quest_tools"));
        let cargo: toml::Table = std::fs::read_to_string(dir.join("Cargo.toml"))
            .expect("read")
            .parse()
            .expect("Cargo.toml parses");
        assert_eq!(
            cargo["dependencies"]["regia"]["path"].as_str(),
            Some("../../../../engine/crates/regia")
        );
        let found = regia_framework::extension::discover::read_extension_dir(&dir).expect("valid manifest");
        assert_eq!(found.manifest.name, "Quest \"Tools\"");
        assert_eq!(
            codes(&check(&project, &request, &[], &[])),
            ["extension_new_exists"]
        );
        let _ = std::fs::remove_dir_all(&project);
    }
}
