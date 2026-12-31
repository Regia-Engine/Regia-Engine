// SPDX-License-Identifier: MPL-2.0
//! Editor design token loader, hot-reload registry and agent protocol surface (ADR-15346).
//!
//! Built-in editor brand themes (`Piercing Graphite`, `AMOLED Night`, `Paper`, `High contrast`)
//! load from `crates/regia_style/assets/themes/regia-brand.tokens.ron`, using the same three-tier
//! [`DesignTokenFile`] model (`primitives` -> `semantic` aliases -> `modes`) that game-UI themes
//! use in `regia_ui::design_tokens`.
//!
//! [`DesignTokenRegistry`] keeps every loaded `.tokens.ron` theme in the editor world, watches
//! disk-backed token files for changes (hot-reloading valid edits and keeping the last good token
//! set when an edit fails to parse or resolve), and backs the `editor.theme_tokens` and
//! `editor.theme_contrast_report` agent methods (`book/agents/design-tokens.md`).
//! `editor.theme_set_accent` gives a loaded theme one accent seed; the accent roles are derived from
//! it by `regia_ui::theme_accent` (ADR-16753).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use egui::Color32;
use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
pub use regia_style::brand::{BRAND_THEME_NAME, BUILTIN_BRAND_TOKENS_RON, builtin_brand_tokens};
pub use regia_style::metrics::ThemeMetrics;
use regia_ui::UiColor;
use regia_ui::design_tokens::{
    ContrastCheckRow, ContrastLevel, ContrastReport, DESIGN_TOKENS_SUFFIX, DesignTokenError, DesignTokenFile,
    ResolvedDesignToken, ResolvedMode, TokenTier, UiThemeTokens,
};
use regia_ui::theme_accent;
use serde_json::{Value, json};

use crate::theme::{
    AccentTokens, DATA_KIND_DEFAULTS, FontSet, FontToken, OverlayTokens, ThemeTokens, WidgetTokens,
};
use crate::viewport_agent::Handler;

/// Name of the built-in game-UI token theme.
pub const UI_THEME_NAME: &str = "regia-ui";

/// Default hot-reload poll interval in editor frames (matches `regia_ui`'s theme watcher).
pub const DEFAULT_HOT_RELOAD_POLL_FRAMES: u64 = 30;

/// Resolves a mode of [`builtin_brand_tokens`] (`"dark"`, `"amoled"`, `"light"`, `"high-contrast"`)
/// into [`ThemeTokens`].
///
/// Each mode is resolved once and cached: resolving builds the whole token table (a few thousand
/// allocations), and [`ThemeTokens::regia_default`] reaches this from per-frame panel code.
#[must_use]
pub fn resolve_brand_mode(mode: &str) -> ThemeTokens {
    static MODES: OnceLock<BTreeMap<String, ThemeTokens>> = OnceLock::new();
    let modes = MODES.get_or_init(|| {
        builtin_brand_tokens()
            .mode_names()
            .into_iter()
            .map(|name| {
                let tokens = resolve_brand_mode_uncached(&name);
                (name, tokens)
            })
            .collect()
    });
    match modes.get(mode) {
        Some(tokens) => tokens.clone(),
        None => resolve_brand_mode_uncached(mode),
    }
}

fn resolve_brand_mode_uncached(mode: &str) -> ThemeTokens {
    let fallback = ThemeTokens::regia_classic();
    match builtin_brand_tokens().resolve_mode(Some(mode)) {
        Ok(resolved) => theme_tokens_from_resolved(&resolved, &fallback),
        Err(err) => {
            tracing::error!(mode, %err, "failed to resolve built-in brand token mode");
            fallback
        }
    }
}

