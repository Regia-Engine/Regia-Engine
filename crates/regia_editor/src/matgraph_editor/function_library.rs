// SPDX-License-Identifier: MPL-2.0
//! The material function library (MAT-14, ADR-14967): the project's `.matfunc.ron` files that
//! set `expose_to_library`, grouped by category for the add-node search, and the edit of a
//! function's library metadata and optional inputs.
//!
//! A function file stores its categories in the one `category` string: entries are separated
//! by `;`, each is trimmed, empty ones are dropped, and `/` nests a group inside another
//! (`Texturing/Noise`). The library lists a function once under every category it names, and
//! under the uncategorized group (`""`) when it names none.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regia_matgraph::{FunctionInput, FunctionSource, MaterialFunction, Node, ParamValue};

use super::model::{DocMode, MatGraphDoc, valid_node_name};
use crate::graph_kit::search::fuzzy_score;

/// The most directory entries one library scan visits.
pub const SCAN_LIMIT: usize = 20_000;

/// The most functions one library holds.
pub const MAX_FUNCTIONS: usize = 2_000;

/// The separator between categories in a function's `category` string.
pub const CATEGORY_SEPARATOR: char = ';';

/// The categories of a `category` string: split on `;`, each segment of a `/` path trimmed,
/// empty segments and empty categories dropped, repeats removed, in their given order.
#[must_use]
pub fn parse_categories(category: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for entry in category.split(CATEGORY_SEPARATOR) {
        let path: Vec<&str> = entry
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if path.is_empty() {
            continue;
        }
        let joined = path.join("/");
        if !out.contains(&joined) {
            out.push(joined);
        }
    }
    out
}

/// The `category` string of a category list (normalized as [`parse_categories`]).
#[must_use]
pub fn format_categories<S: AsRef<str>>(categories: &[S]) -> String {
    let joined = categories
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(&CATEGORY_SEPARATOR.to_string());
    parse_categories(&joined).join("; ")
}

/// One function file of the library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryEntry {
    /// The function's name.
    pub name: String,
    /// The file, project-relative with `/` separators.
    pub path: String,
    /// The categories ([`parse_categories`]).
    pub categories: Vec<String>,
    /// The description (the search tooltip).
    pub description: String,
    /// Whether the search lists it.
    pub exposed: bool,
    /// The input names with whether each is optional.
    pub inputs: Vec<(String, bool)>,
    /// The output names.
    pub outputs: Vec<String>,
}

impl LibraryEntry {
    /// The entry of `function` read from project-relative `path`.
    #[must_use]
    pub fn of(function: &MaterialFunction, path: &str) -> Self {
        Self {
            name: function.name.clone(),
            path: path.replace('\\', "/"),
            categories: parse_categories(&function.category),
            description: function.description.clone(),
            exposed: function.expose_to_library,
            inputs: function
                .inputs
                .iter()
                .map(|i| (i.name.clone(), i.optional))
                .collect(),
            outputs: function.outputs.keys().cloned().collect(),
        }
    }
}

/// The function files under `root` (every one, exposed or not), sorted by path. Unreadable
/// or unparsable files are skipped; hidden directories and `target` are not entered. The scan
/// stops after [`SCAN_LIMIT`] directory entries or [`MAX_FUNCTIONS`] functions.
#[must_use]
pub fn scan(root: &Path) -> Vec<LibraryEntry> {
    let _span = tracing::info_span!("matgraph_library_scan").entered();
    let mut found: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    'walk: while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > SCAN_LIMIT || found.len() >= MAX_FUNCTIONS {
                break 'walk;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !name.starts_with('.') && name != "target" {
                    stack.push(path);
                }
            } else if name.ends_with(".matfunc.ron") {
                found.push(path);
            }
        }
    }
    let mut out: Vec<LibraryEntry> = found
        .into_iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let function = MaterialFunction::from_ron(&text).ok()?;
            let rel = path.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
            Some(LibraryEntry::of(&function, &rel))
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// What the add-node search lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaletteFilter {
    /// Built-in nodes and library functions.
    #[default]
    All,
    /// Built-in nodes only.
    Nodes,
    /// Library functions only.
    Functions,
}

impl PaletteFilter {
    /// Every filter with its protocol name, in toggle order.
    pub const ALL: [(Self, &'static str); 3] = [
        (Self::All, "all"),
        (Self::Nodes, "nodes"),
        (Self::Functions, "functions"),
    ];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(f, _)| *f == self)
            .map_or("all", |(_, n)| n)
    }

    /// Parses a protocol name.
    ///
    /// # Errors
    ///
    /// Unknown name.
    pub fn parse(name: &str) -> Result<Self, String> {
        Self::ALL
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(f, _)| *f)
            .ok_or_else(|| format!("unknown filter `{name}` (all, nodes, functions)"))
    }

    /// Whether built-in nodes are listed.
    #[must_use]
    pub fn nodes(self) -> bool {
        self != Self::Functions
    }

    /// Whether library functions are listed.
    #[must_use]
    pub fn functions(self) -> bool {
        self != Self::Nodes
    }
}

