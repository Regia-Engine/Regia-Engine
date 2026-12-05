// SPDX-License-Identifier: MPL-2.0
//! The read-only `engine://` mount (ADR-10190 (2), ADR-10497): the folders and files of the
//! [`EngineAssets`] source as a tree a browser can list, and the refusal every write gets.
//!
//! Engine content ships in code (ADR-7232), so it has no project path and no `.meta`, and nothing
//! may save, rename, move, delete, import into or create under it. [`EngineMount::list`] answers
//! `engine://` itself (the top folders and files) and any folder below it; every entry it returns
//! is an `engine://` path, never a path of the project. [`check_writable`] is the one guard the
//! write paths call: it refuses an `engine://` path (any case of the scheme) with
//! [`EngineReadonly`], whose agent code is [`ENGINE_READONLY_CODE`] (`asset_engine_readonly`).
//!
//! ```
//! use regia_asset::engine_mount::{EngineEntryKind, EngineMount, WriteOp, check_writable};
//! use regia_asset::engine_source::EngineAssets;
//!
//! let mut engine = EngineAssets::default();
//! engine.insert("engine://net/profiles/default.netprofile.ron", "NetProfile()").expect("valid path");
//! let mount = EngineMount::new(&engine);
//! let roots = mount.list("engine://").expect("the root lists");
//! assert_eq!(roots[0].path, "engine://net");
//! assert_eq!(roots[0].kind, EngineEntryKind::Folder);
//! let refused = check_writable(WriteOp::Delete, "engine://net/profiles/default.netprofile.ron");
//! assert_eq!(refused.expect_err("read-only").code(), "asset_engine_readonly");
//! assert!(check_writable(WriteOp::Delete, "assets/props/rock.glb").is_ok());
//! ```

use std::collections::BTreeSet;

use crate::engine_source::{ENGINE_SCHEME, EngineAssets};

/// The agent error code of a write aimed at engine content.
pub const ENGINE_READONLY_CODE: &str = "asset_engine_readonly";

/// The path that lists the engine roots.
pub const ENGINE_ROOT: &str = ENGINE_SCHEME;

/// The name a browser shows for [`ENGINE_ROOT`].
pub const ENGINE_ROOT_LABEL: &str = "Engine content";

/// A write a browser or tool may aim at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteOp {
    /// Write a file (a document save, Save all).
    Save,
    /// Rename or move a file or folder (source or destination).
    Rename,
    /// Delete a file or folder.
    Delete,
    /// Import a source file into a folder.
    Import,
    /// Create a new asset or folder.
    Create,
}

impl WriteOp {
    /// Every operation.
    pub const ALL: [Self; 5] = [Self::Save, Self::Rename, Self::Delete, Self::Import, Self::Create];

    /// `save`, `rename`, `delete`, `import` or `create`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Rename => "rename",
            Self::Delete => "delete",
            Self::Import => "import",
            Self::Create => "create",
        }
    }
}

impl std::fmt::Display for WriteOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A write aimed at engine content: refused, nothing changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot {op} `{path}`: engine content is read-only ({ENGINE_READONLY_CODE})")]
pub struct EngineReadonly {
    /// The refused operation.
    pub op: WriteOp,
    /// The `engine://` path it named.
    pub path: String,
}

impl EngineReadonly {
    /// The agent error code ([`ENGINE_READONLY_CODE`]).
    #[must_use]
    pub fn code(&self) -> &'static str {
        ENGINE_READONLY_CODE
    }
}

/// Whether `path` names engine content: its scheme is `engine:` in any case (leading blanks
/// ignored), so `Engine://x` and `engine:x` count too. A project path never does.
#[must_use]
pub fn names_engine(path: &str) -> bool {
    path.trim_start()
        .as_bytes()
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"engine:"))
}

/// The guard of every write: `Err` when `path` names engine content ([`names_engine`]).
///
/// # Errors
///
/// [`EngineReadonly`] (code `asset_engine_readonly`) for an engine path.
pub fn check_writable(op: WriteOp, path: &str) -> Result<(), EngineReadonly> {
    if names_engine(path) {
        return Err(EngineReadonly {
            op,
            path: path.trim().to_owned(),
        });
    }
    Ok(())
}