/// Converts a resolved [`ResolvedMode`] from any `.tokens.ron` file into editor [`ThemeTokens`].
#[must_use]
pub fn theme_tokens_from_resolved(resolved: &ResolvedMode, fallback: &ThemeTokens) -> ThemeTokens {
    let color = |keys: &[&str], default: Color32| -> Color32 {
        keys.iter()
            .find_map(|key| resolved.srgb8(key))
            .map_or(default, regia_style::controls::color32)
    };

    let text = color(&["text.primary", "color.text"], fallback.text);
    let muted = color(&["text.muted", "color.text-muted"], fallback.muted);
    let signal = color(&["accent.signal", "color.accent"], fallback.signal);
    let warn = color(&["status.warn", "color.warning"], fallback.warn);
    let error = color(&["status.danger", "color.danger"], fallback.error);

    let selection_outline = color(&["overlay.selection_outline"], fallback.overlay.selection_outline);
    let selection_hover_default = if resolved.srgb8("overlay.selection_outline").is_some() {
        selection_outline
    } else {
        fallback.overlay.selection_hover
    };
    let overlay = OverlayTokens {
        grid_major: color(&["overlay.grid_major"], fallback.overlay.grid_major),
        grid_minor: color(&["overlay.grid_minor"], fallback.overlay.grid_minor),
        selection_outline,
        bounds: color(&["overlay.bounds"], fallback.overlay.bounds),
        icon_light: color(&["overlay.icon_light"], fallback.overlay.icon_light),
        icon_camera: color(&["overlay.icon_camera"], fallback.overlay.icon_camera),
        icon_decal: color(&["overlay.icon_decal"], fallback.overlay.icon_decal),
        icon_audio: color(&["overlay.icon_audio"], fallback.overlay.icon_audio),
        gizmo_x: color(&["overlay.gizmo_x"], fallback.overlay.gizmo_x),
        gizmo_y: color(&["overlay.gizmo_y"], fallback.overlay.gizmo_y),
        gizmo_z: color(&["overlay.gizmo_z"], fallback.overlay.gizmo_z),
        gizmo_ring: color(&["overlay.gizmo_ring"], fallback.overlay.gizmo_ring),
        audio_min: color(&["overlay.audio_min"], fallback.overlay.audio_min),
        audio_max: color(&["overlay.audio_max"], fallback.overlay.audio_max),
        audio_cone: color(&["overlay.audio_cone"], fallback.overlay.audio_cone),
        reverb_zone: color(&["overlay.reverb_zone"], fallback.overlay.reverb_zone),
        selection_hover: color(&["overlay.selection_hover"], selection_hover_default),
        selection_locked: color(&["overlay.selection_locked"], fallback.overlay.selection_locked),
        gizmo_hover: color(&["overlay.gizmo_hover"], fallback.overlay.gizmo_hover),
        agent_presence: color(&["overlay.agent_presence"], fallback.overlay.agent_presence),
        gizmo_size: resolved
            .number("overlay.gizmo_size")
            .filter(|v| v.is_finite())
            .map_or(fallback.overlay.gizmo_size, |v| {
                v.clamp(
                    *crate::theme::GIZMO_SIZE_RANGE.start(),
                    *crate::theme::GIZMO_SIZE_RANGE.end(),
                )
            }),
        gizmo_opacity: resolved
            .number("overlay.gizmo_opacity")
            .filter(|v| v.is_finite())
            .map_or(fallback.overlay.gizmo_opacity, |v| {
                v.clamp(
                    *crate::theme::GIZMO_OPACITY_RANGE.start(),
                    *crate::theme::GIZMO_OPACITY_RANGE.end(),
                )
            }),
    };

    let widgets = WidgetTokens {
        idle: color(&["widget.idle", "color.surface-raised"], fallback.widgets.idle),
        hover: color(&["widget.hover", "color.surface-overlay"], fallback.widgets.hover),
        pressed: color(
            &["widget.pressed", "color.surface-sunken"],
            fallback.widgets.pressed,
        ),
        open: color(
            &["widget.open", "widget.hover", "color.surface-overlay"],
            fallback.widgets.open,
        ),
        button_text: color(&["widget.button_text", "text.primary"], text),
        hover_text: color(&["widget.hover_text", "text.primary"], text),
        open_text: color(&["widget.open_text", "text.primary"], text),
        hover_line: color(&["border.hover", "color.border-strong"], muted),
        link: color(&["accent.link", "accent.signal"], signal),
        code: color(
            &["surface.code", "surface.well", "color.surface-sunken"],
            fallback.widgets.code,
        ),
        edge: color(&["border.edge", "color.border-strong"], fallback.widgets.edge),
    };

    let accents = AccentTokens {
        active: color(&["accent.active", "accent.signal"], signal),
        select: color(&["accent.select", "accent.signal"], signal),
        alert: color(&["status.alert", "status.danger"], error),
        ok: color(&["status.success", "color.success"], fallback.accents.ok),
        unsaved: color(&["status.unsaved", "status.warn"], warn),
        error_text: color(&["status.error_text", "status.danger"], error),
        log_error: color(&["status.log_error", "status.danger"], error),
        log_warn: color(&["status.log_warn", "status.warn"], warn),
        log_info: color(&["status.log_info", "status.info"], fallback.accents.log_info),
        play_mode: color(&["play.mode", "status.warn"], warn),
        play_server: color(&["play.server"], fallback.accents.play_server),
        play_clients: [
            color(&["play.client.1"], fallback.accents.play_clients[0]),
            color(&["play.client.2"], fallback.accents.play_clients[1]),
            color(&["play.client.3"], fallback.accents.play_clients[2]),
            color(&["play.client.4"], fallback.accents.play_clients[3]),
        ],
    };

    let data_kinds = [
        color(&["data_kind.points"], DATA_KIND_DEFAULTS[0]),
        color(&["data_kind.table"], DATA_KIND_DEFAULTS[1]),
        color(&["data_kind.spline"], DATA_KIND_DEFAULTS[2]),
        color(&["data_kind.polygon"], DATA_KIND_DEFAULTS[3]),
        color(&["data_kind.shape"], DATA_KIND_DEFAULTS[4]),
        color(&["data_kind.ground"], DATA_KIND_DEFAULTS[5]),
        color(&["data_kind.mask"], DATA_KIND_DEFAULTS[6]),
        color(&["data_kind.mesh"], DATA_KIND_DEFAULTS[7]),
        color(&["data_kind.plant_skeleton"], DATA_KIND_DEFAULTS[8]),
        color(&["data_kind.plant_mesh"], DATA_KIND_DEFAULTS[9]),
    ];

    let font_slot = |key: &str, default: Option<FontToken>| -> Option<FontToken> {
        match resolved.text(key) {
            Some(name) if !name.trim().is_empty() => Some(FontToken::named(name)),
            _ => default,
        }
    };
    let brand_fonts = FontSet::brand();
    let fonts = FontSet {
        proportional: font_slot("font.proportional", brand_fonts.proportional),
        monospace: font_slot("font.monospace", brand_fonts.monospace),
        display: font_slot("font.display", brand_fonts.display),
        prose: font_slot("font.prose", brand_fonts.prose),
    };

    ThemeTokens {
        ground: color(&["surface.ground", "color.bg"], fallback.ground),
        raised: color(&["surface.raised", "color.surface-raised"], fallback.raised),
        panel: color(&["surface.panel", "color.surface"], fallback.panel),
        well: color(&["surface.well", "color.surface-sunken"], fallback.well),
        line: color(&["border.line", "color.border"], fallback.line),
        shade: color(
            &["surface.shade", "surface.panel", "color.surface-sunken"],
            fallback.shade,
        ),
        muted,
        strong: color(&["text.strong", "text.primary"], text),
        text,
        signal,
        on_signal: color(&["accent.on_signal", "color.on-accent"], fallback.on_signal),
        warn,
        error,
        lit_edge: color(&["surface.lit_edge"], fallback.lit_edge),
        overlay,
        widgets,
        accents,
        fonts,
        flat: resolved.bool_flag("chrome.flat").unwrap_or(true),
        data_kinds,
        metrics: ThemeMetrics::from_resolved(resolved, ThemeMetrics::brand_default()),
    }
}

/// Maps an `appearance.theme` editor preference choice to its `(theme_name, mode)` in
/// [`DesignTokenRegistry`], when it refers to a built-in brand mode.
#[must_use]
pub fn brand_mode_for_choice(choice: &str) -> Option<&'static str> {
    match choice {
        "default" => Some("dark"),
        crate::theme::AMOLED_NIGHT => Some("amoled"),
        crate::theme::PAPER => Some("light"),
        crate::theme::HIGH_CONTRAST => Some("high-contrast"),
        _ => None,
    }
}

/// Metadata tracked for one watched `.tokens.ron` file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedTokenFile {
    /// Absolute or project-relative path on disk.
    pub path: PathBuf,
    /// Theme name declared in the file.
    pub theme: String,
    /// Last observed modification timestamp.
    pub mtime: Option<SystemTime>,
    /// Last observed file length in bytes.
    pub len: u64,
    /// Last observed BLAKE3 content hash.
    pub hash: [u8; 32],
    /// Number of successful loads since registration.
    pub loads: u64,
    /// Most recent reload error, if the last attempt failed (last good tokens are kept).
    pub last_error: Option<String>,
}

/// Outcome of polling one watched `.tokens.ron` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadEvent {
    /// The file changed on disk, parsed and resolved cleanly, and replaced the stored theme.
    Reloaded {
        /// Theme name.
        theme: String,
        /// Source file path.
        path: PathBuf,
        /// Registry revision after the reload.
        revision: u64,
    },
    /// The file changed on disk but failed to parse or resolve; previous good tokens stayed live.
    Failed {
        /// Theme name.
        theme: String,
        /// Source file path.
        path: PathBuf,
        /// Diagnostic error message.
        error: String,
    },
}

