// SPDX-License-Identifier: MPL-2.0
//! Asset path redirects (ADR-14445): old project-relative path to the moved asset.
//!
//! [`crate::project_ops::move_asset`] rewrites every path reference inside the project, but a path
//! can also live where the move cannot reach: a game's code, a save file, another project, a
//! script typed by hand. Each move therefore records `old path -> (AssetId, new path)` in one
//! project file, `assets/.redirects.ron`, and the asset server consults it when a path lookup
//! misses ([`crate::AssetServer::id_for_path`]). A redirect never shadows a real asset: a path the
//! manifest knows always resolves to that asset.
//!
//! The table keeps itself short:
//!
//! - **Chains collapse on write.** Moving `a -> b` then `b -> c` stores `a -> c` and `b -> c`.
//! - **Moving back removes.** Moving onto a path that has a redirect drops that redirect; moving an
//!   asset straight back (`b -> a` after `a -> b`) records nothing new, so an undo leaves no trace.
//! - **No cycles.** A loaded table whose redirects loop is refused ([`Redirects::from_ron_bytes`]);
//!   a loop formed by merging pak and project tables is dropped and reported ([`Redirects::merge`]).
//!   Chains written by hand collapse on load, so every lookup is one hop.
//! - **Sorted on disk.** Entries are written in path order, so diffs are stable and a re-save of
//!   a loaded table is byte-identical.
//!
//! The cook carries the table into each pak as one reserved entry ([`REDIRECTS_ENTRY_ID`]) that
//! holds the redirects whose asset is in that pak; a pak built with no redirects has no such entry
//! and its bytes are unchanged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_core::id::Guid;
use serde::{Deserialize, Serialize};

use crate::AssetId;

/// The redirect table's file name, inside the project's `assets/` folder. Hidden, so the import
/// scan, the referencer rewrite and the content browser skip it.
pub const REDIRECTS_FILE: &str = ".redirects.ron";

/// The `.redirects.ron` format version this build reads and writes.
pub const REDIRECTS_FORMAT_VERSION: u32 = 1;

/// The largest `.redirects.ron` (or pak entry) this build parses, in bytes.
pub const MAX_REDIRECTS_BYTES: usize = 16 * 1024 * 1024;

/// The reserved pak entry id that holds a pak's redirects (the RON bytes of [`RedirectsFile`]).
/// No imported asset gets it: imported ids are random v4 guids, and this value has version bits 0.
pub const REDIRECTS_ENTRY_ID: AssetId = AssetId(Guid::from_u128(0x7265_6469_7265_6374_0000_0000_0000_0001));

/// The type path the pak entry of [`REDIRECTS_ENTRY_ID`] is tagged with.
pub const REDIRECTS_TYPE_PATH: &str = "regia_asset::Redirects";

/// One redirect as stored on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedirectEntry {
    /// The old project-relative path (`assets/<p>`).
    pub from: String,
    /// The moved asset's id ([`AssetId::NIL`] when the file had no `.meta` sidecar).
    pub id: AssetId,
    /// Where the asset is now (`assets/<p>`), for diagnostics and sub-asset lookups.
    pub to: String,
}

/// The on-disk shape of `assets/.redirects.ron`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedirectsFile {
    /// [`REDIRECTS_FORMAT_VERSION`].
    pub format_version: u32,
    /// The redirects, sorted by [`RedirectEntry::from`].
    #[serde(default)]
    pub redirects: Vec<RedirectEntry>,
}

/// Why a redirect table did not load or save.
#[derive(Debug, thiserror::Error)]
pub enum RedirectsError {
    /// Reading or writing the file failed.
    #[error("{path}: {message}")]
    Io {
        /// The file.
        path: String,
        /// The OS error.
        message: String,
    },
    /// The bytes are not a redirect table this build reads.
    #[error("redirect table: {0}")]
    Parse(String),
}

/// Where a redirected path leads ([`Redirects::get`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// The moved asset's id ([`AssetId::NIL`] when unknown).
    pub id: AssetId,
    /// The asset's current path (`assets/<p>`).
    pub to: String,
}

/// The redirect table: old project-relative path to the moved asset. See the module docs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redirects {
    entries: BTreeMap<String, Redirect>,
}

/// `path` in the `assets/<p>` form the manifest uses (`\` becomes `/`, a missing `assets/` prefix
/// is added).
#[must_use]
pub fn redirect_key(path: &str) -> String {
    let path = path.trim().replace('\\', "/");
    if path.starts_with("assets/") {
        path
    } else {
        format!("assets/{path}")
    }
}

