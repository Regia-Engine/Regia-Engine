// SPDX-License-Identifier: MPL-2.0
//! The project's `*.tags.ron` tables merged into one tree, and the plans that edit them.
//!
//! A plan is pure: it reads a [`TagTree`] and returns the new text of every table it changes
//! ([`FileChange`]); [`super::command`] writes the texts and keeps the old ones for undo.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_framework::tags::{TAG_REDIRECT_PREFIX, Tag, TagDecl, TagTable, validate_tag_name};

/// The file name suffix of a tag table.
pub const TAGS_SUFFIX: &str = ".tags.ron";
/// The table a new tag goes to when the project has none.
pub const DEFAULT_TABLE: &str = "assets/game.tags.ron";
/// The most files one project walk visits; a larger project's tail is not scanned.
pub const MAX_SCAN_FILES: usize = 50_000;
/// The deepest directory one project walk enters.
pub const MAX_SCAN_DEPTH: usize = 24;
/// Data files larger than this are not searched for tag usages or rewritten by a rename.
pub const MAX_REFERENCE_FILE_BYTES: u64 = 8 << 20;
/// The most usages one search reports.
pub const MAX_USAGES: usize = 2_000;

/// One `*.tags.ron` file of the project.
#[derive(Clone, Debug)]
pub struct TableFile {
    /// Project-relative path with `/` separators.
    pub file: String,
    /// Absolute path.
    pub path: PathBuf,
    /// The file's text as read.
    pub text: String,
    /// The parsed table, or the parse error.
    pub table: Result<TagTable, String>,
}

/// Where a tag is declared.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TagSource {
    /// Project-relative table path.
    pub file: String,
    /// The declaration's description (its tooltip).
    pub comment: String,
}

/// One tag of the tree: declared in one or more tables, or implied by a declared child.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct TagNode {
    /// The full dotted name.
    pub name: String,
    /// The tables that declare it, in scan order; empty for an implicit parent.
    pub sources: Vec<TagSource>,
}

impl TagNode {
    /// Whether no table declares it (it exists as the parent of a declared tag).
    #[must_use]
    pub fn implicit(&self) -> bool {
        self.sources.is_empty()
    }

    /// Whether more than one table declares it.
    #[must_use]
    pub fn duplicate(&self) -> bool {
        self.sources.len() > 1
    }

    /// The first non-empty description.
    #[must_use]
    pub fn comment(&self) -> &str {
        self.sources
            .iter()
            .map(|s| s.comment.as_str())
            .find(|c| !c.is_empty())
            .unwrap_or("")
    }

    /// The number of dot-separated segments.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.name.split('.').count()
    }

    /// The last segment.
    #[must_use]
    pub fn leaf(&self) -> &str {
        self.name.rsplit('.').next().unwrap_or(&self.name)
    }
}

/// A redirect declaration: `from` (an old name) resolves to `to`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TagRedirect {
    /// The old name.
    pub from: String,
    /// The name it resolves to.
    pub to: String,
    /// The table that holds it.
    pub file: String,
}

/// A problem a table reports (it does not parse, or the runtime registry would refuse it).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TableProblem {
    /// Project-relative table path.
    pub file: String,
    /// What is wrong.
    pub message: String,
}

/// Every table of a project merged into one tree.
#[derive(Clone, Debug, Default)]
pub struct TagTree {
    /// The project root the tree was scanned from.
    pub root: PathBuf,
    /// The tables, sorted by path.
    pub tables: Vec<TableFile>,
    /// Declared and implicit tags by name.
    pub nodes: BTreeMap<String, TagNode>,
    /// Redirects by old name (the first table wins when two declare one).
    pub redirects: BTreeMap<String, TagRedirect>,
    /// Problems of the tables, in table order.
    pub problems: Vec<TableProblem>,
}