/// World resource holding every loaded [`DesignTokenFile`] (built-in brand, built-in game-UI, and
/// any watched `.tokens.ron` files on disk) with hot-reload tracking.
#[derive(Resource, Debug, Clone)]
pub struct DesignTokenRegistry {
    themes: BTreeMap<String, DesignTokenFile>,
    watched: BTreeMap<PathBuf, WatchedTokenFile>,
    scanned_dirs: Vec<PathBuf>,
    /// Active editor token theme name (default `"regia-brand"`).
    pub active_theme: String,
    /// Active mode within `active_theme` (default `"dark"`).
    pub active_mode: String,
    /// Monotonic revision incremented on every successful register or hot-reload.
    pub revision: u64,
    /// Poll cadence in frames for [`Self::poll_if_due`].
    pub poll_frames: u64,
    frame_counter: u64,
    /// Fingerprint of the project root whose `assets/ui/themes` directory was last joined.
    /// A settled frame compares this and skips building that path again.
    project_root_stamp: Option<u64>,
    /// Fingerprint of the config directory whose themes subdirectory was last joined.
    config_dir_stamp: Option<u64>,
}

/// Fingerprint of `path`'s encoded bytes. A settled frame compares it and skips joining a
/// watched directory whose parent did not change. [`std::ffi::OsStr::as_encoded_bytes`] borrows
/// the path's storage, so the fingerprint itself does not allocate.
fn path_stamp(path: &Path) -> u64 {
    // FNV-1a, 64-bit. A collision treats a changed parent as unchanged and skips one rescan.
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

impl Default for DesignTokenRegistry {
    fn default() -> Self {
        let mut themes = BTreeMap::new();
        let brand = builtin_brand_tokens().clone();
        themes.insert(brand.name.clone(), brand);
        let ui = DesignTokenFile::builtin_ui().clone();
        themes.insert(ui.name.clone(), ui);
        Self {
            themes,
            watched: BTreeMap::new(),
            scanned_dirs: Vec::new(),
            active_theme: BRAND_THEME_NAME.to_owned(),
            active_mode: "dark".to_owned(),
            revision: 0,
            poll_frames: DEFAULT_HOT_RELOAD_POLL_FRAMES,
            frame_counter: 0,
            project_root_stamp: None,
            config_dir_stamp: None,
        }
    }
}

fn file_fingerprint(path: &Path) -> Result<(Option<SystemTime>, u64, [u8; 32], String), DesignTokenError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| DesignTokenError::Io(format!("cannot stat {}: {e}", path.display())))?;
    if meta.len() > regia_ui::design_tokens::MAX_DESIGN_TOKEN_BYTES {
        return Err(DesignTokenError::Io(format!(
            "{} exceeds {} bytes",
            path.display(),
            regia_ui::design_tokens::MAX_DESIGN_TOKEN_BYTES
        )));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| DesignTokenError::Io(format!("cannot read {}: {e}", path.display())))?;
    let hash = *blake3::hash(text.as_bytes()).as_bytes();
    Ok((meta.modified().ok(), meta.len(), hash, text))
}

impl DesignTokenRegistry {
    /// Sorted list of loaded theme names.
    #[must_use]
    pub fn theme_names(&self) -> Vec<String> {
        self.themes.keys().cloned().collect()
    }

    /// Looks up a loaded [`DesignTokenFile`] by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&DesignTokenFile> {
        self.themes.get(name)
    }

    /// Inserts or replaces an in-memory [`DesignTokenFile`] after validating all modes.
    ///
    /// # Errors
    /// Any parse or alias-resolution error across the file's modes.
    pub fn insert(&mut self, file: DesignTokenFile) -> Result<String, DesignTokenError> {
        file.validate_all_modes()?;
        let name = file.name.clone();
        self.themes.insert(name.clone(), file);
        self.revision += 1;
        Ok(name)
    }

    /// Loads a `.tokens.ron` file from disk, validates all modes, stores it in the registry and
    /// registers it for hot-reload.
    ///
    /// # Errors
    /// I/O, parse, version or resolution errors.
    pub fn register_file(&mut self, path: &Path) -> Result<String, DesignTokenError> {
        let (mtime, len, hash, text) = file_fingerprint(path)?;
        let file = DesignTokenFile::from_ron_str(&text)?;
        file.validate_all_modes()?;
        let name = file.name.clone();
        self.themes.insert(name.clone(), file);
        self.watched.insert(
            path.to_path_buf(),
            WatchedTokenFile {
                path: path.to_path_buf(),
                theme: name.clone(),
                mtime,
                len,
                hash,
                loads: 1,
                last_error: None,
            },
        );
        self.revision += 1;
        Ok(name)
    }

    /// Scans `dir` for `*.tokens.ron` files and registers any newly discovered ones.
    pub fn scan_dir(&mut self, dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(DESIGN_TOKENS_SUFFIX))
            })
            .collect();
        paths.sort();
        for path in paths {
            if self.watched.contains_key(&path) {
                continue;
            }
            if let Err(err) = self.register_file(&path) {
                tracing::warn!(path = %path.display(), %err, "skipping invalid design tokens file");
            }
        }
    }

    /// Watched file entries, sorted by path.
    #[must_use]
    pub fn watched_files(&self) -> Vec<&WatchedTokenFile> {
        self.watched.values().collect()
    }

    /// Polls every watched `.tokens.ron` file on disk immediately, hot-reloading any that changed.
    pub fn poll_hot_reload(&mut self) -> Vec<ReloadEvent> {
        let _span = tracing::trace_span!(target: "regia_editor", "design_tokens_hot_reload").entered();
        let mut events = Vec::new();
        let paths: Vec<PathBuf> = self.watched.keys().cloned().collect();
        for path in paths {
            let Some(prev) = self.watched.get(&path).cloned() else {
                continue;
            };
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    let msg = format!("cannot stat {}: {e}", path.display());
                    if prev.last_error.as_deref() != Some(msg.as_str()) {
                        tracing::warn!(theme = %prev.theme, path = %path.display(), "{msg}");
                        if let Some(entry) = self.watched.get_mut(&path) {
                            entry.last_error = Some(msg.clone());
                        }
                        events.push(ReloadEvent::Failed {
                            theme: prev.theme,
                            path,
                            error: msg,
                        });
                    }
                    continue;
                }
            };
            let mtime = meta.modified().ok();
            let len = meta.len();
            // Always verify hash when mtime or size changed, or when filesystem mtime granularity
            // matches the previous read (common in fast temp-file writes in tests).
            let (_mtime, _len, hash, text) = match file_fingerprint(&path) {
                Ok(fp) => fp,
                Err(err) => {
                    let msg = err.to_string();
                    if let Some(entry) = self.watched.get_mut(&path) {
                        entry.last_error = Some(msg.clone());
                    }
                    events.push(ReloadEvent::Failed {
                        theme: prev.theme,
                        path,
                        error: msg,
                    });
                    continue;
                }
            };
            if hash == prev.hash && mtime == prev.mtime && len == prev.len {
                continue;
            }
            if hash == prev.hash {
                if let Some(entry) = self.watched.get_mut(&path) {
                    entry.mtime = mtime;
                    entry.len = len;
                }
                continue;
            }
            match DesignTokenFile::from_ron_str(&text).and_then(|file| {
                file.validate_all_modes()?;
                Ok(file)
            }) {
                Ok(file) => {
                    let name = file.name.clone();
                    self.themes.insert(name.clone(), file);
                    self.revision += 1;
                    if let Some(entry) = self.watched.get_mut(&path) {
                        entry.theme.clone_from(&name);
                        entry.mtime = mtime;
                        entry.len = len;
                        entry.hash = hash;
                        entry.loads += 1;
                        entry.last_error = None;
                    }
                    events.push(ReloadEvent::Reloaded {
                        theme: name,
                        path,
                        revision: self.revision,
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    tracing::warn!(
                        theme = %prev.theme,
                        path = %path.display(),
                        "{msg}; keeping previous good tokens"
                    );
                    if let Some(entry) = self.watched.get_mut(&path) {
                        entry.mtime = mtime;
                        entry.len = len;
                        entry.hash = hash;
                        entry.last_error = Some(msg.clone());
                    }
                    events.push(ReloadEvent::Failed {
                        theme: prev.theme,
                        path,
                        error: msg,
                    });
                }
            }
        }
        events
    }

    /// Advances the frame counter and polls watched files when the cadence is reached.
    pub fn poll_if_due(&mut self) -> Vec<ReloadEvent> {
        self.frame_counter = self.frame_counter.wrapping_add(1);
        let interval = self.poll_frames.max(1);
        if self.frame_counter.is_multiple_of(interval) {
            self.poll_hot_reload()
        } else {
            Vec::new()
        }
    }

    /// Scans `dir` once (remembering it so per-frame calls do not re-walk unchanged directories).
    pub fn ensure_dir_scanned(&mut self, dir: PathBuf) {
        if !self.scanned_dirs.contains(&dir) {
            self.scan_dir(&dir);
            self.scanned_dirs.push(dir);
        }
    }

    /// Resolves the active editor theme and mode into [`ThemeTokens`].
    #[must_use]
    pub fn resolve_active_editor_tokens(&self) -> Option<ThemeTokens> {
        let file = self.themes.get(&self.active_theme)?;
        let resolved = file.resolve_mode(Some(&self.active_mode)).ok()?;
        Some(theme_tokens_from_resolved(
            &resolved,
            &ThemeTokens::regia_classic(),
        ))
    }
}