/// One category group of a library search: the category (`""` for uncategorized) and the
/// matching entries (indices into the library), best first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryGroup {
    /// The category path.
    pub category: String,
    /// Indices into the searched entries.
    pub entries: Vec<usize>,
}

/// The exposed entries matching `query` (on name, description and category; an empty query
/// matches all), grouped by category in category order with the uncategorized group last. A
/// function with several categories appears in each of their groups.
#[must_use]
pub fn search(entries: &[LibraryEntry], query: &str) -> Vec<LibraryGroup> {
    let _span = tracing::trace_span!("matgraph_library_search").entered();
    let mut scored: Vec<(i32, usize)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.exposed)
        .filter_map(|(i, e)| {
            let mut texts = vec![e.name.clone(), e.description.clone()];
            texts.extend(e.categories.iter().map(|c| format!("{c} {}", e.name)));
            texts
                .iter()
                .filter_map(|t| fuzzy_score(query, t))
                .max()
                .map(|s| (s, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(entries[a.1].name.cmp(&entries[b.1].name)));
    let mut categories: BTreeSet<&str> = BTreeSet::new();
    for (_, i) in &scored {
        categories.extend(entries[*i].categories.iter().map(String::as_str));
    }
    let mut groups: Vec<LibraryGroup> = categories
        .into_iter()
        .map(|category| LibraryGroup {
            category: category.to_string(),
            entries: scored
                .iter()
                .filter(|(_, i)| entries[*i].categories.iter().any(|c| c == category))
                .map(|(_, i)| *i)
                .collect(),
        })
        .collect();
    let loose: Vec<usize> = scored
        .iter()
        .filter(|(_, i)| entries[*i].categories.is_empty())
        .map(|(_, i)| *i)
        .collect();
    if !loose.is_empty() {
        groups.push(LibraryGroup {
            category: String::new(),
            entries: loose,
        });
    }
    groups
}

/// Adds a call of library function `entry` at `pos`: the graph references the file (reusing a
/// reference to the same file) and a `Call` node reads its first output. Returns the call node.
///
/// # Errors
///
/// The document is not a material graph, or the function has no outputs.
pub fn add_call(
    doc: &mut MatGraphDoc,
    entry: &LibraryEntry,
    pos: Option<[f32; 2]>,
) -> Result<String, String> {
    if !matches!(doc.mode, DocMode::Graph) {
        return Err(
            "library functions are added to a material graph (a function or an instance declares none)"
                .into(),
        );
    }
    let output = entry
        .outputs
        .first()
        .cloned()
        .ok_or_else(|| format!("the function `{}` has no outputs", entry.name))?;
    let existing = doc.graph.functions.iter().find_map(|(key, source)| match source {
        FunctionSource::File(path) if path.replace('\\', "/") == entry.path => Some(key.clone()),
        _ => None,
    });
    let key = match existing {
        Some(key) => key,
        None => {
            let base: String = entry
                .name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .take(56)
                .collect();
            let base = if valid_node_name(&base) {
                base
            } else {
                "function".into()
            };
            let key = std::iter::once(base.clone())
                .chain((2..).map(|n| format!("{base}_{n}")))
                .find(|k| !doc.graph.functions.contains_key(k))
                .unwrap_or(base);
            doc.graph
                .functions
                .insert(key.clone(), FunctionSource::File(entry.path.clone()));
            key
        }
    };
    let node = Node::Call {
        function: key,
        args: std::collections::BTreeMap::new(),
        output: (entry.outputs.len() > 1).then_some(output),
    };
    doc.add_node(None, node, pos)
}

/// A change to the open function's library metadata; `None` leaves a field as it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetaChange {
    /// List the function in the add-node search.
    pub expose: Option<bool>,
    /// The categories (normalized as [`parse_categories`]).
    pub categories: Option<Vec<String>>,
    /// The description.
    pub description: Option<String>,
    /// Per input: (name, optional, preview default; `None` clears the default).
    pub inputs: Vec<(String, bool, Option<ParamValue>)>,
}

/// Applies `change` to the open function's metadata.
///
/// # Errors
///
/// The document is not a function, an input name it does not have, or a preview default that
/// does not match the input's type.
pub fn set_meta(doc: &mut MatGraphDoc, change: &MetaChange) -> Result<(), String> {
    let DocMode::Function(meta) = &mut doc.mode else {
        return Err("only a material function has library metadata: open a .matfunc.ron".into());
    };
    if let Some(expose) = change.expose {
        meta.expose_to_library = expose;
    }
    if let Some(categories) = &change.categories {
        meta.category = format_categories(categories);
    }
    if let Some(description) = &change.description {
        meta.description.clone_from(description);
    }
    for (name, optional, default) in &change.inputs {
        let names = meta
            .inputs
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let input: &mut FunctionInput = meta
            .inputs
            .iter_mut()
            .find(|i| i.name == *name)
            .ok_or_else(|| format!("the function has no input `{name}` (it has: {names})"))?;
        if let Some(value) = default
            && value.value_type() != input.ty
        {
            return Err(format!(
                "the preview default of `{name}` must be a {:?}, not a {:?}",
                input.ty,
                value.value_type()
            ));
        }
        input.optional = *optional;
        input.default.clone_from(default);
    }
    Ok(())
}