/// `name` relative to `root` with `/` separators.
#[must_use]
pub fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Every file under `root` whose name passes `keep`, sorted, skipping hidden directories and
/// `target`, at most [`MAX_SCAN_FILES`] files and [`MAX_SCAN_DEPTH`] levels.
pub fn walk_files(root: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries.into_iter().rev() {
            visited += 1;
            if visited > MAX_SCAN_FILES {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth < MAX_SCAN_DEPTH && !name.starts_with('.') && name != "target" {
                    stack.push((entry.path(), depth + 1));
                }
            } else if kind.is_file() && keep(&name) {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    out
}

/// Reads every `*.tags.ron` of the project.
pub fn scan_tables(root: &Path) -> Vec<TableFile> {
    walk_files(root, |name| name.ends_with(TAGS_SUFFIX))
        .into_iter()
        .map(|path| {
            let file = relative(root, &path);
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let table = TagTable::from_ron(&text).map_err(|e| e.to_string());
                    TableFile {
                        file,
                        path,
                        text,
                        table,
                    }
                }
                Err(e) => TableFile {
                    file,
                    path,
                    text: String::new(),
                    table: Err(e.to_string()),
                },
            }
        })
        .collect()
}

impl TagTree {
    /// Scans `root` and builds the tree. Walks the whole project: call it off the UI thread.
    #[must_use]
    pub fn scan(root: &Path) -> Self {
        let _span = tracing::info_span!(target: "regia_editor", "tag_tree_scan").entered();
        Self::build(root, scan_tables(root))
    }

    /// Builds the tree from tables already read.
    #[must_use]
    pub fn build(root: &Path, tables: Vec<TableFile>) -> Self {
        let mut tree = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        for table_file in &tables {
            let table = match &table_file.table {
                Ok(table) => table,
                Err(message) => {
                    tree.problems.push(TableProblem {
                        file: table_file.file.clone(),
                        message: message.clone(),
                    });
                    continue;
                }
            };
            for problem in table.problems() {
                tree.problems.push(TableProblem {
                    file: table_file.file.clone(),
                    message: problem.to_string(),
                });
            }
            for decl in &table.tags {
                if validate_tag_name(&decl.name).is_err() {
                    continue;
                }
                if let Some(target) = decl.redirect_target() {
                    tree.redirects.entry(decl.name.clone()).or_insert(TagRedirect {
                        from: decl.name.clone(),
                        to: target.to_owned(),
                        file: table_file.file.clone(),
                    });
                    continue;
                }
                for parent in ancestors(&decl.name) {
                    tree.nodes.entry(parent.to_owned()).or_insert_with(|| TagNode {
                        name: parent.to_owned(),
                        sources: Vec::new(),
                    });
                }
                let node = tree.nodes.entry(decl.name.clone()).or_insert_with(|| TagNode {
                    name: decl.name.clone(),
                    sources: Vec::new(),
                });
                node.sources.push(TagSource {
                    file: table_file.file.clone(),
                    comment: decl.description.clone(),
                });
            }
        }
        tree.tables = tables;
        tree
    }

    /// Whether `name` is declared (explicitly or as a parent).
    #[must_use]
    pub fn is_declared(&self, name: &str) -> bool {
        self.nodes.contains_key(name)
    }

    /// The name `name` resolves to: itself when declared, a redirect's target, or `None`.
    #[must_use]
    pub fn resolve<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        if self.is_declared(name) {
            return Some(name);
        }
        self.redirects
            .get(name)
            .map(|r| r.to.as_str())
            .filter(|to| self.is_declared(to))
    }

    /// The tags directly below `name` (`None` = the top level), sorted.
    #[must_use]
    pub fn children(&self, name: Option<&str>) -> Vec<&TagNode> {
        self.nodes
            .values()
            .filter(|node| parent_of(&node.name) == name)
            .collect()
    }

    /// Tags declared in more than one table.
    #[must_use]
    pub fn duplicates(&self) -> Vec<&TagNode> {
        self.nodes.values().filter(|node| node.duplicate()).collect()
    }

    /// Declared tags whose name contains `search` (case-insensitive), sorted.
    #[must_use]
    pub fn search(&self, search: &str) -> Vec<&TagNode> {
        let needle = search.to_lowercase();
        self.nodes
            .values()
            .filter(|node| needle.is_empty() || node.name.to_lowercase().contains(&needle))
            .collect()
    }

    fn table(&self, file: &str) -> Option<&TableFile> {
        self.tables.iter().find(|t| t.file == file)
    }
}

/// The parent name of a dotted name (`A.B.C` → `A.B`).
#[must_use]
pub fn parent_of(name: &str) -> Option<&str> {
    name.rfind('.').map(|dot| &name[..dot])
}