/// Polls watched `.tokens.ron` files on disk from the editor shell each frame (throttled by
/// [`DesignTokenRegistry::poll_frames`]) and re-applies [`ThemeTokens`] plus runtime `UiThemes`
/// whenever a watched token file reloads.
pub fn sync_hot_reload(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_editor", "design_tokens_sync").entered();
    // Stamps are `Copy`, so these reads end before the registry is borrowed mutably. The path
    // join runs only when a stamp changes: a settled frame was building both directories every
    // pass and dropping them after `ensure_dir_scanned` saw they were already watched.
    let seen_project = world
        .get_resource::<DesignTokenRegistry>()
        .and_then(|registry| registry.project_root_stamp);
    let project_stamp = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_deref().map(path_stamp));
    let seen_config = world
        .get_resource::<DesignTokenRegistry>()
        .and_then(|registry| registry.config_dir_stamp);
    let config_stamp = world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.as_deref().map(path_stamp));
    let project_themes = if project_stamp != seen_project {
        world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|project| {
                project
                    .root
                    .as_ref()
                    .map(|root| root.join("assets").join("ui").join("themes"))
            })
    } else {
        None
    };
    let config_themes = if config_stamp != seen_config {
        world
            .get_resource::<crate::editor_prefs::EditorConfigPaths>()
            .and_then(|paths| paths.dir.as_ref().map(|dir| dir.join(crate::theme::THEMES_DIR)))
    } else {
        None
    };

    let mut registry = world.get_resource_or_insert_with(DesignTokenRegistry::default);
    if project_stamp != registry.project_root_stamp {
        registry.project_root_stamp = project_stamp;
        if let Some(dir) = project_themes {
            registry.ensure_dir_scanned(dir);
        }
    }
    if config_stamp != registry.config_dir_stamp {
        registry.config_dir_stamp = config_stamp;
        if let Some(dir) = config_themes {
            registry.ensure_dir_scanned(dir);
        }
    }
    let events = registry.poll_if_due();
    apply_reload_events(world, &events);
}

/// Applies hot-reload events to the editor's active [`ThemeTokens`] and any loaded `UiThemes`.
pub fn apply_reload_events(world: &mut World, events: &[ReloadEvent]) {
    if events.is_empty() {
        return;
    }
    let reloaded_names: Vec<String> = events
        .iter()
        .filter_map(|ev| match ev {
            ReloadEvent::Reloaded { theme, .. } => Some(theme.clone()),
            ReloadEvent::Failed { .. } => None,
        })
        .collect();
    if reloaded_names.is_empty() {
        return;
    }
    let active_updated = {
        let reg = world.resource::<DesignTokenRegistry>();
        if reloaded_names.iter().any(|n| n == &reg.active_theme) {
            reg.resolve_active_editor_tokens()
        } else {
            None
        }
    };
    if let Some(tokens) = active_updated {
        world.insert_resource(tokens);
    }
    // Propagate reloaded `.tokens.ron` modes into `regia_ui::UiThemes` when runtime UI is active.
    let files_to_sync: Vec<DesignTokenFile> = {
        let reg = world.resource::<DesignTokenRegistry>();
        reloaded_names
            .iter()
            .filter_map(|n| reg.get(n).cloned())
            .collect()
    };
    if !files_to_sync.is_empty()
        && let Some(mut ui_themes) = world.get_resource_mut::<regia_ui::UiThemes>()
    {
        for file in &files_to_sync {
            let _ = materialize_tokens_into_ui_set(file, &mut ui_themes.set);
        }
    }
}

