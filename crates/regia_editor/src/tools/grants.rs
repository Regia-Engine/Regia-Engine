// SPDX-License-Identifier: MPL-2.0
//! Project-local yes/no for an out-of-process add-on's manifest ask (ADR-15362).
//!
//! The record lives in the project's state directory (`tool-grants.toml`), never in the tool
//! manifest. A tool that only asks for `read` needs no record. A later manifest that asks for
//! more than the stored record asks again. A stored no covers that same ask, and any smaller
//! one, until the ask grows.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;

use super::manifest::{ToolManifest, valid_id};

/// The grant file has no record yet, or the ask grew past the stored one.
pub(crate) const TOOL_GRANT_REQUIRED: &str = "tool_grant_required";
/// A person or an agent already refused this ask (or a wider one) for this project.
pub(crate) const TOOL_GRANT_DENIED: &str = "tool_grant_denied";
/// `editor.tool_grant` was called with no project open.
pub(crate) const TOOL_GRANT_NO_PROJECT: &str = "tool_grant_no_project";
/// A launched tool tried to record a grant. A tool cannot approve itself or another tool.
pub(crate) const TOOL_GRANT_CALLER: &str = "tool_grant_caller";
/// The grant file could not be read or written safely (missing project, a symbolic link, a
/// newer or corrupt file). A failure here is never treated as a yes.
pub(crate) const TOOL_GRANT_IO: &str = "tool_grant_io";

/// Format of `tool-grants.toml`. Independent of the tool manifest format.
const GRANT_FORMAT: u32 = 1;

const FILE_NAME: &str = "tool-grants.toml";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Why a grant file could not be used. Never means the ask is allowed.
#[derive(Debug)]
pub(crate) struct GrantError {
    pub code: &'static str,
    pub message: String,
}

fn io_error(message: impl Into<String>) -> GrantError {
    GrantError {
        code: TOOL_GRANT_IO,
        message: message.into(),
    }
}

/// What a launch should do with the stored record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantDecision {
    /// The manifest asks for nothing beyond `read`. No record is required.
    NotRequired,
    /// A stored yes covers this ask.
    Allowed,
    /// A stored no still covers this ask.
    Denied,
    /// No record, or the ask is wider than the stored one.
    Ask,
}

/// One stored row, as `editor.tool_grants` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredGrant {
    /// Tool id.
    pub id: String,
    /// `true` when the ask was allowed.
    pub allow: bool,
    /// Permission names that were asked (unknown names are kept so a reader can see them; they
    /// never widen a launch).
    pub permissions: Vec<String>,
    /// Method patterns that were asked.
    pub methods: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantFileDoc {
    format: u32,
    #[serde(default)]
    grant: Vec<GrantRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct GrantRow {
    id: String,
    allow: bool,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    methods: Vec<String>,
}

#[derive(serde::Serialize)]
struct GrantFileOut<'a> {
    format: u32,
    grant: &'a [GrantRow],
}

/// Whether `manifest` asks for a permission other than `read`.
///
/// Method patterns on a read-only tool do not by themselves require a grant: the token still
/// cannot call a mutating method the permission set excludes.
#[must_use]
pub(crate) fn asks_beyond_read(manifest: &ToolManifest) -> bool {
    manifest.scope.permissions.iter().any(|name| name != "read")
}

/// The ask in plain words, one sentence per permission and method pattern.
#[must_use]
pub(crate) fn plain_words(manifest: &ToolManifest) -> String {
    let mut lines = Vec::new();
    lines.push("This out-of-process add-on asks to:".to_string());
    if manifest.scope.permissions.is_empty() {
        lines.push(format!("- {}", permission_sentence("read")));
    } else {
        for name in &manifest.scope.permissions {
            lines.push(format!("- {}", permission_sentence(name)));
        }
    }
    for pattern in &manifest.scope.methods {
        lines.push(format!("- {}", method_sentence(pattern)));
    }
    lines.join("\n")
}

