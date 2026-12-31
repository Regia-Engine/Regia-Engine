// SPDX-License-Identifier: MPL-2.0
//! The page pack: a browser game package that ships one cooked scene for a web page (ADR-17446,
//! `book/agents/web-page-pack.md`).
//!
//! `[web.page]` in `Regia.toml` names a scene and its cooked files. The package then also holds:
//!
//! ```text
//! regia-web-scene.json            the scene index (`web-scene` v1, `regia_asset::web::WebPageScene`)
//! packs/<stem>-<hash>.fpak.c00000 the cooked files, split into chunk files
//! ```
//!
//! and its host recipes carry the headers that make the page cross-origin isolated.

use std::collections::{BTreeMap, BTreeSet};

use regia_asset::web::{WEB_SCENE_FILE, WEB_SCENE_PACK_DIR, WebPageScene, WebSceneError, WebSceneSource};
use serde::Deserialize;

use super::{FileRecord, HeaderRule, PackRef, WebPackageError, headers_for};

/// Header and value pairs that make a page cross-origin isolated (HTML Standard, "Cross-origin
/// opener policies" and "Embedder policies") and let the package's own files load into it (Fetch
/// Standard, "Cross-Origin-Resource-Policy header").
pub const ISOLATION_HEADERS: &[(&str, &str)] = &[
    ("Cross-Origin-Opener-Policy", "same-origin"),
    ("Cross-Origin-Embedder-Policy", "require-corp"),
    ("Cross-Origin-Resource-Policy", "same-origin"),
];

/// First bytes of a cooked web geometry pack (`.vgpack`, ADR-15788).
const GEOMETRY_MAGIC: &[u8] = b"VGPK";

/// `[web.page]` in `Regia.toml`: the scene a page pack ships.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageConfig {
    /// Scene name: letters, digits, `.`, `_` and `-`.
    pub name: String,
    /// Path of the scene asset inside the cooked files.
    pub scene: String,
    /// Cooked `.fpak` files, relative to the project.
    pub packs: Vec<String>,
    /// Cooked `.vgpack` files, relative to the project; shipped without being read.
    #[serde(default)]
    pub geometry: Vec<String>,
    /// Asset paths, or folders ending in `/`, that load before the scene is shown.
    #[serde(default)]
    pub startup: Vec<String>,
}

/// One cooked file `[web.page]` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSource {
    /// Path relative to the project, `/` separators. The game asks for a `.vgpack` by it.
    pub path: String,
    /// File name without its extension.
    pub stem: String,
    /// True for a `.vgpack`.
    pub geometry: bool,
}

impl PageSource {
    /// File name of the whole file while the package is staged, before it is split.
    #[must_use]
    pub fn staged_name(&self) -> String {
        format!("{}.{}", self.stem, self.extension())
    }

    fn extension(&self) -> &'static str {
        if self.geometry { "vgpack" } else { "fpak" }
    }
}

/// A scene index with the chunk files it describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagePack {
    /// The index, written as [`WEB_SCENE_FILE`].
    pub scene: WebPageScene,
    /// Chunk files by package-relative path.
    pub chunks: BTreeMap<String, Vec<u8>>,
}

impl PagePack {
    /// Package-relative paths a page fetches before it shows the scene: the index and the chunks of
    /// the startup closure.
    #[must_use]
    pub fn eager_files(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self
            .scene
            .startup_chunk_files()
            .into_iter()
            .map(|name| format!("{WEB_SCENE_PACK_DIR}/{name}"))
            .collect();
        out.insert(WEB_SCENE_FILE.to_owned());
        out
    }
}