/// Materializes every mode of a `.tokens.ron` file into a game-UI [`regia_ui::theme_file::ThemeSet`]
/// so the UI designer and runtime preview can select `<theme>` (default mode) or `<theme>-<mode>`.
///
/// # Errors
/// Any token resolution error while expanding modes.
pub fn materialize_tokens_into_ui_set(
    file: &DesignTokenFile,
    set: &mut regia_ui::theme_file::ThemeSet,
) -> Result<Vec<String>, DesignTokenError> {
    let mut names = Vec::new();
    for mode in file.mode_names() {
        let probe = file.resolve_mode(Some(&mode))?;
        let surface = probe
            .color("color.surface")
            .or_else(|| probe.color("surface.panel"))
            .unwrap_or(regia_ui::UiColor::BLACK);
        let parent = if regia_ui::theme_color_ops::relative_luminance(surface) >= 0.5 {
            Some("regia-light".to_owned())
        } else {
            Some("regia-dark".to_owned())
        };
        let mode_theme_name = format!("{}-{mode}", file.name);
        let tf = file.to_ui_theme_file(Some(&mode), &mode_theme_name, parent.clone())?;
        if set.insert(tf).is_ok() {
            names.push(mode_theme_name);
        }
        if mode == file.default_mode {
            let default_tf = file.to_ui_theme_file(Some(&mode), &file.name, parent)?;
            if set.insert(default_tf).is_ok() {
                names.push(file.name.clone());
            }
        }
    }
    Ok(names)
}

/// Loads all `*.tokens.ron` files in `dir` into `set`, returning every loaded theme name.
#[must_use]
pub fn load_project_design_tokens_into_ui_set(
    project_root: &Path,
    set: &mut regia_ui::theme_file::ThemeSet,
) -> Vec<String> {
    let dir = project_root.join("assets").join("ui").join("themes");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(DESIGN_TOKENS_SUFFIX))
        })
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        if let Ok(file) = DesignTokenFile::load_file(&path)
            && let Ok(loaded) = materialize_tokens_into_ui_set(&file, set)
        {
            out.extend(loaded);
        }
    }
    out
}

// ------------------------------------------------------------------------------------------------
// Agent protocol: `editor.theme_tokens`, `editor.theme_contrast_report` and `editor.theme_set_accent`

fn token_error(code: &'static str, message: impl Into<String>, hint: &'static str) -> RpcError {
    let status = match code {
        "theme_unknown" | "theme_unknown_mode" | "theme_unknown_token" => NOT_FOUND,
        _ => INVALID_PARAMS,
    };
    RpcError::new(status, code, message, hint)
}

fn map_design_error(err: DesignTokenError) -> RpcError {
    match err {
        DesignTokenError::UnknownMode { .. } => token_error(
            "theme_unknown_mode",
            err.to_string(),
            "check `modes` from editor.theme_tokens",
        ),
        DesignTokenError::UnknownToken { .. } => token_error(
            "theme_unknown_token",
            err.to_string(),
            "call editor.theme_tokens { action: \"list\" }",
        ),
        other => token_error(
            "theme_resolve_failed",
            other.to_string(),
            "fix the token alias, cycle or syntax error in the .tokens.ron file",
        ),
    }
}

fn token_json(tok: &ResolvedDesignToken) -> Value {
    json!({
        "key": tok.key,
        "tier": tok.tier.name(),
        "kind": tok.value.kind(),
        "raw": tok.raw,
        "alias_chain": tok.alias_chain,
        "value": tok.formatted,
    })
}

fn contrast_row_json(row: &ContrastCheckRow) -> Value {
    json!({
        "theme": row.theme,
        "mode": row.mode,
        "label": row.label,
        "foreground": row.foreground_token,
        "background": row.background_token,
        "foreground_hex": row.foreground_hex,
        "background_hex": row.background_hex,
        "role": row.role.name(),
        "ratio": (f64::from(row.ratio) * 100.0).round() / 100.0,
        "required": row.required,
        "passed": row.passed,
        "error": row.error,
    })
}

fn maybe_reload(world: &mut World, params: &Value) -> Result<(), RpcError> {
    match params.get("reload") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(()),
        Some(Value::Bool(true)) => {
            let events = world
                .get_resource_or_insert_with(DesignTokenRegistry::default)
                .poll_hot_reload();
            apply_reload_events(world, &events);
            Ok(())
        }
        Some(_) => Err(token_error(
            "theme_bad_param",
            "`reload` must be a boolean",
            "pass true or false",
        )),
    }
}

/// `editor.theme_tokens`: list or resolve design tokens across modes and alias chains.
fn agent_theme_tokens(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    maybe_reload(world, params)?;
    let action = match params.get("action") {
        None | Some(Value::Null) => "list",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(token_error(
                "theme_bad_action",
                "`action` must be \"list\" or \"resolve\"",
                "use action: \"list\" or action: \"resolve\"",
            ));
        }
    };
    if !matches!(action, "list" | "resolve") {
        return Err(token_error(
            "theme_bad_action",
            format!("unknown action `{action}`; expected \"list\" or \"resolve\""),
            "use action: \"list\" or action: \"resolve\"",
        ));
    }

    let tier_filter = match params.get("tier") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match TokenTier::parse(s) {
            Some(t) => Some(t),
            None => {
                return Err(token_error(
                    "theme_bad_tier",
                    format!("unknown tier `{s}` (expected primitive, semantic or mode_override)"),
                    "pass tier: \"primitive\" | \"semantic\" | \"mode_override\"",
                ));
            }
        },
        Some(_) => {
            return Err(token_error(
                "theme_bad_tier",
                "`tier` must be a string",
                "pass tier: \"primitive\" | \"semantic\" | \"mode_override\"",
            ));
        }
    };

    let prefix = match params.get("prefix") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`prefix` must be a string",
                "pass a key prefix such as \"surface.\"",
            ));
        }
    };

    let key_param = match params.get("key") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`key` must be a string",
                "pass a token key such as \"surface.panel\"",
            ));
        }
    };

    let theme_param = match params.get("theme") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`theme` must be a string",
                "pass a theme name such as \"regia-brand\" or \"regia-ui\"",
            ));
        }
    };

    let mode_param = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`mode` must be a string",
                "pass a mode name such as \"dark\", \"light\" or \"high-contrast\"",
            ));
        }
    };

    let registry = world
        .get_resource_or_insert_with(DesignTokenRegistry::default)
        .clone();
    let theme_name = theme_param.unwrap_or_else(|| registry.active_theme.clone());
    let Some(file) = registry.get(&theme_name) else {
        return Err(token_error(
            "theme_unknown",
            format!(
                "unknown design token theme `{theme_name}` (loaded: {})",
                registry.theme_names().join(", ")
            ),
            "choose one of the loaded themes from editor.theme_tokens",
        ));
    };
    let mode_requested = mode_param.as_deref().or_else(|| {
        if theme_name == registry.active_theme {
            Some(registry.active_mode.as_str())
        } else {
            None
        }
    });

    if action == "resolve" {
        let Some(key) = key_param else {
            return Err(token_error(
                "theme_key_required",
                "`key` is required when `action` is \"resolve\"",
                "pass key: \"surface.panel\"",
            ));
        };
        let resolved_mode = file.resolve_mode(mode_requested).map_err(map_design_error)?;
        let tok = resolved_mode.get(&key).ok_or_else(|| {
            token_error(
                "theme_unknown_token",
                format!(
                    "theme `{}` mode `{}` has no token `{key}`",
                    resolved_mode.theme, resolved_mode.mode
                ),
                "call editor.theme_tokens { action: \"list\" } to see available keys",
            )
        })?;
        return Ok(json!({
            "action": "resolve",
            "theme": resolved_mode.theme,
            "mode": resolved_mode.mode,
            "key": tok.key,
            "tier": tok.tier.name(),
            "kind": tok.value.kind(),
            "raw": tok.raw,
            "alias_chain": tok.alias_chain,
            "value": tok.formatted,
            "revision": registry.revision,
        }));
    }

    let resolved_mode = file.resolve_mode(mode_requested).map_err(map_design_error)?;
    let tokens: Vec<Value> = resolved_mode
        .tokens
        .values()
        .filter(|t| tier_filter.is_none_or(|tier| t.tier == tier))
        .filter(|t| prefix.as_deref().is_none_or(|p| t.key.starts_with(p)))
        .filter(|t| key_param.as_deref().is_none_or(|k| t.key == k))
        .map(token_json)
        .collect();
    Ok(json!({
        "action": "list",
        "theme": resolved_mode.theme,
        "mode": resolved_mode.mode,
        "default_mode": file.default_mode,
        "modes": file.mode_names(),
        "themes": registry.theme_names(),
        "revision": registry.revision,
        "count": tokens.len(),
        "tokens": tokens,
    }))
}