/// Sentence for a missing grant. Names the permissions and patterns.
#[must_use]
pub(crate) fn required_message(manifest: &ToolManifest) -> String {
    format!(
        "tool `{}` needs a grant in this project before it can launch.\n{}",
        manifest.id,
        plain_words(manifest)
    )
}

/// Sentence for a stored no that still covers the ask.
#[must_use]
pub(crate) fn denied_message(manifest: &ToolManifest) -> String {
    format!(
        "tool `{}` was refused for this project. Launch asks again only when the manifest asks for more.\n{}",
        manifest.id,
        plain_words(manifest)
    )
}

fn permission_sentence(name: &str) -> String {
    match name {
        "read" => "Read the project and the open scene.".to_string(),
        "edit_scene" => "Change the open scene.".to_string(),
        "play" => "Start and control play.".to_string(),
        "assets" => "Read and write project assets.".to_string(),
        other => format!("Use the permission `{other}`."),
    }
}

fn method_sentence(pattern: &str) -> String {
    if pattern == "*" {
        "Call any method those permissions allow.".to_string()
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        format!("Call methods whose names start with {prefix}.")
    } else {
        format!("Call {pattern}.")
    }
}

/// Whether every method `asked` matches is also matched by `stored`.
///
/// `*` covers every pattern. A prefix covers an exact method and a narrower prefix under that
/// prefix. An exact pattern covers only itself.
#[must_use]
pub(crate) fn pattern_covers(stored: &str, asked: &str) -> bool {
    if stored == "*" {
        return true;
    }
    if stored == asked {
        return true;
    }
    let Some(stored_prefix) = stored.strip_suffix('*') else {
        return false;
    };
    if stored_prefix.is_empty() || asked == "*" {
        return false;
    }
    let asked_body = asked.strip_suffix('*').unwrap_or(asked);
    asked_body.starts_with(stored_prefix)
}

/// Permissions a grant row is allowed to satisfy. `tools` and `build` never count, so a row
/// that names them does not widen the ask and is not applied to the launched token.
fn grant_permission(name: &str) -> bool {
    matches!(name, "read" | "edit_scene" | "play" | "assets")
}

fn row_covers(row: &GrantRow, manifest: &ToolManifest) -> bool {
    let asked: BTreeMap<&str, ()> = manifest
        .scope
        .permissions
        .iter()
        .filter(|name| name.as_str() != "read")
        .map(|name| (name.as_str(), ()))
        .collect();
    let stored: BTreeMap<&str, ()> = row
        .permissions
        .iter()
        .filter(|name| grant_permission(name))
        .map(|name| (name.as_str(), ()))
        .collect();
    if asked.keys().any(|name| !stored.contains_key(name)) {
        return false;
    }
    manifest
        .scope
        .methods
        .iter()
        .all(|asked| row.methods.iter().any(|stored| pattern_covers(stored, asked)))
}

/// How `project` treats `manifest`. A read-only manifest does not read the file.
///
/// # Errors
///
/// [`TOOL_GRANT_IO`] when the project is missing, the state directory or the grant file is a
/// symbolic link, or the file is newer or corrupt. That error is not an allow.
pub(crate) fn decide(project: &Path, manifest: &ToolManifest) -> Result<GrantDecision, GrantError> {
    if !asks_beyond_read(manifest) {
        return Ok(GrantDecision::NotRequired);
    }
    let Some(row) = find_row(project, &manifest.id)? else {
        return Ok(GrantDecision::Ask);
    };
    if row_covers(&row, manifest) {
        Ok(if row.allow {
            GrantDecision::Allowed
        } else {
            GrantDecision::Denied
        })
    } else {
        Ok(GrantDecision::Ask)
    }
}