/// [`check_writable`] over several paths (a rename's source and destination, a bulk delete):
/// the first engine path refuses the whole operation.
///
/// # Errors
///
/// [`EngineReadonly`] for the first engine path.
pub fn check_all_writable<'a>(
    op: WriteOp,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<(), EngineReadonly> {
    paths.into_iter().try_for_each(|path| check_writable(op, path))
}

/// What an [`EngineEntry`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EngineEntryKind {
    /// A folder (listed before files).
    Folder,
    /// A file.
    File,
}

/// One entry of an `engine://` folder listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineEntry {
    /// The full `engine://` path (`engine://net/profiles`).
    pub path: String,
    /// The last segment (`profiles`).
    pub name: String,
    /// Folder or file.
    pub kind: EngineEntryKind,
}

/// Why a folder cannot be listed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineListError {
    /// The path is not an `engine://` path (a project path, another scheme).
    #[error("`{0}` is not an engine:// path")]
    NotEngine(String),
    /// The path has an empty, `.` or `..` segment or a backslash.
    #[error("`{0}` is not a valid engine:// folder")]
    BadPath(String),
    /// No folder of the mount has that path (a file's path is not a folder).
    #[error("no engine:// folder `{0}`")]
    NoSuchFolder(String),
}

/// The `engine://` source as a read-only tree, built from an [`EngineAssets`] snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineMount {
    /// Files, relative to `engine://`, sorted.
    files: BTreeSet<String>,
    /// Every folder above a file, relative to `engine://`, sorted.
    folders: BTreeSet<String>,
}

/// The parent of a relative path (`""` for a top-level name).
fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// The last segment of a relative path.
fn last(rel: &str) -> &str {
    rel.rsplit_once('/').map_or(rel, |(_, name)| name)
}

impl EngineMount {
    /// The mount of `assets`' files as they are now (a later insert needs a new mount).
    #[must_use]
    pub fn new(assets: &EngineAssets) -> Self {
        let mut mount = Self::default();
        // Every name ends with "": all files, already validated by `EngineAssets::insert`.
        for full in assets.paths_with_suffix("") {
            let Some(rel) = full.strip_prefix(ENGINE_SCHEME) else {
                continue;
            };
            let mut dir = parent(rel);
            while !dir.is_empty() && mount.folders.insert(dir.to_owned()) {
                dir = parent(dir);
            }
            mount.files.insert(rel.to_owned());
        }
        mount
    }

    /// How many files the mount holds.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Whether the mount holds no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Every folder as a full `engine://` path, sorted (the root itself is not listed).
    #[must_use]
    pub fn folders(&self) -> Vec<String> {
        self.folders
            .iter()
            .map(|rel| format!("{ENGINE_SCHEME}{rel}"))
            .collect()
    }

    /// Every file as a full `engine://` path, sorted.
    #[must_use]
    pub fn files(&self) -> Vec<String> {
        self.files
            .iter()
            .map(|rel| format!("{ENGINE_SCHEME}{rel}"))
            .collect()
    }

    /// Whether `path` is a file of the mount.
    #[must_use]
    pub fn is_file(&self, path: &str) -> bool {
        relative_folder(path).is_ok_and(|rel| self.files.contains(rel))
    }

    /// Whether `path` is `engine://` or a folder of the mount.
    #[must_use]
    pub fn is_folder(&self, path: &str) -> bool {
        relative_folder(path).is_ok_and(|rel| rel.is_empty() || self.folders.contains(rel))
    }

    /// The top folders and files (the listing of [`ENGINE_ROOT`]).
    #[must_use]
    pub fn roots(&self) -> Vec<EngineEntry> {
        self.children("")
    }

    /// The direct folders (first) and files of `dir`: `engine://` (or `engine:`) for the roots,
    /// `engine://net` or `engine://net/` for a folder. Every entry is an `engine://` path.
    ///
    /// # Errors
    ///
    /// [`EngineListError::NotEngine`] for a project path, [`EngineListError::BadPath`] for an
    /// empty, `.` or `..` segment or a backslash, [`EngineListError::NoSuchFolder`] for a path
    /// that is not a folder of the mount.
    pub fn list(&self, dir: &str) -> Result<Vec<EngineEntry>, EngineListError> {
        let rel = relative_folder(dir)?;
        if !rel.is_empty() && !self.folders.contains(rel) {
            return Err(EngineListError::NoSuchFolder(dir.to_owned()));
        }
        Ok(self.children(rel))
    }

