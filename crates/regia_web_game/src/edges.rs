// SPDX-License-Identifier: MPL-2.0
//! The browser graph's native-edge audit (spec 141 §§ 2.1, 11, ADR-11334).
//!
//! The audit reads `cargo tree --target wasm32-unknown-unknown --prefix depth` output (normal and build
//! edges of the selected browser graph) and refuses crates that cannot belong in a browser game: the
//! editor and cooking pipeline, dynamic library loading, blocking sockets and file watchers, the native
//! launcher and crash tooling, and native C/assembly build chains. Every finding names the dependency
//! chain from the root, so the diagnostic says *why* a crate is reachable. Cargo resolves features per
//! target, so the same graph built natively may still contain these crates; only the wasm graph is
//! audited here.
//!
//! Each [`EdgeRule`] matches crate names; [`ALLOWED`] lists exceptions with the reason they are safe on
//! wasm. The list is reviewed, never grown to make an audit pass without a reason.

/// What kind of native edge a rule refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeKind {
    /// Editor, cooking pipeline or other desktop-only tool crates.
    EditorPipeline,
    /// Dynamic library loading (hot reload, native extensions).
    DylibLoading,
    /// Blocking sockets, OS event polling or filesystem watchers.
    BlockingIo,
    /// The native launcher, CLI, crash capture or other process-level tooling.
    NativeLauncher,
    /// A native C/C++/assembly build chain or system library binding.
    NativeBuild,
}

impl EdgeKind {
    /// A short lowercase label for diagnostics.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::EditorPipeline => "editor/pipeline",
            Self::DylibLoading => "dylib loading",
            Self::BlockingIo => "blocking socket/fs",
            Self::NativeLauncher => "native launcher",
            Self::NativeBuild => "native C/assembly build",
        }
    }
}

/// One refused crate name (exact match) or name suffix (when it starts with `-`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeRule {
    /// The crate name, or a `-suffix` pattern such as `-sys`.
    pub pattern: &'static str,
    /// The kind of edge.
    pub kind: EdgeKind,
}

const fn rule(pattern: &'static str, kind: EdgeKind) -> EdgeRule {
    EdgeRule { pattern, kind }
}

/// The refused crates.
pub const RULES: &[EdgeRule] = &[
    rule("regia_editor", EdgeKind::EditorPipeline),
    rule("regia_asset_pipeline", EdgeKind::EditorPipeline),
    rule("regia_configurator", EdgeKind::EditorPipeline),
    rule("egui_dock", EdgeKind::EditorPipeline),
    rule("regia_dylib", EdgeKind::DylibLoading),
    rule("regia_dylib_platform", EdgeKind::DylibLoading),
    rule("libloading", EdgeKind::DylibLoading),
    rule("dlopen2", EdgeKind::DylibLoading),
    rule("mio", EdgeKind::BlockingIo),
    rule("socket2", EdgeKind::BlockingIo),
    rule("polling", EdgeKind::BlockingIo),
    rule("async-io", EdgeKind::BlockingIo),
    rule("notify", EdgeKind::BlockingIo),
    rule("inotify", EdgeKind::BlockingIo),
    rule("quinn-udp", EdgeKind::BlockingIo),
    rule("tokio", EdgeKind::BlockingIo),
    rule("memmap2", EdgeKind::BlockingIo),
    rule("regia", EdgeKind::NativeLauncher),
    rule("regia_cli", EdgeKind::NativeLauncher),
    rule("regia_crash", EdgeKind::NativeLauncher),
    rule("regia_steam", EdgeKind::NativeLauncher),
    rule("regia_xr", EdgeKind::NativeLauncher),
    rule("regia_agent", EdgeKind::NativeLauncher),
    rule("crash-handler", EdgeKind::NativeLauncher),
    rule("minidumper", EdgeKind::NativeLauncher),
    rule("cc", EdgeKind::NativeBuild),
    rule("cmake", EdgeKind::NativeBuild),
    rule("bindgen", EdgeKind::NativeBuild),
    rule("pkg-config", EdgeKind::NativeBuild),
    rule("vcpkg", EdgeKind::NativeBuild),
    rule("nasm-rs", EdgeKind::NativeBuild),
    rule("-sys", EdgeKind::NativeBuild),
];

/// Crates a rule would match that are safe on wasm, with the reason.
pub const ALLOWED: &[(&str, &str)] = &[
    (
        "js-sys",
        "wasm-bindgen's JavaScript bindings: generated Rust, no native code",
    ),
    (
        "web-sys",
        "wasm-bindgen's Web API bindings: generated Rust, no native code",
    ),
    (
        "dirs-sys",
        "OS path lookups in pure Rust (`build = false`); on wasm32 it has no platform dependency and `dirs` returns None",
    ),
];

/// One refused crate and the chain that reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeFinding {
    /// The refused crate.
    pub krate: String,
    /// The rule's kind.
    pub kind: EdgeKind,
    /// Crate names from the root to the refused crate.
    pub chain: Vec<String>,
}