/// `editor.theme_contrast_report`: computes WCAG 2.x contrast across every semantic pair in one or all
/// modes and themes.
fn agent_theme_contrast_report(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    maybe_reload(world, params)?;
    let level = match params.get("level") {
        None | Some(Value::Null) => ContrastLevel::Aa,
        Some(Value::String(s)) => ContrastLevel::parse(s).ok_or_else(|| {
            token_error(
                "theme_bad_level",
                format!("unknown contrast level `{s}` (expected \"aa\" or \"aaa\")"),
                "use level: \"aa\" or \"aaa\"",
            )
        })?,
        Some(_) => {
            return Err(token_error(
                "theme_bad_level",
                "`level` must be \"aa\" or \"aaa\"",
                "use level: \"aa\" or \"aaa\"",
            ));
        }
    };
    let only_failing = match params.get("only_failing") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`only_failing` must be a boolean",
                "pass true or false",
            ));
        }
    };
    let theme_param = match params.get("theme") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`theme` must be a string",
                "pass a theme name or \"all\"",
            ));
        }
    };
    let mode_param = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(token_error(
                "theme_bad_param",
                "`mode` must be a string",
                "pass a mode name or omit to check all modes",
            ));
        }
    };

    let registry = world
        .get_resource_or_insert_with(DesignTokenRegistry::default)
        .clone();
    let target_themes: Vec<String> = match theme_param.as_deref() {
        Some("all") => registry.theme_names(),
        Some(name) => {
            if registry.get(name).is_none() {
                return Err(token_error(
                    "theme_unknown",
                    format!(
                        "unknown design token theme `{name}` (loaded: {})",
                        registry.theme_names().join(", ")
                    ),
                    "pass a loaded theme name or \"all\"",
                ));
            }
            vec![name.to_owned()]
        }
        None => vec![registry.active_theme.clone()],
    };

    let mut all_rows: Vec<ContrastCheckRow> = Vec::new();
    let mut modes_checked: Vec<String> = Vec::new();
    for theme_name in &target_themes {
        let Some(file) = registry.get(theme_name) else {
            continue;
        };
        let report: ContrastReport = file
            .contrast_report(mode_param.as_deref(), level)
            .map_err(map_design_error)?;
        for m in report.modes {
            if !modes_checked.contains(&m) {
                modes_checked.push(m);
            }
        }
        all_rows.extend(report.rows);
    }
    modes_checked.sort();

    let total = all_rows.len();
    let passing = all_rows.iter().filter(|r| r.passed).count();
    let failing = total - passing;
    let passed = failing == 0 && !modes_checked.is_empty();

    let failures: Vec<Value> = all_rows
        .iter()
        .filter(|r| !r.passed)
        .map(contrast_row_json)
        .collect();
    let rows: Vec<Value> = all_rows
        .iter()
        .filter(|r| !only_failing || !r.passed)
        .map(contrast_row_json)
        .collect();

    Ok(json!({
        "level": level.name(),
        "passed": passed,
        "themes": target_themes,
        "modes_checked": modes_checked,
        "total": total,
        "passing": passing,
        "failing": failing,
        "rows": rows,
        "failures": failures,
    }))
}

/// The brand mode the editor wears, or `None` while it wears a look the registry's brand file does
/// not describe (a game UI theme or a saved custom theme).
fn worn_brand_mode(world: &World) -> Option<&'static str> {
    match world.get_resource::<crate::ui_roles::ThemeSource>() {
        None | Some(crate::ui_roles::ThemeSource::Default) => brand_mode_for_choice("default"),
        Some(crate::ui_roles::ThemeSource::Ui(name)) => brand_mode_for_choice(name),
    }
}

impl DesignTokenRegistry {
    /// The editor tokens of the brand theme's `mode` when that mode has an accent seed. Without one
    /// the built-in look already is the brand mode and needs no second resolve.
    #[must_use]
    pub fn seeded_brand_tokens(&self, mode: &str) -> Option<ThemeTokens> {
        let resolved = self.themes.get(BRAND_THEME_NAME)?.resolve_mode(Some(mode)).ok()?;
        resolved.color(theme_accent::EDITOR_ACCENT.seed)?;
        Some(theme_tokens_from_resolved(
            &resolved,
            &ThemeTokens::regia_classic(),
        ))
    }
}

/// Sets (`Some`) or clears (`None`) the accent seed of the loaded theme `theme` for the session,
/// then restyles what already uses it: the game-UI themes made from its modes, and the editor when
/// it wears the brand theme. Returns whether the editor's own look was updated. The `.tokens.ron`
/// file on disk is not written.
///
/// # Errors
/// An unknown mode, a theme without accent tokens, or a mode that no longer resolves; the registry
/// keeps the previous tokens.
pub fn set_accent_seed(
    world: &mut World,
    theme: &str,
    mode: Option<&str>,
    seed: Option<UiColor>,
) -> Result<bool, DesignTokenError> {
    let mut registry = world.get_resource_or_insert_with(DesignTokenRegistry::default);
    let Some(mut file) = registry.get(theme).cloned() else {
        return Err(DesignTokenError::Io(format!(
            "design token theme `{theme}` is not loaded"
        )));
    };
    file.set_accent_seed(mode, seed)?;
    registry.insert(file.clone())?;
    if let Some(mut ui_themes) = world.get_resource_mut::<regia_ui::UiThemes>() {
        materialize_tokens_into_ui_set(&file, &mut ui_themes.set)?;
    }
    if theme != BRAND_THEME_NAME {
        return Ok(false);
    }
    let Some(worn) = worn_brand_mode(world) else {
        return Ok(false);
    };
    let tokens = theme_tokens_from_resolved(&file.resolve_mode(Some(worn))?, &ThemeTokens::regia_classic());
    crate::editor_prefs::wear_theme(world, tokens);
    Ok(true)
}