/// Writes the current manifest ask as a yes or a no, replacing any row for that id.
///
/// # Errors
///
/// [`TOOL_GRANT_IO`] when the file cannot be confined to the project or replaced atomically.
pub(crate) fn store(project: &Path, manifest: &ToolManifest, allow: bool) -> Result<(), GrantError> {
    let (state, dest) = confine_for_write(project)?;
    let mut rows = read_rows(&dest)?;
    // The last row of an id is the one that counts (`find_row`).
    let before = rows.iter().rev().find(|row| row.id == manifest.id).cloned();
    rows.retain(|row| row.id != manifest.id);
    let mut permissions = manifest.scope.permissions.clone();
    permissions.sort();
    permissions.dedup();
    let mut methods = manifest.scope.methods.clone();
    methods.sort();
    methods.dedup();
    let row = GrantRow {
        id: manifest.id.clone(),
        allow,
        permissions,
        methods,
    };
    let changed = before.as_ref() != Some(&row);
    rows.push(row);
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    rows.retain(|row| valid_id(&row.id));
    let text = toml::to_string(&GrantFileOut {
        format: GRANT_FORMAT,
        grant: &rows,
    })
    .map_err(|err| io_error(format!("cannot encode the grant file: {err}")))?;
    write_atomic(&state, &dest, &text)?;
    if changed {
        crate::recent_meta::clear_for_agents();
    }
    Ok(())
}

/// The stored rows, optionally one tool. An absent file is an empty list.
///
/// # Errors
///
/// [`TOOL_GRANT_IO`] on the same failures as [`decide`].
pub(crate) fn list(project: &Path, tool: Option<&str>) -> Result<Vec<StoredGrant>, GrantError> {
    let Some(path) = existing_file(project)? else {
        return Ok(Vec::new());
    };
    let mut rows = read_rows(&path)?;
    if let Some(tool) = tool {
        rows.retain(|row| row.id == tool);
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(rows
        .into_iter()
        .map(|row| StoredGrant {
            id: row.id,
            allow: row.allow,
            permissions: row.permissions,
            methods: row.methods,
        })
        .collect())
}

fn find_row(project: &Path, id: &str) -> Result<Option<GrantRow>, GrantError> {
    let Some(path) = existing_file(project)? else {
        return Ok(None);
    };
    let rows = read_rows(&path)?;
    Ok(rows.into_iter().rev().find(|row| row.id == id))
}

fn read_rows(path: &Path) -> Result<Vec<GrantRow>, GrantError> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(io_error(format!(
                "cannot read the grant file {}: {err}",
                path.display()
            )));
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io_error(format!(
                "the grant file {} is a symbolic link; it was not followed",
                path.display()
            )));
        }
        Ok(_) => {}
    }
    let text = regia_agent::confined_fs::read_to_string(path)
        .map_err(|err| io_error(format!("cannot read the grant file {}: {err}", path.display())))?;
    let doc: GrantFileDoc = toml::from_str(&text).map_err(|err| {
        io_error(format!(
            "the grant file {} is not a grant record ({err}); it was not treated as a yes",
            path.display()
        ))
    })?;
    if doc.format != GRANT_FORMAT {
        return Err(io_error(format!(
            "the grant file {} uses format {}, and this editor reads {GRANT_FORMAT}; it was not treated as a yes",
            path.display(),
            doc.format
        )));
    }
    Ok(doc.grant)
}

/// The grant file when it exists. Does not create directories. A symbolic link is an error.
fn existing_file(project: &Path) -> Result<Option<PathBuf>, GrantError> {
    let project = canonical_project(project)?;
    let state = regia_core::brand::project_state_dir(&project);
    if let Ok(meta) = std::fs::symlink_metadata(&state)
        && meta.file_type().is_symlink()
    {
        return Err(io_error(format!(
            "the project state directory {} is a symbolic link; grants stay inside the project",
            state.display()
        )));
    }
    let file = state.join(FILE_NAME);
    match std::fs::symlink_metadata(&file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(format!(
            "cannot inspect the grant file {}: {err}",
            file.display()
        ))),
        Ok(meta) if meta.file_type().is_symlink() => Err(io_error(format!(
            "the grant file {} is a symbolic link; it was not followed",
            file.display()
        ))),
        Ok(_) => {
            confine_child(&project, &state)?;
            Ok(Some(file))
        }
    }
}

