// SPDX-License-Identifier: MPL-2.0
//! Scaffolding a new extension: `regia plugin new`, the editor's New extension dialog and
//! `editor.extension_new` share these checks and templates (ADR-13147).
//!
//! A [`ScaffoldRequest`] names the id, the display name, the kind (code or content) and the
//! project-relative folder the extension directory is made in. [`check`] answers every field's
//! problem at once, so a form can show them as the user types; [`scaffold`] runs the same checks
//! and writes `<folder>/<id>/regia_extension.toml`, plus `Cargo.toml` and `src/lib.rs` for code or
//! an empty `content/` for content. The crate takes the engine, its patch table and `Cargo.lock`
//! from the project, so it builds on its own as well as linked into the game. The folder must sit
//! inside a discovery root (`extensions` or an `[extensions] extension_paths` entry), so the new
//! directory is found by the next discovery.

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
/// name, the folder against `roots` and against links that lead out of the project, and an existing
/// entry at `<folder>/<id>`.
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
            let folder = project.join(rel);
            let dir = folder.join(&request.id);
            if let Err(error) = regia_core::project_path::check_under_root(project, &folder) {
                problems.push(ScaffoldError::new(
                    "extension_new_bad_folder",
                    Some(ScaffoldField::Folder),
                    format!("`{}` leads outside the project ({error})", request.folder),
                ));
            } else if id.is_ok() && dir.symlink_metadata().is_ok() {
                // `exists` follows links: a dangling one would count as free.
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
        let engine = engine_lines(project, rel);
        let folder = rel.components().next().map_or_else(
            || DEFAULT_FOLDER.to_owned(),
            |first| first.as_os_str().to_string_lossy().into_owned(),
        );
        write_atomic(&dir.join("Cargo.toml"), &cargo_template(id, &engine, &folder))?;
        // The project's tested versions, for a build of the crate on its own; Cargo drops the rows
        // the crate does not use.
        let lock = project.join("Cargo.lock");
        if engine.own_workspace && lock.is_file() {
            std::fs::copy(lock, dir.join("Cargo.lock"))?;
        }
        write_atomic(&dir.join("src/lib.rs"), &source_template(id))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp-new");
    crate::confined_fs::write(&tmp, text)?;
    crate::confined_fs::rename(&tmp, path)
}

/// The engine crates a build root patches with the engine's `vendor/<crate>` copies (ADR-12561).
const ENGINE_PATCHES: [&str; 5] = ["egui", "egui-wgpu", "naga", "wgpu-hal", "winit"];

/// The keys that name where a dependency comes from.
const SOURCE_KEYS: [&str; 7] = ["path", "git", "tag", "branch", "rev", "version", "registry"];

/// What a new crate's `Cargo.toml` takes from the project's: paths lead from the new crate.
struct EngineLines {
    /// The `regia` dependency.
    regia: toml::Table,
    /// The `[patch.crates-io]` rows; empty when the engine comes from a registry.
    patches: toml::Table,
    /// The crate gets a `[workspace]` table of its own.
    own_workspace: bool,
}

/// `path` with `.` and `..` resolved by its text alone, `/`-separated; a `..` above the start stays.
fn lexical(path: &Path) -> String {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.to_string_lossy().replace('\\', "/")
}

/// `row` with a relative `path`, written in the manifest of project folder `from`, led from the
/// new crate instead (`up` leads from it back to the project).
fn rebased(row: &toml::Table, from: &str, up: &str) -> toml::Table {
    let mut row = row.clone();
    if let Some(path) = row.get("path").and_then(toml::Value::as_str)
        && Path::new(path).is_relative()
    {
        let path = format!("{up}{}", lexical(&Path::new(from).join(path)));
        row.insert("path".into(), toml::Value::String(path));
    }
    row
}

/// Dependency or patch `value` as a table (`"1.2"` is `{ version = "1.2" }`).
fn as_row(value: &toml::Value) -> Option<toml::Table> {
    match value {
        toml::Value::Table(row) => Some(row.clone()),
        toml::Value::String(version) => Some(toml::Table::from_iter([(
            "version".to_owned(),
            toml::Value::String(version.clone()),
        )])),
        _ => None,
    }
}