fn config_error(detail: String) -> WebPackageError {
    WebPackageError::new("web_config_invalid", format!("[web.page] {detail}"))
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl PageConfig {
    /// The cooked files, in the order the config names them.
    ///
    /// # Errors
    ///
    /// `web_config_invalid` for a name that is not a plain file name, no `packs`, a path that is
    /// absolute or leaves the project, a wrong extension, or two files with one name.
    pub fn sources(&self) -> Result<Vec<PageSource>, WebPackageError> {
        if !is_plain_name(&self.name) {
            return Err(config_error(format!(
                "name = {:?}: use letters, digits, '.', '_' and '-'",
                self.name
            )));
        }
        if self.packs.is_empty() {
            return Err(config_error("packs is empty: name at least one .fpak".to_owned()));
        }
        let mut out: Vec<PageSource> = Vec::new();
        for (path, geometry) in self
            .packs
            .iter()
            .map(|p| (p, false))
            .chain(self.geometry.iter().map(|p| (p, true)))
        {
            let inside =
                !path.contains(['\\', ':']) && path.split('/').all(|part| !matches!(part, "" | "." | ".."));
            if !inside {
                return Err(config_error(format!(
                    "{path:?}: give a path inside the project with '/' separators"
                )));
            }
            let extension = if geometry { ".vgpack" } else { ".fpak" };
            let file = path.rsplit('/').next().unwrap_or(path);
            let stem = file
                .strip_suffix(extension)
                .filter(|stem| is_plain_name(stem))
                .ok_or_else(|| config_error(format!("{path:?}: expected a plain *{extension} file name")))?;
            let source = PageSource {
                path: path.clone(),
                stem: stem.to_owned(),
                geometry,
            };
            if out.iter().any(|s| s.staged_name() == source.staged_name()) {
                return Err(config_error(format!("two files are called {file}")));
            }
            out.push(source);
        }
        Ok(out)
    }

    /// Indexes the cooked files and splits them into chunk files. A chunk's name carries the first
    /// 16 hex digits of its cooked file's BLAKE3 hash, so `packs/` can be cached forever.
    ///
    /// # Errors
    ///
    /// `web_page_scene_missing` when no file holds the scene, `web_page_invalid` for anything else
    /// the scene index refuses.
    pub fn pack(&self, files: &[(PageSource, Vec<u8>)]) -> Result<PagePack, WebPackageError> {
        let refused = |e: String| WebPackageError::new("web_page_invalid", e);
        for (source, bytes) in files {
            if source.geometry && !bytes.starts_with(GEOMETRY_MAGIC) {
                return Err(WebPackageError::new(
                    "web_page_invalid",
                    format!("{} is not a cooked .vgpack", source.path),
                ));
            }
        }
        let names: Vec<String> = files
            .iter()
            .map(|(source, bytes)| {
                let hash = super::blake3_hex(bytes);
                format!("{}-{}.{}", source.stem, &hash[..16], source.extension())
            })
            .collect();
        let sources: Vec<WebSceneSource<'_>> = files
            .iter()
            .zip(&names)
            .map(|((source, bytes), file)| {
                if source.geometry {
                    WebSceneSource::Geometry {
                        file,
                        path: &source.path,
                        bytes,
                    }
                } else {
                    WebSceneSource::Pak { file, bytes }
                }
            })
            .collect();
        let scene = WebPageScene::build(&self.name, &self.scene, &sources, &self.startup).map_err(|e| {
            if matches!(e, WebSceneError::Missing(_)) {
                let hint = if self.scene.ends_with(".level.ron") {
                    "`regia cook` does not pack level files; name a cooked scene such as assets/scenes/beach.glb#prefab/model"
                } else {
                    "name an asset by its path in the cooked files"
                };
                WebPackageError::new("web_page_scene_missing", format!("{e}: {hint}"))
            } else {
                refused(e.to_string())
            }
        })?;
        let mut chunks = BTreeMap::new();
        for ((_, bytes), file) in files.iter().zip(&names) {
            let Some(index) = scene.packs.iter().find(|p| p.file == *file) else {
                continue;
            };
            for (name, chunk) in index
                .split_chunk_files(bytes)
                .map_err(|e| refused(e.to_string()))?
            {
                chunks.insert(format!("{WEB_SCENE_PACK_DIR}/{name}"), chunk.to_vec());
            }
        }
        Ok(PagePack { scene, chunks })
    }
}

/// The cooked file and chunk number of a chunk file name: `<file>.c<5 digits>`.
#[must_use]
pub fn split_chunk_name(path: &str) -> Option<(&str, u32)> {
    let (file, number) = path.rsplit_once(".c")?;
    (number.len() == 5 && number.bytes().all(|b| b.is_ascii_digit()))
        .then(|| number.parse().ok())
        .flatten()
        .map(|number| (file, number))
}

/// Whether `path` is a chunk file of a page pack: `packs/<file>.c<5 digits>`. A chunk ships without
/// an encoded copy, so its transfer size is its size on disk.
#[must_use]
pub fn is_chunk_file(path: &str) -> bool {
    path.starts_with("packs/") && split_chunk_name(path).is_some()
}

/// The header rules of a page pack: the types and encodings of [`super::header_rules`] plus
/// [`ISOLATION_HEADERS`] on every file. No path gets one header from two rules, because some hosts
/// join the values of a repeated header instead of taking the last.
#[must_use]
pub fn page_header_rules() -> Vec<HeaderRule> {
    let mut rules = super::header_rules();
    for rule in &mut rules {
        if rule.pattern == "/*" {
            rule.headers.retain(|(name, _)| name != "Cache-Control");
            rule.headers.extend(
                ISOLATION_HEADERS
                    .iter()
                    .map(|(n, v)| ((*n).to_owned(), (*v).to_owned())),
            );
        } else if rule.pattern != "/packs/*" {
            rule.headers
                .push(("Cache-Control".to_owned(), "no-cache".to_owned()));
        }
    }
    rules.push(HeaderRule::new("/", &[("Cache-Control", "no-cache")]));
    rules
}

/// Whether the rules isolate the page (a rule sends `Cross-Origin-Embedder-Policy`).
#[must_use]
pub fn is_isolated(rules: &[HeaderRule]) -> bool {
    rules
        .iter()
        .flat_map(|rule| &rule.headers)
        .any(|(name, _)| name.eq_ignore_ascii_case("Cross-Origin-Embedder-Policy"))
}

/// Checks that every file, and the package root, gets every [`ISOLATION_HEADERS`] value. One file
/// without them is blocked by the browser, or leaves the page without isolation.
///
/// # Errors
///
/// `web_headers_invalid` listing every missing header.
pub fn check_isolation(rules: &[HeaderRule], files: &[FileRecord]) -> Result<(), WebPackageError> {
    let mut problems = Vec::new();
    for path in files
        .iter()
        .map(|f| format!("/{}", f.path))
        .chain(["/".to_owned()])
    {
        let headers = headers_for(rules, &path);
        for (name, value) in ISOLATION_HEADERS {
            if headers.get(&name.to_ascii_lowercase()).map(String::as_str) != Some(*value) {
                problems.push(format!("{path}: {name}: {value} missing"));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(WebPackageError::new("web_headers_invalid", problems.join("; ")))
    }
}

/// Problems between the scene index, the manifest's file and pack lists and the `packs/` files: every chunk the index
/// names is listed with the same hash, and no other pack file ships. Empty for a package without a
/// scene index.
pub(super) fn scene_problems(
    files: &[FileRecord],
    packs: &[PackRef],
    read: &dyn Fn(&str) -> std::io::Result<Vec<u8>>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let listed: BTreeMap<&str, &FileRecord> = files.iter().map(|f| (f.path.as_str(), f)).collect();
    for pack in packs {
        if !listed
            .get(pack.path.as_str())
            .is_some_and(|f| f.blake3 == pack.blake3 && f.bytes == pack.bytes)
        {
            problems.push(format!("{}: packs entry differs from its file record", pack.path));
        }
    }
    if !listed.contains_key(WEB_SCENE_FILE) {
        return problems;
    }
    let scene = read(WEB_SCENE_FILE)
        .map_err(|e| e.to_string())
        .and_then(|bytes| String::from_utf8(bytes).map_err(|e| e.to_string()))
        .and_then(|text| WebPageScene::parse(&text).map_err(|e| e.to_string()));
    let scene = match scene {
        Ok(scene) => scene,
        Err(e) => {
            problems.push(format!("{WEB_SCENE_FILE}: {e}"));
            return problems;
        }
    };
    let mut named = BTreeSet::new();
    for pack in &scene.packs {
        for (i, hash) in (0..).zip(&pack.chunks) {
            let path = format!("{WEB_SCENE_PACK_DIR}/{}", pack.chunk_file_name(i));
            if listed.get(path.as_str()).is_none_or(|f| f.blake3 != *hash) {
                problems.push(format!(
                    "{path}: missing, or not the chunk {WEB_SCENE_FILE} names"
                ));
            }
            named.insert(path);
        }
    }
    let prefix = format!("{WEB_SCENE_PACK_DIR}/");
    for path in listed.keys().filter(|p| p.starts_with(&prefix)) {
        if !named.contains(*path) {
            problems.push(format!("{path}: not named by {WEB_SCENE_FILE}"));
        }
    }
    problems
}