impl Redirects {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The table's path for a project: `<project_root>/assets/.redirects.ron`.
    #[must_use]
    pub fn path_in(project_root: &Path) -> PathBuf {
        project_root.join("assets").join(REDIRECTS_FILE)
    }

    /// Loads the project's table; a missing file is an empty table.
    ///
    /// # Errors
    /// The file exists but does not read or parse.
    pub fn load(project_root: &Path) -> Result<Self, RedirectsError> {
        let path = Self::path_in(project_root);
        match std::fs::read(&path) {
            Ok(bytes) => Self::from_ron_bytes(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::new()),
            Err(e) => Err(RedirectsError::Io {
                path: path.display().to_string(),
                message: e.to_string(),
            }),
        }
    }

    /// Writes the project's table atomically (temp file and rename); an empty table removes the
    /// file, so a project that never moved anything has none.
    ///
    /// # Errors
    /// The write, rename or removal failed.
    pub fn save(&self, project_root: &Path) -> Result<(), RedirectsError> {
        let path = Self::path_in(project_root);
        let io = |e: std::io::Error| RedirectsError::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        };
        if self.entries.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(e)),
                _ => Ok(()),
            };
        }
        let bytes = self.to_ron_bytes()?;
        let tmp = path.with_extension("ron.new.tmp");
        std::fs::write(&tmp, &bytes).map_err(io)?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            io(e)
        })
    }

    /// Parses `.redirects.ron` bytes (or a pak's redirect entry).
    ///
    /// # Errors
    /// Over [`MAX_REDIRECTS_BYTES`], not UTF-8 RON of [`RedirectsFile`], or a newer version.
    pub fn from_ron_bytes(bytes: &[u8]) -> Result<Self, RedirectsError> {
        if bytes.len() > MAX_REDIRECTS_BYTES {
            return Err(RedirectsError::Parse(format!(
                "{} bytes is over the {MAX_REDIRECTS_BYTES}-byte limit",
                bytes.len()
            )));
        }
        let text = std::str::from_utf8(bytes).map_err(|e| RedirectsError::Parse(e.to_string()))?;
        let file: RedirectsFile = ron::from_str(text).map_err(|e| RedirectsError::Parse(e.to_string()))?;
        if file.format_version > REDIRECTS_FORMAT_VERSION {
            return Err(RedirectsError::Parse(format!(
                "version {} is newer than this build reads ({REDIRECTS_FORMAT_VERSION})",
                file.format_version
            )));
        }
        let mut table = Self::new();
        for entry in file.redirects {
            let from = redirect_key(&entry.from);
            let to = redirect_key(&entry.to);
            if from != to {
                table.entries.insert(from, Redirect { id: entry.id, to });
            }
        }
        let cycles = table.collapse_chains();
        if let Some(first) = cycles.first() {
            return Err(RedirectsError::Parse(format!(
                "redirect cycle: {first} never reaches a path without a redirect ({} paths on or into the cycle: {})",
                cycles.len(),
                cycles.join(", ")
            )));
        }
        Ok(table)
    }

    /// Points every redirect straight at the end of its chain, so a lookup is one hop and no
    /// target is itself an old path. An entry with an unknown id ([`AssetId::NIL`]) takes the first
    /// known id along its chain. Entries on a cycle, or leading into one, have no end: they are
    /// removed and their old paths returned, sorted.
    ///
    /// Each entry is resolved once (memoized walk), so the cost is linear in the table size even
    /// for one long chain in an untrusted file.
    fn collapse_chains(&mut self) -> Vec<String> {
        enum State {
            Walking,
            Cycle,
            Done(String, AssetId),
        }
        let mut state: std::collections::HashMap<&str, State> = std::collections::HashMap::new();
        let mut stack: Vec<&str> = Vec::new();
        for start in self.entries.keys() {
            if state.contains_key(start.as_str()) {
                continue;
            }
            // Walk forward until a path with no redirect, a resolved entry, or a revisit.
            let mut cur: &str = start;
            while let Some(r) = self.entries.get(cur) {
                if state.contains_key(cur) {
                    break;
                }
                state.insert(cur, State::Walking);
                stack.push(cur);
                cur = &r.to;
            }
            // `cur` is the end of the walk: a live path (end = itself, no id), or an entry already
            // in `state` (resolved, a known cycle, or one on this walk, which is a new cycle).
            let mut tail: Option<(String, AssetId)> = match state.get(cur) {
                None => Some((cur.to_owned(), AssetId::NIL)),
                Some(State::Done(to, id)) => Some((to.clone(), *id)),
                Some(State::Walking | State::Cycle) => None,
            };
            while let Some(key) = stack.pop() {
                let next = match (&tail, self.entries.get(key)) {
                    (Some((to, tail_id)), Some(r)) => {
                        let id = if r.id.is_nil() { *tail_id } else { r.id };
                        State::Done(to.clone(), id)
                    }
                    _ => State::Cycle,
                };
                tail = match &next {
                    State::Done(to, id) => Some((to.clone(), *id)),
                    _ => None,
                };
                state.insert(key, next);
            }
        }
        let mut cycles = Vec::new();
        let mut resolved = Vec::new();
        for (key, s) in state {
            match s {
                State::Done(to, id) => resolved.push((key.to_owned(), Redirect { id, to })),
                State::Cycle | State::Walking => cycles.push(key.to_owned()),
            }
        }
        for (from, r) in resolved {
            self.entries.insert(from, r);
        }
        for from in &cycles {
            self.entries.remove(from);
        }
        cycles.sort();
        cycles
    }

    /// The table as [`RedirectsFile`] RON, sorted by old path.
    ///
    /// # Errors
    /// Serialization failed.
    pub fn to_ron_bytes(&self) -> Result<Vec<u8>, RedirectsError> {
        let file = self.to_file();
        let mut text = ron::ser::to_string_pretty(
            &file,
            regia_core::ron_pretty().new_line(std::borrow::Cow::Borrowed("\n")),
        )
        .map_err(|e| RedirectsError::Parse(e.to_string()))?;
        text.push('\n');
        Ok(text.into_bytes())
    }

    /// The table in its on-disk shape.
    #[must_use]
    pub fn to_file(&self) -> RedirectsFile {
        RedirectsFile {
            format_version: REDIRECTS_FORMAT_VERSION,
            redirects: self
                .entries
                .iter()
                .map(|(from, r)| RedirectEntry {
                    from: from.clone(),
                    id: r.id,
                    to: r.to.clone(),
                })
                .collect(),
        }
    }

    /// How many redirects the table holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the table holds no redirect.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The redirect of an old path (`assets/` prefix optional), if any.
    #[must_use]
    pub fn get(&self, from: &str) -> Option<&Redirect> {
        self.entries.get(&redirect_key(from))
    }

    /// Every redirect, sorted by old path.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Redirect)> {
        self.entries.iter().map(|(from, r)| (from.as_str(), r))
    }

    /// The old paths that lead to `to` (`assets/` prefix optional), sorted.
    #[must_use]
    pub fn pointing_to(&self, to: &str) -> Vec<&str> {
        let to = redirect_key(to);
        self.entries
            .iter()
            .filter(|(_, r)| r.to == to)
            .map(|(from, _)| from.as_str())
            .collect()
    }

    /// Removes the redirect of an old path; true when there was one.
    pub fn remove(&mut self, from: &str) -> bool {
        self.entries.remove(&redirect_key(from)).is_some()
    }

    /// Adds or replaces one redirect as given, without chain handling (a pak merge or a test).
    pub fn insert(&mut self, from: &str, id: AssetId, to: &str) {
        let (from, to) = (redirect_key(from), redirect_key(to));
        if from != to {
            self.entries.insert(from, Redirect { id, to });
        }
    }

    /// Adds every redirect of `other`, replacing entries with the same old path, then collapses
    /// chains that cross the two tables so every lookup stays one hop. Old paths whose redirects
    /// form a cycle across the two tables (or lead into one) are removed and returned, sorted, for
    /// the caller to report.
    pub fn merge(&mut self, other: &Redirects) -> Vec<String> {
        for (from, r) in &other.entries {
            self.entries.insert(from.clone(), r.clone());
        }
        self.collapse_chains()
    }

    /// Records that the asset `id` moved from `from` to `to` (both `assets/` prefix optional).
    ///
    /// - A redirect stored under `to` is removed: a real asset is there again.
    /// - Redirects that led to `from` now lead to `to` (chains collapse).
    /// - `from -> to` is added, unless the move undid an earlier one (a redirect `to -> from`
    ///   existed), in which case the old path is simply live again.
    ///
    /// Returns true when a `from -> to` redirect was added.
    pub fn record_move(&mut self, from: &str, to: &str, id: AssetId) -> bool {
        let (from, to) = (redirect_key(from), redirect_key(to));
        if from == to {
            return false;
        }
        let undone = self.entries.remove(&to).is_some_and(|r| r.to == from);
        for r in self.entries.values_mut() {
            if r.to == from {
                r.to.clone_from(&to);
                if r.id.is_nil() {
                    r.id = id;
                }
            }
        }
        self.entries.retain(|old, r| *old != r.to);
        if undone {
            return false;
        }
        self.entries.insert(from, Redirect { id, to });
        true
    }

    /// The redirects whose asset id satisfies `keep` (the subset a pak that holds those assets
    /// carries).
    #[must_use]
    pub fn filtered(&self, mut keep: impl FnMut(AssetId) -> bool) -> Redirects {
        Redirects {
            entries: self
                .entries
                .iter()
                .filter(|(_, r)| !r.id.is_nil() && keep(r.id))
                .map(|(from, r)| (from.clone(), r.clone()))
                .collect(),
        }
    }
}