fn read_manifest(path: &Path) -> Option<toml::Table> {
    std::fs::read_to_string(path).ok()?.parse().ok()
}

/// The project's own `regia` dependency and the project folder whose manifest has it: the root
/// package's, else `[workspace.dependencies]`, else the first workspace member's that has one.
fn project_engine(project: &Path, root: &toml::Table) -> Option<(toml::Table, String)> {
    let regia = |table: &toml::Table| as_row(table.get("dependencies")?.get("regia")?);
    let own = |row: &toml::Table| row.get("workspace").and_then(toml::Value::as_bool) != Some(true);
    let workspace = root.get("workspace").and_then(toml::Value::as_table);
    regia(root)
        .filter(own)
        .or_else(|| regia(workspace?))
        .map(|row| (row, String::new()))
        .or_else(|| {
            workspace?
                .get("members")?
                .as_array()?
                .iter()
                .filter_map(toml::Value::as_str)
                .find_map(|member| {
                    let row = regia(&read_manifest(&project.join(member).join("Cargo.toml"))?)?;
                    own(&row).then(|| (row, member.to_owned()))
                })
        })
}

/// The engine lines of a new crate at project folder `rel`: the project's engine, else the version
/// of this engine from the registry.
///
/// The dependency keeps the project's features but not `default-features = false`: `regia::extension`
/// is part of the default `client` feature. The patch rows are the project root's; a root without
/// a table gets the engine's own copies, as `regia upgrade-project` would add them.
fn engine_lines(project: &Path, rel: &Path) -> EngineLines {
    // The crate sits one level below its folder.
    let up = "../".repeat(rel.components().count() + 1);
    let root = read_manifest(&project.join("Cargo.toml")).unwrap_or_default();
    let (row, from) = project_engine(project, &root).unwrap_or_else(|| {
        let version = toml::Value::String(stamp::ENGINE_VERSION.to_owned());
        (
            toml::Table::from_iter([("version".to_owned(), version)]),
            String::new(),
        )
    });
    let mut regia = rebased(&row, &from, &up);
    regia.remove("optional");
    regia.remove("default-features");

    let mut patches = toml::Table::new();
    if let Some(rows) = root
        .get("patch")
        .and_then(|patch| patch.get("crates-io"))
        .and_then(toml::Value::as_table)
    {
        for (krate, value) in rows {
            if let Some(row) = as_row(value) {
                patches.insert(krate.clone(), rebased(&row, "", &up).into());
            }
        }
    } else if let Some(path) = row.get("path").and_then(toml::Value::as_str) {
        // `<engine>/crates/regia` to `<engine>/vendor/<crate>`, for the copies this engine has.
        // Resolved by text, so the check below looks at the path the row gets.
        let engine = PathBuf::from(lexical(&Path::new(&from).join(path).join("../..")));
        for krate in ENGINE_PATCHES {
            let copy = engine.join("vendor").join(krate);
            if project.join(&copy).join("Cargo.toml").is_file() {
                let copy = toml::Value::String(copy.to_string_lossy().into_owned());
                let copy = toml::Table::from_iter([("path".to_owned(), copy)]);
                let mut copy = rebased(&copy, "", &up);
                if let Some(toml::Value::String(path)) = copy.get_mut("path") {
                    *path = lexical(Path::new(path));
                }
                patches.insert(krate.to_owned(), copy.into());
            }
        }
    } else if row.contains_key("git") {
        let source = source_of(&row);
        for krate in ENGINE_PATCHES {
            patches.insert(krate.to_owned(), source.clone().into());
        }
    }

    // A project whose workspace does not exclude the folder cannot link a crate that is a
    // workspace root itself: Cargo refuses the second root.
    let own_workspace = root.get("workspace").is_none_or(|workspace| {
        workspace
            .get("exclude")
            .and_then(toml::Value::as_array)
            .is_some_and(|rows| {
                rows.iter()
                    .filter_map(toml::Value::as_str)
                    .any(|row| rel.starts_with(lexical(Path::new(row))))
            })
    });
    EngineLines {
        regia,
        patches,
        own_workspace,
    }
}