fn optional_text(params: &Value, key: &str, hint: &'static str) -> Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(token_error(
            "theme_bad_param",
            format!("`{key}` must be a string"),
            hint,
        )),
    }
}

/// `editor.theme_set_accent`: set or clear a theme's accent seed and return the derived roles.
fn agent_theme_set_accent(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const SEED_HINT: &str = "pass seed: \"#rrggbb\", or seed: null to go back to the theme's own accent";
    let theme = optional_text(params, "theme", "pass a theme name such as \"regia-brand\"")?;
    let mode = optional_text(params, "mode", "pass a mode name such as \"dark\" or \"light\"")?;
    let seed = match params.get("seed") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(
            regia_ui::theme_tokens::parse_hex_color(text)
                .filter(|color| color.0[3] >= 1.0)
                .ok_or_else(|| {
                    token_error(
                        "theme_bad_param",
                        format!("`seed` `{text}` is not an opaque hex color"),
                        SEED_HINT,
                    )
                })?,
        ),
        _ => {
            return Err(token_error(
                "theme_bad_param",
                "`seed` is required: a hex color or null",
                SEED_HINT,
            ));
        }
    };

    let registry = world.get_resource_or_insert_with(DesignTokenRegistry::default);
    let theme = theme.unwrap_or_else(|| registry.active_theme.clone());
    if registry.get(&theme).is_none() {
        return Err(token_error(
            "theme_unknown",
            format!(
                "unknown design token theme `{theme}` (loaded: {})",
                registry.theme_names().join(", ")
            ),
            "choose one of the loaded themes from editor.theme_tokens",
        ));
    }
    let read_mode = mode
        .clone()
        .or_else(|| (theme == registry.active_theme).then(|| registry.active_mode.clone()));
    let applied = set_accent_seed(world, &theme, mode.as_deref(), seed).map_err(map_design_error)?;

    let registry = world.resource::<DesignTokenRegistry>();
    let resolved = registry
        .get(&theme)
        .ok_or_else(|| {
            token_error(
                "theme_unknown",
                format!("design token theme `{theme}` is no longer loaded"),
                "call editor.theme_tokens to list the loaded themes",
            )
        })?
        .resolve_mode(read_mode.as_deref())
        .map_err(map_design_error)?;
    let mut roles = serde_json::Map::new();
    let mut active_seed = Value::Null;
    for family in &theme_accent::ACCENT_FAMILIES {
        if resolved.color(family.seed).is_some()
            && let Some(token) = resolved.get(family.seed)
        {
            active_seed = json!(token.formatted);
        }
        for key in family.roles() {
            if let Some(token) = resolved.get(key) {
                roles.insert(key.to_owned(), json!(token.formatted));
            }
        }
    }
    Ok(json!({
        "theme": resolved.theme,
        "mode": resolved.mode,
        "seed": active_seed,
        "applied": applied,
        "roles": roles,
        "revision": registry.revision,
    }))
}