/// The parents of `name`, nearest first.
pub fn ancestors(name: &str) -> impl Iterator<Item = &str> {
    let mut next = parent_of(name);
    std::iter::from_fn(move || {
        let current = next?;
        next = parent_of(current);
        Some(current)
    })
}

/// `name` moved from under `old` to under `new`: `old` → `new`, `old.X` → `new.X`, else `None`.
#[must_use]
pub fn moved(name: &str, old: &str, new: &str) -> Option<String> {
    if name == old {
        Some(new.to_owned())
    } else {
        name.strip_prefix(old)
            .filter(|rest| rest.starts_with('.'))
            .map(|rest| format!("{new}{rest}"))
    }
}

/// Whether `name` is `root` or below it.
#[must_use]
pub fn in_branch(name: &str, root: &str) -> bool {
    name == root || name.strip_prefix(root).is_some_and(|rest| rest.starts_with('.'))
}

/// A refused tag edit. [`code`](Self::code) is the agent error code.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TagEditError {
    /// The name breaks the naming rules.
    #[error("{0}")]
    BadName(String),
    /// The name is already declared or is a redirect.
    #[error("tag `{0}` already exists")]
    Exists(String),
    /// The name is not in the tree.
    #[error("tag `{0}` is not declared")]
    Missing(String),
    /// The table path is not a project-relative `*.tags.ron`.
    #[error("{0}")]
    BadFile(String),
    /// A table the edit must change does not parse.
    #[error("tag table `{file}` does not parse: {message}")]
    TableInvalid {
        /// Project-relative table path.
        file: String,
        /// The parse error.
        message: String,
    },
    /// The description starts with the redirect prefix.
    #[error("a description may not start with `{}`", TAG_REDIRECT_PREFIX)]
    BadComment,
    /// The tag is used in project files or the level.
    #[error("tag `{0}` is in use")]
    InUse(String),
}

impl TagEditError {
    /// The agent error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadName(_) => "bad_tag_name",
            Self::Exists(_) => "tag_exists",
            Self::Missing(_) => "tag_missing",
            Self::BadFile(_) => "bad_tag_file",
            Self::TableInvalid { .. } => "tag_table_invalid",
            Self::BadComment => "bad_tag_comment",
            Self::InUse(_) => "tag_in_use",
        }
    }
}

/// The new text of one file (`None` = the file is absent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    /// Project-relative path.
    pub file: String,
    /// Absolute path.
    pub path: PathBuf,
    /// The text before the edit.
    pub before: Option<String>,
    /// The text after the edit.
    pub after: Option<String>,
}

/// Checks a tag name the way the runtime does.
///
/// # Errors
/// [`TagEditError::BadName`] for an invalid name or one whose id collides with another.
pub fn check_name(name: &str) -> Result<(), TagEditError> {
    validate_tag_name(name).map_err(|e| TagEditError::BadName(e.to_string()))?;
    Tag::new(name).map_err(|e| TagEditError::BadName(e.to_string()))?;
    Ok(())
}

/// Checks a table path: project-relative, `/`-separated, no `..`, ending in [`TAGS_SUFFIX`].
///
/// # Errors
/// [`TagEditError::BadFile`].
pub fn check_file(file: &str) -> Result<(), TagEditError> {
    let bad = file.is_empty()
        || !file.ends_with(TAGS_SUFFIX)
        || file.starts_with('/')
        || file.contains('\\')
        || file.contains(':')
        || file
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..");
    if bad {
        return Err(TagEditError::BadFile(format!(
            "`{file}` is not a project-relative path ending in {TAGS_SUFFIX}"
        )));
    }
    Ok(())
}

/// The editable tables of a plan, keyed by file: parsed copies, created empty for a new file.
struct Edits<'a> {
    tree: &'a TagTree,
    tables: BTreeMap<String, TagTable>,
}

impl<'a> Edits<'a> {
    fn new(tree: &'a TagTree) -> Self {
        Self {
            tree,
            tables: BTreeMap::new(),
        }
    }