    fn children(&self, rel: &str) -> Vec<EngineEntry> {
        let entry = |rel: &String, kind| EngineEntry {
            path: format!("{ENGINE_SCHEME}{rel}"),
            name: last(rel).to_owned(),
            kind,
        };
        let below = |set: &BTreeSet<String>, kind| {
            set.iter()
                .filter(|path| parent(path) == rel)
                .map(|path| entry(path, kind))
                .collect::<Vec<_>>()
        };
        let mut out = below(&self.folders, EngineEntryKind::Folder);
        out.extend(below(&self.files, EngineEntryKind::File));
        out
    }

    /// A save through the mount: always refused ([`check_writable`] semantics; the mount has no
    /// writable path).
    ///
    /// # Errors
    ///
    /// [`EngineReadonly`] every time.
    pub fn save(&self, path: &str, _bytes: &[u8]) -> Result<(), EngineReadonly> {
        Err(readonly(WriteOp::Save, path))
    }

    /// A rename or move through the mount: always refused, naming the engine side (the source
    /// when it is an engine path, the destination otherwise).
    ///
    /// # Errors
    ///
    /// [`EngineReadonly`] every time.
    pub fn rename(&self, from: &str, to: &str) -> Result<(), EngineReadonly> {
        check_all_writable(WriteOp::Rename, [from, to])?;
        Err(readonly(WriteOp::Rename, from))
    }

    /// A delete through the mount: always refused.
    ///
    /// # Errors
    ///
    /// [`EngineReadonly`] every time.
    pub fn delete(&self, path: &str) -> Result<(), EngineReadonly> {
        Err(readonly(WriteOp::Delete, path))
    }
}

fn readonly(op: WriteOp, path: &str) -> EngineReadonly {
    EngineReadonly {
        op,
        path: path.trim().to_owned(),
    }
}