fn confine_for_write(project: &Path) -> Result<(PathBuf, PathBuf), GrantError> {
    let project = canonical_project(project)?;
    let state = regia_core::brand::project_state_dir(&project);
    if let Ok(meta) = std::fs::symlink_metadata(&state)
        && meta.file_type().is_symlink()
    {
        return Err(io_error(format!(
            "the project state directory {} is a symbolic link; grants stay inside the project",
            state.display()
        )));
    }
    std::fs::create_dir_all(&state).map_err(|err| {
        io_error(format!(
            "cannot create the project state directory {}: {err}",
            state.display()
        ))
    })?;
    let state = confine_child(&project, &state)?;
    let dest = state.join(FILE_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        return Err(io_error(format!(
            "the grant file {} is a symbolic link; it was not followed",
            dest.display()
        )));
    }
    Ok((state, dest))
}

fn canonical_project(project: &Path) -> Result<PathBuf, GrantError> {
    let canon = std::fs::canonicalize(project).map_err(|err| {
        io_error(format!(
            "cannot resolve the project directory {}: {err}",
            project.display()
        ))
    })?;
    if !canon.is_dir() {
        return Err(io_error(format!(
            "{} is not a project directory",
            canon.display()
        )));
    }
    Ok(canon)
}

/// Canonical `path` must be `project` or a directory inside it.
fn confine_child(project: &Path, path: &Path) -> Result<PathBuf, GrantError> {
    let canon = std::fs::canonicalize(path)
        .map_err(|err| io_error(format!("cannot resolve {}: {err}", path.display())))?;
    if canon != project && !canon.starts_with(project) {
        return Err(io_error(format!(
            "{} is outside the project {}",
            canon.display(),
            project.display()
        )));
    }
    Ok(canon)
}