    fn table(&mut self, file: &str) -> Result<&mut TagTable, TagEditError> {
        if !self.tables.contains_key(file) {
            let table = match self.tree.table(file) {
                Some(found) => found
                    .table
                    .clone()
                    .map_err(|message| TagEditError::TableInvalid {
                        file: file.to_owned(),
                        message,
                    })?,
                None => TagTable::default(),
            };
            self.tables.insert(file.to_owned(), table);
        }
        self.tables
            .get_mut(file)
            .ok_or_else(|| TagEditError::BadFile(file.to_owned()))
    }

    /// Every parsed table, loaded for editing (unparsed ones are skipped and returned).
    fn all(&mut self) -> Vec<String> {
        let mut skipped = Vec::new();
        for table in &self.tree.tables {
            match &table.table {
                Ok(parsed) => {
                    self.tables
                        .entry(table.file.clone())
                        .or_insert_with(|| parsed.clone());
                }
                Err(_) => skipped.push(table.file.clone()),
            }
        }
        skipped
    }

    /// The file changes: one per table whose text differs.
    fn finish(self) -> Vec<FileChange> {
        let mut out = Vec::new();
        for (file, table) in self.tables {
            let existing = self.tree.table(&file);
            let before = existing.map(|t| t.text.clone());
            if existing
                .and_then(|t| t.table.as_ref().ok())
                .is_some_and(|parsed| *parsed == table)
            {
                continue;
            }
            let Ok(after) = table.to_ron() else {
                continue;
            };
            let path = existing
                .map(|t| t.path.clone())
                .unwrap_or_else(|| self.tree.root.join(&file));
            out.push(FileChange {
                file,
                path,
                before,
                after: Some(after),
            });
        }
        out
    }
}

/// The index after the last declaration of `table` in `name`'s nearest declared branch, so a new
/// tag lands next to its relatives; the end of the table when none is there.
fn insert_index(table: &TagTable, name: &str) -> usize {
    for parent in ancestors(name) {
        if let Some(last) = table
            .tags
            .iter()
            .rposition(|decl| decl.redirect_target().is_none() && in_branch(&decl.name, parent))
        {
            return last + 1;
        }
    }
    table.tags.len()
}

/// The table a new tag in `name`'s branch goes to: the nearest declared relative's table, the
/// project's first table, or [`DEFAULT_TABLE`].
#[must_use]
pub fn default_file_for(tree: &TagTree, name: &str) -> String {
    let own = tree.nodes.get(name).into_iter();
    let near = own.chain(ancestors(name).filter_map(|p| tree.nodes.get(p)));
    for node in near {
        if let Some(source) = node.sources.first() {
            return source.file.clone();
        }
        if let Some(child) = tree
            .nodes
            .values()
            .find(|n| in_branch(&n.name, &node.name) && !n.sources.is_empty())
        {
            return child.sources[0].file.clone();
        }
    }
    tree.tables
        .iter()
        .find(|t| t.table.is_ok())
        .map(|t| t.file.clone())
        .unwrap_or_else(|| DEFAULT_TABLE.to_owned())
}

/// Declares `name` (a child of its parent) in `file` (default [`default_file_for`]).
///
/// # Errors
/// An invalid name or file, a name already declared explicitly or used as a redirect, a
/// description starting with the redirect prefix, or a table that does not parse.
pub fn plan_add(
    tree: &TagTree,
    name: &str,
    file: Option<&str>,
    comment: &str,
) -> Result<Vec<FileChange>, TagEditError> {
    check_name(name)?;
    check_comment(comment)?;
    if tree.nodes.get(name).is_some_and(|n| !n.implicit()) || tree.redirects.contains_key(name) {
        return Err(TagEditError::Exists(name.to_owned()));
    }
    let file = match file {
        Some(file) => {
            check_file(file)?;
            file.to_owned()
        }
        None => default_file_for(tree, name),
    };
    let mut edits = Edits::new(tree);
    let table = edits.table(&file)?;
    let at = insert_index(table, name);
    table.tags.insert(
        at,
        TagDecl {
            name: name.to_owned(),
            description: comment.to_owned(),
        },
    );
    Ok(edits.finish())
}

fn check_comment(comment: &str) -> Result<(), TagEditError> {
    if comment.trim_start().starts_with(TAG_REDIRECT_PREFIX) {
        return Err(TagEditError::BadComment);
    }
    Ok(())
}