impl std::fmt::Display for EdgeFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "web_unsupported: `{}` ({}) reached via {}",
            self.krate,
            self.kind.label(),
            self.chain.join(" -> ")
        )
    }
}

/// The rule refusing `name`, unless [`ALLOWED`] lists it.
#[must_use]
pub fn refusing_rule(name: &str) -> Option<&'static EdgeRule> {
    if ALLOWED.iter().any(|(allowed, _)| *allowed == name) {
        return None;
    }
    RULES.iter().find(|rule| match rule.pattern.strip_prefix('-') {
        Some(_) => name.ends_with(rule.pattern),
        None => name == rule.pattern,
    })
}

/// A malformed `cargo tree --prefix depth` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeParseError {
    /// 1-based line number.
    pub line: usize,
    /// The offending text.
    pub text: String,
}

impl std::fmt::Display for TreeParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cargo tree line {}: unexpected {:?}", self.line, self.text)
    }
}

impl std::error::Error for TreeParseError {}

/// One parsed crate row: depth and name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    /// Depth below the root (0 = root).
    pub depth: usize,
    /// Crate name.
    pub name: String,
}

/// Parses `cargo tree --prefix depth` output. Section headers (`[build-dependencies]`) and blank lines
/// are skipped; a depth that jumps by more than one level is an error.
pub fn parse_tree(text: &str) -> Result<Vec<TreeRow>, TreeParseError> {
    let mut rows = Vec::new();
    let mut previous: Option<usize> = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let error = || TreeParseError {
            line: index + 1,
            text: line.to_owned(),
        };
        if digits == 0 {
            return Err(error());
        }
        let depth: usize = line[..digits].parse().map_err(|_| error())?;
        let rest = &line[digits..];
        if rest.starts_with('[') {
            continue;
        }
        let name = rest.split_whitespace().next().ok_or_else(error)?;
        let nested = match previous {
            None => depth == 0,
            Some(previous) => depth <= previous + 1,
        };
        if !nested {
            return Err(error());
        }
        previous = Some(depth);
        rows.push(TreeRow {
            depth,
            name: name.to_owned(),
        });
    }
    Ok(rows)
}

/// Every refused crate below the root in `rows`, each with the chain from the root. A crate reached by
/// several chains is reported once, with the first chain in tree order.
#[must_use]
pub fn audit(rows: &[TreeRow]) -> Vec<EdgeFinding> {
    let mut stack: Vec<&str> = Vec::new();
    let mut findings: Vec<EdgeFinding> = Vec::new();
    for row in rows {
        stack.truncate(row.depth);
        stack.push(&row.name);
        // The root is the package under audit, not an edge.
        if row.depth == 0 {
            continue;
        }
        if let Some(rule) = refusing_rule(&row.name)
            && !findings.iter().any(|finding| finding.krate == row.name)
        {
            findings.push(EdgeFinding {
                krate: row.name.clone(),
                kind: rule.kind,
                chain: stack.iter().map(|name| (*name).to_owned()).collect(),
            });
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE: &str = "0regia_web_game v0.7.0 (/w/crates/regia_web_game)\n\
                        1regia_core v0.7.0 (/w/crates/regia_core)\n\
                        2glam v0.33.0\n\
                        1regia_platform v0.7.0 (/w/crates/regia_platform)\n\
                        2zstd v0.13.0\n\
                        3zstd-sys v2.0.0\n\
                        2[build-dependencies]\n\
                        2cc v1.2.0\n\
                        1js-sys v0.3.106\n\
                        1regia_core v0.7.0 (/w/crates/regia_core) (*)\n";

    #[test]
    fn findings_name_the_chain_and_allowed_crates_pass() {
        let rows = parse_tree(TREE).map_err(|e| e.to_string());
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => panic!("{error}"),
        };
        let findings = audit(&rows);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert_eq!(findings[0].krate, "zstd-sys");
        assert_eq!(
            findings[0].chain,
            vec!["regia_web_game", "regia_platform", "zstd", "zstd-sys"]
        );
        assert_eq!(findings[1].krate, "cc");
        assert_eq!(findings[1].chain, vec!["regia_web_game", "regia_platform", "cc"]);
        assert!(
            findings[1]
                .to_string()
                .starts_with("web_unsupported: `cc` (native C/assembly build) reached via regia_web_game")
        );
    }

    #[test]
    fn exact_names_do_not_match_prefixes() {
        assert!(refusing_rule("regia_core").is_none());
        assert!(refusing_rule("regia").is_some());
        assert!(refusing_rule("mio").is_some());
        assert!(refusing_rule("miow").is_none());
        assert!(refusing_rule("web-sys").is_none());
        assert!(refusing_rule("zstd-sys").is_some());
        assert!(refusing_rule("dirs-sys").is_none());
    }

    #[test]
    fn malformed_trees_are_errors() {
        assert!(parse_tree("regia_web_game v0.7.0\n").is_err());
        assert!(parse_tree("0a v1\n2b v1\n").is_err());
        assert!(parse_tree("1a v1\n").is_err());
    }
}