/// Registers `editor.theme_tokens`, `editor.theme_contrast_report` and `editor.theme_set_accent` on
/// the editor agent extension.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.theme_tokens",
                tool: "theme_tokens",
                description: "List or resolve design tokens (primitive tokens, semantic aliases and per-mode overrides) for editor and game-UI themes.",
                params: &[
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: false,
                        description: "\"list\" (default) or \"resolve\".",
                    },
                    ParamSchema {
                        name: "theme",
                        kind: "string",
                        required: false,
                        description: "Loaded design token theme name (default: active theme, e.g. \"regia-brand\" or \"regia-ui\").",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "Mode name (\"dark\", \"light\", \"high-contrast\", \"amoled\"); defaults to the theme's active or default mode.",
                    },
                    ParamSchema {
                        name: "key",
                        kind: "string",
                        required: false,
                        description: "Token key to resolve (required for action \"resolve\"; exact filter for \"list\").",
                    },
                    ParamSchema {
                        name: "tier",
                        kind: "string",
                        required: false,
                        description: "Filter listed tokens by tier: \"primitive\", \"semantic\" or \"mode_override\".",
                    },
                    ParamSchema {
                        name: "prefix",
                        kind: "string",
                        required: false,
                        description: "Filter listed tokens whose key starts with this prefix (e.g. \"surface.\", \"radius.\", \"type.\").",
                    },
                    ParamSchema {
                        name: "reload",
                        kind: "boolean",
                        required: false,
                        description: "When true, poll watched .tokens.ron files on disk before reading.",
                    },
                ],
                result: "list: { action, theme, mode, default_mode, modes, themes, revision, count, tokens: [{ key, tier, kind, raw, alias_chain, value }] }; resolve: { action, theme, mode, key, tier, kind, raw, alias_chain, value, revision }",
                mutating: false,
                permission: Permission::Read,
            },
            agent_theme_tokens as Handler,
        ),
        (
            MethodSchema {
                name: "editor.theme_contrast_report",
                tool: "theme_contrast_report",
                description: "Compute WCAG 2.x contrast ratios for every text/background and icon/background semantic pair across one or all modes (4.5:1 normal text, 3:1 large text and icons at AA).",
                params: &[
                    ParamSchema {
                        name: "theme",
                        kind: "string",
                        required: false,
                        description: "Loaded design token theme name, or \"all\" to check every loaded theme (default: active theme).",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "Single mode name to check; omit to evaluate every mode.",
                    },
                    ParamSchema {
                        name: "level",
                        kind: "string",
                        required: false,
                        description: "WCAG level: \"aa\" (default: 4.5:1 text, 3:1 large text/icons) or \"aaa\" (7:1 text, 4.5:1 large text, 3:1 icons).",
                    },
                    ParamSchema {
                        name: "only_failing",
                        kind: "boolean",
                        required: false,
                        description: "When true, omit passing rows from `rows`.",
                    },
                    ParamSchema {
                        name: "reload",
                        kind: "boolean",
                        required: false,
                        description: "When true, poll watched .tokens.ron files on disk before evaluating.",
                    },
                ],
                result: "{ level, passed, themes, modes_checked, total, passing, failing, rows: [{ theme, mode, label, foreground, background, foreground_hex, background_hex, role, ratio, required, passed, error }], failures }",
                mutating: false,
                permission: Permission::Read,
            },
            agent_theme_contrast_report as Handler,
        ),
        (
            MethodSchema {
                name: "editor.theme_set_accent",
                tool: "theme_set_accent",
                description: "Set or clear a theme's accent seed. Hover, pressed, selection, focus ring and the ink on each fill are derived from it so text stays at 4.5:1. Lasts for the session; the .tokens.ron file is not written.",
                params: &[
                    ParamSchema {
                        name: "seed",
                        kind: "string|null",
                        required: true,
                        description: "Opaque accent color \"#rrggbb\", or null to go back to the theme's own accent.",
                    },
                    ParamSchema {
                        name: "theme",
                        kind: "string",
                        required: false,
                        description: "Loaded design token theme name (default: active theme, e.g. \"regia-brand\" or \"regia-ui\").",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "Mode to change; omit to change every mode.",
                    },
                ],
                result: "{ theme, mode, seed, applied, roles: { <token key>: hex }, revision }",
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_theme_set_accent as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use regia_ui::theme_file::Scheme;

    use super::*;

    #[test]
    fn builtin_brand_tokens_pass_wcag_contrast_gate_in_every_mode() {
        let brand = builtin_brand_tokens();
        assert_eq!(brand.name, BRAND_THEME_NAME);
        assert_eq!(
            brand.mode_names(),
            vec!["amoled", "dark", "high-contrast", "light"]
        );
        let report = brand
            .contrast_report(None, ContrastLevel::Aa)
            .expect("contrast report");
        assert!(
            report.passed,
            "brand contrast failures: {:?}",
            report.failures().collect::<Vec<_>>()
        );
        let hc_aaa = brand
            .contrast_report(Some("high-contrast"), ContrastLevel::Aaa)
            .expect("hc aaa");
        assert!(
            hc_aaa.passed,
            "high-contrast AAA failures: {:?}",
            hc_aaa.failures().collect::<Vec<_>>()
        );
    }

    #[test]
    fn hot_reload_swaps_valid_edits_and_keeps_last_good_on_error() {
        let dir = regia_test_utils::unique_temp_dir("design-tokens-hot-reload");
        let path = dir.join("studio.tokens.ron");
        let initial = r##"(
            format_version: 1,
            name: "studio",
            default_mode: "dark",
            primitives: {
                "p.bg": "#121216",
                "p.fg": "#eeeeee",
                "p.radius": 3,
            },
            semantic: {
                "surface.panel": "@p.bg",
                "text.primary": "@p.fg",
                "radius.control": "@p.radius",
            },
            modes: { "dark": {} },
            contrast_pairs: [
                (foreground: "text.primary", background: "surface.panel", role: normal_text, label: "text"),
            ],
        )"##;
        std::fs::write(&path, initial).expect("write initial");

        let mut world = World::new();
        let mut reg = DesignTokenRegistry::default();
        reg.register_file(&path).expect("register");
        reg.active_theme = "studio".to_owned();
        reg.active_mode = "dark".to_owned();
        let initial_tokens = reg.resolve_active_editor_tokens().expect("resolve");
        assert_eq!(initial_tokens.panel, Color32::from_rgb(0x12, 0x12, 0x16));
        assert_eq!(initial_tokens.metrics.control_radius, 3);
        world.insert_resource(initial_tokens);
        world.insert_resource(reg);

        // No-op poll when unchanged.
        let noop = world.resource_mut::<DesignTokenRegistry>().poll_hot_reload();
        assert!(noop.is_empty());

        // Valid edit: update color and radius atomically via temp+rename.
        let updated = initial.replace("#121216", "#202028").replace("3,", "6,");
        let tmp = dir.join("studio.tokens.ron.tmp");
        std::fs::write(&tmp, updated).expect("write tmp");
        std::fs::rename(&tmp, &path).expect("rename");

        let events = world.resource_mut::<DesignTokenRegistry>().poll_hot_reload();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], ReloadEvent::Reloaded { ref theme, .. } if theme == "studio"));
        apply_reload_events(&mut world, &events);
        let live = crate::theme::tokens(&world);
        assert_eq!(live.panel, Color32::from_rgb(0x20, 0x20, 0x28));
        assert_eq!(live.metrics.control_radius, 6);

        // Invalid edit (dangling alias): reload fails, last good tokens remain live.
        let broken = initial.replace("@p.bg", "@missing.token");
        std::fs::write(&tmp, broken).expect("write broken");
        std::fs::rename(&tmp, &path).expect("rename broken");
        let bad_events = world.resource_mut::<DesignTokenRegistry>().poll_hot_reload();
        assert_eq!(bad_events.len(), 1);
        assert!(matches!(bad_events[0], ReloadEvent::Failed { .. }));
        apply_reload_events(&mut world, &bad_events);
        assert_eq!(
            crate::theme::tokens(&world).panel,
            Color32::from_rgb(0x20, 0x20, 0x28),
            "last good tokens survive a broken edit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn materialize_tokens_into_ui_set_makes_modes_available_to_ui_designer() {
        let mut set = regia_ui::theme_resolve::builtin_theme_set();
        let dir = regia_test_utils::unique_temp_dir("design-tokens-ui-designer");
        let themes_dir = dir.join("assets").join("ui").join("themes");
        std::fs::create_dir_all(&themes_dir).expect("mkdir");
        let ron = r##"(
            format_version: 1,
            name: "neon-hud",
            default_mode: "dark",
            primitives: {
                "p.bg": "#10141c",
                "p.surface": "#161c26",
                "p.text": "#f0f4fa",
                "p.accent": "#4cc9f0",
                "p.on_accent": "#08121a",
            },
            semantic: {
                "color.bg": "@p.bg",
                "color.surface": "@p.surface",
                "color.text": "@p.text",
                "color.accent": "@p.accent",
                "color.on-accent": "@p.on_accent",
                "radius.md": 6,
            },
            modes: {
                "dark": {},
                "light": {
                    "color.bg": "#eef2f6",
                    "color.surface": "#ffffff",
                    "color.text": "#121820",
                    "color.accent": "#0066aa",
                    "color.on-accent": "#ffffff",
                },
            },
            contrast_pairs: [
                (foreground: "color.text", background: "color.surface", role: normal_text, label: "text"),
                (foreground: "color.on-accent", background: "color.accent", role: normal_text, label: "on-accent"),
            ],
        )"##;
        std::fs::write(themes_dir.join("neon-hud.tokens.ron"), ron).expect("write");
        let loaded = load_project_design_tokens_into_ui_set(&dir, &mut set);
        assert!(loaded.contains(&"neon-hud".to_owned()), "{loaded:?}");
        assert!(loaded.contains(&"neon-hud-dark".to_owned()), "{loaded:?}");
        assert!(loaded.contains(&"neon-hud-light".to_owned()), "{loaded:?}");
        let dark = set.resolve("neon-hud", None).expect("resolve dark");
        assert_eq!(dark.scheme, Scheme::Dark);
        assert_eq!(dark.number("radius.md"), Some(6.0));
        let light = set.resolve("neon-hud-light", None).expect("resolve light");
        assert_eq!(light.scheme, Scheme::Light);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