/// `dir` relative to `engine://` without a trailing `/` (`""` for the root).
fn relative_folder(dir: &str) -> Result<&str, EngineListError> {
    let trimmed = dir.trim();
    let rest = trimmed
        .strip_prefix(ENGINE_SCHEME)
        .or_else(|| trimmed.strip_prefix("engine:"))
        .ok_or_else(|| EngineListError::NotEngine(dir.to_owned()))?;
    let rel = rest.strip_suffix('/').unwrap_or(rest);
    if rel.is_empty() {
        return Ok("");
    }
    if rel.starts_with('/')
        || rel.contains('\\')
        || rel.contains("://")
        || rel.split('/').any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(EngineListError::BadPath(dir.to_owned()));
    }
    Ok(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> EngineAssets {
        let mut engine = EngineAssets::default();
        for path in [
            "engine://net/profiles/default.netprofile.ron",
            "engine://net/profiles/player.netprofile.ron",
            "engine://net/readme.txt",
            "engine://shaders/sky.wgsl",
            "engine://top.ron",
        ] {
            engine.insert(path, "x").expect("valid engine path");
        }
        engine
    }

    #[test]
    fn listing_the_engine_root_returns_the_engine_roots_and_no_project_path() {
        let mount = EngineMount::new(&engine());
        let roots = mount.list(ENGINE_ROOT).expect("the root lists");
        let paths: Vec<(&str, EngineEntryKind)> = roots.iter().map(|e| (e.path.as_str(), e.kind)).collect();
        assert_eq!(
            paths,
            [
                ("engine://net", EngineEntryKind::Folder),
                ("engine://shaders", EngineEntryKind::Folder),
                ("engine://top.ron", EngineEntryKind::File),
            ]
        );
        assert_eq!(roots, mount.roots());
        assert_eq!(mount.list("engine:").expect("bare scheme"), roots);
        // Every listed entry, at every depth, is an engine path the write guard refuses: no
        // writable project path comes out of the mount.
        let mut stack = vec![ENGINE_ROOT.to_owned()];
        let mut seen = 0;
        while let Some(dir) = stack.pop() {
            for entry in mount.list(&dir).expect("listed folder lists") {
                seen += 1;
                assert!(entry.path.starts_with(ENGINE_SCHEME), "{entry:?}");
                assert!(!std::path::Path::new(&entry.path).is_absolute(), "{entry:?}");
                for op in WriteOp::ALL {
                    assert!(check_writable(op, &entry.path).is_err(), "{op} {entry:?}");
                }
                if entry.kind == EngineEntryKind::Folder {
                    stack.push(entry.path);
                }
            }
        }
        assert_eq!(seen, mount.folders().len() + mount.file_count());
    }

    #[test]
    fn folders_list_their_children_folders_first() {
        let mount = EngineMount::new(&engine());
        assert_eq!(
            mount.folders(),
            ["engine://net", "engine://net/profiles", "engine://shaders"]
        );
        let net = mount.list("engine://net/").expect("trailing slash");
        let names: Vec<&str> = net.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["profiles", "readme.txt"]);
        assert_eq!(net[0].kind, EngineEntryKind::Folder);
        assert_eq!(
            mount
                .list("engine://net/profiles")
                .expect("lists")
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            [
                "engine://net/profiles/default.netprofile.ron",
                "engine://net/profiles/player.netprofile.ron"
            ]
        );
        assert!(mount.is_folder("engine://"));
        assert!(mount.is_folder("engine://net/profiles"));
        assert!(!mount.is_folder("engine://top.ron"));
        assert!(mount.is_file("engine://top.ron"));
        assert!(!mount.is_file("assets/top.ron"));
    }

    #[test]
    fn project_and_bad_paths_do_not_list() {
        let mount = EngineMount::new(&engine());
        for project in ["assets", "assets/props", "/home/u/project/assets", "", "file://x"] {
            assert_eq!(
                mount.list(project),
                Err(EngineListError::NotEngine(project.to_owned())),
                "{project:?}"
            );
        }
        for bad in [
            "engine://net//profiles",
            "engine://../x",
            "engine://net/./x",
            "engine://a\\b",
            "engine:///x",
        ] {
            assert!(
                matches!(mount.list(bad), Err(EngineListError::BadPath(_))),
                "{bad:?}"
            );
        }
        assert_eq!(
            mount.list("engine://top.ron"),
            Err(EngineListError::NoSuchFolder("engine://top.ron".into()))
        );
        assert_eq!(
            mount.list("engine://missing"),
            Err(EngineListError::NoSuchFolder("engine://missing".into()))
        );
        let empty = EngineMount::new(&EngineAssets::default());
        assert!(empty.is_empty());
        assert!(empty.list(ENGINE_ROOT).expect("an empty root lists").is_empty());
    }

    #[test]
    fn save_rename_and_delete_of_an_engine_path_are_refused_with_the_readonly_code() {
        let mount = EngineMount::new(&engine());
        let file = "engine://net/profiles/default.netprofile.ron";
        let save = mount.save(file, b"NetProfile()").expect_err("save refused");
        assert_eq!(
            (save.op, save.path.as_str(), save.code()),
            (WriteOp::Save, file, "asset_engine_readonly")
        );
        let delete = mount.delete(file).expect_err("delete refused");
        assert_eq!(
            (delete.op, delete.code()),
            (WriteOp::Delete, ENGINE_READONLY_CODE)
        );
        // A rename out of the engine names the source; into the engine names the destination.
        let out = mount
            .rename(file, "assets/net/default.netprofile.ron")
            .expect_err("refused");
        assert_eq!((out.op, out.path.as_str()), (WriteOp::Rename, file));
        let into =
            check_all_writable(WriteOp::Rename, ["assets/a.ron", "engine://net/a.ron"]).expect_err("refused");
        assert_eq!(into.path, "engine://net/a.ron");
        assert!(into.to_string().contains("asset_engine_readonly"), "{into}");
        // The guard ignores scheme case and leading blanks, and lets project paths through.
        for engine_path in ["Engine://x.ron", "  ENGINE://x", "engine:x", "engine://"] {
            assert!(
                check_writable(WriteOp::Save, engine_path).is_err(),
                "{engine_path:?}"
            );
        }
        for project in [
            "assets/engine/x.ron",
            "assets/engine:x.ron",
            "engine.ron",
            "engines/x",
            "",
        ] {
            assert!(check_writable(WriteOp::Save, project).is_ok(), "{project:?}");
        }
        assert!(check_all_writable(WriteOp::Delete, ["assets/a.ron", "assets/b.ron"]).is_ok());
        // The code is a valid agent code: lowercase ascii, digits and `_`.
        assert!(
            ENGINE_READONLY_CODE
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        );
    }
}