/// What a rename plan changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenamePlan {
    /// The table rewrites.
    pub changes: Vec<FileChange>,
    /// Every name that moved, `(old, new)`, sorted by old name.
    pub renamed: Vec<(String, String)>,
    /// Tables that do not parse and were left alone.
    pub skipped: Vec<String>,
}

/// Renames `old` and every tag below it to `new` in every table. With `redirect`, each moved name
/// stays behind as a redirect to its new name (in the table that declared it), so saved data
/// keeps resolving. Redirects that pointed into the branch are retargeted; a redirect whose old
/// name is one of the new names is dropped (renaming a tag back).
///
/// # Errors
/// An invalid new name, `old` not declared, `new` already declared or inside `old`'s branch.
pub fn plan_rename(tree: &TagTree, old: &str, new: &str, redirect: bool) -> Result<RenamePlan, TagEditError> {
    check_name(new)?;
    if !tree.is_declared(old) {
        return Err(TagEditError::Missing(old.to_owned()));
    }
    if in_branch(new, old) {
        return Err(TagEditError::BadName(format!(
            "`{new}` is inside the branch of `{old}`"
        )));
    }
    let renamed: Vec<(String, String)> = tree
        .nodes
        .keys()
        .filter_map(|name| moved(name, old, new).map(|to| (name.clone(), to)))
        .collect();
    let new_names: BTreeSet<&str> = renamed.iter().map(|(_, to)| to.as_str()).collect();
    for to in &new_names {
        if tree.is_declared(to) {
            return Err(TagEditError::Exists((*to).to_owned()));
        }
        if let Some(r) = tree.redirects.get(*to)
            && !in_branch(&r.to, old)
        {
            return Err(TagEditError::Exists((*to).to_owned()));
        }
    }
    let mut edits = Edits::new(tree);
    let skipped = edits.all();
    for table in edits.tables.values_mut() {
        table
            .tags
            .retain(|decl| decl.redirect_target().is_none() || !new_names.contains(decl.name.as_str()));
        for decl in &mut table.tags {
            if let Some(target) = decl.redirect_target() {
                if let Some(to) = moved(target, old, new) {
                    *decl = TagDecl::redirect(&decl.name, &to);
                }
            } else if let Some(to) = moved(&decl.name, old, new) {
                decl.name = to;
            }
        }
    }
    if redirect {
        for (from, to) in &renamed {
            let file = match tree.nodes.get(from) {
                Some(node) if !node.implicit() => node.sources[0].file.clone(),
                _ => default_file_for(tree, from),
            };
            if tree.table(&file).is_some_and(|t| t.table.is_err()) {
                continue;
            }
            let table = edits.table(&file)?;
            table.tags.push(TagDecl::redirect(from, to));
        }
    }
    Ok(RenamePlan {
        changes: edits.finish(),
        renamed,
        skipped,
    })
}

/// What a delete plan changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeletePlan {
    /// The table rewrites.
    pub changes: Vec<FileChange>,
    /// Every declared name removed, sorted.
    pub removed: Vec<String>,
    /// Tables that do not parse and were left alone.
    pub skipped: Vec<String>,
}

/// Removes `name` and every tag below it from every table, with the redirects that pointed to
/// them.
///
/// # Errors
/// `name` not declared.
pub fn plan_delete(tree: &TagTree, name: &str) -> Result<DeletePlan, TagEditError> {
    if !tree.is_declared(name) {
        return Err(TagEditError::Missing(name.to_owned()));
    }
    let removed: Vec<String> = tree
        .nodes
        .keys()
        .filter(|n| in_branch(n, name))
        .cloned()
        .collect();
    let mut edits = Edits::new(tree);
    let skipped = edits.all();
    for table in edits.tables.values_mut() {
        table.tags.retain(|decl| match decl.redirect_target() {
            Some(target) => !in_branch(target, name),
            None => !in_branch(&decl.name, name),
        });
    }
    Ok(DeletePlan {
        changes: edits.finish(),
        removed,
        skipped,
    })
}