/// The keys of `row` that name its source.
fn source_of(row: &toml::Table) -> toml::Table {
    row.iter()
        .filter(|(key, _)| SOURCE_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The optional `regia_dylib` dependency beside `regia`: the crate is its neighbor in the engine
/// repository and has the same version.
fn dylib_dependency(regia: &toml::Table) -> toml::Table {
    let mut row = source_of(regia);
    if let Some(toml::Value::String(path)) = row.get_mut("path")
        && let Some(crates) = path.strip_suffix("regia")
    {
        *path = format!("{crates}regia_dylib");
    }
    row.insert("optional".to_owned(), toml::Value::Boolean(true));
    row
}

/// `row` as an inline table.
fn inline(row: &toml::Table) -> String {
    let fields: Vec<String> = row
        .iter()
        .map(|(key, value)| format!("{key} = {value}"))
        .collect();
    format!("{{ {} }}", fields.join(", "))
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

fn cargo_template(id: &str, engine: &EngineLines, folder: &str) -> String {
    let mut text = format!(
        "[package]\nname = \"{id}\"\nversion = \"0.1.0\"\nedition = \"2024\"\ninclude = [\"src/**\", \"Cargo.toml\", \"{MANIFEST_FILE}\"]\n\n\
         [package.metadata.regia]\nid = \"{id}\"\n\n"
    );
    if engine.own_workspace {
        text.push_str(
            "# A build root of its own: the extension also builds inside a folder of another workspace.\n[workspace]\n\n",
        );
    } else {
        text.push_str(&format!(
            "# The project's root Cargo.toml has no `exclude = [\"{folder}\"]` in its `[workspace]` table. To build this\n\
             # crate on its own (`regia plugin build`), add that line there and `[workspace]` here.\n\n"
        ));
    }
    text.push_str(&format!(
        "[features]\n\
         # `regia plugin build` turns this on: the stamp and entry symbols (specs/57 § 2.8).\n\
         dynamic-extension = [\"dep:regia_dylib\"]\n\n[dependencies]\nregia = {}\nregia_dylib = {}\n",
        inline(&engine.regia),
        inline(&dylib_dependency(&engine.regia))
    ));
    if !engine.patches.is_empty() {
        text.push_str(
            "\n# Cargo applies `[patch]` only from the root manifest of a build: this is the project's table, for a\n\
             # build of the extension on its own. `regia upgrade-project --engine` repoints both.\n\
             [patch.crates-io]\n",
        );
        for (krate, row) in &engine.patches {
            if let toml::Value::Table(row) = row {
                text.push_str(&format!("{krate} = {}\n", inline(row)));
            }
        }
    }
    text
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
        assert!(cargo.contains_key("workspace"), "{cargo}");
        assert!(!dir.join("Cargo.lock").exists(), "the project has no lock");
        assert_eq!(
            codes(&check(&project, &request, &[], &[])),
            ["extension_new_exists"]
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    /// A member's engine dependency is led from the new crate, `default-features = false` is not
    /// taken over, a root without a patch table gets the copies the engine has, and the project's
    /// lock comes along.
    #[test]
    fn a_member_engine_is_led_from_the_new_crate() {
        let top = regia_test_utils::unique_temp_dir("scaffold-member");
        let project = top.join("games/demo");
        for (path, text) in [
            (
                "games/demo/Cargo.toml",
                "[workspace]\nmembers = [\"game\"]\nexclude = [\"./extensions/\"]\n",
            ),
            (
                "games/demo/game/Cargo.toml",
                "[package]\nname = \"g\"\n\n[dependencies]\n\
                 regia = { path = \"../../../engine/crates/regia\", default-features = false, features = [\"net\"] }\n",
            ),
            ("games/demo/Cargo.lock", "version = 4\n"),
            ("engine/vendor/naga/Cargo.toml", ""),
        ] {
            let path = top.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        }
        let request = ScaffoldRequest::new("quests", ScaffoldKind::Code);
        let dir = scaffold(&project, &request, &[], &[]).expect("scaffold");
        let cargo = read_manifest(&dir.join("Cargo.toml")).expect("Cargo.toml parses");
        let expected: toml::Table =
            "regia = { path = \"../../../../engine/crates/regia\", features = [\"net\"] }\n\
             regia_dylib = { path = \"../../../../engine/crates/regia_dylib\", optional = true }\n"
                .parse()
                .expect("TOML");
        assert_eq!(cargo["dependencies"].as_table(), Some(&expected));
        let expected: toml::Table = "naga = { path = \"../../../../engine/vendor/naga\" }"
            .parse()
            .expect("TOML");
        assert_eq!(cargo["patch"]["crates-io"].as_table(), Some(&expected));
        assert!(cargo.contains_key("workspace"));
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.lock")).expect("lock"),
            "version = 4\n"
        );
        let _ = std::fs::remove_dir_all(&top);
    }

    /// A project workspace that does not exclude the folder would refuse a second workspace root, so
    /// the crate gets none and its manifest names the line to add.
    #[test]
    fn a_workspace_without_the_exclude_gets_no_second_root() {
        let project = regia_test_utils::unique_temp_dir("scaffold-included");
        std::fs::write(
            project.join("Cargo.toml"),
            "[workspace]\nmembers = [\"game\"]\n\n[workspace.dependencies]\nregia = \"0.9\"\n",
        )
        .expect("write");
        std::fs::write(project.join("Cargo.lock"), "version = 4\n").expect("write");
        let request = ScaffoldRequest::new("quests", ScaffoldKind::Code);
        let dir = scaffold(&project, &request, &[], &[]).expect("scaffold");
        let text = std::fs::read_to_string(dir.join("Cargo.toml")).expect("read");
        assert!(text.contains("exclude = [\"extensions\"]"), "{text}");
        let cargo: toml::Table = text.parse().expect("Cargo.toml parses");
        assert!(!cargo.contains_key("workspace"), "{text}");
        assert!(
            !cargo.contains_key("patch"),
            "a registry engine has no copies: {text}"
        );
        assert_eq!(
            cargo["dependencies"]["regia_dylib"]["version"].as_str(),
            Some("0.9")
        );
        assert!(!dir.join("Cargo.lock").exists());
        let _ = std::fs::remove_dir_all(&project);
    }

    /// A linked extensions folder does not take the new extension out of the project.
    #[cfg(unix)]
    #[test]
    fn a_folder_linked_out_of_the_project_is_refused() {
        let project = regia_test_utils::unique_temp_dir("scaffold-link");
        let outside = regia_test_utils::unique_temp_dir("scaffold-link-outside");
        std::os::unix::fs::symlink(&outside, project.join(DEFAULT_FOLDER)).expect("link");
        let request = ScaffoldRequest::new("quests", ScaffoldKind::Content);
        assert_eq!(
            codes(&check(&project, &request, &[], &[])),
            ["extension_new_bad_folder"]
        );
        assert!(scaffold(&project, &request, &[], &[]).is_err());
        assert_eq!(
            std::fs::read_dir(&outside).expect("dir").count(),
            0,
            "nothing was written"
        );
        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// A folder that leads out of the project through a link takes no extension, and a link already
    /// at `<folder>/<id>` counts as taken even when its target is gone.
    #[cfg(unix)]
    #[test]
    fn a_linked_folder_or_directory_is_refused() {
        let base = regia_test_utils::unique_temp_dir("scaffold-link");
        let (project, outside) = (base.join("project"), base.join("outside"));
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, project.join("extensions")).expect("link");
        let mut request = ScaffoldRequest::new("quests", ScaffoldKind::Content);
        for folder in ["extensions", "extensions/tools"] {
            request.folder = folder.into();
            let error = scaffold(&project, &request, &[], &[]).expect_err(folder);
            assert_eq!(error.code, "extension_new_bad_folder", "{folder}");
        }
        assert_eq!(
            std::fs::read_dir(&outside).expect("outside").count(),
            0,
            "nothing is written outside the project"
        );
        std::fs::create_dir(project.join("mods")).expect("mods");
        std::os::unix::fs::symlink(base.join("gone"), project.join("mods/quests")).expect("dangling link");
        request.folder = "mods".into();
        assert_eq!(
            codes(&check(&project, &request, &["mods".into()], &[])),
            ["extension_new_exists"]
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