/// The serde shape of `assets/.redirects.ron` for `cargo xtask check-formats`
/// (`docs/formats/asset-redirects-ron.md`, ADR-14445).
#[must_use]
pub fn redirects_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<RedirectsFile>(),
        regia_core::schema::serde_field_names::<RedirectEntry>(),
    ])
}

/// `assets/.redirects.ron` is at its first version: no migration steps.
#[must_use]
pub fn redirects_migration_sources() -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u128) -> AssetId {
        AssetId(Guid::from_u128(n))
    }

    #[test]
    fn redirect_chain_collapses() {
        let mut table = Redirects::new();
        assert!(table.record_move("assets/a.png", "assets/b.png", id(1)));
        assert!(table.record_move("b.png", "assets/c.png", id(1)));
        assert_eq!(
            table.get("assets/a.png").map(|r| r.to.as_str()),
            Some("assets/c.png")
        );
        assert_eq!(
            table.get("assets/b.png").map(|r| r.to.as_str()),
            Some("assets/c.png")
        );
        assert_eq!(table.len(), 2);
        let text = String::from_utf8(table.to_ron_bytes().expect("ron")).expect("utf8");
        assert!(!text.contains("to: \"assets/b.png\""), "{text}");

        // Moving onto a redirected name removes that redirect; the move leads back to where the
        // redirect pointed, so no reverse redirect is added. Other chains follow.
        assert!(!table.record_move("assets/c.png", "assets/a.png", id(1)));
        assert!(table.get("assets/a.png").is_none(), "a is real again");
        assert_eq!(
            table.get("assets/b.png").map(|r| r.to.as_str()),
            Some("assets/a.png")
        );
        assert!(table.get("assets/c.png").is_none());

        // Moving onto a redirected name from elsewhere drops that redirect and adds the new one.
        assert!(table.record_move("assets/q.png", "assets/b.png", id(9)));
        assert!(table.get("assets/b.png").is_none(), "b is real again");
        assert_eq!(table.get("assets/q.png").map(|r| r.id), Some(id(9)));

        // Moving straight back after a move (an undo) leaves no redirect behind.
        let mut undo = Redirects::new();
        undo.record_move("assets/x.png", "assets/y.png", id(2));
        assert!(!undo.record_move("assets/y.png", "assets/x.png", id(2)));
        assert!(undo.is_empty());
    }

    #[test]
    fn redirects_round_trip_sorted_and_refuse_newer_versions() {
        let mut table = Redirects::new();
        table.record_move("assets/z.png", "assets/z2.png", id(3));
        table.record_move("assets/a.png", "assets/a2.png", id(4));
        let bytes = table.to_ron_bytes().expect("ron");
        let text = std::str::from_utf8(&bytes).expect("utf8");
        let a = text.find("assets/a.png").expect("a listed");
        let z = text.find("assets/z.png").expect("z listed");
        assert!(a < z, "sorted by old path: {text}");
        assert_eq!(Redirects::from_ron_bytes(&bytes).expect("parse"), table);
        let resaved = Redirects::from_ron_bytes(&bytes)
            .expect("parse")
            .to_ron_bytes()
            .expect("ron");
        assert_eq!(resaved, bytes, "a re-save is byte-identical");

        // A hand-written, unsorted table settles to one byte form on the first save.
        let unsorted = br#"(format_version: 1, redirects: [
            (from: "assets/z.png", id: "00000000-0000-0000-0000-000000000003", to: "assets/z2.png"),
            (from: "a.png", id: "00000000-0000-0000-0000-000000000004", to: "assets/a2.png"),
        ])"#;
        let first = Redirects::from_ron_bytes(unsorted)
            .expect("parse")
            .to_ron_bytes()
            .expect("ron");
        assert_eq!(first, bytes, "sorted and normalized on save");

        let newer = text.replace("format_version: 1", "format_version: 99");
        assert!(Redirects::from_ron_bytes(newer.as_bytes()).is_err());
        assert!(Redirects::from_ron_bytes(b"(oops").is_err());
        assert!(Redirects::from_ron_bytes(&vec![b' '; MAX_REDIRECTS_BYTES + 1]).is_err());
    }

    fn table_text(entries: &[(&str, u128, &str)]) -> String {
        let rows: Vec<String> = entries
            .iter()
            .map(|(from, n, to)| {
                format!(
                    "(from: \"{from}\", id: \"{}\", to: \"{to}\")",
                    Guid::from_u128(*n)
                )
            })
            .collect();
        format!("(format_version: 1, redirects: [{}])", rows.join(", "))
    }

    #[test]
    fn loaded_cycle_is_refused_and_loaded_chain_collapses() {
        // A hand-edited or merged-by-VCS table can hold a loop; loading it is an error that names
        // a path on the loop, never a table that sends lookups around in circles.
        let cycle = table_text(&[
            ("assets/a.png", 1, "assets/b.png"),
            ("assets/b.png", 1, "assets/a.png"),
        ]);
        let err = Redirects::from_ron_bytes(cycle.as_bytes()).expect_err("a cycle is refused");
        assert!(err.to_string().contains("cycle"), "{err}");
        assert!(err.to_string().contains("assets/a.png"), "{err}");

        // A path that leads into a loop is refused too.
        let into = table_text(&[
            ("assets/x.png", 1, "assets/a.png"),
            ("assets/a.png", 1, "assets/b.png"),
            ("assets/b.png", 1, "assets/a.png"),
        ]);
        assert!(Redirects::from_ron_bytes(into.as_bytes()).is_err());

        // A chain written by hand collapses on load: every old path points at the final one.
        let chain = table_text(&[
            ("assets/a.png", 1, "assets/b.png"),
            ("assets/b.png", 1, "assets/c.png"),
            ("assets/c.png", 1, "assets/d.png"),
        ]);
        let table = Redirects::from_ron_bytes(chain.as_bytes()).expect("a chain loads");
        for from in ["assets/a.png", "assets/b.png", "assets/c.png"] {
            assert_eq!(
                table.get(from).map(|r| r.to.as_str()),
                Some("assets/d.png"),
                "{from}"
            );
        }
        // A collapsed chain takes the id of a later hop when its own is unknown.
        let nil_head = table_text(&[
            ("assets/a.png", 0, "assets/b.png"),
            ("assets/b.png", 7, "assets/c.png"),
        ]);
        let table = Redirects::from_ron_bytes(nil_head.as_bytes()).expect("loads");
        assert_eq!(table.get("assets/a.png").map(|r| r.id), Some(id(7)));
    }

    #[test]
    fn merged_tables_collapse_chains_and_drop_cycles() {
        // Pak redirects merge first, then the project file; a chain across sources collapses and a
        // loop across sources is dropped (reported), so a lookup is always one hop.
        let mut paks = Redirects::new();
        paks.insert("assets/a.png", id(1), "assets/b.png");
        paks.insert("assets/p.png", id(2), "assets/q.png");
        let mut project = Redirects::new();
        project.insert("assets/b.png", id(1), "assets/c.png");
        project.insert("assets/q.png", id(2), "assets/p.png");
        let dropped = paks.merge(&project);
        assert_eq!(
            paks.get("assets/a.png").map(|r| r.to.as_str()),
            Some("assets/c.png")
        );
        assert_eq!(
            dropped,
            vec!["assets/p.png".to_owned(), "assets/q.png".to_owned()]
        );
        assert!(paks.get("assets/p.png").is_none());
        assert!(paks.get("assets/q.png").is_none());
        for (_, r) in paks.iter() {
            assert!(paks.get(&r.to).is_none(), "no target is itself redirected");
        }
    }

    #[test]
    fn filtered_keeps_redirects_of_the_given_ids() {
        let mut table = Redirects::new();
        table.record_move("assets/a.png", "assets/b.png", id(5));
        table.record_move("assets/c.png", "assets/d.png", id(6));
        table.record_move("assets/e.txt", "assets/f.txt", AssetId::NIL);
        let only = table.filtered(|asset| asset == id(6));
        assert_eq!(only.len(), 1);
        assert!(only.get("assets/c.png").is_some());
    }
}