/// Sets the description of `name` in `file` (default: its first declaring table). An implicit
/// parent becomes an explicit declaration in the table of its first declared descendant.
///
/// # Errors
/// `name` not declared, `file` not one of its tables, a description that starts with the
/// redirect prefix, or a table that does not parse.
pub fn plan_comment(
    tree: &TagTree,
    name: &str,
    file: Option<&str>,
    comment: &str,
) -> Result<Vec<FileChange>, TagEditError> {
    check_comment(comment)?;
    let Some(node) = tree.nodes.get(name) else {
        return Err(TagEditError::Missing(name.to_owned()));
    };
    if node.implicit() {
        return plan_add(tree, name, file, comment);
    }
    let file = match file {
        Some(file) => {
            check_file(file)?;
            if !node.sources.iter().any(|s| s.file == file) {
                return Err(TagEditError::BadFile(format!(
                    "`{name}` is not declared in `{file}`"
                )));
            }
            file.to_owned()
        }
        None => node.sources[0].file.clone(),
    };
    let mut edits = Edits::new(tree);
    let table = edits.table(&file)?;
    for decl in table.tags.iter_mut() {
        if decl.name == name && decl.redirect_target().is_none() {
            decl.description = comment.to_owned();
        }
    }
    Ok(edits.finish())
}

/// Rewrites every double-quoted string literal of `text` for which `map` returns a new value.
/// Escaped quotes inside a literal are skipped. Returns `None` when nothing changed.
pub fn rewrite_quoted(text: &str, mut map: impl FnMut(&str) -> Option<String>) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut rest = text;
    while let Some(open) = rest.find('"') {
        out.push_str(&rest[..=open]);
        let after = &rest[open + 1..];
        let Some(close) = closing_quote(after) else {
            out.push_str(after);
            rest = "";
            break;
        };
        let literal = &after[..close];
        match map(literal) {
            Some(new) => {
                out.push_str(&new);
                changed = true;
            }
            None => out.push_str(literal),
        }
        out.push('"');
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// The byte index of the quote that closes a literal starting at `text`, skipping escapes.
fn closing_quote(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some(i),
            '\n' => return None,
            _ => escaped = false,
        }
    }
    None
}

/// Whether `name` is a data file a tag reference fix-up reads: a `*.ron` that is not a tag table.
fn is_reference_file(name: &str) -> bool {
    name.ends_with(".ron") && !name.ends_with(TAGS_SUFFIX)
}

/// The data files a usage search or reference fix-up reads.
pub fn reference_files(root: &Path) -> Vec<PathBuf> {
    walk_files(root, is_reference_file)
        .into_iter()
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX_REFERENCE_FILE_BYTES))
        .collect()
}

/// One quoted use of a tag in a project data file.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Usage {
    /// Project-relative path.
    pub file: String,
    /// 1-based line.
    pub line: usize,
    /// The quoted name as written.
    pub name: String,
}

/// Every quoted string in the project's data files that names `name` or a tag below it, at most
/// [`MAX_USAGES`]. Walks the project: call it off the UI thread.
#[must_use]
pub fn find_usages(root: &Path, name: &str) -> Vec<Usage> {
    let _span = tracing::info_span!(target: "regia_editor", "tag_find_usages").entered();
    let mut out = Vec::new();
    for path in reference_files(root) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !text.contains(name) {
            continue;
        }
        let file = relative(root, &path);
        for (index, line) in text.lines().enumerate() {
            if !line.contains(name) {
                continue;
            }
            let _ = rewrite_quoted(line, |literal| {
                if in_branch(literal, name) && validate_tag_name(literal).is_ok() && out.len() < MAX_USAGES {
                    out.push(Usage {
                        file: file.clone(),
                        line: index + 1,
                        name: literal.to_owned(),
                    });
                }
                None
            });
        }
        if out.len() >= MAX_USAGES {
            break;
        }
    }
    out
}

/// Rewrites quoted references to `old` (and tags below it) as `new` in the project's data files.
/// Text-level, so comments and layout survive. Walks the project: call it off the UI thread.
#[must_use]
pub fn plan_references(root: &Path, old: &str, new: &str) -> Vec<FileChange> {
    let mut out = Vec::new();
    for path in reference_files(root) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !text.contains(old) {
            continue;
        }
        let rewritten = rewrite_quoted(&text, |literal| {
            moved(literal, old, new).filter(|_| validate_tag_name(literal).is_ok())
        });
        if let Some(after) = rewritten {
            out.push(FileChange {
                file: relative(root, &path),
                path,
                before: Some(text),
                after: Some(after),
            });
        }
    }
    out
}