fn write_atomic(dir: &Path, dest: &Path, text: &str) -> Result<(), GrantError> {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tool-grants.{}.{n}.tmp", std::process::id()));
    let write_result = (|| -> Result<(), GrantError> {
        let mut file = regia_agent::confined_fs::create(&tmp)
            .map_err(|err| io_error(format!("cannot create {}: {err}", tmp.display())))?;
        file.write_all(text.as_bytes())
            .map_err(|err| io_error(format!("cannot write {}: {err}", tmp.display())))?;
        file.sync_all()
            .map_err(|err| io_error(format!("cannot store {}: {err}", tmp.display())))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = regia_agent::confined_fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_error(format!(
            "cannot replace the grant file {}: {err}",
            dest.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::manifest::ToolManifest;

    fn manifest(extra: &str) -> ToolManifest {
        ToolManifest::parse(&format!(
            "format = 1\nid = \"picker\"\n[launch]\nprogram = \"picker\"\n{extra}"
        ))
        .expect("manifest")
    }

    fn wide() -> ToolManifest {
        manifest("[scope]\npermissions = [\"edit_scene\"]\nmethods = [\"scene.query_*\"]\n")
    }

    #[test]
    fn read_only_never_asks_and_does_not_read_a_grant_file() {
        let root = regia_test_utils::unique_temp_dir("grant-readonly");
        let state = regia_core::brand::project_state_dir(&root);
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &state).expect("symlink");
            let decision = decide(&root, &manifest("")).expect("read-only ignores the file");
            assert_eq!(decision, GrantDecision::NotRequired);
            assert!(
                !outside.join(FILE_NAME).exists(),
                "a read-only launch does not follow the state-directory link"
            );
            let _ = std::fs::remove_file(&state);
        }
        #[cfg(not(unix))]
        {
            let decision =
                decide(&root, &manifest("[scope]\npermissions = [\"read\"]\n")).expect("read-only");
            assert_eq!(decision, GrantDecision::NotRequired);
        }
        assert!(!asks_beyond_read(&manifest("")));
        assert!(!asks_beyond_read(&manifest(
            "[scope]\npermissions = [\"read\"]\nmethods = [\"scene.*\"]\n"
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Giving, repeating and taking back a grant: each change clears the recent projects' dates for
    /// agents, and storing the same answer again does not.
    #[test]
    fn a_changed_grant_clears_the_recent_dates_agents_read() {
        let root = regia_test_utils::unique_temp_dir("grant-recent");
        crate::project::set_recent_file_for_tests(root.join("config/recent_projects.txt"));
        let project = root.join("game");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::write(
            project.join(regia_core::brand::MANIFEST_FILE),
            "[project]\nname = \"game\"\n",
        )
        .expect("manifest");
        let date = || {
            crate::recent_meta::recent_projects_json(&serde_json::json!({})).expect("list")["entries"][0]
                ["last_opened"]
                .as_u64()
        };
        crate::project::remember_recent(&project);
        assert!(date().is_some(), "listed before any grant");
        for (allow, change) in [(true, true), (true, false), (false, true)] {
            crate::project::remember_recent(&project);
            assert!(date().is_some(), "opened again");
            store(&project, &wide(), allow).expect("stored");
            assert_eq!(date().is_none(), change, "allow {allow}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_yes_covers_the_same_ask_and_a_wider_ask_asks_again() {
        let root = regia_test_utils::unique_temp_dir("grant-cover");
        let asked = wide();
        assert_eq!(decide(&root, &asked).expect("missing"), GrantDecision::Ask);
        store(&root, &asked, true).expect("yes");
        assert_eq!(decide(&root, &asked).expect("same"), GrantDecision::Allowed);
        let smaller =
            manifest("[scope]\npermissions = [\"edit_scene\"]\nmethods = [\"scene.query_entities\"]\n");
        assert_eq!(
            decide(&root, &smaller).expect("narrower method"),
            GrantDecision::Allowed
        );
        let assets =
            manifest("[scope]\npermissions = [\"edit_scene\", \"assets\"]\nmethods = [\"scene.query_*\"]\n");
        assert_eq!(
            decide(&root, &assets).expect("more permissions"),
            GrantDecision::Ask
        );
        let star = manifest("[scope]\npermissions = [\"edit_scene\"]\nmethods = [\"*\"]\n");
        assert_eq!(decide(&root, &star).expect("wider pattern"), GrantDecision::Ask);
        let other = ToolManifest::parse(
            "format = 1\nid = \"other\"\n[launch]\nprogram = \"o\"\n[scope]\npermissions = [\"edit_scene\"]\n",
        )
        .expect("other");
        assert_eq!(decide(&root, &other).expect("other tool"), GrantDecision::Ask);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_no_sticks_until_the_ask_grows() {
        let root = regia_test_utils::unique_temp_dir("grant-deny");
        let asked = wide();
        store(&root, &asked, false).expect("no");
        assert_eq!(decide(&root, &asked).expect("same no"), GrantDecision::Denied);
        let smaller = manifest("[scope]\npermissions = [\"edit_scene\"]\n");
        assert_eq!(
            decide(&root, &smaller).expect("smaller stays denied"),
            GrantDecision::Denied
        );
        let grown =
            manifest("[scope]\npermissions = [\"edit_scene\", \"play\"]\nmethods = [\"scene.query_*\"]\n");
        assert_eq!(decide(&root, &grown).expect("grew"), GrantDecision::Ask);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_permissions_do_not_cover_an_ask_or_act_as_a_blanket_yes() {
        let root = regia_test_utils::unique_temp_dir("grant-tools-perm");
        let state = regia_core::brand::project_state_dir(&root);
        std::fs::create_dir_all(&state).expect("state");
        let path = state.join(FILE_NAME);
        std::fs::write(
            &path,
            "format = 1\n\n[[grant]]\nid = \"picker\"\nallow = true\npermissions = [\"tools\", \"build\"]\nmethods = [\"*\"]\n",
        )
        .expect("file");
        assert_eq!(
            decide(&root, &wide()).expect("tools is not edit_scene"),
            GrantDecision::Ask
        );
        std::fs::write(
            &path,
            "format = 1\n\n[[grant]]\nid = \"picker\"\nallow = true\npermissions = [\"tools\", \"edit_scene\"]\nmethods = [\"scene.query_*\"]\n",
        )
        .expect("file");
        assert_eq!(
            decide(&root, &wide()).expect("edit_scene still counts"),
            GrantDecision::Allowed
        );
        let listed = list(&root, Some("picker")).expect("list");
        assert_eq!(listed.len(), 1);
        assert!(listed[0].permissions.iter().any(|p| p == "tools"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_prefix_does_not_cover_a_wider_pattern() {
        assert!(pattern_covers("*", "scene.apply_edits"));
        assert!(pattern_covers("*", "*"));
        assert!(pattern_covers("scene.query_*", "scene.query_entities"));
        assert!(pattern_covers("scene.query_*", "scene.query_one*"));
        assert!(!pattern_covers("scene.query_*", "scene.apply_edits"));
        assert!(!pattern_covers("scene.query_*", "*"));
        assert!(!pattern_covers("scene.query_*", "scene.*"));
        assert!(!pattern_covers("scene.query_entities", "scene.query_*"));
        assert!(!pattern_covers(
            "scene.query_entities",
            "scene.query_entities_extra"
        ));
        let words = plain_words(&wide());
        assert!(words.contains("This out-of-process add-on asks to:"));
        assert!(words.contains("Change the open scene."));
        assert!(words.contains("Call methods whose names start with scene.query_."));
    }

    #[test]
    fn a_symlink_grant_path_is_not_followed() {
        let root = regia_test_utils::unique_temp_dir("grant-symlink");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        let state = regia_core::brand::project_state_dir(&root);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &state).expect("state link");
            let err = store(&root, &wide(), true).expect_err("refused");
            assert_eq!(err.code, TOOL_GRANT_IO);
            assert!(
                !outside.join(FILE_NAME).exists(),
                "nothing was written through the state-directory link"
            );
            let _ = std::fs::remove_file(&state);
            std::fs::create_dir_all(&state).expect("real state");
            let target = outside.join(FILE_NAME);
            std::fs::write(&target, "format = 1\n").expect("target");
            std::os::unix::fs::symlink(&target, state.join(FILE_NAME)).expect("file link");
            let err = store(&root, &wide(), true).expect_err("file link");
            assert_eq!(err.code, TOOL_GRANT_IO);
            assert_eq!(
                std::fs::read_to_string(&target).expect("untouched"),
                "format = 1\n"
            );
            let err = decide(&root, &wide()).expect_err("read refuses the link too");
            assert_eq!(err.code, TOOL_GRANT_IO);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_newer_or_unknown_grant_file_is_not_a_yes() {
        let root = regia_test_utils::unique_temp_dir("grant-corrupt");
        let state = regia_core::brand::project_state_dir(&root);
        std::fs::create_dir_all(&state).expect("state");
        let path = state.join(FILE_NAME);
        std::fs::write(&path, "format = 2\n\n[[grant]]\nid = \"picker\"\nallow = true\n").expect("newer");
        let err = decide(&root, &wide()).expect_err("newer format");
        assert_eq!(err.code, TOOL_GRANT_IO);
        std::fs::write(
            &path,
            "format = 1\n\n[[grant]]\nid = \"picker\"\nallow = true\nextra = true\n",
        )
        .expect("unknown");
        let err = decide(&root, &wide()).expect_err("unknown key");
        assert_eq!(err.code, TOOL_GRANT_IO);
        let parsed = ToolManifest::parse(
            "format = 1\nid = \"picker\"\n[launch]\nprogram = \"p\"\n[grant]\nallow = true\n",
        );
        assert!(
            parsed.is_err(),
            "a grant table inside the tool manifest is refused"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn store_replaces_one_row_and_leaves_no_temp_file() {
        let root = regia_test_utils::unique_temp_dir("grant-atomic");
        store(&root, &wide(), true).expect("yes");
        store(&root, &wide(), false).expect("replace");
        let listed = list(&root, None).expect("list");
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].allow);
        let state = regia_core::brand::project_state_dir(&root);
        let leftovers: Vec<_> = std::fs::read_dir(&state)
            .expect("state")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tool-grants."))
            .collect();
        assert!(leftovers.is_empty(), "the temporary file is renamed away");
        let _ = std::fs::remove_dir_all(&root);
    }
}
