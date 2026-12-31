// SPDX-License-Identifier: MPL-2.0
//! `regia upgrade-project` — run content-format migrators (`docs/specs/12-assets.md` § 4a).
//!
//! Every frozen Regia Engine content format carries a `version` / `format_version` field. `upgrade-project`
//! walks a project's `assets/` (and any other source files), reads each format's version field, and:
//!
//! - **dry run** (default) lists every file with its version and whether it is current,
//! - **`--write`** runs the registered migrator chain for files on an *older* version and rewrites
//!   them in place, keeping a `<file>.bak` of the original.
//!
//! The per-format table below is the registry. A future format change adds a migration step here
//! (and in the loader) at the same time it bumps the format version.
//!
//! The engine pin (spec 94, ADR-1852): the project's `Regia.toml [project] engine` is compared
//! with this engine (`regia_core::engine_version`); a project on a newer engine or outside the
//! support window is refused before anything is written. `--engine <source>` also rewrites every
//! engine dependency of the project to the new source, and `--write` stamps this engine's line in
//! `Regia.toml`; both keep a `.bak` like the migrators. `--json` prints the plan (or the result) as
//! one document (`book/agents/distribution-upgrade.md`). Directories holding an engine (a vendored
//! release or checkout) are never scanned. `--backup <dir>` copies the whole project's source files
//! to `<dir>/<project>-backup-<UTC date>-<time>/` before `--write` changes anything (ADR-7928).

use std::path::{Path, PathBuf};

use clap::Args;
use regia_core::engine_version::{self, ReleaseLine};
use regia_project_upgrade::distribution::{
    self, EngineSource, PinEdit, PinMove, Problem, Severity, SnapshotTag,
};
use serde_json::{Value, json};

/// Upgrade on-disk content formats to the current engine version.
#[derive(Debug, Args)]
pub struct UpgradeProjectArgs {
    /// Project directory.
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Migrate files in place (a `.bak` of the original is written first). Without this flag the
    /// command only lists what would change.
    #[arg(long)]
    pub write: bool,
    /// Move the project's engine dependencies to this source: `path:<dir>`, `git:<url>#<tag>` or
    /// `registry:<name>[@<version>]` (spec 94 § 3.3). It must name this engine's version. Without
    /// it, dependencies on an older release tag of the public repository move to the release of
    /// this `regia`; any other git reference that is not this engine refuses the run.
    #[arg(long)]
    pub engine: Option<String>,
    /// Print the plan (dry run) or the result (`--write`) as one JSON document on stdout.
    #[arg(long)]
    pub json: bool,
    /// With `--write`: copy the project's source files (not `target/`, `build/`, `dist/`, `.git/`,
    /// `.regia/` or caches) to a dated folder under this directory before anything is migrated
    /// (ADR-7928). It must be outside the project.
    #[arg(long, value_name = "DIR")]
    pub backup: Option<PathBuf>,
}

/// How a format stores its version field.
enum VersionSource {
    /// A RON document whose top level is a struct carrying `version` or `format_version`.
    Ron,
    /// RON with a required content check during both dry runs and writes, at every version.
    /// Unlike ordinary RON inspection, an unreadable version is fatal instead of skipped.
    CheckedRon(fn(&[u8], u32) -> Result<(), String>),
    /// A binary header: `magic` (4 bytes) followed by the `u32` LE version.
    Binary(&'static [u8; 4]),
    /// The format decoder must validate the file and return its version during planning.
    /// A malformed header or body aborts both dry runs and writes with the decoder's error.
    CheckedBinary(fn(&[u8]) -> Result<u32, String>),
    /// A `version` field that v1 files lack (read as 1 when absent). See [`read_implicit_v1`].
    ImplicitV1,
    /// A reader that also decides whether the file belongs to the format: `Ok(None)` skips it
    /// silently (cooked files of other asset types share the `.fckd` suffix).
    Probe(fn(&[u8]) -> Result<Option<u32>, String>),
}

/// One frozen content format and how to read/migrate it on disk.
struct Format {
    /// Registry name (shown in reports).
    name: &'static str,
    /// File-name suffixes and path patterns the format owns (e.g. `["level.ron", "prefab.ron"]`).
    /// A pattern starting with `/` and no further `/` names a whole file name (`"/net.ron"` owns
    /// `net.ron` but not `cabinet.ron`). A `/` pattern with another `/` is a project-relative path
    /// (`"/.regia/collab/pins/*"`). A pattern starting with `~` is a suffix that ignores ASCII
    /// case, the rule the cook and the live loader use for that format (`"~terrain.layers.ron"`
    /// owns `terrain.layers.ron` and `Ground.Terrain.Layers.ron`, ADR-7978).
    suffixes: &'static [&'static str],
    /// The current (latest) version this engine migrates toward.
    current: u32,
    /// Where the version lives on disk.
    source: VersionSource,
    /// Migrates `bytes` from `from` to [`current`](Self::current). Every current v1 format has no
    /// older versions, so this is [`no_migration`]; a future version bump replaces it with a real
    /// step.
    migrate: fn(&[u8], u32) -> Result<Vec<u8>, String>,
}

/// The `regia upgrade-project` migrator of editor format `name` (ADR-7902). Each editor format's
/// own step decides: `editor-layout` v1 -> v2 only added the optional `floating` list (v2 -> v3
/// the optional `instances` map, ADR-8105 (a); v3 -> v4 the `utility:<id>` tab ids, ADR-12507), and
/// `editor-view-state` v1 -> v2 only the optional per-level `panes` map (ADR-12507) and
/// `editor-keymap` v1 -> v2 only the optional `mouse` map (ADR-16754), so the version number is
/// rewritten (the editor reads the older files as they are); a format with no older
/// version has none, and a future bump that changes meaning must add its step here.
fn editor_migrator(name: &str) -> fn(&[u8], u32) -> Result<Vec<u8>, String> {
    match name {
        "editor-layout" => migrate_editor_layout,
        "editor-view-state" => migrate_editor_view_state,
        "editor-keymap" => migrate_editor_keymap,
        _ => no_migration,
    }
}

/// `editor_layout.ron` / `.editor_layout.ron` v1 -> v2 -> v3 -> v4 -> v5: only `format_version`
/// moves (v2 added the optional `floating`; v3 the optional `instances`, and every v1/v2 tab id
/// is instance 0, ADR-8105 (a); v4 the `utility:<id>` tab ids, which no older file holds,
/// ADR-12507; v5 closed tabs, the grid, the motion-database window and pinned Inspectors,
/// ADR-15815, each defaulting so an older file reads as it is).
fn migrate_editor_layout(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if !matches!(from, 1..=4) {
        return Err(format!("no migrator registered from v{from}"));
    }
    let current = regia_core::editor_formats::editor_format("editor-layout").map_or(5, |f| f.version);
    // Refuse what is not a layout (a `root` is required in every version) before rewriting.
    #[derive(serde::Deserialize)]
    struct Layout {
        root: serde::de::IgnoredAny,
    }
    let serde::de::IgnoredAny = ron::from_str::<Layout>(text)
        .map_err(|e| format!("not a layout: {e}"))?
        .root;
    regia_core::version::rewrite_ron_version(text, "format_version", current)
        .map(String::into_bytes)
        .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `editor_view.ron` v1 -> v2: only `format_version` moves; v2 added the optional per-level `panes`
/// map (the orthographic panes' cameras, ADR-12507), and a v1 level keeps its perspective camera.
fn migrate_editor_view_state(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if from != 1 {
        return Err(format!("no migrator registered from v{from}"));
    }
    let current = regia_core::editor_formats::editor_format("editor-view-state").map_or(2, |f| f.version);
    // Refuse what is not a RON struct before rewriting; every field of the file is optional.
    // `IgnoredAny` with a default, not `Option`: RON reads an `Option` only as `Some(..)`/`None`,
    // and the file writes the `levels` map bare.
    #[derive(serde::Deserialize)]
    struct ViewState {
        #[serde(default)]
        levels: serde::de::IgnoredAny,
    }
    let _ = ron::from_str::<ViewState>(text)
        .map_err(|e| format!("not an editor view state: {e}"))?
        .levels;
    regia_core::version::rewrite_ron_version(text, "format_version", current)
        .map(String::into_bytes)
        .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `editor_keymap.ron` v1 -> v2: only `format_version` moves; v2 added the optional `mouse` map
/// (command id to mouse shortcut, ADR-16754), and a v1 file has no mouse shortcuts.
fn migrate_editor_keymap(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if from != 1 {
        return Err(format!("no migrator registered from v{from}"));
    }
    let current = regia_core::editor_formats::editor_format("editor-keymap").map_or(2, |f| f.version);
    // Refuse what is not a keymap before rewriting; `bindings` is optional in every version.
    #[derive(serde::Deserialize)]
    struct Keymap {
        #[serde(default)]
        bindings: std::collections::BTreeMap<String, String>,
    }
    let _ = ron::from_str::<Keymap>(text)
        .map_err(|e| format!("not an editor keymap: {e}"))?
        .bindings;
    regia_core::version::rewrite_ron_version(text, "format_version", current)
        .map(String::into_bytes)
        .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `terrain-mesh-layers-cooked` v1 -> v2 (ADR-8872) and v2 -> v3 (ADR-10407, the packed support
/// pages): [`regia_terrain::upgrade_cooked_mesh_layers`].
fn migrate_meshlayers_cooked(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_terrain::upgrade_cooked_mesh_layers(bytes)
}

/// `.fpak` v1 -> v2 (ADR-10539): every table-of-contents entry gains its blake3 hash; the data
/// area and the header's content hash stay byte for byte (`regia_asset::upgrade_pak_bytes`).
fn migrate_pak(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_asset::upgrade_pak_bytes(bytes).map_err(|e| e.to_string())
}

/// The migrator for a format with no older versions: any `from < current` is a registration gap.
fn no_migration(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let _ = bytes;
    Err(format!("no migrator registered from v{from}"))
}

/// `.fracture.ron` older than the current version: the chunks gain render meshes (ADR-1967).
/// `.destructible.ron` v1 → v2 (ADR-2734): only the version moves; v2's new fields are optional.
fn migrate_destructible(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia::physics::destruction::migrate_destructible(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

fn migrate_fracture(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia_asset_pipeline::fracture::migrate_fracture(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

/// `.camera.ron` v1 → v2 (ADR-3231): only the version moves; v2 adds the `Rail` and `Crane`
/// node kinds, and every v1 file means the same in v2.
fn migrate_camera(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia::framework::camera::asset::migrate_camera(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

/// `config/weather.ron` v1 → v2 (ADR-16458): only the version number moves. v2 adds the
/// particulate kinds and the `particulates` block; a v1 file means the same weather.
fn migrate_weather(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != 1 {
        return Err(format!("no migrator from weather.ron v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia_vfx::migrate_weather_config_ron(text).map(String::into_bytes)
}

/// `.vehicle.ron` older than the current version: v1 becomes the `Simple` drivetrain (ADR-2598);
/// v1 and v2 wheels get the `Damper` tire (v3, ADR-2719); v1 to v3 slip tires get no transients (v4,
/// ADR-3276).
fn migrate_vehicle(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia::physics::vehicle_asset::migrate_vehicle(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

fn migrate_trailer(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia::physics::vehicle_trailer_asset::migrate_trailer(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

fn migrate_aircraft(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia::physics::aero::asset::migrate_aircraft(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

fn migrate_vehicle_snapshot(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia::physics::vehicle_snapshot::migrate_vehicle_snapshot(text)
        .map(String::into_bytes)
        .map_err(|e| format!("{e} ({})", e.code()))
}

/// `.save` older than the current version: v1 becomes v3 with an empty entity id table (the game
/// converts entity references on its next load, ADR-3239); v2 becomes v3 with `next_runtime_id`
/// inferred from its `Runtime` entries (ADR-16582).
fn migrate_save(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia::framework::save_entity_refs::upgrade_save_bytes(bytes).map_err(|e| e.to_string())
}

/// `.netdemo` v1 -> v2 (SP-43, ADR-10748): the version word only, after the file reads whole.
fn migrate_netdemo(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_net::recorder::format::upgrade_netdemo_bytes(bytes).map_err(|e| format!("{} ({e})", e.code()))
}

/// `.netdemoset.ron` (spec 103 § 15.2, ADR-10868): v1 is the only version. A v1 file must load and is returned byte
/// for byte; any other version is `no migrator from netdemoset.ron vN`.
fn migrate_netdemo_set(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    check_netdemo_set(bytes, from)?;
    Ok(bytes.to_vec())
}

/// Validates a demo set without rewriting it; also used for current and newer planned files.
fn check_netdemo_set(bytes: &[u8], from: u32) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("netdemo_set_parse: not UTF-8: {e}"))?;
    regia_net::recorder::demo_set::check_netdemo_set_ron(text, from)
}

/// Reads the version field of a RON document (first, before any other validation).
///
/// Delegates to [`regia_core::version::peek_ron_version`], which parses the top level as a
/// `ron::Value` map and reads the `version` / `format_version` key, so a file whose body does not
/// match the current struct still reports its version.
fn read_ron_version(bytes: &[u8]) -> Result<u32, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia_core::version::peek_ron_version(text)
}

/// Reads a `u32` LE version from a binary header after checking `magic`.
fn read_binary_version(bytes: &[u8], magic: &'static [u8; 4]) -> Result<u32, String> {
    if bytes.len() < 8 {
        return Err("file is too short to hold a header".to_string());
    }
    if &bytes[..4] != magic {
        return Err(format!(
            "bad magic (expected {}, found {})",
            String::from_utf8_lossy(magic),
            String::from_utf8_lossy(&bytes[..4])
        ));
    }
    Ok(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]))
}

/// The v1 cue format has no version field (`docs/formats/audio-cue-v1.md`); a file without one is
/// v1, a file with one (v2, ADR-272) reports it.
fn read_implicit_v1(bytes: &[u8]) -> Result<u32, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    struct Version(u32);
    impl<'de> serde::Deserialize<'de> for Version {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            struct Head;
            impl<'de> serde::de::Visitor<'de> for Head {
                type Value = Version;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("an audio root struct")
                }

                fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Version, M::Error> {
                    let mut version = None;
                    let mut format_version = None;
                    while let Some(key) = map.next_key::<String>()? {
                        let slot = match key.as_str() {
                            "version" => &mut version,
                            "format_version" => &mut format_version,
                            _ => {
                                map.next_value::<serde::de::IgnoredAny>()?;
                                continue;
                            }
                        };
                        if slot.is_some() {
                            return Err(serde::de::Error::custom(format!("duplicate root {key}")));
                        }
                        *slot = Some(map.next_value::<u32>()?);
                    }
                    Ok(Version(format_version.or(version).unwrap_or(1)))
                }
            }
            // deserialize_any accepts named and bare RON structs without requiring an exact
            // Rust struct name. IgnoredAny consumes valid future enum-valued fields as well.
            de.deserialize_any(Head)
        }
    }
    ron::from_str::<Version>(text)
        .map(|head| head.0)
        .map_err(|err| err.to_string())
}

/// Byte offset of the `(` that opens the root struct, skipping whitespace, `//` and (nested)
/// `/* */` comments and an optional struct name before it. `None` when the root is not a
/// parenthesized struct.
fn root_open_paren(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => return Some(i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 1;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b if b.is_ascii_whitespace() || b.is_ascii_alphanumeric() || b == b'_' => i += 1,
            _ => return None,
        }
    }
    None
}

/// `.cue.ron` v1, v2 and v3 → v4: every field a newer version added is optional, so the migration
/// only stamps the version and keeps the rest of the file (comments included) byte for byte. A v1
/// file has no `version` field and gets one after the opening parenthesis; a later file already
/// has one, whose number is rewritten in place (ADR-272, ADR-1697, ADR-16443).
fn migrate_cue(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    stamp_implicit_v1(bytes, from, regia::audio::CUE_VERSION, "cue")
}

/// `.music.ron` v1 → v2: `segment_bars`, `stingers` and `transitions` are optional, so the migration
/// only stamps the version (text-preserving, comments kept).
fn migrate_music(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    stamp_implicit_v1(bytes, from, regia::audio::MUSIC_VERSION, "music")
}

/// Stamps `current` on a RON file whose v1 has no `version` field: rewrites the number when it has
/// one, else inserts the field after the root's opening parenthesis.
fn stamp_implicit_v1(bytes: &[u8], from: u32, current: u32, what: &str) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if read_implicit_v1(bytes)? != from {
        return Err(format!("{what} version changed after planning; nothing written"));
    }
    let open = root_open_paren(text).ok_or_else(|| format!("{what} file has no opening parenthesis"))?;
    let out = if let Some(rewritten) = regia_core::version::rewrite_ron_version(text, "version", current) {
        rewritten
    } else {
        if from >= 2 {
            return Err(format!(
                "{what} v{from} has no safely rewritable root version field"
            ));
        }
        let mut out = String::with_capacity(text.len() + 16);
        out.push_str(&text[..=open]);
        out.push_str(&format!("\n    version: {current},"));
        out.push_str(&text[open + 1..]);
        out
    };
    if read_implicit_v1(out.as_bytes())? != current {
        return Err(format!("{what} root version was not stamped; nothing written"));
    }
    Ok(out.into_bytes())
}

/// `<map>.holes.ron` (terrain holes): a `version` field when present, else v1 (a bare
/// serialised `HolesMask` is version 1, `regia_terrain::HolesMask::from_holes_ron`).
fn holes_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    // An unreadable file is an error, never "version 1 (current)".
    regia_terrain::holes_file_version(text)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `heightfield.raster.json` (a count raster's layout, ADR-8542): the `raster_descriptor` key, read
/// before the typed parse, so a newer file reports its version instead of an unknown field (ADR-8639).
fn terrain_raster_descriptor_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_terrain::source::raster_descriptor_file_version(bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `heightfield.raster.json` v1 -> v2 (ADR-16594): adds `missing_data: "refuse"` (v1 behavior)
/// and stamps `raster_descriptor: 2`.
fn migrate_terrain_raster_descriptor(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != 1 {
        return Err(format!("no migrator registered from v{from}"));
    }
    regia_terrain::source::migrate_raster_descriptor_json(
        bytes,
        regia_terrain::source::ImportLimits::default(),
    )
    .map_err(|e| e.to_string())
}

/// `<name>.keypoints.json` (2D body points, ADR-17670): the `version` key. Another tool's file of that name has
/// no `format: "regia-keypoints"` key and is skipped.
fn mocap_keypoints_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia_asset_pipeline::video_mocap::keypoints_json::keypoint_file_version(text).map_err(|e| e.to_string())
}

/// `heightfield.tiles.json` (a heightfield in several files, ADR-8595): the `terrain_source_tiles`
/// key, read before the typed parse (ADR-8639).
fn terrain_source_tiles_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_terrain::source::tile_set_file_version(bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `manifest-<platform>.json.sig` (ADR-8846): the `format` key. A `.json.sig` file that is
/// not a release signature (another tool's) is skipped, not reported.
fn release_signature_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    Ok(regia_release_chunks::peek_signature_version(bytes).ok())
}

/// `release-evidence.json` (ADR-16774): the `format_version` key, read before the typed parse.
fn release_evidence_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_release_chunks::peek_evidence_version(bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `<map>.viscells.ron` (indoor cells and portals): a `version` field when present, else v1
/// (`regia_render::viscells::viscells_file_version`).
fn viscells_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    // An unreadable file is an error, never "version 1 (current)".
    regia_render::viscells::viscells_file_version(text)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Cooked meshes (`.fckd` with a `CookedMesh` payload): v1 loads with no skin, colour or morph
/// blocks, v1 and v2 load with four skin influences (ADR-1622), and v1 to v3 load with no
/// curvature stream (ADR-16822). `regia_asset::CookedMesh::from_postcard` does this, so upgrading
/// is decode → re-encode at the current version with the cooked header kept. Paks are not
/// rewritten: the loader reads older entries in place.
fn migrate_cooked_mesh(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_asset::migrate_cooked_mesh_file(bytes)?.ok_or_else(|| "not an older cooked mesh".to_string())
}

/// Cooked models (`.fckd` with a `model` payload): v1 has no node table, so upgrading is decode →
/// re-encode at v2 with the table empty and the cooked header kept (ADR-13214). The next cook
/// fills the table.
fn migrate_cooked_model(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_asset::migrate_cooked_model_file(bytes)?.ok_or_else(|| "not an older cooked model".to_string())
}

/// Cooked voxel far proxies (`.fckd` with an `FVOX` payload): v1 (whole cubes) loads with every
/// sub-voxel box full, so upgrading is decode → re-encode at v2 with the cooked header kept
/// (ADR-2655).
fn migrate_voxel_far(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia::render::visbuffer::migrate_cooked_voxel_far_file(bytes)?
        .ok_or_else(|| "not an older voxel far proxy".to_string())
}

/// Cooked clips (`.fckd` with a clip payload): v1 loads with every morph track unbound, v1..v3
/// load with default curve extrapolation (`Hold`) and point notifies (`duration: None`); upgrading
/// decodes and re-encodes at the current version with the cooked header kept.
fn migrate_cooked_clip(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_animation::cooked::migrate_cooked_clip_file(bytes)
}

/// Product viewer packages (`manifest.json` and `mesh.rvm`): v1 -> v2 adds sparse morph targets
/// (ADR-11567). A v1 file has no morph targets and migrates directly to v2.
fn migrate_viewer_package(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_viewer_pack::migrate_v1_to_v2(bytes).map_err(|e| e.to_string())
}

/// Cooked terrain index (`regia_terrain::stream`): v1 -> v2 adds empty heights, holes and material
/// (ADR-8024) and `source_mapping: None` (ADR-8471), one v2 (ADR-8619); decode -> re-encode with the
/// cooked header kept.
fn migrate_terrain_index(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_terrain::stream::migrate_terrain_index_file(bytes)?
        .ok_or_else(|| "not an older terrain index".to_string())
}

/// `.flmap` lightmaps: v1 → v2 adds the empty direction section (ADR-1556), v2 → v3 entries with no
/// key and no seam figures (ADR-2024), v3 → v4 the empty cluster section (ADR-2107), v4 → v5 an
/// empty denoise record with the texels kept RGB9E5 (ADR-2314), v5 → v6 no source hashes
/// (ADR-2656), v6 → v7 one atlas page (every entry on page 0, ADR-3300); texels, coverage and
/// geometry are copied unchanged.
fn migrate_lightmap(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_asset::lightmap::migrate_lightmap_file(bytes)
}

/// `.pgout`: v1 (one untiled cell, no tier or cell hash), v2 (sections without meshes, terrain
/// edits or road decals) and v3 (no set layers) are rewritten as v4 with the same header and
/// content (`regia_procgen::pgout::migrate`). Their prefab records have no overrides, so the result
/// has no override section (ADR-7750); a v4 file, with or without one, comes back unchanged.
fn migrate_pgout(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_procgen::pgout::migrate(bytes).map_err(|e| e.to_string())
}

/// `<map>.terrain.editlayers` v1 → v2 (ADR-8381): heights stay bit-identical; weights and the
/// procgen target are absent.
fn migrate_edit_layers(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_terrain::migrate_edit_layers_bytes(bytes).map_err(|e| e.to_string())
}

/// `.material.ron`: the loader runs the v1 → v2 chain, so upgrading is load → re-save.
fn migrate_material(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_asset::migrate_material_ron_bytes(bytes).map_err(|e| e.to_string())
}

/// Terrain layer files: the loader runs the registered migrator chain (`regia_terrain::layers`),
/// so upgrading is load → re-save at the current version.
fn migrate_terrain_layers(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let layers = regia_terrain::TerrainLayers::from_ron(text).map_err(|e| e.to_string())?;
    let out = layers.to_ron().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.audiopatch.ron` v1 → v2 (ADR-7226): every v2 field is optional, so the file is checked by the
/// loader (which runs the migrator chain and refuses a v1 file that already uses a v2 field) and
/// then only its version number is rewritten, comments and layout kept.
fn migrate_patch(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::audio::AudioPatchDef::from_ron(text).map_err(|e| e.to_string())?;
    bump_ron_version(text, regia::audio::PATCH_VERSION)
}

/// `.vehicleaudio.ron`: v1 → v2 only adds optional fields that default to off (ADR-17355), so a
/// file that loads only needs its version number rewritten (comments and layout kept). A v1 file
/// that already names a v2 field was silent there; rewriting the number would switch it on, so it
/// is refused.
fn migrate_vehicle_audio(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let old = regia::audio::VehicleAudioDef::from_ron(text).map_err(|e| e.to_string())?;
    let current = regia::audio::VEHICLE_AUDIO_VERSION;
    let new = regia_core::version::rewrite_ron_version(text, "format_version", current)
        .ok_or_else(|| "no root `format_version` number".to_string())?;
    match regia::audio::VehicleAudioDef::from_ron(&new) {
        Ok(def) if def == old => Ok(new.into_bytes()),
        _ => Err("a version 1 file names a version 2 field; remove it, then upgrade".to_string()),
    }
}

/// `.shots.ron`: v1 → v2 adds optional `rotation`, v2 → v3 allows path and look-at tail control
/// keys (ADR-8640), and v3 → v4 allows scalar/rotation tail control keys and optional `takes` /
/// `active_take` (ADR-14432), so upgrading is load → re-save at the current version.
fn migrate_shots(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let sequence = regia::framework::shots::ShotSequence::from_ron(text).map_err(|e| e.to_string())?;
    sequence
        .to_ron()
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.meta` v1 → v2 (ADR-7819): the loader's step turns the `lossless_clips` setting off; v2 → v3
/// (ADR-10569) drops `support_box` and `sites` from a `fracture` block that named them (a v2 importer
/// ignored both). v3 → v4 (ADR-13933, ADR-13956, ADR-14068) drops `lossless_clip_names` from a v3
/// file (v3 importers ignored it) while `BvhRetarget.setup` needs no rewrite. v4 → v5 (ADR-16599)
/// drops static mesh `attach_points` from a v4 file (v4 importers ignored them). A file whose settings the steps leave as they were only needs its version rewritten
/// (comments and layout kept); one whose settings changed is written back from the migrated sidecar.
fn migrate_meta(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let opts = ron::Options::default().with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME);
    let raw: regia_asset::MetaSidecar = opts.from_str(text).map_err(|e| e.to_string())?;
    let meta = regia_asset::MetaSidecar::from_ron(bytes).map_err(|e| e.to_string())?;
    if meta.settings == raw.settings {
        regia_core::version::rewrite_ron_version(text, "format_version", meta.format_version)
            .map(String::into_bytes)
            .ok_or_else(|| "no root `format_version` number".to_string())
    } else {
        meta.to_ron_string()
            .map(String::into_bytes)
            .map_err(|e| e.to_string())
    }
}

/// A functional-test report (`format_version`, `tests`, `build`, `seed`), or `Ok(None)` for other
/// JSON. `format` and `schema` belong to match-result and the jewelry contracts, which share `.json`.
fn probe_test_report(bytes: &[u8]) -> Result<Option<u32>, String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Ok(None);
    };
    let Some(obj) = value.as_object() else {
        return Ok(None);
    };
    if obj.contains_key("format") || obj.contains_key("schema") {
        return Ok(None);
    }
    if !obj.get("tests").is_some_and(serde_json::Value::is_array) {
        return Ok(None);
    }
    if !obj.get("build").is_some_and(serde_json::Value::is_string) {
        return Ok(None);
    }
    if obj.get("seed").and_then(serde_json::Value::as_u64).is_none() {
        return Ok(None);
    }
    match obj.get("format_version").and_then(serde_json::Value::as_u64) {
        Some(version) => u32::try_from(version)
            .map(Some)
            .map_err(|_| "test-report format_version does not fit u32".to_string()),
        None => Ok(None),
    }
}

/// Test-report v1 → v2 (ADR-7980): `notes` defaults to empty. The loader stamps the current version.
fn migrate_test_report(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != 1 {
        return Err(format!("no migrator registered from v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let report = regia_framework::functional::report::TestReport::from_json(text)?;
    report
        .to_json()
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.soft.ron` v1 → v2 (ADR-10405): the loader stamps version 2 and leaves plasticity absent.
fn migrate_soft(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != 1 {
        return Err(format!("no migrator registered from v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let source = regia::physics::cloth::asset::SoftSource::from_ron_str(text).map_err(|e| e.to_string())?;
    source
        .to_ron_string()
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `luamod.ron` v1 → v2 (ADR-16075): v2 adds the optional `parallel_tick`. Upgrading rewrites only
/// `format_version` and keeps every other byte.
fn migrate_luamod(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_script_lua::migrate_luamod_ron(text).map(String::into_bytes)
}

/// `luastate` v1 → v2 (ADR-10405): decode (v1 gains `mount: None`) and write the current container.
fn migrate_luastate(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != 1 {
        return Err(format!("no migrator registered from v{from}"));
    }
    regia_script_lua::upgrade_luastate(bytes)
}

/// `.sight.ron`: a missing `format_version` is version 0 (ADR-10405, ADR-10473). An unparsable
/// file reads as 0 too and fails in the migrator with the parser message, the same as theme.
fn read_fog_sight_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    Ok(Some(regia_core::version::peek_ron_version(text).unwrap_or(0)))
}

/// `.sight.ron` version 0 → 1 (ADR-10405). A versionless file is version 0.
fn migrate_fog_sight(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    regia_agent::fog_sight::migrate_bytes(bytes, from)
}

/// Version of a standalone `luastate` blob (`RLST` + `u32` LE). Anything else is not this format.
/// Probes a `regia-web-package.json` manifest's `format_version` without a full parse, returning
/// `Ok(None)` when the JSON does not carry the `regia.web_package/1` schema marker.
fn web_package_manifest_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Err("not JSON".to_owned());
    };
    if value.get("schema").and_then(serde_json::Value::as_str) != Some("regia.web_package/1") {
        return Ok(None);
    }
    value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .map(Some)
        .ok_or_else(|| "format_version missing".to_owned())
}

fn luastate_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    if bytes.len() < 8 || &bytes[..4] != regia_script_lua::LUASTATE_MAGIC.as_slice() {
        return Ok(None);
    }
    Ok(Some(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])))
}

/// `text` with its `version` set to `current`, the rest byte for byte (hand-written files keep
/// their comments).
fn bump_ron_version(text: &str, current: u32) -> Result<Vec<u8>, String> {
    regia_core::version::rewrite_ron_version(text, "version", current)
        .map(String::into_bytes)
        .ok_or_else(|| "no root `version` number".to_string())
}

/// `.atlas.ron`: v1 → v2 only adds the optional `AtlasSource::filter` and
/// `AtlasSpriteSource::normal`, so a file that loads only needs its version number rewritten
/// (comments and layout kept).
fn migrate_atlas(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let atlas = regia::two_d::atlas::AtlasSource::from_ron(text).map_err(|e| e.to_string())?;
    bump_ron_version(text, atlas.version)
}

/// `.tilemap.ron`: v1 → v2 only adds `Orientation` variants (ADR-2597), v2 → v3 only the
/// optional `TileDef::scene` (ADR-12509) and v3 → v4 only the optional `TilesetDef::properties`,
/// so a file that loads only needs its version number rewritten (comments and layout kept).
fn migrate_tilemap(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let map = regia::two_d::tilemap::TileMapAsset::from_ron(text).map_err(|e| e.to_string())?;
    bump_ron_version(text, map.version)
}

/// `.autotile.ron`: v1 → v2 only adds the `WangCorner` layout (ADR-2597); same rewrite.
fn migrate_autotile(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let set = regia::two_d::autotile::AutoTileSet::from_ron(text).map_err(|e| e.to_string())?;
    bump_ron_version(text, set.version)
}

/// `.seq.ron`: v1 → v2 only adds variants and optional fields (Bezier tangents, clip, audio and
/// sub-sequence tracks, ADR-1880), and v2 → v3 only optional fields (spatial sound sections, the
/// voice time scale, looping sub-sequences, ADR-2405), v3 → v4 only a variant (video sections,
/// ADR-2862), v4 → v5 only optional root fields (spawnables, `restore_on_stop`, ADR-2948), and
/// v5 → v6 only a variant and an optional field (event tracks, `locked`, ADR-8105), and v6 → v7
/// only the optional root `length` (ADR-12509), so a file that loads only needs its version
/// number rewritten.
fn migrate_sequence(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    use regia::framework::sequencer::Sequence;
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let sequence = Sequence::from_ron(text).map_err(|e| e.to_string())?;
    let bumped = bump_ron_version(text, sequence.version)?;
    // Most steps only add fields whose defaults are the old behavior, so the file keeps every
    // byte but its version. The v4 → v5 step (ADR-3197) writes `doppler: 0.0` on spatial
    // sections (Doppler is on by default in v5): when the bumped text would read differently from
    // the migrated sequence, the migrated sequence is saved instead.
    let reread = std::str::from_utf8(&bumped)
        .map_err(|e| e.to_string())
        .and_then(|t| Sequence::from_ron(t).map_err(|e| e.to_string()))?;
    if reread == sequence {
        Ok(bumped)
    } else {
        sequence
            .to_ron()
            .map(String::into_bytes)
            .map_err(|e| e.to_string())
    }
}

/// `.navlanes.ron`: v1 → v2 only adds the optional `weight` and `opposite` (ADR-2133): a file that
/// loads only needs its version number rewritten.
fn migrate_navlanes(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_nav::migrate_nav_lanes(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `asset_collections.ron`: v1 → v2 only adds the optional `parent`, `color` and
/// `include_children` (ADR-14936), so the step rewrites the version number.
fn migrate_asset_collections(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_asset::asset_collections::migrate_asset_collections(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `config/net.ron`: v1 → v2 adds optional entropy settings (ADR-4854).
fn migrate_net_settings(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_net::settings::migrate_net_settings(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.netprofile.ron`: v1 → v2 only adds the optional `rate_tiers` (ADR-8031) and
/// `extrapolation_gate_m` (ADR-8522), so the step rewrites the version number.
fn migrate_net_profile(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_net::profile::NetProfile::migrate_ron(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `server.toml`: v1/v2 → v3 adds optional persistence, bots and entropy (ADR-4854);
/// v3 → v4 adds optional `levels.playlist` (ADR-8345). The step rewrites the version line.
fn migrate_server_toml(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_net::server_host::config::migrate_server_toml(text).map(String::into_bytes)
}

/// `hub.toml` v1 or v2 to v3: v1 → v2 appends the relay with it off (ADR-10397); v2 → v3 adds the
/// optional `limits.per_address_ceiling_per_sec` and `limits.peers_per_address` (ADR-10900,
/// ADR-11115). See [`regia_net::lobby::hub::migrate_hub_toml`].
fn migrate_hub_toml(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_net::lobby::hub::migrate_hub_toml(text).map(String::into_bytes)
}

/// `.rules.ron` v1 -> v2 rewrites the version number and keeps every other byte (v1 files have no
/// `pause` field, so the shapes are the same; spec 124 § 18). A current file stays as it is; any
/// newer `format_version` is refused.
fn migrate_rules_ron(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::framework::ruleset_file::migrate_rules_ron(text).map(String::into_bytes)
}

/// `<map>.meshlayers.ron` and `<map>.passages.ron` v1 -> v2 -> v3 rewrite the version number.
/// v2 adds optional `render_only` and `cover` on a layer (ADR-10408), v3 optional `voxel_volumes` and
/// `voxel_seam_mm` on the document (ADR-16872); a passages file has no shape change.
/// A file at the current version is returned unchanged. The file must load as one of the two.
fn migrate_terrain_mesh_layers(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let current = regia_world_geom::meshlayers::MESH_LAYERS_FORMAT_VERSION;
    if from == 0 || from > current {
        return Err(format!("no migrator registered from v{from}"));
    }
    if from == current {
        return Ok(bytes.to_vec());
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let loads = regia_world_geom::meshlayers::MeshLayersDocument::from_ron(text).is_ok()
        || regia_world_geom::passages::PassagesDocument::from_ron(text).is_ok();
    if !loads {
        return Err("terrain-mesh-layers: the file does not load".into());
    }
    regia_core::version::rewrite_ron_version(text, "version", current)
        .map(String::into_bytes)
        .ok_or_else(|| "terrain-mesh-layers: no top-level version".into())
}

/// `.playlist.ron` v1 -> v2 rewrites the version number and keeps every other byte (the shape did
/// not change; v2's reader refuses unknown fields inside `order`, ADR-10064). Any other
/// `format_version` is refused.
fn migrate_playlist_ron(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_net::formats::migrate_playlist_ron(text).map(String::into_bytes)
}

/// `bans.ron`: v1 → v2 rewrites every bare IPv6 `Address` entry to its `/128` form, preserving
/// the exact-address meaning v1 defined (ADR-4936).
fn migrate_bans(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_net::session::bans::migrate_bans(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.render_job.ron`: v1 → v2 only adds the optional `bindings` table (ADR-1880), v2 → v3 the
/// optional `output.encode` (ADR-3369), v3 → v4 the optional `product` block (ADR-2757) and v4 → v5 the
/// optional `camera`, `exposure_ev` and `setup` (ADR-17263): a file
/// that loads only needs its version number rewritten.
fn migrate_render_job(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let job = regia_agent::render_job::RenderJob::from_ron(text).map_err(|e| e.to_string())?;
    bump_ron_version(text, job.version)
}

/// `.scatter.ron`: v1 (one rule) loads as a one-class v2 set (`ScatterSet::from_v1`); upgrading
/// re-saves it at v2.
fn migrate_scatter(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let set = regia_terrain::ScatterSet::from_ron(text, None).map_err(|e| e.to_string())?;
    let out = set.to_ron().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `<map>.holes.ron`: v1 → v2 only adds the optional named holes (ADR-1595), so upgrading is
/// load (`HolesMask::from_holes_ron` reads v1) → re-save at v2.
fn migrate_holes(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let mask = regia_terrain::HolesMask::from_holes_ron(text).map_err(|e| e.to_string())?;
    let out = mask.to_holes_ron().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.vfx.ron`: the loader runs the v1 → v10 chain (`VfxSystemDef::from_ron`), so upgrading is
/// load, then re-save at the current version.
fn migrate_vfx(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let def = regia_vfx::VfxSystemDef::from_ron(text).map_err(|e| e.to_string())?;
    def.to_ron().map(String::into_bytes).map_err(|e| e.to_string())
}

/// `.matgraph.ron`: the loader runs the v1 → v8 migration chain (ADR-14432 adds optional
/// `shared_param_sets`, `layers`, `SharedParam` and named reroute nodes; ADR-16099 the optional
/// `domain`), so upgrading is load → re-save at the current version.
fn migrate_matgraph(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let graph = regia_matgraph::MaterialGraph::from_ron(text).map_err(|e| e.to_string())?;
    let out = graph.to_ron().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// Cooked material graph version 1 → 2 (ADR-15812). Version 1 becomes one permutation listed
/// for every render tier. A current payload is loaded and written again. Cooked bytes are a
/// cache, not a project source file, so this is not a `formats()` row.
///
/// # Errors
///
/// The bytes are not a cooked material graph this engine can read. A newer version is refused
/// and the input is left unchanged by the caller.
pub fn migrate_cooked_matgraph(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let cooked = regia_matgraph::CookedMaterialGraph::from_postcard(bytes).map_err(|err| err.to_string())?;
    cooked.to_postcard().map_err(|err| err.to_string())
}

/// `.matfunc.ron`: the loader runs the v1 → v6 migration chain (ADR-14432 adds optional library
/// metadata and optional function input defaults), so upgrading is load → re-save at the current
/// version.
fn migrate_matfunc(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let function = regia_matgraph::MaterialFunction::from_ron(text).map_err(|e| e.to_string())?;
    let out = function.to_ron().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.matinst.ron`: v1 → v2 (`switches` is optional) and v2 → v3 (`parent` may name another
/// `.matinst.ron`, ADR-10463) only move the version, so upgrading is load (the loader runs the
/// chain) → re-save at the current version.
fn migrate_matinst(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let instance = regia_matgraph::MaterialInstance::from_ron(text).map_err(|e| e.to_string())?;
    let out = instance.to_ron().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.animgraph.ron`: the loader runs the registered chain (v1 → v2 adds inertialization
/// transitions), so upgrading is load → re-save at the current version.
fn migrate_animgraph(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let graph = regia_animation::AnimGraph::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = graph.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.drivers.ron`: v1 → v2 adds optional `Curve::{pre, post}` extrapolation (ADR-14432), so
/// upgrading is load → re-save at v2.
fn migrate_drivers(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let set = regia_animation::DriverSet::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = set.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// Loading an older `.animedit.ron` supplies the optional v2 crop and stretch and
/// infers unweighted v3 handles from the stored key kinds before re-saving.
fn migrate_animedit(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let document = regia_animation::AnimEditDocument::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = document.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.spring.ron`: v1 → v2 adds the per-joint angle limits (`joint_limits`, ADR-15797) and the
/// optional chain fields `tuning`, `stretch` and `root_travel` (ADR-16722). All are off by default,
/// so upgrading is load → re-save at v2.
fn migrate_spring(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_animation::migrate_spring(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.montage.ron`: v1 → v2 only adds fields with defaults (warp window modes and anchors, the
/// rate curve, segment links; spec 34, ADR-1645), so upgrading is load → re-save at v2.
fn migrate_montage(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let montage = regia_animation::Montage::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = montage.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// Scene files (`.level.ron`, `.prefab.ron`): the loader runs the registered chain
/// (`regia_scene::format`, v1 → v2 adds the level atmosphere), so upgrading is load →
/// re-save at the current version.
fn migrate_scene(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let file = regia_scene::format::SceneFile::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = file.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `kit.json` (ADR-10404). A missing `format_version` is version 1.
/// The version of a layer file (`<level>.<layer>.layer.ron`) as `upgrade-project` lists it: the scene
/// version of its records, because the container has only its first version. A newer container
/// counts as newer than every scene version this engine has.
fn layer_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let (container, scene) = regia_scene::layer_file::layer_file_versions(text)?;
    Ok(Some(
        if container > regia_scene::layer_file::LAYER_FILE_FORMAT_VERSION {
            scene.max(regia_scene::format::SCENE_FORMAT_VERSION + 1)
        } else {
            scene
        },
    ))
}

/// Brings the records of a layer file to the current scene version. The level they belong to is
/// checked as a whole by [`check_split_levels`].
fn migrate_layer_file(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let path = Path::new("level.layer.layer.ron");
    super::upgrade_components::LevelPart::read(path, bytes)?.to_bytes()
}

/// Whether the file at `path` holds only a part of its level's records: a layer file, or a level
/// with layer files beside it.
fn is_level_part(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.ends_with(regia_scene::layer_file::LAYER_FILE_SUFFIX)
        || (name.ends_with(regia_scene::level_dir::LEVEL_FILE_SUFFIX)
            && regia_scene::layer_file::list_layer_files(path).is_ok_and(|files| !files.is_empty()))
}

/// Assembles every level that has a part among `staged` from its migrated parts and validates it: a
/// parent link may lead from one part into another. Returns one error per level that fails.
fn check_split_levels(project: &Path, staged: &[StagedFile], dirs: &[StagedDir]) -> Vec<String> {
    use regia_scene::layer_file::{LAYER_FILE_SUFFIX, list_layer_files, merge_layer_files, parse_layer_file};
    use regia_scene::level_dir::LEVEL_FILE_SUFFIX;
    let mut levels = std::collections::BTreeSet::new();
    for file in staged {
        let name = file.rel.file_name().unwrap_or_default().to_string_lossy();
        if let Some(rest) = name.strip_suffix(LAYER_FILE_SUFFIX) {
            // A layer name holds no dot.
            if let Some((level, _)) = rest.rsplit_once('.') {
                levels.insert(file.rel.with_file_name(format!("{level}{LEVEL_FILE_SUFFIX}")));
            }
        } else if name.ends_with(LEVEL_FILE_SUFFIX) {
            levels.insert(file.rel.clone());
        }
    }
    let text = |path: &Path| -> Result<String, String> {
        let bytes = match staged.iter().find(|file| project.join(&file.rel) == path) {
            Some(file) => file.output.clone(),
            None => std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?,
        };
        String::from_utf8(bytes).map_err(|e| format!("{}: not UTF-8: {e}", path.display()))
    };
    let check = |level: &Path| -> Result<(), String> {
        let layers = list_layer_files(level).map_err(|e| e.to_string())?;
        if layers.is_empty() {
            return Ok(());
        }
        use regia_scene::level_dir::{
            LevelDirError, LevelForm, level_form, level_paths, read_level_dir_unvalidated,
        };
        let mut scene = match level_form(level) {
            Ok(LevelForm::File) => regia_scene::format::SceneFile::from_ron_str_unvalidated(&text(level)?)
                .map_err(|e| e.to_string())?,
            Ok(LevelForm::Dir) => {
                let (_, dir) = level_paths(level);
                let path = dirs
                    .iter()
                    .find(|d| project.join(&d.rel) == dir)
                    .map_or(dir, StagedDir::copy);
                read_level_dir_unvalidated(&path).map_err(|e| e.to_string())?.0
            }
            Err(LevelDirError::NotFound(_)) => return Ok(()),
            Err(err) => return Err(err.to_string()),
        };
        let mut files = Vec::new();
        for (_, path) in layers {
            let file = parse_layer_file(&path, &text(&path)?).map_err(|e| e.to_string())?;
            files.push((path, file));
        }
        merge_layer_files(&mut scene, files).map_err(|e| e.to_string())
    };
    levels
        .iter()
        .filter_map(|rel| {
            let err = check(&project.join(rel)).err()?;
            Some(format!("{} with its layer files: {err}", rel.display()))
        })
        .collect()
}

fn kit_manifest_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_core::kit_manifest::kit_manifest_file_version(bytes)
}

/// `kit.json` v1 → v2: write `format_version` and keep every other key.
fn upgrade_kit_manifest(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    regia_core::kit_manifest::migrate_kit_manifest(bytes, from)
}

/// `<name>.overview.json` (ADR-10404). A missing `overview_descriptor` is version 1.
fn overview_descriptor_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_terrain::overview_artifact::overview_file_version(bytes)
}

/// Overview descriptor v1 → v2: drop unknown top-level keys and stamp `descriptor_digest`.
fn upgrade_overview_descriptor(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    regia_terrain::overview_artifact::migrate_overview_descriptor(bytes, from)
}

/// `.variant.ron`: a missing `format_version` reads as 0 (hand-written v1 shape).
fn read_prefab_variant_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    Ok(Some(regia_core::version::peek_ron_version(text).unwrap_or(0)))
}

/// `.variant.ron` v0 and v1 to v2 (ADR-2323, ADR-12507): load (the loader migrates), then re-save.
fn migrate_prefab_variant(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let file =
        regia_scene::prefab_variant::PrefabVariantFile::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = file.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.rprof.json`: the `format_version` of the JSON document, 0 when it is left out.
fn read_profile_capture_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let found = value.get("format_version").and_then(Value::as_u64).unwrap_or(0);
    Ok(Some(u32::try_from(found).unwrap_or(u32::MAX)))
}

/// `.rprof.json` v0 to v1 (ADR-2323) and v1 to v2 (ADR-7325, the optional per-thread timeline):
/// the reader reads both older shapes as the current one (no timeline), so upgrading is read, then
/// write at the current version.
fn migrate_profile_capture(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let capture =
        regia_telemetry::profile_capture::ProfileCapture::from_json(text).map_err(|e| e.to_string())?;
    capture
        .to_json()
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.theme.ron`: v0 files are the pre-v1 `UiTheme` serde shape and carry no version field, so a
/// missing version reads as 0 (an unparsable file reads as 0 too and fails in the migrator with
/// the parser message).
fn read_theme_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    Ok(Some(regia_core::version::peek_ron_version(text).unwrap_or(0)))
}

/// `config/audio.ron` (`audio-buses`): the stored `version` (0 when absent); `None` for an
/// `audio.ron` that is not a bus layout.
fn read_audio_buses_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(None);
    };
    Ok(regia::audio::BusLayout::from_ron(text)
        .ok()
        .map(|layout| layout.version))
}

/// `config/audio.ron` v0 → v1 (ADR-8354): inserts `version: 1` and keeps every other byte
/// (`regia_audio::migrate_audio_buses_ron`).
fn migrate_audio_buses(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::audio::migrate_audio_buses_ron(text).map(String::into_bytes)
}

/// `.theme.ron` v0 to the current version: the loader runs the v0 migrator
/// (`regia_ui::theme_migrate`), so upgrading is load, then re-save at the current version.
/// v1 to v2 only adds fields (ADR-8105 (e)): the file is checked by the loader and only its
/// `format_version` number is rewritten, every other byte kept.
fn migrate_theme(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let file = regia_ui::parse_theme_ron(text, "theme.ron").map_err(|e| e.to_string())?;
    if from >= 1 {
        return regia_core::version::rewrite_ron_version(
            text,
            "format_version",
            regia_ui::THEME_FORMAT_VERSION,
        )
        .map(String::into_bytes)
        .ok_or_else(|| "theme file has no top-level `format_version`".to_owned());
    }
    let out = file.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `.ui.ron` v1 → v2 (ADR-1381): v2 only adds the menu widgets, so upgrading rewrites the root
/// `version` number and keeps the rest of the file byte for byte (`regia_ui::upgrade_ui_ron`).
fn migrate_ui(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_ui::upgrade_ui_ron(text, "ui.ron")
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.uisettings.ron` v1 → v2 (ADR-8252): v2 adds the optional `scale_mode`. Upgrading rewrites
/// only the root `version` number and keeps every other byte.
fn migrate_uisettings(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_ui::migrate_ui_settings_ron(text).map(String::into_bytes)
}

/// `content-manifest.ron` v1 → v2 (ADR-14077): v2 adds `sequence` (0 when the v1 file omitted it).
fn migrate_content_manifest(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    regia_asset::content::migrate_content_manifest(bytes, from)
}

/// `.bake.ron` (GI bake descriptions): v0 files have no `format_version` (read as 0).
fn read_bake_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    Ok(Some(regia_pt::bake_desc::bake_desc_version(text)))
}

/// `.bake.ron` v0 → v1 → v2 → v3: stamps `format_version` (v0) or rewrites its number (v1, v2),
/// turns a v0-v2 root `sun: Some(s)` into `suns: [s]` (v3, ADR-7818) and keeps the rest of the file
/// byte for byte (`regia_pt::bake_desc::migrate_bake_ron`).
fn migrate_bake(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_pt::bake_desc::migrate_bake_ron(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.logic.ron` v1 → v3: v2 adds the optional `entity_vars` and `world_vars` (ADR-8900), v3 the
/// editor-only `comment_frames` and `reroutes` (ADR-14432). Both steps are additive, so the file is
/// checked by the loader and only its root `format_version` number is rewritten, every other byte
/// kept.
fn migrate_logic(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if !regia_ai::logic::logic_migration_sources().contains(&from) {
        return Err(format!("no migrator registered from .logic.ron v{from}"));
    }
    regia_ai::LogicGraphDef::from_ron(text).map_err(|e| e.to_string())?;
    regia_core::version::rewrite_ron_version(text, "format_version", regia_ai::logic::LOGIC_FORMAT_VERSION)
        .map(String::into_bytes)
        .ok_or_else(|| "logic graph has no top-level `format_version`".to_owned())
}

/// `.uianim.ron` v1 → v2 (ADR-8900): v2 only adds the optional frame `events`. The file is checked
/// by the loader; a root `format_version` has its number rewritten (every other byte kept), and a
/// v1 file without the field (read as v1) is re-saved by the loader at v2.
fn migrate_uianim(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if !regia_ui::anim_timeline::uianim_migration_sources().contains(&from) {
        return Err(format!("no migrator registered from .uianim.ron v{from}"));
    }
    let lib = regia_ui::anim_timeline::UiAnimLibrary::from_ron(text).map_err(|e| e.to_string())?;
    match regia_core::version::rewrite_ron_version(
        text,
        "format_version",
        regia_ui::anim_timeline::UIANIM_FORMAT_VERSION,
    ) {
        Some(out) => Ok(out.into_bytes()),
        None => lib
            .to_ron_string()
            .map(String::into_bytes)
            .map_err(|e| e.to_string()),
    }
}

/// `.statetree.ron` v1/v2 → v3: v2 and v3 only add optional fields (v3 adds `enter_bind`,
/// ADR-14432), so upgrading rewrites the root `format_version` number and keeps the rest of the
/// file byte for byte (`regia_ai::state_tree::migrate_ron_to_latest`, spec 38).
fn migrate_statetree(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_ai::state_tree::migrate_ron_to_latest(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.bt.ron` v1 → v2: inserts or rewrites the root `format_version` and keeps every other byte
/// (`regia_ai::migrate_bt_ron`, ADR-4543).
fn migrate_bt(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_ai::migrate_bt_ron(text).map(String::into_bytes)
}

/// `.spatialquery.ron` v1 → v2: v2 only adds the `Custom` generator and test, so upgrading rewrites the
/// root `format_version` number and keeps the rest of the file byte for byte
/// (`regia_ai::spatial_query::migrate_ron_v1_to_v2`, ADR-2709).
fn migrate_spatialquery(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_ai::spatial_query::migrate_ron_v1_to_v2(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// Whether registry pattern `pattern` owns file name or project-relative path `path`.
///
/// Delegates to [`regia_core::editor_formats::editor_file_owns`]: `/name` is a whole file name, a
/// `/` pattern with another `/` is a project-relative path, `~suffix` ignores ASCII case
/// (ADR-7978), and anything else is a file-name suffix.
fn owns_name(pattern: &str, path: &str) -> bool {
    regia_core::editor_formats::editor_file_owns(pattern, path)
}

/// First JSON line of a co-editing session log (`docs/formats/collab-session-log.md`).
///
/// `Ok(None)` when the line is not a `regia.collab.session_log` header, so a foreign file that
/// happens to sit in `.regia/collab/sessions/` is skipped. A header of that kind with no
/// `format_version` is an error.
fn session_log_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let Some(line) = text.lines().next() else {
        return Ok(None);
    };
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return Ok(None);
    };
    if value.get("kind").and_then(|kind| kind.as_str()) != Some("regia.collab.session_log") {
        return Ok(None);
    }
    match value.get("format_version").and_then(|version| version.as_u64()) {
        Some(version) => u32::try_from(version)
            .map(Some)
            .map_err(|_| "format_version does not fit a u32".to_string()),
        None => Err("collab session log header is missing format_version".to_string()),
    }
}

/// The first postcard field of `bytes` as a `u32` (an unsigned LEB128 varint of at most five bytes):
/// the `format_version` of the postcard files that store it first (`.convc`, `<map>.weights.bin`).
fn postcard_leading_u32(bytes: &[u8]) -> Result<u32, String> {
    let mut value: u64 = 0;
    for (i, byte) in bytes.iter().take(5).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return u32::try_from(value).map_err(|_| "the leading version does not fit a u32".to_string());
        }
    }
    Err("the file does not start with a postcard version number".to_string())
}

/// `hub.toml`: the top-level `format_version` (absent reads as 1, as the hub does).
fn hub_toml_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_string())?;
    match table.get("format_version") {
        None => Ok(Some(1)),
        Some(value) => value
            .as_integer()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| "format_version is not a non-negative integer".to_string()),
    }
}

/// `server.toml`: the top-level `format_version` (absent reads as 1, as the server does).
fn server_toml_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| e.message().to_string())?;
    match table.get("format_version") {
        None => Ok(Some(1)),
        Some(value) => value
            .as_integer()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| "format_version is not a non-negative integer".to_string()),
    }
}

/// `permutations.json`: the root `format_version`.
fn permutations_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .map(Some)
        .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `asset_registry.bin` / `<pak>.registry.bin`: the 8-byte magic, then the `u32` LE version.
fn asset_registry_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    if bytes.len() < 12 || bytes[..8] != regia_asset::registry::REGISTRY_MAGIC {
        return Err("bad magic (expected an asset registry file)".to_string());
    }
    let mut version = [0u8; 4];
    version.copy_from_slice(&bytes[8..12]);
    Ok(Some(u32::from_le_bytes(version)))
}

/// `<map>.meshlayers.ron` and `<map>.passages.ron`: the root `version` (read alone, so a newer file
/// with unknown fields still reports its version).
fn meshlayers_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_world_geom::meshlayers::peek_version(text)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `.convc` and `<map>.weights.bin`: postcard with the version first.
fn postcard_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    postcard_leading_u32(bytes).map(Some)
}

/// `.table.ron`: the envelope's `format_version`; a bare `[...]` row list is v0.
fn data_table_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    if let Ok(version) = regia_core::version::peek_ron_version(text) {
        return Ok(Some(version));
    }
    regia_asset::data_table::RawTable::from_ron(text)
        .map(|table| Some(table.source_version))
        .map_err(|issue| issue.to_string())
}

/// `.table.ron` v0 (a bare row list) → v1: read through the loader's migration chain, write the
/// v1 envelope.
fn migrate_data_table(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let raw = regia_asset::data_table::read_raw_ron(text).map_err(|issue| issue.to_string())?;
    Ok(raw.to_ron().into_bytes())
}

/// The version of a `.data.ron`: `0` for the editor's pre-unification envelope (ADR-7234, an
/// unnamed record with `type_path`), else its `format_version` (ADR-7257).
fn data_asset_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_asset::data_asset::data_asset_version(text)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `.data.ron` v0 (the editor's envelope before ADR-7257) → v1: the `DataAsset(format_version,
/// type, value)` envelope, the value's text kept as written. A short type name (no `::`), which v0
/// accepted, is refused: v1 needs the full path and this tool has no game registry to resolve it.
fn migrate_data_asset(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    match regia_asset::data_asset::upgrade_editor_envelope(text) {
        Ok(Some(upgraded)) => {
            let header =
                regia_asset::data_asset::DataAssetFile::header(&upgraded).map_err(|e| e.to_string())?;
            if !header.type_path.contains("::") {
                return Err(format!(
                    "`{}` is a short type name; write the full type path (or open and save the file in the editor)",
                    header.type_path
                ));
            }
            Ok(upgraded.into_bytes())
        }
        Ok(None) => Ok(bytes.to_vec()),
        Err(e) => Err(e.to_string()),
    }
}

/// `.session.ron` v1 → v2 only adds the optional role field `remote` (ADR-2137): a v1 file that
/// parses only needs its version number rewritten.
fn migrate_session(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_project_upgrade::session::Session::parse(text).map_err(|e| e.to_string())?;
    regia_core::version::rewrite_ron_version(
        text,
        "format_version",
        regia_project_upgrade::session::SESSION_FILE_VERSION,
    )
    .map(String::into_bytes)
    .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `config/validation.ron` v1 → v2 only adds the optional `write_check` field (ADR-16449): a v1
/// file that parses only needs its version number rewritten.
fn migrate_validation(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_asset_pipeline::validation_rules::ValidationFile::from_ron(text).map_err(|e| e.to_string())?;
    regia_core::version::rewrite_ron_version(
        text,
        "format_version",
        regia_asset_pipeline::validation_rules::VALIDATION_FILE_FORMAT_VERSION,
    )
    .map(String::into_bytes)
    .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `config/source_lint.ron` v1 → v2 only adds the optional `input_limits` overlay (ADR-13212): a
/// v1 policy that parses only needs its version number rewritten.
fn migrate_source_lint(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_asset_pipeline::source_lint::SourceLintPolicy::from_ron(text).map_err(|e| e.to_string())?;
    regia_core::version::rewrite_ron_version(
        text,
        "format_version",
        regia_asset_pipeline::source_lint::SOURCE_LINT_POLICY_VERSION,
    )
    .map(String::into_bytes)
    .ok_or_else(|| "no root `format_version` number".to_string())
}

/// `input_overrides.ron` v1 (no `format_version`, no `slots`), v2 (no gyro sources) and v3 (no
/// wheel or raw joystick sources) are subsets of the current version: read and write back at the current version.
fn migrate_input_overrides(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let overrides = regia_input::InputOverrides::from_ron(text)?;
    overrides
        .try_to_ron()
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `config/launch_profiles.ron` v1 -> v2: the external-program fields default, and the writer
/// stamps `format_version` 2 (ADR-16404).
fn migrate_launch_profiles(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    regia_asset_pipeline::launch_profiles::migrate_bytes(bytes, from)
}

/// A format with no older versions yet. `current` is the format crate's own constant, never a
/// literal: a bump that forgets to replace [`no_migration`] here then plans old files as
/// `v1 -> v2` and fails `every_format_with_older_versions_has_a_migrator` (ADR-1378).
fn unmigrated(
    name: &'static str,
    suffixes: &'static [&'static str],
    current: u32,
    source: VersionSource,
) -> Format {
    Format {
        name,
        suffixes,
        current,
        source,
        migrate: no_migration,
    }
}

/// The registry name of `.layer.ron`, a layer of a level in a file of its own.
const LAYER_FILE_FORMAT: &str = "layer-file";

/// The registry of every frozen format. A version bump adds a step to the loader and replaces the
/// format's [`no_migration`] with the real migrator here.
fn formats() -> Vec<Format> {
    let mut formats = vec![
        // v2 adds the `lossless_clips` import setting; v1 migrates with it off (ADR-7819). v3 adds the
        // fracture block's `support_box` and `sites`; v2 migrates without them (ADR-10569). v4 adds
        // `lossless_clip_names` and `BvhRetarget.setup`; v3 migrates without the names (ADR-13956,
        // ADR-14068). v5 adds static mesh `attach_points`; v4 migrates without them (ADR-16599).
        Format {
            name: "meta",
            suffixes: &[".meta"],
            current: regia_asset::META_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_meta,
        },
        Format {
            name: "material",
            suffixes: &[".material.ron"],
            current: regia_asset::MATERIAL_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_material,
        },
        Format {
            name: "scene-level",
            suffixes: &[".level.ron"],
            current: regia_scene::format::SCENE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_scene,
        },
        Format {
            name: LAYER_FILE_FORMAT,
            suffixes: &[regia_scene::layer_file::LAYER_FILE_SUFFIX],
            current: regia_scene::format::SCENE_FORMAT_VERSION,
            source: VersionSource::Probe(layer_file_version),
            migrate: migrate_layer_file,
        },
        Format {
            name: "scene-prefab",
            suffixes: &[".prefab.ron"],
            current: regia_scene::format::SCENE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_scene,
        },
        // Runtime UI layouts: v2 adds the menu widgets; v1 → v2 renumbers (ADR-1381). Every later step
        // renumbers too (v8: components, ADR-3147; v9: pictures named by asset path or icon, ADR-3148;
        // v10: game widgets, ADR-2958; v11: text input options and image fit, ADR-9980; v12: lobby
        // widgets, ADR-10499; v13: list selection and named text filters, ADR-14598).
        Format {
            name: "ui",
            suffixes: &[".ui.ron"],
            current: regia_ui::UI_RON_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_ui,
        },
        // The project's UI settings (ADR-2866). v2 adds the optional scale rule (ADR-8252);
        // v1 → v2 rewrites only the version number.
        Format {
            name: "uisettings",
            suffixes: &[".uisettings.ron"],
            current: regia_ui::UI_SETTINGS_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_uisettings,
        },
        // The button-prompt glyph table (ADR-7070, v1 so far).
        unmigrated(
            "glyphs",
            &[".glyphs.ron"],
            regia_ui::INPUT_GLYPHS_VERSION,
            VersionSource::Ron,
        ),
        Format {
            name: "theme",
            suffixes: &[".theme.ron"],
            current: regia_ui::THEME_FORMAT_VERSION,
            source: VersionSource::Probe(read_theme_version),
            migrate: migrate_theme,
        },
        // The localization glossary (`regia_ui::loc_glossary`, v1; ADR-3359).
        unmigrated(
            "glossary",
            &[".locglossary.ron"],
            regia_ui::loc_glossary::GLOSSARY_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        Format {
            name: "vfx",
            suffixes: &[".vfx.ron"],
            current: regia_vfx::VFX_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_vfx,
        },
        // Glass crack manifests (`regia_asset::glasscrack`, v1; ADR-099).
        Format {
            name: "glasscrack",
            suffixes: &[".glasscrack.ron"],
            current: regia_asset::glasscrack::GLASSCRACK_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: no_migration,
        },
        // Loop generator definitions (`regia_audio::loopgen`, v1; ADR-299).
        unmigrated(
            "loopgen",
            &[".loopgen.ron"],
            regia::audio::LOOPGEN_VERSION,
            VersionSource::Ron,
        ),
        // Video sources and playlists (`regia_media::source`, v1; ADR-1670).
        unmigrated(
            "video",
            &[".video.ron"],
            regia_media::source::VIDEO_SOURCE_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "videolist",
            &[".videolist.ron"],
            regia_media::source::VIDEO_LIST_VERSION,
            VersionSource::Ron,
        ),
        // Material graphs (v3: the `Wind` node; v4: the `Noise` node; v5: the `Code` node; v2:
        // switches, functions, vertex offset), their instances (v2: switches) and material
        // functions (v2: the `Wind` node; v3: the `Noise` node; v4: the `Code` node).
        Format {
            name: "matgraph",
            suffixes: &[".matgraph.ron"],
            current: regia_matgraph::MATGRAPH_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_matgraph,
        },
        Format {
            name: "matinst",
            suffixes: &[".matinst.ron"],
            current: regia_matgraph::MATINST_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_matinst,
        },
        Format {
            name: "matfunc",
            suffixes: &[".matfunc.ron"],
            current: regia_matgraph::MATFUNC_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_matfunc,
        },
        Format {
            name: "matparams",
            suffixes: &[".matparams.ron"],
            current: regia_matgraph::MATPARAMS_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: no_migration,
        },
        Format {
            name: "matlayer",
            suffixes: &[".matlayer.ron"],
            current: regia_matgraph::MATLAYER_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: no_migration,
        },
        Format {
            name: "animgraph",
            suffixes: &[".animgraph.ron"],
            current: regia_animation::ANIMGRAPH_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_animgraph,
        },
        // The editor's animation authoring sidecar (regia_animation::authoring); v2 adds the
        // optional per-clip end crop and stretch, v3 adds per-key tangent handles.
        Format {
            name: "animedit",
            suffixes: &[".animedit.ron"],
            current: regia_animation::ANIMEDIT_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_animedit,
        },
        // Spring-bone chains and colliders (v2 adds angle limits, tuning, stretch and root travel).
        Format {
            name: "spring",
            suffixes: &[".spring.ron"],
            current: regia_animation::SPRING_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_spring,
        },
        // Character rig drivers (v2 adds Curve::{pre, post}) and skeleton profiles (v1).
        Format {
            name: "drivers",
            suffixes: &[".drivers.ron"],
            current: regia_animation::DRIVERS_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_drivers,
        },
        unmigrated(
            "skelprofile",
            &[".skelprofile.ron"],
            regia_animation::SKELPROFILE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Cues: v1 has no version field; v2 adds filter fields (ADR-272).
        Format {
            name: "cue",
            suffixes: &[".cue.ron"],
            current: regia::audio::CUE_VERSION,
            source: VersionSource::ImplicitV1,
            migrate: migrate_cue,
        },
        // Music: v1 has no version field; v2 adds stingers and transition rules (ADR-2517).
        Format {
            name: "music",
            suffixes: &[".music.ron"],
            current: regia::audio::MUSIC_VERSION,
            source: VersionSource::ImplicitV1,
            migrate: migrate_music,
        },
        // Audio patches: v2 adds one-shot and granular layers and reflected-field bindings, all
        // optional (ADR-7226).
        Format {
            name: "audiopatch",
            suffixes: &[".audiopatch.ron"],
            current: regia::audio::PATCH_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_patch,
        },
        // Ambience files: v1 is the first version, nothing to migrate yet (ADR-2721).
        unmigrated(
            "ambience",
            &[".ambience.ron"],
            regia::audio::AMBIENCE_VERSION,
            VersionSource::Ron,
        ),
        // Any name ending in `terrain.layers.ron`, any case: what the cook (`discover_terrains`)
        // and the live loader (`SourceKind::TerrainLayers`) accept, so a map's plain
        // `terrain.layers.ron` migrates too (ADR-7978).
        Format {
            name: "terrain-layers",
            suffixes: &["~terrain.layers.ron"],
            current: regia_terrain::layers::TERRAIN_LAYERS_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_terrain_layers,
        },
        // Terrain holes (tunnel mouths, regia_terrain::holes, v2: named holes, ADR-1595).
        Format {
            name: "terrain-holes",
            suffixes: &[".holes.ron"],
            current: regia_terrain::HOLES_FORMAT_VERSION,
            source: VersionSource::Probe(holes_file_version),
            migrate: migrate_holes,
        },
        Format {
            name: "scatter",
            suffixes: &[".scatter.ron"],
            current: regia_terrain::SCATTER_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_scatter,
        },
        // Painted mesh instances (regia_terrain::scatter::painted, v1, ADR-1936).
        unmigrated(
            "scatter-paint",
            &[".scatterpaint.bin"],
            regia_terrain::SCATTER_PAINT_FORMAT_VERSION,
            VersionSource::Binary(regia_terrain::SCATTER_PAINT_MAGIC),
        ),
        // Grass fields (regia_terrain::grass, v1, ADR-1400).
        unmigrated(
            "grass",
            &[".grass.ron"],
            regia_terrain::GRASS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // 2D toolkit (specs/22 § T2.10): tilemaps (what the Tiled importer writes) and atlases.
        // Tilemap v2 added orientations (ADR-2597), v3 scene tiles (ADR-12509), v4 tileset
        // properties; atlas v2 added the filter and the normal images. An older file loads as is,
        // so only the number moves.
        Format {
            name: "tilemap",
            suffixes: &[".tilemap.ron"],
            current: regia::two_d::TILEMAP_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_tilemap,
        },
        Format {
            name: "atlas",
            suffixes: &[".atlas.ron"],
            current: regia::two_d::ATLAS_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_atlas,
        },
        // Auto-tiling rules (specs/86, ADR-1889): v2 added the WangCorner layout (ADR-2597).
        Format {
            name: "autotile",
            suffixes: &[".autotile.ron"],
            current: regia::two_d::AUTOTILE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_autotile,
        },
        // Saved tile patterns (specs/86 § 6, ADR-7853): v1, no migrations yet.
        unmigrated(
            "tilepatterns",
            &[".tilepatterns.ron"],
            regia::two_d::tilepatterns::TILEPATTERNS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Camera paths and shot sequences (`regia_framework::shots`, v3, ADR-8640).
        Format {
            name: "shots",
            suffixes: &[".shots.ron"],
            current: regia::framework::shots::SHOT_SEQUENCE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_shots,
        },
        // The sequencer timeline (`regia_framework::sequencer`, v5, ADR-1507, ADR-1880, ADR-2405, ADR-2862, ADR-2948).
        Format {
            name: "sequence",
            suffixes: &[".seq.ron"],
            current: regia::framework::sequencer::SEQUENCE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_sequence,
        },
        // Save games (`regia_framework::save_game`, v2 adds the entity id table, ADR-3239; v3 adds
        // `next_runtime_id` for stable runtime parent restore, ADR-16582).
        Format {
            name: "save",
            suffixes: &[".save"],
            current: regia::framework::save_game::SAVE_FORMAT_VERSION,
            source: VersionSource::Binary(b"FRTS"),
            migrate: migrate_save,
        },
        // `.fpak` v1 -> v2 adds the per-entry hash; the data area is kept byte for byte (ADR-10539).
        Format {
            name: "pak",
            suffixes: &[".fpak"],
            current: regia_asset::FPAK_VERSION,
            source: VersionSource::Binary(b"FPAK"),
            migrate: migrate_pak,
        },
        // Cooked meshes in the dev cache (`.regia/cooked/<os>/*.fckd`, cooked mesh v2: skin,
        // colour and morph blocks). Other cooked types are skipped.
        Format {
            name: "cooked-mesh",
            suffixes: &[".fckd"],
            current: regia_asset::COOKED_MESH_FORMAT_VERSION,
            source: VersionSource::Probe(regia_asset::cooked_mesh_file_version),
            migrate: migrate_cooked_mesh,
        },
        // Cooked models (the glTF `model` sub-asset, same `.fckd` suffix; the probe skips other
        // cooked types). Version 2 adds the node table (ADR-13214); a v1 model migrates with it
        // empty.
        Format {
            name: "cooked-model",
            suffixes: &[".fckd"],
            current: regia_asset::COOKED_MODEL_VERSION,
            source: VersionSource::Probe(regia_asset::cooked_model_file_version),
            migrate: migrate_cooked_model,
        },
        // GI bake descriptions (`regia_pt::bake_desc`, v2 since ADR-1095 and ADR-1096, v3 lists
        // suns since ADR-7818; v0 has no version field, ADR-279).
        Format {
            name: "bake",
            suffixes: &[".bake.ron"],
            current: regia_pt::bake_desc::BAKE_DESC_FORMAT_VERSION,
            source: VersionSource::Probe(read_bake_version),
            migrate: migrate_bake,
        },
        // Cooked animation clips (same `.fckd` suffix; the probe skips other cooked types).
        // Version 2 adds the per-node morph track binding (ADR-297). Version 3 (ADR-7227) wraps
        // the body: lossless, or joint tracks compressed at cook; v1 and v2 migrate losslessly.
        Format {
            name: "cooked-clip",
            suffixes: &[".fckd"],
            current: regia_animation::clip::CLIP_FORMAT_VERSION,
            source: VersionSource::Probe(regia_animation::cooked::cooked_clip_file_version),
            migrate: migrate_cooked_clip,
        },
        // Cooked terrain indexes (same `.fckd` suffix; the probe skips other cooked types).
        // Version 2 appends the optional exact heights, holes and photoreal material (ADR-8024) and
        // the heightfield's count mapping (ADR-8471), one v2 (ADR-8619); a v1 index migrates with
        // all four empty (decode -> re-encode, cooked header kept), so it loads as before.
        // Version 3 (ADR-8871) appends the source grid's Z spacing and valid-data mask; a v1 or v2
        // index migrates with both empty the same way.
        Format {
            name: "terrain-index",
            suffixes: &[".fckd"],
            current: regia_terrain::stream::TERRAIN_INDEX_FORMAT_VERSION,
            source: VersionSource::Probe(regia_terrain::stream::terrain_index_file_version),
            migrate: migrate_terrain_index,
        },
        // Baked lightmaps (`regia_asset::lightmap`, ADR-860): `FLMP` + u32 version. Version 2
        // (ADR-1556) adds the direction section; v1 migrates by decode → re-encode with the
        // section left empty. Version 5 (ADR-2314) adds the block encodings and the denoise
        // record; v1-v4 migrate the same way, texels unchanged. Version 7 (ADR-3300) adds atlas
        // pages; v1-v6 read as one page and migrate the same way.
        Format {
            name: "lightmap",
            suffixes: &[".flmap"],
            current: regia_asset::lightmap::LIGHTMAP_FORMAT_VERSION,
            source: VersionSource::Binary(&regia_asset::lightmap::LIGHTMAP_MAGIC),
            migrate: migrate_lightmap,
        },
        // Montages and sync groups (regia_animation::montage / sync, v1, ADR-1465).
        Format {
            name: "montage",
            suffixes: &[".montage.ron"],
            current: regia_animation::MONTAGE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_montage,
        },
        unmigrated(
            "sync",
            &[".sync.ron"],
            regia_animation::SYNC_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // State trees (`regia_ai::state_tree`, v2 since spec 38 / ADR-1639): v2 only adds optional fields.
        Format {
            name: "statetree",
            suffixes: &[".statetree.ron"],
            current: regia_ai::state_tree::STATE_TREE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_statetree,
        },
        // Logic graphs (`regia_ai::logic`, spec 102 / ADR-7201): v2 adds the optional typed
        // `entity_vars` and `world_vars` (ADR-8900), so v1 → v2 rewrites the number.
        Format {
            name: "logic",
            suffixes: &[".logic.ron"],
            current: regia_ai::logic::LOGIC_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_logic,
        },
        // Smart object definitions (`regia_ai::smart_object_def`, v1, spec 39 / ADR-1638).
        unmigrated(
            "smartobject",
            &[".smartobject.ron"],
            regia_ai::smart_object_def::SMART_OBJECT_DEF_VERSION,
            VersionSource::Ron,
        ),
        // Utility AI definitions (`regia_ai::utility`, v1, ADR-2565).
        unmigrated(
            "utility",
            &[".utility.ron"],
            regia_ai::utility::UTILITY_AI_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Spatial query assets (`regia_ai::spatial_query`, spec 33 / ADR-1674): v2 only adds the custom
        // generator and test (ADR-2709).
        Format {
            name: "spatialquery",
            suffixes: &[".spatialquery.ron"],
            current: regia_ai::spatial_query::SPATIAL_QUERY_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_spatialquery,
        },
        // Variant montages (regia_animation::montage_variant, v1, spec 34 M4, ADR-1644).
        unmigrated(
            "montage-variant",
            &[".montagevar.ron"],
            regia_animation::MONTAGE_VARIANT_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The skeleton slot table (regia_animation::skeleton_slots, v1, spec 34 M1, ADR-1644).
        unmigrated(
            "slots",
            &[".slots.ron"],
            regia_animation::SLOTS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Procedural graphs, variants and bakes (regia_procgen, v1, ADR-1640).
        unmigrated(
            "pgraph",
            &[".pgraph.ron"],
            regia_procgen::graph::PGRAPH_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "pgvar",
            &[".pgvar.ron"],
            regia_procgen::graph::PGVAR_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Baked procgen outputs: v2 (spec 66, ADR-1875) adds the tier and the cell hash to the
        // cell table; v1 (one untiled cell) migrates by decode -> re-encode.
        Format {
            name: "pgout",
            suffixes: &[".pgout"],
            current: regia_procgen::pgout::PGOUT_VERSION,
            source: VersionSource::Binary(&regia_procgen::pgout::PGOUT_MAGIC),
            migrate: migrate_pgout,
        },
        // Biome definitions (regia_procgen::biome, v1, ADR-1665).
        unmigrated(
            "biome",
            &[".biome.ron"],
            regia_procgen::biome::BIOME_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The render-job file of sequence-driven render-out (regia_agent::render_job, v5, ADR-1616,
        // ADR-1880, ADR-3369, ADR-2757, ADR-17263).
        Format {
            name: "render-job",
            suffixes: &[".render_job.ron"],
            current: regia_agent::render_job::RENDER_JOB_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_render_job,
        },
        // Batch sequence render queues (regia_agent::render_queue, v1, format batch 4, ADR-14896).
        unmigrated(
            "render-queue",
            &[".render_queue.ron"],
            regia_agent::render_queue::RENDER_QUEUE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Spline cut-and-fill corridor profiles (regia_terrain::corridor, v1, format batch 4, ADR-16089).
        unmigrated(
            "corridor",
            &[".corridor.ron"],
            regia_terrain::CORRIDOR_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The look-review shot list of `seeing.capture_plate` (regia_agent::shot_list, v1, ADR-2463).
        unmigrated(
            "shot",
            &[".shot.ron"],
            regia_agent::shot_list::SHOT_LIST_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Cloth and soft-body sources and cooked payloads (regia_physics::cloth::asset, v1,
        // ADR-2083). Cooked files are rebuilt from source, never migrated.
        unmigrated(
            "cloth",
            &[".cloth.ron"],
            regia::physics::cloth::asset::CLOTH_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        Format {
            name: "soft",
            suffixes: &[".soft.ron"],
            current: regia::physics::cloth::asset::SOFT_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_soft,
        },
        unmigrated(
            "cooked-cloth",
            &[".cloth.bin"],
            regia::physics::cloth::asset::COOKED_CLOTH_FORMAT_VERSION,
            VersionSource::Probe(regia::physics::cloth::asset::cooked_cloth_file_version),
        ),
        unmigrated(
            "cooked-soft",
            &[".soft.bin"],
            regia::physics::cloth::asset::COOKED_SOFT_FORMAT_VERSION,
            VersionSource::Probe(regia::physics::cloth::asset::cooked_soft_file_version),
        ),
        // Multi-layer garment sources (`regia_physics::cloth::garment`, ADR-16642).
        unmigrated(
            "garment",
            &[".garment.ron"],
            regia::physics::cloth::garment::GARMENT_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Destruction level 2 chunk assets (`regia_physics::destruction`, ADR-1597; v2 adds the
        // optional structural load and falling sections, ADR-2734).
        Format {
            name: "destructible",
            suffixes: &[".destructible.ron"],
            current: regia::physics::destruction::DESTRUCTIBLE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_destructible,
        },
        // Destruction effects tables (`regia_framework::destruction_fx`, v1, ADR-2734).
        unmigrated(
            "destructionfx",
            &[".destructionfx.ron"],
            regia::framework::destruction_fx::DESTRUCTION_FX_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Pre-fractured chunk sets (`regia_asset_pipeline::fracture`, v2 adds the render meshes,
        // ADR-1967).
        Format {
            name: "fracture",
            suffixes: &[".fracture.ron"],
            current: regia_asset_pipeline::fracture::FRACTURE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_fracture,
        },
        // Vehicle configurations (`regia_physics::vehicle_asset`, v2 adds the drivetrain, anti-roll,
        // aero and aids sections, ADR-2598; v3 the wheels' `tire_model`, ADR-2719; v4 the slip tire's
        // transients, ADR-3276).
        Format {
            name: "vehicle",
            suffixes: &[".vehicle.ron"],
            current: regia::physics::vehicle_asset::VEHICLE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_vehicle,
        },
        // A saved vehicle (v2 adds tire transient state, ADR-4590; v1 defaults it to zero).
        Format {
            name: "vehicle-snapshot",
            suffixes: &[".vehicle-snapshot.ron"],
            current: regia::physics::vehicle_snapshot::VEHICLE_SNAPSHOT_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_vehicle_snapshot,
        },
        // Physics materials (`regia_physics::material`, v1, ADR-2424).
        unmigrated(
            "physmat",
            &[".physmat.ron"],
            regia::physics::material::PHYSMAT_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Cooked convex hull sets in the dev cache (`FCKD`-wrapped `FCHS`, v1, ADR-2301); other
        // cooked types sharing the suffix are skipped by the probe.
        unmigrated(
            "hull-set",
            &[".fckd"],
            regia::physics::hull_set::HULL_SET_FORMAT_VERSION,
            VersionSource::Probe(regia::physics::hull_set::cooked_hull_set_file_version),
        ),
        // Data-driven gameplay cameras (`regia_framework::camera::asset`, v2 adds the `Rail` and
        // `Crane` node kinds, spec 35, ADR-1637, ADR-3231).
        Format {
            name: "camera",
            suffixes: &[".camera.ron"],
            current: regia::framework::camera::asset::CAMERA_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_camera,
        },
        // Voice chat project settings (`regia_audio::voice_chat`, v1, spec 59, ADR-1647).
        unmigrated(
            "voice-chat",
            &["voice_chat.ron"],
            regia::audio::voice_chat::CONFIG_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The project's weather config (`regia_vfx::weather`, v2 adds dust, ash and custom
        // particulates, spec 99, ADR-1847, ADR-16458). v1 rewrites only `format_version`.
        Format {
            name: "weather",
            suffixes: &["weather.ron"],
            current: regia_vfx::weather::WEATHER_CONFIG_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_weather,
        },
        // Curve tables and choosers (`regia_framework::{curve_table, chooser}`, v1, spec 51) and
        // attributes, effects and abilities (`regia_framework::abilities`, v1, spec 53); ADR-1695.
        unmigrated(
            "curves",
            &[".curves.ron"],
            regia::framework::curve_table::CURVE_TABLE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "chooser",
            &[".chooser.ron"],
            regia::framework::chooser::CHOOSER_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "attrs",
            &[".attrs.ron"],
            regia::framework::abilities::ATTRIBUTES_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "effect",
            &[".effect.ron"],
            regia::framework::abilities::EFFECT_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "ability",
            &[".ability.ron"],
            regia::framework::abilities::ABILITY_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Ragdoll profiles (`regia_framework::ragdoll::file`, v2 adds body shapes, spec 93, ADR-1693,
        // ADR-2133 § 6; v3 adds the active-ragdoll block, ADR-2498; v4 the Sole shape and the recovery block, ADR-2963).
        Format {
            name: "ragdoll",
            suffixes: &[".ragdoll.ron"],
            current: regia::framework::ragdoll::file::RAGDOLL_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_ragdoll,
        },
        // Motion-matching database sources (`regia_animation::motion_matching::asset`, v2 adds the
        // optional contact labels and the contact and phase weights, spec 52 § 4, ADR-1831,
        // ADR-2858; v3 adds optional per-clip custom feature channels, ADR-15797).
        Format {
            name: "motiondb",
            suffixes: &[".motiondb.ron"],
            current: regia_animation::motion_matching::MOTIONDB_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_motiondb,
        },
        // Cooked motion databases (same `.fckd` suffix; the probe skips other cooked types). v3
        // adds the optional arc-length and clip-speed arrays (spec 52 § 4, ADR-7817). v4 adds
        // the host distance-clip indices (ADR-13933): v1 and v2 are rewritten with the clip
        // speeds, and a v3 file keeps its arc lengths and gains an empty host list. v5 adds the
        // custom feature channels (ADR-15976); a v4 file has none, so only its version and hash
        // change. Arc lengths for a clip that was not distance matched come with the next cook.
        Format {
            name: "motiondb-cooked",
            suffixes: &[".fckd"],
            current: regia_animation::motion_matching::COOKED_MOTIONDB_VERSION,
            source: VersionSource::Probe(regia_animation::cooked::cooked_motion_database_file_version),
            migrate: migrate_cooked_motion_database,
        },
        // Retarget setups (regia_animation::retarget_setup, ADR-1857; v2 adds the IK goals solved at
        // bake, ADR-8476; v3 the optional solver and foot planting, ADR-16900).
        Format {
            name: "retarget",
            suffixes: &[".retarget.ron"],
            current: regia_animation::RETARGET_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_retarget,
        },
        // Authored off-mesh links (`regia_nav::link_file`, v1, spec 92, ADR-1821).
        unmigrated(
            "navlinks",
            &[".navlinks.ron"],
            regia_nav::NAV_LINKS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Authored crowd lanes (`regia_nav::lanes`, v2 adds lane weights and opposite pairs, ADR-1934,
        // ADR-2133).
        Format {
            name: "navlanes",
            suffixes: &[".navlanes.ron"],
            current: regia_nav::NAV_LANES_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_navlanes,
        },
        // Demo recordings (`regia_framework::demo`, v2 adds input timestamps, ADR-1878) and their
        // binary match-record form (`.frec`, v1, RR-7).
        Format {
            name: "demo",
            suffixes: &[".regiademo"],
            current: regia::framework::demo::DEMO_FORMAT_VERSION,
            source: VersionSource::Probe(demo_file_version),
            migrate: migrate_demo,
        },
        unmigrated(
            "frec",
            &[".frec"],
            regia::framework::input_recording::FREC_FORMAT_VERSION,
            VersionSource::Binary(regia::framework::input_recording::FREC_MAGIC),
        ),
        // A visual-log recording (`.vislog` v1, ADR-10532): a debugging session, nothing rewrites it.
        unmigrated(
            "visual-log",
            &[".vislog"],
            regia::framework::visual_log_file::VISUAL_LOG_FORMAT_VERSION,
            VersionSource::Binary(regia::framework::visual_log_file::VISUAL_LOG_MAGIC),
        ),
        // A network recording (spec 103): its frames belong to its protocol and are never rewritten. Version 2 (SP-43,
        // ADR-10748) may compress chunks; a v1 file is a valid uncompressed v2 file, so the step rewrites only its
        // version word after reading it whole.
        Format {
            name: "netdemo",
            suffixes: &[".netdemo"],
            current: regia_net::recorder::format::NETDEMO_FORMAT_VERSION,
            source: VersionSource::Probe(regia_net::recorder::format::netdemo_file_version),
            migrate: migrate_netdemo,
        },
        // A demo that spans level changes (`.netdemoset.ron` v1, spec 103 § 15.2, ADR-10868, format batch 3): the
        // first version. A v1 file is parsed and checked and left byte for byte; any other version is refused
        // (`no migrator from netdemoset.ron vN`). The `.netdemo` recordings it lists are the row above's.
        Format {
            name: regia_net::recorder::demo_set::NETDEMO_SET_FORMAT,
            suffixes: &[regia_net::recorder::demo_set::NETDEMO_SET_SUFFIX],
            current: regia_net::recorder::demo_set::NETDEMO_SET_FORMAT_VERSION,
            source: VersionSource::CheckedRon(check_netdemo_set),
            migrate: migrate_netdemo_set,
        },
        // A client capture (spec 120 § 15.5, ADR-8221): it belongs to its protocol, so nothing
        // rewrites it.
        unmigrated(
            "netcapture",
            &[".netcapture"],
            regia_net::capture::CAPTURE_FORMAT_VERSION,
            VersionSource::Probe(regia_net::capture::netcapture_file_version),
        ),
        // Authored collision proxies of a glTF (the `collision` sub-asset, same `.fckd` suffix;
        // the probe skips other cooked types; v1, ADR-2341).
        unmigrated(
            "collision-set",
            &[".fckd"],
            regia_asset::COLLISION_SET_FORMAT_VERSION,
            VersionSource::Probe(regia_asset::collision_set_file_version),
        ),
        // The instanced nodes of a glTF (the `prefab/instances` sub-asset, same `.fckd` suffix; the
        // probe skips other cooked types; v1, ADR-3016).
        unmigrated(
            "prefab-instances",
            &[".fckd"],
            regia_asset::PREFAB_INSTANCES_FORMAT_VERSION,
            VersionSource::Probe(regia_asset::prefab_instances_file_version),
        ),
        // The read-only prefab of an imported model (the `prefab/model` sub-asset, same `.fckd`
        // suffix; the probe skips other cooked types; v1, ADR-12509 (5)).
        unmigrated(
            "model-prefab",
            &[".fckd"],
            regia_asset::MODEL_PREFAB_FORMAT_VERSION,
            VersionSource::Probe(regia_asset::model_prefab_file_version),
        ),
        // The format-registry sweep (ADR-2316). The lobby keys and the cooked nav cell are not files
        // (lobby platform data, bytes inside a cell blob), so they have no entry here.
        Format {
            name: "net-settings",
            suffixes: &["/net.ron"],
            current: regia_net::settings::NET_SETTINGS_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_net_settings,
        },
        // v1 → v2 adds the optional `rate_tiers` (ADR-8031) and `extrapolation_gate_m` (off when
        // absent, ADR-8522): the step rewrites the version number.
        Format {
            name: "netprofile",
            suffixes: &[".netprofile.ron"],
            current: regia_net::profile::NET_PROFILE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_net_profile,
        },
        // `server.toml` v2 adds the optional `[persistence]` section (ADR-3354): the step rewrites
        // the version line and keeps every other byte.
        Format {
            name: "server-toml",
            suffixes: &["/server.toml"],
            current: regia_net::server_host::config::SERVER_TOML_FORMAT_VERSION,
            source: VersionSource::Probe(server_toml_version),
            migrate: migrate_server_toml,
        },
        Format {
            name: "playlist-ron",
            suffixes: &[".playlist.ron"],
            current: regia_net::formats::PLAYLIST_RON_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_playlist_ron,
        },
        // v1 → v2: a bare IPv6 entry becomes `addr/128`, its v1 exact-address meaning (ADR-4936).
        Format {
            name: "bans",
            suffixes: &["/bans.ron"],
            current: regia_net::session::bans::BAN_LIST_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_bans,
        },
        unmigrated(
            "net-manifest",
            &["/net-manifest.ron"],
            regia_net::session::manifest::NET_MANIFEST_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "server-key",
            &["/server.key"],
            regia_net::crypto::SERVER_KEY_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "siminput",
            &[".siminput.ron"],
            regia_net::session::hub::SIM_RECORDING_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The lockstep desync bundle (spec 120 § 7.6, ADR-8455): a diagnostic file, version 1.
        unmigrated(
            "desync",
            &[".desync.ron"],
            regia_net::desync::DESYNC_BUNDLE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The lockstep match replay (ADR-8513): a recording belongs to its game build, so nothing
        // rewrites it; v1.
        unmigrated(
            "lsreplay",
            &[".lsreplay"],
            regia_net::lockstep::replay::LSREPLAY_VERSION,
            VersionSource::Probe(regia_net::lockstep::replay::lsreplay_file_version),
        ),
        unmigrated(
            "xr-config",
            &["/xr.ron"],
            regia_xr::XR_CONFIG_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "xr-actions",
            &[".xr.ron"],
            regia_xr::input::MANIFEST_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "xrsim",
            &[".xrsim.ron"],
            regia_xr::sim::SIM_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "engine-release",
            &["/regia-engine.release.ron"],
            regia_project_upgrade::distribution::RELEASE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        Format {
            name: "session",
            suffixes: &[".session.ron"],
            current: regia_project_upgrade::session::SESSION_FILE_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_session,
        },
        Format {
            name: "validation",
            suffixes: &["/validation.ron"],
            current: regia_asset_pipeline::validation_rules::VALIDATION_FILE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_validation,
        },
        Format {
            name: "launch-profiles",
            suffixes: &["/launch_profiles.ron"],
            current: regia_asset_pipeline::launch_profiles::FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_launch_profiles,
        },
        unmigrated(
            "import-rules",
            &["/import_rules.ron"],
            regia_asset_pipeline::import_rules::IMPORT_RULES_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Video motion capture (ADR-17670). v1 is the first version of all three: listed and left in place.
        unmigrated(
            "mocap-keypoints",
            &[".keypoints.json"],
            regia_asset_pipeline::video_mocap::keypoints_json::KEYPOINT_VERSION,
            VersionSource::Probe(mocap_keypoints_version),
        ),
        unmigrated(
            "mocap-weights",
            &[".mocapweights.ron"],
            regia_asset_pipeline::video_mocap::weights::WEIGHTS_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "mocap-lifter",
            &[".mocaplift"],
            regia_asset_pipeline::video_mocap::lift_net::LIFT_NET_VERSION,
            VersionSource::Binary(&regia_asset_pipeline::video_mocap::lift_net::MAGIC),
        ),
        unmigrated(
            "assetpkg",
            &["/.regia_assetpkg.ron"],
            regia_asset_pipeline::asset_package::ASSET_PACKAGE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // UI animation libraries: v2 adds the optional frame `events` (ADR-8900); v1 → v2 rewrites
        // (or, for a file without the field, writes) the number.
        Format {
            name: "uianim",
            suffixes: &[".uianim.ron"],
            current: regia_ui::anim_timeline::UIANIM_FORMAT_VERSION,
            source: VersionSource::ImplicitV1,
            migrate: migrate_uianim,
        },
        // The asset id manifest (ADR-8460; v1 so far).
        unmigrated(
            "asset-ids",
            &[".assetids.ron"],
            regia_asset::asset_ids::ASSET_IDS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Opaque blob descriptors (`regia_asset::opaque_blob`, v1; ADR-13213).
        unmigrated(
            "opaque-blob",
            &[".blob.ron"],
            regia_asset::opaque_blob::OPAQUE_BLOB_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Hair groom assets (`.groom.ron` v1, format batch 4; ADR-15803).
        Format {
            name: regia_asset::groom::GROOM_FORMAT,
            suffixes: &[regia_asset::groom::GROOM_SUFFIX],
            current: regia_asset::groom::GROOM_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_groom_ron,
        },
        Format {
            name: "data-asset",
            suffixes: &[".data.ron"],
            current: regia_asset::data_asset::DATA_ASSET_FORMAT_VERSION,
            source: VersionSource::Probe(data_asset_version),
            migrate: migrate_data_asset,
        },
        Format {
            name: "data-table",
            suffixes: &[".table.ron"],
            current: regia_asset::data_table::DATA_TABLE_FORMAT_VERSION,
            source: VersionSource::Probe(data_table_version),
            migrate: migrate_data_table,
        },
        unmigrated(
            "asset-tags",
            &["/asset_tags.ron"],
            regia_asset::registry::TAG_RULES_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The asset path redirect table, `assets/.redirects.ron` (ADR-14445; v1 so far).
        unmigrated(
            "asset-redirects",
            &["/.redirects.ron"],
            regia_asset::redirects::REDIRECTS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The media catalog, `config/media_catalog.ron` (ADR-16868; v1 so far).
        unmigrated(
            "media-catalog",
            &["/media_catalog.ron"],
            regia_asset::media_catalog::MEDIA_CATALOG_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Content Browser collections and favorites (ADR-7759; v2 adds nested, colored
        // collections, ADR-14936).
        Format {
            name: "asset-collections",
            suffixes: &["/asset_collections.ron"],
            current: regia_asset::asset_collections::ASSET_COLLECTIONS_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_asset_collections,
        },
        // Named import presets per importer (ADR-7904; v1 so far).
        unmigrated(
            "import-presets",
            &["/import_presets.ron"],
            regia_asset::import_presets::IMPORT_PRESETS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        unmigrated(
            "asset-registry",
            &["/asset_registry.bin", ".registry.bin"],
            regia_asset::registry::REGISTRY_FORMAT_VERSION,
            VersionSource::Probe(asset_registry_version),
        ),
        Format {
            name: "input-overrides",
            suffixes: &["/input_overrides.ron"],
            current: regia_input::OVERRIDES_VERSION,
            source: VersionSource::ImplicitV1,
            migrate: migrate_input_overrides,
        },
        unmigrated(
            "permutations",
            &["/permutations.json"],
            regia_render::permutation_policy::PERMUTATION_MANIFEST_FORMAT_VERSION,
            VersionSource::Probe(permutations_version),
        ),
        unmigrated(
            "convc",
            &[".convc"],
            regia::framework::conversation::cooked::CONVC_VERSION,
            VersionSource::Probe(postcard_version),
        ),
        Format {
            name: "bt",
            suffixes: &[".bt.ron"],
            current: regia_ai::tree::BT_FORMAT_VERSION,
            source: VersionSource::ImplicitV1,
            migrate: migrate_bt,
        },
        unmigrated(
            "terrain-weights",
            &[".weights.bin"],
            regia_terrain::LAYER_WEIGHTS_FORMAT_VERSION,
            VersionSource::Probe(postcard_version),
        ),
        // Prefab variants (regia_scene::prefab_variant, v2, ADR-2323, ADR-12507): a file without
        // `format_version` reads as v0; v0 and v1 files (no override `via`) are re-saved at v2.
        Format {
            name: "prefab-variant",
            suffixes: &[regia_scene::prefab_variant::PREFAB_VARIANT_SUFFIX],
            current: regia_scene::prefab_variant::PREFAB_VARIANT_FORMAT_VERSION,
            source: VersionSource::Probe(read_prefab_variant_version),
            migrate: migrate_prefab_variant,
        },
        // Profile captures (regia_telemetry::profile_capture, v2 since ADR-7325): a file without
        // `format_version` reads as v0; v0 and v1 files are re-written at v2 with no timeline.
        Format {
            name: "profile-capture",
            suffixes: &[regia_telemetry::profile_capture::PROFILE_CAPTURE_SUFFIX],
            current: regia_telemetry::profile_capture::PROFILE_CAPTURE_FORMAT_VERSION,
            source: VersionSource::Probe(read_profile_capture_version),
            migrate: migrate_profile_capture,
        },
        // Cooked world indexes of streamed levels (`.fckd`, regia_world::format, v2 since ADR-2483:
        // the baked HLOD proxy atlases). The probe skips other cooked types.
        Format {
            name: "world-index",
            suffixes: &[".fckd"],
            current: regia_world::format::WORLD_INDEX_FORMAT_VERSION,
            source: VersionSource::Probe(read_world_index_version),
            migrate: migrate_world_index,
        },
        // Cooked IES photometric profiles in the dev cache (`FCKD`-wrapped `FIES`, v1, ADR-2592); other
        // cooked types sharing the suffix are skipped by the probe.
        unmigrated(
            "ies-profile",
            &[".fckd"],
            regia_asset::ies::IES_PROFILE_FORMAT_VERSION,
            VersionSource::Probe(regia_asset::ies::cooked_ies_profile_file_version),
        ),
        // Baked particle-liquid runs (regia_fluid::cache, v1, ADR-2441); binary, the probe skips other bytes.
        unmigrated(
            "fluidcache",
            &[".fluidcache"],
            regia_fluid::cache::FLUIDCACHE_FORMAT_VERSION,
            VersionSource::Probe(regia_fluid::cache::fluidcache_file_version),
        ),
        // The client's trust-on-first-use store (ADR-2416): machine-local, v1, no migrator yet.
        unmigrated(
            "known-hosts",
            &["/known_hosts.ron"],
            regia_net::known_hosts::KNOWN_HOSTS_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Painted grass density (`<map>.grassdensity.bin`, postcard, version first; ADR-2411).
        unmigrated(
            "grass-density",
            &[".grassdensity.bin"],
            regia_terrain::GRASS_DENSITY_FORMAT_VERSION,
            VersionSource::Probe(postcard_version),
        ),
        // Non-destructive terrain edit layers (`<map>.terrain.editlayers`, postcard, version first;
        // ADR-7825, v2 since ADR-8381): v1 migrates with empty weights and no procgen target.
        Format {
            name: "terrain-editlayers",
            suffixes: &[".terrain.editlayers"],
            current: regia_terrain::EDIT_LAYERS_FORMAT_VERSION,
            source: VersionSource::Probe(postcard_version),
            migrate: migrate_edit_layers,
        },
        // Carve ownership of water bodies (`<map>.terrain.watercarves`, postcard, version first; ADR-16677).
        unmigrated(
            "terrain-watercarves",
            &[".terrain.watercarves"],
            regia_terrain::WATER_CARVES_FORMAT_VERSION,
            VersionSource::Probe(postcard_version),
        ),
        // The deterministic navmesh (`<map>.detnav`, `NVM2` + u32 version; a partner game's cooked mesh copied
        // whole, ADR-8174): enters at v2, no older version, no migrator.
        unmigrated(
            regia_nav::det::navmesh::NAVMESH_FORMAT,
            &[regia_nav::det::navmesh::NAVMESH_SUFFIX],
            regia_nav::det::navmesh::NAVMESH_VERSION,
            VersionSource::Binary(&regia_nav::det::navmesh::NAVMESH_MAGIC),
        ),
        // Mesh layers and world geometry source (`<map>.meshlayers.ron`, spec 121 § 9.1, ADR-8112) and the
        // passage description a `Passages` layer names (`<map>.passages.ron`, same format family and
        // version): v1 -> v2 -> v3 rewrites the version number. v2 adds optional `render_only` and `cover`
        // (ADR-10408), v3 optional `voxel_volumes` and `voxel_seam_mm` (ADR-16872); a passages file keeps
        // its shape and its layout version.
        Format {
            name: "terrain-mesh-layers",
            suffixes: &[".meshlayers.ron", ".passages.ron"],
            current: regia_world_geom::meshlayers::MESH_LAYERS_FORMAT_VERSION,
            source: VersionSource::Probe(meshlayers_version),
            migrate: migrate_terrain_mesh_layers,
        },
        // The cooked `<map>.meshlayers` (magic `RGML`, postcard, spec 121 § 9.2, ADR-8112): derived data; the
        // probe skips other bytes. v1 (v0.6.0) -> v2 (format batch 2): the canonical section's counts become
        // fixed width behind a hashed head (ADR-8816; the value and `content_hash` are unchanged) and the
        // chunk section migrates with every layer's `collider` false (ADR-8872); `regia cook` writes the real
        // flag when the document sets it. Version 3 (ADR-10407) appends the packed support pages; a version 2
        // file's canonical `content_hash` becomes that version 3 hash.
        Format {
            name: "terrain-mesh-layers-cooked",
            suffixes: &[".meshlayers"],
            current: regia_world_geom::cooked::COOKED_FORMAT_VERSION,
            source: VersionSource::Probe(regia_world_geom::cooked::cooked_file_version),
            migrate: migrate_meshlayers_cooked,
        },
        // The provenance policy (`config/provenance.ron`, v1, ADR-2428).
        unmigrated(
            "provenance-policy",
            &["/provenance.ron"],
            regia_asset_pipeline::provenance_policy::PROVENANCE_POLICY_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Generator declarations (`generators/<name>.toml`, v1, ADR-2412): a `.toml` with a top-level
        // `[generator]` table; every other TOML file probes as not this format.
        unmigrated(
            "generator",
            &[".toml"],
            regia_asset_pipeline::generators::GENERATOR_FORMAT_VERSION,
            VersionSource::Probe(regia_asset_pipeline::generators::generator_file_version),
        ),
        // Product viewer contracts (`jewelry.<name>/<major>` JSON, ADR-2480, ADR-2535): any `.json` file
        // whose `schema` names the interface; every other JSON file probes as not this format.
        unmigrated(
            regia_configurator::Interface::PartKit.format_name(),
            &[".json"],
            regia_configurator::CONTRACT_MAJOR,
            VersionSource::Probe(jewelry_part_kit_version),
        ),
        unmigrated(
            regia_configurator::Interface::MaterialLibrary.format_name(),
            &[".json"],
            regia_configurator::CONTRACT_MAJOR,
            VersionSource::Probe(jewelry_material_library_version),
        ),
        Format {
            name: regia_configurator::Interface::Build.format_name(),
            suffixes: &[".json"],
            current: regia_configurator::BUILD_FORMAT_VERSION,
            source: VersionSource::Probe(jewelry_build_version),
            migrate: migrate_jewelry_build_file,
        },
        unmigrated(
            regia_configurator::Interface::ProductPackage.format_name(),
            &[".json"],
            regia_configurator::CONTRACT_MAJOR,
            VersionSource::Probe(jewelry_product_package_version),
        ),
        // The product viewer's baked environment (ADR-2539): a baked output, baked again from its
        // source image on a layout change.
        unmigrated(
            "viewer-env",
            &[".renv"],
            regia_viewer::ENV_FORMAT_VERSION,
            VersionSource::Binary(b"RENV"),
        ),
        // Product viewer packages (`manifest.json` of `regia.viewer_package/1` and `mesh.rvm`;
        // v1 -> v2 adds sparse morph targets, ADR-11567). Other JSON files are skipped by the probe.
        Format {
            name: "viewer-package",
            suffixes: &[".json", ".rvm"],
            current: regia_viewer_pack::FORMAT_VERSION,
            source: VersionSource::Probe(regia_viewer_pack::probe_version),
            migrate: migrate_viewer_package,
        },
        // Finished-match records (`<root>/<utc-date>/<match_id>.json`, audit gap GR-10.4); other JSON
        // files are skipped by the probe. v1 is the first version: the migrator is a stub that a
        // version bump fills in.
        Format {
            name: "match-result",
            suffixes: &[".json"],
            current: regia_framework::match_results::MATCH_RESULT_FORMAT_VERSION,
            source: VersionSource::Probe(regia_framework::match_results::probe_version),
            migrate: regia_framework::match_results::migrate_match_result,
        },
        // Take records beside live-captured videos (ADR-16647). v1 is the first version: the
        // migrator is a stub that a version bump fills in.
        Format {
            name: "take-record",
            suffixes: &[regia_media::take_record::TAKE_RECORD_SUFFIX],
            current: regia_media::take_record::TAKE_RECORD_VERSION,
            source: VersionSource::Probe(regia_media::take_record::probe_version),
            migrate: regia_media::take_record::migrate_take_record,
        },
        // Functional-test reports (JSON). Other `.json` files probe as not this format. v1 → v2 adds
        // optional per-test `notes` (ADR-7980); the loader stamps the version.
        Format {
            name: "test-report",
            suffixes: &[".json"],
            current: regia_framework::functional::report::TEST_REPORT_FORMAT_VERSION,
            source: VersionSource::Probe(probe_test_report),
            migrate: migrate_test_report,
        },
        // Cooked voxel far proxies in the dev cache (`FCKD`-wrapped `FVOX`, ADR-2445); other cooked
        // types sharing the suffix are skipped by the probe. v2 (ADR-2655) adds the sub-voxel
        // boxes: a v1 file is rewritten with every box full and its cube-diagonal error (it looks
        // the same); `regia cook` gives it tight boxes. v3 (ADR-3108) adds the sampled box errors
        // and v4 (ADR-3227) the per-level coverage estimate: older files are rewritten without
        // them, and a recook measures them.
        Format {
            name: "voxel-far",
            suffixes: &[".fckd"],
            current: regia::render::visbuffer::VOXEL_FAR_FORMAT_VERSION,
            source: VersionSource::Probe(regia::render::visbuffer::cooked_voxel_far_file_version),
            migrate: migrate_voxel_far,
        },
        // Voxel fields (`.voxfield`, v1, ADR-16833): frozen content. The probe reads the whole file, so a corrupt
        // one is reported and never planned.
        unmigrated(
            regia_voxel_core::VOXFIELD_FORMAT,
            &[".voxfield"],
            regia_voxel_core::VOXFIELD_VERSION,
            VersionSource::Probe(read_voxfield_version),
        ),
        // Cooked canopy crowns of a scatter node (`FCKD`-wrapped `RCRN`, v1, ADR-16649); the probe skips
        // other cooked types.
        unmigrated(
            "canopy-crowns",
            &[".fckd"],
            regia::render::canopy_crowns::CANOPY_CROWNS_FORMAT_VERSION,
            VersionSource::Probe(regia::render::canopy_crowns::cooked_canopy_crowns_file_version),
        ),
        // Channel-pack recipes (`.texpack.ron`, v1, ADR-3090).
        unmigrated(
            "texpack",
            &[".texpack.ron"],
            regia_asset_pipeline::texture_pack::TEXPACK_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Entity kind declarations (`.kind.ron`, v1, spec 101 § 2.3, ADR-2488).
        unmigrated(
            "kind",
            &[".kind.ron"],
            regia_scene::kind::file::KIND_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Baked GI volumes (`regia_asset::baked_gi`, `FGIV` + u32 version). Version 4 (ADR-2618)
        // adds the split section, version 5 (ADR-3237) its cropped bricks; v1-v4 migrate by decode →
        // re-encode (v1-v3 no split, v4 parts no crop, every section byte for byte).
        Format {
            name: "baked-gi",
            suffixes: &[".fgiv"],
            current: regia_asset::baked_gi::BAKED_GI_VERSION,
            source: VersionSource::Binary(&regia_asset::baked_gi::BAKED_GI_MAGIC),
            migrate: migrate_baked_gi,
        },
        // Trailer configurations (`regia_physics::vehicle_trailer_asset`, v2, ADR-3281; v1 migrates).
        Format {
            name: "trailer",
            suffixes: &[".trailer.ron"],
            current: regia::physics::vehicle_trailer_asset::TRAILER_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_trailer,
        },
        // Fixed-wing aircraft (`regia_physics::aero::asset`, v2, ADR-3374, ADR-16843, ADR-16987; v1 migrates).
        Format {
            name: "aircraft",
            suffixes: &[".aircraft.ron"],
            current: regia::physics::aero::asset::AIRCRAFT_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_aircraft,
        },
        // Local reflection capture bakes (`.fcap`, `RFCP` magic then the version; v1, ADR-2860).
        unmigrated(
            "fcap",
            &[".fcap"],
            regia_asset::local_capture_bake::FCAP_FORMAT_VERSION,
            VersionSource::Binary(&regia_asset::local_capture_bake::FCAP_MAGIC),
        ),
        // The project's bus tree `config/audio.ron` (`audio-buses`, ADR-8105 (g), ADR-8354): v0 is the
        // versionless shape; v1 adds the version, snapshots and bypass. The probe claims an `audio.ron`
        // only when it parses as a bus layout, so another file of that name is left alone.
        Format {
            name: "audio-buses",
            suffixes: &["/audio.ron"],
            current: regia::audio::AUDIO_BUSES_FORMAT_VERSION,
            source: VersionSource::Probe(read_audio_buses_version),
            migrate: migrate_audio_buses,
        },
        // Vehicle sound definitions (`regia_audio::vehicle_audio`, ADR-3271, v2 ADR-17355).
        Format {
            name: "vehicle-audio",
            suffixes: &[".vehicleaudio.ron"],
            current: regia::audio::VEHICLE_AUDIO_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_vehicle_audio,
        },
        // Bake checkpoints (`regia_asset::bake_checkpoint`, v1, ADR-3095): transient files beside a
        // bake's output, never migrated (a bake of another version starts over); binary, the probe
        // skips other bytes.
        unmigrated(
            "bake-checkpoint",
            &[".bakeck"],
            regia_asset::bake_checkpoint::BAKE_CHECKPOINT_FORMAT_VERSION,
            VersionSource::Probe(regia_asset::bake_checkpoint::bake_checkpoint_file_version),
        ),
        // Cooked HLOD voxel tables of streamed levels with scatter (`.fckd`, regia_world::hlod_voxels,
        // v2, ADR-3253, ADR-16415); the probe skips other cooked types. v1 gains the shape byte
        // (Boxes).
        Format {
            name: "hlod-voxels",
            suffixes: &[".fckd"],
            current: regia_world::hlod_voxels::HLOD_VOXELS_FORMAT_VERSION,
            source: VersionSource::Probe(read_hlod_voxels_version),
            migrate: migrate_hlod_voxels,
        },
        // Contact-sound banks (`regia_audio::impacts`, v1, ADR-3270).
        unmigrated(
            "impactbank",
            &[".impactbank.ron"],
            regia::audio::impacts::IMPACT_BANK_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Projected-decal prefabs (`regia_vfx::decal_format`): v2 adds `metallic` and `shading` for
        // forward decals (ADR-3255); v3 adds optional custom textures (ADR-8121).
        Format {
            name: "decal",
            suffixes: &[".decal.ron"],
            current: regia_vfx::decal_format::DECAL_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_decal,
        },
        // The cell index of `regia bake-lightmaps --cells` (`regia_pt::lightmap::cells`, v1, ADR-3318): a
        // bake cache beside the cell lightmaps, never migrated (an index of another version re-bakes every
        // cell); the probe skips a `cells.json` that is not an index.
        unmigrated(
            "lightmap-cells",
            &["cells.json"],
            regia_pt::lightmap::cells::CELL_BAKE_INDEX_VERSION,
            VersionSource::Probe(regia_pt::lightmap::cells::cell_bake_index_file_version),
        ),
        // Indoor cells and portals (`regia_render::viscells`, v1, spec 25 § 7.7, ADR-7586): the first
        // version, so nothing migrates yet; a newer file is refused by the loader.
        unmigrated(
            "viscells",
            &[".viscells.ron"],
            regia_render::viscells::VISCELLS_FORMAT_VERSION,
            VersionSource::Probe(viscells_file_version),
        ),
        // Level variants (`regia_scene::level_variant`, v2, ADR-7823, ADR-12507): a file without
        // `format_version` reads as v0; v0 and v1 files (no override `via`) are re-saved at v2.
        Format {
            name: "level-variant",
            suffixes: &[regia_scene::level_variant::LEVEL_VARIANT_SUFFIX],
            current: regia_scene::level_variant::LEVEL_VARIANT_FORMAT_VERSION,
            source: VersionSource::Probe(read_prefab_variant_version),
            migrate: migrate_level_variant,
        },
        // Formation slot lists (`.formation.ron` v1, ADR-8358). Nothing older to migrate.
        unmigrated(
            "ai-formation",
            &[".formation.ron"],
            regia_ai::FORMATION_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // GOAP definitions (`.goap.ron` v1, gap BA-1). Nothing older to migrate; a newer file is refused
        // by the loader.
        unmigrated(
            "ai-goap",
            &[regia_ai::goap_asset::GOAP_SUFFIX],
            regia_ai::goap_asset::GOAP_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // The project's DSP graph (`config/audio_graph.ron`, `dsp-graph` v1, spec 130 § 4, ADR-10313). The
        // first version, so nothing migrates; a newer file plans as newer and the loader refuses it.
        unmigrated(
            regia::audio::dsp_graph::DSP_GRAPH_FORMAT,
            &["/audio_graph.ron"],
            regia::audio::dsp_graph::DSP_GRAPH_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Key tracks (`.track.ron`, `regia_project_upgrade::key_track`, v1, ADR-8403): the first version, so
        // nothing migrates yet. A newer file is refused by the loader.
        unmigrated(
            "key-track",
            &[".track.ron"],
            regia_project_upgrade::key_track::KEY_TRACK_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Browser game package manifest (`regia-web-package.json`, `regia.web_package/1`, spec 141
        // § 2.2, ADR-11454): written by `regia package --target web` into its output, the first
        // version, so nothing migrates. A newer manifest is refused by `parse_manifest`.
        unmigrated(
            "web-package",
            &["/regia-web-package.json"],
            1,
            VersionSource::Probe(web_package_manifest_version),
        ),
        // Scene index of a web page pack (`regia-web-scene.json`, `regia.web_scene/1`, ADR-17446): the
        // first version, so nothing migrates. `WebPageScene::parse` refuses a newer file.
        unmigrated(
            regia_asset::web::WEB_SCENE_FORMAT,
            &["/regia-web-scene.json"],
            regia_asset::web::WEB_SCENE_FORMAT_VERSION,
            VersionSource::Probe(regia_asset::web::web_scene_version),
        ),
        // Per-class delivery contract (`.contract.ron`, v1, ADR-8401): the first version, so nothing
        // migrates. A newer file is refused by the loader.
        unmigrated(
            "delivery-contract",
            &[regia_asset::delivery_contract::DELIVERY_CONTRACT_SUFFIX],
            regia_asset::delivery_contract::DELIVERY_CONTRACT_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Project source-lint policy (`config/source_lint.ron`, v2, ADR-8248 and ADR-13212). A
        // missing file is the engine default; v1 lacks only the optional `input_limits` overlay
        // and migrates by its version number.
        Format {
            name: "source-lint",
            suffixes: &["/source_lint.ron"],
            current: regia_asset_pipeline::source_lint::SOURCE_LINT_POLICY_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_source_lint,
        },
        // Release chunks (`release-chunks.json`, v1, ADR-8404). The whole file name is owned.
        // v1 re-encodes; a newer file is refused and the error names the version.
        Format {
            name: "release-chunks",
            suffixes: &["/release-chunks.json"],
            current: regia_release_chunks::FORMAT_VERSION,
            source: VersionSource::Probe(release_chunks_version),
            migrate: migrate_release_chunks,
        },
        // Named hover hulls (`.hoverhull.ron`, ADR-8512). v1 is the only version.
        unmigrated(
            "hoverhull",
            &[".hoverhull.ron"],
            regia::framework::det_hover::HOVERHULL_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Two-wheel bikes (`regia_physics::vehicle_bike::asset`, v1, ADR-8630). v1 is the only version.
        unmigrated(
            "bike",
            &[".bike.ron"],
            regia::physics::vehicle_bike::asset::BIKE_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Deterministic utility catalogues (`.detutility.ron` v1, gap AI-7): the first version, so
        // nothing migrates; registered so v2 can. A newer file is refused by the loader.
        unmigrated(
            regia_ai::det::DET_UTILITY_FORMAT,
            &[regia_ai::det::DET_UTILITY_SUFFIX],
            regia_ai::det::DET_UTILITY_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Terrain source descriptors (ADR-8639, ADR-16594): the count-raster layout
        // (`heightfield.raster.json`, ADR-8542, v2 adds `missing_data` defaulting to `"refuse"`)
        // and a heightfield in several files (`heightfield.tiles.json`, ADR-8595, v1). The overview
        // descriptor is registered below (ADR-10404), at the version the writer already stamps.
        Format {
            name: "terrain-raster-descriptor",
            suffixes: &[".raster.json"],
            current: regia_terrain::source::RASTER_DESCRIPTOR_VERSION,
            source: VersionSource::Probe(terrain_raster_descriptor_version),
            migrate: migrate_terrain_raster_descriptor,
        },
        unmigrated(
            "terrain-source-tiles",
            &[".tiles.json"],
            regia_terrain::source::TILE_SET_VERSION,
            VersionSource::Probe(terrain_source_tiles_version),
        ),
        // Rule sets (`.rules.ron`, a match mode as data, ADR-8694). v2 adds the optional `pause:`
        // policy patch (spec 124 § 18, ADR-10374): a v1 file is rewritten by its version number
        // only, a current v2 file stays as it is, and any newer version is refused.
        Format {
            name: "rules-ron",
            suffixes: &[".rules.ron"],
            current: regia::framework::rules::ruleset::RULES_RON_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_rules_ron,
        },
        // Lobby hub config (`hub.toml`). v1 -> v2 appends the relay with it off (ADR-10397); v2 -> v3
        // adds two optional `[limits]` keys (ADR-10900, ADR-11115): the step rewrites the parsed
        // version value and keeps every other byte. `regia-relay.toml` has the same schema; the relay
        // binary ignores `relay.enabled`, so the v1 step does not turn it off.
        Format {
            name: "hub-toml",
            suffixes: &["/hub.toml", "/regia-relay.toml"],
            current: regia_net::lobby::hub::HUB_TOML_FORMAT_VERSION,
            source: VersionSource::Probe(hub_toml_version),
            migrate: migrate_hub_toml,
        },
        // Release manifest signature sidecars (`manifest-<platform>.json.sig`, v1, ADR-8687,
        // registered by ADR-8846). v1 is the first version: listed, left in place.
        unmigrated(
            regia_release_chunks::RELEASE_SIGNATURE_FORMAT_NAME,
            &[regia_release_chunks::RELEASE_SIGNATURE_SUFFIX],
            regia_release_chunks::RELEASE_SIGNATURE_FORMAT,
            VersionSource::Probe(release_signature_version),
        ),
        // Release evidence (`release-evidence.json`, v1, ADR-16774): the first version, listed and left in place.
        unmigrated(
            regia_release_chunks::RELEASE_EVIDENCE_FORMAT_NAME,
            &["/release-evidence.json"],
            regia_release_chunks::RELEASE_EVIDENCE_FORMAT,
            VersionSource::Probe(release_evidence_version),
        ),
        // Gait settings (`.gait.ron` v1, gap G7): the first version, so nothing migrates yet and a v1
        // file passes through; a newer file is refused by the loader (`gait_version`).
        unmigrated(
            regia_animation::gait_asset::GAIT_FORMAT,
            &[regia_animation::gait_asset::GAIT_SUFFIX],
            regia_animation::gait_asset::GAIT_FORMAT_VERSION,
            VersionSource::Ron,
        ),
        // Kit manifest (`kit.json`, v2, ADR-10404). No `format_version` key reads as v1.
        Format {
            name: regia_core::kit_manifest::KIT_MANIFEST_FORMAT_NAME,
            suffixes: &["/kit.json"],
            current: regia_core::kit_manifest::KIT_MANIFEST_FORMAT_VERSION,
            source: VersionSource::Probe(kit_manifest_version),
            migrate: upgrade_kit_manifest,
        },
        // Terrain overview (`<name>.overview.json`, v2, ADR-10404). Registered at the descriptor
        // version the writer already stamps, not a new version 1.
        Format {
            name: regia_terrain::overview_artifact::TERRAIN_OVERVIEW_FORMAT_NAME,
            suffixes: &[".overview.json"],
            current: regia_terrain::overview_artifact::OVERVIEW_DESCRIPTOR_VERSION,
            source: VersionSource::Probe(overview_descriptor_version),
            migrate: upgrade_overview_descriptor,
        },
        // `luamod.ron` v2 adds the optional `parallel_tick` (ADR-16075); v1 → v2 rewrites only the
        // version number.
        Format {
            name: "luamod",
            suffixes: &["/luamod.ron"],
            current: regia_script_lua::LUAMOD_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_luamod,
        },
        // `luastate` v2 adds mount ownership (KI-GP-036, ADR-10405). A save section is the usual
        // home; a file ending in `.luastate` is the same blob.
        Format {
            name: "luastate",
            suffixes: &[".luastate"],
            current: regia_script_lua::LUASTATE_FORMAT_VERSION,
            source: VersionSource::Probe(luastate_file_version),
            migrate: migrate_luastate,
        },
        // Sight-table file (`.sight.ron`, KI-GP-019, ADR-10405). Version 0 (or no version) stamps
        // to v1. A missing key is version 0, not a skip (ADR-10473): `VersionSource::Ron` errors
        // when the field is absent and `plan_with` would drop the file.
        Format {
            name: "fog-sight",
            suffixes: &[regia_agent::fog_sight::FOG_SIGHT_SUFFIX],
            current: regia_agent::fog_sight::FOG_SIGHT_FORMAT_VERSION,
            source: VersionSource::Probe(read_fog_sight_version),
            migrate: migrate_fog_sight,
        },
        // Rig Graph documents (`.riggraph.ron` v1, spec 104, format batch 3): the first version.
        // A v1 file is parsed and validated and left byte for byte; any other version is refused
        // (`no migrator from riggraph.ron vN`). The editor-only `.riggraph.layout.ron` sidecar
        // ends in `.layout.ron`, so this suffix never claims it.
        Format {
            name: regia_animation::rig_graph::RIGGRAPH_FORMAT,
            suffixes: &[regia_animation::rig_graph::RIGGRAPH_SUFFIX],
            current: regia_animation::rig_graph::RIGGRAPH_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_riggraph,
        },
        // Modeling documents (`.model.ron`, `modeling-document` v1, spec 127, ADR-10789, format batch 3): the
        // first version. A v1 file must load (`ModelingDocumentFile::from_ron`) and is left byte for byte; any
        // other version is refused (`no migrator from model.ron vN`).
        Format {
            name: regia_asset_pipeline::modeling_document::MODELING_DOCUMENT_FORMAT,
            suffixes: &[regia_asset_pipeline::modeling_document::MODELING_DOCUMENT_SUFFIX],
            current: regia_asset_pipeline::modeling_document::MODELING_DOCUMENT_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_modeling_document,
        },
        // Foliage dynamics (spec 141 § 11.2, ADR-10974, format batch 4): the `.plantdyn.ron` source and the
        // cooked `.plantdyn.bin`, both v1, the first version. A v1 file must load and is left byte for byte;
        // any other version is refused (`no migrator from plantdyn.ron vN` / `plantdyn.bin vN`).
        Format {
            name: regia::render::foliage_dynamics::PLANTDYN_RON_FORMAT,
            suffixes: &[regia::render::foliage_dynamics::PLANTDYN_RON_SUFFIX],
            current: regia::render::foliage_dynamics::PLANTDYN_RON_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_plantdyn_ron,
        },
        Format {
            name: regia::render::foliage_dynamics::PLANTDYN_BIN_FORMAT,
            suffixes: &[regia::render::foliage_dynamics::PLANTDYN_BIN_SUFFIX],
            current: regia::render::foliage_dynamics::PLANTDYN_BIN_FORMAT_VERSION,
            source: VersionSource::Probe(regia::render::foliage_dynamics::plantdyn_bin_file_version),
            migrate: migrate_plantdyn_bin,
        },
        unmigrated(
            "notify-map",
            &[".notifymap.ron"],
            regia::framework::notify_bindings::NOTIFY_MAP_VERSION,
            VersionSource::Ron,
        ),
        // The project's foliage dynamics settings (`config/foliage.ron`, `foliage-config` v1, spec 141 § 11.2,
        // ADR-10994, format batch 4): the first version. A missing file is the defaults; a v1 file must load and
        // is left byte for byte; any other version is refused (`no migrator from foliage.ron vN`).
        Format {
            name: regia::render::foliage_dynamics::FOLIAGE_CONFIG_FORMAT,
            suffixes: &["/foliage.ron"],
            current: regia::render::foliage_dynamics::FOLIAGE_CONFIG_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_foliage_config,
        },
        Format {
            name: "terrain-layer-rules",
            suffixes: &[".layerrules.ron"],
            current: regia_terrain::rules::LAYER_RULES_FORMAT_VERSION,
            source: VersionSource::CheckedRon(|bytes, _| {
                let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
                regia_terrain::rules::TerrainRuleSet::from_ron(text)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }),
            migrate: no_migration,
        },
        // Content manifest v1 → v2 (ADR-14077): `sequence` defaults to 0. The suffix is the whole
        // file name, so `content-manifest.adopted.ron` is not claimed.
        Format {
            name: "content-manifest",
            suffixes: &["/content-manifest.ron"],
            current: regia_asset::content::CONTENT_MANIFEST_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_content_manifest,
        },
        // Crowd agents (spec 146, ADR-15606, ADR-16641, format batch 4): the first version of each. A v1 file must
        // load and is left byte for byte; any other version is refused.
        Format {
            name: regia_ai::crowd_brain::CROWD_BRAIN_FORMAT,
            suffixes: &[regia_ai::crowd_brain::CROWD_BRAIN_SUFFIX],
            current: regia_ai::crowd_brain::CROWD_BRAIN_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_crowd_brain,
        },
        Format {
            name: regia_animation::crowd_motion::CROWD_MOTION_FORMAT,
            suffixes: &[regia_animation::crowd_motion::CROWD_MOTION_SUFFIX],
            current: regia_animation::crowd_motion::CROWD_MOTION_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_crowd_motion,
        },
        Format {
            name: regia_framework::crowd_placement::CROWD_PLACE_FORMAT,
            suffixes: &[regia_framework::crowd_placement::CROWD_PLACE_SUFFIX],
            current: regia_framework::crowd_placement::CROWD_PLACE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_crowd_place,
        },
        Format {
            name: regia_animation::crowd_archetype::CROWD_ARCHETYPE_FORMAT,
            suffixes: &[regia_animation::crowd_archetype::CROWD_ARCHETYPE_SUFFIX],
            current: regia_animation::crowd_archetype::CROWD_ARCHETYPE_FORMAT_VERSION,
            source: VersionSource::Ron,
            migrate: migrate_crowd_archetype,
        },
        Format {
            name: regia_asset::crowd_bake::CROWD_BAKE_FORMAT,
            suffixes: &[regia_asset::crowd_bake::CROWD_BAKE_SUFFIX],
            current: regia_asset::crowd_bake::CROWD_BAKE_FORMAT_VERSION,
            source: VersionSource::Binary(&regia_asset::crowd_bake::CROWD_BAKE_MAGIC),
            migrate: migrate_crowd_bake,
        },
        // Socket tile sets (`.wfctiles.ron`, ADR-15572). A missing `format_version` is version 0.
        Format {
            name: regia_procgen::wfc_tileset::WFC_TILESET_FORMAT,
            suffixes: &[regia_procgen::wfc_tileset::WFC_TILESET_SUFFIX],
            current: regia_procgen::wfc_tileset::WFC_TILESET_FORMAT_VERSION,
            source: VersionSource::Probe(regia_procgen::wfc_tileset::wfc_tileset_file_version),
            migrate: regia_procgen::wfc_tileset::migrate_wfc_tileset,
        },
    ];
    // The editor's own files (ADR-7902): their types live in the desktop-only `regia_editor`, so the
    // registry reads the descriptors of `regia_core::editor_formats`. A user-config file is never
    // under a project, so only the project-local ones (`.regia/editor_layout.ron`,
    // `.regia/editor_profile.ron`, `.regia/editor_view.ron`, `.regia/viewport_snap.ron`) and
    // files a project ships on purpose are ever found.
    formats.extend(regia_core::editor_formats::EDITOR_FORMATS.iter().map(|f| {
        // Session logs are JSONL, not RON. A header probe keeps a foreign file in that directory
        // from being reported as a damaged RON document.
        let source = if f.name == "collab-session-log" {
            VersionSource::Probe(session_log_version)
        } else {
            VersionSource::Ron
        };
        Format {
            name: f.name,
            suffixes: f.files,
            current: f.version,
            source,
            migrate: editor_migrator(f.name),
        }
    }));
    formats.push(unmigrated(
        regia_physics::ragdoll_v2::RAGDOLL_V2_FORMAT,
        &[".ragdoll_v2.ron"],
        regia_physics::ragdoll_v2::RAGDOLL_V2_FORMAT_VERSION,
        VersionSource::Ron,
    ));
    // Live dial overlay (`.tune.ron`), ADR-16389. v1 is the first version.
    formats.push(unmigrated(
        regia_tune::TUNE_FORMAT,
        &[".tune.ron"],
        regia_tune::TUNE_FORMAT_VERSION,
        VersionSource::Ron,
    ));
    formats.push(Format {
        name: "geometry-graph",
        suffixes: &[".geonodes.json"],
        current: regia_gen::geometry_graph::FORMAT_VERSION,
        source: VersionSource::Probe(geometry_graph_version),
        migrate: migrate_geometry_graph,
    });
    formats.push(Format {
        name: "gaussian-splat",
        suffixes: &[".gsplat"],
        current: regia_asset::gaussian_splats::SPLAT_FORMAT_VERSION,
        source: VersionSource::Probe(splat_version),
        migrate: migrate_gaussian_splat,
    });
    // Cooked web virtual-geometry pack (`.vgpack`, `webvg-pack`, magic `VGPK`, v1; ADR-15788,
    // spec 147 § 3.4). v1 is verified and left byte-identical; version 0 and version >= 2 are
    // refused (`webvg_pack_unsupported_version`, `webvg_pack_newer_version`).
    formats.push(Format {
        name: regia::render::visbuffer::WEBVG_PACK_FORMAT_NAME,
        suffixes: &[".vgpack"],
        current: regia::render::visbuffer::WEBVG_PACK_FORMAT_VERSION,
        source: VersionSource::CheckedBinary(check_webvg_pack),
        migrate: no_migration,
    });
    formats
}

/// Validates a `.vgpack` file for `regia upgrade-project` (`docs/specs/147-web-virtual-geometry.md`
/// § 3.4): v1 passes without rewriting; version 0 and version >= 2 fail with the spec error codes.
fn check_webvg_pack(bytes: &[u8]) -> Result<u32, String> {
    regia::render::visbuffer::decode_webvg_pack(bytes)
        .map(|pack| pack.header.version)
        .map_err(|e| e.to_string())
}

/// `config/foliage.ron` (spec 141 § 11.2, ADR-10994): v1 is the only version. A v1 file must load
/// (`FoliageConfig::from_ron_str`) and is returned byte for byte; any other version is
/// `no migrator from foliage.ron vN`.
fn migrate_foliage_config(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::render::foliage_dynamics::config::check_foliage_config(text, from)?;
    Ok(bytes.to_vec())
}

/// `.plantdyn.ron` (spec 141 § 11.2, ADR-10974): v1 is the only version. A v1 file must load
/// (`PlantDynSource::from_ron_str`) and is returned byte for byte; any other version is
/// `no migrator from plantdyn.ron vN`.
fn migrate_plantdyn_ron(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::render::foliage_dynamics::check_plantdyn_ron(text, from)?;
    Ok(bytes.to_vec())
}

/// `.groom.ron` (`docs/formats/groom.md`, ADR-15803): v1 is the baseline version. A v1 file must
/// parse and validate (`GroomAsset::from_ron`) and is left byte for byte; any other version is
/// refused with `no migrator from groom.ron vN`.
fn migrate_groom_ron(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_asset::groom::check_groom_ron(text, from)?;
    Ok(bytes.to_vec())
}

/// `.plantdyn.bin` (spec 141 § 11.2, ADR-10974): v1 is the only version. A v1 file must load
/// (`PlantDynamics::from_bytes`) and is returned byte for byte; any other version is
/// `no migrator from plantdyn.bin vN` (a cooked file is re-cooked, never migrated).
fn migrate_plantdyn_bin(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia::render::foliage_dynamics::{PLANTDYN_BIN_FORMAT_VERSION, PlantDynamics};
    if from != PLANTDYN_BIN_FORMAT_VERSION {
        return Err(format!("no migrator from plantdyn.bin v{from}"));
    }
    PlantDynamics::from_bytes(bytes).map_err(|e| format!("{}: {e}", e.code()))?;
    Ok(bytes.to_vec())
}

/// `.crowdbrain.ron` (spec 146, ADR-15606): v1 is the only version. A v1 file must load and is returned byte for byte; any
/// other version is `no migrator from crowd-brain vN`.
fn migrate_crowd_brain(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia_ai::crowd_brain::{CROWD_BRAIN_FORMAT_VERSION, CrowdBrainDef};
    if from != CROWD_BRAIN_FORMAT_VERSION {
        return Err(format!("no migrator from crowd-brain v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    CrowdBrainDef::from_ron(text).map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

/// `.motiontree.ron` (spec 146, ADR-15606): v1 is the only version. A v1 file must load and is returned byte for byte; any
/// other version is `no migrator from crowd-motion-tree vN`.
fn migrate_crowd_motion(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia_animation::crowd_motion::{CROWD_MOTION_FORMAT_VERSION, CrowdMotionTreeDef};
    if from != CROWD_MOTION_FORMAT_VERSION {
        return Err(format!("no migrator from crowd-motion-tree v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    CrowdMotionTreeDef::from_ron(text).map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

/// `.crowdplace.ron` (spec 146, ADR-15606): v1 is the only version. A v1 file must load and is returned byte for byte; any
/// other version is `no migrator from crowd-place vN`.
fn migrate_crowd_place(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia_framework::crowd_placement::{CROWD_PLACE_FORMAT_VERSION, CrowdPlacementDef};
    if from != CROWD_PLACE_FORMAT_VERSION {
        return Err(format!("no migrator from crowd-place v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    CrowdPlacementDef::from_ron(text).map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

/// `.crowdarchetype.ron` (spec 146, ADR-15606): v1 is the only version. A v1 file must load and is returned byte for byte; any
/// other version is `no migrator from crowd-archetype vN`.
fn migrate_crowd_archetype(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia_animation::crowd_archetype::{CROWD_ARCHETYPE_FORMAT_VERSION, CrowdArchetypeDef};
    if from != CROWD_ARCHETYPE_FORMAT_VERSION {
        return Err(format!("no migrator from crowd-archetype v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    CrowdArchetypeDef::from_ron(text).map_err(|e| e.to_string())?;
    Ok(bytes.to_vec())
}

/// `.crowdbake.bin` (spec 146, ADR-15606): v1 is the only version. A v1 file must load and is returned byte for
/// byte; any other version is `no migrator from crowd-bake vN` (a cooked file is cooked again, never migrated).
fn migrate_crowd_bake(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia_asset::crowd_bake::{CROWD_BAKE_FORMAT_VERSION, CrowdBake};
    if from != CROWD_BAKE_FORMAT_VERSION {
        return Err(format!("no migrator from crowd-bake v{from}"));
    }
    CrowdBake::from_bytes(bytes).map_err(|e| format!("{}: {e}", e.code()))?;
    Ok(bytes.to_vec())
}

/// `.riggraph.ron` (spec 104 § 4): v1 is the only version. A v1 file must load (parse and the
/// skeleton-free validation of `RigGraphDocument::from_ron_str`) and is returned byte for byte;
/// any other version is `no migrator from riggraph.ron vN`.
fn migrate_riggraph(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_animation::rig_graph::check_riggraph_ron(text, from)?;
    Ok(bytes.to_vec())
}

/// `.model.ron` (spec 127, ADR-10789, ADR-14893): v1 migrates to canonical v2 RON (adding empty
/// `extra_uvs` and `uv_seams`); v2 validates and is returned byte for byte; any other version is
/// `no migrator from model.ron vN`.
fn migrate_modeling_document(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    use regia_asset_pipeline::modeling_document::{
        MODELING_DOCUMENT_FORMAT_VERSION, migrate_modeling_document_ron,
    };
    if from != 1 && from != MODELING_DOCUMENT_FORMAT_VERSION {
        return Err(format!("no migrator from model.ron v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let migrated = migrate_modeling_document_ron(text).map_err(|e| e.to_string())?;
    Ok(migrated.into_bytes())
}

/// `release-chunks.json` (ADR-8404). `Ok(None)` is unused: a file of this name that is not the
/// format is `manifest_invalid`, which the sweep reports.
fn release_chunks_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_release_chunks::peek_version(bytes)
        .map(Some)
        .map_err(|err| err.message)
}

/// Re-encodes a release-chunk manifest at the current version. A newer file's error names the version.
fn migrate_release_chunks(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_release_chunks::migrate_json(bytes).map_err(|err| format!("{} ({})", err.message, err.code))
}

/// `.levelvariant.ron` v0 and v1 to v2 (ADR-7823, ADR-12507): load (the loader migrates), then
/// re-save.
fn migrate_level_variant(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let file = regia_scene::level_variant::LevelVariantFile::from_ron_str(text).map_err(|e| e.to_string())?;
    let out = file.to_ron_string().map_err(|e| e.to_string())?;
    Ok(out.into_bytes())
}

/// `regia upgrade-project` probes for the product viewer contracts (ADR-2480, ADR-2535): the major of
/// a `.json` file whose `schema` is `jewelry.<name>/<major>`, `None` for any other file.
macro_rules! jewelry_probes {
    ($($fn_name:ident => $interface:ident),* $(,)?) => {
        $(
            fn $fn_name(bytes: &[u8]) -> Result<Option<u32>, String> {
                regia_configurator::Interface::$interface.probe_file_version(bytes)
            }
        )*
    };
}

jewelry_probes! {
    jewelry_part_kit_version => PartKit,
    jewelry_material_library_version => MaterialLibrary,
    jewelry_build_version => Build,
    jewelry_product_package_version => ProductPackage,
}

/// `jewelry.build` v1 → v2 (ADR-10521): schema id and the v1 cart spelling.
fn migrate_jewelry_build_file(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_configurator::migrate_jewelry_build(bytes)
}

/// The version of a cooked HLOD voxel table (`Ok(None)` for another cooked type, ADR-3253).
fn read_hlod_voxels_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_world::hlod_voxels::hlod_voxels_file_version(bytes).map_err(|e| e.to_string())
}

/// The version of a `.voxfield` file whose every byte checks out. A newer version is a version, not an error, so
/// the plan can say which engine wrote the file.
fn read_voxfield_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    use regia_voxel_core::{VoxelField, VoxfieldError};
    match VoxelField::decode(bytes) {
        // The decoder accepts versions 1..=VOXFIELD_VERSION, stored after the 4-byte magic.
        Ok(_) => Ok(bytes
            .get(4..)
            .and_then(|rest| rest.first_chunk().copied())
            .map(u32::from_le_bytes)),
        Err(VoxfieldError::NewerVersion(version)) => Ok(Some(version)),
        Err(err) => Err(format!("{}: {err}", err.code())),
    }
}

/// Cooked HLOD voxel table v1 → v2: every node is Boxes (ADR-16415). The cooked header is kept.
fn migrate_hlod_voxels(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_world::hlod_voxels::migrate_hlod_voxels_file(bytes)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "not an older hlod voxel table".to_string())
}

/// `.decal.ron`: v1/v2 → v3 moves the version (new fields have defaults), so
/// upgrading is the loader's text migration, which keeps comments and formatting (ADR-3255).
fn migrate_decal(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let migrated = regia_vfx::decal_format::migrate_decal_ron(text).map_err(|e| e.to_string())?;
    regia_vfx::decal_format::DecalPrefab::from_ron(&migrated).map_err(|e| e.to_string())?;
    Ok(migrated.into_bytes())
}

/// The version of a cooked world index (`Ok(None)` for another cooked type).
fn read_world_index_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    regia_world::format::world_index_file_version(bytes).map_err(|e| e.to_string())
}

/// Cooked world index v1 → v2: every HLOD proxy without an atlas and the atlas setting off
/// (ADR-2483); the cooked header kept.
fn migrate_world_index(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_world::format::migrate_world_index_file(bytes)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "not an older world index".to_string())
}

/// `.fgiv` baked GI volumes: v1-v3 gain an absent split section (one unsplit volume, ADR-2618) and
/// v4 parts' bricks the v5 crop fields (no crop, ADR-3237); brick flags, the emitter list and the
/// sections are kept.
fn migrate_baked_gi(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_asset::baked_gi_split::migrate_baked_gi_file(bytes)
}

/// `.ragdoll.ron` v1 → v2 only adds `shape: Capsule` to every bone (ADR-2133 § 6), v2 → v3 only bumps the
/// version (no `active` block: zero gains, ADR-2498), and so does v3 → v4 (no `recovery` block, ADR-2963): load (v1 bones
/// are capsules) → save.
fn migrate_ragdoll(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::framework::ragdoll::file::migrate_ragdoll(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// Cooked motion databases (`.fckd` with a `regia_animation::MotionDatabase` payload): v1 and v2
/// load without the optional arrays, so upgrading is decode → re-encode at v3 with the clip
/// speeds added and the cooked header kept (ADR-7817).
fn migrate_cooked_motion_database(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    regia_animation::cooked::migrate_cooked_motion_database_file(bytes)
}

/// `.motiondb.ron` v1 → v2 adds optional contact settings and weights (ADR-2858), and v2 → v3
/// adds optional per-clip `custom_features` (ADR-15797); upgrading is load → re-save.
fn migrate_motiondb(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_animation::motion_matching::asset::migrate_motiondb(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.retarget.ron` v1 → v2 adds the `ik_goals` list, empty, so the setup bakes what it baked before
/// (ADR-8476); v2 → v3 changes the number only, for the optional `solver` and `foot_plant`.
fn migrate_retarget(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia_animation::migrate_retarget(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

/// `.regiademo`: the version sits in the nested header, so the generic RON reader cannot see it.
fn demo_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    regia::framework::demo::demo_file_version(text)
}

/// `.regiademo` v1 → v2 only adds the (empty) timestamps: load (which migrates) → save.
fn migrate_demo(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    let demo = regia::framework::demo::DemoRecording::from_ron(text).map_err(|e| e.to_string())?;
    demo.to_ron().map(String::into_bytes).map_err(|e| e.to_string())
}

/// One file found by the scan, with its on-disk version.
struct FilePlan {
    /// Project-relative path.
    path: PathBuf,
    /// Format the file belongs to.
    format: &'static str,
    /// Version read from the file.
    found: u32,
    /// The current version of the format.
    current: u32,
}

impl FilePlan {
    /// True when the file must be migrated (`found < current`).
    fn needs_migration(&self) -> bool {
        self.found < self.current
    }

    fn status(&self) -> String {
        if self.found < self.current {
            format!("v{} -> v{}", self.found, self.current)
        } else if self.found > self.current {
            format!(
                "v{} (newer than engine v{}; cannot downgrade)",
                self.found, self.current
            )
        } else {
            "up to date".to_string()
        }
    }
}

/// Reads the version of `path` using `format`; `Ok(None)` when a [`VersionSource::Probe`] says
/// the file is not of this format.
fn read_version(format: &Format, bytes: &[u8]) -> Result<Option<u32>, String> {
    match &format.source {
        VersionSource::Ron | VersionSource::CheckedRon(_) => read_ron_version(bytes).map(Some),
        VersionSource::Binary(magic) => read_binary_version(bytes, magic).map(Some),
        VersionSource::CheckedBinary(check) => check(bytes).map(Some),
        VersionSource::ImplicitV1 => read_implicit_v1(bytes).map(Some),
        VersionSource::Probe(probe) => probe(bytes),
    }
}

/// Exclusive per-project lock file held while `regia upgrade-project --write` (or the editor
/// project upgrade) runs (ADR-16585). Skipped by project walks and source backups.
const UPGRADE_LOCK_FILE: &str = ".regia-upgrade.lock";

/// Error code emitted when a second concurrent `regia upgrade-project --write` run is refused.
const UPGRADE_IN_PROGRESS_CODE: &str = "upgrade_in_progress";

/// Canonical project roots currently holding an active `--write` lock in this process.
/// Pairing this set with an OS file lock (`std::fs::File::try_lock`) guarantees mutual exclusion
/// across both OS processes and concurrent threads within one process on every platform.
static ACTIVE_UPGRADE_LOCKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
    std::sync::OnceLock::new();

fn active_upgrade_locks() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    ACTIVE_UPGRADE_LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

#[derive(Debug)]
enum UpgradeLockError {
    /// Another `--write` run (thread or process) currently owns the project lock.
    InProgress,
    /// Unrelated filesystem error creating or locking the lock file.
    Io(std::io::Error),
}

/// Removes `root` from [`ACTIVE_UPGRADE_LOCKS`] if OS lock acquisition fails partway through.
struct ProcessSlotGuard(Option<PathBuf>);

impl Drop for ProcessSlotGuard {
    fn drop(&mut self) {
        if let Some(root) = self.0.take() {
            let mut set = active_upgrade_locks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            set.remove(&root);
        }
    }
}

/// Exclusive per-project write lock for `regia upgrade-project --write` (ADR-16585).
///
/// Released automatically on drop (normal completion, refusal, or rollback) and by the OS kernel
/// if the holding process crashes.
struct UpgradeWriteLock {
    root: PathBuf,
    lock_path: PathBuf,
    file: Option<std::fs::File>,
}

impl UpgradeWriteLock {
    /// Attempts to take the exclusive write lock for `project` without blocking.
    fn try_acquire(project: &Path) -> Result<Self, UpgradeLockError> {
        let root = project.canonicalize().unwrap_or_else(|_| project.to_path_buf());
        {
            let mut set = active_upgrade_locks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !set.insert(root.clone()) {
                return Err(UpgradeLockError::InProgress);
            }
        }
        let mut slot = ProcessSlotGuard(Some(root.clone()));
        let lock_path = root.join(UPGRADE_LOCK_FILE);
        if lock_path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err(UpgradeLockError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is a symbolic link", lock_path.display()),
            )));
        }
        let file = acquire_os_lock(&lock_path)?;
        let root = slot.0.take().unwrap_or(root);
        Ok(Self {
            root,
            lock_path,
            file,
        })
    }

    /// Whether another thread or process currently holds the write lock for `project`.
    fn is_held(project: &Path) -> bool {
        let root = project.canonicalize().unwrap_or_else(|_| project.to_path_buf());
        {
            let set = active_upgrade_locks()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if set.contains(&root) {
                return true;
            }
        }
        let lock_path = root.join(UPGRADE_LOCK_FILE);
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            return false;
        };
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }
}

impl Drop for UpgradeWriteLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // Unlink while the flock is still held; contenders verifying `(dev, ino)` after
            // `try_lock` see the unlink and retry on a fresh inode, eliminating the POSIX
            // unlink-while-locked race.
            let _ = std::fs::remove_file(&self.lock_path);
            drop(self.file.take());
        }
        #[cfg(not(unix))]
        {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.lock_path);
        }
        let mut set = active_upgrade_locks()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.remove(&self.root);
    }
}

fn write_lock_owner(file: &mut std::fs::File) {
    use std::io::{Seek as _, Write as _};
    let _ = file.set_len(0);
    let _ = file.seek(std::io::SeekFrom::Start(0));
    let _ = writeln!(file, "pid={}", std::process::id());
    let _ = file.flush();
}

#[cfg(unix)]
fn acquire_os_lock(lock_path: &Path) -> Result<Option<std::fs::File>, UpgradeLockError> {
    use std::os::unix::fs::MetadataExt as _;
    for _ in 0..8 {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(UpgradeLockError::Io)?;
        match file.try_lock() {
            Ok(()) => {
                let fd_meta = file.metadata().map_err(UpgradeLockError::Io)?;
                let path_meta = match std::fs::metadata(lock_path) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(UpgradeLockError::Io(err)),
                };
                if fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino() {
                    write_lock_owner(&mut file);
                    return Ok(Some(file));
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(UpgradeLockError::InProgress),
            Err(std::fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Unsupported => {
                tracing::debug!(
                    target: "regia_project_upgrade",
                    path = %lock_path.display(),
                    %err,
                    "OS file locking unsupported here; using in-process lock only"
                );
                return Ok(None);
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(UpgradeLockError::Io(err)),
        }
    }
    Err(UpgradeLockError::InProgress)
}

#[cfg(windows)]
fn acquire_os_lock(lock_path: &Path) -> Result<Option<std::fs::File>, UpgradeLockError> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2), omitting FILE_SHARE_DELETE (4) so an exiting
    // holder's cleanup `remove_file` cannot delete a newly opened handle.
    const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    for attempt in 0..4 {
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(SHARE_READ_WRITE)
            .open(lock_path);
        let mut file = match opened {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 3 => {
                continue;
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(UpgradeLockError::InProgress);
            }
            Err(err) => return Err(UpgradeLockError::Io(err)),
        };
        match file.try_lock() {
            Ok(()) => {
                write_lock_owner(&mut file);
                return Ok(Some(file));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(UpgradeLockError::InProgress),
            Err(std::fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Unsupported => {
                return Ok(None);
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(UpgradeLockError::Io(err)),
        }
    }
    Err(UpgradeLockError::InProgress)
}

#[cfg(not(any(unix, windows)))]
fn acquire_os_lock(lock_path: &Path) -> Result<Option<std::fs::File>, UpgradeLockError> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(UpgradeLockError::Io)?;
    match file.try_lock() {
        Ok(()) => {
            write_lock_owner(&mut file);
            Ok(Some(file))
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(UpgradeLockError::InProgress),
        Err(std::fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Unsupported => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(UpgradeLockError::Io(err)),
    }
}

/// True when the walker should descend into `entry`. Skips VCS metadata, cargo output, engine
/// trees (a vendored release or checkout holds the engine's own test fixtures, never project
/// content; spec 94 § 4.1) and the regenerable package output trees: `regia package` stages
/// real frozen-format content under `build/` and ships the bundle from `dist/<platform>/`
/// (`commands/package.rs`), but both are regenerated by the next package run, so migrating them
/// in place would rewrite shipped bytes and drop `.bak` files into the bundle. The deliberate
/// `.regia/cooked` descent (cooked-cache migration) is untouched. A staged copy an interrupted
/// `--write` left (`.<name>.<pid>.stage`, ADR-8861) and the active upgrade lock file (ADR-16585)
/// are never project content either.
fn walkable(entry: &walkdir::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    !name.starts_with(".git")
        && name != "target"
        && name != UPGRADE_LOCK_FILE
        && !is_stage_dir(entry)
        && (entry.depth() == 0 || !entry.file_type().is_dir() || !matches!(name.as_ref(), "build" | "dist"))
        && (entry.depth() == 0 || !entry.file_type().is_dir() || !distribution::is_engine_tree(entry.path()))
}

/// Finds every frozen-format file under `project` and records its version.
fn plan_with(project: &Path, formats: &[Format]) -> anyhow::Result<Vec<FilePlan>> {
    let mut files = Vec::new();
    let walker = walkdir::WalkDir::new(project).into_iter().filter_entry(walkable);
    for entry in walker {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(project)
            .unwrap_or(entry.path())
            .to_string_lossy();
        let candidates: Vec<&Format> = formats
            .iter()
            .filter(|f| f.suffixes.iter().any(|s| owns_name(s, &relative)))
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let bytes = std::fs::read(entry.path())?;
        // Formats can share a suffix (`.fckd`): the first whose probe recognizes the file owns it.
        let mut owner = None;
        for format in candidates {
            match read_version(format, &bytes) {
                Ok(None) => {}
                other => {
                    owner = Some((format, other));
                    break;
                }
            }
        }
        let Some((format, version)) = owner else {
            continue;
        };
        match version {
            Ok(None) => {}
            Ok(Some(found)) => files.push(FilePlan {
                path: entry
                    .path()
                    .strip_prefix(project)
                    .unwrap_or_else(|_| entry.path())
                    .to_path_buf(),
                format: format.name,
                found,
                current: format.current,
            }),
            Err(err) => {
                if matches!(
                    format.source,
                    VersionSource::CheckedRon(_) | VersionSource::CheckedBinary(_)
                ) {
                    anyhow::bail!(
                        "{} ({}): {err}; nothing written",
                        entry.path().display(),
                        format.name
                    );
                }
                tracing::warn!(target: "regia_cli", path = %entry.path().display(), "{err}: skipped");
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Adds a plan entry per scene file (`scene-level`, `scene-prefab` entries that are not newer than
/// the engine) and embedded component format (`post-volume`, `physical-camera`) the file holds
/// (`super::upgrade_components`, ADR-2323). The entries follow the file's own entry, so `--write`
/// migrates the file first and then its components.
fn plan_embedded(project: &Path, files: &mut Vec<FilePlan>) {
    let scenes: Vec<PathBuf> = files
        .iter()
        .filter(|f| {
            matches!(f.format, "scene-level" | "scene-prefab" | LAYER_FILE_FORMAT) && f.found <= f.current
        })
        .map(|f| f.path.clone())
        .collect();
    for rel in scenes {
        let path = project.join(&rel);
        let found = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| {
            if is_level_part(&path) {
                super::upgrade_components::LevelPart::read(&path, &bytes).map(|part| part.embedded_versions())
            } else {
                super::upgrade_components::embedded_versions(&bytes)
            }
        });
        match found {
            Ok(found) => {
                for (format, found, current) in found {
                    files.push(FilePlan {
                        path: rel.clone(),
                        format,
                        found,
                        current,
                    });
                }
            }
            Err(err) => {
                tracing::warn!(target: "regia_cli", path = %path.display(), "embedded components: {err}: skipped");
            }
        }
    }
    // Stable: a file's own entry stays ahead of its components.
    files.sort_by(|a, b| a.path.cmp(&b.path));
}

/// Adds a plan row for each embedded component format found in a level directory (spec 83
/// § 3.3), keyed by the directory's path. A directory newer than the engine is skipped (it is
/// reported as newer and never touched); one that does not read is logged and skipped.
fn plan_embedded_dirs(project: &Path, dirs: &[LevelDirPlan], files: &mut Vec<FilePlan>) {
    for dir in dirs
        .iter()
        .filter(|d| d.scene_newest <= regia_scene::format::SCENE_FORMAT_VERSION)
    {
        let root = project.join(&dir.path);
        match super::upgrade_components::level_dir_embedded_versions(&root) {
            Ok(found) => {
                for (format, found, current) in found {
                    files.push(FilePlan {
                        path: dir.path.clone(),
                        format,
                        found,
                        current,
                    });
                }
            }
            Err(err) => {
                tracing::warn!(target: "regia_cli", path = %root.display(), "embedded components: {err}: skipped");
            }
        }
    }
}

/// Run the command: dry run (default) or in-place migration with `--write`.
pub fn run(args: &UpgradeProjectArgs) -> anyhow::Result<()> {
    run_with(args, &formats())
}

/// The engine part of an upgrade (spec 94): the project's requirement, its pin, the pin rewrite
/// for `--engine` and the line to stamp.
struct EnginePlan {
    /// The `project` section of the JSON document (`null` without a manifest).
    project: Value,
    /// The `pin` section (`null` without a manifest).
    pin: Value,
    /// Manifest rewrites for `--engine`.
    edits: Vec<PinEdit>,
    /// The line `--write` stamps in `Regia.toml`.
    stamp: Option<ReleaseLine>,
    /// Findings; an error refuses the whole run before anything is written.
    problems: Vec<Problem>,
    /// The `--engine` path's directory, whose `Cargo.lock` `--write` seeds into a project without one.
    lock_source: Option<PathBuf>,
    /// The source the root patch lines come from: `--engine`, the release the lines move to, or the
    /// git tag they already name when that is this engine. `None`: the dependencies say it.
    source: Option<EngineSource>,
    /// The lockfiles that must let go of the old engine's packages, as `(file, new text)`.
    locks: Vec<(String, String)>,
}

/// The lockfiles beside the manifests that `edits` moves to another git tag, without the packages of
/// the old engine ([`distribution::without_engine_packages`]), as `(file, new text)`.
fn lock_edits(project: &Path, edits: &[PinEdit]) -> Vec<(String, String)> {
    let Ok(pin) = distribution::read_pin(project) else {
        return Vec::new();
    };
    let engine = pin.sites.into_iter().map(|site| site.krate).collect();
    // A workspace has one lockfile at its root, which may hold no engine line itself.
    let mut files = std::collections::BTreeSet::from(["Cargo.lock".to_owned()]);
    files.extend(edits.iter().filter_map(|edit| {
        let dir = edit.file.strip_suffix("Cargo.toml")?;
        Some(format!("{dir}Cargo.lock"))
    }));
    files
        .into_iter()
        .filter_map(|file| {
            let text = regia_core::regular_file::read_to_string(project.join(&file)).ok()?;
            let new = distribution::without_engine_packages(&text, &engine)?;
            Some((file, new))
        })
        .collect()
}

/// The project takes the engine from a git reference that this program cannot move to its own
/// release, so content, `Regia.toml` and the Cargo files would name two engines.
const PIN_UNMOVABLE_CODE: &str = "engine_pin_unmovable";

/// Checks a `--engine` source against this engine's version.
///
/// `running` is the date tag this engine was released under (`None`: it has no date tag).
fn check_source(
    project: &Path,
    source: &EngineSource,
    running: Option<SnapshotTag>,
    problems: &mut Vec<Problem>,
) {
    let engine = engine_version::CURRENT;
    match source {
        EngineSource::Path(dir) => {
            let dir = if dir.is_absolute() || distribution::is_absolute_text(&distribution::slash_path(dir)) {
                dir.clone()
            } else {
                project.join(dir)
            };
            match distribution::engine_dir_version(&dir) {
                Some(found) if found == engine => {}
                Some(found) => problems.push(Problem::error(
                    "engine_source_version_mismatch",
                    format!(
                        "{} is engine {found}; this regia is {engine}: run the `regia` of the engine you upgrade to",
                        dir.display()
                    ),
                )),
                None => problems.push(Problem::error(
                    "engine_source_missing",
                    format!(
                        "{} holds no engine (no regia-engine.release.ron and no workspace version); copy the release there first",
                        dir.display()
                    ),
                )),
            }
        }
        EngineSource::Git { tag, .. } if let Some(date) = SnapshotTag::parse(tag) => match (date, running) {
            (Err(err), _) => problems.push(err.into()),
            (Ok(date), Some(running)) if date == running => {}
            // Refused in both directions: an older weekly is a downgrade, and the migrators of a
            // newer one are in its own `regia`.
            (Ok(date), Some(running)) => problems.push(Problem::error(
                "engine_source_version_mismatch",
                format!(
                    "tag `{date}` is another release; this regia is {running}: run the `regia` of the engine you \
                     upgrade to"
                ),
            )),
            (Ok(date), None) => problems.push(Problem::warning(
                "engine_tag_unverified",
                format!(
                    "this regia ({engine}) was built without a date tag, so it cannot check that tag `{date}` is \
                     the same engine; run the `regia` of the engine you upgrade to"
                ),
            )),
        },
        EngineSource::Git { tag, .. } => match engine_version::EngineVersion::parse(tag) {
            Ok(found) if found == engine => {}
            // The same refusal as a path or a registry source: a tag that names another engine
            // would rewrite the pins to it, a downgrade included.
            Ok(found) => problems.push(Problem::error(
                "engine_source_version_mismatch",
                format!(
                    "tag `{tag}` is engine {found}; this regia is {engine}: run the `regia` of the engine you upgrade to"
                ),
            )),
            Err(_) => problems.push(Problem::warning(
                "engine_tag_unverified",
                format!("tag `{tag}` names no engine version; the command cannot fetch it to check"),
            )),
        },
        EngineSource::Registry { version, .. } => {
            if *version != engine {
                problems.push(Problem::error(
                    "engine_source_version_mismatch",
                    format!("registry version {version} is not this regia's engine {engine}"),
                ));
            }
        }
    }
}

/// Builds the [`EnginePlan`]. A directory without a project manifest has no engine part (the
/// migrators still run), unless `--engine` asks for one. `running` is the tag this program was
/// released with: the engine lines move there when the project pins an older release (ADR-17811).
fn engine_plan(args: &UpgradeProjectArgs, running: Option<&str>) -> EnginePlan {
    let project = &args.project;
    let engine = engine_version::CURRENT;
    let mut plan = EnginePlan {
        project: Value::Null,
        pin: Value::Null,
        edits: Vec::new(),
        stamp: None,
        problems: Vec::new(),
        lock_source: None,
        source: None,
        locks: Vec::new(),
    };
    // The requirement lives in the project manifest; a quick project (one crate, no manifest)
    // still has a pin.
    let pin = distribution::read_pin(project);
    if regia_core::brand::is_project_root(project) {
        match distribution::read_requirement(project) {
            Ok(requirement) => {
                let status = engine_version::assess(requirement.as_ref(), engine);
                plan.project =
                    super::engine::project_json(project, pin.as_ref().ok(), requirement.as_ref(), &status);
                plan.problems.extend(super::engine::status_problem(&status));
                plan.stamp = status.stamp();
            }
            Err(err) => plan.problems.push(err.into()),
        }
    }
    let mut source = args
        .engine
        .as_deref()
        .map(|text| EngineSource::parse(text, engine));
    if source.is_none() && pin.is_ok() {
        match distribution::pin_move(project, running) {
            Ok(PinMove::Moves(release)) => source = Some(Ok(release)),
            Ok(PinMove::Stays(named)) => plan.source = named,
            Ok(PinMove::Blocked(why)) => plan.problems.push(Problem::error(PIN_UNMOVABLE_CODE, why)),
            Err(err) => plan.problems.push(err.into()),
        }
    }
    match pin {
        Ok(pin) => {
            let (mut doc, found) = super::engine::pin_json(project, &pin, engine);
            // `--engine` replaces the old pin, so a stale or malformed old tag no longer matters.
            plan.problems.extend(found.into_iter().filter(|p| {
                source.is_none() || !matches!(p.code, "engine_pin_stale" | "engine_tag_invalid")
            }));
            if source.is_some() && pin.sites.is_empty() {
                plan.problems.push(Problem::warning(
                    "engine_pin_empty",
                    format!("{} has no engine dependency to move", project.display()),
                ));
            }
            doc["target"] = json!(
                source
                    .as_ref()
                    .and_then(|s| s.as_ref().ok())
                    .map(ToString::to_string)
            );
            plan.pin = doc;
        }
        Err(err) => {
            let mut problem: Problem = err.into();
            // Lines that cannot be read cannot be moved. That is only certain to leave two engines
            // in the project when they come from git.
            if args.engine.is_none() && !distribution::names_git_engine(project) {
                problem.severity = Severity::Warning;
            }
            plan.problems.push(problem);
        }
    }
    match source {
        None => {}
        Some(Err(err)) => plan.problems.push(err.into()),
        Some(Ok(source)) => {
            if args.engine.is_some() {
                check_source(project, &source, SnapshotTag::running(), &mut plan.problems);
            }
            if let Some(dir) = source.local_dir(project) {
                let drift = distribution::lock_drift(project, &dir);
                plan.pin["lock_drift"] = json!(drift);
                match drift {
                    Some(0) => {}
                    Some(drift) => plan.problems.push(Problem::warning(
                        "engine_lock_differs",
                        format!(
                            "{drift} third-party package/version row(s) in the project's Cargo.lock are not the engine's \
                             tested versions; copy {}/Cargo.lock over it to take them (the game's own \
                             dependencies then re-resolve)",
                            dir.display()
                        ),
                    )),
                    None => plan.lock_source = Some(dir),
                }
            }
            match distribution::rewrite_pin(project, &source) {
                Ok(edits) => {
                    plan.pin["edits"] = json!(
                        edits
                            .iter()
                            .map(|e| json!({ "file": e.file, "changed_lines": e.changed_lines }))
                            .collect::<Vec<_>>()
                    );
                    if matches!(source, EngineSource::Git { .. }) && !edits.is_empty() {
                        plan.locks = lock_edits(project, &edits);
                    }
                    plan.edits = edits;
                }
                Err(err) => plan.problems.push(err.into()),
            }
            plan.source = Some(source);
        }
    }
    plan
}

/// The `--json` document of `upgrade-project`.
fn upgrade_json(
    args: &UpgradeProjectArgs,
    plan: &EnginePlan,
    files: &[FilePlan],
    moves: &[(PathBuf, PathBuf)],
    build_scripts: &[BuildScriptPlan],
    root_settings: &RootSettings,
) -> Value {
    let ok = plan.problems.iter().all(|p| p.severity == Severity::Warning);
    json!({
        "schema": super::engine::JSON_SCHEMA,
        "kind": "regia_upgrade_project",
        "ok": ok,
        "write": args.write,
        "engine": {
            "version": engine_version::CURRENT.to_string(),
            "snapshot_tag": engine_version::SNAPSHOT_TAG,
            "line": engine_version::CURRENT.line().to_string(),
        },
        "project": plan.project,
        "pin": plan.pin,
        "stamp": plan.stamp.map(|l| l.to_string()),
        "files": files.iter().map(|f| json!({
            "path": distribution::slash_path(&f.path),
            "format": f.format,
            "found": f.found,
            "current": f.current,
            "status": match f.found.cmp(&f.current) {
                std::cmp::Ordering::Less => "migrate",
                std::cmp::Ordering::Greater => "newer",
                std::cmp::Ordering::Equal => "current",
            },
        })).collect::<Vec<_>>(),
        "renames": moves.iter().map(|(from, to)| json!({
            "from": from.display().to_string(),
            "to": to.display().to_string(),
        })).collect::<Vec<_>>(),
        "problems": plan.problems.iter().map(Problem::to_json).collect::<Vec<_>>(),
        "build_scripts": build_scripts.iter().map(|b| json!({
            "path": b.script(),
            "manifest": b.manifest(),
            "status": b.status(),
        })).collect::<Vec<_>>(),
        "root_settings": root_settings_json(root_settings),
    })
}

/// Writes `text` over the project file `rel` with a `.bak` of the original first. Returns the
/// backup's project-relative name (`.bak.2`, … when an earlier run left a `.bak`).
fn replace_with_backup(project: &Path, rel: &str, text: &str) -> std::io::Result<String> {
    let path = project.join(rel);
    let original = std::fs::read(&path)?;
    let backup = free_backup(project.join(format!("{rel}.bak")));
    write_atomic(&backup, &original)?;
    write_atomic(&path, text.as_bytes())?;
    Ok(backup_label(project, &backup))
}

/// The project-relative name of a backup, for the messages (`/` separators).
fn backup_label(project: &Path, backup: &Path) -> String {
    backup
        .strip_prefix(project)
        .unwrap_or(backup)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Directories a project backup leaves out at the project root. Anywhere below the root, a
/// directory holding a `CACHEDIR.TAG` and every subfolder of a project state directory (`.regia/`,
/// `.ferrite/`) is left out too, but the state directory's own files are kept (see
/// [`backup_skips`]). The editor's Duplicate project leaves out these and the whole state
/// directory (`regia_editor::project::COPY_SKIP_ROOT_DIRS`): a copy starts with fresh state, a
/// backup must hold what `--write` rewrites.
const BACKUP_SKIP_ROOT_DIRS: &[&str] = &["target", "build", "dist", ".git"];

/// What [`backup_project`] copied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BackupReport {
    /// The dated backup folder.
    path: PathBuf,
    /// Files copied.
    files: u64,
    /// Bytes copied.
    bytes: u64,
    /// What was left out, project-relative: skipped directories (`name/`) and symbolic links.
    skipped: Vec<String>,
}

/// Seconds since the Unix epoch now (0 before it).
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `<project name>-backup-YYYYMMDD-HHMMSS` (UTC) for `secs` since the Unix epoch.
fn backup_folder_name(project: &Path, secs: u64) -> String {
    let name = project
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "project".to_string());
    let (y, mo, d, h, mi, se) = regia_core::log::civil_date_time(secs);
    format!("{name}-backup-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{se:02}")
}

/// Whether `name` is a project state directory name (`.regia`, or the legacy `.ferrite`).
fn is_state_dir_name(name: &str) -> bool {
    name == regia_core::brand::PROJECT_STATE_DIR || name == regia_core::brand::LEGACY_PROJECT_STATE_DIR
}

/// Whether the backup leaves the directory `rel` (project-relative) out: a root entry of
/// [`BACKUP_SKIP_ROOT_DIRS`], a folder holding a `CACHEDIR.TAG`, or a subfolder of a project
/// state directory (cooked output, caches, the asset database, autosaves, version history, the
/// agent endpoint: regenerable or session state). The state directory itself is entered, so its
/// own files (the project-local editor layouts and views `--write` migrates, `agent.toml`) are
/// in the backup, under the name they have before the brand move (review A2, ADR-8435).
fn backup_skips(dir: &Path, rel: &Path) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let in_state_dir = rel
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .is_some_and(is_state_dir_name);
    (rel.components().count() == 1 && BACKUP_SKIP_ROOT_DIRS.contains(&name))
        || in_state_dir
        || dir.join("CACHEDIR.TAG").is_file()
}

/// Copies `project`'s source files into `staging` (created), counting into `report` (see
/// [`backup_skips`]); symbolic links are listed as skipped, never followed.
fn copy_backup_tree(project: &Path, staging: &Path, report: &mut BackupReport) -> std::io::Result<()> {
    std::fs::create_dir_all(staging)?;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let mut entries: Vec<std::fs::DirEntry> =
            std::fs::read_dir(project.join(&rel))?.collect::<Result<_, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let file_name = entry.file_name();
            if rel.as_os_str().is_empty() && file_name == UPGRADE_LOCK_FILE {
                continue;
            }
            let child = rel.join(&file_name);
            let shown = child.to_string_lossy().replace('\\', "/");
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                report.skipped.push(shown);
            } else if kind.is_dir() {
                if backup_skips(&entry.path(), &child)
                    || regia_scene::level_dir::is_upgrade_stage_dir_name(&file_name.to_string_lossy())
                {
                    report.skipped.push(format!("{shown}/"));
                } else {
                    std::fs::create_dir_all(staging.join(&child))?;
                    stack.push(child);
                }
            } else {
                report.bytes += std::fs::copy(entry.path(), staging.join(&child))?;
                report.files += 1;
            }
        }
    }
    Ok(())
}

/// Copies the project's source files to a new dated folder under `dir` (`-2`, `-3`, ... when the
/// name is taken), through a staging folder renamed into place. Refuses a `dir` inside the project
/// (the migrators would walk the backup too).
fn backup_project(project: &Path, dir: &Path, secs: u64) -> anyhow::Result<BackupReport> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("backup_failed: cannot create {}: {e}", dir.display()))?;
    let project_abs = project.canonicalize()?;
    let dir_abs = dir.canonicalize()?;
    if dir_abs.starts_with(&project_abs) {
        anyhow::bail!(
            "backup_inside_project: {} is inside the project; pass a folder outside it (nothing written)",
            dir.display()
        );
    }
    let base = backup_folder_name(project, secs);
    let path = (1u32..=1000)
        .map(|n| {
            if n == 1 {
                dir_abs.join(&base)
            } else {
                dir_abs.join(format!("{base}-{n}"))
            }
        })
        .find(|p| !p.exists())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "backup_failed: every backup name under {} is taken",
                dir.display()
            )
        })?;
    let staging = dir_abs.join(format!(".{base}.partial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let mut report = BackupReport {
        path: path.clone(),
        ..BackupReport::default()
    };
    let copied =
        copy_backup_tree(&project_abs, &staging, &mut report).and_then(|()| std::fs::rename(&staging, &path));
    if let Err(err) = copied {
        let _ = std::fs::remove_dir_all(&staging);
        anyhow::bail!(
            "backup_failed: copying the project to {}: {err} (nothing migrated)",
            path.display()
        );
    }
    report.skipped.sort();
    Ok(report)
}

/// The `backup` section of the JSON document: what `--write` copied, or (dry run) where it would.
fn backup_json(args: &UpgradeProjectArgs, report: Option<&BackupReport>) -> Value {
    match (report, &args.backup) {
        (Some(report), _) => json!({
            "written": true,
            "path": distribution::slash_path(&report.path),
            "files": report.files,
            "bytes": report.bytes,
            "skipped": report.skipped,
        }),
        (None, Some(dir)) => json!({ "written": false, "dir": distribution::slash_path(dir) }),
        (None, None) => Value::Null,
    }
}

/// Adds the missing project-creation defaults without replacing explicit choices: one line each,
/// every other byte of the manifest kept. A table written in a form that takes no added line (an
/// inline table or dotted keys) is left as it is; the engine reads the same defaults for a missing
/// key.
fn seat_gameplay_defaults(text: &str) -> anyhow::Result<Option<String>> {
    let doc: toml::Table = toml::from_str(text)?;
    let mut out = text.to_string();
    for (table, key, value) in [("project", "gameplay", "rust"), ("agent", "seat", "assist")] {
        let section = doc.get(table);
        if section.is_some_and(|section| !section.is_table()) {
            anyhow::bail!("{table} must be a table");
        }
        if section.is_some_and(|section| section.get(key).is_some()) {
            continue;
        }
        let value = format!("\"{value}\"");
        if let Ok(added) = regia_agent::manifest_edit::set_or_add_table_key(&out, table, key, &value) {
            out = added;
        }
    }
    Ok((out != text).then_some(out))
}

/// [`run`] against an explicit format table (so tests can inject a format with a real migrator).
fn run_with(args: &UpgradeProjectArgs, formats: &[Format]) -> anyhow::Result<()> {
    run_with_lock(args, formats, None, engine_version::SNAPSHOT_TAG)
}

/// [`run_with`] when the caller may already hold the project's [`UpgradeWriteLock`] (for example
/// [`upgrade_for_editor`], which acquires the lock before taking a source archive backup).
/// `running` is the tag this program was released with.
fn run_with_lock(
    args: &UpgradeProjectArgs,
    formats: &[Format],
    held_lock: Option<&UpgradeWriteLock>,
    running: Option<&str>,
) -> anyhow::Result<()> {
    // Acquire the exclusive per-project write lock before reading, cleaning stale stages, backing
    // up, or migrating anything so two concurrent `--write` runs never race or delete each other's
    // active staging directories (ADR-16585).
    let _owned_lock = if args.write && held_lock.is_none() {
        match UpgradeWriteLock::try_acquire(&args.project) {
            Ok(lock) => Some(lock),
            Err(UpgradeLockError::InProgress) => {
                let problem = Problem::error(
                    UPGRADE_IN_PROGRESS_CODE,
                    format!(
                        "another `regia upgrade-project --write` is already running on {}",
                        args.project.display()
                    ),
                );
                eprintln!(
                    "  {} {}: {}",
                    problem.severity.as_str(),
                    problem.code,
                    problem.message
                );
                if args.json {
                    let plan = EnginePlan {
                        project: Value::Null,
                        pin: Value::Null,
                        edits: Vec::new(),
                        stamp: None,
                        problems: vec![problem],
                        lock_source: None,
                        source: None,
                        locks: Vec::new(),
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&upgrade_json(
                            args,
                            &plan,
                            &[],
                            &[],
                            &[],
                            &RootSettings {
                                patch: None,
                                config: None,
                            },
                        ))?
                    );
                }
                anyhow::bail!("upgrade-project refused (nothing written): {UPGRADE_IN_PROGRESS_CODE}");
            }
            Err(UpgradeLockError::Io(err)) => {
                anyhow::bail!(
                    "upgrade-project refused (nothing written): cannot lock {}: {err}",
                    args.project.display()
                );
            }
        }
    } else {
        None
    };

    let mut plan = engine_plan(args, running);
    let mut files = plan_with(&args.project, formats)?;
    // Validate opt-in formats before any backup, cleanup, migration or engine-pin edit.
    // Migration callbacks alone never see current or newer files (ADR-10903).
    for file in &files {
        if let Some(Format {
            source: VersionSource::CheckedRon(check),
            ..
        }) = formats.iter().find(|format| format.name == file.format)
        {
            let bytes = std::fs::read(args.project.join(&file.path))?;
            check(&bytes, file.found).map_err(|err| {
                anyhow::anyhow!(
                    "{} ({}): {err}; nothing written",
                    file.path.display(),
                    file.format
                )
            })?;
        }
    }
    plan_embedded(&args.project, &mut files);
    let level_dirs = plan_level_dirs(&args.project)?;
    plan_embedded_dirs(&args.project, &level_dirs, &mut files);
    let need = files.iter().filter(|f| f.needs_migration()).count();
    let moves = brand_moves(&args.project, &brand_names());
    let gitignore = gitignore_addition(&args.project, &moves);
    let build_scripts = plan_build_scripts(&args.project);
    let root_settings = plan_root_settings(args, &plan);
    plan.problems.extend(root_settings_problems(&root_settings));

    // A previously selected tag can be unverifiable in this build. Only a migration needs it
    // to follow the engine. Include the project edits shown by the confirmation in that check.
    if need == 0
        && !level_dirs.iter().any(LevelDirPlan::needs_migration)
        && let Some(index) = plan.problems.iter().position(|p| p.code == PIN_UNMOVABLE_CODE)
    {
        let mut changes = ProjectUpgradePlan::default();
        describe_upgrade(args, &plan, &mut changes)?;
        if changes.project_files.is_empty() {
            plan.problems[index].severity = Severity::Warning;
        }
    }

    for problem in &plan.problems {
        eprintln!(
            "  {} {}: {}",
            problem.severity.as_str(),
            problem.code,
            problem.message
        );
    }
    let errors: Vec<&str> = plan
        .problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .map(|p| p.code)
        .collect();
    if !errors.is_empty() {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&upgrade_json(
                    args,
                    &plan,
                    &files,
                    &moves,
                    &build_scripts,
                    &root_settings
                ))?
            );
        }
        anyhow::bail!("upgrade-project refused (nothing written): {}", errors.join(", "));
    }
    let notes = plan.project["release_notes"].as_array();
    for note in notes.into_iter().flatten().filter_map(Value::as_str) {
        eprintln!("  release notes to read: {note}");
    }
    if !plan.edits.is_empty()
        && let Some(source) = &plan.source
    {
        eprintln!("  engine dependencies: {source}");
    }
    if args.write || !UpgradeWriteLock::is_held(&args.project) {
        clean_stale_stage_dirs(&args.project, args.write);
    } else {
        eprintln!(
            "  note {UPGRADE_IN_PROGRESS_CODE}: another --write is running on {}; active staging directories left alone",
            args.project.display()
        );
    }

    if !args.write {
        if let Some(manifest) = regia_core::brand::project_manifest(&args.project)
            && seat_gameplay_defaults(&std::fs::read_to_string(manifest)?)?.is_some()
        {
            eprintln!("  Regia.toml: would add missing agent seat and gameplay defaults");
        }
        for file in &files {
            eprintln!("  {} ({}): {}", file.path.display(), file.format, file.status());
        }
        for dir in &level_dirs {
            eprintln!("  {} (level-dir): {}", dir.path.display(), dir.status());
        }
        for edit in &plan.edits {
            eprintln!(
                "  {}: {} engine dependency line(s) would point at the new source",
                edit.file, edit.changed_lines
            );
        }
        for (file, _) in &plan.locks {
            eprintln!(
                "  {file}: the old engine's packages would be removed; the next build locks the new ones"
            );
        }
        if let Some(line) = plan.stamp {
            eprintln!(
                "  {}: [project] engine would be \"{line}\"",
                regia_core::brand::MANIFEST_FILE
            );
        }
        for (legacy, current) in &moves {
            eprintln!(
                "  {} -> {}: name from before the rename (ADR-1388; still read for one release)",
                legacy.display(),
                current.display()
            );
        }
        if let Some(line) = &gitignore {
            eprintln!("  .gitignore: {line} would be added (the renamed state directory stays ignored)");
        }
        print_build_script_plans(&build_scripts);
        print_root_settings(&root_settings);
        if let Some(dir) = &args.backup {
            eprintln!(
                "  --write would first copy the project's source files to {}/{}",
                dir.display(),
                backup_folder_name(&args.project, unix_now())
            );
        }
        eprintln!(
            "upgrade-project: {} file(s), {} need migration (run with --write to apply)",
            files.len(),
            need
        );
        if args.json {
            let mut doc = upgrade_json(args, &plan, &files, &moves, &build_scripts, &root_settings);
            if args.backup.is_some() {
                doc["backup"] = backup_json(args, None);
            }
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        return Ok(());
    }
    // The whole-project backup before anything is written (ADR-7928).
    let backup = match &args.backup {
        Some(dir) => {
            let report = backup_project(&args.project, dir, unix_now())?;
            eprintln!(
                "  backup: copied {} file(s) to {} (left out: {})",
                report.files,
                report.path.display(),
                if report.skipped.is_empty() {
                    "nothing".to_string()
                } else {
                    report.skipped.join(", ")
                }
            );
            Some(report)
        }
        None => None,
    };

    let (migrated, backed_up) = apply_migrations(args, formats, &files, &level_dirs)?;
    let newer = files.iter().filter(|f| f.found > f.current).count();
    for file in files.iter().filter(|f| f.found > f.current) {
        eprintln!(
            "  {} ({}): v{} is newer than engine v{}; skipped",
            file.path.display(),
            file.format,
            file.found,
            file.current
        );
    }
    apply_brand_moves(&moves)?;
    for (legacy, current) in &moves {
        eprintln!("  renamed {} -> {}", legacy.display(), current.display());
    }
    if let Some(line) = &gitignore {
        let path = args.project.join(".gitignore");
        let mut text = std::fs::read_to_string(&path)?;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
        write_atomic(&path, text.as_bytes())?;
        eprintln!("  .gitignore: added {line}");
    }
    // Once the pins match, a retry no longer plans lockfile cleanup.
    for (file, text) in &plan.locks {
        let backup = replace_with_backup(&args.project, file, text)?;
        eprintln!(
            "  {file}: the old engine's packages removed; the next build locks the new ones (backup: {backup})"
        );
    }
    // The engine pin and line last, after the manifest's possible rename above (spec 94).
    for edit in &plan.edits {
        let backup = replace_with_backup(&args.project, &edit.file, &edit.text)?;
        eprintln!(
            "  {}: {} engine dependency line(s) rewritten (backup: {backup})",
            edit.file, edit.changed_lines
        );
    }
    if let Some(dir) = &plan.lock_source
        && distribution::seed_lockfile(&args.project, dir)?
    {
        eprintln!("  Cargo.lock: seeded from {}", dir.display());
    }
    if let Some(line) = plan.stamp
        && let Some(manifest) = regia_core::brand::project_manifest(&args.project)
    {
        let text = std::fs::read_to_string(&manifest)?;
        if let Some(stamped) = distribution::stamp_engine_line(&text, line)
            && stamped != text
        {
            let rel = manifest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let backup = replace_with_backup(&args.project, &rel, &stamped)?;
            eprintln!("  {rel}: [project] engine = \"{line}\" (backup: {backup})");
        }
    }
    // The Windows build scripts after the engine dependency edits, which rewrite the same
    // manifests (ADR-2645).
    let scripts = apply_build_script_plans(&args.project, &build_scripts)?;
    if scripts > 0 {
        eprintln!("  {scripts} game executable(s) got the Windows build script or its dependencies");
    }
    if let Some(manifest) = regia_core::brand::project_manifest(&args.project) {
        let text = std::fs::read_to_string(&manifest)?;
        if let Some(updated) = seat_gameplay_defaults(&text)? {
            let name = manifest
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid manifest path"))?;
            replace_with_backup(&args.project, name, &updated)?;
        }
    }
    // The build root settings last: they edit the root manifest the edits above may have rewritten
    // (ADR-14451).
    let roots = apply_root_settings(args, plan.source.as_ref())?;
    if roots > 0 {
        eprintln!("  {roots} build root file(s) got the engine's root settings");
    }
    eprintln!(
        "upgrade-project: migrated {migrated} file(s), backed up {backed_up}, {newer} newer version(s) skipped"
    );
    if args.json {
        let mut doc = upgrade_json(args, &plan, &files, &moves, &build_scripts, &root_settings);
        if args.backup.is_some() {
            doc["backup"] = backup_json(args, backup.as_ref());
        }
        println!("{}", serde_json::to_string_pretty(&doc)?);
    }
    Ok(())
}

/// Project-root names from before the rename to Regia Engine (ADR-1388) that `--write` moves to
/// the current names, as `(legacy, current)`: the manifest and the project state directory.
fn brand_names() -> [(&'static str, &'static str); 2] {
    [
        (
            regia_core::brand::LEGACY_MANIFEST_FILE,
            regia_core::brand::MANIFEST_FILE,
        ),
        (
            regia_core::brand::LEGACY_PROJECT_STATE_DIR,
            regia_core::brand::PROJECT_STATE_DIR,
        ),
    ]
}

/// The project-root entries to move: a legacy name that exists while its current name does not
/// (an existing current entry is never overwritten). Empty before the rename, when the names agree.
fn brand_moves(project: &Path, names: &[(&str, &str)]) -> Vec<(PathBuf, PathBuf)> {
    names
        .iter()
        .filter(|(legacy, current)| legacy != current)
        .map(|(legacy, current)| (project.join(legacy), project.join(current)))
        .filter(|(legacy, current)| legacy.exists() && !current.exists())
        .collect()
}

/// The `.gitignore` line `--write` appends when it upgrades the project's names: the line that
/// ignored the legacy state directory, spelled with the current name, so the cook cache and the
/// agent's bearer token stay out of git once the state directory has (or gets) the new name
/// (ADR-1429). `None` when nothing moves or the project's `.gitignore` needs no line (see
/// `gitignore_line`).
fn gitignore_addition(project: &Path, moves: &[(PathBuf, PathBuf)]) -> Option<String> {
    if moves.is_empty() {
        return None;
    }
    let legacy = regia_core::brand::LEGACY_PROJECT_STATE_DIR;
    let text = std::fs::read_to_string(project.join(".gitignore")).ok()?;
    gitignore_line(&text, legacy, regia_core::brand::PROJECT_STATE_DIR)
}

/// The `legacy` ignore line of `text` rewritten for `current` (`/.old/` → `/.new/`); `None` when
/// no line names `legacy` or a line already names `current`.
fn gitignore_line(text: &str, legacy: &str, current: &str) -> Option<String> {
    let names = |line: &str, dir: &str| line.trim().trim_start_matches('/').trim_end_matches('/') == dir;
    if text.lines().any(|line| names(line, current)) {
        return None;
    }
    let line = text.lines().find(|line| names(line, legacy))?;
    Some(line.trim().replacen(legacy, current, 1))
}

/// Renames each `(legacy, current)` pair (one rename each, on the same volume).
fn apply_brand_moves(moves: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    for (legacy, current) in moves {
        std::fs::rename(legacy, current)?;
    }
    Ok(())
}

/// One level directory (`<name>.level.d/`, format `level-dir`, spec 37 § 3.5) and the oldest
/// versions found in it. Upgrading rewrites every file at the latest versions and keeps the
/// directory form.
struct LevelDirPlan {
    /// Path relative to the project.
    path: PathBuf,
    /// Oldest `LEVEL_DIR_FORMAT_VERSION` among its files.
    dir_version: u32,
    /// Oldest scene format version among its files.
    scene_version: u32,
    /// Newest scene format version among its files.
    scene_newest: u32,
}

impl LevelDirPlan {
    fn needs_migration(&self) -> bool {
        self.scene_newest <= regia_scene::format::SCENE_FORMAT_VERSION
            && (self.dir_version < regia_scene::level_dir::LEVEL_DIR_FORMAT_VERSION
                || self.scene_version < regia_scene::format::SCENE_FORMAT_VERSION)
    }

    fn status(&self) -> String {
        let scene = regia_scene::format::SCENE_FORMAT_VERSION;
        if self.scene_newest > scene {
            format!(
                "scene v{} (newer than engine v{scene}; cannot downgrade)",
                self.scene_newest
            )
        } else if self.needs_migration() {
            format!(
                "dir v{} scene v{}..v{} -> dir v{} scene v{scene}",
                self.dir_version,
                self.scene_version,
                self.scene_newest,
                regia_scene::level_dir::LEVEL_DIR_FORMAT_VERSION
            )
        } else {
            "up to date".to_string()
        }
    }
}

/// Whether `entry` is a staging directory of `--write` (`.<name>.<pid>.stage`, ADR-8811): its
/// copy of a level directory is never project content (ADR-8861).
fn is_stage_dir(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0
        && entry.file_type().is_dir()
        && regia_scene::level_dir::is_upgrade_stage_dir_name(&entry.file_name().to_string_lossy())
}

/// Staging directories an interrupted `--write` left under `project` (the scan of
/// [`plan_level_dirs`]; a staging directory is not searched inside), sorted.
fn stale_stage_dirs(project: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut walker = walkdir::WalkDir::new(project).into_iter();
    while let Some(entry) = walker.next() {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy();
        if entry.depth() > 0
            && entry.file_type().is_dir()
            && (name.starts_with(".git")
                || name == "target"
                || matches!(name.as_ref(), "build" | "dist")
                || distribution::is_engine_tree(entry.path()))
        {
            walker.skip_current_dir();
            continue;
        }
        if is_stage_dir(&entry) {
            out.push(entry.path().to_path_buf());
            walker.skip_current_dir();
        }
    }
    out.sort();
    out
}

/// Removes the staging directories an interrupted `--write` left (ADR-8861): a run that was killed
/// between staging a level directory and swapping it in leaves `.<name>.<pid>.stage/<name>`, a
/// second copy of the level with the same GUIDs. The dry run (`write == false`) only says what it
/// would remove. Returns the printed lines.
fn clean_stale_stage_dirs(project: &Path, write: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for dir in stale_stage_dirs(project) {
        let rel = dir.strip_prefix(project).unwrap_or(&dir).display().to_string();
        let line = if !write {
            format!("  {rel}: staging directory left by an interrupted --write; --write would remove it")
        } else {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => format!("  removed {rel}: staging directory left by an interrupted --write"),
                Err(err) => format!("  warning stage_dir_not_removed: {rel}: {err}"),
            }
        };
        eprintln!("{line}");
        lines.push(line);
    }
    lines
}

/// Finds every level directory under `project`, skipping what [`walkable`] skips (a vendored
/// engine's own levels, the regenerable package output trees and `--write` staging directories
/// are never project content).
fn plan_level_dirs(project: &Path) -> anyhow::Result<Vec<LevelDirPlan>> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(project).into_iter().filter_entry(walkable);
    for entry in walker {
        let entry = entry?;
        if !entry.file_type().is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .ends_with(regia_scene::level_dir::LEVEL_DIR_SUFFIX)
        {
            continue;
        }
        match regia_scene::level_dir::level_dir_versions(entry.path()) {
            Ok((dir_version, scene_version, scene_newest)) => out.push(LevelDirPlan {
                path: entry
                    .path()
                    .strip_prefix(project)
                    .unwrap_or_else(|_| entry.path())
                    .to_path_buf(),
                dir_version,
                scene_version,
                scene_newest,
            }),
            Err(err) => {
                anyhow::bail!(
                    "level_dir_unreadable: cannot inspect {}: {err}; nothing written",
                    entry.path().display()
                );
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// One file `--write` migrates: its bytes before and after every migration of this run (a scene
/// migrates, then its embedded components).
struct StagedFile {
    /// Project-relative path.
    rel: PathBuf,
    /// The bytes on disk before the run (the backup).
    original: Vec<u8>,
    /// The migrated bytes.
    output: Vec<u8>,
    /// The `migrated ...` lines printed once the file is in place.
    notes: Vec<String>,
}

/// One level directory `--write` migrates: a copy of it, migrated, at `<parent>/.<name>.<pid>.stage/<name>`
/// (the copy keeps the directory's name).
struct StagedDir {
    /// Project-relative path.
    rel: PathBuf,
    /// The staging directory that holds the copy.
    stage: PathBuf,
    /// The `migrated ...` lines printed once the directory is in place.
    notes: Vec<String>,
}

impl StagedDir {
    /// The migrated copy.
    fn copy(&self) -> PathBuf {
        self.stage.join(self.rel.file_name().unwrap_or_default())
    }
}

/// The `--write` migrations, in two phases (ADR-8811). Phase 1 migrates every file (in memory) and
/// every level directory (in a staged copy) and collects every error; the project is not touched.
/// Any error: the staged copies are removed and the run fails listing every error. Phase 2 writes
/// each file's migrated bytes to a staged sibling, then every backup, then renames each staged file
/// and directory in. A failure while staging or writing backups removes what this run wrote, so
/// the project is unchanged. Returns `(migrated, backed_up)`.
fn apply_migrations(
    args: &UpgradeProjectArgs,
    formats: &[Format],
    files: &[FilePlan],
    level_dirs: &[LevelDirPlan],
) -> anyhow::Result<(usize, usize)> {
    let mut errors: Vec<String> = Vec::new();
    let mut staged_files: Vec<StagedFile> = Vec::new();
    for file in files.iter().filter(|f| f.needs_migration()) {
        let path = args.project.join(&file.path);
        // Components of a level directory migrate with the directory itself, below.
        if path.is_dir() {
            continue;
        }
        // Components inside a scene file (post-volume, physical-camera) migrate through
        // `upgrade_components`; every other format through its registry entry.
        let embedded = super::upgrade_components::embedded_format(file.format);
        let native = formats.iter().find(|f| f.name == file.format);
        if embedded.is_none() && native.is_none() {
            continue;
        }
        // A file migrated twice in one run (the scene, then its components) reads the first
        // migration's output and keeps one backup: the original bytes.
        let at = staged_files.iter().position(|s| s.rel == file.path);
        let input = match at.and_then(|i| staged_files.get(i)) {
            Some(staged) => staged.output.clone(),
            None => match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    errors.push(format!("{}: {err}", file.path.display()));
                    continue;
                }
            },
        };
        let part = || super::upgrade_components::LevelPart::read(&path, &input);
        let output = match (&embedded, native) {
            // One part of a level with layer files; the assembled level is checked below.
            (component, _) if is_level_part(&path) => part().and_then(|mut part| {
                if let Some(component) = component {
                    part.migrate_embedded(component)?;
                }
                part.to_bytes()
            }),
            (Some(component), _) => super::upgrade_components::migrate_embedded(component, &input),
            (None, Some(format)) => (format.migrate)(&input, file.found),
            (None, None) => continue,
        };
        let output = match output {
            Ok(output) => output,
            Err(err) => {
                errors.push(format!("{}.{}: {err}", file.path.display(), file.format));
                continue;
            }
        };
        // The backup's name is known only in phase 2 (`free_backup`); it is added there.
        let note = format!(
            "  migrated {} ({}): v{} -> v{}",
            file.path.display(),
            file.format,
            file.found,
            file.current,
        );
        match at.and_then(|i| staged_files.get_mut(i)) {
            Some(staged) => {
                staged.output = output;
                staged.notes.push(note);
            }
            None => staged_files.push(StagedFile {
                rel: file.path.clone(),
                original: input,
                output,
                notes: vec![note],
            }),
        }
    }

    let mut staged_dirs: Vec<StagedDir> = Vec::new();
    let stage_dir = |rel: &Path, staged_dirs: &mut Vec<StagedDir>| -> std::io::Result<usize> {
        if let Some(i) = staged_dirs.iter().position(|d| d.rel == rel) {
            return Ok(i);
        }
        let root = args.project.join(rel);
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let stage = root.with_file_name(format!(".{name}.{}.stage", std::process::id()));
        if stage.symlink_metadata().is_ok() {
            std::fs::remove_dir_all(&stage)?;
        }
        staged_dirs.push(StagedDir {
            rel: rel.to_path_buf(),
            stage: stage.clone(),
            notes: Vec::new(),
        });
        copy_dir(&root, &stage.join(&name))?;
        // Its layer files beside the copy, so the copy validates as the whole level. They go with
        // the staging directory; the files themselves migrate on their own.
        for (_, layer) in regia_scene::layer_file::list_layer_files(&root).map_err(std::io::Error::other)? {
            std::fs::copy(&layer, stage.join(layer.file_name().unwrap_or_default()))?;
        }
        Ok(staged_dirs.len() - 1)
    };
    for dir in level_dirs.iter().filter(|d| d.needs_migration()) {
        let staged = match stage_dir(&dir.path, &mut staged_dirs) {
            Ok(i) => &mut staged_dirs[i],
            Err(err) => {
                errors.push(format!("{} (level-dir): {err}", dir.path.display()));
                continue;
            }
        };
        match regia_scene::level_dir::upgrade_level_dir(&staged.copy()) {
            Ok(_) => staged.notes.push(format!(
                "  migrated {} (level-dir): {}",
                dir.path.display(),
                dir.status(),
            )),
            Err(err) => errors.push(format!("{} (level-dir): {err}", dir.path.display())),
        }
    }
    // Components inside level directories, on the copy the step above migrated (so they see every
    // directory at the current scene version).
    for file in files
        .iter()
        .filter(|f| f.needs_migration() && args.project.join(&f.path).is_dir())
    {
        let Some(component) = super::upgrade_components::embedded_format(file.format) else {
            continue;
        };
        let staged = match stage_dir(&file.path, &mut staged_dirs) {
            Ok(i) => &mut staged_dirs[i],
            Err(err) => {
                errors.push(format!("{}.{}: {err}", file.path.display(), file.format));
                continue;
            }
        };
        match super::upgrade_components::migrate_level_dir_components(&component, &staged.copy()) {
            Ok(written) => staged.notes.push(format!(
                "  migrated {} ({}): v{} -> v{}, {written} file(s) rewritten",
                file.path.display(),
                file.format,
                file.found,
                file.current,
            )),
            Err(err) => errors.push(format!("{}.{}: {err}", file.path.display(), file.format)),
        }
    }

    errors.extend(check_split_levels(&args.project, &staged_files, &staged_dirs));

    // Removes everything this run wrote before the first rename: staged files, staged
    // directories and new backups.
    let discard = |staged_files: &[StagedFile], staged_dirs: &[StagedDir], backups: &[PathBuf]| {
        for file in staged_files {
            let staged = staged_path(&args.project.join(&file.rel));
            if staged.symlink_metadata().is_ok() {
                let _ = std::fs::remove_file(&staged);
            }
        }
        for dir in staged_dirs {
            let _ = std::fs::remove_dir_all(&dir.stage);
        }
        for backup in backups {
            let _ = std::fs::remove_file(backup);
        }
    };
    if !errors.is_empty() {
        discard(&staged_files, &staged_dirs, &[]);
        anyhow::bail!(
            "upgrade-project refused (nothing written): {} migration error(s): {}",
            errors.len(),
            errors.join("; ")
        );
    }
    #[cfg(test)]
    test_hooks::fire_after_phase1();

    // Phase 2: stage every file, then write every backup, then rename.
    for file in &staged_files {
        if let Err(err) = write_staged(&staged_path(&args.project.join(&file.rel)), &file.output) {
            discard(&staged_files, &staged_dirs, &[]);
            anyhow::bail!(
                "upgrade-project refused (nothing written): {}: staging failed: {err}",
                file.rel.display()
            );
        }
    }
    let mut backups: Vec<PathBuf> = Vec::with_capacity(staged_files.len());
    for file in &staged_files {
        let backup = free_backup(args.project.join(format!("{}.bak", file.rel.display())));
        if let Err(err) = write_atomic(&backup, &file.original) {
            discard(&staged_files, &staged_dirs, &backups);
            anyhow::bail!(
                "upgrade-project refused (nothing written): {}: backup failed: {err}",
                file.rel.display()
            );
        }
        backups.push(backup);
    }
    let mut failed: Vec<String> = Vec::new();
    let (mut migrated, mut backed_up) = (0usize, backups.len());
    for (file, backup) in staged_files.iter().zip(&backups) {
        let path = args.project.join(&file.rel);
        match std::fs::rename(staged_path(&path), &path) {
            Ok(()) => {
                migrated += file.notes.len();
                print_notes(&file.notes, &backup_label(&args.project, backup));
            }
            Err(err) => {
                let _ = std::fs::remove_file(staged_path(&path));
                failed.push(format!("{}: {err}", file.rel.display()));
            }
        }
    }
    for dir in &staged_dirs {
        let root = args.project.join(&dir.rel);
        let backup = free_backup(args.project.join(format!("{}.bak", dir.rel.display())));
        let swapped = std::fs::rename(&root, &backup).and_then(|()| {
            std::fs::rename(dir.copy(), &root).inspect_err(|_| {
                // Put the original back where it was.
                let _ = std::fs::rename(&backup, &root);
            })
        });
        let _ = std::fs::remove_dir_all(&dir.stage);
        match swapped {
            Ok(()) => {
                backed_up += 1;
                migrated += dir.notes.len();
                print_notes(&dir.notes, &backup_label(&args.project, &backup));
            }
            Err(err) => failed.push(format!("{} (level-dir): {err}", dir.rel.display())),
        }
    }
    if !failed.is_empty() {
        anyhow::bail!(
            "upgrade-project: {} file(s) not renamed into place (their backups are kept): {}",
            failed.len(),
            failed.join("; ")
        );
    }
    Ok((migrated, backed_up))
}

/// Prints one file's or directory's migration notes; the first names the one backup it got (the
/// name `free_backup` picked: `.bak.2` when an earlier run left a `.bak`), so a file migrated
/// twice in one run (the scene, then its components) names its backup once.
fn print_notes(notes: &[String], backup: &str) {
    for (i, note) in notes.iter().enumerate() {
        if i == 0 {
            eprintln!("{note} (backup: {backup})");
        } else {
            eprintln!("{note}");
        }
    }
}

/// Recursive copy (the backup of a level directory).
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// `<file>.tmp` next to `path` (same directory, so a rename stays on one filesystem).
fn staged_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    // Named by process: two runs must not write into one staging file.
    name.push(format!(".{}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// `path`, or `path.2`, `path.3`, ... when an earlier run already left that backup: the first
/// `.bak` is the only copy of the file from before any migration.
fn free_backup(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let mut n = 2u32;
    loop {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{n}"));
        let next = path.with_file_name(name);
        if !next.exists() {
            return next;
        }
        n += 1;
    }
}

/// Writes `bytes` to a staged path as a new file: a leftover (or a planted symlink) at that name is
/// removed first, never written through (ADR-1816: a project could ship `x.ron.tmp` as a link).
fn write_staged(staged: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    if staged.symlink_metadata().is_ok() {
        std::fs::remove_file(staged)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged)?;
    file.write_all(bytes)
}

/// Writes `bytes` to `path` through a temp file and a rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let staged = staged_path(path);
    write_staged(&staged, bytes)?;
    std::fs::rename(&staged, path)
}

/// The game-executable crates of a template project, relative to the project: the workspace
/// templates' `launcher`, the net game's `client` and dedicated `server` (ADR-5617), and the
/// quick template's root crate.
const GAME_EXECUTABLE_DIRS: [&str; 4] = ["launcher", "client", "server", ""];

/// What `--write` does about one game executable's Windows build script (ADR-2645).
#[derive(Debug, Clone, PartialEq, Eq)]
enum BuildScriptAction {
    /// No build script: write `build.rs` and add the build-dependencies to `Cargo.toml`.
    Add,
    /// The build script is the template's but `Cargo.toml` lacks some build-dependencies.
    Dependencies,
    /// The build script is an unchanged copy of an earlier release's template script (ADR-5181):
    /// replace it with the current one and add any missing build-dependencies.
    Update,
    /// The build script and its dependencies are in place.
    Current,
    /// The crate has a build script of its own (edited, or another `build =` key): left alone.
    UserScript,
    /// The build-dependencies could not be added by a text edit (no `[build-dependencies]`
    /// header line to extend): the user adds them.
    Manual,
}

/// One game executable crate and its [`BuildScriptAction`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct BuildScriptPlan {
    /// The crate directory relative to the project (`""` for the root crate).
    dir: &'static str,
    /// What `--write` does.
    action: BuildScriptAction,
}

impl BuildScriptPlan {
    /// `launcher/build.rs`, or `build.rs` for the root crate.
    fn script(&self) -> String {
        if self.dir.is_empty() {
            "build.rs".to_owned()
        } else {
            format!("{}/build.rs", self.dir)
        }
    }

    /// The crate's manifest path relative to the project.
    fn manifest(&self) -> String {
        if self.dir.is_empty() {
            "Cargo.toml".to_owned()
        } else {
            format!("{}/Cargo.toml", self.dir)
        }
    }

    /// The files `--write` changes for it, relative to `project`.
    fn writes(&self, project: &Path) -> Vec<String> {
        let edits_manifest = || {
            std::fs::read_to_string(project.join(self.manifest()))
                .is_ok_and(|text| with_build_dependencies(&text).is_some_and(|new| new != text))
        };
        match self.action {
            BuildScriptAction::Add | BuildScriptAction::Update if edits_manifest() => {
                vec![self.script(), self.manifest()]
            }
            BuildScriptAction::Add | BuildScriptAction::Update => vec![self.script()],
            BuildScriptAction::Dependencies => vec![self.manifest()],
            BuildScriptAction::Current | BuildScriptAction::UserScript | BuildScriptAction::Manual => {
                Vec::new()
            }
        }
    }

    /// The `--json` status word.
    fn status(&self) -> &'static str {
        match self.action {
            BuildScriptAction::Add => "add",
            BuildScriptAction::Dependencies => "dependencies",
            BuildScriptAction::Update => "update",
            BuildScriptAction::Current => "current",
            BuildScriptAction::UserScript => "user_script",
            BuildScriptAction::Manual => "manual",
        }
    }
}

/// `text` with every build-dependency of the template's Windows build script present: the
/// template's table appended when the manifest has none, else the missing lines inserted under
/// its `[build-dependencies]` header. `None` when the table exists without a header line to
/// extend (dotted or inline keys), or the edit would not parse.
fn with_build_dependencies(text: &str) -> Option<String> {
    let table: toml::Table = text.parse().ok()?;
    let existing = table.get("build-dependencies").and_then(toml::Value::as_table);
    let missing: Vec<String> = regia_templates::WINDOWS_BUILD_DEPENDENCIES
        .iter()
        .filter(|(name, _)| existing.is_none_or(|t| !t.contains_key(*name)))
        .map(|(name, value)| format!("{name} = {value}"))
        .collect();
    // KI-TL-016: a pin the template's script cannot build with (`png = "0.17"` for 0.18) is
    // replaced; a compatible pin, a range or a wildcard stays as the user wrote it (ADR-2645).
    let stale: Vec<(&str, &str)> = regia_templates::WINDOWS_BUILD_DEPENDENCIES
        .iter()
        .filter(|(name, value)| {
            existing
                .and_then(|t| t.get(*name))
                .is_some_and(|user| pin_is_incompatible(user, value))
        })
        .map(|(name, value)| (*name, *value))
        .collect();
    let text = if stale.is_empty() {
        text.to_owned()
    } else {
        replace_stale_pins(text, &stale)?
    };
    let text = text.as_str();
    if missing.is_empty() {
        return Some(text.to_owned());
    }
    let edited = if existing.is_none() {
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(&regia_templates::windows_build_dependencies_table());
        out
    } else {
        let mut out = String::with_capacity(text.len() + 160);
        let mut inserted = false;
        for line in text.split_inclusive('\n') {
            out.push_str(line);
            if !inserted && line.trim() == "[build-dependencies]" {
                if !line.ends_with('\n') {
                    out.push('\n');
                }
                for dep in &missing {
                    out.push_str(dep);
                    out.push('\n');
                }
                inserted = true;
            }
        }
        if !inserted {
            return None;
        }
        out
    };
    let check: toml::Table = edited.parse().ok()?;
    let deps = check.get("build-dependencies").and_then(toml::Value::as_table)?;
    regia_templates::WINDOWS_BUILD_DEPENDENCIES
        .iter()
        .all(|(name, _)| deps.contains_key(*name))
        .then_some(edited)
}

/// The caret-compatibility key of a plain, caret (`^`), tilde (`~`) or exact (`=`) version
/// requirement: the components up to and including the first nonzero one (`0.18.1` → `[0, 18]`,
/// `1.2` → `[1]`, `0.0.3` → `[0, 0, 3]`), as Cargo groups compatible releases. `None` for
/// anything else (ranges, wildcards, several comparators, `0` alone): those are left alone.
fn compat_key(requirement: &str) -> Option<Vec<u64>> {
    let version = requirement.trim();
    let version = version
        .strip_prefix('^')
        .or_else(|| version.strip_prefix('~'))
        .or_else(|| version.strip_prefix('='))
        .unwrap_or(version)
        .trim();
    let parts: Vec<u64> = version
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let first_nonzero = parts.iter().position(|&part| part != 0)?;
    Some(parts[..=first_nonzero].to_vec())
}

/// The version requirement of a dependency value (`"0.17"` or `{ version = "0.17", … }`).
fn requirement_of(value: &toml::Value) -> Option<&str> {
    value.as_str().or_else(|| {
        value
            .as_table()
            .and_then(|t| t.get("version"))
            .and_then(toml::Value::as_str)
    })
}

/// True when the user's `user` pin cannot select a release the template's `template` value
/// (TOML text from `WINDOWS_BUILD_DEPENDENCIES`) needs: both are plain/caret/tilde/exact
/// requirements and their caret-compatibility keys differ. A key the template's own requirement
/// is shorter than (`1` vs `1.2`) compares on the template's components.
fn pin_is_incompatible(user: &toml::Value, template: &str) -> bool {
    let Ok(parsed) = format!("v = {template}").parse::<toml::Table>() else {
        return false;
    };
    let (Some(user), Some(ours)) = (
        requirement_of(user).and_then(compat_key),
        parsed.get("v").and_then(requirement_of).and_then(compat_key),
    ) else {
        return false;
    };
    user.get(..ours.len()) != Some(ours.as_slice())
}

/// `text` with the requirement of each stale `(name, template value)` under the
/// `[build-dependencies]` header replaced: a string pin (basic `"…"` or literal `'…'`) becomes
/// the template's value, an inline table keeps its keys and gets the template's version. `None`
/// when a stale pin is not a one-line `name = …` entry under that header (dotted keys, a
/// `[build-dependencies.name]` table) or its version is not written as a plain quoted string the
/// rewrite can find (escapes): a line the rewrite leaves unchanged is not counted, so the user
/// edits those.
fn replace_stale_pins(text: &str, stale: &[(&str, &str)]) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 64);
    let mut in_table = false;
    let mut replaced = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_table = trimmed == "[build-dependencies]";
        }
        let entry = in_table
            .then(|| trimmed.split_once('='))
            .flatten()
            .and_then(|(key, value)| {
                stale
                    .iter()
                    .find(|(name, _)| key.trim() == *name)
                    .map(|(name, template)| (*name, *template, value.trim()))
            });
        let Some((name, template, value)) = entry else {
            out.push_str(line);
            continue;
        };
        let parsed: toml::Table = format!("v = {template}").parse().ok()?;
        let ours = parsed.get("v").and_then(requirement_of)?;
        let new_value = if value.starts_with('"') || value.starts_with('\'') {
            template.to_owned()
        } else {
            // An inline table: swap only the version string, as a basic or a literal string.
            let table: toml::Table = format!("v = {value}").parse().ok()?;
            let theirs = table.get("v").and_then(requirement_of)?;
            let ours = format!("\"{ours}\"");
            [format!("\"{theirs}\""), format!("'{theirs}'")]
                .iter()
                .find(|quoted| value.contains(quoted.as_str()))
                .map(|quoted| value.replacen(quoted.as_str(), &ours, 1))?
        };
        if new_value == value {
            return None;
        }
        out.push_str(&format!("{name} = {new_value}"));
        if line.ends_with('\n') {
            out.push('\n');
        }
        replaced += 1;
    }
    (replaced == stale.len()).then_some(out)
}

/// The Windows build script plan of every game executable crate of `project`: a crate with a
/// `[package]`, a `src/main.rs` and a `regia` dependency. A project without such crates (or with
/// manifests that do not parse) plans nothing.
fn plan_build_scripts(project: &Path) -> Vec<BuildScriptPlan> {
    let mut plans = Vec::new();
    for dir in GAME_EXECUTABLE_DIRS {
        let root = project.join(dir);
        let Ok(text) = std::fs::read_to_string(root.join("Cargo.toml")) else {
            continue;
        };
        let Ok(manifest) = text.parse::<toml::Table>() else {
            continue;
        };
        let Some(package) = manifest.get("package").and_then(toml::Value::as_table) else {
            continue;
        };
        let links_regia = manifest
            .get("dependencies")
            .and_then(toml::Value::as_table)
            .is_some_and(|deps| deps.contains_key("regia"));
        if !links_regia || !root.join("src/main.rs").is_file() {
            continue;
        }
        let script = root.join("build.rs");
        let custom_build = package
            .get("build")
            .is_some_and(|b| b.as_str() != Some("build.rs"));
        let action = if custom_build {
            BuildScriptAction::UserScript
        } else if script.exists() {
            let existing = std::fs::read_to_string(&script).unwrap_or_default();
            let ours = existing.replace("\r\n", "\n") == regia_templates::WINDOWS_BUILD_SCRIPT;
            let earlier = regia_templates::is_earlier_windows_build_script(&existing);
            match (ours, with_build_dependencies(&text)) {
                (false, Some(_)) if earlier => BuildScriptAction::Update,
                // An earlier engine script is still the engine's: only the manifest needs a hand.
                (false, None) if earlier => BuildScriptAction::Manual,
                (false, _) => BuildScriptAction::UserScript,
                (true, Some(edited)) if edited == text => BuildScriptAction::Current,
                (true, Some(_)) => BuildScriptAction::Dependencies,
                (true, None) => BuildScriptAction::Manual,
            }
        } else {
            match with_build_dependencies(&text) {
                Some(_) => BuildScriptAction::Add,
                None => BuildScriptAction::Manual,
            }
        };
        plans.push(BuildScriptPlan { dir, action });
    }
    plans
}

/// Prints the dry-run line of each build script plan that changes something.
fn print_build_script_plans(plans: &[BuildScriptPlan]) {
    for plan in plans {
        let line = match plan.action {
            BuildScriptAction::Add => format!(
                "{} would be added and {} would get its [build-dependencies] (the Windows exe icon and version info, ADR-2645)",
                plan.script(),
                plan.manifest()
            ),
            BuildScriptAction::Update => format!(
                "{} is an earlier engine's script and would be replaced by the current one (the exe's main-thread stack, ADR-5181)",
                plan.script()
            ),
            BuildScriptAction::Dependencies => {
                format!(
                    "{} would get the build-dependencies of {}",
                    plan.manifest(),
                    plan.script()
                )
            }
            BuildScriptAction::UserScript => format!(
                "{}: your own build script, left alone (copy the Windows resources from a new project's launcher/build.rs if you want them)",
                plan.script()
            ),
            BuildScriptAction::Manual => format!(
                "{}: add {} under [build-dependencies] by hand for the Windows build script",
                plan.manifest(),
                regia_templates::WINDOWS_BUILD_DEPENDENCIES
                    .iter()
                    .map(|(name, value)| format!("`{name} = {value}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            BuildScriptAction::Current => continue,
        };
        eprintln!("  {line}");
    }
}

/// Why `--write` wrote a build script whose manifest needed no edit: an [`BuildScriptAction::Add`]
/// restores the icon and version info (ADR-2645); an [`BuildScriptAction::Update`] brings an
/// earlier engine script up to date (the main-thread stack, ADR-5181).
fn added_script_reason(action: &BuildScriptAction) -> &'static str {
    match action {
        BuildScriptAction::Update => "the exe's main-thread stack, ADR-5181",
        _ => "the Windows exe icon and version info, ADR-2645",
    }
}

/// Applies each build script plan: writes the template's `build.rs` where there is none and
/// rewrites the crate's `Cargo.toml` (with a `.bak`) to add its build-dependencies. The manifest
/// is read again here, so the engine dependency edits written before it are kept. Returns the
/// number of crates changed.
fn apply_build_script_plans(project: &Path, plans: &[BuildScriptPlan]) -> std::io::Result<usize> {
    let mut changed = 0;
    for plan in plans {
        let (add, verb) = match &plan.action {
            BuildScriptAction::Add => (true, "added"),
            BuildScriptAction::Update => (true, "updated"),
            BuildScriptAction::Dependencies => (false, ""),
            BuildScriptAction::Current | BuildScriptAction::UserScript | BuildScriptAction::Manual => {
                continue;
            }
        };
        let current = std::fs::read_to_string(project.join(plan.manifest()))?;
        let Some(manifest) = with_build_dependencies(&current) else {
            eprintln!(
                "  {}: the build-dependencies could not be added; {} not written",
                plan.manifest(),
                plan.script()
            );
            continue;
        };
        if add {
            write_atomic(
                &project.join(plan.script()),
                regia_templates::WINDOWS_BUILD_SCRIPT.as_bytes(),
            )?;
        }
        let backup = if manifest != current {
            replace_with_backup(project, &plan.manifest(), &manifest)?
        } else {
            String::new()
        };
        if add && manifest == current {
            eprintln!(
                "  {verb} {} ({})",
                plan.script(),
                added_script_reason(&plan.action)
            );
            changed += 1;
            continue;
        }
        eprintln!(
            "  {}{}: [build-dependencies] for the Windows icon and version info (backup: {backup})",
            if add {
                format!("{verb} {}, ", plan.script())
            } else {
                String::new()
            },
            plan.manifest(),
        );
        changed += 1;
    }
    Ok(changed)
}

/// The engine settings Cargo reads only from the build root (ADR-14451): the root manifest's
/// `[patch.crates-io]` lines and the root `.cargo/config.toml` `[env]` CXXFLAGS and path remaps.
/// `None` parts are not planned (the directory is not the root of a game that uses the engine).
#[derive(Debug, Default)]
struct RootSettings {
    /// The root `Cargo.toml` patch lines (`Err`: the dependencies could not be read).
    patch: Option<Result<distribution::PatchAddition, String>>,
    /// The root `.cargo/config.toml`.
    config: Option<distribution::root_config::ConfigPlan>,
}

/// True when `project` is the build root of a game on the engine: it has a root `Cargo.toml`, is
/// not an engine tree, and names the engine (or `--engine` moves it).
fn is_game_build_root(args: &UpgradeProjectArgs) -> bool {
    let project = &args.project;
    project.join("Cargo.toml").is_file()
        && !distribution::is_engine_tree(project)
        && (args.engine.is_some() || distribution::read_pin(project).is_ok_and(|pin| !pin.sites.is_empty()))
}

/// Plans [`RootSettings`] for the dry run and `--json`. The root manifest is taken as the engine
/// pin edits of `plan` leave it; `--write` plans again on the files as they are then.
fn plan_root_settings(args: &UpgradeProjectArgs, plan: &EnginePlan) -> RootSettings {
    if !is_game_build_root(args) {
        return RootSettings::default();
    }
    let project = &args.project;
    let root = match plan.edits.iter().find(|edit| edit.file == "Cargo.toml") {
        Some(edit) => Ok(edit.text.clone()),
        None => std::fs::read_to_string(project.join("Cargo.toml")).map_err(|err| err.to_string()),
    };
    let patch = root.and_then(|text| {
        distribution::engine_patch_addition(project, &text, plan.source.as_ref()).map_err(|err| err.message)
    });
    let home = regia_templates::user_home_dir();
    RootSettings {
        patch: Some(patch),
        config: Some(distribution::root_config::plan_cargo_config(
            project,
            home.as_deref(),
        )),
    }
}

/// The warnings of a [`RootSettings`] plan: a registry engine without patch lines, a CXXFLAGS key
/// the game set to another value (kept), and blocks left for a hand edit.
fn root_settings_problems(settings: &RootSettings) -> Vec<Problem> {
    use distribution::PatchAddition;
    use distribution::root_config::{BlockStatus, CxxflagsStatus};
    let mut out = Vec::new();
    match &settings.patch {
        Some(Ok(PatchAddition::Registry)) => out.push(Problem::warning(
            "engine_patch_registry",
            "the engine comes from a registry, which ships no vendor/ tree: Cargo.toml gets no \
             [patch.crates-io] lines and the game builds upstream naga and wgpu-hal (no DX12 shader disk \
             cache, no vendored backend fixes)",
        )),
        Some(Ok(PatchAddition::Manual(why))) => {
            out.push(Problem::warning("engine_patch_manual", why.clone()));
        }
        Some(Err(why)) => out.push(Problem::warning("engine_patch_manual", why.clone())),
        _ => {}
    }
    if let Some(config) = &settings.config {
        let file = distribution::root_config::CARGO_CONFIG;
        for key in &config.cxxflags {
            if let CxxflagsStatus::Differs { found } = &key.status {
                out.push(Problem::warning(
                    "cxxflags_differs",
                    format!(
                        "{file}: {} is \"{found}\", the engine's is \"{}\"; kept (C++ crates may cook \
                         different bytes from the engine's)",
                        key.key, key.value
                    ),
                ));
            }
        }
        if let BlockStatus::Manual(why) = &config.cxxflags_status {
            out.push(Problem::warning("cxxflags_manual", why.clone()));
        }
        if let BlockStatus::Manual(why) = &config.remap_status {
            out.push(Problem::warning("path_remap_manual", why.clone()));
        }
    }
    out
}

/// The `--json` entries of a [`RootSettings`] plan: `engine_patch_table`, `cxxflags_env` and
/// `path_remap`.
fn root_settings_json(settings: &RootSettings) -> Vec<Value> {
    use distribution::PatchAddition;
    let mut out = Vec::new();
    if let Some(patch) = &settings.patch {
        let (status, crates, reason): (&str, Vec<&str>, Option<&str>) = match patch {
            Ok(PatchAddition::Current) => ("current", Vec::new(), None),
            Ok(PatchAddition::Add { crates, .. }) => ("add", crates.clone(), None),
            Ok(PatchAddition::Registry) => ("registry", Vec::new(), None),
            Ok(PatchAddition::Skipped(why)) => ("skipped", Vec::new(), Some(why)),
            Ok(PatchAddition::Manual(why)) | Err(why) => ("manual", Vec::new(), Some(why)),
        };
        out.push(json!({
            "kind": "engine_patch_table",
            "file": "Cargo.toml",
            "status": status,
            "crates": crates,
            "reason": reason,
        }));
    }
    if let Some(config) = &settings.config {
        let file = distribution::root_config::CARGO_CONFIG;
        out.push(json!({
            "kind": "cxxflags_env",
            "file": file,
            "status": config.cxxflags_status.as_str(),
            "keys": config.cxxflags.iter().map(|key| {
                let found = match &key.status {
                    distribution::root_config::CxxflagsStatus::Differs { found } => Some(found),
                    _ => None,
                };
                json!({ "key": key.key, "value": key.value, "status": key.status.as_str(), "found": found })
            }).collect::<Vec<_>>(),
        }));
        out.push(json!({
            "kind": "path_remap",
            "file": file,
            "status": config.remap_status.as_str(),
        }));
    }
    out
}

/// Prints what `--write` would add to the build root.
fn print_root_settings(settings: &RootSettings) {
    use distribution::PatchAddition;
    use distribution::root_config::BlockStatus;
    if let Some(Ok(PatchAddition::Add { crates, .. })) = &settings.patch {
        eprintln!(
            "  Cargo.toml: [patch.crates-io] would gain the engine's {} (ADR-12561)",
            crates.join(", ")
        );
    }
    if let Some(config) = &settings.config {
        let file = distribution::root_config::CARGO_CONFIG;
        if config.cxxflags_status == BlockStatus::Add {
            let added = config
                .cxxflags
                .iter()
                .filter(|k| k.status == distribution::root_config::CxxflagsStatus::Add)
                .count();
            eprintln!("  {file}: [env] would gain {added} engine CXXFLAGS line(s) (ADR-7878)");
        }
        if config.remap_status == BlockStatus::Add {
            eprintln!(
                "  {file}: the privacy path remaps would be added, this home directory last (ADR-10370)"
            );
        }
    }
}

/// Writes the build root settings, planned again on the files as they are now (the engine pin
/// and build-script edits before this may have rewritten the root manifest). `source` is the
/// [`EnginePlan::source`] of this run. The root manifest
/// and an existing config get a `.bak`; a new config is created. Returns the files written.
fn apply_root_settings(args: &UpgradeProjectArgs, source: Option<&EngineSource>) -> std::io::Result<usize> {
    use distribution::PatchAddition;
    if !is_game_build_root(args) {
        return Ok(0);
    }
    let project = &args.project;
    let mut written = 0;
    let root = std::fs::read_to_string(project.join("Cargo.toml"))?;
    match distribution::engine_patch_addition(project, &root, source) {
        Ok(PatchAddition::Add { text, crates }) => {
            let backup = replace_with_backup(project, "Cargo.toml", &text)?;
            eprintln!(
                "  Cargo.toml: [patch.crates-io] gained the engine's {} (backup: {backup})",
                crates.join(", ")
            );
            written += 1;
        }
        Ok(_) => {}
        Err(err) => eprintln!("  Cargo.toml: engine patch lines not added: {}", err.message),
    }
    let home = regia_templates::user_home_dir();
    let config = distribution::root_config::plan_cargo_config(project, home.as_deref());
    if let Some(text) = &config.text {
        let rel = distribution::root_config::CARGO_CONFIG;
        let path = project.join(rel);
        if path.is_file() {
            let backup = replace_with_backup(project, rel, text)?;
            eprintln!("  {rel}: engine root settings added (backup: {backup})");
        } else {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_atomic(&path, text.as_bytes())?;
            eprintln!("  {rel}: created with the engine root settings");
        }
        written += 1;
    }
    Ok(written)
}

fn geometry_graph_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    if bytes.len() > regia_gen::geometry_graph::MAX_ASSET_BYTES {
        return Err("geometry graph asset exceeds byte limit".into());
    }
    let raw: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let version = raw
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or("geometry graph has no valid version")?;
    if version <= regia_gen::geometry_graph::FORMAT_VERSION {
        let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        regia_gen::geometry_graph::Graph::from_json(text).map_err(|e| e.to_string())?;
    }
    Ok(Some(version))
}

fn migrate_geometry_graph(bytes: &[u8], _from: u32) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    regia_gen::geometry_graph::migrate_json(text)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

fn splat_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    if bytes.len() < 12 || &bytes[..8] != b"RGSPLAT\0" {
        return Err("splat_header".into());
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| "splat_header")?);
    if version == regia_asset::gaussian_splats::SPLAT_FORMAT_VERSION {
        regia_asset::gaussian_splats::SplatAsset::decode(bytes).map_err(|e| e.to_string())?;
    }
    Ok(Some(version))
}
fn migrate_gaussian_splat(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from != regia_asset::gaussian_splats::SPLAT_FORMAT_VERSION {
        return Err(format!("no migrator from .gsplat v{from}"));
    }
    regia_asset::gaussian_splats::migrate_splat(bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-7750 (the ADR-7724 (h) fold): a v3 bake upgrades to the early v4 layout (no override
    /// section), and a v4 bake with overrides is already current: the row leaves it byte for byte,
    /// so a second `upgrade-project` changes nothing.
    #[test]
    fn pgout_upgrades_keep_the_override_fold_idempotent() {
        let corpus = |name: &str| {
            std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../regia_agent/tests/fixtures/format-corpus/pgout")
                    .join(name),
            )
            .expect("a pgout corpus fixture")
        };
        let v3 = corpus("v3.bin");
        let up = migrate_pgout(&v3, 3).expect("v3 upgrades");
        assert_eq!(&up[4..8], &4u32.to_le_bytes(), "now version 4");
        let (_, output) = regia_procgen::pgout::decode(&up).expect("loads");
        assert!(output.prefabs.iter().all(|p| p.overrides.is_empty()));
        assert_eq!(migrate_pgout(&up, 4).expect("again"), up, "idempotent");
        let with = corpus("v4-overrides.bin");
        let (_, output) = regia_procgen::pgout::decode(&with).expect("loads");
        assert!(
            output.prefabs.iter().any(|p| !p.overrides.is_empty()),
            "the fixture carries overrides"
        );
        assert_eq!(migrate_pgout(&with, 4).expect("current"), with, "unchanged");
    }

    /// ADR-1816: a symlink planted at the staged name is replaced, not written through.
    #[cfg(unix)]
    #[test]
    fn staged_writes_never_follow_a_planted_symlink() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-staged-link");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep").expect("victim");
        let target = dir.join("level.ron");
        std::os::unix::fs::symlink(&victim, staged_path(&target)).expect("link");
        write_atomic(&target, b"new").expect("write");
        assert_eq!(std::fs::read_to_string(&victim).expect("read"), "keep");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_v1_fracture_set_gains_its_render_meshes_with_a_backup() {
        use regia_asset_pipeline::fracture::{FRACTURE_FORMAT_VERSION, FractureSet};
        let project = regia_test_utils::unique_temp_dir("upgrade_fracture");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let file = assets.join("tetra.fracture.ron");
        let v1 = "(format_version: 1, source_volume: 0.16666667, chunks: [(site: (0.25, 0.25, 0.25), \
                  positions: [(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0), (0.0, 0.0, 1.0)], \
                  indices: [0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3], interior_start: 3, volume: 0.16666667, \
                  centroid: (0.25, 0.25, 0.25), bounds_min: (0.0, 0.0, 0.0), bounds_max: (1.0, 1.0, 1.0), \
                  interior_area: 0.0)], joints: [])";
        std::fs::write(&file, v1).expect("write");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let up = FractureSet::from_ron(&std::fs::read_to_string(&file).expect("read")).expect("loads");
        assert_eq!(up.format_version, FRACTURE_FORMAT_VERSION);
        assert_eq!(up.chunks[0].render.indices.len(), 12);
        assert_eq!(up.chunks[0].render.interior_start, 3);
        let backup = assets.join("tetra.fracture.ron.bak");
        assert_eq!(std::fs::read_to_string(backup).expect("backup"), v1);
        let _ = std::fs::remove_dir_all(&project);
    }

    /// KI-TL-023: the plan phase peeks a bounded prefix (`peek_ron_version_extent`), and a large
    /// `.fracture.ron` (a v1 set followed by megabytes of comment) is still recognized and upgraded.
    #[test]
    fn a_large_v1_fracture_set_is_recognized_through_the_prefix_peek() {
        use regia_asset_pipeline::fracture::{FRACTURE_FORMAT_VERSION, FractureSet};
        let project = regia_test_utils::unique_temp_dir("upgrade_fracture_large");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let file = assets.join("large.fracture.ron");
        let pad = "chunk notes ".repeat(300_000);
        let v1 = format!(
            "(format_version: 1, source_volume: 0.16666667, chunks: [(site: (0.25, 0.25, 0.25), \
             positions: [(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0), (0.0, 0.0, 1.0)], \
             indices: [0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3], interior_start: 3, volume: 0.16666667, \
             centroid: (0.25, 0.25, 0.25), bounds_min: (0.0, 0.0, 0.0), bounds_max: (1.0, 1.0, 1.0), \
             interior_area: 0.0)], joints: [], /* {pad} */)"
        );
        assert!(v1.len() > 3_000_000);
        let (version, read) = regia_core::version::peek_ron_version_extent(&v1).expect("peek");
        assert_eq!(version, 1);
        assert!(read < 64, "the peek read {read} bytes of {}", v1.len());
        std::fs::write(&file, &v1).expect("write");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let up = FractureSet::from_ron(&std::fs::read_to_string(&file).expect("read")).expect("loads");
        assert_eq!(up.format_version, FRACTURE_FORMAT_VERSION);
        let _ = std::fs::remove_dir_all(&project);
    }

    /// SP-43 (ADR-10748): a `.netdemo` v1 recording becomes v2 by its version word, with a backup;
    /// the frames are never rewritten.
    #[test]
    fn a_v1_netdemo_becomes_v2_with_a_backup() {
        let project = regia_test_utils::unique_temp_dir("upgrade_netdemo");
        let demos = project.join("demos");
        std::fs::create_dir_all(&demos).expect("demos");
        let file = demos.join("match.netdemo");
        let v1 = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/netdemo/v1.bin");
        assert_eq!(regia_net::recorder::format::netdemo_file_version(v1), Ok(Some(1)));
        std::fs::write(&file, v1).expect("write");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let up = std::fs::read(&file).expect("read");
        assert_eq!(
            regia_net::recorder::format::netdemo_file_version(&up),
            Ok(Some(regia_net::recorder::format::NETDEMO_FORMAT_VERSION))
        );
        assert_eq!(up[12..], v1[12..], "only the version word changes");
        regia_net::recorder::format::read_whole(&up).expect("the upgraded file reads");
        assert_eq!(
            std::fs::read(demos.join("match.netdemo.bak")).expect("backup"),
            v1
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn a_v1_vehicle_becomes_v2_with_the_simple_drivetrain_and_a_backup() {
        use regia::physics::vehicle_asset::{VEHICLE_FORMAT_VERSION, VehicleAsset};
        use regia::physics::vehicle_drivetrain::Drivetrain;
        let project = regia_test_utils::unique_temp_dir("upgrade_vehicle");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let file = assets.join("car.vehicle.ron");
        let v1 = "// tuned\n(format_version: 1, name: \"car\", config: (max_engine_force: 4200.5))";
        std::fs::write(&file, v1).expect("write");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(
            regia_core::version::peek_ron_version(&text).expect("version"),
            VEHICLE_FORMAT_VERSION
        );
        let up = VehicleAsset::from_ron(&text).expect("loads");
        assert_eq!(up.config.drivetrain, Drivetrain::Simple);
        assert_eq!(up.config.max_engine_force.to_bits(), 4200.5_f32.to_bits());
        let backup = assets.join("car.vehicle.ron.bak");
        assert_eq!(std::fs::read_to_string(backup).expect("backup"), v1);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn a_v2_vehicle_becomes_v3_with_damper_tires_and_a_backup() {
        use regia::physics::vehicle_asset::{VEHICLE_FORMAT_VERSION, VehicleAsset};
        use regia::physics::vehicle_tire::TireModel;
        let project = regia_test_utils::unique_temp_dir("upgrade_vehicle_v2");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let file = assets.join("geared.vehicle.ron");
        let v2 = "(format_version: 2, name: \"geared\", config: (drivetrain: Geared(()), max_steer_angle: 0.4125))";
        std::fs::write(&file, v2).expect("write");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(VEHICLE_FORMAT_VERSION, 4);
        assert_eq!(
            regia_core::version::peek_ron_version(&text).expect("version"),
            VEHICLE_FORMAT_VERSION
        );
        let up = VehicleAsset::from_ron(&text).expect("loads");
        assert!(up.config.wheels.iter().all(|w| w.tire_model == TireModel::Damper));
        assert_eq!(up.config.max_steer_angle.to_bits(), 0.4125_f32.to_bits());
        assert_eq!(Ok(up), VehicleAsset::from_ron(v2));
        let backup = assets.join("geared.vehicle.ron.bak");
        assert_eq!(std::fs::read_to_string(backup).expect("backup"), v2);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn a_mixed_future_level_directory_refuses_before_writing_other_files() {
        let project = regia_test_utils::unique_temp_dir("upgrade_future_level_dir");
        let root = project.join("assets/levels/yard.level.d");
        let old_guid = regia_core::id::Guid::from_u128(0xab);
        let new_guid = regia_core::id::Guid::from_u128(0xcd);
        let mut scene = regia_scene::format::SceneFile::new();
        for guid in [old_guid, new_guid] {
            scene.entities.push(regia_scene::format::SceneEntity {
                guid,
                ..Default::default()
            });
        }
        regia_scene::level_dir::write_level_dir(&root, &scene).expect("write dir");
        let current = regia_scene::format::SCENE_FORMAT_VERSION;
        let mut originals = Vec::new();
        for (guid, version) in [(old_guid, current - 1), (new_guid, current + 1)] {
            let path = root.join(regia_scene::level_dir::entity_rel_path(guid));
            let text = std::fs::read_to_string(&path).expect("entity");
            let text = text.replace(
                &format!("scene_format_version: {current}"),
                &format!("scene_format_version: {version}"),
            );
            std::fs::write(&path, &text).expect("set version");
            originals.push((path, text));
        }
        let cue = project.join("sound.cue.ron");
        let original_cue = "( name: \"kept\", sounds: [] )";
        std::fs::write(&cue, original_cue).expect("cue");
        let result = run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        );
        let error = result.expect_err("future directory must not look like a clean migration");
        assert!(error.to_string().contains("yard.level.d"), "{error}");
        for (path, text) in originals {
            assert_eq!(std::fs::read_to_string(path).expect("unchanged entity"), text);
        }
        assert_eq!(std::fs::read_to_string(cue).expect("unchanged cue"), original_cue);
        assert!(!project.join("sound.cue.ron.bak").exists());
        assert!(!project.join("assets/levels/yard.level.d.bak").exists());
        std::fs::remove_dir_all(project).expect("cleanup");
    }

    #[test]
    fn level_dirs_with_old_files_are_upgraded_in_place_with_a_backup() {
        let project = regia_test_utils::unique_temp_dir("upgrade_level_dir");
        let root = project.join("assets/levels/yard.level.d");
        let mut scene = regia_scene::format::SceneFile::new();
        scene.entities.push(regia_scene::format::SceneEntity {
            guid: regia_core::id::Guid::from_u128(0xab),
            ..Default::default()
        });
        regia_scene::level_dir::write_level_dir(&root, &scene).expect("write dir");
        let entity = root.join(regia_scene::level_dir::entity_rel_path(
            regia_core::id::Guid::from_u128(0xab),
        ));
        let current = regia_scene::format::SCENE_FORMAT_VERSION;
        let text = std::fs::read_to_string(&entity).expect("read");
        std::fs::write(
            &entity,
            text.replace(
                &format!("scene_format_version: {current}"),
                &format!("scene_format_version: {}", current - 1),
            ),
        )
        .expect("age one file");
        let plans = plan_level_dirs(&project).expect("level directories");
        assert_eq!(plans.len(), 1);
        assert!(plans[0].needs_migration(), "{}", plans[0].status());

        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &[],
        )
        .expect("upgrade");
        assert!(project.join("assets/levels/yard.level.d.bak/level.ron").is_file());
        assert_eq!(
            std::fs::read_to_string(&entity).expect("read"),
            text,
            "rewritten at the latest version"
        );
        assert!(!plan_level_dirs(&project).expect("level directories")[0].needs_migration());
        regia_scene::level_dir::read_level_dir(&root).expect("readable");
    }

    /// A level directory with an old post volume and lens in one entity file, that file also one
    /// scene version behind: the plan lists both components under the directory, `--write`
    /// upgrades the directory and then its components, keeps one `.bak` with the original files,
    /// leaves the other entity file alone, and the values survive (spec 83 § 3.3).
    #[test]
    fn level_dir_components_are_listed_and_upgraded_after_the_directory() {
        use super::super::upgrade_components::{PHYSICAL_CAMERA_TYPE_PATH, POST_VOLUME_TYPE_PATH};
        let project = regia_test_utils::unique_temp_dir("upgrade_level_dir_components");
        let root = project.join("assets/levels/hall.level.d");
        let volume_guid = regia_core::id::Guid::from_u128(0xab);
        let plain_guid = regia_core::id::Guid::from_u128(0xcd);
        let raw = |text: &str| {
            ron::value::RawValue::from_boxed_ron(text.to_string().into_boxed_str()).expect("raw ron")
        };
        let mut scene = regia_scene::format::SceneFile::new();
        let mut volume = regia_scene::format::SceneEntity {
            guid: volume_guid,
            ..Default::default()
        };
        volume.components.insert(
            POST_VOLUME_TYPE_PATH.to_string(),
            raw("(format_version: 1, shape: Box(half_extents: (2.0, 3.0, 4.0)), priority: 2)"),
        );
        volume.components.insert(
            PHYSICAL_CAMERA_TYPE_PATH.to_string(),
            raw("(shutter_angle: 0.25)"),
        );
        scene.entities.push(volume);
        scene.entities.push(regia_scene::format::SceneEntity {
            guid: plain_guid,
            ..Default::default()
        });
        regia_scene::level_dir::write_level_dir(&root, &scene).expect("write dir");
        let entity = root.join(regia_scene::level_dir::entity_rel_path(volume_guid));
        let plain = root.join(regia_scene::level_dir::entity_rel_path(plain_guid));
        let current = regia_scene::format::SCENE_FORMAT_VERSION;
        let text = std::fs::read_to_string(&entity).expect("read");
        let aged = text.replace(
            &format!("scene_format_version: {current}"),
            &format!("scene_format_version: {}", current - 1),
        );
        std::fs::write(&entity, &aged).expect("age the file");
        let plain_before = std::fs::read(&plain).expect("read");

        let dirs = plan_level_dirs(&project).expect("level directories");
        let mut files = Vec::new();
        plan_embedded_dirs(&project, &dirs, &mut files);
        let listed: Vec<(&str, u32)> = files.iter().map(|f| (f.format, f.found)).collect();
        assert_eq!(listed, vec![("post-volume", 1), ("physical-camera", 0)]);
        assert!(
            files
                .iter()
                .all(|f| f.path == Path::new("assets/levels/hall.level.d"))
        );

        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &[],
        )
        .expect("upgrade");
        let mut after = Vec::new();
        plan_embedded_dirs(
            &project,
            &plan_level_dirs(&project).expect("level directories"),
            &mut after,
        );
        assert_eq!(after.len(), 2);
        assert!(after.iter().all(|f| !f.needs_migration()), "components current");
        let backup = project.join("assets/levels/hall.level.d.bak");
        assert!(backup.join("level.ron").is_file());
        assert!(
            !project.join("assets/levels/hall.level.d.bak.2").exists(),
            "one backup"
        );
        assert_eq!(
            std::fs::read_to_string(backup.join(regia_scene::level_dir::entity_rel_path(volume_guid)))
                .expect("backup entity"),
            aged,
            "the backup holds the original bytes"
        );
        assert_eq!(std::fs::read(&plain).expect("read"), plain_before, "untouched");

        let (scene, _) = regia_scene::level_dir::read_level_dir(&root).expect("readable");
        let stored = scene
            .entities
            .iter()
            .find(|e| e.guid == volume_guid)
            .expect("entity kept");
        let mut registry = regia_ecs::reflect::TypeRegistry::default();
        regia_render::post_volumes::register_post_volume_types(&mut registry);
        regia_render::register_physical_camera_types(&mut registry);
        let decode = |path: &str| {
            let registration = registry.get_with_type_path(path).expect("registered");
            regia_ecs::serialize::ReflectCodec::new(&registry)
                .from_ron_typed(stored.components[path].get_ron(), registration)
                .expect("decodes")
        };
        let volume = decode(POST_VOLUME_TYPE_PATH)
            .downcast::<regia_render::PostVolume>()
            .expect("a post volume");
        assert_eq!(
            volume.format_version,
            regia_render::post_volumes::POST_VOLUME_FORMAT_VERSION
        );
        assert_eq!(
            volume.shape,
            regia_render::PostVolumeShape::Box {
                half_extents: [2.0, 3.0, 4.0]
            }
        );
        assert_eq!(volume.priority, 2);
        let lens = decode(PHYSICAL_CAMERA_TYPE_PATH)
            .downcast::<regia_render::PhysicalCamera>()
            .expect("a lens");
        assert_eq!(lens.shutter_angle, 0.25);
        assert_eq!(lens.format_version, regia_render::PHYSICAL_CAMERA_FORMAT_VERSION);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn brand_moves_rename_old_names_once_and_never_overwrite() {
        let dir = regia_test_utils::unique_temp_dir("upgrade_brand");
        let names = [("Ferrite.toml", "Regia.toml"), (".ferrite", ".regia")]; // rename-keep
        std::fs::write(dir.join(names[0].0), "[project]\n").expect("manifest");
        std::fs::create_dir_all(dir.join(names[1].0).join("cooked")).expect("state dir");
        let moves = brand_moves(&dir, &names);
        assert_eq!(moves.len(), 2, "{moves:?}");
        apply_brand_moves(&moves).expect("rename");
        assert!(dir.join(names[0].1).is_file());
        assert!(
            dir.join(names[1].1).join("cooked").is_dir(),
            "the directory moves with its contents"
        );
        assert!(brand_moves(&dir, &names).is_empty(), "nothing left to move");
        // An old name next to an existing current one is left alone.
        std::fs::write(dir.join(names[0].0), "old").expect("old manifest again");
        assert!(brand_moves(&dir, &names).is_empty());
        // Names that agree (every pair before the rename) never move.
        assert!(brand_moves(&dir, &[(".regia", ".regia")]).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_moved_state_directory_stays_ignored() {
        let legacy = regia_core::brand::LEGACY_PROJECT_STATE_DIR;
        let current = regia_core::brand::PROJECT_STATE_DIR;
        // The `.gitignore` a project created before the rename has (its template's lines).
        let old = format!("/target\n/{legacy}\n*.bak\n");
        if legacy == current {
            assert_eq!(gitignore_line(&old, legacy, current), None);
            return;
        }
        assert_eq!(gitignore_line(&old, legacy, current), Some(format!("/{current}")));
        assert_eq!(
            gitignore_line(&format!("{legacy}/\n"), legacy, current),
            Some(format!("{current}/"))
        );
        assert_eq!(
            gitignore_line(&format!("{old}/{current}\n"), legacy, current),
            None,
            "already ignored"
        );
        assert_eq!(
            gitignore_line("/target\n", legacy, current),
            None,
            "never ignored"
        );

        let dir = regia_test_utils::unique_temp_dir("upgrade_gitignore");
        std::fs::write(dir.join(".gitignore"), &old).expect("gitignore");
        std::fs::create_dir_all(dir.join(legacy)).expect("state dir");
        let moves = brand_moves(&dir, &brand_names());
        assert_eq!(gitignore_addition(&dir, &moves), Some(format!("/{current}")));
        assert_eq!(gitignore_addition(&dir, &[]), None, "no move, no line");
        // Only the manifest moves (no state directory yet): the new one appears later, ignored.
        std::fs::remove_dir_all(dir.join(legacy)).expect("drop state dir");
        std::fs::write(dir.join(regia_core::brand::LEGACY_MANIFEST_FILE), "[project]\n").expect("manifest");
        let moves = brand_moves(&dir, &brand_names());
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert_eq!(gitignore_addition(&dir, &moves), Some(format!("/{current}")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A replace that cannot read its original is an error the caller propagates with `?`, never
    /// a silent no-op, and it leaves no backup behind.
    #[test]
    fn a_failed_replace_is_an_error_not_silent() {
        let dir = regia_test_utils::unique_temp_dir("upgrade_backup_fail");
        std::fs::create_dir_all(dir.join("dir.ron")).expect("test setup");
        let missing = replace_with_backup(&dir, "missing.ron", "v2");
        assert!(missing.is_err(), "{missing:?}");
        let not_a_file = replace_with_backup(&dir, "dir.ron", "v2");
        assert!(not_a_file.is_err(), "{not_a_file:?}");
        assert!(
            !dir.join("missing.ron").exists(),
            "nothing written over a missing original"
        );
        assert!(!dir.join("missing.ron.bak").exists());
        assert!(!dir.join("dir.ron.bak").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_second_run_keeps_the_first_backup() {
        let dir = regia_test_utils::unique_temp_dir("upgrade_backups");
        std::fs::create_dir_all(&dir).expect("test setup");
        std::fs::write(dir.join("a.ron"), "v1").expect("test setup");
        let first = replace_with_backup(&dir, "a.ron", "v2").expect("first");
        let second = replace_with_backup(&dir, "a.ron", "v3").expect("second");
        let third = replace_with_backup(&dir, "a.ron", "v4").expect("third");
        // The messages name the backup the run actually wrote, not always `.bak` (a rerun lands
        // on `.bak.2`).
        assert_eq!(first, "a.ron.bak");
        assert_eq!(second, "a.ron.bak.2");
        assert_eq!(third, "a.ron.bak.3");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ron.bak")).expect("first backup"),
            "v1"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ron.bak.2")).expect("second"),
            "v2"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ron.bak.3")).expect("third"),
            "v3"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_tag_of_another_engine_is_refused_and_a_tag_with_no_version_only_warns() {
        let source = |tag: &str| EngineSource::Git {
            url: "https://example.com/regia.git".into(),
            tag: tag.into(),
        };
        let severity = |tag: &str| {
            let mut problems = Vec::new();
            check_source(Path::new("."), &source(tag), None, &mut problems);
            problems
                .iter()
                .map(|p| (p.code, p.severity == Severity::Error))
                .collect::<Vec<_>>()
        };
        assert_eq!(severity("v0.1.0"), [("engine_source_version_mismatch", true)]);
        assert_eq!(severity("stable"), [("engine_tag_unverified", false)]);
        assert!(severity(&format!("v{}", engine_version::CURRENT)).is_empty());
    }

    /// The codes of `--engine git:<url>#<tag>` on an engine released under the date tag `running`.
    fn tag_codes(tag: &str, running: Option<&str>) -> Vec<(&'static str, bool)> {
        let source = EngineSource::Git {
            url: "https://example.com/regia.git".into(),
            tag: tag.into(),
        };
        let running = running.map(|tag| SnapshotTag::parse(tag).expect(tag).expect(tag));
        let mut problems = Vec::new();
        check_source(Path::new("."), &source, running, &mut problems);
        problems
            .iter()
            .map(|p| (p.code, p.severity == Severity::Error))
            .collect()
    }

    #[test]
    fn the_running_engines_date_tag_is_accepted() {
        assert!(tag_codes("2026.12.24", Some("2026.12.24")).is_empty());
        assert!(tag_codes("2026.12.24.1", Some("2026.12.24.1")).is_empty());
    }

    #[test]
    fn another_date_tag_is_refused_in_both_directions() {
        for tag in ["2026.12.24", "2027.01.07", "2026.12.31.1"] {
            assert_eq!(
                tag_codes(tag, Some("2026.12.31")),
                [("engine_source_version_mismatch", true)],
                "{tag}"
            );
        }
    }

    #[test]
    fn a_date_tag_on_an_engine_without_one_only_warns() {
        assert_eq!(tag_codes("2026.12.24", None), [("engine_tag_unverified", false)]);
    }

    #[test]
    fn a_malformed_date_tag_is_refused_with_its_own_code() {
        for running in [None, Some("2026.12.24")] {
            for tag in ["2026.13.40", "2026.1.2", "v2026.12.24"] {
                assert_eq!(tag_codes(tag, running), [("engine_tag_invalid", true)], "{tag}");
            }
        }
    }

    #[test]
    fn a_version_tag_is_checked_the_same_on_a_dated_engine() {
        let running = Some("2026.12.24");
        assert_eq!(
            tag_codes("v0.1.0", running),
            [("engine_source_version_mismatch", true)]
        );
        assert_eq!(tag_codes("stable", running), [("engine_tag_unverified", false)]);
        assert!(tag_codes(&format!("v{}", engine_version::CURRENT), running).is_empty());
    }

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp() {
        let dir = regia_test_utils::unique_temp_dir("upgrade_atomic");
        std::fs::create_dir_all(&dir).expect("test setup");
        let file = dir.join("a.level.ron.bak");
        write_atomic(&file, b"one").expect("test setup");
        write_atomic(&file, b"two").expect("test setup");
        assert_eq!(std::fs::read(&file).expect("test setup"), b"two");
        assert!(!staged_path(&file).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reads_ron_version_first() {
        let bytes = b"( format_version: 1, name: \"x\", shader: Standard )";
        assert_eq!(read_ron_version(bytes).expect("version"), 1);

        let bare = b"( version: 2, root: () )";
        assert_eq!(read_ron_version(bare).expect("version"), 2);
    }

    #[test]
    fn reads_named_struct_scene_form() {
        // The published scene files use `SceneFile(...)`; the probe must still find the version.
        let bytes = b"SceneFile( format_version: 1, entities: [], resources: {} )";
        assert_eq!(read_ron_version(bytes).expect("version"), 1);
    }

    #[test]
    fn missing_version_is_an_error() {
        let bytes = b"( name: \"no version here\" )";
        assert!(read_ron_version(bytes).is_err());
    }

    #[test]
    fn reads_binary_header_versions() {
        let mut save = Vec::from(*b"FRTS");
        save.extend_from_slice(&1u32.to_le_bytes());
        assert_eq!(read_binary_version(&save, b"FRTS").expect("save"), 1);

        let mut pak = Vec::from(*b"FPAK");
        pak.extend_from_slice(&1u32.to_le_bytes());
        assert_eq!(read_binary_version(&pak, b"FPAK").expect("pak"), 1);

        assert!(read_binary_version(b"XXXX1234", b"FPAK").is_err(), "bad magic");
    }

    #[test]
    fn implicit_audio_versions_ignore_comments_and_accept_spaced_root_keys() {
        let old = b"( // version: 1 was the old default\n version: 2, name: \"intro\", sounds: [], )";
        let migrated = migrate_cue(old, 2).expect("cue migration");
        let text = std::str::from_utf8(&migrated).expect("utf8");
        assert!(text.contains("// version: 1 was the old default"));
        assert_eq!(read_implicit_v1(&migrated), Ok(regia::audio::CUE_VERSION));
        regia::audio::SoundCueDef::from_ron(text).expect("migrated cue loads");

        let migrated = migrate_music(b"( version : 1, name: \"explore\", bpm: 120.0, stems: [], )", 1)
            .expect("music migration");
        let text = std::str::from_utf8(&migrated).expect("utf8");
        assert_eq!(read_implicit_v1(&migrated), Ok(regia::audio::MUSIC_VERSION));
        regia::audio::MusicDef::from_ron(text).expect("one root version field");
    }

    #[test]
    fn music_version_key_comments_preserve_the_single_root_field() {
        let old = "(version /* retained */ : /* kept */ 1, name: \"legacy\", bpm: 120.0, stems: [])";
        regia::audio::MusicDef::from_ron(old).expect("valid legacy music");
        let migrated = migrate_music(old.as_bytes(), 1).expect("migration");
        let text = std::str::from_utf8(&migrated).expect("utf8");
        assert_eq!(
            text,
            old.replace(" 1,", &format!(" {},", regia::audio::MUSIC_VERSION))
        );
        regia::audio::MusicDef::from_ron(text).expect("one current root version");
    }

    #[test]
    fn malformed_implicit_audio_is_never_classified_or_migrated() {
        for bytes in [
            b"( name: \"truncated\", ".as_slice(),
            b"( version: \"bad\", )",
            b"[1, 2]",
        ] {
            assert!(read_implicit_v1(bytes).is_err());
            assert!(migrate_cue(bytes, 1).is_err());
            assert!(migrate_music(bytes, 1).is_err());
        }
    }

    #[test]
    fn legacy_data_tables_with_block_comments_and_attributes_are_migrated() {
        for prefix in ["/* exported /* nested */ */\n", "#![enable(implicit_some)]\n"] {
            let text = format!("{prefix}[(\"sword\", (damage: 1))]\n");
            assert_eq!(data_table_version(text.as_bytes()), Ok(Some(0)));
            let bytes = migrate_data_table(text.as_bytes(), 0).expect("migration");
            assert_eq!(
                data_table_version(&bytes),
                Ok(Some(regia_asset::data_table::DATA_TABLE_FORMAT_VERSION))
            );
        }
    }

    #[test]
    fn implicit_v1_cue_is_reported_as_v1_and_v2_as_2() {
        assert_eq!(read_implicit_v1(b"( name: \"impact\" )").expect("cue"), 1);
        assert_eq!(
            read_implicit_v1(b"( version: 2, name: \"impact\" )").expect("cue"),
            2
        );
    }

    #[test]
    fn music_v1_migrates_by_stamping_the_version() {
        let old = b"// the combat track\n( name: \"combat\", bpm: 132.0, stems: [] )";
        assert_eq!(read_implicit_v1(old).expect("music"), 1);
        let new = migrate_music(old, 1).expect("migrate");
        let text = String::from_utf8(new).expect("utf8");
        assert!(text.contains("// the combat track"), "{text}");
        assert_eq!(
            read_implicit_v1(text.as_bytes()).expect("music"),
            regia::audio::MUSIC_VERSION
        );
        let def = regia::audio::MusicDef::from_ron(&text).expect("v2 reads");
        assert_eq!(def.version, regia::audio::MUSIC_VERSION);
        assert_eq!(def.name, "combat");
        assert!(migrate_music(b"[1, (2)]", 1).is_err());
    }

    /// A `.vehicleaudio.ron` v1 file keeps its comments and values and gets the current number; one
    /// that already names a v2 field is refused.
    #[test]
    fn vehicleaudio_v1_upgrades_to_current_keeping_comments() {
        let old = "// the family car\n(\n    format_version: 1,\n    name: \"family\",\n    engine: (on_load: \
                   [(rpm: 2000.0, sound: \"placeholder:engine_on_2500\")]), // one recording\n)";
        let new = migrate_vehicle_audio(old.as_bytes(), 1).expect("migrate");
        let text = String::from_utf8(new).expect("utf8");
        assert_eq!(text, old.replace("format_version: 1", "format_version: 2"));
        assert_eq!(
            regia::audio::VehicleAudioDef::from_ron(&text).expect("v2 reads"),
            regia::audio::VehicleAudioDef::from_ron(old).expect("v1 reads")
        );
        let wrong = old.replace(
            "name:",
            "turbo: Some((sound: \"placeholder:turbo\", gain_curve: [(0.0, -60.0), (1.0, 0.0)])),\n    name:",
        );
        let error = migrate_vehicle_audio(wrong.as_bytes(), 1).expect_err("refused");
        assert!(error.contains("version 2 field"), "{error}");
    }

    /// ADR-7226, ADR-10469: an `.audiopatch.ron` v1 file is checked by the loader and re-stamped
    /// at the current patch version, its comments and layout kept; a v1 file that already
    /// uses a v2 field is refused untouched. `migrate_patch` itself is unchanged: `from_ron`
    /// migrates and `bump_ron_version` writes `PATCH_VERSION`.
    #[test]
    fn audiopatch_v1_upgrades_to_current_keeping_comments() {
        let old = "// the hover whine\n(\n    version: 1,\n    name: \"whine\",\n    parameters: [],\n    \
                   layers: [(name: \"w\", sound: Some(\"w.ogg\"))],\n)";
        let new = migrate_patch(old.as_bytes(), 1).expect("migrate");
        let text = String::from_utf8(new).expect("utf8");
        assert_eq!(text, old.replace("version: 1", "version: 4"));
        let def = regia::audio::AudioPatchDef::from_ron(&text).expect("v4 reads");
        assert_eq!(def.version, regia::audio::PATCH_VERSION);
        let wrong = old.replace(
            "sound: Some(\"w.ogg\")",
            "one_shot: Some((sounds: [\"w.ogg\"], trigger: Manual))",
        );
        assert!(
            migrate_patch(wrong.as_bytes(), 1).is_err(),
            "v2 field in a v1 file"
        );
        assert!(migrate_patch(b"[1, (2)]", 1).is_err());
    }

    #[test]
    fn cue_v1_migrates_by_stamping_the_version() {
        let old = b"// kept\n( name: \"impact\", sounds: [] )";
        let new = migrate_cue(old, 1).expect("migrate");
        let text = String::from_utf8(new).expect("utf8");
        assert!(text.starts_with("// kept\n("), "{text}");
        // The migration leaves the file at the current cue version (ADR-16443).
        assert_eq!(
            read_implicit_v1(text.as_bytes()).expect("cue"),
            regia::audio::CUE_VERSION
        );
        assert!(text.contains("name: \"impact\""));
    }

    /// ADR-1697: a v2 cue (it already has a `version` field) is re-stamped in place, comments kept.
    #[test]
    fn cue_v2_migrates_by_rewriting_the_version_number() {
        let old = b"// kept\n( version: 2, name: \"impact\", sounds: [] )";
        let new = migrate_cue(old, 2).expect("migrate");
        let text = String::from_utf8(new).expect("utf8");
        assert_eq!(
            text,
            format!(
                "// kept\n( version: {}, name: \"impact\", sounds: [] )",
                regia::audio::CUE_VERSION
            )
        );
        assert_eq!(
            read_implicit_v1(text.as_bytes()).expect("cue"),
            regia::audio::CUE_VERSION
        );
    }

    #[test]
    fn cue_migration_ignores_parens_in_comments_and_finds_the_root() {
        let old = "/* a (note) */ // (more)\nSoundCueDef( name: \"a(b\", sounds: [] ) // tail (x)";
        let new = migrate_cue(old.as_bytes(), 1).expect("migrate");
        let text = String::from_utf8(new).expect("utf8");
        let want = regia::audio::CUE_VERSION;
        assert!(
            text.contains(&format!("SoundCueDef(\n    version: {want},")),
            "{text}"
        );
        assert!(text.starts_with("/* a (note) */ // (more)\n"), "{text}");
        assert!(regia_core::version::peek_ron_version(&text).is_ok_and(|v| v == want));
        assert!(migrate_cue(b"[1, (2)]", 1).is_err());
    }

    #[test]
    fn animgraph_v1_upgrades_to_the_current_version() {
        let formats = formats();
        let anim = formats.iter().find(|f| f.name == "animgraph").expect("animgraph");
        assert_eq!(anim.current, regia_animation::ANIMGRAPH_FORMAT_VERSION);
        let v1 = br#"(format_version: 1, parameters: [("Speed", Float(0.0))], root: Clip((clip: "Run", looping: true, speed: 1.0, sync_group: None)))"#;
        let out = (anim.migrate)(v1, 1).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains(&format!("format_version: {}", anim.current)),
            "{text}"
        );
    }

    #[test]
    fn behavior_tree_v1_upgrades_with_a_byte_exact_backup_and_is_not_planned_twice() {
        let project = regia_test_utils::unique_temp_dir("upgrade-bt-reactive");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let file = assets.join("guard.bt.ron");
        let v1 = "// guard\n(\n    root: 0,\n    nodes: [\n        (name: \"ready\", kind: condition, children: [], key: \"ready\", seconds: 0.0, times: None, task: \"\", policy: require_all),\n    ],\n)\n";
        std::fs::write(&file, v1).expect("v1");
        let formats = formats();
        let before = plan_with(&project, &formats).expect("plan");
        assert_eq!(before.len(), 1);
        assert_eq!(
            (before[0].format, before[0].found, before[0].current),
            ("bt", 1, 2)
        );
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats,
        )
        .expect("upgrade");
        let migrated = std::fs::read_to_string(&file).expect("v2");
        assert_eq!(
            migrated,
            regia_ai::migrate_bt_ron(v1).expect("expected migration")
        );
        assert_eq!(
            std::fs::read_to_string(assets.join("guard.bt.ron.bak")).expect("backup"),
            v1
        );
        let mut old = regia_ai::bt_edit::parse_bt_ron(v1).expect("old definition");
        old.format_version = 2;
        assert_eq!(
            regia_ai::bt_edit::parse_bt_ron(&migrated).expect("new definition"),
            old
        );
        let after = plan_with(&project, &formats).expect("second plan");
        assert_eq!(after.len(), 1);
        assert_eq!((after[0].found, after[0].current), (2, 2));
        std::fs::remove_dir_all(&project).expect("cleans project");
    }

    /// ADR-8900 (format batch 2): `.logic.ron` and `.uianim.ron` v1 upgrade to v2 by rewriting only
    /// the version number (a uianim file without the field is re-saved at v2); the files load with
    /// the same meaning; a second `--write` changes no byte; the loaders still check the file.
    #[test]
    fn logic_and_uianim_v1_upgrade_to_v2_and_a_second_write_changes_nothing() {
        let project = regia_test_utils::unique_temp_dir("upgrade-logic-uianim-v2");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let logic_v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/logic/v1.ron");
        let uianim_v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/uianim/v1.ron");
        let bare = "// no version field\n(animations: { \"a\": (tracks: [(property: \"opacity\", keys: [(time: 0.0, value: 1.0)])]) })\n";
        std::fs::write(assets.join("door.logic.ron"), logic_v1).expect("logic");
        std::fs::write(assets.join("hud.uianim.ron"), uianim_v1).expect("uianim");
        std::fs::write(assets.join("bare.uianim.ron"), bare).expect("bare");
        let formats = formats();
        let before = plan_with(&project, &formats).expect("plan");
        let mut found: Vec<(&str, u32, u32)> =
            before.iter().map(|p| (p.format, p.found, p.current)).collect();
        found.sort_unstable();
        let logic_cur = regia_ai::logic::LOGIC_FORMAT_VERSION;
        assert_eq!(
            found,
            [("logic", 1, logic_cur), ("uianim", 1, 2), ("uianim", 1, 2)]
        );
        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats).expect("upgrade");
        let read = |name: &str| std::fs::read_to_string(assets.join(name)).expect("reads");
        let (logic, hud, bare_out) = (
            read("door.logic.ron"),
            read("hud.uianim.ron"),
            read("bare.uianim.ron"),
        );
        assert_eq!(
            logic,
            logic_v1.replacen("format_version: 1", &format!("format_version: {logic_cur}"), 1),
            "only the number changed"
        );
        assert_eq!(
            hud,
            uianim_v1.replacen("format_version: 1", "format_version: 2", 1),
            "only the number changed"
        );
        assert!(bare_out.contains("format_version: 2"), "{bare_out}");
        assert_eq!(
            regia_ai::LogicGraphDef::from_ron(&logic).expect("v2 loads"),
            regia_ai::LogicGraphDef::from_ron(logic_v1).expect("v1 loads")
        );
        let lib = |t: &str| regia_ui::anim_timeline::UiAnimLibrary::from_ron(t).expect("loads");
        assert_eq!(lib(&hud), lib(uianim_v1));
        assert_eq!(lib(&bare_out), lib(bare));
        // Idempotent: the second run plans nothing and rewrites no byte.
        let after = plan_with(&project, &formats).expect("second plan");
        assert!(
            after.iter().all(|p| p.found == p.current),
            "nothing left to migrate"
        );
        run_with(&args, &formats).expect("second upgrade");
        assert_eq!(read("door.logic.ron"), logic);
        assert_eq!(read("hud.uianim.ron"), hud);
        assert_eq!(read("bare.uianim.ron"), bare_out);
        // The loaders still check what they rewrite.
        assert!(migrate_logic(b"(format_version: 1, rules: [(name: \"\", event: Wobble)])", 1).is_err());
        assert!(migrate_uianim(b"(format_version: 1, animations: { \"a\": (tracks: []) })", 1).is_err());
        assert!(
            migrate_logic(b"(format_version: 1)", 7).is_err(),
            "no step from v7"
        );
        std::fs::remove_dir_all(&project).expect("cleans project");
    }

    /// ADR-1645: a v1 montage re-saves at v2 with the same content.
    #[test]
    fn montage_v1_upgrades_to_v2() {
        let formats = formats();
        let montage = formats.iter().find(|f| f.name == "montage").expect("montage");
        assert_eq!(montage.current, 2);
        let v1 = br#"(format_version: 1, name: "m", tracks: [(slot: "s", segments: [(clip: "c")])])"#;
        let out = (montage.migrate)(v1, 1).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("format_version: 2"), "{text}");
    }

    /// ADR-16722: a v1 spring setup re-saves at v2 with the same content, a v1 file that already uses a
    /// v2 field is refused, and a v2 file keeps its optional fields.
    #[test]
    fn spring_v1_upgrades_to_v2_and_v2_keeps_its_optional_fields() {
        let formats = formats();
        let spring = formats.iter().find(|f| f.name == "spring").expect("spring");
        assert_eq!(spring.current, 2);
        let document = |version: u32, fields: &str| {
            format!(
                r#"(format_version: {version}, chains: [(name: "c", joints: ["a", "b"], stiffness: 0.25{fields})])"#
            )
        };
        let load = |text: &str| regia_animation::SpringBoneSetup::from_ron_str(text);

        let old = document(1, "");
        let text = String::from_utf8((spring.migrate)(old.as_bytes(), 1).expect("migrate")).expect("utf8");
        assert!(text.contains("format_version: 2"), "{text}");
        assert_eq!(
            load(&old).expect("v1 loads").chains,
            load(&text).expect("v2 loads").chains
        );
        for field in [
            ", stretch: 0.1",
            ", root_travel: 0.02",
            ", tuning: Some((frequency_hz: 4.0, damping_ratio: 0.2))",
            r#", joint_limits: [(joint: "a", cone_half_angle: Some(0.5))]"#,
        ] {
            assert!(
                (spring.migrate)(document(1, field).as_bytes(), 1).is_err(),
                "{field}"
            );
            assert!(load(&document(2, field)).is_ok(), "{field}");
        }
    }

    /// ADR-7586: `<map>.viscells.ron` is a known v1 format: a file without `version` is v1 (current,
    /// nothing to do), a newer one is reported, and an unreadable one is an error, never "v1".
    #[test]
    fn upgrade_project_knows_viscells_v1() {
        let formats = formats();
        let viscells = formats
            .iter()
            .find(|f| f.name == "viscells")
            .expect("viscells row");
        assert_eq!(viscells.suffixes, &[".viscells.ron"]);
        assert_eq!(viscells.current, regia_render::viscells::VISCELLS_FORMAT_VERSION);
        assert_eq!(viscells_file_version(b"(cells: [])").expect("version"), Some(1));
        assert_eq!(
            viscells_file_version(b"(version: 2, cells: [])").expect("version"),
            Some(2)
        );
        assert!(viscells_file_version(b"not ron at all [").is_err());
    }

    /// ADR-8512: `.hoverhull.ron` is a known v1 format. A current file needs no rewrite, a newer
    /// one is reported, and text that is not a map is an error.
    #[test]
    fn upgrade_project_knows_hoverhull() {
        let formats = formats();
        let hull = formats
            .iter()
            .find(|f| f.name == "hoverhull")
            .expect("hoverhull row");
        assert_eq!(hull.suffixes, &[".hoverhull.ron"]);
        assert_eq!(
            hull.current,
            regia::framework::det_hover::HOVERHULL_FORMAT_VERSION
        );
        let v1 = b"(\n    format_version: 1,\n    name: \"default\",\n)\n";
        assert_eq!(read_ron_version(v1).expect("v1"), 1);
        assert_eq!(
            read_ron_version(b"(format_version: 2, name: \"x\")").expect("v2"),
            2
        );
        assert!(read_ron_version(b"not ron at all [").is_err());
        assert!((hull.migrate)(v1, 0).is_err());
    }

    /// ADR-8694, spec 124 § 18: `.rules.ron` v2 is a known format. A v1 file is rewritten by its
    /// version number only, a current v2 file passes unchanged after its check, a newer one is
    /// refused naming its version, and a file whose check fails is an error.
    #[test]
    fn upgrade_project_knows_rules_ron() {
        let formats = formats();
        let rules = formats
            .iter()
            .find(|f| f.name == "rules-ron")
            .expect("rules-ron row");
        assert_eq!(rules.suffixes, &[".rules.ron"]);
        assert_eq!(
            rules.current,
            regia::framework::rules::ruleset::RULES_RON_FORMAT_VERSION
        );
        let v1 = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/rules-ron/v1.ron");
        assert_eq!(read_ron_version(v1).expect("v1"), 1);
        let migrated = String::from_utf8((rules.migrate)(v1, 1).expect("v1 migrates")).expect("utf-8");
        assert_eq!(
            migrated,
            String::from_utf8(v1.to_vec()).expect("utf-8").replacen(
                "format_version: 1",
                "format_version: 2",
                1
            ),
            "the number only, every other byte kept"
        );
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("v2 after the step"),
            2
        );
        assert_eq!(
            (rules.migrate)(migrated.as_bytes(), 2).expect("v2 stays"),
            migrated.into_bytes(),
            "a second run changes nothing"
        );
        let v3 = b"(format_version: 3, id: \"x\", skeleton: \"ctf\")";
        assert_eq!(read_ron_version(v3).expect("v3"), 3);
        let err = (rules.migrate)(v3, 3).expect_err("v3 is refused");
        assert!(err.contains("no migrator from rules.ron v3"), "{err}");
        let bad = b"(format_version: 1, id: \"Bad Id\", skeleton: \"ctf\")";
        assert!(
            (rules.migrate)(bad, 1)
                .expect_err("bad id")
                .contains("ruleset_invalid")
        );
    }

    /// ADR-8630: `.bike.ron` is a known v1 format. A current file needs no rewrite, a newer one is
    /// reported, and the v1 migrator writes the canonical text.
    #[test]
    fn upgrade_project_knows_bike() {
        let formats = formats();
        let bike = formats.iter().find(|f| f.name == "bike").expect("bike row");
        assert_eq!(bike.suffixes, &[".bike.ron"]);
        assert_eq!(
            bike.current,
            regia::physics::vehicle_bike::asset::BIKE_FORMAT_VERSION
        );
        let v1 = b"(\n    format_version: 1,\n    name: \"city\",\n)\n";
        assert_eq!(read_ron_version(v1).expect("v1"), 1);
        assert_eq!(
            read_ron_version(b"(format_version: 2, name: \"x\")").expect("v2"),
            2
        );
        assert!((bike.migrate)(v1, 0).is_err());
    }

    /// Spec 104 § 4 (format batch 3): a `.riggraph.ron` v1 file is recognized as `rig-graph`,
    /// listed up to date and left byte for byte by `--write` (no backup); the editor-only
    /// `.riggraph.layout.ron` sidecar is not claimed; the registry's step checks a v1 file (an
    /// invalid one is refused with its code) and refuses any other version with
    /// `no migrator from riggraph.ron vN`.
    #[test]
    fn upgrade_project_recognizes_riggraph_v1() {
        let formats = formats();
        let row = formats
            .iter()
            .find(|f| f.name == "rig-graph")
            .expect("rig-graph row");
        assert_eq!(row.suffixes, &[".riggraph.ron"]);
        assert_eq!(row.current, regia_animation::rig_graph::RIGGRAPH_FORMAT_VERSION);
        assert_eq!(row.current, 1);

        let v1: &[u8] = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/rig-graph/v1.ron");
        assert_eq!(read_ron_version(v1).expect("v1"), 1);
        assert_eq!(
            (row.migrate)(v1, 1).expect("v1 checks"),
            v1,
            "a v1 file is left byte for byte"
        );

        let text = std::str::from_utf8(v1).expect("utf-8");
        let v2 = text.replacen("format_version: 1", "format_version: 2", 1);
        assert_eq!(read_ron_version(v2.as_bytes()).expect("v2"), 2);
        let err = (row.migrate)(v2.as_bytes(), 2).expect_err("v2 is refused");
        assert!(err.contains("no migrator from riggraph.ron v2"), "{err}");
        let v0 = text.replacen("format_version: 1", "format_version: 0", 1);
        let err = (row.migrate)(v0.as_bytes(), 0).expect_err("v0 is refused");
        assert!(err.contains("no migrator from riggraph.ron v0"), "{err}");
        // A v1 file the loader refuses is not passed through as "checked".
        let unknown = text.replacen("mirror:", "mirrror:", 1);
        assert!(
            (row.migrate)(unknown.as_bytes(), 1).is_err(),
            "an unknown field is refused"
        );

        let dir = regia_test_utils::unique_temp_dir("upgrade-riggraph");
        let rigs = dir.join("rigs");
        std::fs::create_dir_all(&rigs).expect("rigs dir");
        std::fs::write(rigs.join("hero.riggraph.ron"), v1).expect("v1 file");
        let layout = b"(format_version: 1, order: [])";
        std::fs::write(rigs.join("hero.riggraph.layout.ron"), layout).expect("layout file");
        std::fs::write(rigs.join("next.riggraph.ron"), v2.as_bytes()).expect("v2 file");

        let plan = plan_with(&dir, &formats).expect("plan");
        let rows: Vec<(String, u32, u32)> = plan
            .iter()
            .filter(|p| p.format == "rig-graph")
            .map(|p| (p.path.to_string_lossy().replace('\\', "/"), p.found, p.current))
            .collect();
        assert_eq!(
            rows,
            [
                ("rigs/hero.riggraph.ron".to_string(), 1, 1),
                ("rigs/next.riggraph.ron".to_string(), 2, 1),
            ]
        );
        assert!(
            plan.iter().all(|p| !p.path.to_string_lossy().contains("layout")),
            "the layout sidecar is editor-only, not a registry format"
        );
        let hero = plan
            .iter()
            .find(|p| p.path.ends_with("hero.riggraph.ron"))
            .expect("hero");
        assert_eq!(hero.status(), "up to date");
        let next = plan
            .iter()
            .find(|p| p.path.ends_with("next.riggraph.ron"))
            .expect("next");
        assert!(!next.needs_migration());
        assert!(next.status().contains("newer"), "{}", next.status());

        std::fs::remove_file(rigs.join("next.riggraph.ron")).expect("drop v2");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats).expect("--write with a current rig graph");
        assert_eq!(std::fs::read(rigs.join("hero.riggraph.ron")).expect("hero"), v1);
        assert_eq!(
            std::fs::read(rigs.join("hero.riggraph.layout.ron")).expect("layout"),
            layout
        );
        assert!(!rigs.join("hero.riggraph.ron.bak").exists());
    }

    /// Spec 103 § 15.2 (format batch 3, ADR-10868): a `.netdemoset.ron` v1 file is recognized as `netdemo-set`, checked
    /// and left byte for byte; a v2 file is listed as newer and its step refuses it with `no migrator`.
    #[test]
    fn upgrade_project_recognizes_netdemo_set_v1() {
        let formats = formats();
        let row = formats
            .iter()
            .find(|f| f.name == "netdemo-set")
            .expect("netdemo-set row");
        assert_eq!(row.suffixes, &[".netdemoset.ron"]);
        assert_eq!(row.current, 1);

        let v1: &[u8] =
            include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/netdemo-set/v1.ron");
        assert_eq!(read_ron_version(v1).expect("v1"), 1);
        assert_eq!(
            (row.migrate)(v1, 1).expect("v1 checks"),
            v1,
            "a v1 file is left byte for byte"
        );
        let text = std::str::from_utf8(v1).expect("utf-8");
        let v2 = text.replacen("format_version: 1", "format_version: 2", 1);
        assert_eq!(read_ron_version(v2.as_bytes()).expect("v2"), 2);
        let err = (row.migrate)(v2.as_bytes(), 2).expect_err("v2 is refused");
        assert!(err.contains("no migrator from netdemoset.ron v2"), "{err}");
        let unknown = text.replacen("level:", "lvl: \"x\",\n            level:", 1);
        assert!(
            (row.migrate)(unknown.as_bytes(), 1).is_err(),
            "an unknown field is refused"
        );

        let dir = regia_test_utils::unique_temp_dir("upgrade-netdemoset");
        let demos = dir.join("demos");
        std::fs::create_dir_all(&demos).expect("demos dir");
        std::fs::write(demos.join("match.netdemoset.ron"), v1).expect("v1 file");
        std::fs::write(demos.join("next.netdemoset.ron"), v2.as_bytes()).expect("v2 file");
        let plan = plan_with(&dir, &formats).expect("plan");
        let rows: Vec<(String, u32, u32)> = plan
            .iter()
            .filter(|p| p.format == "netdemo-set")
            .map(|p| (p.path.to_string_lossy().replace('\\', "/"), p.found, p.current))
            .collect();
        assert_eq!(
            rows,
            [
                ("demos/match.netdemoset.ron".to_string(), 1, 1),
                ("demos/next.netdemoset.ron".to_string(), 2, 1),
            ]
        );
        let next = plan
            .iter()
            .find(|p| p.path.ends_with("next.netdemoset.ron"))
            .expect("next");
        assert!(!next.needs_migration());
        assert!(next.status().contains("newer"), "{}", next.status());
        std::fs::remove_file(demos.join("next.netdemoset.ron")).expect("drop v2");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats).expect("--write with a current set");
        assert_eq!(
            std::fs::read(demos.join("match.netdemoset.ron")).expect("set"),
            v1
        );
        assert!(!demos.join("match.netdemoset.ron.bak").exists());
    }

    /// ADR-8639 / ADR-16594: current terrain source descriptors (raster v2, tiles v1) are listed
    /// and left byte for byte on `--write` (nothing to migrate, no backup); a newer file reports
    /// its own version (the key is read before the typed parse, so an unknown field does not hide
    /// it), and a file without the key is an error, never "v1".
    #[test]
    fn upgrade_project_lists_terrain_source_descriptors_at_v1_and_leaves_them() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-source-descriptors");
        let terrain = dir.join("maps/basin");
        std::fs::create_dir_all(&terrain).expect("terrain dir");
        let raster = br#"{"raster_descriptor":2,"spacing_m":[1.0,1.0],"registration":"center","missing_data":"refuse"}"#;
        let tiles = br#"{"terrain_source_tiles":1,"grid":{"cols":3,"rows":2,"cell_m":1.0,"sample0_m":[0.0,0.0]},"units":{"meters_per_count":0.01,"zero_counts":0},"tiles":[{"path":"a.png","origin":[0,0],"size":[3,2]}]}"#;
        std::fs::write(terrain.join("heightfield.raster.json"), raster).expect("raster");
        std::fs::write(terrain.join("heightfield.tiles.json"), tiles).expect("tiles");

        let plan = plan_with(&dir, &formats()).expect("plan");
        let found = |format: &str| -> Vec<(String, u32, u32)> {
            plan.iter()
                .filter(|p| p.format == format)
                .map(|p| (p.path.to_string_lossy().replace('\\', "/"), p.found, p.current))
                .collect()
        };
        assert_eq!(
            found("terrain-raster-descriptor"),
            [("maps/basin/heightfield.raster.json".to_string(), 2, 2)]
        );
        assert_eq!(
            found("terrain-source-tiles"),
            [("maps/basin/heightfield.tiles.json".to_string(), 1, 1)]
        );
        assert!(plan.iter().all(|p| !p.needs_migration()));

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write with only current descriptors");
        assert_eq!(
            std::fs::read(terrain.join("heightfield.raster.json")).expect("raster"),
            raster
        );
        assert_eq!(
            std::fs::read(terrain.join("heightfield.tiles.json")).expect("tiles"),
            tiles
        );
        assert!(!terrain.join("heightfield.raster.json.bak").exists());
        assert!(!terrain.join("heightfield.tiles.json.bak").exists());

        assert_eq!(
            terrain_raster_descriptor_version(br#"{"raster_descriptor":3,"later":true}"#).expect("probe"),
            Some(3)
        );
        assert_eq!(
            terrain_source_tiles_version(br#"{"terrain_source_tiles":2,"later":true}"#).expect("probe"),
            Some(2)
        );
        assert!(terrain_raster_descriptor_version(br#"{"spacing_m":[1.0,1.0]}"#).is_err());
        assert!(terrain_source_tiles_version(b"not json").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-16594: a v1 `heightfield.raster.json` upgrades to v2 with `missing_data: "refuse"`,
    /// keeps a `.bak` of the original bytes, is idempotent on a second `--write`, and a v3
    /// descriptor is refused.
    #[test]
    fn kib_terrain_import_spacing_upgrades_raster_descriptor_v1_to_v2() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-raster-v1-to-v2");
        let terrain = dir.join("maps/ridge");
        std::fs::create_dir_all(&terrain).expect("terrain dir");
        let v1 = br#"{"raster_descriptor":1,"spacing_m":[2.0,0.5],"row0":"north","registration":"edge","origin_m":[10.0,-4.0],"nodata_counts":65535}"#;
        let path = terrain.join("heightfield.raster.json");
        std::fs::write(&path, v1).expect("write v1");

        let plan = plan_with(&dir, &formats()).expect("plan");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].format, "terrain-raster-descriptor");
        assert_eq!(plan[0].found, 1);
        assert_eq!(plan[0].current, 2);
        assert!(plan[0].needs_migration());

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("upgrade v1 to v2");
        let migrated = std::fs::read(&path).expect("read migrated");
        let parsed = regia_terrain::source::RasterDescriptor::from_json(
            &migrated,
            regia_terrain::source::ImportLimits::default(),
        )
        .expect("v2 parses");
        assert_eq!(parsed.version, 2);
        assert_eq!(parsed.spacing_m, [2.0, 0.5]);
        assert_eq!(parsed.origin_m, Some([10.0, -4.0]));
        assert_eq!(parsed.nodata_counts, Some(65535));
        assert_eq!(
            parsed.missing_data,
            regia_terrain::source::MissingDataPolicy::Refuse
        );
        assert_eq!(
            std::fs::read(terrain.join("heightfield.raster.json.bak")).expect("backup"),
            v1
        );

        let after_plan = plan_with(&dir, &formats()).expect("plan after");
        assert!(after_plan.iter().all(|p| !p.needs_migration()));
        run_with(&args, &formats()).expect("second --write is a no-op");
        assert_eq!(std::fs::read(&path).expect("unchanged"), migrated);

        // A future v3 file is planned as newer, skipped untouched by run_with, and refused by
        // both the migrator and the reader.
        let future = dir.join("maps/future");
        std::fs::create_dir_all(&future).expect("future dir");
        let v3 = br#"{"raster_descriptor":3,"spacing_m":[1.0,1.0],"registration":"center","later":true}"#;
        let v3_path = future.join("heightfield.raster.json");
        std::fs::write(&v3_path, v3).expect("write v3");
        let v3_plan = plan_with(&dir, &formats()).expect("plan with v3");
        let v3_entry = v3_plan
            .iter()
            .find(|p| p.path.ends_with("maps/future/heightfield.raster.json"))
            .expect("v3 planned");
        assert_eq!(v3_entry.found, 3);
        assert_eq!(v3_entry.current, 2);
        assert!(!v3_entry.needs_migration());
        assert!(v3_entry.status().contains("newer than engine"));
        run_with(&args, &formats()).expect("run_with skips newer v3");
        assert_eq!(std::fs::read(&v3_path).expect("v3 untouched"), v3);
        assert!(!future.join("heightfield.raster.json.bak").exists());
        assert!(migrate_terrain_raster_descriptor(v3, 3).is_err());
        let err = regia_terrain::source::RasterDescriptor::from_json(
            v3,
            regia_terrain::source::ImportLimits::default(),
        )
        .expect_err("v3 must be refused by reader");
        assert_eq!(err.code(), "terrain_raster_version");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-1595: a v1 holes file (no `version` field) re-saves at v2 with the same shapes.
    #[test]
    fn holes_v1_upgrades_to_v2() {
        let formats = formats();
        let holes = formats.iter().find(|f| f.name == "terrain-holes").expect("holes");
        let v1 = b"(shapes: [rect(center: (1.0, 2.0), half_extents: (3.0, 4.0), rotation_radians: 0.0)])";
        assert_eq!(holes_file_version(v1).expect("version"), Some(1));
        let out = (holes.migrate)(v1, 1).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("version: 2"), "{text}");
        assert_eq!(holes_file_version(text.as_bytes()).expect("version"), Some(2));
        let mask = regia_terrain::HolesMask::from_holes_ron(&text).expect("v2 loads");
        assert_eq!(mask.shapes.len(), 1);
        assert!(mask.named.is_empty());
    }

    #[test]
    fn material_v2_upgrades_to_v3_with_glass_defaults() {
        let formats = formats();
        let material = formats.iter().find(|f| f.name == "material").expect("material");
        let v2 = br#"(
            format_version: 2,
            shader: Standard,
            base: (roughness: 0.4),
            hard_surface: (),
        )"#;
        let out = (material.migrate)(v2, 2).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        let current = format!("format_version: {}", regia_asset::MATERIAL_FORMAT_VERSION);
        assert!(text.contains(&current), "{text}");
        assert!(text.contains("emissive_strength: 1.0"), "{text}");
        assert!(text.contains("orm_packed: true"), "{text}");
        assert!(text.contains("alpha_cutoff: 0.5"), "{text}");
        assert!(
            !text.contains("transmission"),
            "no transmission block on an opaque v2 material: {text}"
        );
    }

    #[test]
    fn material_v4_upgrades_to_v5_with_the_default_weather() {
        let formats = formats();
        let material = formats.iter().find(|f| f.name == "material").expect("material");
        let v4 = br#"(
            format_version: 4,
            shader: Standard,
            base: (roughness: 0.8),
            thin_film: (factor: 0.5),
        )"#;
        let out = (material.migrate)(v4, 4).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        let current = format!("format_version: {}", regia_asset::MATERIAL_FORMAT_VERSION);
        assert!(text.contains(&current), "{text}");
        assert!(text.contains("factor: 0.5"), "the film is kept: {text}");
        assert!(
            !text.contains("weather"),
            "the default response writes no block: {text}"
        );
    }

    #[test]
    fn material_v8_upgrades_to_v9_without_weathering() {
        let formats = formats();
        let material = formats.iter().find(|f| f.name == "material").expect("material");
        let v8 = br#"(
            format_version: 8,
            shader: Standard,
            base: (roughness: 0.8),
            sheen: (color: (0.2, 0.1, 0.1), roughness: 0.5),
        )"#;
        let out = (material.migrate)(v8, 8).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        let current = format!("format_version: {}", regia_asset::MATERIAL_FORMAT_VERSION);
        assert!(text.contains(&current), "{text}");
        assert!(text.contains("sheen"), "the sheen block is kept: {text}");
        assert!(
            !text.contains("weathering") && !text.contains("bent_normal"),
            "an unweathered material writes neither field: {text}"
        );
    }

    #[test]
    fn material_v1_upgrades_to_current() {
        let formats = formats();
        let material = formats.iter().find(|f| f.name == "material").expect("material");
        assert_eq!(material.current, regia_asset::MATERIAL_FORMAT_VERSION);
        let v1 = br#"(
            format_version: 1,
            shader: Standard,
            base: (),
        )"#;
        let out = (material.migrate)(v1, 1).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        let current = format!("format_version: {}", regia_asset::MATERIAL_FORMAT_VERSION);
        assert!(text.contains(&current), "{text}");
        assert!(text.contains("ior: 1.5"), "{text}");
        assert!(text.contains("multi_scatter: true"), "{text}");
        assert!(text.contains("specular_occlusion: true"), "{text}");
    }

    #[test]
    fn material_v7_spring_v1_and_motiondb_v2_upgrade_to_current() {
        let formats = formats();

        let material = formats.iter().find(|f| f.name == "material").expect("material");
        let v7 = br#"(
            format_version: 7,
            shader: Standard,
            base: (roughness: 0.2),
            transmission: (factor: 0.9),
            transmission_roughness: 0.35,
        )"#;
        let out = String::from_utf8((material.migrate)(v7, 7).expect("migrate material")).expect("utf8");
        assert!(
            out.contains(&format!(
                "format_version: {}",
                regia_asset::MATERIAL_FORMAT_VERSION
            )),
            "{out}"
        );
        assert!(out.contains("transmission_roughness: Some(0.35)"), "{out}");
        assert!(
            !out.contains("real_size_mm") && !out.contains("card_maps"),
            "{out}"
        );

        let spring = formats.iter().find(|f| f.name == "spring").expect("spring");
        let v1 = br#"(
            format_version: 1,
            chains: [(name: "ponytail", joints: ["tail_0", "tail_1"])],
        )"#;
        let out = String::from_utf8((spring.migrate)(v1, 1).expect("migrate spring")).expect("utf8");
        assert!(
            out.contains(&format!(
                "format_version: {}",
                regia_animation::SPRING_FORMAT_VERSION
            )),
            "{out}"
        );
        assert!(!out.contains("joint_limits"), "{out}");

        let motiondb = formats.iter().find(|f| f.name == "motiondb").expect("motiondb");
        let v2 = br#"(
            format_version: 2,
            skeleton: "characters/hero.skeleton",
            schema: (root_joint: "hips"),
            entries: [(clip: "anim/walk.clip", looping: true)],
        )"#;
        let out = String::from_utf8((motiondb.migrate)(v2, 2).expect("migrate motiondb")).expect("utf8");
        assert!(
            out.contains(&format!(
                "format_version: {}",
                regia_animation::motion_matching::MOTIONDB_FORMAT_VERSION
            )),
            "{out}"
        );
        assert!(!out.contains("custom_features"), "{out}");
    }

    /// Every format past its first version has a real migrator from each older version
    /// (ADR-1378). The registry reads `current` from the format crates, so a bump that leaves
    /// [`no_migration`] in place fails here, not in a user's `--write`.
    #[test]
    fn every_format_with_older_versions_has_a_migrator() {
        // Theme and bake files start at v0 (no version field); the deterministic navmesh enters at
        // a partner game's v2 (no Regia v1 file exists, ADR-8174); every other format at v1.
        let first = |name: &str| match name {
            "theme" | "bake" | "prefab-variant" | "profile-capture" | "audio-buses" | "fog-sight"
            | "wfc-tileset" => 0,
            "nav-det-navmesh" => regia_nav::det::navmesh::NAVMESH_VERSION,
            _ => 1,
        };
        let mut gaps = Vec::new();
        for format in formats() {
            for from in first(format.name)..format.current {
                // Empty bytes: a real migrator fails on them with its own parse message.
                if let Err(e) = (format.migrate)(b"", from)
                    && e.starts_with("no migrator registered")
                {
                    gaps.push(format!("{} v{from} -> v{}", format.name, format.current));
                }
            }
        }
        assert!(gaps.is_empty(), "formats without a migrator: {gaps:?}");
    }

    /// v1 `weather.ron` becomes v2 by the version number alone (ADR-16458).
    #[test]
    fn weather_v1_keeps_every_byte_but_the_version() {
        let formats = formats();
        let weather = formats.iter().find(|f| f.name == "weather").expect("weather");
        let v1 = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/weather/v1.ron");
        let out = (weather.migrate)(v1, 1).expect("migrate");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("format_version: 2"));
        assert!(!text.contains("format_version: 1"));
        let source = std::str::from_utf8(v1).expect("utf8");
        let old = source
            .lines()
            .find(|line| line.contains("format_version"))
            .expect("line");
        assert_eq!(text, source.replacen(old, &old.replace('1', "2"), 1));
    }

    /// The registry's `current` is the format crate's constant for every format the crates name
    /// (ADR-1378: `cue` and the `v1` entries used to be literals).
    #[test]
    fn registry_versions_are_the_format_crates_constants() {
        let expected = [
            ("meta", regia_asset::META_FORMAT_VERSION),
            ("material", regia_asset::MATERIAL_FORMAT_VERSION),
            ("scene-level", regia_scene::format::SCENE_FORMAT_VERSION),
            ("scene-prefab", regia_scene::format::SCENE_FORMAT_VERSION),
            // Listed with the scene version of its records.
            ("layer-file", regia_scene::format::SCENE_FORMAT_VERSION),
            ("ui", regia_ui::UI_RON_VERSION),
            ("uisettings", regia_ui::UI_SETTINGS_VERSION),
            ("glyphs", regia_ui::INPUT_GLYPHS_VERSION),
            ("theme", regia_ui::THEME_FORMAT_VERSION),
            ("audio-buses", regia::audio::AUDIO_BUSES_FORMAT_VERSION),
            ("vfx", regia_vfx::VFX_FORMAT_VERSION),
            ("glasscrack", regia_asset::glasscrack::GLASSCRACK_FORMAT_VERSION),
            ("loopgen", regia::audio::LOOPGEN_VERSION),
            ("video", regia_media::source::VIDEO_SOURCE_VERSION),
            ("videolist", regia_media::source::VIDEO_LIST_VERSION),
            ("matgraph", regia_matgraph::MATGRAPH_FORMAT_VERSION),
            ("matinst", regia_matgraph::MATINST_FORMAT_VERSION),
            ("matfunc", regia_matgraph::MATFUNC_FORMAT_VERSION),
            ("matparams", regia_matgraph::MATPARAMS_FORMAT_VERSION),
            ("matlayer", regia_matgraph::MATLAYER_FORMAT_VERSION),
            ("animgraph", regia_animation::ANIMGRAPH_FORMAT_VERSION),
            ("animedit", regia_animation::ANIMEDIT_FORMAT_VERSION),
            ("spring", regia_animation::SPRING_FORMAT_VERSION),
            ("drivers", regia_animation::DRIVERS_FORMAT_VERSION),
            ("skelprofile", regia_animation::SKELPROFILE_FORMAT_VERSION),
            ("cue", regia::audio::CUE_VERSION),
            ("music", regia::audio::MUSIC_VERSION),
            ("audiopatch", regia::audio::PATCH_VERSION),
            ("ambience", regia::audio::AMBIENCE_VERSION),
            (
                "terrain-layers",
                regia_terrain::layers::TERRAIN_LAYERS_FORMAT_VERSION,
            ),
            ("terrain-holes", regia_terrain::HOLES_FORMAT_VERSION),
            ("scatter", regia_terrain::SCATTER_FORMAT_VERSION),
            ("scatter-paint", regia_terrain::SCATTER_PAINT_FORMAT_VERSION),
            ("grass", regia_terrain::GRASS_FORMAT_VERSION),
            ("tilemap", regia::two_d::TILEMAP_FORMAT_VERSION),
            ("atlas", regia::two_d::ATLAS_FORMAT_VERSION),
            ("autotile", regia::two_d::AUTOTILE_FORMAT_VERSION),
            (
                "tilepatterns",
                regia::two_d::tilepatterns::TILEPATTERNS_FORMAT_VERSION,
            ),
            ("shots", regia::framework::shots::SHOT_SEQUENCE_FORMAT_VERSION),
            ("sequence", regia::framework::sequencer::SEQUENCE_FORMAT_VERSION),
            ("save", regia::framework::save_game::SAVE_FORMAT_VERSION),
            ("pak", regia_asset::FPAK_VERSION),
            ("cooked-mesh", regia_asset::COOKED_MESH_FORMAT_VERSION),
            ("cooked-model", regia_asset::COOKED_MODEL_VERSION),
            ("bake", regia_pt::bake_desc::BAKE_DESC_FORMAT_VERSION),
            ("cooked-clip", regia_animation::clip::CLIP_FORMAT_VERSION),
            ("lightmap", regia_asset::lightmap::LIGHTMAP_FORMAT_VERSION),
            ("montage", regia_animation::MONTAGE_FORMAT_VERSION),
            ("sync", regia_animation::SYNC_FORMAT_VERSION),
            ("slots", regia_animation::SLOTS_FORMAT_VERSION),
            ("montage-variant", regia_animation::MONTAGE_VARIANT_FORMAT_VERSION),
            ("render-job", regia_agent::render_job::RENDER_JOB_FORMAT_VERSION),
            (
                "render-queue",
                regia_agent::render_queue::RENDER_QUEUE_FORMAT_VERSION,
            ),
            ("corridor", regia_terrain::CORRIDOR_FORMAT_VERSION),
            ("shot", regia_agent::shot_list::SHOT_LIST_FORMAT_VERSION),
            ("cloth", regia::physics::cloth::asset::CLOTH_FORMAT_VERSION),
            ("soft", regia::physics::cloth::asset::SOFT_FORMAT_VERSION),
            (
                "cooked-cloth",
                regia::physics::cloth::asset::COOKED_CLOTH_FORMAT_VERSION,
            ),
            (
                "cooked-soft",
                regia::physics::cloth::asset::COOKED_SOFT_FORMAT_VERSION,
            ),
            ("garment", regia::physics::cloth::garment::GARMENT_FORMAT_VERSION),
            (
                "destructible",
                regia::physics::destruction::DESTRUCTIBLE_FORMAT_VERSION,
            ),
            (
                "destructionfx",
                regia::framework::destruction_fx::DESTRUCTION_FX_FORMAT_VERSION,
            ),
            (
                "fracture",
                regia_asset_pipeline::fracture::FRACTURE_FORMAT_VERSION,
            ),
            ("vehicle", regia::physics::vehicle_asset::VEHICLE_FORMAT_VERSION),
            (
                "vehicle-snapshot",
                regia::physics::vehicle_snapshot::VEHICLE_SNAPSHOT_FORMAT_VERSION,
            ),
            ("physmat", regia::physics::material::PHYSMAT_FORMAT_VERSION),
            ("hull-set", regia::physics::hull_set::HULL_SET_FORMAT_VERSION),
            ("statetree", regia_ai::state_tree::STATE_TREE_FORMAT_VERSION),
            ("logic", regia_ai::logic::LOGIC_FORMAT_VERSION),
            (
                "smartobject",
                regia_ai::smart_object_def::SMART_OBJECT_DEF_VERSION,
            ),
            ("utility", regia_ai::utility::UTILITY_AI_FORMAT_VERSION),
            (
                "spatialquery",
                regia_ai::spatial_query::SPATIAL_QUERY_FORMAT_VERSION,
            ),
            ("camera", regia::framework::camera::asset::CAMERA_FORMAT_VERSION),
            ("voice-chat", regia::audio::voice_chat::CONFIG_FORMAT_VERSION),
            ("weather", regia_vfx::weather::WEATHER_CONFIG_FORMAT_VERSION),
            ("pgraph", regia_procgen::graph::PGRAPH_FORMAT_VERSION),
            ("pgvar", regia_procgen::graph::PGVAR_FORMAT_VERSION),
            ("pgout", regia_procgen::pgout::PGOUT_VERSION),
            (
                "curves",
                regia::framework::curve_table::CURVE_TABLE_FORMAT_VERSION,
            ),
            ("chooser", regia::framework::chooser::CHOOSER_FORMAT_VERSION),
            ("attrs", regia::framework::abilities::ATTRIBUTES_FORMAT_VERSION),
            ("effect", regia::framework::abilities::EFFECT_FORMAT_VERSION),
            ("ability", regia::framework::abilities::ABILITY_FORMAT_VERSION),
            ("biome", regia_procgen::biome::BIOME_FORMAT_VERSION),
            ("ragdoll", regia::framework::ragdoll::file::RAGDOLL_FORMAT_VERSION),
            (
                regia_physics::ragdoll_v2::RAGDOLL_V2_FORMAT,
                regia_physics::ragdoll_v2::RAGDOLL_V2_FORMAT_VERSION,
            ),
            (
                "motiondb",
                regia_animation::motion_matching::MOTIONDB_FORMAT_VERSION,
            ),
            (
                "motiondb-cooked",
                regia_animation::motion_matching::COOKED_MOTIONDB_VERSION,
            ),
            ("retarget", regia_animation::RETARGET_FORMAT_VERSION),
            ("navlinks", regia_nav::NAV_LINKS_FORMAT_VERSION),
            ("navlanes", regia_nav::NAV_LANES_FORMAT_VERSION),
            ("demo", regia::framework::demo::DEMO_FORMAT_VERSION),
            ("frec", regia::framework::input_recording::FREC_FORMAT_VERSION),
            (
                "visual-log",
                regia::framework::visual_log_file::VISUAL_LOG_FORMAT_VERSION,
            ),
            ("netdemo", regia_net::recorder::format::NETDEMO_FORMAT_VERSION),
            (
                "netdemo-set",
                regia_net::recorder::demo_set::NETDEMO_SET_FORMAT_VERSION,
            ),
            ("netcapture", regia_net::capture::CAPTURE_FORMAT_VERSION),
            ("collision-set", regia_asset::COLLISION_SET_FORMAT_VERSION),
            ("prefab-instances", regia_asset::PREFAB_INSTANCES_FORMAT_VERSION),
            ("model-prefab", regia_asset::MODEL_PREFAB_FORMAT_VERSION),
            ("net-settings", regia_net::settings::NET_SETTINGS_FORMAT_VERSION),
            ("netprofile", regia_net::profile::NET_PROFILE_FORMAT_VERSION),
            (
                "server-toml",
                regia_net::server_host::config::SERVER_TOML_FORMAT_VERSION,
            ),
            ("bans", regia_net::session::bans::BAN_LIST_FORMAT_VERSION),
            (
                "net-manifest",
                regia_net::session::manifest::NET_MANIFEST_FORMAT_VERSION,
            ),
            ("server-key", regia_net::crypto::SERVER_KEY_FORMAT_VERSION),
            ("siminput", regia_net::session::hub::SIM_RECORDING_FORMAT_VERSION),
            ("desync", regia_net::desync::DESYNC_BUNDLE_FORMAT_VERSION),
            ("lsreplay", regia_net::lockstep::replay::LSREPLAY_VERSION),
            ("xr-config", regia_xr::XR_CONFIG_FORMAT_VERSION),
            ("xr-actions", regia_xr::input::MANIFEST_FORMAT_VERSION),
            ("xrsim", regia_xr::sim::SIM_FORMAT_VERSION),
            (
                "engine-release",
                regia_project_upgrade::distribution::RELEASE_FORMAT_VERSION,
            ),
            ("session", regia_project_upgrade::session::SESSION_FILE_VERSION),
            (
                "validation",
                regia_asset_pipeline::validation_rules::VALIDATION_FILE_FORMAT_VERSION,
            ),
            (
                "import-rules",
                regia_asset_pipeline::import_rules::IMPORT_RULES_FORMAT_VERSION,
            ),
            (
                "mocap-keypoints",
                regia_asset_pipeline::video_mocap::keypoints_json::KEYPOINT_VERSION,
            ),
            (
                "mocap-weights",
                regia_asset_pipeline::video_mocap::weights::WEIGHTS_VERSION,
            ),
            (
                "mocap-lifter",
                regia_asset_pipeline::video_mocap::lift_net::LIFT_NET_VERSION,
            ),
            (
                "assetpkg",
                regia_asset_pipeline::asset_package::ASSET_PACKAGE_FORMAT_VERSION,
            ),
            ("uianim", regia_ui::anim_timeline::UIANIM_FORMAT_VERSION),
            ("data-asset", regia_asset::data_asset::DATA_ASSET_FORMAT_VERSION),
            ("asset-ids", regia_asset::asset_ids::ASSET_IDS_FORMAT_VERSION),
            (
                "opaque-blob",
                regia_asset::opaque_blob::OPAQUE_BLOB_FORMAT_VERSION,
            ),
            ("groom", regia_asset::groom::GROOM_FORMAT_VERSION),
            ("data-table", regia_asset::data_table::DATA_TABLE_FORMAT_VERSION),
            ("asset-tags", regia_asset::registry::TAG_RULES_FORMAT_VERSION),
            (
                "asset-redirects",
                regia_asset::redirects::REDIRECTS_FORMAT_VERSION,
            ),
            (
                "media-catalog",
                regia_asset::media_catalog::MEDIA_CATALOG_FORMAT_VERSION,
            ),
            (
                "asset-collections",
                regia_asset::asset_collections::ASSET_COLLECTIONS_FORMAT_VERSION,
            ),
            (
                "import-presets",
                regia_asset::import_presets::IMPORT_PRESETS_FORMAT_VERSION,
            ),
            ("asset-registry", regia_asset::registry::REGISTRY_FORMAT_VERSION),
            ("input-overrides", regia_input::OVERRIDES_VERSION),
            (
                "permutations",
                regia_render::permutation_policy::PERMUTATION_MANIFEST_FORMAT_VERSION,
            ),
            ("convc", regia::framework::conversation::cooked::CONVC_VERSION),
            ("bt", regia_ai::tree::BT_FORMAT_VERSION),
            ("terrain-weights", regia_terrain::LAYER_WEIGHTS_FORMAT_VERSION),
            (
                "terrain-index",
                regia_terrain::stream::TERRAIN_INDEX_FORMAT_VERSION,
            ),
            (
                "prefab-variant",
                regia_scene::prefab_variant::PREFAB_VARIANT_FORMAT_VERSION,
            ),
            (
                "profile-capture",
                regia_telemetry::profile_capture::PROFILE_CAPTURE_FORMAT_VERSION,
            ),
            ("world-index", regia_world::format::WORLD_INDEX_FORMAT_VERSION),
            ("ies-profile", regia_asset::ies::IES_PROFILE_FORMAT_VERSION),
            ("fluidcache", regia_fluid::cache::FLUIDCACHE_FORMAT_VERSION),
            ("known-hosts", regia_net::known_hosts::KNOWN_HOSTS_FORMAT_VERSION),
            (
                "provenance-policy",
                regia_asset_pipeline::provenance_policy::PROVENANCE_POLICY_FORMAT_VERSION,
            ),
            (
                "generator",
                regia_asset_pipeline::generators::GENERATOR_FORMAT_VERSION,
            ),
            (
                "texpack",
                regia_asset_pipeline::texture_pack::TEXPACK_FORMAT_VERSION,
            ),
            ("voxel-far", regia::render::visbuffer::VOXEL_FAR_FORMAT_VERSION),
            (
                regia_voxel_core::VOXFIELD_FORMAT,
                regia_voxel_core::VOXFIELD_VERSION,
            ),
            (
                "canopy-crowns",
                regia::render::canopy_crowns::CANOPY_CROWNS_FORMAT_VERSION,
            ),
            ("grass-density", regia_terrain::GRASS_DENSITY_FORMAT_VERSION),
            ("viewer-package", regia_viewer_pack::FORMAT_VERSION),
            ("viewer-env", regia_viewer::ENV_FORMAT_VERSION),
            ("jewelry-part-kit", regia_configurator::CONTRACT_MAJOR),
            ("jewelry-material-library", regia_configurator::CONTRACT_MAJOR),
            ("jewelry-build", regia_configurator::BUILD_FORMAT_VERSION),
            ("jewelry-product-package", regia_configurator::CONTRACT_MAJOR),
            ("kind", regia_scene::kind::file::KIND_FORMAT_VERSION),
            ("baked-gi", regia_asset::baked_gi::BAKED_GI_VERSION),
            (
                "trailer",
                regia::physics::vehicle_trailer_asset::TRAILER_FORMAT_VERSION,
            ),
            ("aircraft", regia::physics::aero::asset::AIRCRAFT_FORMAT_VERSION),
            ("fcap", regia_asset::local_capture_bake::FCAP_FORMAT_VERSION),
            ("vehicle-audio", regia::audio::VEHICLE_AUDIO_VERSION),
            (
                "bake-checkpoint",
                regia_asset::bake_checkpoint::BAKE_CHECKPOINT_FORMAT_VERSION,
            ),
            (
                "hlod-voxels",
                regia_world::hlod_voxels::HLOD_VOXELS_FORMAT_VERSION,
            ),
            ("glossary", regia_ui::loc_glossary::GLOSSARY_FORMAT_VERSION),
            ("impactbank", regia::audio::impacts::IMPACT_BANK_FORMAT_VERSION),
            ("decal", regia_vfx::decal_format::DECAL_FORMAT_VERSION),
            (
                "lightmap-cells",
                regia_pt::lightmap::cells::CELL_BAKE_INDEX_VERSION,
            ),
            ("viscells", regia_render::viscells::VISCELLS_FORMAT_VERSION),
            (
                "launch-profiles",
                regia_asset_pipeline::launch_profiles::FORMAT_VERSION,
            ),
            (
                "level-variant",
                regia_scene::level_variant::LEVEL_VARIANT_FORMAT_VERSION,
            ),
            (
                "delivery-contract",
                regia_asset::delivery_contract::DELIVERY_CONTRACT_FORMAT_VERSION,
            ),
            ("terrain-editlayers", regia_terrain::EDIT_LAYERS_FORMAT_VERSION),
            ("terrain-watercarves", regia_terrain::WATER_CARVES_FORMAT_VERSION),
            ("nav-det-navmesh", regia_nav::det::navmesh::NAVMESH_VERSION),
            (
                "terrain-mesh-layers",
                regia_world_geom::meshlayers::MESH_LAYERS_FORMAT_VERSION,
            ),
            (
                "terrain-mesh-layers-cooked",
                regia_world_geom::cooked::COOKED_FORMAT_VERSION,
            ),
            ("ai-formation", regia_ai::FORMATION_FORMAT_VERSION),
            (
                "key-track",
                regia_project_upgrade::key_track::KEY_TRACK_FORMAT_VERSION,
            ),
            ("web-package", 1),
            (
                regia_asset::web::WEB_SCENE_FORMAT,
                regia_asset::web::WEB_SCENE_FORMAT_VERSION,
            ),
            ("playlist-ron", regia_net::formats::PLAYLIST_RON_FORMAT_VERSION),
            (
                "terrain-index",
                regia_terrain::stream::TERRAIN_INDEX_FORMAT_VERSION,
            ),
            (
                "source-lint",
                regia_asset_pipeline::source_lint::SOURCE_LINT_POLICY_VERSION,
            ),
            ("release-chunks", regia_release_chunks::FORMAT_VERSION),
            ("hoverhull", regia::framework::det_hover::HOVERHULL_FORMAT_VERSION),
            ("bike", regia::physics::vehicle_bike::asset::BIKE_FORMAT_VERSION),
            ("ai-det-utility", regia_ai::det::DET_UTILITY_FORMAT_VERSION),
            (
                "terrain-raster-descriptor",
                regia_terrain::source::RASTER_DESCRIPTOR_VERSION,
            ),
            ("terrain-source-tiles", regia_terrain::source::TILE_SET_VERSION),
            (
                "rules-ron",
                regia::framework::rules::ruleset::RULES_RON_FORMAT_VERSION,
            ),
            ("hub-toml", regia_net::lobby::hub::HUB_TOML_FORMAT_VERSION),
            (
                "release-signature",
                regia_release_chunks::RELEASE_SIGNATURE_FORMAT,
            ),
            ("release-evidence", regia_release_chunks::RELEASE_EVIDENCE_FORMAT),
            (
                "match-result",
                regia_framework::match_results::MATCH_RESULT_FORMAT_VERSION,
            ),
            ("take-record", regia_media::take_record::TAKE_RECORD_VERSION),
            ("gait", regia_animation::gait_asset::GAIT_FORMAT_VERSION),
            (
                regia_core::kit_manifest::KIT_MANIFEST_FORMAT_NAME,
                regia_core::kit_manifest::KIT_MANIFEST_FORMAT_VERSION,
            ),
            (
                regia_terrain::overview_artifact::TERRAIN_OVERVIEW_FORMAT_NAME,
                regia_terrain::overview_artifact::OVERVIEW_DESCRIPTOR_VERSION,
            ),
            ("luamod", regia_script_lua::LUAMOD_FORMAT_VERSION),
            ("luastate", regia_script_lua::LUASTATE_FORMAT_VERSION),
            ("fog-sight", regia_agent::fog_sight::FOG_SIGHT_FORMAT_VERSION),
            ("ai-goap", regia_ai::goap_asset::GOAP_FORMAT_VERSION),
            ("dsp-graph", regia::audio::dsp_graph::DSP_GRAPH_FORMAT_VERSION),
            (
                regia_animation::rig_graph::RIGGRAPH_FORMAT,
                regia_animation::rig_graph::RIGGRAPH_FORMAT_VERSION,
            ),
            (
                regia_asset_pipeline::modeling_document::MODELING_DOCUMENT_FORMAT,
                regia_asset_pipeline::modeling_document::MODELING_DOCUMENT_FORMAT_VERSION,
            ),
            (
                regia::render::foliage_dynamics::PLANTDYN_RON_FORMAT,
                regia::render::foliage_dynamics::PLANTDYN_RON_FORMAT_VERSION,
            ),
            (
                regia::render::foliage_dynamics::PLANTDYN_BIN_FORMAT,
                regia::render::foliage_dynamics::PLANTDYN_BIN_FORMAT_VERSION,
            ),
            (
                "notify-map",
                regia::framework::notify_bindings::NOTIFY_MAP_VERSION,
            ),
            (
                regia::render::foliage_dynamics::FOLIAGE_CONFIG_FORMAT,
                regia::render::foliage_dynamics::FOLIAGE_CONFIG_FORMAT_VERSION,
            ),
            (
                regia_ai::crowd_brain::CROWD_BRAIN_FORMAT,
                regia_ai::crowd_brain::CROWD_BRAIN_FORMAT_VERSION,
            ),
            (
                regia_animation::crowd_motion::CROWD_MOTION_FORMAT,
                regia_animation::crowd_motion::CROWD_MOTION_FORMAT_VERSION,
            ),
            (
                regia_framework::crowd_placement::CROWD_PLACE_FORMAT,
                regia_framework::crowd_placement::CROWD_PLACE_FORMAT_VERSION,
            ),
            (
                regia_animation::crowd_archetype::CROWD_ARCHETYPE_FORMAT,
                regia_animation::crowd_archetype::CROWD_ARCHETYPE_FORMAT_VERSION,
            ),
            (
                regia_asset::crowd_bake::CROWD_BAKE_FORMAT,
                regia_asset::crowd_bake::CROWD_BAKE_FORMAT_VERSION,
            ),
            (
                "test-report",
                regia_framework::functional::report::TEST_REPORT_FORMAT_VERSION,
            ),
            (
                "content-manifest",
                regia_asset::content::CONTENT_MANIFEST_FORMAT_VERSION,
            ),
            (
                "terrain-layer-rules",
                regia_terrain::rules::LAYER_RULES_FORMAT_VERSION,
            ),
            (regia_tune::TUNE_FORMAT, regia_tune::TUNE_FORMAT_VERSION),
            ("geometry-graph", regia_gen::geometry_graph::FORMAT_VERSION),
            (
                "gaussian-splat",
                regia_asset::gaussian_splats::SPLAT_FORMAT_VERSION,
            ),
            (
                regia_procgen::wfc_tileset::WFC_TILESET_FORMAT,
                regia_procgen::wfc_tileset::WFC_TILESET_FORMAT_VERSION,
            ),
            (
                regia::render::visbuffer::WEBVG_PACK_FORMAT_NAME,
                regia::render::visbuffer::WEBVG_PACK_FORMAT_VERSION,
            ),
        ];
        // The editor's own files (ADR-7902): the descriptor table is their constant here.
        let expected: Vec<(&str, u32)> = expected
            .into_iter()
            .chain(
                regia_core::editor_formats::EDITOR_FORMATS
                    .iter()
                    .map(|f| (f.name, f.version)),
            )
            .collect();
        let registry = formats();
        for &(name, version) in &expected {
            let format = registry
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("{name} is not in the upgrade-project registry"));
            assert_eq!(format.current, version, "{name}");
        }
        let names: Vec<&str> = expected.iter().map(|(name, _)| *name).collect();
        let unlisted: Vec<&str> = registry
            .iter()
            .map(|f| f.name)
            .filter(|name| !names.contains(name))
            .collect();
        assert!(unlisted.is_empty(), "add these to the table above: {unlisted:?}");
    }

    #[test]
    fn editor_layout_v1_v2_and_v3_upgrade_to_v4_by_the_number_only() {
        // ADR-8105 (a): panel instances are new and optional, every v1/v2 tab id is instance 0.
        // ADR-12507: `utility:<id>` tab ids are new in v4, so no older file holds one.
        let current = regia_core::editor_formats::editor_format("editor-layout")
            .expect("registered")
            .version;
        assert_eq!(current, 5);
        let v2 = "(\n    format_version: 2,\n    root: Tabs(tabs: [\"viewport\", \"outliner\"], active: 0),\n    floating: [(tabs: [\"problems\"], active: 0)],\n)\n";
        let v5 = v2.replace("format_version: 2", "format_version: 5");
        for from in 1..=4 {
            let older = v2.replace("format_version: 2", &format!("format_version: {from}"));
            let out = String::from_utf8(migrate_editor_layout(older.as_bytes(), from).expect("older"))
                .expect("utf-8");
            assert_eq!(out, v5, "from v{from}");
        }
        assert!(
            migrate_editor_layout(v5.as_bytes(), 5).is_err(),
            "nothing to do from v5"
        );
        assert!(
            migrate_editor_layout(b"(format_version: 2)", 2).is_err(),
            "not a layout"
        );
    }

    /// Version 5 is the current editor layout. A version 4 file migrates by the version number.
    /// A file that is not a layout is refused and left unparsed as a layout.
    #[test]
    fn kib_editor_layout_state_upgrade_migrates_v4_and_refuses_a_non_layout() {
        let current = regia_core::editor_formats::editor_format("editor-layout")
            .expect("registered")
            .version;
        assert_eq!(current, 5, "editor-layout migrates to version 5");
        let v4 =
            "(\n    format_version: 4,\n    root: Tabs(tabs: [\"viewport\", \"outliner\"], active: 0),\n)\n";
        let out =
            String::from_utf8(migrate_editor_layout(v4.as_bytes(), 4).expect("v4 migrates")).expect("utf-8");
        assert_eq!(out, v4.replace("format_version: 4", "format_version: 5"));
        assert!(
            migrate_editor_layout(b"(format_version: 4)", 4).is_err(),
            "a file with no root is not a layout"
        );
        assert!(
            migrate_editor_layout(v4.replace("format_version: 4", "format_version: 5").as_bytes(), 5)
                .is_err(),
            "version 5 is current"
        );
    }

    #[test]
    fn editor_keymap_v1_upgrades_to_v2_by_the_number_only() {
        // ADR-16754: the `mouse` map is new and optional; a v1 file has no mouse shortcuts.
        let current = regia_core::editor_formats::editor_format("editor-keymap")
            .expect("registered")
            .version;
        assert_eq!(current, 2);
        let v1 = "(\n    format_version: 1,\n    bindings: {\n        \"view.toggle_grid\": \"Ctrl+G\",\n        \"future.command\": \"F9\",\n    },\n)\n";
        let out = String::from_utf8(migrate_editor_keymap(v1.as_bytes(), 1).expect("v1")).expect("utf-8");
        assert_eq!(out, v1.replace("format_version: 1", "format_version: 2"));
        assert!(
            migrate_editor_keymap(out.as_bytes(), 2).is_err(),
            "nothing to do from v2"
        );
        assert!(
            migrate_editor_keymap(b"(format_version: 1, bindings: [1])", 1).is_err(),
            "not a keymap"
        );
    }

    #[test]
    fn editor_view_state_v1_upgrades_to_v2_by_the_number_only() {
        // ADR-12507: the per-level `panes` map is new and optional; a v1 level keeps its camera.
        let current = regia_core::editor_formats::editor_format("editor-view-state")
            .expect("registered")
            .version;
        assert_eq!(current, 2);
        let v1 = "(\n    format_version: 1,\n    recent_levels: [\"assets/maps/a.level.ron\"],\n    levels: {\n        \"assets/maps/a.level.ron\": (camera: None, bookmarks: {}, locked: []),\n    },\n)\n";
        let out = String::from_utf8(migrate_editor_view_state(v1.as_bytes(), 1).expect("v1")).expect("utf-8");
        assert_eq!(out, v1.replace("format_version: 1", "format_version: 2"));
        assert!(
            migrate_editor_view_state(out.as_bytes(), 2).is_err(),
            "nothing to do from v2"
        );
        assert!(
            migrate_editor_view_state(b"(levels: ", 1).is_err(),
            "not a view state"
        );
    }

    #[test]
    fn shots_v1_upgrade_to_v2_keeping_the_move() {
        let v1 = r#"(version: 1, shots: [(name: "s", duration: 1.0,
            camera: (path: (interp: Linear, keys: [(time: 0.0, position: (1.0, 2.0, 3.0))])))])"#;
        let out = migrate_shots(v1.as_bytes(), 1).expect("migrates");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains(&format!(
                "version: {}",
                regia::framework::shots::SHOT_SEQUENCE_FORMAT_VERSION
            )),
            "{text}"
        );
        assert!(
            !text.contains("rotation"),
            "an empty rotation track is not written: {text}"
        );
        let again = regia::framework::shots::ShotSequence::from_ron(&text).expect("re-parses");
        assert_eq!(again.shots[0].camera.path.keys[0].position, [1.0, 2.0, 3.0]);
        assert!(migrate_shots(b"\xff", 1).is_err());
    }

    /// w11-seq-preview-fixes item 4 (ADR-8640): a v2 `.shots.ron` (here with a Catmull-Rom tail
    /// key past its shot's end, as a v0.6 dev build wrote it) upgrades to v3, and upgrading the
    /// result again changes nothing.
    #[test]
    fn shots_v2_upgrade_to_v3_and_again_is_idempotent() {
        let v2 = r#"(version: 2, shots: [(name: "s", duration: 1.0,
            camera: (path: (keys: [(time: 0.0, position: (1.0, 2.0, 3.0)), (time: 2.0, position: (2.0, 2.0, 3.0))])))])"#;
        let cur = regia::framework::shots::SHOT_SEQUENCE_FORMAT_VERSION;
        let out = migrate_shots(v2.as_bytes(), 2).expect("migrates");
        let text = String::from_utf8(out.clone()).expect("utf8");
        assert!(text.contains(&format!("version: {cur}")), "{text}");
        let again = migrate_shots(&out, cur).expect("migrates again");
        assert_eq!(again, out, "an upgraded file upgrades to the same bytes");
        let parsed = regia::framework::shots::ShotSequence::from_ron(&text).expect("re-parses");
        assert_eq!(
            parsed.shots[0].camera.path.keys[1].time, 2.0,
            "the tail key is kept"
        );
    }

    /// A hand-written `.variant.ron` without `format_version` plans as v0 and re-saves at the
    /// current version (ADR-2323); a v1 file (no override `via`) re-saves at v2 (ADR-12507).
    #[test]
    fn versionless_and_v1_prefab_variants_upgrade_to_v2() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-variant");
        let v0 = r#"(base: (prefab: "8b6f2a11-0000-4000-8000-000000000001"))"#;
        std::fs::write(dir.join("red.variant.ron"), v0).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "prefab-variant").collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].found, 0);
        assert!(found[0].needs_migration());
        let out = migrate_prefab_variant(v0.as_bytes(), 0).expect("migrates");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("format_version: 2"), "{text}");
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/prefab-variant/v1.ron");
        let out = String::from_utf8(migrate_prefab_variant(v1.as_bytes(), 1).expect("v1")).expect("utf8");
        assert!(out.contains("format_version: 2"), "{out}");
        assert!(!out.contains("via"), "an empty via is left out:\n{out}");
        assert!(migrate_prefab_variant(b"(format_version: 9, base: 1)", 9).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `.theme.ron` v1 → v2 (ADR-8105 (e)): the plan finds the v1 file, the step rewrites only the
    /// `format_version` number (comments and layout kept), and the result loads as v2 with the same
    /// look; a v0 file still goes through the v0 migrator to the current version.
    #[test]
    fn a_v1_theme_upgrades_to_v2() {
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/theme/v1.ron");
        let dir = regia_test_utils::unique_temp_dir("upgrade-theme-v2");
        std::fs::write(dir.join("my-game.theme.ron"), v1).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "theme").collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].found, 1);
        assert!(
            found[0].needs_migration(),
            "v1 is older than v{}",
            regia_ui::THEME_FORMAT_VERSION
        );
        let out = String::from_utf8(migrate_theme(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(
            out,
            v1.replacen("format_version: 1,", "format_version: 2,", 1),
            "only the number changed"
        );
        let upgraded = regia_ui::parse_theme_ron(&out, "my-game.theme.ron").expect("v2 loads");
        let original = regia_ui::parse_theme_ron(v1, "my-game.theme.ron").expect("v1 loads");
        assert_eq!(upgraded.format_version, 2);
        assert_eq!(upgraded, original, "v1 reads as v2 with no rules");
        assert!(upgraded.rules.is_empty());
        assert!(
            migrate_theme(b"(format_version: 1, name: \"\")", 1).is_err(),
            "the loader still checks"
        );
        let v0 = migrate_theme(b"(name: \"old\")", 0).expect("v0 migrates");
        let v0 = String::from_utf8(v0).expect("utf8");
        assert!(v0.contains("format_version: 2"), "{v0}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tilemap_atlas_and_autotile_v1_upgrade_by_rewriting_only_the_version_number() {
        let map = "// keep me\n(version: 1, orientation: Orthogonal, width: 1, height: 1, tile_width: 8, tile_height: 8,\n \
            tilesets: [(name: \"t\", first_gid: 1, image: \"t.png\", image_width: 8, image_height: 8, tile_width: 8,\n \
            tile_height: 8, columns: 1, tile_count: 1)],\n layers: [Tiles((name: \"g\", data: [1]))])";
        let out = String::from_utf8(migrate_tilemap(map.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(
            out,
            map.replacen(
                "(version: 1,",
                &format!("(version: {},", regia::two_d::TILEMAP_FORMAT_VERSION),
                1
            ),
            "only the number changed"
        );
        let v2 = map.replacen("(version: 1,", "(version: 2,", 1);
        let out_v2 =
            String::from_utf8(migrate_tilemap(v2.as_bytes(), 2).expect("migrates v2")).expect("utf8");
        assert_eq!(out_v2, out, "a v2 map moves to the same text");
        let parsed = regia::two_d::tilemap::TileMapAsset::from_ron(&out).expect("re-parses");
        assert_eq!(parsed.version, regia::two_d::TILEMAP_FORMAT_VERSION);
        assert!(migrate_tilemap(b"\xff", 1).is_err());
        assert!(migrate_tilemap(b"(version: 1, width: 0)", 1).is_err());

        let atlas = "// keep me\n(version: 1, max_size: 64, sprites: [(name: \"a\", image: \"a.png\")])";
        let out = String::from_utf8(migrate_atlas(atlas.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(out, atlas.replacen("(version: 1,", "(version: 2,", 1));
        assert!(regia::two_d::atlas::AtlasSource::from_ron(&out).is_ok());
        assert!(migrate_atlas(b"\xff", 1).is_err());
        assert!(migrate_atlas(b"(version: 1, max_size: 1, sprites: [])", 1).is_err());

        let rules = "(version: 1, tileset: \"t\", terrains: [(name: \"w\", layout: Edge16([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]))])";
        let out = String::from_utf8(migrate_autotile(rules.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(out, rules.replacen("(version: 1,", "(version: 2,", 1));
        assert!(regia::two_d::AutoTileSet::from_ron(&out).is_ok());
        assert!(migrate_autotile(b"(version: 1, tileset: \"\", terrains: [])", 1).is_err());
    }

    #[test]
    fn sequence_and_render_job_upgrade_to_the_current_version_keeping_their_content() {
        // The sequence files land on the current version (v5 since ADR-2948), not v4.
        let current = format!(
            "(version: {},",
            regia::framework::sequencer::SEQUENCE_FORMAT_VERSION
        );
        let v1 = r#"// The intro. version: 1 in a comment stays.
            (version: 1, name: "intro", tracks: [(name: "fade", target: "ui", property: "opacity",
            keys: Float([(time: 0.0, value: 0.0, ease: Smooth), (time: 2.0, value: 1.0)]))],
            markers: [(name: "go", time: 1.0)])"#;
        let text = String::from_utf8(migrate_sequence(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert!(text.contains(&current), "{text}");
        let again = regia::framework::sequencer::Sequence::from_ron(&text).expect("re-parses");
        assert_eq!(again.name, "intro");
        assert_eq!(again.markers[0].name, "go");
        assert!(!text.contains("tangent"), "v1 keys gain no tangent noise: {text}");
        assert_eq!(
            text,
            v1.replace("(version: 1,", &current),
            "only the number changed"
        );
        // v2 -> v3 (ADR-2405): a v2 file with sections keeps every byte but its version number.
        let v2 = r#"(version: 2, tracks: [
            (name: "music", keys: Audio([(sound: "theme", start: 0.0, end: 3.0, fade_out: 1.0)])),
            (name: "fx", keys: Sub([(sequence: "fx.seq.ron", start: 1.0, end: 2.0, speed: 2.0)])),
        ])"#;
        let text = String::from_utf8(migrate_sequence(v2.as_bytes(), 2).expect("migrates")).expect("utf8");
        assert_eq!(
            text,
            v2.replace("(version: 2,", &current),
            "only the number changed"
        );
        assert!(regia::framework::sequencer::Sequence::from_ron(&text).is_ok());
        // v3 -> v4 (ADR-2862): a v3 file keeps every byte but its version number, and the v4 file
        // round-trips, video sections and all.
        let v3 = r#"(version: 3, tracks: [
            (name: "music", keys: Audio([(sound: "theme", start: 0.0, end: 3.0, time_scale: 2.0)])),
            (name: "fx", keys: Sub([(sequence: "fx.seq.ron", start: 1.0, end: 2.0, repeat: Count(2))])),
        ])"#;
        let text = String::from_utf8(migrate_sequence(v3.as_bytes(), 3).expect("migrates")).expect("utf8");
        assert_eq!(
            text,
            v3.replace("(version: 3,", &current),
            "only the number changed"
        );
        let upgraded = regia::framework::sequencer::Sequence::from_ron(&text).expect("re-parses");
        let saved = upgraded.to_ron().expect("saves");
        let again = regia::framework::sequencer::Sequence::from_ron(&saved).expect("round trip");
        assert_eq!(again, upgraded);
        let with_video = r#"(version: 3, tracks: [
            (name: "wall", keys: Video([(video: "movies/a.webm", start: 0.0, end: 3.0, offset: 0.5)])),
        ])"#;
        let text =
            String::from_utf8(migrate_sequence(with_video.as_bytes(), 3).expect("migrates")).expect("utf8");
        assert!(text.contains(&current) && text.contains("Video"), "{text}");
        // v4 -> v5 (ADR-3197): a spatial section keeps the v4 sound, so the file is re-saved with
        // Doppler written off; a v4 file without one keeps every byte but its version number.
        let spatial = r#"(version: 4, tracks: [
            (name: "steps", keys: Audio([(sound: "step", start: 0.0, end: 2.0,
                spatial: Some((source: Binding("hero"))))])),
        ])"#;
        let text =
            String::from_utf8(migrate_sequence(spatial.as_bytes(), 4).expect("migrates")).expect("utf8");
        let resaved_version = format!(
            "version: {},",
            regia::framework::sequencer::SEQUENCE_FORMAT_VERSION
        );
        assert!(
            text.contains("doppler: 0.0") && text.contains(&resaved_version),
            "{text}"
        );
        let upgraded = regia::framework::sequencer::Sequence::from_ron(&text).expect("re-parses");
        let Some(regia::framework::sequencer::Channel::Audio(sounds)) =
            upgraded.tracks.first().map(|t| &t.keys)
        else {
            panic!("audio track")
        };
        assert_eq!(sounds[0].spatial.as_ref().map(|s| s.doppler), Some(0.0));
        let flat = r#"(version: 4, tracks: [
            (name: "music", keys: Audio([(sound: "theme", start: 0.0, end: 3.0)])),
        ])"#;
        let text = String::from_utf8(migrate_sequence(flat.as_bytes(), 4).expect("migrates")).expect("utf8");
        assert_eq!(
            text,
            flat.replace("(version: 4,", &current),
            "only the number changed"
        );
        // v5 → v6 (ADR-8105): only the number changes.
        let v5 = r#"(version: 5, tracks: [
            (name: "fade", target: "ui", property: "opacity", keys: Float([(time: 0.0, value: 0.0)])),
        ])"#;
        let text = String::from_utf8(migrate_sequence(v5.as_bytes(), 5).expect("migrates")).expect("utf8");
        assert_eq!(
            text,
            v5.replace("(version: 5,", &current),
            "only the number changed"
        );
        assert!(migrate_sequence(b"\xff", 1).is_err());
        assert!(migrate_sequence(b"(version: 1, tracks: [(name: \"\")])", 1).is_err());

        let job = r#"(version: 1, out: "renders", takes: [(name: "a", range: Frames(start: 0, end: 4))])"#;
        let text = String::from_utf8(migrate_render_job(job.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert!(text.contains("version: 5"), "{text}");
        let again = regia_agent::render_job::RenderJob::from_ron(&text).expect("re-parses");
        assert_eq!(again.takes[0].name, "a");
        assert_eq!(again.product, None, "v4's product block is optional");
        assert_eq!(again.exposure_ev, None, "v5's exposure is optional");
        assert!(
            again.camera.is_none() && again.setup.is_empty(),
            "v5's camera and setup calls are optional"
        );
    }

    #[test]
    fn retarget_v1_and_v2_upgrade_to_v3_unchanged() {
        let v1 = "(format_version: 1, name: \"guard\", translation_scale: Fixed(1.5))";
        let text = String::from_utf8(migrate_retarget(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert!(text.contains("format_version: 3"), "{text}");
        let upgraded = regia_animation::RetargetSetup::from_ron_str(&text).expect("re-parses");
        assert_eq!(
            upgraded,
            regia_animation::RetargetSetup::from_ron_str(v1).expect("parses")
        );
        assert!(upgraded.ik_goals.is_empty());
        let v2 = v1.replace("format_version: 1", "format_version: 2");
        let again = migrate_retarget(v2.as_bytes(), 2).expect("migrates");
        assert_eq!(again, text.as_bytes(), "v2 → v3 is a number-only step");
        assert!(migrate_retarget(b"(format_version: 4)", 4).is_err());
        assert!(migrate_retarget(b"\xff", 1).is_err());
    }

    #[test]
    fn motiondb_v1_upgrades_to_v2_unchanged() {
        let v1 = "(format_version: 1, skeleton: \"s\", schema: (root_joint: \"root\", feet: [\"l\"]), \
                  entries: [(clip: \"c\", looping: true)])";
        let text = String::from_utf8(migrate_motiondb(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        // v1 migrates through v2 to the current version (3 since ADR-15797).
        assert!(
            text.contains(&format!(
                "format_version: {}",
                regia_animation::motion_matching::MOTIONDB_FORMAT_VERSION
            )),
            "{text}"
        );
        let upgraded =
            regia_animation::motion_matching::MotionDatabaseSource::from_ron_str(&text).expect("re-parses");
        let original =
            regia_animation::motion_matching::MotionDatabaseSource::from_ron_str(v1).expect("parses");
        assert_eq!(upgraded, original);
        assert_eq!(upgraded.schema.contacts, None);
        assert!(upgraded.entries[0].custom_features.is_empty());
        assert!(migrate_motiondb(b"\xff", 1).is_err());
    }

    #[test]
    fn ragdoll_v1_upgrades_to_v2_with_capsule_bodies() {
        let v1 = "(format_version: 1, forward: (0.0, 0.0, -1.0), bones: [\
                  (joint: \"hips\", radius: 0.12, mass: 10.6, length: None, limits: None)])";
        let text = String::from_utf8(migrate_ragdoll(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        // v1 migrates through v2 and v3 to the current version (4 since ADR-2963).
        assert!(text.contains("format_version: 4"), "{text}");
        assert!(text.contains("shape: Capsule"), "{text}");
        let profile = regia::framework::ragdoll::RagdollProfile::from_ron(&text).expect("re-parses");
        assert_eq!(profile.bones.len(), 1);
        assert_eq!(
            profile.bones[0].shape,
            regia::framework::ragdoll::RagdollShape::Capsule
        );
        assert!(migrate_ragdoll(b"\xff", 1).is_err());
        assert!(
            migrate_ragdoll(
                b"(format_version: 1, forward: (0.0, 0.0, -1.0), bones: [(joint: \"\")])",
                1
            )
            .is_err()
        );
    }

    #[test]
    fn ragdoll_v2_upgrades_to_v3_with_zero_gains() {
        let v2 = "(format_version: 2, forward: (0.0, 0.0, -1.0), bones: [\
                  (joint: \"hips\", radius: 0.12, mass: 10.6, length: None, limits: None, shape: Sphere)])";
        let text = String::from_utf8(migrate_ragdoll(v2.as_bytes(), 2).expect("migrates")).expect("utf8");
        assert!(text.contains("format_version: 4"), "{text}");
        assert!(
            !text.contains("active"),
            "zero gains write no active block: {text}"
        );
        let profile = regia::framework::ragdoll::RagdollProfile::from_ron(&text).expect("re-parses");
        assert!(!profile.active.drives());
        assert_eq!(
            profile.bones[0].shape,
            regia::framework::ragdoll::RagdollShape::Sphere
        );
        assert_eq!(
            migrate_ragdoll(text.as_bytes(), 3).map(String::from_utf8),
            Ok(Ok(text.clone())),
            "idempotent"
        );
    }

    #[test]
    fn navlanes_v1_upgrades_to_v2_keeping_its_text() {
        let v1 = "// Two lanes. format_version: 1 in a comment stays.\n(format_version: 1, lanes: [\
                  (points: [(0.0, 0.0, 0.0), (5.0, 0.0, 0.0)], next: [1]), (points: [(5.0, 0.0, 0.0), (5.0, 0.0, 5.0)])])";
        let text = String::from_utf8(migrate_navlanes(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(text, v1.replace("(format_version: 1,", "(format_version: 2,"));
        let set = regia_nav::NavLaneSet::parse(&text).expect("re-parses");
        assert_eq!(set.format_version, 2);
        assert_eq!(set.lanes[0].weight, 1.0);
        assert_eq!(set.lanes[0].opposite, None);
        assert!(migrate_navlanes(b"\xff", 1).is_err());
        assert!(migrate_navlanes(b"(format_version: 1, lanes: [(points: [(0.0, 0.0, 0.0)])])", 1).is_err());
    }

    #[test]
    fn asset_collections_v1_upgrades_to_v2_keeping_its_text() {
        let v1 =
            "// Kept.\n(format_version: 1, collections: [(name: \"Rocks\", assets: [\"assets/a.png\"])])";
        let text =
            String::from_utf8(migrate_asset_collections(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(text, v1.replace("(format_version: 1,", "(format_version: 2,"));
        let file = regia_asset::asset_collections::AssetCollectionsFile::from_ron(&text).expect("re-parses");
        let rocks = file.find("Rocks").expect("kept");
        assert_eq!(
            (
                rocks.parent.as_deref(),
                rocks.color.as_deref(),
                rocks.include_children
            ),
            (None, None, true)
        );
        assert!(migrate_asset_collections(b"\xff", 1).is_err());
        assert!(migrate_asset_collections(b"(format_version: 1, collections: [(name: \"\")])", 1).is_err());
    }

    #[test]
    fn whole_name_suffixes_own_only_that_file_name() {
        assert!(owns_name("/net.ron", "net.ron"));
        assert!(!owns_name("/net.ron", "cabinet.ron"));
        assert!(!owns_name("/net.ron", "net.ron.bak"));
        assert!(owns_name(".bt.ron", "guard.bt.ron"));
        // Every whole-name entry of the sweep (ADR-2316) is spelled with the `/` prefix.
        let registry = formats();
        for name in [
            "net-settings",
            "server-toml",
            "bans",
            "xr-config",
            "validation",
            "asset-tags",
            "asset-redirects",
            "media-catalog",
            "permutations",
        ] {
            let format = registry.iter().find(|f| f.name == name).expect("registered");
            assert!(
                format.suffixes.iter().all(|s| s.starts_with('/')),
                "{name}: {:?}",
                format.suffixes
            );
        }
    }

    /// The ordinary known-hosts store and identified session exports are recognized in a project.
    #[test]
    fn collab_pin_and_session_log_follow_their_path_patterns() {
        let project = regia_test_utils::unique_temp_dir("upgrade-collab-paths");
        let pin_dir = project.join(".regia/collab");
        let session_dir = project.join(".regia/collab/sessions");
        let agent_dir = project.join(".regia/agent");
        std::fs::create_dir_all(&pin_dir).expect("pin dir");
        std::fs::create_dir_all(&session_dir).expect("session dir");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            pin_dir.join("known_hosts.ron"),
            "(format_version: 1, public_key: \"ab\")\n",
        )
        .expect("pin");
        std::fs::write(project.join("notes.collab_pin"), "(format_version: 1)\n").expect("foreign pin name");
        let header = "{\"format_version\":1,\"kind\":\"regia.collab.session_log\",\"epoch\":3,\"project\":\"p\",\"level\":\"main\",\"seq\":0,\"first\":null,\"rows\":0}\n";
        std::fs::write(session_dir.join("3.jsonl"), header).expect("session log");
        std::fs::write(
            session_dir.join("notes.jsonl"),
            "{\"format_version\":1,\"kind\":\"other\"}\n",
        )
        .expect("foreign session file");
        std::fs::write(project.join("events.jsonl"), header).expect("events");
        std::fs::write(agent_dir.join("audit.jsonl"), header).expect("audit");
        std::fs::write(
            session_dir.join("broken.jsonl"),
            "{\"kind\":\"regia.collab.session_log\"}\n",
        )
        .expect("header without a version");

        assert_eq!(session_log_version(header.as_bytes()).expect("header"), Some(1));
        assert_eq!(
            session_log_version(b"{\"kind\":\"other\"}\n").expect("foreign"),
            None
        );
        assert!(session_log_version(b"{\"kind\":\"regia.collab.session_log\"}\n").is_err());

        let plan = plan_with(&project, &formats()).expect("plan");
        let listed: Vec<String> = plan
            .iter()
            .map(|row| format!("{} {}", row.format, row.path.display()))
            .collect();
        assert!(
            plan.iter().any(|row| {
                row.format == "known-hosts" && row.found == 1 && row.path.ends_with("known_hosts.ron")
            }),
            "pin store is a known-hosts file: {listed:?}"
        );
        assert!(
            plan.iter().any(|row| {
                row.format == "collab-session-log" && row.found == 1 && row.path.ends_with("3.jsonl")
            }),
            "session log path is a collab-session-log file: {listed:?}"
        );
        assert_eq!(
            plan.iter().filter(|row| row.format == "known-hosts").count(),
            1,
            "only the real pin is claimed: {listed:?}"
        );
        assert_eq!(
            plan.iter()
                .filter(|row| row.format == "collab-session-log")
                .count(),
            1,
            "a foreign jsonl is not a session log: {listed:?}"
        );
        assert!(
            plan.iter().all(|row| {
                let text = row.path.to_string_lossy();
                !text.ends_with("notes.collab_pin")
                    && !text.ends_with("events.jsonl")
                    && !text.ends_with("audit.jsonl")
                    && !text.ends_with("notes.jsonl")
            }),
            "unrelated files stayed out of the plan: {listed:?}"
        );
        std::fs::remove_dir_all(&project).ok();
    }

    #[test]
    fn upgrade_project_registry_migrates_both_network_configurations() {
        let registry = formats();
        let net = registry
            .iter()
            .find(|f| f.name == "net-settings")
            .expect("registered");
        let old = b"(format_version: 1, replication: (send_every_ticks: 7))";
        let bytes = (net.migrate)(old, 1).expect("network config upgrades");
        let settings =
            regia_net::NetSettings::from_ron(std::str::from_utf8(&bytes).expect("utf8")).expect("load");
        // Version 4 since ADR-10200 (`session.rate_control.first_flight`, off by default,
        // ADR-10231): a v1 file migrates with the first flight off, as it ran. Version 5 since
        // ADR-10900 (`prediction.max_correction_speed_mps`, presentation only). Version 6 since
        // ADR-16447 (`prediction.input_delay`, off by default), with `prediction.tiered`
        // (ADR-16727, off by default) folded into the unreleased v6 under ADR-7724 and ADR-17213.
        assert_eq!(settings.format_version, 6);
        assert_eq!(
            settings.prediction.input_delay,
            regia_net::InputDelayPolicy::off()
        );
        assert!(!settings.prediction.tiered.enabled);
        assert!(!settings.session.rate_control.first_flight);
        assert_eq!(settings.replication.send_every_ticks, 7);
        assert_eq!(settings.replication.entropy, regia_net::entropy::EntropyMode::Off);
        assert!((net.migrate)(b"\xff", 1).is_err());
        let server = registry
            .iter()
            .find(|f| f.name == "server-toml")
            .expect("registered");
        for version in [1, 2, 3, 4] {
            let text = format!("format_version = {version} # keep\n[levels]\nrotation = [\"arena\"]\n");
            let bytes = (server.migrate)(text.as_bytes(), version).expect("server config upgrades");
            let text = std::str::from_utf8(&bytes).expect("utf8");
            assert!(text.starts_with("format_version = 5 # keep\n"));
            assert_eq!(server_toml_version(&bytes), Ok(Some(5)));
        }
    }

    #[test]
    fn kib_net_nat_config_upgrade_project_migrates_server_toml_v4_to_v5() {
        let registry = formats();
        let server = registry
            .iter()
            .find(|f| f.name == "server-toml")
            .expect("server-toml registered");
        assert_eq!(server.current, 5);
        let v4 = "# header\nformat_version = 4 # keep\n[levels]\nrotation = [\"arena\"]\n[net]\nmtu_probing = true\n";
        let bytes = (server.migrate)(v4.as_bytes(), 4).expect("v4 migrates to v5");
        let text = std::str::from_utf8(&bytes).expect("utf8");
        assert!(
            text.starts_with("# header\nformat_version = 5 # keep\n"),
            "{text}"
        );
        assert_eq!(server_toml_version(&bytes), Ok(Some(5)));
        let v5_off = "format_version = 5\n[levels]\nrotation = [\"arena\"]\n[net]\nport_mapping = false\n";
        let same = (server.migrate)(v5_off.as_bytes(), 5).expect("v5 idempotent");
        assert_eq!(same, v5_off.as_bytes());
        assert!((server.migrate)(b"format_version = 6\n", 6).is_err());
    }

    /// `.netprofile.ron` v1 → v2 (ADR-8522): the version is rewritten, comments and fields stay,
    /// and the result loads with the extrapolation gate off.
    #[test]
    fn netprofile_v1_upgrades_to_v2_with_the_gate_off() {
        let v1 = b"// sniper\nNetProfile(\n    format_version: 1, // pinned\n    priority: 2.0,\n)\n";
        let v2 = migrate_net_profile(v1, 1).expect("migrates");
        let v2 = String::from_utf8(v2).expect("utf-8");
        assert!(v2.starts_with("// sniper\n"), "{v2}");
        assert!(v2.contains("format_version: 2, // pinned"), "{v2}");
        let p = regia_net::profile::NetProfile::from_ron(&v2).expect("loads");
        assert_eq!(p.format_version, 2);
        assert_eq!(p.priority, 2.0);
        assert_eq!(p.extrapolation_gate_m, None);
        assert!(
            migrate_net_profile(b"(priority: 0.0)", 1).is_err(),
            "an invalid profile is not rewritten"
        );
    }

    #[test]
    fn upgrade_project_moves_net_profiles_to_v2() {
        // ADR-8031: v2 adds the optional `rate_tiers`; the step rewrites the version number only.
        let registry = formats();
        let f = registry
            .iter()
            .find(|f| f.name == "netprofile")
            .expect("registered");
        assert_eq!(f.current, 2);
        let old = b"(\n    format_version: 1, // kept\n    priority: 3.0,\n)\n";
        let bytes = (f.migrate)(old, 1).expect("profile upgrades");
        let text = std::str::from_utf8(&bytes).expect("utf8");
        assert_eq!(text, "(\n    format_version: 2, // kept\n    priority: 3.0,\n)\n");
        let p = regia_net::NetProfile::from_ron(text).expect("load");
        assert_eq!((p.format_version, p.priority, p.rate_tiers), (2, 3.0, None));
        assert_eq!(read_ron_version(&bytes), Ok(2));
        // A current file is unchanged; a broken one is refused.
        assert_eq!((f.migrate)(&bytes, 2).expect("current"), bytes);
        assert!((f.migrate)(b"(priority: -1.0)", 1).is_err());
    }

    #[test]
    fn sweep_probes_read_the_versions_they_own() {
        assert_eq!(
            server_toml_version(b"format_version = 1\n[server]\nport = 7777\n"),
            Ok(Some(1))
        );
        assert_eq!(server_toml_version(b"[server]\nport = 7777\n"), Ok(Some(1)));
        // v1 -> v5 (ADR-7950, ADR-8345, ADR-15967): the version line is rewritten, comments and keys stay.
        let v1 = b"# mine\nformat_version = 1 # pinned\n[server]\nport = 7777\n[levels]\nrotation = [\"a.level.ron\"]\n";
        let v5 = migrate_server_toml(v1, 1).expect("migrates");
        let v5 = String::from_utf8(v5).expect("utf-8");
        assert!(v5.contains("format_version = 5 # pinned"), "{v5}");
        assert!(v5.starts_with("# mine\n"), "{v5}");
        assert_eq!(server_toml_version(v5.as_bytes()), Ok(Some(5)));
        let bare = migrate_server_toml(b"[server]\nport = 7777\n", 1).expect("migrates");
        assert_eq!(server_toml_version(&bare), Ok(Some(5)));
        assert!(server_toml_version(b"format_version = \"one\"").is_err());
        assert_eq!(
            permutations_version(br#"{"format_version": 1, "platform": "linux"}"#),
            Ok(Some(1))
        );
        assert!(permutations_version(b"[]").is_err());
        let mut registry = regia_asset::registry::REGISTRY_MAGIC.to_vec();
        registry.extend_from_slice(&1u32.to_le_bytes());
        assert_eq!(asset_registry_version(&registry), Ok(Some(1)));
        assert!(asset_registry_version(b"RGASREG").is_err());
        // Postcard writes a u32 as a LEB128 varint: 1 is one byte, 300 two.
        assert_eq!(postcard_version(&[1, 0, 0]), Ok(Some(1)));
        assert_eq!(postcard_leading_u32(&[0xac, 0x02]), Ok(300));
        assert!(postcard_leading_u32(&[0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(postcard_leading_u32(&[]).is_err());
        let weights = regia_terrain::LayerWeightMap::new(2, 2, 1)
            .expect("map")
            .to_bytes()
            .expect("bytes");
        assert_eq!(
            postcard_version(&weights),
            Ok(Some(regia_terrain::LAYER_WEIGHTS_FORMAT_VERSION))
        );
        assert_eq!(data_table_version(b"// rows\n[(\"a\", (hp: 1))]"), Ok(Some(0)));
        assert_eq!(
            data_table_version(b"(format_version: 1, row_type: \"x\", rows: {})"),
            Ok(Some(1))
        );
        assert!(data_table_version(b"5").is_err());
    }

    #[test]
    fn session_v1_upgrades_to_v2_keeping_its_text() {
        let v1 = "// smoke\n(format_version: 1, build: Packaged(path: \"game\"), roles: [(name: \"game\", kind: Game)])\n";
        let out = String::from_utf8(migrate_session(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(out, v1.replace("format_version: 1", "format_version: 2"));
        assert_eq!(
            regia_project_upgrade::session::Session::parse(&out)
                .expect("parses")
                .format_version,
            2
        );
        // Not a valid session: refused, not rewritten.
        assert!(migrate_session(b"(format_version: 1, build: Packaged(path: \"g\"), roles: [])", 1).is_err());
        assert!(migrate_session(b"\xff", 1).is_err());
    }

    #[test]
    fn validation_v1_upgrades_to_v2_keeping_its_text() {
        let v1 = "// project validation\n(format_version: 1, cook: Warn, exclude: [\"assets/dev/**\"])\n";
        let out = String::from_utf8(migrate_validation(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(out, v1.replace("format_version: 1", "format_version: 2"));
        let parsed = regia_asset_pipeline::validation_rules::ValidationFile::from_ron(&out).expect("parses");
        assert_eq!(
            parsed.format_version,
            regia_asset_pipeline::validation_rules::VALIDATION_FILE_FORMAT_VERSION
        );
        assert_eq!(
            parsed.write_check.mode,
            regia_asset_pipeline::validation_rules::WriteCheckMode::Report
        );
        // Not a valid file: refused, not rewritten.
        assert!(migrate_validation(b"(format_version: 1, bogus: true)", 1).is_err());
        assert!(migrate_validation(b"\xff", 1).is_err());
    }

    #[test]
    fn source_lint_v1_upgrades_to_v2_keeping_its_text() {
        let v1 =
            "// project policy\n(format_version: 1, defaults: (geometry: Some((max_findings: Some(64)))))\n";
        let out = String::from_utf8(migrate_source_lint(v1.as_bytes(), 1).expect("migrates")).expect("utf8");
        assert_eq!(out, v1.replace("format_version: 1", "format_version: 2"));
        let policy = regia_asset_pipeline::source_lint::SourceLintPolicy::from_ron(&out).expect("parses");
        assert_eq!(
            policy.format_version,
            regia_asset_pipeline::source_lint::SOURCE_LINT_POLICY_VERSION
        );
        // Not a valid policy: refused, not rewritten.
        assert!(migrate_source_lint(b"(format_version: 1, defaults: (unknown_field: 1))", 1).is_err());
        assert!(migrate_source_lint(b"\xff", 1).is_err());
    }

    #[test]
    fn data_table_v0_upgrades_to_the_v1_envelope() {
        let v0 = b"[(\"goblin\", (hp: 10)), (\"orc\", (hp: 20))]";
        let out = String::from_utf8(migrate_data_table(v0, 0).expect("migrates")).expect("utf8");
        assert_eq!(data_table_version(out.as_bytes()), Ok(Some(1)), "{out}");
        assert!(out.contains("goblin") && out.contains("orc"), "{out}");
        assert!(migrate_data_table(b"not ron", 0).is_err());
    }

    #[test]
    fn data_asset_editor_envelope_upgrades_to_the_runtime_envelope() {
        let v0 = b"(\n    format_version: 1,\n    type_path: \"my_game::Wave\",\n    value: (\n        count: 3,\n    ),\n)\n";
        assert_eq!(data_asset_version(v0), Ok(Some(0)));
        let out = String::from_utf8(migrate_data_asset(v0, 0).expect("migrates")).expect("utf8");
        assert_eq!(data_asset_version(out.as_bytes()), Ok(Some(1)), "{out}");
        let header = regia_asset::data_asset::DataAssetFile::header(&out).expect("runtime header");
        assert_eq!(header.type_path, "my_game::Wave");
        assert!(out.starts_with("DataAsset(") && out.contains("count: 3"), "{out}");
        assert!(migrate_data_asset(b"not ron", 0).is_err());
        assert!(data_asset_version(b"not ron").is_err());
        let short = b"(format_version: 1, type_path: \"Wave\", value: ())";
        assert!(
            migrate_data_asset(short, 0).is_err(),
            "a short name is refused, not written broken"
        );
    }

    #[test]
    fn input_overrides_v1_upgrades_to_v2() {
        let v1 = b"(contexts: {\"gameplay\": {\"jump\": (action: \"jump\", input: Key(\"KeyJ\"))}})";
        assert_eq!(read_implicit_v1(v1), Ok(1));
        let out = migrate_input_overrides(v1, 1).expect("migrates");
        assert_eq!(read_implicit_v1(&out), Ok(regia_input::OVERRIDES_VERSION));
        let text = std::str::from_utf8(&out).expect("utf8");
        let back = regia_input::InputOverrides::from_ron(text).expect("re-parses");
        assert_eq!(back.contexts["gameplay"]["jump"].action, "jump", "{text}");
        assert!(back.slots.is_empty());
        assert!(migrate_input_overrides(b"(contexts: 5)", 1).is_err());

        let v2 = b"(format_version: 2, contexts: {\"gameplay\": {\"jump\": (action: \"jump\", input: Key(\"KeyJ\"))}})";
        assert_eq!(read_implicit_v1(v2), Ok(2));
        let out = migrate_input_overrides(v2, 2).expect("migrates");
        assert_eq!(read_implicit_v1(&out), Ok(regia_input::OVERRIDES_VERSION));
        let text = std::str::from_utf8(&out).expect("utf8");
        let back = regia_input::InputOverrides::from_ron(text).expect("re-parses");
        assert_eq!(back.contexts["gameplay"]["jump"].action, "jump", "{text}");
    }

    #[test]
    fn demo_v1_upgrades_to_v2_with_empty_timestamps() {
        let v1 = "(header:(format_version:1,engine_version:\"0.2.6\",build_hash:\"\",content_hash:\"\",\
                  seed:1,level:\"l\",tick_rate_hz:60,step_count:1,keyframe_interval:0),\
                  actions:[\"Move\"],steps:[[(0.5,0.0,0.0)]],\
                  keyframes:[(tick:0,state_hash:7,snapshot_hex:\"\"),(tick:1,state_hash:8,snapshot_hex:\"\")])\n\
                  // regia-demo-end\n";
        assert_eq!(demo_file_version(v1.as_bytes()), Ok(Some(1)));
        let out = migrate_demo(v1.as_bytes(), 1).expect("migrates");
        assert_eq!(demo_file_version(&out), Ok(Some(2)));
        let demo = regia::framework::demo::DemoRecording::from_ron(std::str::from_utf8(&out).expect("utf8"))
            .expect("re-parses");
        assert_eq!(demo.steps[0][0].x, 0.5);
        assert!(demo.timestamps.is_empty());
        // Not a demo at all: skipped, not an error; a cut-off demo has no end marker either.
        assert_eq!(demo_file_version(b"(version: 1)"), Ok(None));
        assert!(migrate_demo(b"\xff", 1).is_err());
    }

    #[test]
    fn statetree_v1_upgrades_by_rewriting_only_the_version() {
        let cur = regia_ai::state_tree::STATE_TREE_FORMAT_VERSION;
        let v1 = "// guard\n(\n    format_version: 1,\n    root: \"R\",\n    states: [(name: \"R\")],\n)\n";
        let out = migrate_statetree(v1.as_bytes(), 1).expect("migrates");
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(
            text,
            v1.replace("format_version: 1", &format!("format_version: {cur}"))
        );
        assert!(regia_ai::state_tree::StateTreeDef::from_ron(&text).is_ok());
        // A file already at the current version is returned unchanged; garbage is an error.
        assert_eq!(
            migrate_statetree(text.as_bytes(), cur).expect("unchanged"),
            text.as_bytes()
        );
        assert!(migrate_statetree(b"\xff", 1).is_err());
    }

    #[test]
    fn spatialquery_v1_upgrades_by_rewriting_only_the_version() {
        let v1 = "// flank\n(\n    format_version: 1,\n    name: \"q\",\n    item_type: Point,\n    \
                  generator: AtAnchor(anchor: Asker),\n)\n";
        let out = migrate_spatialquery(v1.as_bytes(), 1).expect("migrates");
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(text, v1.replace("format_version: 1", "format_version: 2"));
        assert!(regia_ai::spatial_query::SpatialQueryAsset::parse(&text).is_ok());
        assert_eq!(
            migrate_spatialquery(text.as_bytes(), 2).expect("unchanged"),
            text.as_bytes()
        );
        assert!(migrate_spatialquery(b"\xff", 1).is_err());
    }

    #[test]
    fn no_migration_errors_on_an_older_version() {
        let err = no_migration(b"", 0).expect_err("no older versions exist");
        assert!(err.contains("v0"), "{err}");
    }

    /// The `--write` path, exercised through the real [`run_with`] code (not a hand-rolled copy):
    /// a synthetic format with a v0 → v1 step is migrated in place and the original is kept as
    /// `<file>.bak`.
    #[test]
    fn write_migrates_in_place_with_a_backup() {
        let dir = std::env::temp_dir().join(format!("regia-upgrade-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file = dir.join("thing.custom");
        std::fs::write(&file, "(version: 0)").expect("fixture");

        // A migrator that rewrites `version: 0` to `version: 1` — the step `upgrade-project --write`
        // points at for a future format bump.
        let synthetic = Format {
            name: "custom",
            suffixes: &[".custom"],
            current: 1,
            source: VersionSource::Ron,
            migrate: |bytes, from| {
                assert_eq!(from, 0);
                let text = String::from_utf8(bytes.to_vec()).expect("utf8");
                Ok(text.replace("version: 0", "version: 1").into_bytes())
            },
        };

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &[synthetic]).expect("--write migrates in place");

        // The file was rewritten in place, and the original was backed up first.
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "(version: 1)");
        assert_eq!(
            std::fs::read_to_string(dir.join("thing.custom.bak")).expect("backup"),
            "(version: 0)"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `.voxfield` files through the real registry: a v1 file is planned as current and left as it is, a newer one is
    /// planned with its version, and a corrupt one is skipped. No byte of any of them changes.
    #[test]
    fn upgrade_project_knows_voxfield_v1() {
        use regia_voxel_core::{
            Material, VOXFIELD_FORMAT, VOXFIELD_VERSION, VolumeId, VolumeSpec, VoxelField,
        };
        let dir = regia_test_utils::unique_temp_dir("upgrade-voxfield");
        let spec = VolumeSpec {
            id: VolumeId(1),
            voxel_mm: 250,
            origin_mm: [0; 3],
            bricks: [2; 3],
            rim: 4,
            below: Material(1),
            above: Material::AIR,
        };
        let field = VoxelField::new(&[spec], Material(1)).expect("a valid volume");
        let mut good = Vec::new();
        field.encode(&mut good);
        let mut newer = good.clone();
        newer[4..8].copy_from_slice(&(VOXFIELD_VERSION + 1).to_le_bytes());
        // A solid slot with material 0.
        let mut corrupt = good.clone();
        corrupt[64 + 32 + 1] = 0;
        let files = [
            ("good.voxfield", &good),
            ("newer.voxfield", &newer),
            ("corrupt.voxfield", &corrupt),
        ];
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).expect("write");
        }

        let plan = plan_with(&dir, &formats()).expect("plan");
        let planned: Vec<(String, &str, u32, u32)> = plan
            .iter()
            .map(|p| (p.path.display().to_string(), p.format, p.found, p.current))
            .collect();
        assert_eq!(
            planned,
            [
                ("good.voxfield".to_string(), VOXFIELD_FORMAT, 1, VOXFIELD_VERSION),
                (
                    "newer.voxfield".to_string(),
                    VOXFIELD_FORMAT,
                    VOXFIELD_VERSION + 1,
                    VOXFIELD_VERSION
                ),
            ]
        );
        let reported = read_voxfield_version(&corrupt).expect_err("the slot is not valid");
        assert!(reported.starts_with("voxfield_corrupt: "), "{reported}");

        std::fs::remove_file(dir.join("newer.voxfield")).expect("remove");
        let args = UpgradeProjectArgs {
            project: dir.to_path_buf(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        assert_eq!(std::fs::read(dir.join("good.voxfield")).expect("good"), good);
        assert_eq!(
            std::fs::read(dir.join("corrupt.voxfield")).expect("corrupt"),
            corrupt
        );
        assert!(!dir.join("good.voxfield.bak").exists());
        assert!(!dir.join("corrupt.voxfield.bak").exists());
    }

    /// Cooked voxel far v1 → v2 through the real registry (ADR-2655): a v1 proxy in the dev cache
    /// is rewritten at v2 with a backup and loads to the same proxy; a cooked image is untouched.
    #[test]
    fn upgrade_project_rewrites_v1_voxel_far_proxies() {
        use regia::render::visbuffer::{
            VOXEL_FAR_FORMAT_VERSION, VOXEL_FAR_TYPE_PATH, VoxelBrick, VoxelFarProxy, VoxelLevel,
            VoxelSample, cooked_voxel_far_file_version,
        };
        use regia_asset::{AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file};
        let dir = std::env::temp_dir().join(format!("regia-upgrade-voxel-far-{}", std::process::id()));
        let cache = dir.join(".regia/cooked/linux");
        std::fs::create_dir_all(&cache).expect("tmp dir");
        // One voxel at one level: the v1 blob is the current one at version 1 without the box array
        // (one u32), the sampled box errors (one f32 per level, v3) and the coverage count (one
        // u32, v4); the v3 blob is the current one without the coverage count (ADR-3227).
        let proxy = VoxelFarProxy {
            origin: [0.0; 3],
            extent: 1.0,
            bounds: [0.5, 0.5, 0.5, 0.9],
            source_triangles: 2,
            levels: vec![VoxelLevel {
                resolution: 1,
                voxel_size: 1.0,
                error: 1.732_050_8,
                brick_offset: 0,
                brick_count: 1,
            }],
            bricks: vec![VoxelBrick {
                coord: 0,
                voxel_offset: 0,
                mask_lo: 1,
                mask_hi: 0,
            }],
            voxels: vec![VoxelSample::new([0.0, 1.0, 0.0], [0.5; 3], 1.0, [0.0; 2])],
            extents: Vec::new(),
            sampled_errors: Vec::new(),
            coverage: Vec::new(),
        };
        let mut v1 = proxy.to_bytes();
        v1[4..8].copy_from_slice(&1u32.to_le_bytes());
        v1.truncate(v1.len() - 12);
        let mut v3 = proxy.to_bytes();
        v3[4..8].copy_from_slice(&3u32.to_le_bytes());
        v3.truncate(v3.len() - 4);
        let header = |tag: regia_core::id::TypePathHash, len: usize| CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: tag,
            asset_id: AssetId::new_random(),
            importer_version: 1,
            dependencies: vec![],
            payload_len: len as u64,
        };
        let tag = regia_core::id::TypePathHash::of(VOXEL_FAR_TYPE_PATH);
        let file = encode_cooked_file(&header(tag, v1.len()), &v1).expect("voxel file");
        let image = encode_cooked_file(&header(AssetTypeTag::image().0, 3), b"abc").expect("image file");
        let file3 = encode_cooked_file(&header(tag, v3.len()), &v3).expect("voxel v3 file");
        assert_eq!(cooked_voxel_far_file_version(&file3), Ok(Some(3)));
        std::fs::write(cache.join("voxels.fckd"), &file).expect("write");
        std::fs::write(cache.join("voxels3.fckd"), &file3).expect("write");
        std::fs::write(cache.join("image.fckd"), &image).expect("write");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        let migrated = std::fs::read(cache.join("voxels.fckd")).expect("voxels");
        assert_eq!(
            cooked_voxel_far_file_version(&migrated),
            Ok(Some(VOXEL_FAR_FORMAT_VERSION))
        );
        assert_eq!(VoxelFarProxy::from_cooked_file(&migrated).expect("v2"), proxy);
        assert_eq!(
            std::fs::read(cache.join("voxels.fckd.bak")).expect("backup"),
            file
        );
        let migrated3 = std::fs::read(cache.join("voxels3.fckd")).expect("voxels3");
        assert_eq!(
            cooked_voxel_far_file_version(&migrated3),
            Ok(Some(VOXEL_FAR_FORMAT_VERSION))
        );
        assert_eq!(VoxelFarProxy::from_cooked_file(&migrated3).expect("v4"), proxy);
        assert_eq!(std::fs::read(cache.join("image.fckd")).expect("image"), image);
        assert!(!cache.join("image.fckd.bak").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Cooked mesh v1 → v2 through the real registry: a v1 `.fckd` mesh in the dev cache is
    /// rewritten at v2 (with a backup) and loads to the same vertices; a cooked image beside it
    /// is not touched.
    #[test]
    fn write_upgrades_v1_cooked_meshes_and_skips_other_cooked_files() {
        use regia_asset::{
            AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, CookedIndexWidth, CookedMesh,
            encode_cooked_file, load_mesh_bytes, pack_importer_version,
        };
        let dir = std::env::temp_dir().join(format!("regia-upgrade-mesh-{}", std::process::id()));
        let cache = dir.join(".regia/cooked/linux");
        std::fs::create_dir_all(&cache).expect("tmp dir");
        let mesh = CookedMesh {
            aabb_min: [0.0; 3],
            aabb_max: [1.0, 1.0, 0.0],
            bounding_sphere: [0.5, 0.5, 0.0, 0.8],
            stream_positions: [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
                .iter()
                .flat_map(|f| f.to_le_bytes())
                .collect(),
            stream_normals_tangents: vec![0u8; 3 * 8],
            stream_uv0: vec![0u8; 3 * 4],
            indices: [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect(),
            index_width: CookedIndexWidth::U16,
            vertex_count: 3,
            lods: vec![],
            submeshes: vec![],
            lod_metric: regia_asset::LOD_METRIC_ERROR,
            format_version: regia_asset::COOKED_MESH_FORMAT_VERSION,
            skin: None,
            stream_color0: Vec::new(),
            morph_targets: Vec::new(),
            skin_influences: regia_asset::DEFAULT_SKIN_INFLUENCES,
            stream_uv1: Vec::new(),
            deform_weights: Vec::new(),
            stream_curvature: Vec::new(),
        };
        let header = |tag: AssetTypeTag, len: usize| CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: tag.0,
            asset_id: AssetId::new_random(),
            importer_version: pack_importer_version(1, 7, 0),
            dependencies: vec![],
            payload_len: len as u64,
        };
        let v1 = mesh.to_postcard_v1().expect("v1 payload");
        let mesh_file = encode_cooked_file(&header(AssetTypeTag::mesh(), v1.len()), &v1).expect("mesh file");
        let image_file = encode_cooked_file(&header(AssetTypeTag::image(), 3), b"abc").expect("image file");
        std::fs::write(cache.join("mesh.fckd"), &mesh_file).expect("write mesh");
        std::fs::write(cache.join("image.fckd"), &image_file).expect("write image");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");

        let migrated = std::fs::read(cache.join("mesh.fckd")).expect("mesh");
        assert_eq!(
            regia_asset::cooked_mesh_file_version(&migrated).expect("version"),
            Some(regia_asset::COOKED_MESH_FORMAT_VERSION)
        );
        assert_eq!(
            std::fs::read(cache.join("mesh.fckd.bak")).expect("backup"),
            mesh_file
        );
        assert_eq!(
            load_mesh_bytes(&migrated).expect("v2").mesh,
            load_mesh_bytes(&mesh_file).expect("v1").mesh
        );
        assert_eq!(
            std::fs::read(cache.join("image.fckd")).expect("image"),
            image_file
        );
        assert!(!cache.join("image.fckd.bak").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Cooked model v1 → v2 (ADR-13214): `--write` rewrites a v1 `model` sub-asset at v2 with an
    /// empty node table, parts and cooked header kept; a cooked image beside it is not touched.
    #[test]
    fn write_upgrades_v1_cooked_models_and_skips_other_cooked_files() {
        use regia_asset::{
            AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, CookedModel, CookedModelPart,
            decode_cooked_file, encode_cooked_file, pack_importer_version,
        };
        let dir = regia_test_utils::unique_temp_dir("upgrade-model-v1");
        let cache = dir.join(".regia/cooked/linux");
        std::fs::create_dir_all(&cache).expect("tmp dir");
        let model = CookedModel {
            version: regia_asset::COOKED_MODEL_VERSION,
            parts: vec![CookedModelPart {
                mesh: AssetId::new_random(),
                material: Some(AssetId::new_random()),
                node: "Hull".into(),
                node_index: None,
            }],
            nodes: Vec::new(),
        };
        let header = |tag: AssetTypeTag, len: usize| CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: tag.0,
            asset_id: AssetId::new_random(),
            importer_version: pack_importer_version(1, 14, 3),
            dependencies: vec![],
            payload_len: len as u64,
        };
        let v1 = model.to_postcard_v1().expect("v1 payload");
        let model_file =
            encode_cooked_file(&header(AssetTypeTag::model(), v1.len()), &v1).expect("model file");
        let image_file = encode_cooked_file(&header(AssetTypeTag::image(), 3), b"abc").expect("image file");
        std::fs::write(cache.join("model.fckd"), &model_file).expect("write model");
        std::fs::write(cache.join("image.fckd"), &image_file).expect("write image");
        assert_eq!(regia_asset::cooked_model_file_version(&model_file), Ok(Some(1)));

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");

        let migrated = std::fs::read(cache.join("model.fckd")).expect("model");
        assert_eq!(
            regia_asset::cooked_model_file_version(&migrated),
            Ok(Some(regia_asset::COOKED_MODEL_VERSION))
        );
        assert_eq!(
            std::fs::read(cache.join("model.fckd.bak")).expect("backup"),
            model_file
        );
        let (old_header, _) = decode_cooked_file(&model_file).expect("v1 file");
        let (new_header, payload) = decode_cooked_file(&migrated).expect("v2 file");
        assert_eq!(new_header.asset_id, old_header.asset_id);
        assert_eq!(new_header.importer_version, old_header.importer_version);
        assert_eq!(CookedModel::from_postcard(payload).expect("v2"), model);
        assert_eq!(
            std::fs::read(cache.join("image.fckd")).expect("image"),
            image_file
        );
        assert!(!cache.join("image.fckd.bak").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Cooked mesh v2 (ADR-1622) and v3 (ADR-15400, ADR-16579): `--write` rewrites each at the current
    /// version with four skin influences, no deform weights, no second UV set and no curvature stream,
    /// and it loads to the same mesh as before. A v4 mesh is current with or without curvatures
    /// (ADR-16822), so its file stays as it is.
    #[test]
    fn write_upgrades_v2_and_v3_cooked_meshes_and_leaves_v4_alone() {
        use regia_asset::{
            AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, CookedIndexWidth, CookedMesh,
            encode_cooked_file, load_mesh_bytes, pack_importer_version,
        };
        let dir = regia_test_utils::unique_temp_dir("upgrade-mesh-v2");
        let cache = dir.join(".regia/cooked/linux");
        std::fs::create_dir_all(&cache).expect("tmp dir");
        let mesh = CookedMesh {
            aabb_min: [0.0; 3],
            aabb_max: [1.0, 1.0, 0.0],
            bounding_sphere: [0.5, 0.5, 0.0, 0.8],
            stream_positions: [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
                .iter()
                .flat_map(|f| f.to_le_bytes())
                .collect(),
            stream_normals_tangents: vec![0u8; 3 * 8],
            stream_uv0: vec![0u8; 3 * 4],
            indices: [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect(),
            index_width: CookedIndexWidth::U16,
            vertex_count: 3,
            lods: vec![],
            submeshes: vec![],
            lod_metric: regia_asset::LOD_METRIC_ERROR,
            format_version: regia_asset::COOKED_MESH_FORMAT_VERSION,
            skin: None,
            stream_color0: Vec::new(),
            morph_targets: Vec::new(),
            skin_influences: regia_asset::DEFAULT_SKIN_INFLUENCES,
            stream_uv1: Vec::new(),
            deform_weights: Vec::new(),
            stream_curvature: Vec::new(),
        };
        let old_versions = [
            ("mesh_v2.fckd", 2, mesh.to_postcard_v2().expect("v2 payload")),
            ("mesh_v3.fckd", 3, mesh.to_postcard_v3().expect("v3 payload")),
            ("mesh_v4.fckd", 4, mesh.to_postcard().expect("v4 payload")),
        ];
        let mut old_files = Vec::new();
        for (name, version, payload) in &old_versions {
            let header = CookedHeader {
                format_version: COOKED_FORMAT_VERSION,
                type_tag: AssetTypeTag::mesh().0,
                asset_id: AssetId::new_random(),
                importer_version: pack_importer_version(1, 7, 0),
                dependencies: vec![],
                payload_len: payload.len() as u64,
            };
            let file = encode_cooked_file(&header, payload).expect("mesh file");
            assert_eq!(
                regia_asset::cooked_mesh_file_version(&file).expect("version"),
                Some(*version),
                "{name}"
            );
            std::fs::write(cache.join(name), &file).expect("write mesh");
            old_files.push((*name, file));
        }
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        for (name, old_file) in &old_files {
            let migrated = std::fs::read(cache.join(name)).expect("mesh");
            assert_eq!(
                regia_asset::cooked_mesh_file_version(&migrated).expect("version"),
                Some(regia_asset::COOKED_MESH_FORMAT_VERSION),
                "{name}"
            );
            let is_current = *name == "mesh_v4.fckd";
            assert_eq!(migrated == *old_file, is_current, "{name}");
            assert_eq!(cache.join(format!("{name}.bak")).exists(), !is_current, "{name}");
            let upgraded = load_mesh_bytes(&migrated).expect("migrated mesh");
            assert!(upgraded.deform_weights.is_empty(), "{name}");
            let loaded = upgraded.mesh;
            assert_eq!(
                loaded,
                load_mesh_bytes(old_file).expect("old mesh").mesh,
                "{name}"
            );
            assert!(loaded.curvatures.is_empty(), "{name}");
            assert!(loaded.uv1.is_empty(), "{name}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Cooked mesh v3 → current (ADR-16579, ADR-15400, ADR-16983): `--write` rewrites a v3 mesh with an
    /// empty `uv1` stream and no deform weights while preserving `uv0`.
    #[test]
    fn kib_asset_cooked_lightmap_write_upgrades_v3_cooked_meshes() {
        use regia_asset::{
            AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, CookedHeader, CookedIndexWidth, CookedMesh,
            encode_cooked_file, load_mesh_bytes, pack_importer_version,
        };
        let dir = regia_test_utils::unique_temp_dir("upgrade-mesh-v3");
        let cache = dir.join(".regia/cooked/linux");
        std::fs::create_dir_all(&cache).expect("tmp dir");
        let uv0_raw: Vec<u8> = [0u16, 0, 0x3C00, 0, 0, 0x3C00]
            .iter()
            .flat_map(|h| h.to_le_bytes())
            .collect();
        let mesh = CookedMesh {
            aabb_min: [0.0; 3],
            aabb_max: [1.0, 1.0, 0.0],
            bounding_sphere: [0.5, 0.5, 0.0, 0.8],
            stream_positions: [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
                .iter()
                .flat_map(|f| f.to_le_bytes())
                .collect(),
            stream_normals_tangents: vec![0u8; 3 * 8],
            stream_uv0: uv0_raw,
            indices: [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect(),
            index_width: CookedIndexWidth::U16,
            vertex_count: 3,
            lods: vec![],
            submeshes: vec![],
            lod_metric: regia_asset::LOD_METRIC_ERROR,
            format_version: regia_asset::COOKED_MESH_FORMAT_VERSION,
            skin: None,
            stream_color0: Vec::new(),
            morph_targets: Vec::new(),
            skin_influences: regia_asset::DEFAULT_SKIN_INFLUENCES,
            stream_uv1: Vec::new(),
            deform_weights: Vec::new(),
            stream_curvature: Vec::new(),
        };
        let v3 = mesh.to_postcard_v3().expect("v3 payload");
        let header = CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: AssetTypeTag::mesh().0,
            asset_id: AssetId::new_random(),
            importer_version: pack_importer_version(1, 7, 0),
            dependencies: vec![],
            payload_len: v3.len() as u64,
        };
        let mesh_file = encode_cooked_file(&header, &v3).expect("mesh file");
        assert_eq!(
            regia_asset::cooked_mesh_file_version(&mesh_file).expect("version"),
            Some(3)
        );
        std::fs::write(cache.join("mesh.fckd"), &mesh_file).expect("write mesh");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        let migrated = std::fs::read(cache.join("mesh.fckd")).expect("mesh");
        assert_eq!(
            regia_asset::cooked_mesh_file_version(&migrated).expect("version"),
            Some(regia_asset::COOKED_MESH_FORMAT_VERSION)
        );
        let upgraded = load_mesh_bytes(&migrated).expect("v4");
        assert!(upgraded.deform_weights.is_empty());
        let loaded = upgraded.mesh;
        assert_eq!(loaded, load_mesh_bytes(&mesh_file).expect("v3").mesh);
        assert!(loaded.uv1.is_empty());
        assert_eq!(loaded.uvs, vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on an older file with no registered step is a clear error, not a silent no-op or
    /// a corrupted rewrite.
    #[test]
    fn write_without_a_migrator_is_an_error() {
        let dir = std::env::temp_dir().join(format!("regia-upgrade-nomig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        std::fs::write(dir.join("thing.custom"), "(version: 0)").expect("fixture");

        let no_step = Format {
            name: "custom",
            suffixes: &[".custom"],
            current: 1,
            source: VersionSource::Ron,
            migrate: no_migration,
        };
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let err = run_with(&args, &[no_step]).expect_err("no migrator must fail");
        assert!(format!("{err:#}").contains("v0"), "{err:#}");
        // The file is untouched.
        assert_eq!(
            std::fs::read_to_string(dir.join("thing.custom")).expect("read"),
            "(version: 0)"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-8811: a failing file next to a level directory that needs migration leaves the
    /// directory byte-identical and removes its staged copy; once the file is gone the same run
    /// swaps the migrated directory in, keeps the original as `.bak` and leaves no staged copy.
    #[test]
    fn a_failing_file_leaves_a_level_directory_untouched_and_unstaged() {
        let project = regia_test_utils::unique_temp_dir("upgrade_two_phase_dir");
        let levels = project.join("assets/levels");
        let root = levels.join("hall.level.d");
        let mut scene = regia_scene::format::SceneFile::new();
        let guid = regia_core::id::Guid::from_u128(0xef);
        scene.entities.push(regia_scene::format::SceneEntity {
            guid,
            ..Default::default()
        });
        regia_scene::level_dir::write_level_dir(&root, &scene).expect("write dir");
        let entity = root.join(regia_scene::level_dir::entity_rel_path(guid));
        let current = regia_scene::format::SCENE_FORMAT_VERSION;
        let text = std::fs::read_to_string(&entity).expect("read");
        std::fs::write(
            &entity,
            text.replace(
                &format!("scene_format_version: {current}"),
                &format!("scene_format_version: {}", current - 1),
            ),
        )
        .expect("age the file");
        assert!(plan_level_dirs(&project).expect("dirs")[0].needs_migration());
        std::fs::write(project.join("broken.custom"), "(version: 0)").expect("fixture");
        let picky = || Format {
            name: "custom",
            suffixes: &[".custom"],
            current: 1,
            source: VersionSource::Ron,
            migrate: |_, _| Err("this fixture does not migrate".into()),
        };
        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let snapshot = |dir: &Path| -> Vec<(PathBuf, Vec<u8>)> {
            let mut out = Vec::new();
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(&d).expect("list").filter_map(Result::ok) {
                    if e.path().is_dir() {
                        stack.push(e.path());
                    } else {
                        out.push((e.path(), std::fs::read(e.path()).expect("read")));
                    }
                }
            }
            out.sort();
            out
        };
        let before = snapshot(&project);
        let err = format!("{:#}", run_with(&args, &[picky()]).expect_err("the file fails"));
        assert!(err.contains("broken.custom"), "{err}");
        assert_eq!(
            snapshot(&project),
            before,
            "the project is byte-identical, no staged or .bak file"
        );
        let names = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .expect("list")
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&levels), ["hall.level.d"], "no staged copy is left");

        std::fs::remove_file(project.join("broken.custom")).expect("drop the bad file");
        run_with(&args, &[picky()]).expect("the directory migrates alone");
        assert_eq!(names(&levels), ["hall.level.d", "hall.level.d.bak"]);
        assert!(!plan_level_dirs(&project).expect("dirs")[0].needs_migration());
        std::fs::remove_dir_all(&project).ok();
    }

    /// A project holding `assets/levels/hall.level.d` (current versions) and the staged copy of it
    /// a killed `--write` left (`.hall.level.d.<pid>.stage/hall.level.d`). Returns (project, stage).
    fn project_with_stale_stage(tag: &str) -> (PathBuf, PathBuf) {
        let project = regia_test_utils::unique_temp_dir(tag);
        let levels = project.join("assets/levels");
        let root = levels.join("hall.level.d");
        let mut scene = regia_scene::format::SceneFile::new();
        scene.entities.push(regia_scene::format::SceneEntity {
            guid: regia_core::id::Guid::from_u128(0xfe),
            ..Default::default()
        });
        regia_scene::level_dir::write_level_dir(&root, &scene).expect("write dir");
        let stage = levels.join(".hall.level.d.999999.stage");
        copy_dir(&root, &stage.join("hall.level.d")).expect("stale staged copy");
        (project, stage)
    }

    /// ADR-8861: a staged copy an interrupted `--write` left is not a second
    /// level: the upgrade plan sees one level directory and no file inside the staging directory.
    #[test]
    fn a_stale_stage_directory_is_not_a_second_level() {
        let (project, _stage) = project_with_stale_stage("upgrade_stale_stage_plan");
        let dirs = plan_level_dirs(&project).expect("dirs");
        let paths: Vec<String> = dirs.iter().map(|d| distribution::slash_path(&d.path)).collect();
        assert_eq!(paths, ["assets/levels/hall.level.d"], "exactly one level");
        let files = plan_with(&project, &formats()).expect("files");
        assert!(
            files.iter().all(|f| !f.path.to_string_lossy().contains(".stage")),
            "no file of the staged copy is planned: {:?}",
            files
                .iter()
                .map(|f| f.path.display().to_string())
                .collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(&project).ok();
    }

    /// ADR-8861: the dry run says it would remove a stale staging directory and changes nothing;
    /// `--write` removes it with a printed note.
    #[test]
    fn a_stale_stage_directory_is_reported_by_the_dry_run_and_removed_by_write() {
        let (project, stage) = project_with_stale_stage("upgrade_stale_stage_clean");
        let lines = clean_stale_stage_dirs(&project, false);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(".hall.level.d.999999.stage") && lines[0].contains("would remove"),
            "{lines:?}"
        );
        let mut args = UpgradeProjectArgs {
            project: project.clone(),
            write: false,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("dry run");
        assert!(stage.join("hall.level.d").is_dir(), "the dry run changes nothing");
        args.write = true;
        run_with(&args, &formats()).expect("write");
        assert!(!stage.exists(), "--write removed the stale staging directory");
        assert!(
            project.join("assets/levels/hall.level.d").is_dir(),
            "the level stays"
        );
        assert!(clean_stale_stage_dirs(&project, true).is_empty());
        std::fs::remove_dir_all(&project).ok();
    }

    /// ADR-8811: `--write` is two-phase. Three old files where the second (and third) migrator
    /// fail: every migration runs first, nothing is renamed, every file stays byte-identical, no
    /// staged or `.bak` file is left behind, and the error names every failing file.
    #[test]
    fn a_failing_migrator_leaves_every_file_untouched() {
        let dir = regia_test_utils::unique_temp_dir("upgrade_two_phase");
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let fixtures = [
            ("a.custom", "(version: 0, ok: true)"),
            ("b.custom", "(version: 0, broken: true)"),
            ("c.custom", "(version: 0, broken: true)"),
        ];
        for (name, text) in fixtures {
            std::fs::write(dir.join(name), text).expect("fixture");
        }
        let picky = Format {
            name: "custom",
            suffixes: &[".custom"],
            current: 1,
            source: VersionSource::Ron,
            migrate: |bytes, _from| {
                let text = String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?;
                if text.contains("broken") {
                    return Err("this fixture does not migrate".into());
                }
                Ok(text.replace("version: 0", "version: 1").into_bytes())
            },
        };
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let err = format!(
            "{:#}",
            run_with(&args, &[picky]).expect_err("a failing migrator fails the run")
        );
        assert!(
            err.contains("b.custom") && err.contains("c.custom"),
            "every error is listed: {err}"
        );
        for (name, text) in fixtures {
            assert_eq!(
                std::fs::read_to_string(dir.join(name)).expect("read"),
                text,
                "{name} must be byte-identical after a refused run"
            );
        }
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("list")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["a.custom", "b.custom", "c.custom"],
            "no staged or .bak file is left"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` migrates a v1 `.terrain.layers.ron` fixture to the current
    /// [`TERRAIN_LAYERS_FORMAT_VERSION`] (4) through the *real* registry (not a synthetic format),
    /// keeping the original as `<file>.bak`.
    #[test]
    fn write_upgrades_v1_terrain_layers_to_current_version() {
        let dir = std::env::temp_dir().join(format!("regia-upgrade-terrain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file = dir.join("ground.terrain.layers.ron");
        let v1 = r#"// `.terrain.layers.ron` fixture (format version 1) — from `docs/formats/terrain.md`.
TerrainLayers(
    version: 1,
    wetness_default: 0.0,
    layers: [
        LayerDesc(
            name: "ground",
            albedo: (0.18, 0.28, 0.10),
            roughness: 0.95,
            tiling: 8.0,
            slope_min: 0.0,
            slope_max: 0.6,
            altitude_min: -1000.0,
            altitude_max: 1000.0,
            blend_sharpness: 0.15,
            triplanar: false,
        ),
    ],
)
"#;
        std::fs::write(&file, v1).expect("fixture");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 terrain layers");

        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        // The on-disk version must be rewritten to the current format version (peeked raw, so the
        // loader's in-memory migration cannot mask a file that was left at v1).
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated file version"),
            regia_terrain::TERRAIN_LAYERS_FORMAT_VERSION,
            "the v1 file must be rewritten at the current format version"
        );
        // And the migrated file still parses as a valid layer stack.
        let layers = regia_terrain::TerrainLayers::from_ron(&migrated).expect("migrated file still parses");
        assert_eq!(layers.version, regia_terrain::TERRAIN_LAYERS_FORMAT_VERSION);

        let backup = std::fs::read_to_string(dir.join("ground.terrain.layers.ron.bak")).expect("backup");
        assert_eq!(
            read_ron_version(backup.as_bytes()).expect("backup version"),
            1,
            "the .bak keeps the v1 original"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` migrates a v3 `.terrain.layers.ron` (no weather fields)
    /// to v4 (spec 99 § 7.3): the version moves, the stack holds puddles, no layer gains a
    /// weather block, and every v3 field (the ORM slot, the blend knobs) survives.
    #[test]
    fn write_upgrades_v3_terrain_layers_to_v4_weather() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-v3");
        let file = dir.join("ground.terrain.layers.ron");
        let v3 = r#"TerrainLayers(
    version: 3,
    wetness_default: 0.1,
    layers: [
        LayerDesc(
            name: "mud",
            albedo: (0.3, 0.25, 0.2),
            roughness: 0.9,
            tiling: 5.0,
            slope_min: 0.0,
            slope_max: 0.6,
            altitude_min: -1000.0,
            altitude_max: 1000.0,
            blend_sharpness: 0.15,
            triplanar: false,
            orm_texture: Some("mud_orm.png"),
            detail_normal_strength: 0.4,
            height_blend: 0.2,
        ),
    ],
)
"#;
        std::fs::write(&file, v3).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v3 terrain layers");
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        // Through the v4 weather block to the current layer format.
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_terrain::TERRAIN_LAYERS_FORMAT_VERSION
        );
        let layers = regia_terrain::TerrainLayers::from_ron(&migrated).expect("migrated layers parse");
        assert!(layers.puddles);
        assert!(layers.layers[0].weather.is_none());
        assert_eq!(layers.layers[0].orm_texture.as_deref(), Some("mud_orm.png"));
        assert_eq!(layers.layers[0].height_blend, 0.2);
        assert_eq!(layers.wetness_default, 0.1);
        let backup = std::fs::read_to_string(dir.join("ground.terrain.layers.ron.bak")).expect("backup");
        assert_eq!(read_ron_version(backup.as_bytes()).expect("backup version"), 3);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` migrates a v4 `.terrain.layers.ron` (an ORM layer with a
    /// weather block) to v6 (v5 is ADR-3367): the version moves, the ORM map's blue channel stays
    /// unread (`porosity_from_orm` false), the v4 weather block survives, and the v6 aspect and
    /// curvature selections stay off.
    #[test]
    fn write_upgrades_v4_terrain_layers_to_v6_without_reading_orm_blue() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-v4");
        let file = dir.join("ground.terrain.layers.ron");
        let v4 = r#"TerrainLayers(
    version: 4,
    wetness_default: 0.0,
    layers: [
        LayerDesc(
            name: "mud",
            albedo: (0.3, 0.25, 0.2),
            roughness: 0.9,
            tiling: 5.0,
            slope_min: 0.0,
            slope_max: 0.6,
            altitude_min: -1000.0,
            altitude_max: 1000.0,
            blend_sharpness: 0.15,
            triplanar: false,
            orm_texture: Some("mud_orm.png"),
            weather: Some((porosity: Some(0.8), snow: 0.5)),
        ),
    ],
    puddles: false,
)
"#;
        std::fs::write(&file, v4).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v4 terrain layers");
        let mut intermediate: regia_terrain::TerrainLayers = ron::from_str(v4).expect("v4 fixture");
        intermediate.version = regia_core::version::migrate(
            &mut intermediate,
            4,
            regia_terrain::layers::builtin_migrations(),
            5,
        )
        .expect("v4 to v5");
        let v5 = ron::to_string(&intermediate).expect("serialize the v5 step");
        assert_eq!(read_ron_version(v5.as_bytes()).expect("version"), 5);
        assert!(
            !intermediate.layers[0]
                .weather
                .expect("v5 weather")
                .porosity_from_orm
        );
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        assert_eq!(read_ron_version(migrated.as_bytes()).expect("version"), 6);
        let layers = regia_terrain::TerrainLayers::from_ron(&migrated).expect("v6 parses");
        assert_eq!(layers.version, regia_terrain::TERRAIN_LAYERS_FORMAT_VERSION);
        assert!(layers.layers[0].aspect.is_none());
        assert!(layers.layers[0].curvature.is_none());
        assert_eq!(layers.layers[0].orm_texture.as_deref(), Some("mud_orm.png"));
        assert!(!layers.puddles);
        let weather = layers.layers[0].weather.expect("the block survives");
        assert_eq!((weather.porosity, weather.snow), (Some(0.8), 0.5));
        assert!(
            !weather.porosity_from_orm,
            "a v4 ORM map's blue is not reinterpreted"
        );
        let backup = std::fs::read_to_string(dir.join("ground.terrain.layers.ron.bak")).expect("backup");
        assert_eq!(read_ron_version(backup.as_bytes()).expect("backup version"), 4);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A `~` suffix ignores ASCII case and nothing else (ADR-7978).
    #[test]
    fn any_case_suffixes_ignore_only_ascii_case() {
        assert!(owns_name("~terrain.layers.ron", "terrain.layers.ron"));
        assert!(owns_name("~terrain.layers.ron", "Ground.Terrain.Layers.RON"));
        assert!(!owns_name("~terrain.layers.ron", "terrain.layers.ron.bak"));
        assert!(!owns_name("~terrain.layers.ron", "errain.layers.ron"));
        assert!(!owns_name("~terrain.layers.ron", "forest.layers.ron"));
        // The plain and whole-name forms stay case-sensitive.
        assert!(!owns_name(".bt.ron", "guard.BT.ron"));
        assert!(!owns_name("/net.ron", "Net.ron"));
    }

    /// The terrain-layers row owns exactly the file names the cook (`discover_terrains`) and the live
    /// loader (`SourceKind::TerrainLayers`) take as a terrain layer file, a map's plain
    /// `terrain.layers.ron` included (a partner game CONTENT_050, ADR-7978), and no other row claims them.
    #[test]
    fn terrain_layers_row_owns_the_names_the_cook_and_loader_accept() {
        let registry = formats();
        let row = registry
            .iter()
            .find(|f| f.name == "terrain-layers")
            .expect("registered");
        for name in [
            "terrain.layers.ron",
            "Terrain.Layers.ron",
            "ground.terrain.layers.ron",
            "GROUND.TERRAIN.LAYERS.RON",
            "groundterrain.layers.ron",
            "terrain.layers.ron.bak",
            "terrain.layers.ron~",
            "forest.layers.ron",
            "terrain.layer.ron",
            "layers.ron",
        ] {
            let path = Path::new("maps/forest/textures").join(name);
            let cook = !regia_asset_pipeline::discover_terrains(std::slice::from_ref(&path)).is_empty();
            let loader = regia_asset::SourceKind::of(&path) == regia_asset::SourceKind::TerrainLayers;
            let upgrade = row.suffixes.iter().any(|s| owns_name(s, name));
            assert_eq!(cook, loader, "{name}: the cook and the live loader disagree");
            assert_eq!(upgrade, cook, "{name}: upgrade-project disagrees with the cook");
            if upgrade {
                let others: Vec<&str> = registry
                    .iter()
                    .filter(|f| f.name != "terrain-layers" && f.suffixes.iter().any(|s| owns_name(s, name)))
                    .map(|f| f.name)
                    .collect();
                assert!(others.is_empty(), "{name}: also claimed by {others:?}");
            }
        }
    }

    /// `regia upgrade-project --write` migrates a v3 layer stack stored under a partner game's per-map name
    /// `maps/<map>/textures/terrain.layers.ron` and a mixed-case `Cliff.Terrain.Layers.ron`, beside a
    /// `ground.terrain.layers.ron`: every one reaches the current version with a `.bak` of the v3
    /// bytes (a partner game CONTENT_050, ADR-7978).
    #[test]
    fn write_upgrades_terrain_layers_under_the_plain_and_any_case_names() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-plain-name");
        let v3 = r#"TerrainLayers(
    version: 3,
    wetness_default: 0.1,
    layers: [
        LayerDesc(
            name: "mud",
            albedo: (0.3, 0.25, 0.2),
            roughness: 0.9,
            tiling: 5.0,
            slope_min: 0.0,
            slope_max: 0.6,
            altitude_min: -1000.0,
            altitude_max: 1000.0,
            blend_sharpness: 0.15,
            triplanar: false,
            orm_texture: Some("mud_orm.png"),
            detail_normal_strength: 0.4,
            height_blend: 0.2,
        ),
    ],
)
"#;
        let files = [
            dir.join("maps/forest/textures/terrain.layers.ron"),
            dir.join("maps/quarry/Cliff.Terrain.Layers.ron"),
            dir.join("ground.terrain.layers.ron"),
        ];
        for file in &files {
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("fixture folder");
            std::fs::write(file, v3).expect("fixture");
        }
        let plan = plan_with(&dir, &formats()).expect("plan");
        for file in &files {
            let entry = plan
                .iter()
                .find(|p| dir.join(&p.path) == *file)
                .unwrap_or_else(|| panic!("{} is not planned", file.display()));
            assert_eq!(entry.format, "terrain-layers", "{}", file.display());
        }
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v3 terrain layers");
        for file in &files {
            let migrated = std::fs::read_to_string(file).expect("read migrated file");
            assert_eq!(
                read_ron_version(migrated.as_bytes()).expect("version"),
                regia_terrain::TERRAIN_LAYERS_FORMAT_VERSION,
                "{}",
                file.display()
            );
            let layers = regia_terrain::TerrainLayers::from_ron(&migrated).expect("re-parses");
            assert_eq!(layers.layers[0].orm_texture.as_deref(), Some("mud_orm.png"));
            let mut bak = file.clone().into_os_string();
            bak.push(".bak");
            assert_eq!(
                std::fs::read_to_string(&bak).expect("backup"),
                v3,
                "{}",
                file.display()
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The registry covers the audit-3 gaps: `.vfx.ron` at the crate's current version (not v1),
    /// `.glasscrack.ron` and `.loopgen.ron` present.
    #[test]
    fn registry_lists_vfx_at_current_glasscrack_and_loopgen() {
        let all = formats();
        let find = |name: &str| all.iter().find(|f| f.name == name).expect("registered");
        assert_eq!(find("vfx").current, regia_vfx::VFX_FORMAT_VERSION);
        assert!(find("glasscrack").suffixes.contains(&".glasscrack.ron"));
        assert!(find("loopgen").suffixes.contains(&".loopgen.ron"));
    }

    /// A v6 `.vfx.ron` is re-saved at the current version with no kill volume and no ribbon
    /// (ADR-2800), and loads to the same definition as the file it came from.
    #[test]
    fn write_upgrades_v6_vfx_without_changing_it() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx-v6");
        let v6 = r#"(version: 6, name: "x", emitters: [(
    name: "e", spawn: (mode: Rate(1.0), lifetime: (min: 0.1, max: 0.5)),
    init: (size: (min: 1.0, max: 1.0)), update: (drag: 0.5, wind_response: 0.5, kill_below: Some(0.0)),
    render: (mode: Billboard),
)])"#;
        let old = dir.join("old.vfx.ron");
        std::fs::write(&old, v6).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v6 vfx");
        let migrated = std::fs::read_to_string(&old).expect("read migrated");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_vfx::VFX_FORMAT_VERSION
        );
        let saved = regia_vfx::VfxSystemDef::from_ron(&migrated).expect("loads");
        assert_eq!(
            saved,
            regia_vfx::VfxSystemDef::from_ron(v6).expect("the original loads")
        );
        assert!(saved.emitters[0].update.kill_volume.is_none());
        assert_eq!(
            saved.emitters[0].render.mode,
            regia_vfx::format::RenderMode::Billboard
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A v9 `.vfx.ron` is re-saved at v10 with no texture, UV rects or particle material and its
    /// blend kept (ADR-16083), and loads to the same definition as the file it came from.
    #[test]
    fn write_upgrades_v9_vfx_to_v10_without_art() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx-v9");
        let v9 = r#"(version: 9, name: "x",
system: (parameters: [(name: "heat", default: Float(1.0))]),
emitters: [(
    name: "e", spawn: (mode: Rate(1.0), lifetime: (min: 0.1, max: 0.5)),
    init: (size: (min: 1.0, max: 1.0)),
    render: (mode: Billboard, blend: Alpha, flipbook: Some((cols: 2, rows: 2, frames: 4, mode: OverLife))),
)])"#;
        let old = dir.join("old.vfx.ron");
        std::fs::write(&old, v9).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v9 vfx");
        let migrated = std::fs::read_to_string(&old).expect("read migrated");
        assert_eq!(read_ron_version(migrated.as_bytes()).expect("version"), 10);
        let saved = regia_vfx::VfxSystemDef::from_ron(&migrated).expect("loads");
        assert_eq!(
            saved,
            regia_vfx::VfxSystemDef::from_ron(v9).expect("the original loads")
        );
        let render = &saved.emitters[0].render;
        assert!(render.texture.is_none() && render.uv_rects.is_empty() && render.material.is_none());
        assert_eq!(render.blend, regia_vfx::format::BlendMode::Alpha);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A v7 `.vfx.ron` mesh particle is re-saved at v8 with no `render.mesh` (it keeps the built-in
    /// cube, ADR-7210) and loads to the same definition as the file it came from.
    #[test]
    fn write_upgrades_v7_vfx_mesh_particles_to_v8_keeping_the_cube() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx-v7");
        let v7 = r#"(version: 7, name: "x", emitters: [(
    name: "e", spawn: (mode: Burst(4), lifetime: (min: 1.0, max: 1.0)),
    init: (size: (min: 0.2, max: 0.2)),
    render: (mode: Mesh),
)])"#;
        let old = dir.join("old.vfx.ron");
        std::fs::write(&old, v7).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v7 vfx");
        let migrated = std::fs::read_to_string(&old).expect("read migrated");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_vfx::VFX_FORMAT_VERSION
        );
        assert!(
            !migrated.contains("mesh:"),
            "the cube needs no mesh field: {migrated}"
        );
        let saved = regia_vfx::VfxSystemDef::from_ron(&migrated).expect("loads");
        assert_eq!(
            saved,
            regia_vfx::VfxSystemDef::from_ron(v7).expect("the original loads")
        );
        assert_eq!(saved.emitters[0].render.mesh, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Product viewer contract files (ADR-2480, ADR-2535) are found by their `schema` field whatever
    /// their name: a current one is up to date, a newer major is reported as newer than the engine,
    /// and other JSON files are not claimed.
    #[test]
    fn plans_jewelry_contract_files_by_their_schema_field() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-jewelry");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../regia_configurator/tests/fixtures");
        let build = std::fs::read(fixtures.join("jewelry-build/build-house-a.json")).expect("fixture");
        std::fs::write(dir.join("a.json"), &build).expect("write");
        std::fs::write(dir.join("kit.json"), br#"{"schema": "jewelry.part_kit/2"}"#).expect("write");
        std::fs::write(
            dir.join("other.json"),
            br#"{"schema": "jewelry.option_graph/1", "x": 1}"#,
        )
        .expect("write");
        std::fs::write(dir.join("plain.json"), b"[1, 2, 3]").expect("write");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let found: Vec<(String, &str, u32, u32)> = plan
            .iter()
            .map(|f| (f.path.display().to_string(), f.format, f.found, f.current))
            .collect();
        assert_eq!(
            found,
            vec![
                ("a.json".to_string(), "jewelry-build", 2, 2),
                ("kit.json".to_string(), "jewelry-part-kit", 2, 1),
            ]
        );
        assert!(!plan[0].needs_migration());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A jewelry.build/1 file is rewritten to v2 (schema id and the v1 cart spelling) and a second
    /// `--write` leaves those bytes alone (ADR-10521).
    #[test]
    fn write_upgrades_jewelry_build_v1_once() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-jewelry-v1");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../regia_configurator/tests/fixtures");
        let build = std::fs::read(fixtures.join("jewelry-build/build-house-a.json")).expect("fixture");
        let mut doc: Value = serde_json::from_slice(&build).expect("json");
        doc["schema"] = json!("jewelry.build/1");
        doc["resolution"]["cart_mode"] = json!(regia_configurator::JEWELRY_BUILD_V1_CART_MODE);
        let v1 = serde_json::to_vec_pretty(&doc).expect("json");
        let path = dir.join("a.json");
        std::fs::write(&path, &v1).expect("write");
        let before = plan_with(&dir, &formats()).expect("plan");
        let build_row = before
            .iter()
            .find(|f| f.format == "jewelry-build")
            .expect("jewelry-build row");
        assert_eq!(build_row.found, 1);
        assert_eq!(build_row.current, 2);
        assert!(build_row.needs_migration());
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 build");
        let once = std::fs::read(&path).expect("read");
        let migrated: Value = serde_json::from_slice(&once).expect("json");
        assert_eq!(migrated["schema"], "jewelry.build/2");
        assert_eq!(
            migrated["resolution"]["cart_mode"],
            regia_configurator::STOREFRONT_CART_MODE
        );
        run_with(&args, &formats()).expect("second --write");
        let twice = std::fs::read(&path).expect("read");
        assert_eq!(twice, once, "a v2 file is not rewritten");
        let after = plan_with(&dir, &formats()).expect("plan");
        let after_row = after
            .iter()
            .find(|f| f.format == "jewelry-build")
            .expect("jewelry-build row");
        assert!(!after_row.needs_migration());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_discovers_and_upgrades_escaped_jewelry_build_schemas() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-jewelry-escaped");
        let old = include_str!("../../../regia_agent/tests/fixtures/format-corpus/jewelry-build/v1.json");
        let mut paths = Vec::new();
        for (index, schema) in [r"jewelry.build\/1", r"jewelry.\u0062uild/1"]
            .into_iter()
            .enumerate()
        {
            let path = dir.join(format!("escaped-{index}.json"));
            std::fs::write(&path, old.replace("jewelry.build/1", schema)).expect("write fixture");
            paths.push(path);
        }
        let planned = plan_with(&dir, &formats()).expect("plan escaped documents");
        assert_eq!(
            planned
                .iter()
                .filter(|file| file.format == "jewelry-build" && file.needs_migration())
                .count(),
            2
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("upgrade escaped documents");
        let mut written = Vec::new();
        for path in &paths {
            let bytes = std::fs::read(path).expect("read upgraded document");
            assert_eq!(
                regia_configurator::Interface::Build.probe_file_version(&bytes),
                Ok(Some(2))
            );
            assert_eq!(
                regia_configurator::check_bytes(&bytes, None, None),
                Ok(regia_configurator::Interface::Build)
            );
            written.push(bytes);
        }
        run_with(&args, &formats()).expect("idempotent upgrade");
        for (path, once) in paths.iter().zip(written) {
            assert_eq!(std::fs::read(path).expect("read unchanged document"), once);
        }
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    /// A v5 `.vfx.ron` is re-saved at the current version with no wind response and no events
    /// (ADR-2642), and loads to the same definition as the file it came from.
    #[test]
    fn write_upgrades_v5_vfx_without_changing_it() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx-v5");
        let v5 = r#"(version: 5, name: "x", emitters: [(
    name: "e", spawn: (mode: Rate(1.0), lifetime: (min: 0.1, max: 0.5)),
    init: (size: (min: 1.0, max: 1.0)), update: (drag: 0.5), render: (mode: Billboard),
)])"#;
        let old = dir.join("old.vfx.ron");
        std::fs::write(&old, v5).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v5 vfx");
        let migrated = std::fs::read_to_string(&old).expect("read migrated");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_vfx::VFX_FORMAT_VERSION
        );
        let saved = regia_vfx::VfxSystemDef::from_ron(&migrated).expect("loads");
        assert_eq!(
            saved,
            regia_vfx::VfxSystemDef::from_ron(v5).expect("the original loads")
        );
        assert_eq!(saved.emitters[0].update.wind_response, 0.0);
        assert!(saved.emitters[0].update.events.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A v1 `.vfx.ron` is migrated by `--write` to the current version and a current (v4) file is
    /// reported up to date rather than "newer than engine".
    #[test]
    fn write_upgrades_v1_vfx_and_accepts_current() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx");
        let v1 = r#"(version: 1, name: "x", emitters: [(
    name: "e", spawn: (mode: Rate(1.0), lifetime: (min: 0.1, max: 0.5)),
    init: (size: (min: 1.0, max: 1.0)), render: (mode: Billboard),
)])"#;
        let old = dir.join("old.vfx.ron");
        std::fs::write(&old, v1).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 vfx");
        let migrated = std::fs::read_to_string(&old).expect("read migrated");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_vfx::VFX_FORMAT_VERSION
        );
        let plan = plan_with(&dir, &formats()).expect("plan");
        let vfx: Vec<_> = plan.iter().filter(|f| f.format == "vfx").collect();
        assert_eq!(vfx.len(), 1);
        assert!(!vfx[0].needs_migration());
        assert_eq!(vfx[0].found, vfx[0].current);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` migrates a v1 `.scatter.ron` (one rule) to a v2 set with
    /// one class carrying the rule's mesh, keeping the v1 original as `.bak`.
    #[test]
    fn write_upgrades_v1_scatter_to_a_v2_set() {
        let dir = std::env::temp_dir().join(format!("regia-upgrade-scatter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file = dir.join("rocks.scatter.ron");
        let v1 = regia_terrain::ScatterRule::default().to_ron().expect("v1 text");
        std::fs::write(&file, &v1).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 scatter rule");
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated version"),
            regia_terrain::SCATTER_FORMAT_VERSION
        );
        let set = regia_terrain::ScatterSet::from_ron(&migrated, None).expect("v2 parses");
        assert_eq!(
            set.classes[0].meshes[0].mesh,
            regia_terrain::ScatterRule::default().mesh
        );
        let backup = std::fs::read_to_string(dir.join("rocks.scatter.ron.bak")).expect("backup");
        assert_eq!(read_ron_version(backup.as_bytes()).expect("backup version"), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` rewrites a v1 `.level.ron` at the current scene version
    /// with the atmosphere spelled out (Earth), keeping the v1 original as `.bak`.
    #[test]
    fn write_upgrades_v1_level_to_an_earth_atmosphere() {
        let dir = std::env::temp_dir().join(format!("regia-upgrade-level-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file = dir.join("mars.level.ron");
        let v1 = r#"SceneFile(
    format_version: 1,
    entities: [],
    resources: {
        "regia_scene::level::LevelSettings": (gravity: (0.0, -3.71, 0.0)),
    },
)
"#;
        std::fs::write(&file, v1).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 level");
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        assert!(migrated.contains("atmosphere"), "{migrated}");
        assert!(migrated.contains("Earth"), "{migrated}");
        let backup = std::fs::read_to_string(dir.join("mars.level.ron.bak")).expect("backup");
        assert_eq!(read_ron_version(backup.as_bytes()).expect("backup version"), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` takes a v10 level through v11 (ADR-2313) to the current
    /// version: a level naming its lightmap and saving a receiver keeps both, and its lightmap reads
    /// back.
    #[test]
    fn write_upgrades_a_v10_level_with_a_lightmap_and_receiver_through_v11() {
        let dir = regia_test_utils::unique_temp_dir("regia-upgrade-lightmap-level");
        let file = dir.join("yard.level.ron");
        let v10 = r#"SceneFile(
    format_version: 10,
    entities: [
        (
            guid: "00000000-0000-0000-0000-0000000000a1",
            name: "hall",
            components: {
                "regia_render::lightmap::LightmapReceiver": (entry: "entity_00000000-0000-0000-0000-0000000000a1_0"),
            },
        ),
    ],
    resources: {
        "regia_scene::level::LevelSettings": (look: (lightmap: Some((file: "maps/yard.flmap")))),
    },
)
"#;
        std::fs::write(&file, v10).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v10 level");
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        assert!(
            migrated.contains("regia_render::lightmap::LightmapReceiver"),
            "{migrated}"
        );
        let level =
            regia_scene::level::Level::from_ron_str(regia_scene::level::LevelId::default(), &migrated)
                .expect("reads back");
        assert_eq!(
            level.settings.look.lightmap.map(|l| l.file),
            Some("maps/yard.flmap".to_string())
        );
        let backup = std::fs::read_to_string(dir.join("yard.level.ron.bak")).expect("backup");
        assert_eq!(read_ron_version(backup.as_bytes()).expect("backup version"), 10);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A profile capture without `format_version` is planned as v0 and re-written at v1 with its
    /// tree kept (ADR-2323).
    #[test]
    fn profile_capture_v0_upgrades_to_current() {
        let formats = formats();
        let capture = formats
            .iter()
            .find(|f| f.name == "profile-capture")
            .expect("profile-capture");
        let v0 = br#"{ "frames": 4, "frame_ms": 2.5, "cpu": [{ "name": "frame", "inclusive_ms": 2.0, "self_ms": 2.0, "calls": 1.0 }] }"#;
        assert_eq!(read_version(capture, v0).expect("version"), Some(0));
        let out = (capture.migrate)(v0, 0).expect("migrate");
        assert_eq!(
            read_version(capture, &out).expect("version"),
            Some(regia_telemetry::profile_capture::PROFILE_CAPTURE_FORMAT_VERSION)
        );
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\"frame\""), "{text}");
        let newer = br#"{ "format_version": 9, "frames": 1, "frame_ms": 1.0, "cpu": [] }"#;
        assert!((capture.migrate)(newer, 9).is_err(), "a newer capture is refused");
    }

    /// ADR-7325: a v1 profile capture is planned as v1 and re-written at v2 with no timeline and
    /// its tree kept.
    #[test]
    fn profile_capture_v1_upgrades_to_v2() {
        let formats = formats();
        let capture = formats
            .iter()
            .find(|f| f.name == "profile-capture")
            .expect("profile-capture");
        let v1 = br#"{ "format_version": 1, "frames": 4, "frame_ms": 2.5, "cpu": [{ "name": "frame", "inclusive_ms": 2.0, "self_ms": 2.0, "calls": 1.0 }] }"#;
        assert_eq!(read_version(capture, v1).expect("version"), Some(1));
        let out = (capture.migrate)(v1, 1).expect("migrate");
        assert_eq!(read_version(capture, &out).expect("version"), Some(2));
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("\"frame\"") && text.contains("\"timeline\": []"),
            "{text}"
        );
    }

    /// `regia upgrade-project` plans the post volumes and lenses inside a scene file next to the
    /// file itself, and `--write` migrates an old level and then its components in one run,
    /// keeping one backup with the original bytes (ADR-2323).
    #[test]
    fn write_upgrades_post_volumes_and_lenses_inside_a_level() {
        use super::super::upgrade_components::{PHYSICAL_CAMERA_TYPE_PATH, POST_VOLUME_TYPE_PATH};
        let dir = regia_test_utils::unique_temp_dir("regia-upgrade-embedded");
        let file = dir.join("hall.level.ron");
        let v1 = format!(
            r#"SceneFile(
    format_version: 1,
    entities: [
        (
            guid: "3f7a1c2e-8b64-4a35-9d20-6f1e2b3c4d5a",
            components: {{
                "{POST_VOLUME_TYPE_PATH}": (format_version: 1, shape: Box(half_extents: (2.0, 3.0, 4.0)), priority: 2),
                "{PHYSICAL_CAMERA_TYPE_PATH}": (shutter_angle: 0.25),
            }},
        ),
    ],
)
"#
        );
        std::fs::write(&file, &v1).expect("fixture");
        let mut files = plan_with(&dir, &formats()).expect("plan");
        plan_embedded(&dir, &mut files);
        let listed: Vec<(&str, u32)> = files.iter().map(|f| (f.format, f.found)).collect();
        assert_eq!(
            listed,
            vec![("scene-level", 1), ("post-volume", 1), ("physical-camera", 0)]
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the level and its components");
        let mut after = plan_with(&dir, &formats()).expect("plan");
        plan_embedded(&dir, &mut after);
        assert_eq!(after.len(), 3, "the backup is not a scene file");
        assert!(after.iter().all(|f| !f.needs_migration()), "everything current");
        let backup = std::fs::read_to_string(dir.join("hall.level.ron.bak")).expect("backup");
        assert_eq!(backup, v1, "the backup holds the original bytes");
        assert!(!dir.join("hall.level.ron.bak.2").exists(), "one backup per file");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Spec 83 § 3.3: a `.prefab.ron` gets its embedded post volumes and lenses planned and
    /// migrated like a level, with one backup of the original bytes.
    #[test]
    fn write_upgrades_post_volumes_and_lenses_inside_a_prefab() {
        use super::super::upgrade_components::{PHYSICAL_CAMERA_TYPE_PATH, POST_VOLUME_TYPE_PATH};
        let dir = regia_test_utils::unique_temp_dir("regia-upgrade-embedded-prefab");
        let file = dir.join("lamp.prefab.ron");
        let v1 = format!(
            r#"SceneFile(
    format_version: 1,
    entities: [
        (
            guid: "5b1d0c9e-2a47-4f61-8c33-7e0a1b2c3d4e",
            components: {{
                "{POST_VOLUME_TYPE_PATH}": (format_version: 2, shape: Sphere(radius: 3.0), priority: 1),
                "{PHYSICAL_CAMERA_TYPE_PATH}": (shutter_angle: 0.5),
            }},
        ),
    ],
)
"#
        );
        std::fs::write(&file, &v1).expect("fixture");
        let mut files = plan_with(&dir, &formats()).expect("plan");
        plan_embedded(&dir, &mut files);
        let listed: Vec<(&str, u32)> = files.iter().map(|f| (f.format, f.found)).collect();
        assert_eq!(
            listed,
            vec![("scene-prefab", 1), ("post-volume", 2), ("physical-camera", 0)]
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the prefab and its components");
        let mut after = plan_with(&dir, &formats()).expect("plan");
        plan_embedded(&dir, &mut after);
        assert_eq!(after.len(), 3, "the backup is not a scene file");
        assert!(after.iter().all(|f| !f.needs_migration()), "everything current");
        let backup = std::fs::read_to_string(dir.join("lamp.prefab.ron.bak")).expect("backup");
        assert_eq!(backup, v1, "the backup holds the original bytes");
        assert!(!dir.join("lamp.prefab.ron.bak.2").exists(), "one backup per file");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` moves a v2 `.bake.ron`'s one `sun` into a one-element `suns`
    /// list at the current version (ADR-7818), keeps the comments and the rest of the bytes and the
    /// original as `.bake.ron.bak`; the result loads with the same sun, and a second run changes
    /// nothing.
    #[test]
    fn write_upgrades_a_v2_bake_sun_to_a_suns_list() {
        let current = regia_pt::bake_desc::BAKE_DESC_FORMAT_VERSION;
        let dir = regia_test_utils::unique_temp_dir("regia-upgrade-bake-suns");
        let file = dir.join("yard.bake.ron");
        let v2 = "// Yard\n(\n    format_version: 2,\n    // noon\n    sun: Some((toward: (0.3, 0.8, 0.2), illuminance: 1000.0)),\n    sky: Some((1.0, 1.0, 1.0)),\n    layout: (bricks: [(min: (0.0, 0.0, 0.0), max: (1.0, 1.0, 1.0), spacing: 1.0)]),\n)\n";
        std::fs::write(&file, v2).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v2 description");
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        assert_eq!(
            migrated,
            v2.replace("format_version: 2,", &format!("format_version: {current},"))
                .replace(
                    "sun: Some((toward: (0.3, 0.8, 0.2), illuminance: 1000.0)),",
                    "suns: [(toward: (0.3, 0.8, 0.2), illuminance: 1000.0)],"
                )
        );
        let desc = regia_pt::bake_desc::GiBakeDescription::from_ron(&migrated).expect("current parses");
        assert_eq!(desc.suns.len(), 1);
        assert_eq!(desc.suns[0].illuminance, 1000.0);
        assert_eq!(
            std::fs::read_to_string(dir.join("yard.bake.ron.bak")).expect("backup"),
            v2
        );
        run_with(&args, &formats()).expect("a second run");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read again"),
            migrated,
            "a second run changes nothing"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project --write` stamps a v0 `.bake.ron` (no `format_version`) at the
    /// current version and rewrites a v1 file's version number, keeping their comments and the
    /// originals as `.bake.ron.bak`; the results still parse.
    #[test]
    fn write_upgrades_v0_and_v1_bake_descriptions() {
        let current = regia_pt::bake_desc::BAKE_DESC_FORMAT_VERSION;
        let dir = regia_test_utils::unique_temp_dir("regia-upgrade-bake");
        let file = dir.join("bore.bake.ron");
        let v0 = "// Bore Twelve\n(sky: Some((1.0, 1.0, 1.0)), layout: (bricks: [(min: (0.0, 0.0, 0.0), max: (1.0, 1.0, 1.0), spacing: 1.0)]))\n";
        std::fs::write(&file, v0).expect("fixture");
        let v1_file = dir.join("hab.bake.ron");
        let v1 = "// Hab\n(format_version: 1, sky: Some((1.0, 1.0, 1.0)), layout: (bricks: [(min: (0.0, 0.0, 0.0), max: (1.0, 1.0, 1.0), spacing: 1.0)]))\n";
        std::fs::write(&v1_file, v1).expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v0 description");
        let migrated = std::fs::read_to_string(&file).expect("read migrated file");
        assert!(
            migrated.starts_with(&format!("// Bore Twelve\n(\n    format_version: {current},")),
            "{migrated}"
        );
        assert_eq!(
            read_bake_version(migrated.as_bytes()).expect("version"),
            Some(current)
        );
        regia_pt::bake_desc::GiBakeDescription::from_ron(&migrated).expect("current parses");
        let backup = std::fs::read_to_string(dir.join("bore.bake.ron.bak")).expect("backup");
        assert_eq!(backup, v0);
        let migrated = std::fs::read_to_string(&v1_file).expect("read migrated v1 file");
        assert_eq!(
            migrated,
            v1.replace("format_version: 1,", &format!("format_version: {current},"))
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("hab.bake.ron.bak")).expect("backup"),
            v1
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_upgrades_a_v1_cooked_clip_and_leaves_other_cooked_files_alone() {
        use regia_animation::AnimationClip;
        use regia_asset::{
            AssetId, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file, pack_importer_version,
        };

        let dir = std::env::temp_dir().join(format!("regia-upgrade-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        // A clip without morph tracks has the same body in every version; the v1 payload has no
        // magic. The current (v3, ADR-7227) payload is the magic, the version word, the body's
        // `Raw` tag byte, then that same postcard clip.
        let clip = AnimationClip::empty("idle", 1.0);
        let current = clip.to_cooked_payload().expect("payload");
        let v1 = &current[9..];
        let header = |tag| CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: tag,
            asset_id: AssetId::new_random(),
            importer_version: pack_importer_version(1, 1, 0),
            dependencies: vec![],
            payload_len: v1.len() as u64,
        };
        let clip_file = dir.join("idle.fckd");
        std::fs::write(
            &clip_file,
            encode_cooked_file(&header(regia_animation::cooked::clip_type_tag()), v1).expect("encode"),
        )
        .expect("write clip");
        let other_file = dir.join("skeleton.fckd");
        let other =
            encode_cooked_file(&header(regia_animation::cooked::skeleton_type_tag()), v1).expect("encode");
        std::fs::write(&other_file, &other).expect("write other");

        let plan = plan_with(&dir, &formats()).expect("plan");
        assert_eq!(plan.len(), 1, "only the clip is a frozen format file");
        assert_eq!(plan[0].format, "cooked-clip");
        assert!(plan[0].needs_migration());

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 clip");
        let migrated = std::fs::read(&clip_file).expect("read migrated clip");
        assert_eq!(
            regia_animation::cooked::cooked_clip_file_version(&migrated).expect("version"),
            Some(regia_animation::clip::CLIP_FORMAT_VERSION)
        );
        assert_eq!(std::fs::read(&other_file).expect("other"), other);
        assert!(dir.join("idle.fckd.bak").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-7817: a v2 cooked motion database (no clip-speed or arc-length arrays) is rewritten at
    /// the current payload version with its header kept; the database it loads as searches the same.
    #[test]
    fn write_upgrades_a_v2_cooked_motion_database() {
        use regia_animation::motion_matching::{COOKED_MOTIONDB_VERSION, MotionDatabase};
        use regia_asset::{AssetId, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file};

        let dir = regia_test_utils::unique_temp_dir("upgrade-motiondb-cooked");
        // The frozen v2 payload of the old-bytes corpus (ADR-2743).
        let v2: &[u8] =
            include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/motiondb-cooked/v2.bin");
        assert_eq!(MotionDatabase::cooked_payload_version(v2).expect("v2"), 2);
        let header = CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: regia_animation::cooked::motion_database_type_tag(),
            asset_id: AssetId::sub_asset(AssetId::default(), "locomotion.motiondb.ron"),
            importer_version: 1,
            dependencies: vec![],
            payload_len: v2.len() as u64,
        };
        let file = dir.join("locomotion.fckd");
        let old = encode_cooked_file(&header, v2).expect("encode");
        std::fs::write(&file, &old).expect("write");

        let plan = plan_with(&dir, &formats()).expect("plan");
        let formats_found: Vec<&str> = plan.iter().map(|p| p.format).collect();
        assert_eq!(formats_found, ["motiondb-cooked"]);
        assert!(plan[0].needs_migration());
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v2 database");
        let migrated = std::fs::read(&file).expect("read");
        assert_eq!(
            regia_animation::cooked::cooked_motion_database_file_version(&migrated).expect("probe"),
            Some(COOKED_MOTIONDB_VERSION)
        );
        let (kept, loaded) = regia_animation::cooked::load_cooked_motion_database(&migrated).expect("load");
        assert_eq!((kept.asset_id, kept.type_tag), (header.asset_id, header.type_tag));
        assert_eq!(loaded.clip_speeds().len(), loaded.len());
        let original = MotionDatabase::from_cooked_payload(v2).expect("v2 loads");
        assert_eq!(loaded.len(), original.len());
        assert_eq!(loaded.mean_scale_hash(), original.mean_scale_hash());
        assert_eq!(std::fs::read(dir.join("locomotion.fckd.bak")).expect("bak"), old);
        // A second run changes nothing.
        assert!(
            plan_with(&dir, &formats())
                .expect("plan")
                .iter()
                .all(|p| !p.needs_migration())
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on a v1 `.matgraph.ron`: rewritten at the current version, the `.bak` keeps the v1
    /// original, and the rewritten file reads back as the same graph the loader builds from v1.
    #[test]
    fn write_upgrades_v1_matgraph_and_keeps_the_original_as_bak() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-matgraph");
        let file = dir.join("rock.matgraph.ron");
        let v1 = r#"(
        format_version: 1,
        nodes: { "c": Vec3((0.2, 0.3, 0.4)) },
        output: (base_color: Some("c")),
    )"#;
        std::fs::write(&file, v1).expect("fixture");
        let expected = regia_matgraph::MaterialGraph::from_ron(v1).expect("v1 loads");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 matgraph");

        let migrated = std::fs::read_to_string(&file).expect("migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated version"),
            regia_matgraph::MATGRAPH_FORMAT_VERSION,
            "the file on disk is rewritten, not just migrated in memory"
        );
        assert_eq!(
            regia_matgraph::MaterialGraph::from_ron(&migrated).expect("reparse"),
            expected
        );
        let backup = std::fs::read_to_string(dir.join("rock.matgraph.ron.bak")).expect("backup");
        assert_eq!(backup, v1, "the .bak is the untouched v1 original");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on a v1 `.matfunc.ron` and a v2 `.matgraph.ron` (the shapes before the
    /// `Noise` node, ADR-2318): both rewritten at the current version, same content, `.bak`s kept.
    #[test]
    fn write_upgrades_v1_matfunc_and_v2_matgraph() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-matfunc");
        let func_file = dir.join("dim.matfunc.ron");
        let func_v1 = r#"(
        format_version: 1,
        name: "dim",
        inputs: [(name: "c", ty: Vec3)],
        nodes: { "c": Input("c"), "k": Float(0.5), "o": Mul("c", "k") },
        outputs: { "o": "o" },
    )"#;
        let graph_file = dir.join("rock.matgraph.ron");
        let graph_v2 = r#"(
        format_version: 2,
        functions: { "dim": File("dim.matfunc.ron") },
        nodes: {
            "c": Vec3((0.2, 0.3, 0.4)),
            "d": Call(function: "dim", args: { "c": "c" }),
        },
        output: (base_color: Some("d")),
    )"#;
        std::fs::write(&func_file, func_v1).expect("fixture");
        std::fs::write(&graph_file, graph_v2).expect("fixture");
        let func_expected = regia_matgraph::MaterialFunction::from_ron(func_v1).expect("v1 loads");
        let graph_expected = regia_matgraph::MaterialGraph::from_ron(graph_v2).expect("v2 loads");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates both");

        let func = std::fs::read_to_string(&func_file).expect("migrated function");
        assert_eq!(
            read_ron_version(func.as_bytes()).expect("version"),
            regia_matgraph::MATFUNC_FORMAT_VERSION
        );
        assert_eq!(regia_matgraph::MATFUNC_FORMAT_VERSION, 6);
        assert_eq!(
            regia_matgraph::MaterialFunction::from_ron(&func).expect("reparse"),
            func_expected
        );
        let graph = std::fs::read_to_string(&graph_file).expect("migrated graph");
        assert_eq!(
            read_ron_version(graph.as_bytes()).expect("version"),
            regia_matgraph::MATGRAPH_FORMAT_VERSION
        );
        assert_eq!(regia_matgraph::MATGRAPH_FORMAT_VERSION, 8);
        assert_eq!(
            regia_matgraph::MaterialGraph::from_ron(&graph).expect("reparse"),
            graph_expected
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("dim.matfunc.ron.bak")).expect("backup"),
            func_v1
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("rock.matgraph.ron.bak")).expect("backup"),
            graph_v2
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on a v1 `.matinst.ron`, same contract as the matgraph case.
    #[test]
    fn write_upgrades_v1_matinst_and_keeps_the_original_as_bak() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-matinst");
        let file = dir.join("rock_wet.matinst.ron");
        let v1 = "(format_version: 1, parent: \"rock.matgraph.ron\")";
        std::fs::write(&file, v1).expect("fixture");
        let expected = regia_matgraph::MaterialInstance::from_ron(v1).expect("v1 loads");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 matinst");

        let migrated = std::fs::read_to_string(&file).expect("migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated version"),
            regia_matgraph::MATINST_FORMAT_VERSION
        );
        assert_eq!(
            regia_matgraph::MaterialInstance::from_ron(&migrated).expect("reparse"),
            expected
        );
        let backup = std::fs::read_to_string(dir.join("rock_wet.matinst.ron.bak")).expect("backup");
        assert_eq!(backup, v1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on a v2 `.matgraph.ron` (before the `Wind` node): rewritten at the current
    /// version, the `.bak` keeps the v2 original, and the rewritten file reads back as the graph
    /// the loader builds.
    #[test]
    fn write_upgrades_v2_matgraph_and_keeps_the_original_as_bak() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-matgraph-v2");
        let file = dir.join("reed.matgraph.ron");
        let v2 = r#"(
        format_version: 2,
        nodes: {
            "t": Time,
            "wave": Sin("t"),
            "lift": Vec3((0.0, 0.0, 0.05)),
            "offset": Mul("lift", "wave"),
        },
        output: (world_position_offset: Some("offset")),
        shading: (max_vertex_offset: 0.05),
    )"#;
        std::fs::write(&file, v2).expect("fixture");
        let expected = regia_matgraph::MaterialGraph::from_ron(v2).expect("v2 loads");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v2 matgraph");

        let migrated = std::fs::read_to_string(&file).expect("migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated version"),
            regia_matgraph::MATGRAPH_FORMAT_VERSION,
            "the file on disk is rewritten at the current version"
        );
        assert_eq!(
            regia_matgraph::MaterialGraph::from_ron(&migrated).expect("reparse"),
            expected
        );
        let backup = std::fs::read_to_string(dir.join("reed.matgraph.ron.bak")).expect("backup");
        assert_eq!(backup, v2, "the .bak is the untouched v2 original");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on a v1 `.matfunc.ron`: rewritten at the current version (v2 came with the
    /// `Wind` node), the `.bak` keeps the v1 original, and the rewritten file reads back as the
    /// same function.
    #[test]
    fn write_upgrades_v1_matfunc_and_keeps_the_original_as_bak() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-matfunc");
        let file = dir.join("weather.matfunc.ron");
        let v1 = r#"(
        format_version: 1,
        inputs: [(name: "c", ty: Vec3)],
        nodes: { "c": Input("c"), "k": Float(0.35), "out": Mul("c", "k") },
        outputs: { "out": "out" },
    )"#;
        std::fs::write(&file, v1).expect("fixture");
        let expected = regia_matgraph::MaterialFunction::from_ron(v1).expect("v1 loads");

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 matfunc");

        let migrated = std::fs::read_to_string(&file).expect("migrated file");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated version"),
            regia_matgraph::MATFUNC_FORMAT_VERSION,
            "the file on disk is rewritten at the current version"
        );
        assert_eq!(
            regia_matgraph::MaterialFunction::from_ron(&migrated).expect("reparse"),
            expected
        );
        let backup = std::fs::read_to_string(dir.join("weather.matfunc.ron.bak")).expect("backup");
        assert_eq!(backup, v1, "the .bak is the untouched v1 original");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A `.vfx.ron` at the current VFX format version must plan as up to date; the registry
    /// entry for `vfx` still says v1, so a v4 file is reported as newer than the engine.
    #[test]
    fn a_current_vfx_file_plans_as_up_to_date() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx");
        // The version peek reads only the version field, so a bare header is enough.
        let header = format!("(version: {})", regia_vfx::VFX_FORMAT_VERSION);
        std::fs::write(dir.join("spark.vfx.ron"), header).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let vfx: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "vfx").collect();
        assert_eq!(vfx.len(), 1);
        assert_eq!(vfx[0].found, regia_vfx::VFX_FORMAT_VERSION);
        assert!(!vfx[0].needs_migration());
        assert_eq!(vfx[0].status(), "up to date");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Spec 12 § 9 (M4): `regia upgrade-project` runs the no-op v1 `.meta` step through its format
    /// registry: a current sidecar plans as up to date, and `--write` leaves it byte for byte.
    #[test]
    fn a_current_meta_sidecar_is_a_no_op_upgrade() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-meta-noop");
        let text = format!(
            "(\n    format_version: {},\n    id: \"67e55044-10b1-426f-9247-bb680e5fe0c8\",\n    importer: \"png\",\n)\n",
            regia_asset::META_FORMAT_VERSION
        );
        let meta = dir.join("rock.png.meta");
        std::fs::write(&meta, &text).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let metas: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "meta").collect();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].found, regia_asset::META_FORMAT_VERSION);
        assert!(!metas[0].needs_migration());
        assert_eq!(metas[0].status(), "up to date");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write with nothing to migrate");
        assert_eq!(std::fs::read_to_string(&meta).expect("read back"), text);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-7819, ADR-10405: `.meta` v2 adds the `lossless_clips` import setting. A v1 sidecar
    /// plans through every step to the current version; `--write` turns the switch off (a v1
    /// importer ignored or refused the key) and keeps every other byte, comments included, of a
    /// file that never named it.
    #[test]
    fn a_v1_meta_upgrades_to_v5_with_the_lossless_clip_switch_off() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-meta-v1-clips");
        let named = "(\n    format_version: 1,\n    id: \"67e55044-10b1-426f-9247-bb680e5fe0c8\",\n    \
                     importer: \"gltf\",\n    settings: \"(lossless_clips: true, meshlets: true)\",\n)\n";
        let plain = "// hand-written\n(\n    format_version: 1,\n    id: \"77e55044-10b1-426f-9247-bb680e5fe0c8\",\n    \
                     importer: \"bvh\",\n    settings: \"(end_sites: true)\",\n)\n";
        std::fs::write(dir.join("rig.glb.meta"), named).expect("fixture");
        std::fs::write(dir.join("walk.bvh.meta"), plain).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let metas: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "meta").collect();
        assert_eq!(metas.len(), 2);
        assert!(metas.iter().all(|m| m.found == 1 && m.needs_migration()));
        // A v1 file walks every step to the current sidecar.
        assert_eq!(regia_asset::META_FORMAT_VERSION, 5);
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");

        let upgraded = std::fs::read(dir.join("rig.glb.meta")).expect("read back");
        let meta = regia_asset::MetaSidecar::from_ron(&upgraded).expect("parses");
        let text = String::from_utf8(upgraded).expect("utf-8");
        assert!(text.contains("format_version: 5"), "{text}");
        assert!(!text.contains("lossless_clips"), "the switch is off: {text}");
        assert!(!meta.lossless_clips());
        assert_eq!(meta.settings.as_deref(), Some("(meshlets: true)"));

        let upgraded = std::fs::read_to_string(dir.join("walk.bvh.meta")).expect("read back");
        assert_eq!(upgraded, plain.replace("format_version: 1", "format_version: 5"));
        // A second run has nothing to do.
        let plan = plan_with(&dir, &formats()).expect("plan");
        assert!(
            plan.iter()
                .filter(|p| p.format == "meta")
                .all(|m| !m.needs_migration())
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-10569: `.meta` v3 adds `support_box` and `sites` to the glTF importer's `fracture` block. A
    /// v2 sidecar drops those keys when it named them. ADR-16599: v5 is current, so a v3 file moves
    /// only its version number and a v5 file is left as it is.
    #[test]
    fn a_v2_meta_upgrades_to_v5_and_a_v5_box_rule_is_current() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-meta-v2-fracture");
        let plain = "// hand-written\n(\n    format_version: 2,\n    id: \"67e55044-10b1-426f-9247-bb680e5fe0c8\",\n    \
                     importer: \"gltf\",\n    settings: \"(fracture: Some((chunks: 8)))\",\n)\n";
        let named = "(\n    format_version: 2,\n    id: \"77e55044-10b1-426f-9247-bb680e5fe0c8\",\n    \
                     importer: \"gltf\",\n    settings: \"(fracture: Some((chunks: 8, support_box: Some((min: (0.0, 0.0, \
                     0.0), max: (1.0, 1.0, 1.0))))))\",\n)\n";
        let v3 = "(\n    format_version: 3,\n    id: \"87e55044-10b1-426f-9247-bb680e5fe0c8\",\n    \
                  importer: \"gltf\",\n    settings: \"(fracture: Some((chunks: 8, support_box: Some((min: (0.0, 0.0, \
                  0.0), max: (1.0, 1.0, 1.0))), sites: Some(clusters(clusters: 2, spread: 0.2)))))\",\n)\n";
        let current = v3.replace("format_version: 3", "format_version: 5").replace(
            "87e55044-10b1-426f-9247-bb680e5fe0c8",
            "97e55044-10b1-426f-9247-bb680e5fe0c8",
        );
        std::fs::write(dir.join("wall.glb.meta"), plain).expect("fixture");
        std::fs::write(dir.join("pillar.glb.meta"), named).expect("fixture");
        std::fs::write(dir.join("arch.glb.meta"), v3).expect("fixture");
        std::fs::write(dir.join("lintel.glb.meta"), &current).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let metas: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "meta").collect();
        assert_eq!(metas.len(), 4);
        assert_eq!(
            metas
                .iter()
                .filter(|m| m.found == 2 && m.needs_migration())
                .count(),
            2
        );
        assert_eq!(
            metas
                .iter()
                .filter(|m| m.found == 3 && m.needs_migration())
                .count(),
            1
        );
        assert_eq!(
            metas
                .iter()
                .filter(|m| m.found == 5 && !m.needs_migration())
                .count(),
            1
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        assert_eq!(
            std::fs::read_to_string(dir.join("wall.glb.meta")).expect("read back"),
            plain.replace("format_version: 2", "format_version: 5")
        );
        let upgraded = std::fs::read(dir.join("pillar.glb.meta")).expect("read back");
        let meta = regia_asset::MetaSidecar::from_ron(&upgraded).expect("parses");
        assert_eq!(meta.format_version, 5);
        assert_eq!(meta.settings.as_deref(), Some("(fracture: Some((chunks: 8)))"));
        assert_eq!(
            std::fs::read_to_string(dir.join("arch.glb.meta")).expect("read back"),
            v3.replace("format_version: 3", "format_version: 5"),
            "v3 → v5 rewrites only the version number"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("lintel.glb.meta")).expect("read back"),
            current,
            "an up-to-date file is untouched"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `regia upgrade-project` migrates a v1 functional-test report to v2 and leaves other JSON alone.
    #[test]
    fn upgrade_project_migrates_a_v1_test_report() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-test-report");
        let v1 = r#"{ "format_version": 1, "build": "0.2.4", "seed": 7,
  "tests": [ { "name": "door_opens", "level": "levels/arena.level.ron", "tags": ["smoke"],
               "verdict": "Failed", "message": "expected 1, got 0",
               "skipped": false, "passes": [], "steps": [], "frames": 12, "blessed": false } ] }"#;
        let report = dir.join("run.json");
        std::fs::write(&report, v1).expect("fixture");
        std::fs::write(dir.join("notes.json"), r#"{"hello":"world"}"#).expect("other json");
        std::fs::write(dir.join("match.json"), r#"{"format":"match-result","version":1}"#)
            .expect("match-result");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let reports: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "test-report").collect();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].found, 1);
        assert!(reports[0].needs_migration());
        assert!(
            plan.iter()
                .any(|p| p.format == "match-result" && !p.needs_migration())
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        let text = std::fs::read_to_string(&report).expect("read back");
        let loaded = regia_framework::functional::report::TestReport::from_json(&text).expect("v2");
        assert_eq!(
            loaded.format_version,
            regia_framework::functional::report::TEST_REPORT_FORMAT_VERSION
        );
        assert_eq!(loaded.build, "0.2.4");
        assert_eq!(loaded.seed, 7);
        assert_eq!(loaded.tests[0].name, "door_opens");
        assert!(loaded.tests[0].notes.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("run.json.bak")).expect("bak"),
            v1
        );
        let written = std::fs::read(&report).expect("bytes");
        run_with(&args, &formats()).expect("second write");
        assert_eq!(std::fs::read(&report).expect("unchanged"), written);
        let again = plan_with(&dir, &formats()).expect("plan");
        assert!(
            again
                .iter()
                .filter(|p| p.format == "test-report")
                .all(|p| !p.needs_migration())
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An older vfx file plans as needing migration.
    #[test]
    fn an_older_vfx_file_is_not_called_up_to_date() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-vfx-old");
        std::fs::write(dir.join("old.vfx.ron"), "(version: 0)").expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let vfx: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "vfx").collect();
        assert_eq!(vfx.len(), 1);
        assert_eq!(vfx[0].found, 0);
        assert!(vfx[0].needs_migration());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `.flmap` lightmaps (ADR-860) are listed by their `FLMP` header version; since ADR-1556 v1
    /// needs the v1 → v2 step, and the registered migrator turns the checked-in v1 fixture into a
    /// current file.
    #[test]
    fn lightmaps_are_listed_by_header_version() {
        let dir = regia_test_utils::unique_temp_dir("regia_cli_upgrade_lightmap");
        let mut v1 = Vec::from(regia_asset::lightmap::LIGHTMAP_MAGIC);
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.extend_from_slice(&[0; 8]);
        let file = dir.join("bore.flmap");
        let tmp = dir.join("bore.flmap.tmp");
        std::fs::write(&tmp, &v1).expect("write");
        std::fs::rename(&tmp, &file).expect("rename");
        let plan = plan_with(&dir, &formats()).expect("plan");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].format, "lightmap");
        assert_eq!(plan[0].found, 1);
        assert_eq!(plan[0].current, regia_asset::lightmap::LIGHTMAP_FORMAT_VERSION);
        assert!(plan[0].needs_migration());
        let registry = formats();
        let format = registry
            .iter()
            .find(|f| f.name == "lightmap")
            .expect("lightmap is registered");
        // A header-only stub does not decode: the migrator says why instead of writing junk.
        assert!((format.migrate)(&v1, 1).is_err());
        let fixture: &[u8] = include_bytes!("../../../regia_asset/tests/fixtures/lightmap-v1.flmap");
        let migrated = (format.migrate)(fixture, 1).expect("v1 fixture migrates");
        assert_eq!(
            regia_asset::lightmap::lightmap_version(&migrated).expect("version"),
            regia_asset::lightmap::LIGHTMAP_FORMAT_VERSION
        );
        assert_eq!(
            regia_asset::lightmap::Lightmap::from_bytes(&migrated).expect("reads"),
            regia_asset::lightmap::Lightmap::from_bytes(fixture).expect("reads")
        );
        // Version 2 (ADR-1556) to the current one (ADR-2024): the same bake, with no entry key.
        let fixture: &[u8] = include_bytes!("../../../regia_asset/tests/fixtures/lightmap-v2.flmap");
        let migrated = (format.migrate)(fixture, 2).expect("v2 fixture migrates");
        assert_eq!(
            regia_asset::lightmap::Lightmap::from_bytes(&migrated).expect("reads"),
            regia_asset::lightmap::Lightmap::from_bytes(fixture).expect("reads")
        );
        // Version 3 (ADR-2024) to the current one (ADR-2107): the same bake, with no clusters.
        let fixture: &[u8] = include_bytes!("../../../regia_asset/tests/fixtures/lightmap-v3.flmap");
        let migrated = (format.migrate)(fixture, 3).expect("v3 fixture migrates");
        assert_eq!(
            regia_asset::lightmap::Lightmap::from_bytes(&migrated).expect("reads"),
            regia_asset::lightmap::Lightmap::from_bytes(fixture).expect("reads")
        );
        // Version 4 (ADR-2107) to the current one (ADR-2314): the same bake and clusters, RGB9E5
        // texels, no denoise record.
        let fixture: &[u8] = include_bytes!("../../../regia_asset/tests/fixtures/lightmap-v4.flmap");
        let migrated = (format.migrate)(fixture, 4).expect("v4 fixture migrates");
        let back = regia_asset::lightmap::Lightmap::from_bytes(&migrated).expect("reads");
        assert_eq!(
            back,
            regia_asset::lightmap::Lightmap::from_bytes(fixture).expect("reads")
        );
        assert_eq!(
            back.texel_encoding(),
            regia_asset::lightmap::LightmapTexelEncoding::Rgb9e5
        );
        assert_eq!(back.denoise, None);
        // Versions 5 and 6 to the current one (ADR-3300): one page, the same bake, the same sections.
        for (found, fixture) in [
            (
                5u32,
                &include_bytes!("../../../regia_asset/tests/fixtures/lightmap-v5.flmap")[..],
            ),
            (
                6,
                &include_bytes!("../../../regia_asset/tests/fixtures/lightmap-v6.flmap")[..],
            ),
        ] {
            let migrated = (format.migrate)(fixture, found).expect("migrates");
            let back = regia_asset::lightmap::Lightmap::from_bytes(&migrated).expect("reads");
            assert_eq!(back.pages(), 1, "v{found}");
            assert_eq!(
                back,
                regia_asset::lightmap::Lightmap::from_bytes(fixture).expect("reads"),
                "v{found}"
            );
            assert_eq!(
                regia_asset::lightmap::Lightmap::read_header(&migrated)
                    .expect("header")
                    .payload_hash,
                regia_asset::lightmap::Lightmap::read_header(fixture)
                    .expect("header")
                    .payload_hash,
                "v{found}: the sections are copied"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `--write` on a v1 `.ui.ron` (ADR-1381): rewritten at the current version (v3 since the UI
    /// designer) with only the version number changed, the `.bak` keeps the v1 original, and the
    /// result loads as the same tree.
    #[test]
    fn write_upgrades_v1_ui_and_keeps_the_original_as_bak() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-ui");
        let file = dir.join("hud.ui.ron");
        let v1 = "// hud\n(\n    version: 1,\n    root: (name: \"hud\", children: [(widget: button)]),\n)\n";
        std::fs::write(&file, v1).expect("fixture");
        let expected =
            regia_ui::parse_ui_ron(v1, "hud", &regia_ui::UiMigrators::default()).expect("v1 loads");

        let plan = plan_with(&dir, &formats()).expect("plan");
        let ui: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "ui").collect();
        assert_eq!(ui.len(), 1);
        assert_eq!((ui[0].found, ui[0].current), (1, regia_ui::UI_RON_VERSION));
        assert!(ui[0].needs_migration());

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v1 ui");

        let migrated = std::fs::read_to_string(&file).expect("migrated file");
        assert_eq!(
            migrated,
            v1.replacen("version: 1", &format!("version: {}", regia_ui::UI_RON_VERSION), 1)
        );
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("migrated version"),
            regia_ui::UI_RON_VERSION
        );
        let reparsed =
            regia_ui::parse_ui_ron(&migrated, "hud", &regia_ui::UiMigrators::default()).expect("reparse");
        assert_eq!(format!("{reparsed:?}"), format!("{expected:?}"));
        let backup = std::fs::read_to_string(dir.join("hud.ui.ron.bak")).expect("backup");
        assert_eq!(backup, v1, "the .bak is the untouched v1 original");

        let again = plan_with(&dir, &formats()).expect("plan");
        let ui: Vec<&FilePlan> = again.iter().filter(|p| p.format == "ui").collect();
        assert_eq!(ui.len(), 1, "the .bak is not planned as a .ui.ron");
        assert!(!ui[0].needs_migration());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A v7 `.ui.ron` with a raw-id mask (ADR-3148): planned for migration, rewritten at the current
    /// version with only the number changed, and the mask still names the same renderer id.
    #[test]
    fn write_upgrades_v7_ui_to_the_current_version() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-ui-v7");
        let file = dir.join("hud.ui.ron");
        let v7 =
            "(\n    version: 7,\n    root: (children: [(name: \"m\", mask: (image: 7, fit: contain))]),\n)\n";
        std::fs::write(&file, v7).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let ui: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "ui").collect();
        assert_eq!((ui[0].found, ui[0].current), (7, regia_ui::UI_RON_VERSION));
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v7 ui");
        let migrated = std::fs::read_to_string(&file).expect("migrated");
        assert_eq!(
            migrated,
            v7.replacen("version: 7", &format!("version: {}", regia_ui::UI_RON_VERSION), 1)
        );
        let back =
            regia_ui::parse_ui_ron(&migrated, "hud", &regia_ui::UiMigrators::default()).expect("current");
        assert_eq!(back.root.children[0].mask.as_ref().and_then(|m| m.image), Some(7));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `.ui.ron` v10 → v11 (ADR-9980): `--write` rewrites a v10 file with a two-element text input
    /// and a `preserve_aspect` image at v11 with only the version number changed (comments kept),
    /// and the result reads the old text input with no options and the image as `contain`.
    #[test]
    fn write_upgrades_v10_ui_text_input_and_image_to_v11() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-ui-v10");
        let file = dir.join("form.ui.ron");
        let v10 = "// sign-in form\n(\n    version: 10, // v10\n    root: (children: [\n        // name\n        \
                   (name: \"user\", widget: text_input(\"Name\", false)),\n        \
                   (name: \"logo\", image: (id: 3)),\n    ]),\n)\n";
        std::fs::write(&file, v10).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let ui: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "ui").collect();
        assert_eq!((ui[0].found, ui[0].current), (10, regia_ui::UI_RON_VERSION));
        assert!(ui[0].needs_migration());
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v10 ui");
        let migrated = std::fs::read_to_string(&file).expect("migrated");
        assert_eq!(
            migrated,
            v10.replacen(
                "version: 10,",
                &format!("version: {},", regia_ui::UI_RON_VERSION),
                1
            )
        );
        let back = regia_ui::parse_ui_ron(&migrated, "form", &regia_ui::UiMigrators::default()).expect("v11");
        let Some(regia_ui::authoring::WidgetDef::TextInput(placeholder, multiline, options)) =
            &back.root.children[0].widget
        else {
            panic!("a text input");
        };
        assert_eq!((placeholder.as_str(), *multiline), ("Name", false));
        assert!(options.is_default());
        let image = back.root.children[1].image.as_ref().expect("image");
        assert_eq!(image.effective_fit(), regia_ui::ImageFit::Contain);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `.ui.ron` v12 → v13 (ADR-14598): `--write` rewrites a v12 file with a two-element list and a
    /// built-in text filter at v13 with only the version number changed (comments kept); the list
    /// reads with no authored selection and the filter is unchanged.
    #[test]
    fn write_upgrades_v12_ui_list_and_filter_to_v13() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-ui-v12");
        let file = dir.join("loadout.ui.ron");
        let v12 = "// loadout\n(\n    version: 12, // v12\n    root: (children: [\n        \
                   (name: \"weapons\", widget: list(20, 24.0)),\n        \
                   (name: \"pin\", widget: text_input(\"PIN\", false, (filter: integer))),\n    ]),\n)\n";
        std::fs::write(&file, v12).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let ui: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "ui").collect();
        assert_eq!((ui[0].found, ui[0].current), (12, regia_ui::UI_RON_VERSION));
        assert!(ui[0].needs_migration());
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v12 ui");
        let migrated = std::fs::read_to_string(&file).expect("migrated");
        assert_eq!(
            migrated,
            v12.replacen(
                "version: 12,",
                &format!("version: {},", regia_ui::UI_RON_VERSION),
                1
            )
        );
        let back =
            regia_ui::parse_ui_ron(&migrated, "loadout", &regia_ui::UiMigrators::default()).expect("v13");
        let Some(regia_ui::authoring::WidgetDef::List(count, _, selection)) = &back.root.children[0].widget
        else {
            panic!("a list");
        };
        assert_eq!(*count, 20);
        assert!(selection.is_default());
        let Some(regia_ui::authoring::WidgetDef::TextInput(_, _, options)) = &back.root.children[1].widget
        else {
            panic!("a text input");
        };
        assert_eq!(options.filter, regia_ui::authoring::TextFilterDef::Integer);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A v1 `.ui.ron` whose body the loader rejects fails the migration and is left untouched.
    #[test]
    fn a_broken_v1_ui_is_not_rewritten() {
        let v1 = b"(version: 1, root: (naem: \"typo\"))";
        let err = migrate_ui(v1, 1).expect_err("unknown field");
        assert!(err.contains("naem"), "{err}");
        assert!(migrate_ui(b"(version: 1, root: ())", 1).is_ok());
    }

    /// `.wstream` v1 → v2 (ADR-2483): `--write` rewrites a cooked v1 world index at v2 with no
    /// atlases (backup kept) and leaves a current one and other cooked files alone.
    #[test]
    fn write_upgrades_v1_world_indexes_to_v2() {
        use regia_world::format::{WORLD_INDEX_FORMAT_VERSION, WorldIndex, world_index_file_version};
        let dir = regia_test_utils::unique_temp_dir("regia-upgrade-wstream");
        let cache = dir.join(".regia/cooked/linux");
        std::fs::create_dir_all(&cache).expect("tmp dir");
        let index = |n: u128| WorldIndex {
            format_version: WORLD_INDEX_FORMAT_VERSION,
            level: regia_core::id::Guid::from_u128(n),
            content_hash: [0; 32],
            settings: regia_scene::streaming::LevelStreaming {
                enabled: true,
                ..Default::default()
            },
            cells: vec![],
            bounds: [regia_scene::stream_grid::CellCoord::new(0, 0); 2],
            hlod: None,
            replicated: vec![],
            nav: None,
        };
        let old = index(1).to_v1_bytes().expect("v1");
        let current = index(2).to_bytes().expect("v2");
        std::fs::write(cache.join("old.fckd"), &old).expect("write");
        std::fs::write(cache.join("current.fckd"), &current).expect("write");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        let migrated = std::fs::read(cache.join("old.fckd")).expect("old");
        assert_eq!(world_index_file_version(&migrated).expect("probe"), Some(2));
        assert_eq!(WorldIndex::decode_any(&migrated).expect("v2"), index(1));
        assert_eq!(std::fs::read(cache.join("old.fckd.bak")).expect("backup"), old);
        assert_eq!(
            std::fs::read(cache.join("current.fckd")).expect("current"),
            current
        );
        assert!(!cache.join("current.fckd.bak").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-2411: `--write` moves a v11 level to v12 naming no terrain (its side files keep the
    /// level's name, so it loads the same terrain), and a `.grassdensity.bin` at v1 is current.
    #[test]
    fn write_upgrades_a_v11_level_to_v12_and_reads_grass_density_versions() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-level-v12");
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file = dir.join("arena.level.ron");
        std::fs::write(
            &file,
            r#"SceneFile(
    format_version: 11,
    entities: [],
    resources: {
        "regia_scene::level::LevelSettings": (look: (exposure_bias_ev: 0.5)),
    },
)"#,
        )
        .expect("fixture");
        let density = regia_terrain::GrassDensityPaint::new(8).expect("density");
        std::fs::write(
            dir.join("arena.grassdensity.bin"),
            density.to_bytes().expect("bytes"),
        )
        .expect("density");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v11 level");
        let migrated = std::fs::read_to_string(&file).expect("read");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        let level =
            regia_scene::level::Level::from_ron_str(regia_scene::level::LevelId::default(), &migrated)
                .expect("the migrated level reads");
        assert_eq!(level.settings.terrain, None, "a v11 level names no terrain");
        assert!(!migrated.contains("terrain"), "{migrated}");
        let bytes = std::fs::read(dir.join("arena.grassdensity.bin")).expect("density");
        assert_eq!(
            postcard_version(&bytes).expect("probe"),
            Some(regia_terrain::GRASS_DENSITY_FORMAT_VERSION)
        );
        assert!(
            !dir.join("arena.grassdensity.bin.bak").exists(),
            "a current file is not rewritten"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-2860: `--write` moves a v12 level to v13 naming no capture bake, and a `.fcap` at v1
    /// is current.
    #[test]
    fn write_upgrades_a_v12_level_to_v13_and_reads_fcap_versions() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-level-v13");
        let file = dir.join("hall.level.ron");
        std::fs::write(
            &file,
            r#"SceneFile(
    format_version: 12,
    entities: [],
    resources: {
        "regia_scene::level::LevelSettings": (look: (exposure_bias_ev: 0.5)),
    },
)"#,
        )
        .expect("fixture");
        let bake = regia_asset::local_capture_bake::FcapFile {
            width: 4,
            captures: vec![],
        };
        std::fs::write(dir.join("hall.fcap"), bake.to_bytes().expect("bytes")).expect("fcap");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v12 level");
        let migrated = std::fs::read_to_string(&file).expect("read");
        assert_eq!(
            read_ron_version(migrated.as_bytes()).expect("version"),
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        let level =
            regia_scene::level::Level::from_ron_str(regia_scene::level::LevelId::default(), &migrated)
                .expect("the migrated level reads");
        assert_eq!(
            level.settings.look.captures, None,
            "a v12 level names no capture bake"
        );
        assert!(!migrated.contains("captures"), "{migrated}");
        assert!(
            !dir.join("hall.fcap.bak").exists(),
            "a current bake is not rewritten"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-10079: `--write` moves a v13 level that names a terrain through v14, spelling
    /// `sample_layout: VertexCentered` and keeping every other terrain field. ADR-10404 continues
    /// that chain to the current scene version and does not invent `grid_origin_m`,
    /// `world_depth_m` or `band_bounds_final_exposure`. A second `--write` changes no byte.
    #[test]
    fn write_upgrades_a_v13_terrain_level_to_v14_once() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-level-v14");
        let file = dir.join("ridge.level.ron");
        std::fs::write(
            &file,
            r#"SceneFile(
    format_version: 13,
    entities: [],
    resources: {
        "regia_scene::level::LevelSettings": (terrain: Some((
            layers: "maps/ridge/terrain.layers.ron",
            map: "maps/ridge",
            world_width_m: Some(1280.0),
            height_scale_m: 300.0,
            height_offset_m: -12.0,
        ))),
    },
)"#,
        )
        .expect("fixture");
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v13 level");
        let once = std::fs::read(&file).expect("read");
        assert_eq!(
            read_ron_version(&once).expect("version"),
            regia_scene::format::SCENE_FORMAT_VERSION
        );
        let text = String::from_utf8(once.clone()).expect("utf-8");
        assert!(text.contains("sample_layout: VertexCentered"), "{text}");
        assert!(!text.contains("grid_origin_m"), "{text}");
        assert!(!text.contains("world_depth_m"), "{text}");
        assert!(!text.contains("band_bounds_final_exposure"), "{text}");
        let level = regia_scene::level::Level::from_ron_str(regia_scene::level::LevelId::default(), &text)
            .expect("the migrated level reads");
        let terrain = level.settings.terrain.expect("terrain kept");
        assert_eq!(
            terrain.sample_layout,
            regia_scene::level::TerrainSampleLayout::VertexCentered
        );
        assert_eq!(terrain.world_width_m, Some(1280.0));
        run_with(&args, &formats()).expect("a second --write");
        assert_eq!(
            std::fs::read(&file).expect("read"),
            once,
            "the second run changes nothing"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A launcher crate as the templates wrote it before ADR-2645: no build script, no
    /// build-dependencies.
    const OLD_LAUNCHER: &str = "[package]\nname = \"g_launcher\"\nversion.workspace = true\n\n[[bin]]\nname = \"g\"\npath = \"src/main.rs\"\n\n[dependencies]\nregia = { path = \"../engine/crates/regia\" }\ng = { path = \"../game\" }\n";

    /// A project shaped like the blank template: the launcher, the editor and the Android crate.
    fn old_template_project(label: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(label);
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"G\"\nid = \"com.example.g\"\n",
        )
        .expect("manifest");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"launcher\", \"editor\", \"android\"]\n",
        )
        .expect("workspace");
        for crate_dir in ["launcher/src", "editor/src", "android/src"] {
            std::fs::create_dir_all(dir.join(crate_dir)).expect("dirs");
        }
        std::fs::write(dir.join("launcher/Cargo.toml"), OLD_LAUNCHER).expect("launcher");
        std::fs::write(dir.join("launcher/src/main.rs"), "fn main() {}\n").expect("main");
        let editor = "[package]\nname = \"g_editor\"\n\n[dependencies]\nregia = { path = \"../engine/crates/regia\" }\n";
        std::fs::write(dir.join("editor/Cargo.toml"), editor).expect("editor");
        std::fs::write(dir.join("editor/src/main.rs"), "fn main() {}\n").expect("main");
        let android = "[package]\nname = \"g_android\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\nregia = { path = \"../engine/crates/regia\" }\n";
        std::fs::write(dir.join("android/Cargo.toml"), android).expect("android");
        std::fs::write(dir.join("android/src/lib.rs"), "").expect("lib");
        dir
    }

    fn write_args(project: &Path) -> UpgradeProjectArgs {
        UpgradeProjectArgs {
            project: project.to_path_buf(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        }
    }

    /// ADR-2645: `--write` gives an old template project's launcher the Windows build script and
    /// its build-dependencies once; a second run changes nothing; the editor and the Android crate
    /// are not game executables.
    #[test]
    fn upgrade_project_adds_the_windows_build_script_once() {
        let dir = old_template_project("upgrade-build-script");
        let plans = plan_build_scripts(&dir);
        assert_eq!(
            plans,
            [BuildScriptPlan {
                dir: "launcher",
                action: BuildScriptAction::Add
            }]
        );
        let dry = UpgradeProjectArgs {
            write: false,
            ..write_args(&dir)
        };
        run_with(&dry, &[]).expect("dry run");
        assert!(
            !dir.join("launcher/build.rs").exists(),
            "a dry run writes nothing"
        );

        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/build.rs")).expect("build.rs"),
            regia_templates::WINDOWS_BUILD_SCRIPT
        );
        let manifest = std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest");
        assert!(
            manifest.starts_with(OLD_LAUNCHER),
            "the old text is kept: {manifest}"
        );
        assert!(
            manifest.ends_with(&regia_templates::windows_build_dependencies_table()),
            "{manifest}"
        );
        let parsed: toml::Table = manifest.parse().expect("still TOML");
        assert!(parsed["build-dependencies"].get("winresource").is_some());
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/Cargo.toml.bak")).expect("backup"),
            OLD_LAUNCHER
        );
        for other in ["editor/build.rs", "android/build.rs", "build.rs"] {
            assert!(!dir.join(other).exists(), "{other}");
        }

        // Idempotent: the second run plans `current` and writes no second backup.
        assert_eq!(plans_status(&dir), ["launcher/build.rs: current"]);
        run_with(&write_args(&dir), &[]).expect("second --write");
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest"),
            manifest
        );
        assert!(!dir.join("launcher/Cargo.toml.bak.2").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 0.2.23 template build script: the current one without the blocks ADR-5181 added.
    fn earlier_template_script() -> String {
        // The blocks ADR-5181 added (as in regia_templates' windows_build_tests).
        const ADR_5181_BLOCKS: [&str; 4] = [
            "//! It also gives the exe's main thread an 8 MiB stack, the size Linux gives it. Windows reserves\n\
             //! 1 MiB unless the exe asks for more, and a debug build of a template game overflows that while\n\
             //! it starts (seen on Windows 11, MSVC, 2026-11-10).\n\
             //!\n",
            "\n/// The main thread's stack reserve in bytes (the Linux default; Windows' own default is 1 MiB).\n\
             pub(crate) const MAIN_STACK_BYTES: u32 = 8 << 20;\n",
            "    let target_env = std::env::var(\"CARGO_CFG_TARGET_ENV\").unwrap_or_default();\n\
             \x20   if let Some(arg) = main_stack_link_arg(&target_env) {\n\
             \x20       println!(\"cargo:rustc-link-arg-bins={arg}\");\n\
             \x20   }\n",
            "/// The linker argument that sets the exe's main-thread stack reserve to [`MAIN_STACK_BYTES`]:\n\
             /// `/STACK` for the MSVC linker, `--stack` for MinGW `ld` and `lld`. Another toolchain gets none.\n\
             pub(crate) fn main_stack_link_arg(target_env: &str) -> Option<String> {\n\
             \x20   match target_env {\n\
             \x20       \"msvc\" => Some(format!(\"/STACK:{MAIN_STACK_BYTES}\")),\n\
             \x20       \"gnu\" => Some(format!(\"-Wl,--stack,{MAIN_STACK_BYTES}\")),\n\
             \x20       _ => None,\n\
             \x20   }\n\
             }\n\
             \n",
        ];
        // The icon-cap blocks of the build script (as in regia_templates' windows_build_tests).
        const ICON_CAP_BLOCKS: [&str; 2] = [
            "\n/// What a larger icon is pre-resampled to before the icon sizes are made: the largest size is\n\
             /// 256, so a 1024 source loses nothing, and the premultiplied f32 copy stays at 16 MB instead\n\
             /// of ~270 MB for a 4096 icon in a build script.\n\
             pub(crate) const ICON_SOURCE_CAP: u32 = 1024;\n\
             \n\
             /// The side `ico_from_rgba` resamples the fitted icon from: at most [`ICON_SOURCE_CAP`].\n\
             pub(crate) fn icon_source_side(width: u32) -> u32 {\n\
             \x20   width.min(ICON_SOURCE_CAP)\n\
             }\n",
            "    // Pre-resample a large source once so each size pass works from at most 1024 px (see\n\
             \x20   // `ICON_SOURCE_CAP`): memory stays at build-script scale.\n\
             \x20   let square = if square.width > ICON_SOURCE_CAP {\n\
             \x20       resize(&square, icon_source_side(square.width))\n\
             \x20   } else {\n\
             \x20       square\n\
             \x20   };\n",
        ];
        // The SPDX first line the script gained with ADR-10225.
        const SPDX_BLOCKS: [&str; 1] = ["// SPDX-License-Identifier: MIT-0\n"];
        let mut earlier =
            include_str!("../../../regia_templates/src/windows_build_before_icon_error.rs.txt").to_owned();
        for block in SPDX_BLOCKS
            .into_iter()
            .chain(ADR_5181_BLOCKS)
            .chain(ICON_CAP_BLOCKS)
        {
            earlier = earlier.replacen(block, "", 1);
        }
        earlier
    }

    /// ADR-5181: an unchanged copy of the 0.2.23 template script (no main-thread stack size) is
    /// replaced by the current one; an edited copy stays the user's.
    #[test]
    fn upgrade_project_updates_an_earlier_template_build_script() {
        let earlier = earlier_template_script();
        assert!(regia_templates::is_earlier_windows_build_script(&earlier));

        let dir = old_template_project("upgrade-earlier-build-script");
        run_with(&write_args(&dir), &[]).expect("--write adds the script");
        let manifest = std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest");
        std::fs::write(dir.join("launcher/build.rs"), earlier.replace('\n', "\r\n")).expect("0.2.23 script");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: update"]);
        run_with(&write_args(&dir), &[]).expect("--write updates it");
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/build.rs")).expect("build.rs"),
            regia_templates::WINDOWS_BUILD_SCRIPT
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest"),
            manifest,
            "the manifest already had its build-dependencies"
        );
        assert_eq!(plans_status(&dir), ["launcher/build.rs: current"]);

        // An edited earlier copy is the user's.
        std::fs::write(dir.join("launcher/build.rs"), format!("{earlier}// mine\n")).expect("edited");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: user_script"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KIF-0392: a project whose `Regia.toml` names no icon gets the script that refuses a configured
    /// icon it cannot use, once, and nothing else about the project changes.
    #[test]
    fn kib_project_generated_build_upgrade_updates_the_icon_script_once() {
        let previous = include_str!("../../../regia_templates/src/windows_build_before_icon_error.rs.txt");
        let dir = old_template_project("kib-upgrade-icon-script");
        run_with(&write_args(&dir), &[]).expect("--write adds the script");
        std::fs::write(dir.join("launcher/build.rs"), previous).expect("the previous script");
        let read = |path: &str| std::fs::read_to_string(dir.join(path)).expect("read");
        let settings = read("Regia.toml");
        assert!(!settings.contains("icon"), "{settings}");
        let manifest = read("launcher/Cargo.toml");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: update"]);
        run_with(&write_args(&dir), &[]).expect("--write updates it");
        let updated = read("launcher/build.rs");
        assert_eq!(updated, regia_templates::WINDOWS_BUILD_SCRIPT);
        assert_eq!(plans_status(&dir), ["launcher/build.rs: current"]);
        run_with(&write_args(&dir), &[]).expect("second --write");
        assert_eq!(read("launcher/build.rs"), updated);
        assert_eq!(read("Regia.toml"), settings, "an omitted icon stays omitted");
        assert_eq!(read("launcher/Cargo.toml"), manifest);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-5617: an unchanged earlier script whose manifest cannot take the
    /// build-dependencies by a text edit plans `manual`, as the current script does, not
    /// `user_script` (it is the engine's file, not the user's); `--write` leaves both alone.
    #[test]
    fn an_earlier_script_with_an_uneditable_manifest_plans_manual() {
        let dir = old_template_project("upgrade-earlier-manual");
        let manifest = format!("{OLD_LAUNCHER}\n[build-dependencies.cc]\nversion = \"1\"\n");
        assert_eq!(
            with_build_dependencies(&manifest),
            None,
            "no header line to extend"
        );
        std::fs::write(dir.join("launcher/Cargo.toml"), &manifest).expect("manifest");
        let earlier = earlier_template_script();
        std::fs::write(dir.join("launcher/build.rs"), &earlier).expect("0.2.23 script");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: manual"]);
        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/build.rs")).expect("build.rs"),
            earlier
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest"),
            manifest
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-5617: a net-game project's dedicated server is a game executable
    /// too, so `--write` gives `server/build.rs` the template's script and its build-dependencies.
    #[test]
    fn upgrade_project_gives_the_net_game_server_the_build_script() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-net-server");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"N\"\nid = \"com.example.n\"\n",
        )
        .expect("manifest");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"game\", \"server\", \"client\"]\n",
        )
        .expect("workspace");
        for side in ["server", "client"] {
            std::fs::create_dir_all(dir.join(side).join("src")).expect("dirs");
            let cargo = format!(
                "[package]\nname = \"n_{side}\"\n\n[dependencies]\nn = {{ path = \"../game\" }}\nregia = {{ path = \"../engine/crates/regia\" }}\n"
            );
            std::fs::write(dir.join(side).join("Cargo.toml"), cargo).expect("crate");
            std::fs::write(dir.join(side).join("src/main.rs"), "fn main() {}\n").expect("main");
        }
        assert_eq!(
            plans_status(&dir),
            ["client/build.rs: add", "server/build.rs: add"]
        );
        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(
            std::fs::read_to_string(dir.join("server/build.rs")).expect("server build.rs"),
            regia_templates::WINDOWS_BUILD_SCRIPT
        );
        let server = std::fs::read_to_string(dir.join("server/Cargo.toml")).expect("manifest");
        assert!(
            server.ends_with(&regia_templates::windows_build_dependencies_table()),
            "{server}"
        );
        assert_eq!(
            plans_status(&dir),
            ["client/build.rs: current", "server/build.rs: current"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-5617: the line for a script written into an unchanged manifest
    /// names the reason of its action.
    #[test]
    fn an_added_script_names_the_icon_reason_and_an_updated_one_the_stack() {
        assert_eq!(
            added_script_reason(&BuildScriptAction::Add),
            "the Windows exe icon and version info, ADR-2645"
        );
        assert_eq!(
            added_script_reason(&BuildScriptAction::Update),
            "the exe's main-thread stack, ADR-5181"
        );
    }

    fn plans_status(dir: &Path) -> Vec<String> {
        plan_build_scripts(dir)
            .iter()
            .map(|p| format!("{}: {}", p.script(), p.status()))
            .collect()
    }

    /// ADR-2645: a build script the user wrote, or a `build =` key pointing elsewhere, is never
    /// replaced, and its manifest is not edited.
    #[test]
    fn upgrade_project_leaves_a_user_build_script_alone() {
        let dir = old_template_project("upgrade-user-build-script");
        let mine = "fn main() { println!(\"cargo:rustc-env=MINE=1\"); }\n";
        std::fs::write(dir.join("launcher/build.rs"), mine).expect("user build.rs");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: user_script"]);
        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/build.rs")).expect("kept"),
            mine
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("kept"),
            OLD_LAUNCHER
        );
        assert!(!dir.join("launcher/Cargo.toml.bak").exists());

        // An edited copy of the template's script is the user's too.
        let edited = regia_templates::WINDOWS_BUILD_SCRIPT.replace(
            "ICON_SIZES: [u32; 4] = [16, 32, 48, 256]",
            "ICON_SIZES: [u32; 4] = [16, 24, 32, 256]",
        );
        assert_ne!(edited, regia_templates::WINDOWS_BUILD_SCRIPT);
        std::fs::write(dir.join("launcher/build.rs"), &edited).expect("edited");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: user_script"]);

        // A crate whose `build` key names another script.
        std::fs::remove_file(dir.join("launcher/build.rs")).expect("rm");
        let custom = OLD_LAUNCHER.replace(
            "version.workspace = true\n",
            "version.workspace = true\nbuild = \"tools/build.rs\"\n",
        );
        std::fs::write(dir.join("launcher/Cargo.toml"), &custom).expect("custom build key");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: user_script"]);
        run_with(&write_args(&dir), &[]).expect("--write");
        assert!(!dir.join("launcher/build.rs").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-2645: a manifest with build-dependencies of its own gets only the missing lines, under
    /// its existing header; one that spells the table some other way is left to the user.
    #[test]
    fn existing_build_dependencies_are_extended_not_duplicated() {
        let text = format!(
            "{OLD_LAUNCHER}\n[build-dependencies]\npng = \"0.18.1\"\ncc = \"1\"\n\n[features]\nx = []\n"
        );
        let edited = with_build_dependencies(&text).expect("extended");
        let parsed: toml::Table = edited.parse().expect("TOML");
        let deps = parsed["build-dependencies"].as_table().expect("table");
        assert_eq!(deps["png"].as_str(), Some("0.18.1"), "the user's pin stays");
        assert_eq!(deps["cc"].as_str(), Some("1"));
        assert!(deps.contains_key("winresource") && deps.contains_key("toml"));
        assert_eq!(edited.matches("png =").count(), 1);
        assert!(parsed["features"].get("x").is_some());
        assert_eq!(
            with_build_dependencies(&edited).as_deref(),
            Some(edited.as_str()),
            "a fixed point"
        );

        let dotted = format!("build-dependencies = {{ cc = \"1\" }}\n{OLD_LAUNCHER}");
        assert_eq!(with_build_dependencies(&dotted), None);
        assert_eq!(with_build_dependencies("[package\n"), None, "not TOML");

        // The template's script present but its dependencies missing: only the manifest changes.
        let dir = old_template_project("upgrade-build-deps");
        std::fs::write(
            dir.join("launcher/build.rs"),
            regia_templates::WINDOWS_BUILD_SCRIPT,
        )
        .expect("ours");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: dependencies"]);
        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: current"]);
        std::fs::write(dir.join("launcher/Cargo.toml"), &dotted).expect("dotted");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: manual"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-TL-016 (ADR-11421): a build-dependency pin that is semver-incompatible with the
    /// template's (`png = "0.17"` when the script needs 0.18) is replaced; a compatible pin, a
    /// range and a wildcard stay as the user wrote them (ADR-2645, ADR-7666).
    #[test]
    fn ki_tl_016_stale_incompatible_build_dep_pin() {
        let text = format!(
            "{OLD_LAUNCHER}\n[build-dependencies]\npng = \"0.17\"\nwinresource = {{ version = \"0.1.30\", default-features = false }}\ntoml = \"=0.5.11\"\ncc = \"1\"\n"
        );
        let edited = with_build_dependencies(&text).expect("edited");
        let parsed: toml::Table = edited.parse().expect("TOML");
        let deps = parsed["build-dependencies"].as_table().expect("table");
        assert_eq!(deps["png"].as_str(), Some("0.18"), "a stale 0.17 pin is replaced");
        assert_eq!(
            deps["winresource"]["version"].as_str(),
            Some("0.1.30"),
            "a compatible pin stays"
        );
        assert_eq!(
            deps["winresource"]["default-features"].as_bool(),
            Some(false),
            "the user's keys stay"
        );
        assert_eq!(
            deps["toml"]["version"].as_str(),
            Some("1"),
            "an exact 0.5 pin is replaced"
        );
        assert_eq!(deps["cc"].as_str(), Some("1"));
        assert_eq!(edited.matches("png =").count(), 1);
        assert_eq!(
            with_build_dependencies(&edited).as_deref(),
            Some(edited.as_str()),
            "a fixed point"
        );

        for keep in ["0.18.1", "^0.18", "~0.18.2", ">=0.16", "*", "0.18.*"] {
            let text = format!("{OLD_LAUNCHER}\n[build-dependencies]\npng = \"{keep}\"\n");
            let edited = with_build_dependencies(&text).expect("edited");
            let parsed: toml::Table = edited.parse().expect("TOML");
            assert_eq!(
                parsed["build-dependencies"]["png"].as_str(),
                Some(keep),
                "{keep} stays"
            );
        }

        let table = format!(
            "{OLD_LAUNCHER}\n[build-dependencies]\npng = {{ version = \"0.17.2\", features = [\"unstable\"] }}\n"
        );
        let edited = with_build_dependencies(&table).expect("edited");
        let parsed: toml::Table = edited.parse().expect("TOML");
        let png = &parsed["build-dependencies"]["png"];
        assert_eq!(png["version"].as_str(), Some("0.18"), "only the version changes");
        assert_eq!(png["features"].as_array().map(Vec::len), Some(1), "features stay");

        // A current template project whose launcher pins png 0.17 plans a dependency edit.
        let dir = old_template_project("ki-tl-016-stale-pin");
        std::fs::write(
            dir.join("launcher/build.rs"),
            regia_templates::WINDOWS_BUILD_SCRIPT,
        )
        .expect("ours");
        let stale = format!(
            "{OLD_LAUNCHER}\n{}",
            regia_templates::windows_build_dependencies_table()
        )
        .replace("png = \"0.18\"", "png = \"0.17\"");
        std::fs::write(dir.join("launcher/Cargo.toml"), &stale).expect("stale");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: dependencies"]);
        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: current"]);
        let written = std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest");
        assert!(written.contains("png = \"0.18\""), "{written}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-TL-016: a stale pin written as a TOML literal string (`'0.17'`), bare or as an inline
    /// table's version, is replaced like a basic string; one whose version the rewrite cannot find
    /// (an escape) is not reported as replaced, so the crate plans a manual edit, not `current`.
    #[test]
    fn ki_tl_016_literal_string_pins_are_replaced_or_left_manual() {
        for (pin, extra) in [
            ("png = '0.17'", None),
            ("png = { version = '0.17' }", None),
            (
                "png = { version = '0.17.2', features = ['unstable'] }",
                Some("features"),
            ),
        ] {
            let text = format!("{OLD_LAUNCHER}\n[build-dependencies]\n{pin}\n");
            let edited = with_build_dependencies(&text).unwrap_or_else(|| panic!("{pin}: edited"));
            let parsed: toml::Table = edited.parse().expect("TOML");
            let png = &parsed["build-dependencies"]["png"];
            assert_eq!(
                requirement_of(png),
                Some("0.18"),
                "{pin}: the stale literal pin is replaced:\n{edited}"
            );
            if let Some(key) = extra {
                assert!(png.get(key).is_some(), "{pin}: the user's `{key}` stays");
            }
            assert_eq!(edited.matches("png =").count(), 1, "{pin}");
            assert_eq!(
                with_build_dependencies(&edited).as_deref(),
                Some(edited.as_str()),
                "{pin}: a fixed point"
            );
        }

        // `"0\u002E17"` is `0.17`, but the line has no `"0.17"` to swap.
        let escaped = format!("{OLD_LAUNCHER}\n[build-dependencies]\npng = {{ version = \"0\\u002E17\" }}\n");
        let parsed: toml::Table = escaped.parse().expect("TOML");
        assert_eq!(requirement_of(&parsed["build-dependencies"]["png"]), Some("0.17"));
        assert_eq!(with_build_dependencies(&escaped), None, "an unchanged stale line");

        // A current template project: the literal pin plans a dependency edit and `--write` fixes
        // it; the escaped pin plans a manual edit.
        let dir = old_template_project("ki-tl-016-literal-pin");
        std::fs::write(
            dir.join("launcher/build.rs"),
            regia_templates::WINDOWS_BUILD_SCRIPT,
        )
        .expect("ours");
        let current = format!(
            "{OLD_LAUNCHER}\n{}",
            regia_templates::windows_build_dependencies_table()
        );
        assert!(current.contains("png = \"0.18\""), "{current}");
        let literal = current.replace("png = \"0.18\"", "png = '0.17'");
        std::fs::write(dir.join("launcher/Cargo.toml"), &literal).expect("literal");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: dependencies"]);
        run_with(&write_args(&dir), &[]).expect("--write");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: current"]);
        let written = std::fs::read_to_string(dir.join("launcher/Cargo.toml")).expect("manifest");
        assert!(written.contains("png = \"0.18\""), "{written}");
        let escaped = current.replace("png = \"0.18\"", "png = { version = \"0\\u002E17\" }");
        std::fs::write(dir.join("launcher/Cargo.toml"), &escaped).expect("escaped");
        assert_eq!(plans_status(&dir), ["launcher/build.rs: manual"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-2645: the quick template's single crate and the net game's client are game executables
    /// too; a virtual workspace root is not.
    #[test]
    fn quick_crates_and_net_clients_get_the_build_script() {
        let quick = regia_test_utils::unique_temp_dir("upgrade-quick-build");
        std::fs::create_dir_all(quick.join("src")).expect("dirs");
        let manifest = "[package]\nname = \"q\"\nversion = \"0.1.0\"\n\n[dependencies]\nregia = { path = \"../e/crates/regia\" }\n\n[profile.dev.package.\"*\"]\nopt-level = 2\n";
        std::fs::write(quick.join("Cargo.toml"), manifest).expect("quick");
        std::fs::write(quick.join("src/main.rs"), "fn main() {}\n").expect("main");
        assert_eq!(plans_status(&quick), ["build.rs: add"]);
        run_with(&write_args(&quick), &[]).expect("--write");
        assert!(quick.join("build.rs").is_file());
        let text = std::fs::read_to_string(quick.join("Cargo.toml")).expect("manifest");
        let parsed: toml::Table = text.parse().expect("TOML");
        assert!(parsed["build-dependencies"].get("png").is_some());
        assert!(
            parsed["profile"].get("dev").is_some(),
            "the profile table survives"
        );
        let _ = std::fs::remove_dir_all(&quick);

        let net = old_template_project("upgrade-net-build");
        std::fs::create_dir_all(net.join("client/src")).expect("dirs");
        std::fs::write(
            net.join("client/Cargo.toml"),
            OLD_LAUNCHER.replace("g_launcher", "g_client"),
        )
        .expect("client");
        std::fs::write(net.join("client/src/main.rs"), "fn main() {}\n").expect("main");
        assert_eq!(
            plans_status(&net),
            ["launcher/build.rs: add", "client/build.rs: add"]
        );
        let _ = std::fs::remove_dir_all(&net);
    }

    #[test]
    fn a_v3_vehicle_becomes_v4_with_no_tire_transients_and_a_backup() {
        use regia::physics::vehicle_asset::{VEHICLE_FORMAT_VERSION, VehicleAsset};
        let project = regia_test_utils::unique_temp_dir("upgrade_vehicle_v3");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let file = assets.join("slip.vehicle.ron");
        let v3 = "(format_version: 3, name: \"slip\", config: (wheels: [(steer: true, tire_model: Slip((cornering_stiffness: 51234.5)))]))";
        std::fs::write(&file, v3).expect("write");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(VEHICLE_FORMAT_VERSION, 4);
        assert_eq!(
            regia_core::version::peek_ron_version(&text).expect("version"),
            VEHICLE_FORMAT_VERSION
        );
        let up = VehicleAsset::from_ron(&text).expect("loads");
        let tire = up.config.wheels[0].tire_model.slip().expect("slip");
        assert!(!tire.has_transients());
        assert_eq!(tire.cornering_stiffness.to_bits(), 51234.5_f32.to_bits());
        assert_eq!(Ok(up), VehicleAsset::from_ron(v3));
        let backup = assets.join("slip.vehicle.ron.bak");
        assert_eq!(std::fs::read_to_string(backup).expect("backup"), v3);
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn a_v1_vehicle_snapshot_becomes_v2_and_keeps_its_backup() {
        use regia::physics::vehicle_snapshot::VehicleSnapshot;
        let project = regia_test_utils::unique_temp_dir("upgrade_vehicle_snapshot_v1");
        let file = project.join("saved.vehicle-snapshot.ron");
        let old = r#"(format_version:1,translation:(1.0,2.0,3.0),rotation:(0.0,0.0,0.0,1.0),
            linear_velocity:(0.0,0.0,0.0),angular_velocity:(0.0,0.0,0.0),wheels:[],
            vehicle_speed:0.0,drivetrain:None,
            tires:[(anchor:None,anchor_body:None,slip:false,lateral_force:0.0,
                longitudinal_force:0.0,load:3.0,slip_angle:0.5,stuck:false)],
            input:(throttle:0.0,brake:0.0,steer:0.0),steps:7,contact_shift:(0.0,0.0,0.0),
            chassis_in_contact:false)"#;
        std::fs::write(project.join("saved.tmp"), old).expect("fixture");
        std::fs::rename(project.join("saved.tmp"), &file).expect("publish fixture");
        let before = VehicleSnapshot::from_ron(old).expect("v1 reads");
        assert_eq!(plan_with(&project, &formats()).expect("plan")[0].found, 1);
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade");
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(regia_core::version::peek_ron_version(&text).expect("version"), 2);
        assert_eq!(VehicleSnapshot::from_ron(&text).expect("v2 reads"), before);
        assert_eq!(
            std::fs::read_to_string(project.join("saved.vehicle-snapshot.ron.bak")).expect("backup"),
            old
        );
        assert!(!plan_with(&project, &formats()).expect("current plan")[0].needs_migration());
        std::fs::remove_dir_all(project).expect("cleanup");
    }

    /// ADR-8121: v1/v2 `.decal.ron` upgrades to v3, preserving comments and atlas choice.
    #[test]
    fn old_decal_prefabs_upgrade_to_v3() {
        for version in [1, 2] {
            let old = format!(
                "// a scorch\n(version: {version}, name: \"s\", half_size: (1.0, 1.0, 0.3), channels: \"albedo+normal\", atlas: \"scorch\")"
            );
            let out = migrate_decal(old.as_bytes(), version).expect("migrates");
            let text = String::from_utf8(out).expect("utf-8");
            assert!(text.starts_with("// a scorch"), "{text}");
            assert!(text.contains("version: 3"), "{text}");
            let prefab = regia_vfx::DecalPrefab::from_ron(&text).expect("loads");
            assert_eq!(prefab.atlas, "scorch");
            assert!(prefab.texture.is_none());
            assert_eq!(
                migrate_decal(text.as_bytes(), 3).expect("current"),
                text.as_bytes()
            );
        }
        assert!(migrate_decal(b"(version: 9, name: \"s\", half_size: (1.0, 1.0, 1.0))", 9).is_err());
    }

    /// ADR-3237: `.fgiv` split parts a bake wrote at v4 are rewritten at v5 (with a backup), read
    /// back as the same uncropped parts, and the set still joins into the unsplit volume; a v5
    /// part beside them is current and not touched.
    #[test]
    fn upgrade_project_rewrites_v4_split_parts_at_v5() {
        use regia_asset::baked_gi::{
            BAKED_GI_VERSION, BakeInfo, BakeLights, BakedGiVolume, ProbeData, ProbeFlags, ProbeMeta,
            TerrainLayer, VolumeLayout,
        };
        use regia_asset::baked_gi_split::{baked_gi_version, split_part_path};
        let dir = regia_test_utils::unique_temp_dir("upgrade-fgiv-v4");
        let mut layout = VolumeLayout {
            terrain: Some(TerrainLayer {
                origin: [0.0, 0.0],
                spacing: [2.0, 2.0],
                counts: [16, 3],
                levels: vec![1.0],
                ground: vec![0.0; 48],
            }),
            bricks: Vec::new(),
            moment_resolution: 2,
            max_distance: 8.0,
        };
        layout.assign_brick_offsets();
        let probes: Vec<ProbeData> = (0..layout.probe_count())
            .map(|i| ProbeData {
                sh: std::array::from_fn(|c| {
                    // Light in the four components a version 1 to 5 file holds (ADR-10494).
                    if c < regia_asset::baked_gi::LEGACY_GI_COMPONENTS {
                        [[0.2 + i as f32 * 0.01, 0.0, 0.0, 0.0]; 3]
                    } else {
                        [[0.0; 4]; 3]
                    }
                }),
                moments: vec![[1.0, 2.0]; 4],
                meta: ProbeMeta {
                    offset: [0.0; 3],
                    flags: ProbeFlags::VALID,
                },
            })
            .collect();
        let whole = BakedGiVolume::from_probes(&layout, BakeLights::default(), BakeInfo::default(), &probes)
            .expect("volume");
        let parts = whole
            .split_parts(layout.runtime_buffer_bytes() * 7 / 10)
            .expect("splits");
        assert_eq!(parts.len(), 2);
        let entry = dir.join("map.fgiv");
        let v4: Vec<Vec<u8>> = parts.iter().map(|p| p.to_bytes_v4().expect("v4")).collect();
        std::fs::write(split_part_path(&entry, 0), &v4[0]).expect("write part 0");
        std::fs::write(split_part_path(&entry, 1), parts[1].to_bytes().expect("v5")).expect("write part 1");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let gi: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "baked-gi").collect();
        assert_eq!(gi.len(), 2, "both part files are found");
        assert_eq!(gi.iter().filter(|p| p.needs_migration()).count(), 1);
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        let migrated = std::fs::read(&entry).expect("part 0");
        assert_eq!(baked_gi_version(&migrated).expect("version"), BAKED_GI_VERSION);
        assert_eq!(migrated, parts[0].to_bytes().expect("v5"));
        assert_eq!(
            std::fs::read(entry.with_extension("fgiv.bak")).expect("backup"),
            v4[0]
        );
        assert!(!split_part_path(&entry, 1).with_extension("fgiv.bak").exists());
        let set = BakedGiVolume::read_split_set(&entry).expect("the set reads");
        assert_eq!(set, parts);
        assert!(BakedGiVolume::join_split_set(&set).expect("joins") == whole);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ADR-10405: a `.sight.ron` with no `format_version` is version 0. `upgrade-project` must
    /// plan it and `--write` must stamp version 1. A RON probe that errors on a missing key
    /// skips the file instead.
    #[test]
    fn a_versionless_sight_table_is_planned_as_v0() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-sight-no-version");
        let text = "(\n    unit_m: 1.0,\n    on_foot_m: 1.0,\n    building_m: 1.0,\n)\n";
        std::fs::write(dir.join("scout.sight.ron"), text).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let row = plan
            .iter()
            .find(|p| p.format == "fog-sight")
            .expect("a .sight.ron with no format_version is version 0 and must be planned, not skipped");
        assert_eq!(row.found, 0, "a missing format_version is version 0");
        assert!(row.needs_migration());
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write stamps the versionless sight table");
        let upgraded = std::fs::read_to_string(dir.join("scout.sight.ron")).expect("read back");
        assert!(
            upgraded.contains("format_version: 1"),
            "upgrade must stamp version 1: {upgraded}"
        );
        regia_agent::fog_sight::from_ron_str(&upgraded).expect("the stamped file loads");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn versionless_wfc_tiles_upgrade_once_and_preserve_edge_order() {
        let dir = regia_test_utils::TempDir::new("upgrade-wfc-tiles");
        let path = dir.join("road.wfctiles.ron");
        let legacy = r#"(tiles: [(name: "bend", edge: ["E", "S", "W", "N"])])"#;
        std::fs::write(&path, legacy).expect("write legacy tiles");
        let registry = formats();
        let plan = plan_with(dir.path(), &registry).expect("read project");
        let row = plan.iter().find(|p| p.format == "wfc-tileset").expect("tile set");
        assert_eq!(row.found, 0);
        assert!(row.needs_migration());
        assert_eq!(std::fs::read(&path).expect("dry run"), legacy.as_bytes());
        let args = UpgradeProjectArgs {
            project: dir.path().to_owned(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &registry).expect("upgrade tile set");
        let current = std::fs::read_to_string(&path).expect("read upgraded file");
        let tiles = regia_procgen::WfcTileSetFile::from_ron(&current).expect("read current tile set");
        assert_eq!(tiles.format_version, 1);
        assert_eq!(
            tiles.tiles[0].sockets,
            regia_procgen::WfcSockets::horizontal("E", "S", "W", "N")
        );
        run_with(&args, &registry).expect("recheck tile set");
        assert_eq!(
            std::fs::read(&path).expect("read unchanged file"),
            current.as_bytes()
        );
    }
}

#[cfg(test)]
mod audit_level_dir_tests {
    use super::*;

    /// A vendored engine's `.level.d` (here a broken one) is neither planned nor able to fail the
    /// project's upgrade: engine trees are never scanned (module doc, spec 94 § 4.1).
    #[test]
    fn audit_level_dirs_inside_a_vendored_engine_are_not_scanned() {
        let project = regia_test_utils::unique_temp_dir("upgrade_level_dir_engine_tree");
        let engine = project.join("engine");
        std::fs::create_dir_all(engine.join("crates/regia")).expect("engine");
        std::fs::write(
            engine.join("crates/regia/Cargo.toml"),
            "[package]\nname = \"regia\"\n",
        )
        .expect("cargo");
        std::fs::create_dir_all(engine.join("samples/x/assets/levels/a.level.d")).expect("level dir");
        assert!(distribution::is_engine_tree(&engine));
        assert!(
            plan_level_dirs(&project)
                .expect("the engine tree is skipped")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    /// `regia package` stages real frozen-format content under the project's `build/` tree and
    /// ships the packaged bundle from `dist/<platform>/` (`commands/package.rs`): both are
    /// regenerated by the next package run, so migrating them in place would rewrite shipped
    /// bytes and drop `.bak` files into the bundle.
    /// Neither walker plans them, exactly as `target` is skipped.
    #[test]
    fn regenerable_package_output_trees_are_not_planned() {
        let project = regia_test_utils::unique_temp_dir("upgrade_skip_build_dist");
        let v0 = r#"(base: (prefab: "8b6f2a11-0000-4000-8000-000000000001"))"#;
        std::fs::create_dir_all(project.join("assets")).expect("dirs");
        std::fs::write(project.join("assets/keep.variant.ron"), v0).expect("fixture");
        for tree in ["build", "dist"] {
            let staged = project.join(tree).join("linux/assets");
            std::fs::create_dir_all(&staged).expect("dirs");
            std::fs::write(staged.join("staged.variant.ron"), v0).expect("fixture");

            let level = project.join(tree).join("linux/assets/levels/yard.level.d");
            let mut scene = regia_scene::format::SceneFile::new();
            scene.entities.push(regia_scene::format::SceneEntity {
                guid: regia_core::id::Guid::from_u128(0xab),
                ..Default::default()
            });
            regia_scene::level_dir::write_level_dir(&level, &scene).expect("level dir");
        }
        // The control: the same files in the project's own assets are planned.
        let control_level = project.join("assets/levels/yard.level.d");
        let mut scene = regia_scene::format::SceneFile::new();
        scene.entities.push(regia_scene::format::SceneEntity {
            guid: regia_core::id::Guid::from_u128(0xab),
            ..Default::default()
        });
        regia_scene::level_dir::write_level_dir(&control_level, &scene).expect("level dir");

        let listed: Vec<String> = plan_with(&project, &formats())
            .expect("plan")
            .iter()
            .map(|p| p.path.display().to_string())
            .collect();
        assert_eq!(
            listed,
            ["assets/keep.variant.ron"],
            "the staged (build/) and shipped (dist/) trees are regenerated, never migrated"
        );
        let dirs: Vec<String> = plan_level_dirs(&project)
            .expect("level directories")
            .iter()
            .map(|p| p.path.display().to_string())
            .collect();
        assert_eq!(
            dirs,
            ["assets/levels/yard.level.d"],
            "level directories inside build/ and dist/ are regenerated too"
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    /// A hand-written `.levelvariant.ron` without `format_version` plans as v0 and re-saves at the
    /// current version (ADR-7823); a v1 file (no override `via`) re-saves at v2 (ADR-12507); a newer
    /// one is refused by the migrator.
    #[test]
    fn versionless_and_v1_level_variants_upgrade_to_v2() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-level-variant");
        let v0 = r#"(base: "asset:8b6f2a11-0000-4000-8000-000000000001", removed_entities: ["8b6f2a11-0000-4000-8000-000000000002"])"#;
        std::fs::write(dir.join("night.levelvariant.ron"), v0).expect("fixture");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "level-variant").collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].found, 0);
        assert!(found[0].needs_migration());
        let out = migrate_level_variant(v0.as_bytes(), 0).expect("migrates");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.starts_with("LevelVariant("), "{text}");
        assert!(text.contains("format_version: 2"), "{text}");
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/level-variant/v1.ron");
        let out = String::from_utf8(migrate_level_variant(v1.as_bytes(), 1).expect("v1")).expect("utf8");
        assert!(out.contains("format_version: 2"), "{out}");
        assert!(!out.contains("via"), "an empty via is left out:\n{out}");
        assert!(migrate_level_variant(b"(format_version: 9, base: \"x\")", 9).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod backup_tests {
    use super::*;

    fn project_with_sources(label: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(label);
        for (rel, text) in [
            ("Regia.toml", "[project]\nname = \"G\"\nid = \"com.example.g\"\n"),
            ("assets/maps/main.level.ron", "( entities: [] )"),
            ("src/lib.rs", "// game\n"),
            ("target/debug/game.so", "binary"),
            ("dist/game.pak", "pak"),
            (".git/HEAD", "ref"),
            (".regia/cache/blob", "cache"),
            ("tools/helper/target/CACHEDIR.TAG", "tag"),
            ("tools/helper/src/main.rs", "fn main() {}\n"),
        ] {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, text).expect("file");
        }
        dir
    }

    fn files_under(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read").flatten() {
                if entry.path().is_dir() {
                    stack.push(entry.path());
                } else {
                    out.push(distribution::slash_path(
                        entry.path().strip_prefix(root).expect("inside"),
                    ));
                }
            }
        }
        out.sort();
        out
    }

    fn args(project: &Path, write: bool, backup: Option<PathBuf>) -> UpgradeProjectArgs {
        UpgradeProjectArgs {
            project: project.to_path_buf(),
            write,
            engine: None,
            json: false,
            backup,
        }
    }

    /// P-327: `--backup <dir>` with `--write` copies the project's source files (no target/,
    /// dist/, .git/, `.regia/` subfolders or cache folders) to a dated folder before anything is
    /// migrated.
    #[test]
    fn backup_copies_the_project_sources_before_write() {
        let project = project_with_sources("upgrade_backup_project");
        let backups = regia_test_utils::unique_temp_dir("upgrade_backup_dir");
        run_with(&args(&project, true, Some(backups.clone())), &formats()).expect("upgrade");
        let made: Vec<PathBuf> = std::fs::read_dir(&backups)
            .expect("backups")
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(made.len(), 1, "one dated folder, no staging left: {made:?}");
        let name = made[0]
            .file_name()
            .and_then(|n| n.to_str())
            .expect("name")
            .to_string();
        let project_name = project
            .file_name()
            .and_then(|n| n.to_str())
            .expect("project name");
        assert!(name.starts_with(&format!("{project_name}-backup-")), "{name}");
        assert_eq!(
            files_under(&made[0]),
            [
                "Regia.toml",
                "assets/maps/main.level.ron",
                "src/lib.rs",
                "tools/helper/src/main.rs"
            ]
        );
        // A second run on the same second gets its own folder.
        let report = backup_project(&project, &backups, 0).expect("backup");
        let again = backup_project(&project, &backups, 0).expect("backup again");
        assert_ne!(report.path, again.path);
        assert!(
            again
                .path
                .to_string_lossy()
                .ends_with("-backup-19700101-000000-2"),
            "{}",
            again.path.display()
        );
        assert!(report.skipped.contains(&"target/".to_string()), "{report:?}");
        assert!(
            report.skipped.contains(&"tools/helper/target/".to_string()),
            "{report:?}"
        );
        std::fs::remove_dir_all(&project).ok();
        std::fs::remove_dir_all(&backups).ok();
    }

    /// A dry run copies nothing; a backup folder inside the project is refused before anything is
    /// written.
    #[test]
    fn backup_is_written_only_by_write_and_never_inside_the_project() {
        let project = project_with_sources("upgrade_backup_refuse");
        let backups = regia_test_utils::unique_temp_dir("upgrade_backup_dry");
        run_with(&args(&project, false, Some(backups.clone())), &formats()).expect("dry run");
        assert_eq!(
            std::fs::read_dir(&backups).expect("dir").count(),
            0,
            "a dry run copies nothing"
        );
        let inside = project.join("backups");
        let err = run_with(&args(&project, true, Some(inside.clone())), &formats())
            .expect_err("inside the project");
        assert!(err.to_string().starts_with("backup_inside_project"), "{err}");
        assert_eq!(std::fs::read_dir(&inside).expect("dir").count(), 0);
        std::fs::remove_dir_all(&project).ok();
        std::fs::remove_dir_all(&backups).ok();
    }

    /// Review A2 (ADR-8435): `--write` migrates the project-local editor files in the state
    /// directory (`.regia/editor_layout.ron` v1 -> current), so the backup holds their originals,
    /// byte for byte; the state directory's subfolders (caches, cooked output) stay out.
    #[test]
    fn backup_keeps_the_state_dir_files_write_migrates() {
        let state = regia_core::brand::PROJECT_STATE_DIR;
        let project = project_with_sources("upgrade_backup_state_files");
        let layout_v1 = "(\n    format_version: 1,\n    root: Tabs(tabs: [\"viewport\"], active: 0),\n)\n";
        let layout = project.join(state).join("editor_layout.ron");
        std::fs::write(&layout, layout_v1).expect("layout");
        std::fs::write(project.join(state).join("agent.toml"), "read_only = true\n").expect("agent.toml");
        let backups = regia_test_utils::unique_temp_dir("upgrade_backup_state_dir");
        run_with(&args(&project, true, Some(backups.clone())), &formats()).expect("upgrade");
        let migrated = std::fs::read_to_string(&layout).expect("migrated layout");
        // The current version, not a literal: the panel-instance bump (ADR-8105) moved it to v3 (ADR-8580).
        let current = regia_core::editor_formats::editor_format("editor-layout")
            .expect("registered")
            .version;
        assert!(
            migrated.contains(&format!("format_version: {current}")),
            "{migrated}"
        );
        let made: Vec<PathBuf> = std::fs::read_dir(&backups)
            .expect("backups")
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(made.len(), 1, "{made:?}");
        let kept = std::fs::read_to_string(made[0].join(state).join("editor_layout.ron"))
            .expect("the original layout is in the backup");
        assert_eq!(kept, layout_v1, "the backup holds the pre-migration bytes");
        assert_eq!(
            files_under(&made[0]),
            [
                format!("{state}/agent.toml"),
                format!("{state}/editor_layout.ron"),
                "Regia.toml".to_string(),
                "assets/maps/main.level.ron".to_string(),
                "src/lib.rs".to_string(),
                "tools/helper/src/main.rs".to_string(),
            ],
            "the state directory's files are kept, its cache/ subfolder is not"
        );
        std::fs::remove_dir_all(&project).ok();
        std::fs::remove_dir_all(&backups).ok();
    }

    /// Review A2 (ADR-8435): a project still on the legacy state directory name (`.ferrite/`)
    /// gets its editor files backed up under that name before `--write` migrates them and moves
    /// the directory to the current name; the legacy directory's subfolders stay out.
    #[test]
    fn backup_keeps_the_legacy_state_dir_files_before_the_brand_move() {
        let legacy = regia_core::brand::LEGACY_PROJECT_STATE_DIR;
        let current = regia_core::brand::PROJECT_STATE_DIR;
        let project = regia_test_utils::unique_temp_dir("upgrade_backup_legacy_state");
        let layout_v1 = "(format_version: 1, root: Tabs(tabs: [\"outliner\"], active: 0))\n";
        for (rel, text) in [
            ("Regia.toml", "[project]\nname = \"G\"\nid = \"com.example.g\"\n"),
            (&format!("{legacy}/editor_layout.ron") as &str, layout_v1),
            (&format!("{legacy}/cooked/blob") as &str, "cooked"),
        ] {
            let path = project.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, text).expect("file");
        }
        let backups = regia_test_utils::unique_temp_dir("upgrade_backup_legacy_dir");
        run_with(&args(&project, true, Some(backups.clone())), &formats()).expect("upgrade");
        if legacy != current {
            assert!(project.join(current).join("editor_layout.ron").is_file(), "moved");
        }
        let made: Vec<PathBuf> = std::fs::read_dir(&backups)
            .expect("backups")
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(made.len(), 1, "{made:?}");
        let kept = std::fs::read_to_string(made[0].join(legacy).join("editor_layout.ron"))
            .expect("the legacy layout is in the backup");
        assert_eq!(kept, layout_v1);
        assert!(
            !made[0].join(legacy).join("cooked").exists(),
            "cooked output stays out"
        );
        std::fs::remove_dir_all(&project).ok();
        std::fs::remove_dir_all(&backups).ok();
    }

    /// The flag parses as `--backup DIR`.
    #[test]
    fn the_backup_flag_parses() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: UpgradeProjectArgs,
        }
        let cli =
            <Cli as clap::Parser>::try_parse_from(["regia", "--write", "--backup", "../bk"]).expect("parses");
        assert_eq!(cli.args.backup, Some(PathBuf::from("../bk")));
        assert!(cli.args.write);
        assert_eq!(
            backup_folder_name(Path::new("/nonexistent/My Game"), 86_400 + 3_661),
            "project-backup-19700102-010101",
            "an unreadable project is named `project`"
        );
    }

    #[test]
    fn upgrade_project_writes_inferred_animedit_handles_once() {
        let project = project_with_sources("upgrade-animedit-handles");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let cases = [
            include_str!("../../../regia_agent/tests/fixtures/format-corpus/animedit/v1.ron"),
            include_str!("../../../regia_agent/tests/fixtures/format-corpus/animedit/v2.ron"),
        ];
        let paths = cases
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let path = assets.join(format!("walk-{i}.glb.animedit.ron"));
                std::fs::write(&path, source).expect("old sidecar");
                path
            })
            .collect::<Vec<_>>();
        run_with(&args(&project, false, None), &formats()).expect("dry run");
        for (path, source) in paths.iter().zip(cases) {
            assert_eq!(std::fs::read_to_string(path).expect("original"), source);
        }
        let mut first = Vec::new();
        for pass in 0..2 {
            run_with(&args(&project, true, None), &formats()).expect("upgrade --write");
            for (i, path) in paths.iter().enumerate() {
                let text = std::fs::read_to_string(path).expect("upgraded sidecar");
                let doc: regia_animation::AnimEditDocument = ron::from_str(&text).expect("raw v3 document");
                assert_eq!(doc.format_version, 3);
                let edit = &doc.clips[0].curves[0];
                assert_eq!(edit.handles.len(), 2);
                assert_eq!(
                    edit.handles,
                    regia_animation::curve_tangents::infer_handles(&edit.curve)
                );
                if pass == 0 {
                    first.push(text);
                } else {
                    assert_eq!(text, first[i]);
                }
            }
        }
        std::fs::remove_dir_all(project).expect("remove fixture");
    }

    /// Format batch 2 (ADR-10064, ADR-7724 one-step rule): a `.playlist.ron` v1 plans as needing
    /// the v1 -> v2 step, `--write` rewrites only its version number, a second `--write` changes no
    /// byte, and a file patched to v3 plans as newer (never downgraded).
    #[test]
    fn playlist_ron_v1_upgrades_to_v2_and_write_twice_is_idempotent() {
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/playlist-ron/v1.ron");
        let v2 = v1.replacen("format_version: 1", "format_version: 2", 1);
        let project = project_with_sources("upgrade-playlist-v2");
        let file = project.join("assets/server/rows.playlist.ron");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        std::fs::write(&file, v1).expect("v1 playlist");
        let plan = plan_with(&project, &formats()).expect("plan");
        let found = plan.iter().find(|p| p.format == "playlist-ron").expect("planned");
        assert_eq!(found.found, 1);
        assert!(found.needs_migration(), "v1 takes the v1 -> v2 step");
        for _ in 0..2 {
            run_with(&args(&project, true, None), &formats()).expect("upgrade --write");
            assert_eq!(
                std::fs::read_to_string(&file).expect("playlist"),
                v2,
                "only the version number moves"
            );
        }
        let plan = plan_with(&project, &formats()).expect("plan");
        let found = plan.iter().find(|p| p.format == "playlist-ron").expect("planned");
        assert_eq!(found.found, 2);
        assert!(!found.needs_migration(), "v2 is current");
        std::fs::write(&file, v1.replacen("format_version: 1", "format_version: 3", 1)).expect("v3");
        let plan = plan_with(&project, &formats()).expect("plan");
        let newer = plan.iter().find(|p| p.format == "playlist-ron").expect("planned");
        assert_eq!(newer.found, 3);
        assert!(newer.status().contains("newer"), "{}", newer.status());
        std::fs::remove_dir_all(&project).ok();
    }

    /// Format batch 2 (ADR-8880, ADR-7724 one-step rule): a `match-result` v1 record in a history
    /// folder plans as current, `--write` twice leaves it byte for byte, a record patched to v2 plans
    /// as newer (never downgraded) and other JSON in the folder is not taken for a record.
    #[test]
    fn match_result_records_plan_as_current_and_write_twice_is_idempotent() {
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/match-result/v1.json");
        let project = project_with_sources("upgrade-match-result");
        let day = project.join("server/matches/2026-11-18");
        std::fs::create_dir_all(&day).expect("day folder");
        let record = day.join("6d617463-682d-7265-7375-6c7400000001.json");
        std::fs::write(&record, v1).expect("record");
        std::fs::write(day.join("notes.json"), r#"{"format":"other","version":9}"#).expect("other json");
        let plan = plan_with(&project, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "match-result").collect();
        assert_eq!(
            found.len(),
            1,
            "only the record is a match-result: {:?}",
            found.iter().map(|p| &p.path).collect::<Vec<_>>()
        );
        assert_eq!(found[0].found, 1);
        assert!(!found[0].needs_migration(), "v1 is the current version");
        for _ in 0..2 {
            run_with(&args(&project, true, None), &formats()).expect("upgrade --write");
            assert_eq!(
                std::fs::read_to_string(&record).expect("record"),
                v1,
                "left byte for byte"
            );
        }
        std::fs::write(&record, v1.replacen("\"version\": 1,", "\"version\": 2,", 1)).expect("v2");
        let plan = plan_with(&project, &formats()).expect("plan");
        let newer = plan.iter().find(|p| p.format == "match-result").expect("planned");
        assert_eq!(newer.found, 2);
        assert!(newer.status().contains("newer"), "{}", newer.status());
        assert!(
            regia_framework::match_results::migrate_match_result(v1.as_bytes(), 1).is_err(),
            "no migrator from v1 exists while v1 is current"
        );
        std::fs::remove_dir_all(&project).ok();
    }

    /// ADR-16647: a take record plans as current under one format name, `--write` leaves it byte for
    /// byte, a record patched to v2 plans as newer, and a `.take.json` of another kind is skipped.
    #[test]
    fn take_records_plan_as_current_and_write_leaves_them_alone() {
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/take-record/v1.json");
        let project = project_with_sources("upgrade-take-record");
        let takes = project.join("saved/takes");
        std::fs::create_dir_all(&takes).expect("takes folder");
        let record = takes.join("flight.take.json");
        std::fs::write(&record, v1).expect("record");
        std::fs::write(takes.join("other.take.json"), r#"{"notes":"x"}"#).expect("other json");
        let in_takes = |plan: &[FilePlan]| -> Vec<(String, u32, bool, String)> {
            plan.iter()
                .filter(|p| p.path.to_string_lossy().contains(".take.json"))
                .map(|p| (p.format.to_string(), p.found, p.needs_migration(), p.status()))
                .collect()
        };
        let found = in_takes(&plan_with(&project, &formats()).expect("plan"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (found[0].0.as_str(), found[0].1, found[0].2),
            ("take-record", 1, false)
        );
        run_with(&args(&project, true, None), &formats()).expect("upgrade --write");
        assert_eq!(std::fs::read_to_string(&record).expect("record"), v1);

        let v2 = v1.replacen("\"record_version\": 1,", "\"record_version\": 2,", 1);
        std::fs::write(&record, v2).expect("v2");
        let newer = in_takes(&plan_with(&project, &formats()).expect("plan"));
        assert_eq!(newer[0].1, 2);
        assert!(newer[0].3.contains("newer"), "{newer:?}");
        std::fs::remove_dir_all(&project).ok();
    }

    /// Spec 130 § 4 (ADR-10313): `config/audio_graph.ron` v1 plans as `dsp-graph` and current, `--write`
    /// twice leaves it byte for byte, a copy patched to v2 plans as newer (never rewritten) and a v0
    /// copy has no migrator; `config/audio.ron` stays `audio-buses`.
    #[test]
    fn dsp_graph_v1_plans_as_current_and_newer_files_are_refused() {
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/dsp-graph/v1.ron");
        let project = project_with_sources("upgrade-dsp-graph");
        let file = project.join("config/audio_graph.ron");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("config folder");
        std::fs::write(&file, v1).expect("v1 graph");
        let plan = plan_with(&project, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "dsp-graph").collect();
        assert_eq!(
            found.len(),
            1,
            "{:?}",
            found.iter().map(|p| &p.path).collect::<Vec<_>>()
        );
        assert!(
            found[0].path.ends_with("audio_graph.ron"),
            "{}",
            found[0].path.display()
        );
        assert_eq!(found[0].found, 1);
        assert!(!found[0].needs_migration(), "v1 is the current version");
        for _ in 0..2 {
            run_with(&args(&project, true, None), &formats()).expect("upgrade --write");
            assert_eq!(
                std::fs::read_to_string(&file).expect("graph"),
                v1,
                "left byte for byte"
            );
        }
        std::fs::write(&file, v1.replacen("format_version: 1", "format_version: 2", 1)).expect("v2");
        let plan = plan_with(&project, &formats()).expect("plan");
        let newer = plan.iter().find(|p| p.format == "dsp-graph").expect("planned");
        assert_eq!(newer.found, 2);
        assert!(newer.status().contains("newer"), "{}", newer.status());
        let dsp = formats()
            .into_iter()
            .find(|f| f.name == "dsp-graph")
            .expect("registered");
        let v0 = v1.replacen("format_version: 1", "format_version: 0", 1);
        assert!((dsp.migrate)(v0.as_bytes(), 0).is_err(), "no migrator from v0");
        std::fs::remove_dir_all(&project).ok();
    }

    /// Spec 127 (ADR-10789, ADR-14893): a `.model.ron` v1 file plans as `modeling-document` needing
    /// migration to v2, `--write` migrates it to canonical v2 and a second `--write` leaves it byte
    /// for byte, a copy patched to v3 plans as newer (never rewritten), and the registry's step
    /// refuses any other version (`no migrator from model.ron vN`) and a file that breaks a rule.
    #[test]
    fn modeling_document_v1_plans_as_current_and_other_versions_are_refused() {
        let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/modeling-document/v1.ron");
        let v2 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/modeling-document/v2.ron");
        let project = project_with_sources("upgrade-modeling-document");
        let file = project.join("assets/models/column.model.ron");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("models folder");
        std::fs::write(&file, v1).expect("v1 document");
        let plan = plan_with(&project, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "modeling-document").collect();
        assert_eq!(
            found.len(),
            1,
            "{:?}",
            found.iter().map(|p| &p.path).collect::<Vec<_>>()
        );
        assert!(
            found[0].path.ends_with("column.model.ron"),
            "{}",
            found[0].path.display()
        );
        assert_eq!(found[0].found, 1);
        assert!(found[0].needs_migration(), "v1 migrates to v2");
        run_with(&args(&project, true, None), &formats()).expect("upgrade --write v1 -> v2");
        let upgraded = std::fs::read_to_string(&file).expect("upgraded document");
        assert!(upgraded.contains("format_version: 2"), "{upgraded}");
        run_with(&args(&project, true, None), &formats()).expect("upgrade --write idempotent");
        assert_eq!(
            std::fs::read_to_string(&file).expect("document"),
            upgraded,
            "second write leaves v2 byte for byte"
        );
        std::fs::write(&file, v2.replacen("format_version: 2", "format_version: 3", 1)).expect("v3");
        let plan = plan_with(&project, &formats()).expect("plan");
        let newer = plan
            .iter()
            .find(|p| p.format == "modeling-document")
            .expect("planned");
        assert_eq!(newer.found, 3);
        assert!(newer.status().contains("newer"), "{}", newer.status());
        let row = formats()
            .into_iter()
            .find(|f| f.name == "modeling-document")
            .expect("registered");
        assert_eq!(row.suffixes, &[".model.ron"]);
        let migrated_v1 = (row.migrate)(v1.as_bytes(), 1).expect("v1 migrates to v2");
        assert!(
            std::str::from_utf8(&migrated_v1)
                .expect("utf8")
                .contains("format_version: 2")
        );
        assert_eq!(
            (row.migrate)(v2.as_bytes(), 2).expect("v2 stays byte for byte"),
            v2.as_bytes()
        );
        for from in [0, 3] {
            let err = (row.migrate)(v2.as_bytes(), from).expect_err("no other version");
            assert!(
                err.contains(&format!("no migrator from model.ron v{from}")),
                "{err}"
            );
        }
        let broken = v2.replacen("(3, 4, 7)", "(3, 4, 99)", 1);
        assert_ne!(broken, v2);
        assert!(
            (row.migrate)(broken.as_bytes(), 1).is_err(),
            "an index out of range is refused"
        );
        std::fs::remove_dir_all(&project).ok();
    }
    /// Spec 141 § 11.2 (format batch 4, ADR-10994): `config/foliage.ron` v1 plans as `foliage-config` and
    /// current, `--write` twice leaves it byte for byte, a v2 copy plans as newer and is never rewritten, and the
    /// registry's step refuses other versions and a v1 file that does not load.
    #[test]
    fn upgrade_project_recognizes_foliage_config_v1() {
        // Read at run time: the corpus fixture is blessed by `regia_agent`'s format_corpus test.
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/foliage-config/v1.ron");
        let v1_text =
            std::fs::read_to_string(&fixture).expect("the blessed foliage-config/v1.ron corpus fixture");
        let v1 = v1_text.as_str();
        let project = project_with_sources("upgrade-foliage-config");
        let file = project.join("config/foliage.ron");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("config folder");
        std::fs::write(&file, v1).expect("v1 config");
        let plan = plan_with(&project, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "foliage-config").collect();
        assert_eq!(
            found.len(),
            1,
            "{:?}",
            found.iter().map(|p| &p.path).collect::<Vec<_>>()
        );
        assert_eq!(found[0].found, 1);
        assert!(!found[0].needs_migration(), "v1 is the current version");
        for _ in 0..2 {
            run_with(&args(&project, true, None), &formats()).expect("upgrade --write");
            assert_eq!(
                std::fs::read_to_string(&file).expect("config"),
                v1,
                "left byte for byte"
            );
        }
        std::fs::write(&file, v1.replacen("format_version: 1", "format_version: 2", 1)).expect("v2");
        let plan = plan_with(&project, &formats()).expect("plan");
        let newer = plan
            .iter()
            .find(|p| p.format == "foliage-config")
            .expect("planned");
        assert_eq!(newer.found, 2);
        assert!(newer.status().contains("newer"), "{}", newer.status());
        let row = formats()
            .into_iter()
            .find(|f| f.name == "foliage-config")
            .expect("registered");
        let err = (row.migrate)(v1.as_bytes(), 0).expect_err("v0 refused");
        assert!(err.contains("no migrator from foliage.ron v0"), "{err}");
        let broken = v1.replacen("t1_distance_m:", "t1_distance:", 1);
        assert!(
            (row.migrate)(broken.as_bytes(), 1).is_err(),
            "an unknown field is refused"
        );
        std::fs::remove_dir_all(&project).ok();
    }
}

#[cfg(test)]
mod terrain_index_upgrade_tests {
    use super::*;
    use regia_asset::{AssetId, COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file};
    use regia_terrain::stream::{
        TERRAIN_INDEX_FORMAT_VERSION, TERRAIN_INDEX_TYPE_PATH, TerrainHeightfieldIndex, TerrainIndex,
        load_terrain_index_bytes, terrain_index_file_version,
    };

    fn cooked(payload: &[u8]) -> Vec<u8> {
        let header = CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: regia_core::id::TypePathHash::of(TERRAIN_INDEX_TYPE_PATH),
            asset_id: AssetId::sub_asset(AssetId::NIL, "terrain/index"),
            importer_version: 1,
            dependencies: Vec::new(),
            payload_len: payload.len() as u64,
        };
        encode_cooked_file(&header, payload).expect("encode")
    }

    fn v1_index() -> TerrainIndex {
        TerrainIndex {
            version: 1,
            map_id: AssetId::sub_asset(AssetId::NIL, "map"),
            slots: Vec::new(),
            heightfield: Some(TerrainHeightfieldIndex {
                width: 5,
                height: 5,
                tile_size: 256,
                tiles_x: 1,
                tiles_y: 1,
                bytes: 80,
            }),
            layers: vec!["grass".into()],
            world_size_m: Some(64.0),
            world_origin: Some([1.0, 2.0, 3.0]),
            heights: None,
            holes: None,
            material: None,
            source_mapping: None,
            source_spacing_z_m: None,
            source_valid_mask: None,
        }
    }

    /// ADR-8471: a v1 cooked terrain index plans as `terrain-index` v1 and migrates to v2 with no
    /// mapping, every other value kept; a broken index in the same run stops the run before any
    /// file is written, so both originals stay byte for byte.
    #[test]
    fn write_upgrades_a_v1_terrain_index_and_an_interrupted_run_keeps_the_originals() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-index");
        let good = dir.join("index.fckd");
        let original = cooked(&v1_index().to_postcard().expect("v1 payload"));
        std::fs::write(&good, &original).expect("write v1");
        assert_eq!(terrain_index_file_version(&original).expect("probe"), Some(1));
        // A v1 payload cut short: the probe reads its version, the migrator cannot decode it.
        let broken = dir.join("broken.fckd");
        let cut = cooked(&v1_index().to_postcard().expect("v1 payload")[..6]);
        std::fs::write(&broken, &cut).expect("write broken");

        let plan = plan_with(&dir, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "terrain-index").collect();
        assert_eq!(found.len(), 2, "both indexes are planned");
        assert!(found.iter().all(|p| p.found == 1 && p.needs_migration()));

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        assert!(
            run_with(&args, &formats()).is_err(),
            "the broken index stops the run"
        );
        assert_eq!(std::fs::read(&good).expect("good"), original, "nothing written");
        assert_eq!(std::fs::read(&broken).expect("broken"), cut);
        assert!(!dir.join("index.fckd.bak").exists());

        std::fs::remove_file(&broken).expect("remove broken");
        run_with(&args, &formats()).expect("--write migrates the v1 index");
        let migrated = std::fs::read(&good).expect("migrated");
        assert_eq!(
            terrain_index_file_version(&migrated).expect("probe"),
            Some(TERRAIN_INDEX_FORMAT_VERSION)
        );
        let back = load_terrain_index_bytes(&migrated).expect("v2 loads");
        assert_eq!(
            back,
            TerrainIndex {
                version: TERRAIN_INDEX_FORMAT_VERSION,
                ..v1_index()
            }
        );
        assert_eq!(
            std::fs::read(dir.join("index.fckd.bak")).expect("backup"),
            original
        );
        let again = plan_with(&dir, &formats()).expect("plan");
        assert!(
            again
                .iter()
                .filter(|p| p.format == "terrain-index")
                .all(|p| !p.needs_migration()),
            "the migrated index is current"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-8871: a v0.6.0 (v2) cooked terrain index with a count mapping is planned as v2 and
    /// `--write` makes it v3 with no Z spacing or mask, every other value kept; a second `--write`
    /// leaves the same bytes (idempotent).
    #[test]
    fn write_upgrades_a_v2_terrain_index_to_v3_and_twice_gives_the_same_bytes() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-terrain-index-v2");
        let path = dir.join("index.fckd");
        let v2 = TerrainIndex {
            version: 2,
            source_mapping: Some(regia_terrain::source::CountMapping {
                cols: 5,
                rows: 5,
                meters_per_count: 0.02,
                zero_counts: 500,
                cell_m: 4.0,
                sample0_m: [-8.0, -8.0],
            }),
            ..v1_index()
        };
        let original = cooked(&v2.to_postcard().expect("v2 payload"));
        std::fs::write(&path, &original).expect("write v2");
        assert_eq!(terrain_index_file_version(&original).expect("probe"), Some(2));
        let plan = plan_with(&dir, &formats()).expect("plan");
        let found: Vec<&FilePlan> = plan.iter().filter(|p| p.format == "terrain-index").collect();
        assert_eq!(found.len(), 1);
        assert!(found[0].found == 2 && found[0].needs_migration());

        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write migrates the v2 index");
        let once = std::fs::read(&path).expect("migrated");
        assert_eq!(terrain_index_file_version(&once).expect("probe"), Some(3));
        let back = load_terrain_index_bytes(&once).expect("v3 loads");
        assert_eq!(
            back,
            TerrainIndex {
                version: TERRAIN_INDEX_FORMAT_VERSION,
                ..v2
            }
        );
        run_with(&args, &formats()).expect("a second --write");
        assert_eq!(std::fs::read(&path).expect("twice"), once, "idempotent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-10408, ADR-16872: v1 and v2 meshlayers files and a v1 passages file are rewritten to v3. A v3
    /// file is left byte for byte.
    #[test]
    fn upgrade_project_rewrites_terrain_mesh_layers_v1_and_v2_and_leaves_v3() {
        let v1 = b"(version: 1, layers: [])\n";
        let v2 = b"(version: 2, layers: [])\n";
        let v3 = migrate_terrain_mesh_layers(v1, 1).expect("v1 migrates");
        let text = std::str::from_utf8(&v3).expect("utf-8");
        assert!(text.contains("version: 3"), "{text}");
        assert!(!text.contains("version: 1"), "{text}");
        assert_eq!(migrate_terrain_mesh_layers(v2, 2).expect("v2 migrates"), v3);
        let again = migrate_terrain_mesh_layers(&v3, 3).expect("v3 stays");
        assert_eq!(again, v3);

        let layout = b"(version: 1, layout: (map_id: \"demo\", version: 2, sample_step_m: 2.0, passages: [(id: \"core\", kind: tube, width_m: 9.0, ceiling_m: 10.0, points: [(-40.0, -20.0, 0.0), (40.0, -20.0, 0.0)])], openings: [], junctions: []))\n";
        let passages = migrate_terrain_mesh_layers(layout, 1).expect("passages v1");
        let passages_text = std::str::from_utf8(&passages).expect("utf-8");
        assert!(passages_text.contains("(version: 3,"), "{passages_text}");
        assert!(
            passages_text.contains("version: 2,\n") || passages_text.contains("version: 2,"),
            "the layout version stays 2: {passages_text}"
        );
        let doc = regia_world_geom::passages::PassagesDocument::from_ron(passages_text).expect("loads");
        assert_eq!(doc.layout.version, 2);

        let dir = regia_test_utils::unique_temp_dir("upgrade-mesh-layers-v3");
        let old = dir.join("map.meshlayers.ron");
        let second = dir.join("cave.meshlayers.ron");
        let current = dir.join("shell.meshlayers.ron");
        let passages_path = dir.join("map.passages.ron");
        std::fs::write(&old, v1).expect("write v1");
        std::fs::write(&second, v2).expect("write v2");
        std::fs::write(&current, &v3).expect("write v3");
        std::fs::write(&passages_path, layout).expect("write passages");
        let plan = plan_with(&dir, &formats()).expect("plan");
        let rows: Vec<&FilePlan> = plan
            .iter()
            .filter(|p| p.format == "terrain-mesh-layers")
            .collect();
        let listed: Vec<String> = rows
            .iter()
            .map(|row| format!("{} found {}", row.path.display(), row.found))
            .collect();
        assert_eq!(rows.len(), 4, "{listed:?}");
        assert!(
            rows.iter()
                .any(|p| p.path.ends_with("map.meshlayers.ron") && p.found == 1 && p.needs_migration())
        );
        assert!(
            rows.iter()
                .any(|p| p.path.ends_with("cave.meshlayers.ron") && p.found == 2 && p.needs_migration())
        );
        assert!(
            rows.iter()
                .any(|p| p.path.ends_with("shell.meshlayers.ron") && p.found == 3 && !p.needs_migration())
        );
        assert!(
            rows.iter()
                .any(|p| p.path.ends_with("map.passages.ron") && p.found == 1 && p.needs_migration())
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("--write");
        let written = std::fs::read(&old).expect("rewritten");
        assert!(
            std::str::from_utf8(&written)
                .expect("utf-8")
                .contains("version: 3")
        );
        assert_eq!(std::fs::read(&second).expect("v2 rewritten"), v3);
        assert_eq!(std::fs::read(&current).expect("v3 untouched"), v3);
        let passages_written = std::fs::read_to_string(&passages_path).expect("passages");
        assert!(passages_written.contains("(version: 3,"));
        let loaded =
            regia_world_geom::passages::PassagesDocument::from_ron(&passages_written).expect("passages");
        assert_eq!(loaded.layout.version, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Scene files are format 16 (ADR-12507): v15 (ADR-10404, the saved grid origin, terrain
    /// depth and `band_bounds_final_exposure`) plus one step for the saved Outliner folders and
    /// creation ordinals, the light layer mask, the water body and the fog volume.
    #[test]
    fn upgrade_project_knows_scene_v16() {
        let formats = formats();
        let scene = formats
            .iter()
            .find(|f| f.name == "scene-level")
            .expect("scene-level");
        assert_eq!(scene.suffixes, &[".level.ron"]);
        assert_eq!(scene.current, 16, "scene format v16");
        let prefab = formats
            .iter()
            .find(|f| f.name == "scene-prefab")
            .expect("scene-prefab");
        assert_eq!(prefab.current, 16, "prefabs share the scene format");
    }

    /// KI-WD-010: `kit.json` is a frozen format at version 2 (the grid field). A file with no
    /// `format_version` is the v0.7.0 manifest (implicit 1) and migrates.
    #[test]
    fn upgrade_project_knows_kit_manifest() {
        let formats = formats();
        let kit = formats
            .iter()
            .find(|f| f.name == "kit-manifest")
            .expect("kit-manifest row");
        assert_eq!(kit.suffixes, &["/kit.json"]);
        assert_eq!(kit.current, 2);
    }

    /// KI-WD-014: `<name>.overview.json` is a frozen format at the descriptor version the writer
    /// already stamps (2), not a new version 1.
    #[test]
    fn upgrade_project_knows_terrain_overview() {
        let formats = formats();
        let overview = formats
            .iter()
            .find(|f| f.name == "terrain-overview")
            .expect("terrain-overview row");
        assert_eq!(overview.suffixes, &[".overview.json"]);
        assert_eq!(overview.current, 2);
    }

    /// ADR-10868 and the format reference promise that upgrade-project checks current demo sets.
    #[test]
    fn upgrade_project_checks_current_netdemo_set_through_the_command() {
        let project = regia_test_utils::unique_temp_dir("review-netdemoset-current");
        let demos = project.join("demos");
        std::fs::create_dir_all(&demos).expect("demos directory");
        let path = demos.join("invalid.netdemoset.ron");
        let invalid = "(format_version: 1, segments: [])";
        std::fs::write(&path, invalid).expect("invalid set fixture");
        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let result = run_with(&args, &formats());
        let after = std::fs::read_to_string(&path).expect("set after command");
        std::fs::remove_dir_all(&project).expect("remove fixture");
        assert_eq!(after, invalid, "validation must leave the file unchanged");
        let error =
            result.expect_err("upgrade-project must check a current set, whose segment list is empty");
        assert!(error.to_string().contains("netdemo_set_invalid"), "{error}");
    }

    /// Required checks run in both modes, including versions that never enter migration dispatch.
    #[test]
    fn upgrade_project_netdemo_set_validation_precedes_all_project_changes() {
        let valid = regia_net::recorder::demo_set::fixture_netdemo_set();
        let cases = [
            (
                "(format_version: 1, segments: [])".to_string(),
                "netdemo_set_invalid",
            ),
            (
                valid.replacen("level:", "unknown: 0, level:", 1),
                "netdemo_set_parse",
            ),
            (
                "(format_version: 0, segments: [])".to_string(),
                "no migrator from netdemoset.ron v0",
            ),
            (
                "(format_version: 2, future: true)".to_string(),
                "no migrator from netdemoset.ron v2",
            ),
            (
                "(segments: [])".to_string(),
                "file has no `version` or `format_version` field",
            ),
        ];
        for write in [false, true] {
            for (text, diagnostic) in &cases {
                let project = regia_test_utils::unique_temp_dir("netdemoset-command-checks");
                std::fs::create_dir_all(&project).expect("project");
                let set_path = project.join("match.netdemoset.ron");
                std::fs::write(&set_path, text).expect("set fixture");
                // An unrelated older file would migrate if validation did not stop the run.
                let old_path = project.join("other.testformat.ron");
                let old = b"(format_version: 0)";
                std::fs::write(&old_path, old).expect("older fixture");
                let mut registry = formats();
                registry.push(Format {
                    name: "testformat",
                    suffixes: &[".testformat.ron"],
                    current: 1,
                    source: VersionSource::Ron,
                    migrate: |_, _| Ok(b"(format_version: 1)".to_vec()),
                });
                let result = run_with(
                    &UpgradeProjectArgs {
                        project: project.clone(),
                        write,
                        engine: None,
                        json: false,
                        backup: None,
                    },
                    &registry,
                );
                let set_after = std::fs::read(&set_path).expect("set after command");
                let old_after = std::fs::read(&old_path).expect("older file after command");
                let entries = std::fs::read_dir(&project).expect("project entries").count();
                std::fs::remove_dir_all(&project).expect("cleanup");
                assert_eq!(set_after, text.as_bytes());
                assert_eq!(old_after, old);
                assert_eq!(entries, 2, "no backups or staging files should appear");
                let error = result.expect_err("must validate before changing any file");
                assert!(error.to_string().contains(diagnostic), "write={write}: {error}");
            }
        }
    }

    #[test]
    fn upgrade_project_preserves_valid_current_netdemo_sets_in_both_modes() {
        // Noncanonical whitespace and comments must survive the required check unchanged.
        let valid = format!(
            "// session manifest\n{}\n",
            regia_net::recorder::demo_set::fixture_netdemo_set()
        );
        for write in [false, true] {
            let project = regia_test_utils::unique_temp_dir("netdemoset-command-valid");
            std::fs::create_dir_all(&project).expect("project");
            let path = project.join("match.netdemoset.ron");
            std::fs::write(&path, &valid).expect("set fixture");
            let result = run_with(
                &UpgradeProjectArgs {
                    project: project.clone(),
                    write,
                    engine: None,
                    json: true,
                    backup: None,
                },
                &formats(),
            );
            let after = std::fs::read(&path).expect("set after command");
            let entries = std::fs::read_dir(&project).expect("project entries").count();
            std::fs::remove_dir_all(&project).expect("cleanup");
            result.expect("valid current set");
            assert_eq!(after, valid.as_bytes());
            assert_eq!(entries, 1, "validation alone needs no backup");
        }
    }

    /// Spec 141 § 11.2 (format batch 4, ADR-10974): `.plantdyn.ron` and `.plantdyn.bin` v1 are
    /// recognized, listed up to date and left byte for byte by `--write`; a v1 file that does not
    /// load and any other version are refused.
    #[test]
    fn upgrade_project_recognizes_plantdyn_v1() {
        let formats = formats();
        let ron_row = formats
            .iter()
            .find(|f| f.name == "plantdyn-ron")
            .expect("plantdyn-ron row");
        let bin_row = formats
            .iter()
            .find(|f| f.name == "plantdyn-bin")
            .expect("plantdyn-bin row");
        assert_eq!(ron_row.suffixes, &[".plantdyn.ron"]);
        assert_eq!(bin_row.suffixes, &[".plantdyn.bin"]);
        assert_eq!((ron_row.current, bin_row.current), (1, 1));

        let ron: &[u8] =
            include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/plantdyn-ron/v1.ron");
        let bin: &[u8] =
            include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin");
        assert_eq!(read_ron_version(ron).expect("v1"), 1);
        assert_eq!(
            (ron_row.migrate)(ron, 1).expect("v1 checks"),
            ron,
            "left byte for byte"
        );
        assert_eq!(
            (bin_row.migrate)(bin, 1).expect("v1 checks"),
            bin,
            "left byte for byte"
        );
        let text = std::str::from_utf8(ron).expect("utf-8");
        let v2 = text.replacen("format_version: 1", "format_version: 2", 1);
        let err = (ron_row.migrate)(v2.as_bytes(), 2).expect_err("v2 refused");
        assert!(err.contains("no migrator from plantdyn.ron v2"), "{err}");
        let err = (bin_row.migrate)(bin, 0).expect_err("v0 refused");
        assert!(err.contains("no migrator from plantdyn.bin v0"), "{err}");
        let broken = text.replacen("preset:", "presett:", 1);
        assert!(
            (ron_row.migrate)(broken.as_bytes(), 1).is_err(),
            "an unknown field is refused"
        );
        assert!(
            (bin_row.migrate)(&bin[..bin.len() - 1], 1).is_err(),
            "a truncated file is refused"
        );

        let dir = regia_test_utils::unique_temp_dir("upgrade-plantdyn");
        let plants = dir.join("plants");
        std::fs::create_dir_all(&plants).expect("plants dir");
        std::fs::write(plants.join("reed.plantdyn.ron"), ron).expect("ron file");
        std::fs::write(plants.join("reed.plantdyn.bin"), bin).expect("bin file");
        let plan = plan_with(&dir, &formats).expect("plan");
        let mut rows: Vec<(String, String, u32)> = plan
            .iter()
            .filter(|p| p.format.starts_with("plantdyn"))
            .map(|p| {
                (
                    p.format.to_string(),
                    p.path.to_string_lossy().replace('\\', "/"),
                    p.found,
                )
            })
            .collect();
        rows.sort();
        assert_eq!(
            rows,
            [
                (
                    "plantdyn-bin".to_string(),
                    "plants/reed.plantdyn.bin".to_string(),
                    1
                ),
                (
                    "plantdyn-ron".to_string(),
                    "plants/reed.plantdyn.ron".to_string(),
                    1
                ),
            ]
        );
        assert!(
            plan.iter()
                .filter(|p| p.format.starts_with("plantdyn"))
                .all(|p| p.status() == "up to date")
        );
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats).expect("--write with current plant files");
        assert_eq!(std::fs::read(plants.join("reed.plantdyn.ron")).expect("ron"), ron);
        assert_eq!(std::fs::read(plants.join("reed.plantdyn.bin")).expect("bin"), bin);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// An editor upgrade inspection. No files are changed by inspection.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ProjectUpgradePlan {
    /// Whether the project names an older engine and needs a confirmed upgrade: an older line in
    /// `Regia.toml`, or git dependencies on an older release that move to the one this program was
    /// released with (ADR-17811). Older content formats alone do not set it (ADR-12206).
    pub required: bool,
    /// Number of source documents (files or level directories) needing migration.
    pub files: usize,
    /// The engine sources the dependency lines name now (`git:<url>#<tag>`); empty when the lines
    /// do not change.
    pub engine_from: Vec<String>,
    /// The engine source the dependency lines move to; `None` when they do not change.
    pub engine_to: Option<String>,
    /// The manifests, build scripts and settings the upgrade writes, relative to the project and
    /// sorted. An entry it renames is `old -> new`. Content is only counted, in `files`.
    pub project_files: Vec<String>,
    /// The release notes between the project's engine and this one, relative to the engine's
    /// repository. A release line is a pattern (`docs/releases/v0.9.*.md`).
    pub release_notes: Vec<String>,
    /// What the upgrade leaves for the developer, one sentence each.
    pub warnings: Vec<String>,
}

/// A finished editor upgrade.
#[derive(Debug, Clone, Default)]
pub struct ProjectUpgradeResult {
    /// The source archive beside the project; `None` when the backup was turned off.
    pub archive: Option<PathBuf>,
    /// What the inspection before the upgrade found; the upgrade did just that.
    pub plan: ProjectUpgradePlan,
}

/// Inspects a project using the CLI's engine policy and complete migrator registry.
///
/// # Errors
/// Refuses invalid/newer engine requirements and unreadable recognized source files. A project
/// that needs an upgrade is also refused (`engine_pin_unmovable`, `engine_dep_layout`) when its
/// engine dependencies cannot move with the content; the message says what to run.
pub fn inspect_project(project: &Path) -> anyhow::Result<ProjectUpgradePlan> {
    inspect_at(project, engine_version::SNAPSHOT_TAG, false)
}

/// [`inspect_project`] for a program released with the tag `running`. With `upgrading`, engine
/// lines that cannot move refuse also when nothing else asks for an upgrade.
fn inspect_at(project: &Path, running: Option<&str>, upgrading: bool) -> anyhow::Result<ProjectUpgradePlan> {
    // Validate the manifest before walking any source files, including for direct library
    // and confirmed agent calls that did not come through the project browser.
    let requirement = distribution::read_requirement(project)
        .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))?;
    let args = UpgradeProjectArgs {
        project: project.to_path_buf(),
        write: false,
        engine: None,
        json: false,
        backup: None,
    };
    let engine = engine_plan(&args, running);
    // Only an upgrade needs the engine lines to move: a project on this engine line opens with
    // whatever it pins.
    let of_pin = |p: &&Problem| matches!(p.code, PIN_UNMOVABLE_CODE | "engine_dep_layout");
    let mut errors = engine.problems.iter().filter(|p| p.severity == Severity::Error);
    if let Some(problem) = errors.clone().find(|p| !of_pin(p)) {
        anyhow::bail!("{}: {}", problem.code, problem.message);
    }
    let mut files = plan_with(project, &formats())?;
    plan_embedded(project, &mut files);
    let dirs = plan_level_dirs(project)?;
    plan_embedded_dirs(project, &dirs, &mut files);
    if files.iter().any(|f| f.found > f.current)
        || dirs.iter().any(|d| {
            d.dir_version > regia_scene::level_dir::LEVEL_DIR_FORMAT_VERSION
                || d.scene_newest > regia_scene::format::SCENE_FORMAT_VERSION
        })
    {
        anyhow::bail!("format_newer: project has content newer than this engine");
    }
    let count = files
        .iter()
        .filter(|f| f.needs_migration())
        .map(|f| &f.path)
        .chain(dirs.iter().filter(|d| d.needs_migration()).map(|d| &d.path))
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    // Only an older engine asks for confirmation (ADR-11497, ADR-17811). A missing pin is compatible
    // with older unpinned projects, and older content formats alone keep opening as before:
    // their loaders migrate in memory and a save writes the current version (ADR-12206).
    let old_engine = requirement.as_ref().is_some_and(|r| {
        matches!(
            engine_version::assess(Some(r), engine_version::CURRENT),
            engine_version::Compatibility::UpgradeNeeded { .. }
        )
    });
    let mut plan = ProjectUpgradePlan {
        required: old_engine || !engine.edits.is_empty(),
        files: count,
        ..ProjectUpgradePlan::default()
    };
    if !plan.required && !upgrading {
        return Ok(plan);
    }
    if let Some(problem) = errors.find(of_pin) {
        anyhow::bail!("{}: {}", problem.code, problem.message);
    }
    describe_upgrade(&args, &engine, &mut plan)?;
    Ok(plan)
}

/// Fills in what the confirmation names beside the content: the engine lines, the project files
/// `--write` touches, the release notes and the warnings.
fn describe_upgrade(
    args: &UpgradeProjectArgs,
    engine: &EnginePlan,
    plan: &mut ProjectUpgradePlan,
) -> anyhow::Result<()> {
    let project = &args.project;
    let texts = |value: &Value| -> Vec<String> {
        let values = value.as_array().into_iter().flatten();
        values.filter_map(Value::as_str).map(str::to_owned).collect()
    };
    if !engine.edits.is_empty() {
        plan.engine_from = texts(&engine.pin["sources"]);
        plan.engine_to = engine.source.as_ref().map(ToString::to_string);
    }
    let settings = plan_root_settings(args, engine);
    let mut files: std::collections::BTreeSet<String> =
        engine.edits.iter().map(|edit| edit.file.clone()).collect();
    files.extend(engine.locks.iter().map(|(file, _)| file.clone()));
    if matches!(&settings.patch, Some(Ok(distribution::PatchAddition::Add { .. }))) {
        files.insert("Cargo.toml".to_owned());
    }
    if settings
        .config
        .as_ref()
        .is_some_and(|config| config.text.is_some())
    {
        files.insert(distribution::root_config::CARGO_CONFIG.to_owned());
    }
    for script in plan_build_scripts(project) {
        files.extend(script.writes(project));
    }
    let moves = brand_moves(project, &brand_names());
    let name = |path: &Path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    files.extend(
        moves
            .iter()
            .map(|(from, to)| format!("{} -> {}", name(from), name(to))),
    );
    if gitignore_addition(project, &moves).is_some() {
        files.insert(".gitignore".to_owned());
    }
    if let Some(manifest) = regia_core::brand::project_manifest(project)
        && (engine.stamp.is_some() || seat_gameplay_defaults(&std::fs::read_to_string(manifest)?)?.is_some())
    {
        files.insert(regia_core::brand::MANIFEST_FILE.to_owned());
    }
    plan.project_files = files.into_iter().collect();
    plan.release_notes = texts(&engine.project["release_notes"]);
    let warnings = engine.problems.iter().filter(|p| p.severity == Severity::Warning);
    plan.warnings = warnings.map(|p| p.message.clone()).collect();
    plan.warnings
        .extend(root_settings_problems(&settings).into_iter().map(|p| p.message));
    Ok(())
}

/// Backs up source files as a tar archive, then applies the CLI migrators.
///
/// Backup lives beside the project and is published without replacing an existing archive.
/// A failed migration leaves the archive available for manual recovery.
///
/// # Errors
/// Inspection, backup or migration failed. Backup failure prevents every migration write.
pub fn upgrade_for_editor(project: &Path, backup: bool) -> anyhow::Result<ProjectUpgradeResult> {
    upgrade_at(project, backup, engine_version::SNAPSHOT_TAG)
}

/// [`upgrade_for_editor`] for a program released with the tag `running`.
fn upgrade_at(project: &Path, backup: bool, running: Option<&str>) -> anyhow::Result<ProjectUpgradeResult> {
    let _span = tracing::info_span!("upgrade_for_editor").entered();
    let plan = inspect_at(project, running, true)?;
    let root = project.canonicalize()?;
    let write_lock = UpgradeWriteLock::try_acquire(&root).map_err(|err| match err {
        UpgradeLockError::InProgress => anyhow::anyhow!(
            "project_upgrade_failed: upgrade-project refused (nothing written): {UPGRADE_IN_PROGRESS_CODE}; backup archive: skipped"
        ),
        UpgradeLockError::Io(io) => {
            anyhow::anyhow!("project_upgrade_failed: cannot lock {}: {io}", root.display())
        }
    })?;
    let archive = if backup {
        Some(archive_project_sources(&root)?)
    } else {
        None
    };
    let result = run_with_lock(
        &UpgradeProjectArgs {
            project: root,
            write: true,
            engine: None,
            json: false,
            backup: None,
        },
        &formats(),
        Some(&write_lock),
        running,
    );
    if let Err(err) = result {
        anyhow::bail!(
            "project_upgrade_failed: {err}; backup archive: {}",
            archive
                .as_ref()
                .map_or_else(|| "disabled".to_string(), |path| path.display().to_string())
        );
    }
    if let Some(path) = &archive {
        tracing::info!(target: "regia_project_upgrade", archive = %path.display(), "project source backup saved");
    }
    Ok(ProjectUpgradeResult { archive, plan })
}

fn archive_project_sources(project: &Path) -> anyhow::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = project
        .parent()
        .ok_or_else(|| anyhow::anyhow!("backup_failed: project has no parent"))?;
    let staging = parent.join(format!(
        ".regia-upgrade-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&staging).map_err(|err| anyhow::anyhow!("backup_failed: {err}"))?;
    let result = (|| -> anyhow::Result<PathBuf> {
        let walker = walkdir::WalkDir::new(project)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || (!is_stage_dir(entry)
                        && (!entry.file_type().is_dir()
                            || entry
                                .path()
                                .strip_prefix(project)
                                .is_ok_and(|rel| !backup_skips(entry.path(), rel))))
            });
        let mut paths = Vec::new();
        for entry in walker {
            let entry = entry?;
            if entry.file_type().is_dir() || entry.file_type().is_symlink() {
                continue;
            }
            if entry.depth() == 1 && entry.file_name() == UPGRADE_LOCK_FILE {
                continue;
            }
            if !entry.file_type().is_file() {
                anyhow::bail!(
                    "backup_failed: {} is not a regular source file",
                    entry.path().display()
                );
            }
            let rel = entry.path().strip_prefix(project)?;
            let components = rel
                .components()
                .map(|part| {
                    part.as_os_str()
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("backup_failed: source path is not UTF-8"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            paths.push(components.join("/"));
        }
        let temporary = staging.join("backup.tar");
        regia_release_chunks::write_source_archive(project, &paths, &temporary)?;
        let base = backup_folder_name(project, unix_now());
        publish_archive(&temporary, parent, &base, publish_no_replace)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result.map_err(|err| anyhow::anyhow!("backup_failed: {err}"))
}

/// The platform's atomic no-replace publish of a finished file: a move that refuses an
/// existing name (ADR-8504).
#[cfg(windows)]
fn publish_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    regia::platform::rename_no_replace(from, to)
}

/// The platform's atomic no-replace publish of a finished file: a hard link, which refuses an
/// existing name.
#[cfg(not(windows))]
fn publish_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)
}

/// Publishes the finished `temporary` archive as the first free `<base>.tar`, `<base>-2.tar`, …
/// in `parent`, never replacing an existing file. `link` is the atomic no-replace publish step.
/// A filesystem without it (FAT, exFAT, some SMB and VM shares refuse hard links) gets the name
/// reserved with an exclusive create instead, and the archive moved over that reservation.
fn publish_archive(
    temporary: &Path,
    parent: &Path,
    base: &str,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> anyhow::Result<PathBuf> {
    let mut reserve = false;
    let mut n = 1;
    while n <= 1000 {
        let path = parent.join(if n == 1 {
            format!("{base}.tar")
        } else {
            format!("{base}-{n}.tar")
        });
        let published = if reserve {
            reserve_and_move(temporary, &path)
        } else {
            link(temporary, &path)
        };
        match published {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(err) if !reserve => {
                tracing::debug!(target: "regia_project_upgrade", %err, "no-replace publish unsupported here; reserving the archive name");
                // Retry the same name the portable way.
                reserve = true;
            }
            Err(err) => return Err(err.into()),
        }
    }
    anyhow::bail!("backup_failed: archive names are taken")
}

/// Takes `to` with an exclusive create (which every filesystem offers), then moves `from` over
/// that empty reservation in the same directory. A reader sees an empty file or the whole archive.
fn reserve_and_move(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

#[cfg(test)]
mod archive_publish_tests {
    use super::publish_archive;
    use std::io::ErrorKind;

    /// FAT, exFAT and some SMB or VM shares refuse hard links (`EPERM`, `EOPNOTSUPP`); the
    /// archive must still be published beside the project without replacing an older one.
    #[test]
    fn publish_works_on_a_filesystem_without_hard_links() {
        for refusal in [ErrorKind::Unsupported, ErrorKind::PermissionDenied] {
            let dir = regia_test_utils::unique_temp_dir("upgrade-archive-no-links");
            let staging = dir.join("staging");
            std::fs::create_dir_all(&staging).expect("staging");
            let temporary = staging.join("backup.tar");
            std::fs::write(&temporary, b"new archive").expect("temporary");
            std::fs::write(dir.join("game-backup.tar"), b"older archive").expect("older");
            let published = publish_archive(&temporary, &dir, "game-backup", |_, _| {
                Err(std::io::Error::new(refusal, "no hard links on this filesystem"))
            })
            .unwrap_or_else(|err| panic!("{refusal:?}: publish refused: {err}"));
            assert_eq!(published, dir.join("game-backup-2.tar"), "{refusal:?}");
            assert_eq!(std::fs::read(&published).expect("published"), b"new archive");
            assert_eq!(
                std::fs::read(dir.join("game-backup.tar")).expect("older"),
                b"older archive",
                "an existing archive is never replaced"
            );
            std::fs::remove_dir_all(dir).expect("cleanup");
        }
    }

    /// A link that refuses only because the name is taken moves on to the next name.
    #[test]
    fn publish_skips_taken_names() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-archive-taken");
        let temporary = dir.join("backup.tmp");
        std::fs::write(&temporary, b"new").expect("temporary");
        std::fs::write(dir.join("p.tar"), b"one").expect("one");
        std::fs::write(dir.join("p-2.tar"), b"two").expect("two");
        let published = publish_archive(&temporary, &dir, "p", super::publish_no_replace).expect("publish");
        assert_eq!(published, dir.join("p-3.tar"));
        assert_eq!(std::fs::read(dir.join("p.tar")).expect("one"), b"one");
        assert_eq!(std::fs::read(dir.join("p-2.tar")).expect("two"), b"two");
        assert_eq!(std::fs::read(&published).expect("new"), b"new");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[cfg(test)]
mod inspect_tests {
    use super::{inspect_project, seat_gameplay_defaults};

    /// A project with an older `.cue.ron` (v2) and the given manifest.
    fn project(tag: &str, manifest: &str) -> std::path::PathBuf {
        let dir = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(dir.join("assets")).expect("assets");
        std::fs::write(dir.join("Regia.toml"), manifest).expect("manifest");
        std::fs::write(
            dir.join("assets/intro.cue.ron"),
            "(version: 2, name: \"intro\", sounds: [])",
        )
        .expect("old cue");
        dir
    }

    /// ADR-12206: older content formats alone do not ask for a confirmation. The editor opened
    /// such projects before P-327 (their loaders migrate in memory), and the headless editor,
    /// which has no dialog, must keep opening them.
    #[test]
    fn older_content_without_an_older_engine_pin_opens_without_confirmation() {
        let dir = project("inspect-old-content", "[project]\nname = \"Unpinned\"\n");
        let plan = inspect_project(&dir).expect("inspect");
        assert!(!plan.required, "{plan:?}");
        assert_eq!(plan.files, 1, "the older document is still counted");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn creation_defaults_are_added_without_rewriting_the_manifest() {
        let text = "# My game\n[project]\nname = \"G\" # shown in the menu\n\n[steam]\nenabled = true\n";
        let added = seat_gameplay_defaults(text).expect("toml").expect("two keys");
        assert_eq!(
            added,
            "# My game\n[project]\nname = \"G\" # shown in the menu\ngameplay = \"rust\"\n\n[steam]\n\
             enabled = true\n\n[agent]\nseat = \"assist\"\n"
        );
        assert_eq!(seat_gameplay_defaults(&added).expect("toml"), None);

        let chosen = "[agent]\r\nseat = \"off\"\r\n[project]\r\nname = \"G\"\r\n";
        assert_eq!(
            seat_gameplay_defaults(chosen).expect("toml").as_deref(),
            Some("[agent]\r\nseat = \"off\"\r\n[project]\r\nname = \"G\"\r\ngameplay = \"rust\"\r\n")
        );

        // No line can be added to an inline table, so only the other default is written.
        let inline = "project = { name = \"G\" }\n";
        assert_eq!(
            seat_gameplay_defaults(inline).expect("toml").as_deref(),
            Some("project = { name = \"G\" }\n\n[agent]\nseat = \"assist\"\n")
        );
        assert!(seat_gameplay_defaults("agent = 1\n").is_err());
    }

    /// An older engine line still asks for a confirmation (ADR-11497).
    #[test]
    fn an_older_engine_pin_asks_for_confirmation() {
        let dir = project(
            "inspect-old-engine",
            "[project]\nname = \"Pinned\"\nengine = \"0.6\"\n",
        );
        let plan = inspect_project(&dir).expect("inspect");
        assert!(plan.required, "{plan:?}");
        assert_eq!(plan.files, 1);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[cfg(test)]
mod georeference_upgrade_tests {
    use super::*;

    #[test]
    fn upgrade_project_keeps_a_terrain_anchor_through_the_released_v3_step() {
        let root = regia_test_utils::TempDir::new("upgrade_georeference");
        let path = root.join("dem.terrain.layers.ron.meta");
        let bytes = b"(format_version:2,id:\"67e55044-10b1-426f-9247-bb680e5fe0c8\",importer:\"terrain\",settings:\"(georeference:(latitude_deg:45.0,longitude_deg:-73.0,altitude_m:20.0),keep:true)\")";
        std::fs::write(&path, bytes).expect("old sidecar");
        let args = UpgradeProjectArgs {
            project: root.to_path_buf(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("upgrade");
        let upgraded = std::fs::read(&path).expect("read");
        let meta = regia_asset::MetaSidecar::from_ron(&upgraded).expect("v5");
        assert_eq!(meta.format_version, 5);
        let anchor = regia_asset::terrain_georeference(meta.settings.as_deref())
            .expect("settings")
            .expect("anchor kept");
        assert_eq!(anchor.latitude_deg, 45.0);
        assert_eq!(anchor.longitude_deg, -73.0);
        assert_eq!(anchor.altitude_m, 20.0);
        assert!(meta.settings.as_deref().expect("settings").contains("keep"));
        run_with(&args, &formats()).expect("idempotent upgrade");
        assert_eq!(std::fs::read(&path).expect("read again"), upgraded);
    }
}

/// Levels whose layers are in files of their own upgrade as one level.
#[cfg(test)]
mod split_level_tests {
    use super::*;
    use regia_scene::format::SCENE_FORMAT_VERSION;

    const PARENT: &str = "3f7a1c2e-8b64-4a35-9d20-6f1e2b3c4d5a";
    const CHILD: &str = "9b2e6f0a-1e42-4c11-8d5a-3c2f7e10d0aa";

    /// The layer file text: a post volume of format version 3 in the layer `props`, at scene
    /// version `scene`.
    fn layer(scene: u32) -> String {
        format!(
            "LayerFile(format_version: 1, scene_format_version: {scene}, layer: \"props\", entities: [\n\
             (at: 0, entity: (guid: \"{PARENT}\", components: {{\n\
             \"regia_scene::layers::LayerMembership\": (layers: [\"props\"]),\n\
             \"{}\": (format_version: 3, shape: Sphere(radius: 5.0), lut: Some(\"looks/warm.cube\")),\n\
             }})),\n])\n",
            super::super::upgrade_components::POST_VOLUME_TYPE_PATH
        )
    }

    /// A project of the scene version before this one: an entity of the level `forest` has its
    /// parent in the layer file. The level is a directory when `dir` is set.
    fn project(label: &str, dir: bool, parent: &str) -> PathBuf {
        let project = regia_test_utils::unique_temp_dir(label);
        let levels = project.join("assets/levels");
        std::fs::create_dir_all(&levels).expect("levels");
        std::fs::write(
            project.join("Regia.toml"),
            "[project]\nname = \"Split\"\nengine = \"0.8\"\n",
        )
        .expect("manifest");
        let old = SCENE_FORMAT_VERSION - 1;
        let entity = format!("(guid: \"{CHILD}\", parent: Some(\"{parent}\"), components: {{}})");
        if dir {
            let versions = format!(
                "format_version: {}, scene_format_version: {old}",
                regia_scene::level_dir::LEVEL_DIR_FORMAT_VERSION
            );
            let root = levels.join("forest.level.d");
            let file = root.join(regia_scene::level_dir::entity_rel_path(
                CHILD.parse().expect("guid"),
            ));
            std::fs::create_dir_all(file.parent().expect("shard")).expect("dirs");
            std::fs::write(
                root.join("level.ron"),
                format!("LevelDirFile({versions}, resources: {{}})\n"),
            )
            .expect("header");
            std::fs::write(file, format!("EntityFile({versions}, entity: {entity})\n")).expect("entity");
        } else {
            std::fs::write(
                levels.join("forest.level.ron"),
                format!("(format_version: {old}, entities: [{entity}])\n"),
            )
            .expect("level");
        }
        std::fs::write(levels.join("forest.props.layer.ron"), layer(old)).expect("layer");
        project
    }

    fn args(project: &Path) -> UpgradeProjectArgs {
        UpgradeProjectArgs {
            project: project.to_path_buf(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        }
    }

    fn files(project: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found: Vec<_> = walkdir::WalkDir::new(project)
            .into_iter()
            .map(|entry| entry.expect("entry").into_path())
            .filter(|path| path.is_file())
            .map(|path| (path.clone(), std::fs::read(path).expect("read")))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_level_and_its_layer_files_upgrade_as_one() {
        for dir in [false, true] {
            let project = project("split-level", dir, PARENT);
            let plan = inspect_project(&project).expect("inspect");
            assert_eq!(plan.files, 2, "the level and the layer file: {plan:?}");
            run_with(&args(&project), &formats()).expect("upgrade");
            let path = project.join("assets/levels/forest.props.layer.ron");
            let text = std::fs::read_to_string(&path).expect("layer");
            assert_eq!(
                regia_scene::layer_file::layer_file_versions(&text),
                Ok((1, SCENE_FORMAT_VERSION))
            );
            let volume = regia_render::post_volumes::POST_VOLUME_FORMAT_VERSION;
            assert!(text.contains(&format!("format_version: {volume},")), "{text}");
            assert!(text.contains("looks/warm.cube"), "{text}");
            let level = project.join("assets/levels/forest.level.ron");
            let whole = regia_scene::level_dir::read_level_as_stored(&level).expect("the level opens");
            assert_eq!(whole.entities.len(), 2);
            assert!(whole.entities.iter().any(|e| e.parent.is_some()));
            // The parts stay apart, and a second run finds nothing to do.
            assert_eq!(level.is_file(), !dir);
            assert_eq!(inspect_project(&project).expect("inspect").files, 0);
            let after = files(&project);
            run_with(&args(&project), &formats()).expect("second run");
            assert!(
                after == files(&project),
                "dir {dir}: a second run changes nothing"
            );
            std::fs::remove_dir_all(&project).expect("clean up");
        }
    }

    /// A parent that is in no part of the level still refuses the upgrade before anything is
    /// written, and names the level.
    #[test]
    fn a_parent_that_no_part_has_refuses_the_upgrade() {
        for dir in [false, true] {
            let project = project("split-level-broken", dir, "00000000-0000-4000-8000-000000000001");
            let before = files(&project);
            let err = run_with(&args(&project), &formats())
                .expect_err("unknown parent")
                .to_string();
            assert!(
                err.contains("nothing written") && err.contains("forest.level"),
                "{err}"
            );
            assert!(before == files(&project), "dir {dir}: {err}");
            std::fs::remove_dir_all(&project).expect("clean up");
        }
    }

    #[test]
    fn an_old_layer_must_resolve_parents_in_a_current_directory() {
        let project = project("split-current-dir", true, PARENT);
        run_with(&args(&project), &formats()).expect("current directory");
        let path = project.join("assets/levels/forest.props.layer.ron");
        let broken = layer(SCENE_FORMAT_VERSION - 1).replace(
            "guid:",
            r#"parent: Some("00000000-0000-4000-8000-000000000001"), guid:"#,
        );
        std::fs::write(path, broken).expect("old layer");
        assert_eq!(inspect_project(&project).expect("plan").files, 1);
        let before = files(&project);
        let err = run_with(&args(&project), &formats()).expect_err("unknown parent");
        assert!(err.to_string().contains("forest.level"), "{err}");
        assert_eq!(files(&project), before);
        std::fs::remove_dir_all(project).expect("clean up");
    }

    #[test]
    fn a_newer_layer_file_is_newer_content() {
        let newer = [
            layer(SCENE_FORMAT_VERSION + 1),
            layer(SCENE_FORMAT_VERSION).replace("LayerFile(format_version: 1", "LayerFile(format_version: 2"),
        ];
        for text in newer {
            let project = project("split-level-newer", false, PARENT);
            std::fs::write(project.join("assets/levels/forest.props.layer.ron"), text).expect("layer");
            let before = files(&project);
            let err = inspect_project(&project).expect_err("newer content").to_string();
            assert!(err.starts_with("format_newer:"), "{err}");
            run_with(&args(&project), &formats()).expect_err("the level cannot be checked");
            assert!(before == files(&project));
            std::fs::remove_dir_all(&project).expect("clean up");
        }
    }
}

/// ADR-17811: after an upgrade the content, `Regia.toml` and the Cargo files name one engine.
#[cfg(test)]
mod git_pin_tests {
    use super::*;
    use distribution::ENGINE_REPOSITORY;

    /// The tag these tests' program was released with.
    const RELEASE: Option<&str> = Some("2026.12.31");

    /// A template project of an older release: the workspace with the root patch lines `patches`, a
    /// game and a launcher crate that take the engine from `source`, and one older document.
    fn old_project(label: &str, line: &str, source: &str, patches: &[&str]) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(label).join("game-project");
        for sub in ["assets", "game", "launcher"] {
            std::fs::create_dir_all(dir.join(sub)).expect("dirs");
        }
        let mut root = "[workspace]\nresolver = \"3\"\nmembers = [\"game\", \"launcher\"]\n".to_owned();
        if !patches.is_empty() {
            root.push_str("\n# The engine's copies.\n[patch.crates-io]\n");
        }
        for krate in patches {
            root.push_str(&format!("{krate} = {{ {source} }}\n"));
        }
        for (file, text) in [
            (
                "Regia.toml",
                format!("[project]\nname = \"Old\"\nengine = \"{line}\"\n"),
            ),
            ("Cargo.toml", root),
            (
                "game/Cargo.toml",
                format!(
                    "[package]\nname = \"old\"\n\n[dependencies]\nregia = {{ {source} }}\n\
                     regia_dylib = {{ {source}, optional = true }}\n"
                ),
            ),
            (
                "launcher/Cargo.toml",
                format!("[package]\nname = \"old_launcher\"\n\n[dependencies]\nregia = {{ {source} }}\n"),
            ),
            (
                "assets/intro.cue.ron",
                "(version: 2, name: \"intro\", sounds: [])".to_owned(),
            ),
            (
                // The old engine pinned `serde_json` to a version the new one does not take.
                "Cargo.lock",
                "version = 4\n\n\
                 [[package]]\nname = \"old\"\nversion = \"0.1.0\"\n\
                 dependencies = [\n \"rand\",\n \"regia\",\n]\n\n\
                 [[package]]\nname = \"rand\"\nversion = \"0.9.0\"\n\n\
                 [[package]]\nname = \"regia\"\nversion = \"0.8.0\"\n\
                 dependencies = [\n \"serde_json\",\n]\n\n\
                 [[package]]\nname = \"serde_json\"\nversion = \"1.0.151\"\n"
                    .to_owned(),
            ),
        ] {
            std::fs::write(dir.join(file), text).expect("file");
        }
        dir
    }

    fn pinned(url: &str, reference: &str) -> String {
        format!("git = \"{url}\", {reference}")
    }

    /// Every entry of the project: a folder, or a file with its bytes.
    fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .map(|entry| {
                let path = entry.expect("entry").into_path();
                let bytes = path.is_file().then(|| std::fs::read(&path).expect("read"));
                (path, bytes)
            })
            .collect()
    }

    fn write_args(project: &Path) -> UpgradeProjectArgs {
        UpgradeProjectArgs {
            project: project.to_path_buf(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        }
    }

    /// Every engine and patch line of the project's manifests names `tag`, and the root patches
    /// each crate of [`distribution::ENGINE_PATCHES`].
    fn assert_one_engine(dir: &Path, tag: &str) {
        let pin = distribution::read_pin(dir).expect("pin");
        assert_eq!(pin.sources(dir), [format!("git:{ENGINE_REPOSITORY}#{tag}")]);
        assert_eq!(pin.sites.len(), 3);
        let root: toml::Table = std::fs::read_to_string(dir.join("Cargo.toml"))
            .expect("root")
            .parse()
            .expect("TOML");
        let patches = root["patch"]["crates-io"].as_table().expect("patches");
        assert_eq!(
            patches.keys().map(String::as_str).collect::<Vec<_>>(),
            distribution::ENGINE_PATCHES
        );
        for (krate, entry) in patches {
            assert_eq!(entry["git"].as_str(), Some(ENGINE_REPOSITORY), "{krate}");
            assert_eq!(entry["tag"].as_str(), Some(tag), "{krate}");
        }
        let manifest = std::fs::read_to_string(dir.join("Regia.toml")).expect("manifest");
        let line = engine_version::CURRENT.line();
        assert!(manifest.contains(&format!("engine = \"{line}\"")), "{manifest}");
        let lock = std::fs::read_to_string(dir.join("Cargo.lock")).expect("lock");
        let locked: Vec<&str> = lock.lines().filter(|line| line.starts_with("name = ")).collect();
        assert_eq!(locked, ["name = \"old\"", "name = \"rand\""]);
        let cue = std::fs::read_to_string(dir.join("assets/intro.cue.ron")).expect("cue");
        assert_eq!(
            regia_core::version::peek_ron_version(&cue).expect("version"),
            regia::audio::CUE_VERSION
        );
    }

    /// The two releases of the field report: v0.8.0 wrote no patch lines, v0.9.1 two. Both have no
    /// `vendor/egui`, `vendor/egui-wgpu` or `vendor/winit`, so no line may keep their tag.
    /// The last row is a project that an earlier program broke with such lines.
    const RELEASES: [(&str, &str, &[&str]); 3] = [
        ("0.8", "v0.8.0", &[]),
        ("0.9", "v0.9.1", &["naga", "wgpu-hal"]),
        ("0.9", "v0.8.0", distribution::ENGINE_PATCHES),
    ];

    #[test]
    fn the_command_moves_the_engine_lines_with_the_content() {
        for (line, tag, patches) in RELEASES {
            let source = pinned(ENGINE_REPOSITORY, &format!("tag = \"{tag}\""));
            let dir = old_project("git-pin-command", line, &source, patches);
            run_with_lock(&write_args(&dir), &formats(), None, RELEASE).expect("upgrade");
            assert_one_engine(&dir, "2026.12.31");
            let after = tree(&dir);
            run_with_lock(&write_args(&dir), &formats(), None, RELEASE).expect("second run");
            assert!(after == tree(&dir), "{tag}: a second run changes nothing");
            std::fs::remove_dir_all(dir.parent().expect("parent")).expect("clean up");
        }
    }

    #[test]
    fn the_editor_asks_for_and_moves_an_older_release() {
        for (line, tag, patches) in RELEASES {
            let source = pinned(ENGINE_REPOSITORY, &format!("tag = \"{tag}\""));
            let dir = old_project("git-pin-editor", line, &source, patches);
            let before = tree(&dir);
            let plan = inspect_at(&dir, RELEASE, false).expect("inspect");
            assert!(before == tree(&dir), "an inspection writes nothing");
            assert!(plan.required, "{tag}");
            assert_eq!(plan.engine_from, [format!("git:{ENGINE_REPOSITORY}#{tag}")]);
            assert_eq!(
                plan.engine_to,
                Some(format!("git:{ENGINE_REPOSITORY}#2026.12.31"))
            );
            for file in [
                "Cargo.lock",
                "Cargo.toml",
                "game/Cargo.toml",
                "launcher/Cargo.toml",
                "Regia.toml",
            ] {
                assert!(plan.project_files.iter().any(|f| f == file), "{file}: {plan:?}");
            }
            let done = upgrade_at(&dir, true, RELEASE).expect("upgrade");
            assert_one_engine(&dir, "2026.12.31");
            assert!(done.archive.expect("archive").is_file());
            assert_eq!(done.plan.engine_to, plan.engine_to);
            // Nothing the confirmation did not name was changed.
            let after = tree(&dir);
            for (path, bytes) in &after {
                let rel = distribution::slash_path(path.strip_prefix(&dir).expect("inside"));
                if bytes.is_some()
                    && before.get(path) != Some(bytes)
                    && !rel.contains(".bak")
                    && !rel.starts_with("assets/")
                {
                    assert!(plan.project_files.contains(&rel), "{rel} is not named: {plan:?}");
                }
            }
            assert!(
                !inspect_at(&dir, RELEASE, false).expect("again").required,
                "{tag}"
            );
            std::fs::remove_dir_all(dir.parent().expect("parent")).expect("clean up");
        }
    }

    /// The same through the public calls, in a build that is no release: nothing can be moved, so
    /// nothing is written, and the message is a command.
    #[test]
    fn a_program_without_a_release_tag_writes_nothing() {
        if engine_version::SNAPSHOT_TAG.is_some() {
            return;
        }
        for (line, tag, patches) in RELEASES {
            let source = pinned(ENGINE_REPOSITORY, &format!("tag = \"{tag}\""));
            let dir = old_project("git-pin-source-build", line, &source, patches);
            let top = dir.parent().expect("parent").to_path_buf();
            let before = tree(&top);
            let command = run(&write_args(&dir)).map_err(|err| err.to_string());
            assert!(before == tree(&top), "{tag}: the command wrote: {command:?}");
            assert!(command.expect_err("refused").contains(PIN_UNMOVABLE_CODE));
            let editor = upgrade_for_editor(&dir, true).map_err(|err| err.to_string());
            assert!(before == tree(&top), "{tag}: the editor wrote: {editor:?}");
            let message = editor.expect_err("refused");
            assert!(
                message.starts_with(PIN_UNMOVABLE_CODE) && message.contains("--engine"),
                "{message}"
            );
            std::fs::remove_dir_all(&top).expect("clean up");
        }
    }

    #[test]
    fn a_pin_that_cannot_move_writes_nothing_and_opens_when_nothing_is_needed() {
        let table = format!("git = \"{ENGINE_REPOSITORY}\"\ntag = \"v0.8.0\"");
        for (label, url, reference) in [
            ("fork", "https://example.com/fork.git", "tag = \"v0.8.0\""),
            ("branch", ENGINE_REPOSITORY, "branch = \"main\""),
            ("commit", ENGINE_REPOSITORY, "rev = \"0a1b2c3\""),
            ("table", "", ""),
        ] {
            for line in ["0.8".to_owned(), engine_version::CURRENT.line().to_string()] {
                let dir = old_project(&format!("git-pin-{label}"), &line, &pinned(url, reference), &[]);
                let code = if label == "table" {
                    // A layout the line rewrite refuses.
                    for krate in ["game", "launcher"] {
                        let text =
                            format!("[package]\nname = \"{krate}\"\n\n[dependencies.regia]\n{table}\n");
                        std::fs::write(dir.join(krate).join("Cargo.toml"), text).expect("manifest");
                    }
                    "engine_dep_layout"
                } else {
                    PIN_UNMOVABLE_CODE
                };
                let top = dir.parent().expect("parent").to_path_buf();
                let before = tree(&top);
                let err = run_with_lock(&write_args(&dir), &formats(), None, RELEASE).expect_err(label);
                assert!(err.to_string().contains(code), "{label}: {err}");
                let err = upgrade_at(&dir, true, RELEASE).expect_err(label);
                assert!(err.to_string().starts_with(code), "{label}: {err}");
                let opened = inspect_at(&dir, RELEASE, false);
                if line == "0.8" {
                    let err = opened.expect_err("needs an upgrade").to_string();
                    assert!(err.starts_with(code), "{label}: {err}");
                } else {
                    assert!(!opened.expect("opens as before").required, "{label}");
                }
                assert!(before == tree(&top), "{label}: nothing is written");
                std::fs::remove_dir_all(&top).expect("clean up");
            }
        }
    }

    #[test]
    fn a_failed_lockfile_write_keeps_the_same_line_upgrade_pending() {
        let pin = pinned(ENGINE_REPOSITORY, r#"tag = "v0.9.1""#);
        let dir = old_project("lock-retry", "0.9", &pin, &[]);
        let blocked = staged_path(&dir.join("Cargo.lock"));
        std::fs::create_dir(&blocked).expect("block lockfile publication");
        upgrade_at(&dir, false, RELEASE).expect_err("blocked lockfile");
        std::fs::remove_dir(blocked).expect("unblock");
        let plan = inspect_at(&dir, RELEASE, false).expect("retry plan");
        assert!(plan.required);
        assert!(plan.project_files.iter().any(|file| file == "Cargo.lock"));
        upgrade_at(&dir, false, RELEASE).expect("retry");
        assert_one_engine(&dir, "2026.12.31");
        std::fs::remove_dir_all(dir.parent().expect("parent")).expect("clean up");
    }

    #[test]
    fn a_dotted_repository_dependency_blocks_the_whole_upgrade() {
        let pin = pinned(ENGINE_REPOSITORY, r#"tag = "v0.8.0""#);
        let dir = old_project("dotted-pin", "0.8", &pin, &[]);
        let manifest = format!("dependencies.regia = {{ {pin} }}\n[package]\nname = 'launcher'\n");
        std::fs::write(dir.join("launcher/Cargo.toml"), manifest).expect("dotted dependency");
        let top = dir.parent().expect("parent");
        let before = tree(top);
        let err = upgrade_at(&dir, true, RELEASE).expect_err("uneditable dependency");
        assert!(err.to_string().starts_with("engine_dep_layout"), "{err}");
        let err = run_with_lock(&write_args(&dir), &formats(), None, RELEASE).expect_err("no partial move");
        assert!(err.to_string().contains("engine_dep_layout"), "{err}");
        assert_eq!(tree(top), before);
        std::fs::remove_dir_all(top).expect("clean up");
    }

    #[test]
    fn an_unverified_date_pin_allows_only_a_no_op() {
        let pin = pinned("https://example.com/fork.git", r#"tag = "2026.12.24""#);
        let dir = old_project("date-rerun", "0.8", &pin, &[]);
        let args = write_args(&dir);
        let cue = dir.join("assets/intro.cue.ron");
        let older = std::fs::read(&cue).expect("old content");
        run_with_lock(&args, &formats(), None, Some("2026.12.24")).expect("first upgrade");
        let current = tree(&dir);
        run_with_lock(&args, &formats(), None, None).expect("nothing to migrate");
        assert_eq!(tree(&dir), current);

        std::fs::write(cue, older).expect("restore older content");
        let before = tree(&dir);
        let err = run_with_lock(&args, &formats(), None, None).expect_err("migration needs a known pin");
        assert!(err.to_string().contains(PIN_UNMOVABLE_CODE), "{err}");
        assert_eq!(tree(&dir), before);
        std::fs::remove_dir_all(dir.parent().expect("parent")).expect("clean up");
    }

    #[test]
    fn a_current_fork_is_never_replaced_by_an_automatic_move() {
        let old = pinned(ENGINE_REPOSITORY, r#"tag = "v0.9.1""#);
        let fork = pinned("https://example.com/fork.git", r#"tag = "2026.12.31""#);
        let public = format!("regia = {{ {old} }}");
        let private = format!("regia_dylib = {{ {fork} }}");
        for lines in [format!("{public}\n{private}"), format!("{private}\n{public}")] {
            let dir = old_project("mixed-fork", "0.9", &old, &[]);
            std::fs::write(dir.join("game/Cargo.toml"), format!("[dependencies]\n{lines}\n"))
                .expect("manifest");
            let top = dir.parent().expect("parent");
            let before = tree(top);
            let err = upgrade_at(&dir, true, RELEASE).expect_err("mixed repositories");
            assert!(err.to_string().starts_with(PIN_UNMOVABLE_CODE), "{err}");
            assert_eq!(tree(top), before);
            std::fs::remove_dir_all(top).expect("clean up");
        }
    }

    /// `--engine` still decides alone.
    #[test]
    fn an_explicit_source_replaces_a_pin_that_cannot_move() {
        let source = pinned(ENGINE_REPOSITORY, "branch = \"main\"");
        let dir = old_project("git-pin-explicit", "0.8", &source, &[]);
        let tag = format!("v{}", engine_version::CURRENT);
        let args = UpgradeProjectArgs {
            engine: Some(format!("git:{ENGINE_REPOSITORY}#{tag}")),
            ..write_args(&dir)
        };
        run_with_lock(&args, &formats(), None, RELEASE).expect("upgrade");
        assert_one_engine(&dir, &tag);
        std::fs::remove_dir_all(dir.parent().expect("parent")).expect("clean up");
    }
}

#[cfg(test)]
mod root_settings_tests {
    use super::*;

    fn write_args(project: &Path) -> UpgradeProjectArgs {
        UpgradeProjectArgs {
            project: project.to_path_buf(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        }
    }

    /// A partner game's workspace: the root manifest `root` and one game crate whose engine
    /// dependency line is `dep`. Returns `(temp dir, project dir)`; the project is `partner-game`
    /// inside the temp dir so a path engine can sit beside it.
    fn partner_game(label: &str, root: &str, dep: &str) -> (PathBuf, PathBuf) {
        let top = regia_test_utils::unique_temp_dir(label);
        let dir = top.join("partner-game");
        std::fs::create_dir_all(dir.join("game/src")).expect("dirs");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"Partner Game\"\nid = \"com.example.partner-game\"\n",
        )
        .expect("manifest");
        std::fs::write(dir.join("Cargo.toml"), root).expect("root");
        std::fs::write(
            dir.join("game/Cargo.toml"),
            format!("[package]\nname = \"partner-game\"\nversion = \"0.1.0\"\n\n[dependencies]\n{dep}\n"),
        )
        .expect("game");
        std::fs::write(dir.join("game/src/lib.rs"), "").expect("lib");
        (top, dir)
    }

    const PARTNER_ROOT: &str = "[workspace]\nmembers = [\"game\"]\nresolver = \"3\"\n";

    /// The `[env]` table of the project's `.cargo/config.toml`.
    fn config_env(dir: &Path) -> toml::Table {
        let text = std::fs::read_to_string(dir.join(".cargo/config.toml")).expect("config");
        let parsed: toml::Table = text.parse().expect("config TOML");
        parsed["env"].as_table().expect("[env]").clone()
    }

    /// The `kind` and `status` of each `root_settings` JSON entry the dry run plans.
    fn root_settings_kinds(dir: &Path) -> Vec<(String, String)> {
        let args = UpgradeProjectArgs {
            write: false,
            ..write_args(dir)
        };
        let plan = engine_plan(&args, engine_version::SNAPSHOT_TAG);
        root_settings_json(&plan_root_settings(&args, &plan))
            .iter()
            .map(|entry| {
                (
                    entry["kind"].as_str().unwrap_or_default().to_owned(),
                    entry["status"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    /// ADR-14451: `--write` on a git-engine game with no `[patch]` and no `.cargo/config.toml`
    /// adds the engine patch lines at the dependencies' tag, the engine's CXXFLAGS `[env]`
    /// and the path remaps; a second run changes nothing.
    #[test]
    fn upgrade_project_writes_the_root_settings_of_a_git_engine_game() {
        let tag = format!("v{}", engine_version::CURRENT);
        let dep = &format!("regia = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}");
        let (top, dir) = partner_game("upgrade-root-git", PARTNER_ROOT, dep);
        assert_eq!(
            root_settings_kinds(&dir),
            [
                ("engine_patch_table".to_owned(), "add".to_owned()),
                ("cxxflags_env".to_owned(), "add".to_owned()),
                ("path_remap".to_owned(), "add".to_owned()),
            ]
        );
        run_with(
            &UpgradeProjectArgs {
                write: false,
                ..write_args(&dir)
            },
            &[],
        )
        .expect("dry run");
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.toml")).expect("root"),
            PARTNER_ROOT,
            "a dry run writes nothing"
        );
        assert!(!dir.join(".cargo").exists(), "a dry run writes nothing");

        run_with(&write_args(&dir), &[]).expect("--write");
        let root = std::fs::read_to_string(dir.join("Cargo.toml")).expect("root");
        assert_eq!(
            root,
            format!(
                "{PARTNER_ROOT}\n{}\n[patch.crates-io]\n\
egui = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}\n\
egui-wgpu = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}\n\
naga = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}\n\
wgpu-hal = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}\n\
winit = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}\n",
                distribution::ENGINE_PATCH_COMMENT
            )
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.toml.bak")).expect("backup"),
            PARTNER_ROOT
        );
        let env = config_env(&dir);
        assert_eq!(env.len(), regia_templates::ENGINE_CXXFLAGS.len());
        for (triple, value) in regia_templates::ENGINE_CXXFLAGS {
            assert_eq!(
                env[&regia_templates::engine_cxxflags_key(triple)].as_str(),
                Some(*value),
                "{triple}"
            );
        }
        let config = std::fs::read_to_string(dir.join(".cargo/config.toml")).expect("config");
        assert!(config.contains("--remap-path-prefix"), "{config}");
        if let Some(home) = regia_templates::user_home_dir()
            && let Ok(flag) = regia_templates::home_remap_flag(&home)
        {
            assert!(config.contains(&flag), "the builder's home is remapped: {config}");
        }

        // Idempotent: everything is current and nothing is backed up again.
        assert_eq!(
            root_settings_kinds(&dir),
            [
                ("engine_patch_table".to_owned(), "current".to_owned()),
                ("cxxflags_env".to_owned(), "current".to_owned()),
                ("path_remap".to_owned(), "current".to_owned()),
            ]
        );
        run_with(&write_args(&dir), &[]).expect("second --write");
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.toml")).expect("root"),
            root
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".cargo/config.toml")).expect("config"),
            config
        );
        assert!(!dir.join("Cargo.toml.bak.2").exists());
        assert!(!dir.join(".cargo/config.toml.bak").exists());
        std::fs::remove_dir_all(&top).ok();
    }

    /// ADR-14451: a path engine's patch lines point at its `vendor/` copies, relative to the
    /// project like the dependency lines.
    #[test]
    fn upgrade_project_adds_path_patch_lines_for_a_path_engine() {
        let dep = "regia = { path = \"../../engine/crates/regia\" }";
        let (top, dir) = partner_game("upgrade-root-path", PARTNER_ROOT, dep);
        for krate in ["naga", "wgpu-hal"] {
            let vendor = top.join("engine/vendor").join(krate);
            std::fs::create_dir_all(&vendor).expect("vendor");
            std::fs::write(vendor.join("Cargo.toml"), "").expect("vendor manifest");
        }
        run_with(&write_args(&dir), &[]).expect("--write");
        let root = std::fs::read_to_string(dir.join("Cargo.toml")).expect("root");
        assert!(
            root.ends_with(
                "[patch.crates-io]\nnaga = { path = \"../engine/vendor/naga\" }\n\
wgpu-hal = { path = \"../engine/vendor/wgpu-hal\" }\n"
            ),
            "{root}"
        );
        assert!(config_env(&dir).contains_key("CXXFLAGS_x86_64_unknown_linux_gnu"));
        std::fs::remove_dir_all(&top).ok();
    }

    /// KIF-1527: an existing project of a path engine gains the engine's whole patch table, and a
    /// second run finds nothing to change.
    #[test]
    fn kib_project_generated_build_upgrade_adds_the_whole_patch_table_once() {
        let dep = "regia = { path = \"../../engine/crates/regia\" }";
        let (top, dir) = partner_game("kib-upgrade-patches", PARTNER_ROOT, dep);
        let patched = ["egui", "egui-wgpu", "naga", "wgpu-hal", "winit"];
        for krate in patched {
            let vendor = top.join("engine/vendor").join(krate);
            std::fs::create_dir_all(&vendor).expect("vendor");
            std::fs::write(vendor.join("Cargo.toml"), "").expect("vendor manifest");
        }
        run_with(&write_args(&dir), &[]).expect("--write");
        let root = std::fs::read_to_string(dir.join("Cargo.toml")).expect("root");
        let table: toml::Table = root.parse().expect("root TOML");
        let rows = table["patch"]["crates-io"].as_table().expect("patch table");
        assert_eq!(rows.keys().map(String::as_str).collect::<Vec<_>>(), patched);
        for krate in patched {
            assert_eq!(
                rows[krate]["path"].as_str(),
                Some(format!("../engine/vendor/{krate}").as_str())
            );
        }
        assert!(
            dir.join("Cargo.toml.bak").is_file(),
            "the first run keeps a backup"
        );
        assert_eq!(
            root_settings_kinds(&dir)[0],
            ("engine_patch_table".to_owned(), "current".to_owned())
        );
        run_with(&write_args(&dir), &[]).expect("second --write");
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.toml")).expect("root"),
            root
        );
        assert!(
            !dir.join("Cargo.toml.bak.2").exists(),
            "a second run writes nothing"
        );
        std::fs::remove_dir_all(&top).ok();
    }

    /// ADR-14451: a registry engine ships no `vendor/` tree, so the root manifest gets no patch
    /// lines and the plan warns that the game builds upstream wgpu-hal; the config is still written.
    #[test]
    fn upgrade_project_adds_no_patch_lines_for_a_registry_engine() {
        let (top, dir) = partner_game("upgrade-root-registry", PARTNER_ROOT, "regia = \"0.9\"");
        let args = write_args(&dir);
        let settings = plan_root_settings(&args, &engine_plan(&args, engine_version::SNAPSHOT_TAG));
        let codes: Vec<&str> = root_settings_problems(&settings).iter().map(|p| p.code).collect();
        assert_eq!(codes, ["engine_patch_registry"]);
        assert_eq!(
            root_settings_kinds(&dir)[0],
            ("engine_patch_table".to_owned(), "registry".to_owned())
        );
        run_with(&args, &[]).expect("--write");
        assert_eq!(
            std::fs::read_to_string(dir.join("Cargo.toml")).expect("root"),
            PARTNER_ROOT
        );
        assert!(!dir.join("Cargo.toml.bak").exists());
        assert!(config_env(&dir).contains_key("CXXFLAGS_x86_64_pc_windows_msvc"));
        std::fs::remove_dir_all(&top).ok();
    }

    /// ADR-14451: a game's own `.cargo/config.toml` keeps its keys; a CXXFLAGS key it set to
    /// another value is kept and reported as `cxxflags_differs`, and the missing keys are added
    /// under its `[env]` header.
    #[test]
    fn upgrade_project_keeps_the_games_own_cxxflags() {
        let tag = format!("v{}", engine_version::CURRENT);
        let dep = &format!("regia = {{ git = \"https://example.com/regia.git\", tag = \"{tag}\" }}");
        let (top, dir) = partner_game("upgrade-root-own-env", PARTNER_ROOT, dep);
        let own =
            "[build]\njobs = 4\n\n[env]\nCXXFLAGS_x86_64_unknown_linux_gnu = \"-O3\"\nGAME_KEY = \"1\"\n";
        std::fs::create_dir_all(dir.join(".cargo")).expect("dir");
        std::fs::write(dir.join(".cargo/config.toml"), own).expect("config");
        let args = write_args(&dir);
        let settings = plan_root_settings(&args, &engine_plan(&args, engine_version::SNAPSHOT_TAG));
        let problems = root_settings_problems(&settings);
        assert_eq!(
            problems.iter().map(|p| p.code).collect::<Vec<_>>(),
            ["cxxflags_differs"]
        );
        assert!(
            problems[0].message.contains("CXXFLAGS_x86_64_unknown_linux_gnu"),
            "{}",
            problems[0].message
        );
        run_with(&args, &[]).expect("--write");
        let env = config_env(&dir);
        assert_eq!(env["CXXFLAGS_x86_64_unknown_linux_gnu"].as_str(), Some("-O3"));
        assert_eq!(env["GAME_KEY"].as_str(), Some("1"));
        assert_eq!(env.len(), regia_templates::ENGINE_CXXFLAGS.len() + 1);
        let config = std::fs::read_to_string(dir.join(".cargo/config.toml")).expect("config");
        assert!(config.starts_with("[build]\njobs = 4\n\n[env]\n"), "{config}");
        assert_eq!(
            std::fs::read_to_string(dir.join(".cargo/config.toml.bak")).expect("backup"),
            own
        );
        // The differing key stays reported, and nothing more is written.
        let settings = plan_root_settings(&args, &engine_plan(&args, engine_version::SNAPSHOT_TAG));
        assert_eq!(
            root_settings_problems(&settings)
                .iter()
                .map(|p| p.code)
                .collect::<Vec<_>>(),
            ["cxxflags_differs"]
        );
        run_with(&args, &[]).expect("second --write");
        assert_eq!(
            std::fs::read_to_string(dir.join(".cargo/config.toml")).expect("config"),
            config
        );
        assert!(!dir.join(".cargo/config.toml.bak.2").exists());
        std::fs::remove_dir_all(&top).ok();
    }

    /// A version-1 cooked graph migrates onto every render tier. A newer payload is refused and
    /// the bytes passed in are not the migrator's to rewrite.
    #[test]
    fn kib_material_quality_permutations() {
        let graph = regia_matgraph::MaterialGraph::from_ron(
            r#"(
                format_version: 6,
                name: "quality",
                nodes: { "c": Vec3((1.0, 0.0, 0.0)) },
                output: (base_color: Some("c")),
            )"#,
        )
        .expect("graph");
        let cooked = regia_matgraph::CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        let v1 = cooked.to_postcard_v1().expect("v1 bytes");
        let migrated = migrate_cooked_matgraph(&v1).expect("migrate");
        let back = regia_matgraph::CookedMaterialGraph::from_postcard(&migrated).expect("decode");
        assert_eq!(back.version, 2);
        assert_eq!(back.surface_wgsl, cooked.surface_wgsl);
        assert_eq!(back.selected_level, "high");
        for tier in regia_matgraph::format::SWITCH_TIER_NAMES {
            assert_eq!(
                back.permutation_for_tier(tier).expect(tier).surface_wgsl,
                cooked.surface_wgsl,
                "{tier}"
            );
        }
        let again = migrate_cooked_matgraph(&migrated).expect("idempotent");
        let twice = regia_matgraph::CookedMaterialGraph::from_postcard(&again).expect("decode");
        assert_eq!(twice, back);
        let newer = vec![0x03];
        let snapshot = newer.clone();
        assert!(migrate_cooked_matgraph(&newer).is_err(), "version 3 is refused");
        assert_eq!(newer, snapshot);
    }
}

#[cfg(test)]
mod ragdoll_v2_upgrade_tests {
    use super::*;
    use regia_physics::ragdoll_v2::{RagdollV2Asset, RagdollV2PartAsset, RagdollV2ShapeAsset};

    #[test]
    fn ragdoll_v2_upgrade_reports_current_without_changing_bytes() {
        let project = regia_test_utils::unique_temp_dir("upgrade-ragdoll-v2");
        let path = project.join("character.ragdoll_v2.ron");
        let asset = RagdollV2Asset {
            parts: vec![RagdollV2PartAsset {
                bone: "root".into(),
                shape: RagdollV2ShapeAsset::Sphere { radius: 0.1 },
                mass: 1.0,
                limits: None,
            }],
            ..RagdollV2Asset::default()
        };
        let text = asset.to_ron_string().expect("asset");
        regia_test_utils::write_atomic(&path, text.as_bytes()).expect("fixture");
        let plan = plan_with(&project, &formats()).expect("plan");
        let item = plan
            .iter()
            .find(|p| p.format == "ragdoll-v2")
            .expect("ragdoll-v2 registered");
        assert_eq!(item.found, 1);
        assert!(!item.needs_migration());
        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        for _ in 0..2 {
            run_with(&args, &formats()).expect("upgrade");
            assert_eq!(std::fs::read(&path).expect("unchanged asset"), text.as_bytes());
            assert!(!path.with_extension("ron.bak").exists());
        }
        let future = text.replacen("format_version: 1", "format_version: 2", 1);
        regia_test_utils::write_atomic(&path, future.as_bytes()).expect("future fixture");
        let plan = plan_with(&project, &formats()).expect("future plan");
        let item = plan
            .iter()
            .find(|p| p.format == "ragdoll-v2")
            .expect("future registered");
        assert_eq!(item.found, 2);
        assert!(item.status().contains("newer"));
        std::fs::remove_dir_all(project).expect("cleanup");
    }

    #[test]
    fn kib_static_attachment_import_upgrade_project_migrates_old_meta() {
        let project = regia_test_utils::unique_temp_dir("kib-static-attach-upgrade");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets dir");
        let meta_path = assets.join("turret.glb.meta");
        let v3 = "(
    format_version: 3,
    id: \"67e55044-10b1-426f-9247-bb680e5fe0c8\",
    importer: \"gltf\",
    settings: \"(forward: Keep, meshlets: true, attach_points: [(name: \\\"legacy\\\", position: (0.0, 1.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0))])\",
)
";
        regia_test_utils::write_atomic(&meta_path, v3.as_bytes()).expect("write v3 meta");
        // A v4 file that named the key drops it; one that did not moves only its version.
        let v4_named = v3.replace("format_version: 3", "format_version: 4");
        let v4_named_path = assets.join("hull.glb.meta");
        regia_test_utils::write_atomic(&v4_named_path, v4_named.as_bytes()).expect("write v4 meta");
        let v4_plain = "// hand-written\n(\n    format_version: 4,\n    id: \"77e55044-10b1-426f-9247-bb680e5fe0c8\",\n    \
                        importer: \"gltf\",\n    settings: \"(lossless_clip_names: [\\\"take\\\"])\",\n)\n";
        let v4_plain_path = assets.join("rig.glb.meta");
        regia_test_utils::write_atomic(&v4_plain_path, v4_plain.as_bytes()).expect("write plain v4 meta");

        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("upgrade project");
        for path in [&meta_path, &v4_named_path] {
            let upgraded = std::fs::read_to_string(path).expect("read upgraded meta");
            let parsed = regia_asset::MetaSidecar::from_ron(upgraded.as_bytes()).expect("parse upgraded");
            assert_eq!(parsed.format_version, regia_asset::META_FORMAT_VERSION);
            let settings = parsed.settings.as_deref().unwrap_or_default();
            assert!(
                !settings.contains("attach_points"),
                "{path:?}: the upgraded meta must drop ignored attach_points: {settings}"
            );
            assert!(
                settings.contains("forward: Keep"),
                "unrelated forward kept: {settings}"
            );
            assert!(
                settings.contains("meshlets: true"),
                "unrelated meshlets kept: {settings}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&v4_plain_path).expect("read plain v4 meta"),
            v4_plain.replace("format_version: 4", "format_version: 5"),
            "only the version moves"
        );
        std::fs::remove_dir_all(project).ok();
    }
    #[test]
    fn upgrade_project_recognizes_terrain_layer_rules_v1_without_rewriting() {
        let project = regia_test_utils::unique_temp_dir("upgrade-terrain-layer-rules");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::write(
            project.join("Regia.toml"),
            "[project]\nname = \"Rules\"\nid = \"com.example.rules\"\n",
        )
        .expect("manifest");
        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let path = project.join("assets/terrain.layerrules.ron");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("assets");
        let text = include_str!(
            "../../../regia_agent/tests/fixtures/format-corpus/terrain-layer-rules/v1.layerrules.ron"
        );
        std::fs::write(&path, text).expect("recipe");
        let rows = formats();
        let plan = plan_with(&project, &rows).expect("plan");
        let file = plan
            .iter()
            .find(|p| p.format == "terrain-layer-rules")
            .expect("registered");
        assert_eq!(file.found, 1);
        assert!(!file.needs_migration());
        run_with(&args, &rows).expect("current recipe");
        assert_eq!(std::fs::read_to_string(&path).expect("unchanged"), text);
        std::fs::write(&path, text.replace("version: 1", "version: 2")).expect("future version");
        let future = std::fs::read(&path).expect("future bytes");
        assert!(
            plan_with(&project, &rows)
                .expect("newer version is reported")
                .iter()
                .any(|p| p.format == "terrain-layer-rules" && p.found == 2)
        );
        assert!(
            run_with(&args, &rows).is_err(),
            "checked loader refuses unsupported versions before writing"
        );
        assert_eq!(std::fs::read(&path).expect("untouched"), future);
        std::fs::remove_dir_all(project).expect("cleanup");
    }

    /// `.groom.ron` v1 (format batch 4, ADR-15803): v1 is recognized, left byte for byte on
    /// `--write`, and any other version is refused (`no migrator from groom.ron vN`).
    #[test]
    fn upgrade_project_recognizes_groom_v1() {
        let all = formats();
        let row = all.iter().find(|f| f.name == "groom").expect("groom row");
        assert_eq!(row.suffixes, &[".groom.ron"]);
        assert_eq!(row.current, 1);

        let fixture: &[u8] = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/groom/v1.ron");
        assert_eq!(read_ron_version(fixture).expect("v1"), 1);
        assert_eq!((row.migrate)(fixture, 1).expect("v1 checks"), fixture);

        let text = std::str::from_utf8(fixture).expect("utf-8");
        let v2 = text.replacen("format_version: 1", "format_version: 2", 1);
        let err = (row.migrate)(v2.as_bytes(), 2).expect_err("v2 refused");
        assert!(err.contains("no migrator from groom.ron v2"), "{err}");
        let err0 = (row.migrate)(fixture, 0).expect_err("v0 refused");
        assert!(err0.contains("no migrator from groom.ron v0"), "{err0}");
        let broken = text.replacen("melanin:", "melaninn:", 1);
        assert!((row.migrate)(broken.as_bytes(), 1).is_err());

        let project = regia_test_utils::unique_temp_dir("upgrade-groom");
        let hair = project.join("assets/hair");
        std::fs::create_dir_all(&hair).expect("hair dir");
        let path = hair.join("hero.groom.ron");
        std::fs::write(&path, fixture).expect("write groom");
        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &all).expect("upgrade");
        assert_eq!(std::fs::read(&path).expect("read back"), fixture);
        std::fs::remove_dir_all(project).expect("cleanup");
    }

    /// C4 (`docs/specs/147-web-virtual-geometry.md` § 3.6): `upgrade-project` lists `webvg-pack`,
    /// leaves a v1 `.vgpack` byte-identical, and refuses version 0 and version 2 without writing.
    #[test]
    fn c4_upgrade_project_webvg_pack_keeps_v1_and_refuses_v0_and_v2() {
        let project = regia_test_utils::unique_temp_dir("regia_upgrade_webvg_pack");
        let path = project.join("mesh.vgpack");
        let v1 = regia::render::visbuffer::canonical_webvg_pack_fixture();
        std::fs::write(&path, &v1).expect("write v1 vgpack");

        let rows = formats();
        let plan = plan_with(&project, &rows).expect("plan v1");
        let entry = plan
            .iter()
            .find(|p| p.format == regia::render::visbuffer::WEBVG_PACK_FORMAT_NAME)
            .expect("webvg-pack listed");
        assert_eq!(entry.found, 1);
        assert_eq!(entry.current, 1);
        assert!(!entry.needs_migration());

        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            json: false,
            engine: None,
            backup: None,
        };
        run_with(&args, &rows).expect("v1 pack succeeds");
        assert_eq!(std::fs::read(&path).expect("read v1"), v1, "v1 bytes unchanged");

        // Version 2 is refused with webvg_pack_newer_version and leaves the file untouched.
        let mut v2 = v1.clone();
        v2[4..8].copy_from_slice(&2u32.to_le_bytes());
        std::fs::write(&path, &v2).expect("write v2 vgpack");
        let err_v2 = run_with(&args, &rows).expect_err("v2 refused");
        assert!(
            err_v2.to_string().contains("webvg_pack_newer_version"),
            "unexpected v2 error: {err_v2}"
        );
        assert_eq!(std::fs::read(&path).expect("v2 untouched"), v2);

        // Version 0 is refused with webvg_pack_unsupported_version and leaves the file untouched.
        let mut v0 = v1.clone();
        v0[4..8].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &v0).expect("write v0 vgpack");
        let err_v0 = run_with(&args, &rows).expect_err("v0 refused");
        assert!(
            err_v0.to_string().contains("webvg_pack_unsupported_version"),
            "unexpected v0 error: {err_v0}"
        );
        assert_eq!(std::fs::read(&path).expect("v0 untouched"), v0);

        let _ = std::fs::remove_dir_all(&project);
    }

    /// A pack rejected during the version scan must carry the same code as a direct load.
    #[test]
    fn c4_upgrade_project_webvg_pack_preserves_header_and_checksum_errors() {
        let project = regia_test_utils::temp::TempDir::new("upgrade-webvg-invalid");
        let path = project.join("bad.vgpack");
        let pack = regia::render::visbuffer::canonical_webvg_pack_fixture();
        let mut bad_magic = pack.clone();
        bad_magic[0] ^= 1;
        let mut bad_hash = pack.clone();
        bad_hash[72] ^= 1;
        let rows = formats();
        for (bytes, code) in [
            (&pack[..7], "webvg_pack_unsupported_version"),
            (&bad_magic[..], "webvg_pack_unsupported_version"),
            (&bad_hash[..], "webvg_pack_hash"),
        ] {
            std::fs::write(&path, bytes).expect("write invalid pack");
            for write in [false, true] {
                let args = UpgradeProjectArgs {
                    project: project.to_path_buf(),
                    write,
                    json: false,
                    engine: None,
                    backup: None,
                };
                let err = run_with(&args, &rows).expect_err("invalid pack must stop the upgrade");
                assert!(err.to_string().contains(code), "expected {code}, got {err}");
                assert_eq!(std::fs::read(&path).expect("read rejected pack"), bytes);
            }
        }
    }
}

#[cfg(test)]
mod kib_asset_pack_upgrade_fpak_tests {
    use super::*;

    const V1_PAK: &[u8] = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/pak/v1.fpak");
    const V2_PAK: &[u8] = include_bytes!("../../../regia_agent/tests/fixtures/format-corpus/pak/v2.fpak");

    #[test]
    fn kib_asset_pack_upgrade_fpak_dry_run_current_and_runtime_compatibility() {
        let project = regia_test_utils::unique_temp_dir("kib-fpak-upgrade");
        let old_path = project.join("assets/legacy.fpak");
        let cur_path = project.join("assets/current.fpak");
        std::fs::create_dir_all(old_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&old_path, V1_PAK).expect("write v1");
        std::fs::write(&cur_path, V2_PAK).expect("write v2");

        let before_reader = regia_asset::PakReader::open(&old_path).expect("v1 opens");
        assert_eq!(before_reader.version(), 1);
        let expected_payloads: Vec<(regia_asset::AssetId, Vec<u8>)> = before_reader
            .toc
            .entries
            .iter()
            .map(|e| {
                (
                    e.id,
                    before_reader.read_decompressed(e.id).expect("read v1 entry"),
                )
            })
            .collect();
        drop(before_reader);

        // Plan + dry-run must classify v1 as needing migration and v2 as current without writing.
        let plan = plan_with(&project, &formats()).expect("plan");
        let old_plan = plan
            .iter()
            .find(|p| p.path == Path::new("assets/legacy.fpak"))
            .expect("legacy planned");
        assert_eq!(old_plan.format, "pak");
        assert_eq!(old_plan.found, 1);
        assert!(old_plan.needs_migration());

        let cur_plan = plan
            .iter()
            .find(|p| p.path == Path::new("assets/current.fpak"))
            .expect("current planned");
        assert_eq!(cur_plan.format, "pak");
        assert_eq!(cur_plan.found, regia_asset::FPAK_VERSION);
        assert!(!cur_plan.needs_migration());

        let dry = UpgradeProjectArgs {
            project: project.clone(),
            write: false,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&dry, &formats()).expect("dry run");
        assert_eq!(std::fs::read(&old_path).expect("v1 unchanged"), V1_PAK);
        assert_eq!(std::fs::read(&cur_path).expect("v2 unchanged"), V2_PAK);
        assert!(!project.join("assets/legacy.fpak.bak").exists());

        // Real --write migrates v1 -> v2 with backup, leaves current v2 untouched.
        let write = UpgradeProjectArgs { write: true, ..dry };
        run_with(&write, &formats()).expect("--write");
        assert_eq!(
            std::fs::read(project.join("assets/legacy.fpak.bak")).expect("backup"),
            V1_PAK
        );
        assert_eq!(std::fs::read(&cur_path).expect("current unchanged"), V2_PAK);
        assert!(!project.join("assets/current.fpak.bak").exists());

        // Runtime compatibility: upgraded pak opens as v2 with verified non-zero entry hashes.
        let upgraded_reader = regia_asset::PakReader::open(&old_path).expect("v2 opens");
        assert_eq!(upgraded_reader.version(), regia_asset::FPAK_VERSION);
        for (id, payload) in &expected_payloads {
            let entry = upgraded_reader.entry(*id).expect("entry preserved");
            assert_ne!(entry.hash, 0, "migrated entry must carry a non-zero blake3 hash");
            assert_eq!(
                upgraded_reader
                    .read_decompressed(*id)
                    .expect("read migrated entry"),
                *payload
            );
        }
        drop(upgraded_reader);

        // Second --write is idempotent.
        let migrated_bytes = std::fs::read(&old_path).expect("read migrated");
        run_with(&write, &formats()).expect("second --write");
        assert_eq!(std::fs::read(&old_path).expect("idempotent"), migrated_bytes);
        assert!(!project.join("assets/legacy.fpak.bak.2").exists());

        std::fs::remove_dir_all(&project).expect("cleanup");
    }

    #[test]
    fn kib_asset_pack_upgrade_fpak_corrupt_refuses_and_rolls_back_sibling() {
        let project = regia_test_utils::unique_temp_dir("kib-fpak-corrupt");
        let good_path = project.join("assets/a_good.fpak");
        let bad_path = project.join("assets/b_corrupt.fpak");
        std::fs::create_dir_all(good_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&good_path, V1_PAK).expect("write good v1");
        // Valid FPAK v1 magic+version prefix, truncated body/TOC.
        let mut corrupt = Vec::from(*b"FPAK");
        corrupt.extend_from_slice(&1u32.to_le_bytes());
        corrupt.extend_from_slice(&[0xff; 24]);
        std::fs::write(&bad_path, &corrupt).expect("write corrupt v1");

        let write = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let err = run_with(&write, &formats()).expect_err("corrupt v1 pak must refuse run");
        assert!(
            err.to_string().contains("nothing written"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&good_path).expect("good unchanged"), V1_PAK);
        assert_eq!(std::fs::read(&bad_path).expect("bad unchanged"), corrupt);
        assert!(!project.join("assets/a_good.fpak.bak").exists());
        assert!(!staged_path(&good_path).exists());

        std::fs::remove_dir_all(&project).expect("cleanup");
    }

    #[test]
    fn kib_asset_pack_upgrade_fpak_write_stage_failure_rolls_back_without_leaking() {
        let project = regia_test_utils::unique_temp_dir("kib-fpak-stage-fail");
        let first_path = project.join("assets/a_first.fpak");
        let second_path = project.join("assets/b_second.fpak");
        std::fs::create_dir_all(first_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&first_path, V1_PAK).expect("write first v1");
        std::fs::write(&second_path, V1_PAK).expect("write second v1");

        // Block staging of the second file by placing a non-empty directory at its staged path.
        let blocker = staged_path(&second_path);
        std::fs::create_dir_all(blocker.join("keep")).expect("mkdir blocker");

        let write = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        let err = run_with(&write, &formats()).expect_err("staging failure must refuse run");
        assert!(
            err.to_string().contains("nothing written"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&first_path).expect("first unchanged"), V1_PAK);
        assert_eq!(std::fs::read(&second_path).expect("second unchanged"), V1_PAK);
        assert!(!project.join("assets/a_first.fpak.bak").exists());
        assert!(!staged_path(&first_path).exists());

        std::fs::remove_dir_all(&project).expect("cleanup");
    }
}

#[cfg(test)]
mod save_v3_upgrade_tests {
    use super::*;

    #[test]
    fn kib_saveable_parent_restore_upgrade_project_migrates_v1_and_v2_saves_to_v3_and_refuses_v4() {
        let project = regia_test_utils::unique_temp_dir("upgrade-save-v3");
        let fixtures_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_framework/tests/fixtures/formats/save");
        let v1_path = project.join("legacy_v1.save");
        let v2_path = project.join("legacy_v2.save");
        let v3_path = project.join("current_v3.save");
        std::fs::copy(fixtures_dir.join("v1_populated.save"), &v1_path).expect("copy v1");
        std::fs::copy(fixtures_dir.join("v2_refs.save"), &v2_path).expect("copy v2");
        let v3_bytes = std::fs::read(fixtures_dir.join("v3_runtime_parents.save")).expect("read v3");
        regia_test_utils::write_atomic(&v3_path, &v3_bytes).expect("write v3");

        let plan = plan_with(&project, &formats()).expect("plan");
        let by_name = |name: &str| {
            plan.iter()
                .find(|p| p.format == "save" && p.path == std::path::Path::new(name))
                .unwrap_or_else(|| panic!("save plan item for {name}"))
        };
        assert_eq!(by_name("legacy_v1.save").found, 1);
        assert!(by_name("legacy_v1.save").needs_migration());
        assert_eq!(by_name("legacy_v2.save").found, 2);
        assert!(by_name("legacy_v2.save").needs_migration());
        assert_eq!(by_name("current_v3.save").found, 3);
        assert!(!by_name("current_v3.save").needs_migration());

        let args = UpgradeProjectArgs {
            project: project.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats()).expect("upgrade save files");
        assert_eq!(
            read_binary_version(&std::fs::read(&v1_path).expect("read v1"), b"FRTS").expect("v1->v3"),
            regia::framework::save_game::SAVE_FORMAT_VERSION
        );
        assert_eq!(
            read_binary_version(&std::fs::read(&v2_path).expect("read v2"), b"FRTS").expect("v2->v3"),
            regia::framework::save_game::SAVE_FORMAT_VERSION
        );
        assert_eq!(
            std::fs::read(&v3_path).expect("read v3"),
            v3_bytes,
            "current v3 file stays byte-identical"
        );

        // Future v4 save is detected as newer and refused by migrate_save.
        let v4_bytes = std::fs::read(fixtures_dir.join("v4_future.save")).expect("read v4");
        assert!(migrate_save(&v4_bytes, 4).is_err(), "v4 must be refused");
        let v4_path = project.join("future_v4.save");
        regia_test_utils::write_atomic(&v4_path, &v4_bytes).expect("write v4");
        let plan = plan_with(&project, &formats()).expect("plan with v4");
        let v4_item = plan
            .iter()
            .find(|p| p.format == "save" && p.path == std::path::Path::new("future_v4.save"))
            .expect("v4 save item");
        assert_eq!(v4_item.found, 4);
        assert!(v4_item.status().contains("newer"), "status: {}", v4_item.status());

        std::fs::remove_dir_all(project).expect("cleanup");
    }
}

#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut()>;

    thread_local! {
        static AFTER_PHASE1: RefCell<Option<Hook>> = RefCell::new(None);
    }

    pub(super) struct HookGuard;

    impl Drop for HookGuard {
        fn drop(&mut self) {
            AFTER_PHASE1.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    pub(super) fn on_after_phase1(hook: impl FnMut() + 'static) -> HookGuard {
        AFTER_PHASE1.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(hook));
        });
        HookGuard
    }

    pub(super) fn fire_after_phase1() {
        AFTER_PHASE1.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook();
            }
        });
    }
}

#[cfg(test)]
mod kib_stream_upgrade_concurrency_tests {
    use super::*;

    fn old_level_dir_and_cue_project(tag: &str) -> PathBuf {
        let project = regia_test_utils::unique_temp_dir(tag);
        let levels = project.join("assets/levels");
        let root = levels.join("hall.level.d");
        let mut scene = regia_scene::format::SceneFile::new();
        scene.entities.push(regia_scene::format::SceneEntity {
            guid: regia_core::id::Guid::from_u128(0xabc1),
            ..Default::default()
        });
        regia_scene::level_dir::write_level_dir(&root, &scene).expect("write level dir");
        // Downgrade `scene_format_version` in level.ron and every entity file so `--write` stages
        // and migrates the level directory.
        let old_ver = regia_scene::format::SCENE_FORMAT_VERSION - 1;
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "ron"))
        {
            let text = std::fs::read_to_string(entry.path()).expect("read level dir ron");
            if let Some(downgraded) =
                regia_core::version::rewrite_ron_version(&text, "scene_format_version", old_ver)
            {
                std::fs::write(entry.path(), downgraded).expect("write old level dir ron");
            }
        }
        std::fs::write(
            project.join("assets/intro.cue.ron"),
            "(version: 2, name: \"intro\", sounds: [])",
        )
        .expect("write old cue");
        project
    }

    /// Two concurrent `upgrade-project --write` runs on one project must not race or delete the
    /// first run's active staging directory: the second run refuses fail-closed with
    /// `upgrade_in_progress`, leaving the first run's stage intact, and after the first finishes a
    /// subsequent run succeeds.
    #[test]
    fn kib_stream_upgrade_concurrency_two_concurrent_writes_protect_active_stage_and_refuse_second() {
        let project = old_level_dir_and_cue_project("kib_upgrade_concurrent_writes");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let first_project = project.clone();
        let first = std::thread::spawn(move || {
            let _hook = test_hooks::on_after_phase1(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            });
            run_with(
                &UpgradeProjectArgs {
                    project: first_project,
                    write: true,
                    engine: None,
                    json: false,
                    backup: None,
                },
                &formats(),
            )
        });

        // Wait until the first run has staged the level directory and paused before phase 2.
        // If the first thread exited early with an error, `entered_rx.recv()` returns Err immediately.
        if entered_rx.recv().is_err() {
            let early = first.join().expect("first thread panicked");
            panic!("first --write exited before phase 1 stage hook: {early:?}");
        }
        let active_stages = stale_stage_dirs(&project);
        assert_eq!(
            active_stages.len(),
            1,
            "first run must hold an active staging dir during phase 1: {active_stages:?}"
        );

        let second = run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        );
        let stage_survived = active_stages[0].is_dir();

        // Always release the first run before asserting so a failing assertion never deadlocks.
        let _ = release_tx.send(());
        let first_result = first.join().expect("first thread panicked");

        let err = second
            .expect_err("a concurrent --write must be refused while another --write holds the project")
            .to_string();
        assert!(
            err.contains("upgrade_in_progress"),
            "concurrent refusal must carry upgrade_in_progress: {err}"
        );
        assert!(
            stage_survived,
            "refused concurrent --write must not delete the active staging directory"
        );
        first_result.expect("first --write must complete cleanly");

        // After the first run exits, the lock is released and a subsequent run succeeds cleanly.
        assert!(
            stale_stage_dirs(&project).is_empty(),
            "finished --write leaves no staging directories behind"
        );
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("subsequent --write succeeds once the first releases the lock");
        assert!(
            !project.join(UPGRADE_LOCK_FILE).exists(),
            "finished --write removes its lock file"
        );

        std::fs::remove_dir_all(&project).ok();
    }

    /// An independent OS lock on `.regia-upgrade.lock` (simulating another OS process, bypassing
    /// `ACTIVE_UPGRADE_LOCKS`) refuses `--write` with `upgrade_in_progress`, leaves files
    /// byte-identical, and allows `--write` once released.
    #[test]
    fn kib_stream_upgrade_concurrency_os_lock_refuses_second_run_and_recovers_after_release() {
        let project = old_level_dir_and_cue_project("kib_upgrade_os_lock");
        let cue_path = project.join("assets/intro.cue.ron");
        let before_bytes = std::fs::read(&cue_path).expect("read cue");

        let lock_path = project.join(UPGRADE_LOCK_FILE);
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("open lock file");
        holder.try_lock().expect("take independent OS lock");

        let err = run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: true,
                backup: None,
            },
            &formats(),
        )
        .expect_err("OS lock must refuse concurrent --write")
        .to_string();
        assert!(err.contains(UPGRADE_IN_PROGRESS_CODE), "{err}");
        assert_eq!(
            std::fs::read(&cue_path).expect("cue untouched"),
            before_bytes,
            "refused --write must leave every file byte-identical"
        );

        // Release the independent OS lock; the next `--write` must succeed and clean up.
        drop(holder);
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("--write succeeds after OS lock release");
        assert!(!lock_path.exists(), "lock file removed after clean --write");
        assert_ne!(
            std::fs::read(&cue_path).expect("migrated cue"),
            before_bytes,
            "cue migrated after lock release"
        );
        std::fs::remove_dir_all(&project).ok();
    }

    /// A failed `--write` (migration error in phase 1) rolls back and releases the write lock so
    /// the next `--write` is not wedged.
    #[test]
    fn kib_stream_upgrade_concurrency_failed_write_releases_lock_for_next_run() {
        let project = regia_test_utils::unique_temp_dir("kib_upgrade_rollback_unlock");
        let ui = project.join("assets/broken.ui.ron");
        std::fs::create_dir_all(ui.parent().expect("parent")).expect("assets");
        // The root version reads as 1, so the file is planned; the unknown field then fails its
        // migrator in phase 1.
        std::fs::write(&ui, "(version: 1, root: (naem: \"typo\"))").expect("broken ui");

        let failed = run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        );
        assert!(failed.is_err(), "a broken ui file must fail phase 1");
        assert!(
            !project.join(UPGRADE_LOCK_FILE).exists(),
            "rollback must release and remove the write lock"
        );

        // Fix the file and verify a subsequent `--write` acquires the lock and succeeds.
        std::fs::write(&ui, "(version: 1, root: ())").expect("fixed ui");
        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("subsequent --write succeeds after rollback");
        std::fs::remove_dir_all(&project).ok();
    }

    /// `upgrade_for_editor` takes the same project write lock before writing a source backup
    /// archive, so a concurrent call refuses with `upgrade_in_progress` without creating a
    /// redundant `.tar` archive beside the project.
    #[test]
    fn kib_stream_upgrade_concurrency_editor_upgrade_refuses_without_writing_backup_when_locked() {
        let top = regia_test_utils::unique_temp_dir("kib_upgrade_editor_lock");
        let project = top.join("game");
        std::fs::create_dir_all(project.join("assets")).expect("assets");
        std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Game\"\n").expect("manifest");
        std::fs::write(
            project.join("assets/intro.cue.ron"),
            "(version: 2, name: \"intro\", sounds: [])",
        )
        .expect("old cue");

        let held = UpgradeWriteLock::try_acquire(&project).expect("hold write lock");
        let err = upgrade_for_editor(&project, true)
            .expect_err("locked project must refuse upgrade_for_editor")
            .to_string();
        assert!(err.contains(UPGRADE_IN_PROGRESS_CODE), "{err}");
        let tars: Vec<_> = std::fs::read_dir(&top)
            .expect("read top")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "tar"))
            .collect();
        assert!(
            tars.is_empty(),
            "refused upgrade_for_editor must not create a backup archive: {tars:?}"
        );

        drop(held);
        let archive = upgrade_for_editor(&project, true)
            .expect("upgrade_for_editor succeeds once unlocked")
            .archive
            .expect("backup archive written");
        assert!(archive.is_file());
        std::fs::remove_dir_all(&top).ok();
    }

    /// Upgrading a v1 `.fpak` to v2 via `upgrade-project --write` publishes atomically: a
    /// `PakReader` opened before the upgrade keeps reading valid bytes on Unix, and a newly opened
    /// `PakReader` reads the published v2 pak with per-entry first-read integrity verification.
    #[test]
    fn kib_stream_upgrade_concurrency_atomic_pak_upgrade_retains_first_read_integrity() {
        let project = regia_test_utils::unique_temp_dir("kib_upgrade_atomic_pak");
        let pak_dir = project.join("assets");
        std::fs::create_dir_all(&pak_dir).expect("assets");
        let pak_path = pak_dir.join("bundle.fpak");

        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/pak/v1.fpak");
        std::fs::copy(&fixture, &pak_path).expect("copy v1 pak fixture");

        let probe = regia_asset::PakReader::open(&pak_path).expect("open v1 pak");
        assert_eq!(probe.version(), regia_asset::pak::FPAK_MIN_VERSION);
        let entry_id = probe
            .manifest()
            .first()
            .expect("v1 fixture has at least one manifest entry")
            .id;
        let expected_payload = probe.read_decompressed(entry_id).expect("read v1 entry");
        let entry_offset = probe.entry(entry_id).expect("entry").offset as usize;
        #[cfg(not(unix))]
        drop(probe);

        run_with(
            &UpgradeProjectArgs {
                project: project.clone(),
                write: true,
                engine: None,
                json: false,
                backup: None,
            },
            &formats(),
        )
        .expect("upgrade v1 pak to v2");

        #[cfg(unix)]
        {
            assert_eq!(probe.version(), regia_asset::pak::FPAK_MIN_VERSION);
            assert_eq!(
                probe
                    .read_decompressed(entry_id)
                    .expect("old open v1 reader intact"),
                expected_payload
            );
            drop(probe);
        }

        let new_reader = regia_asset::PakReader::open(&pak_path).expect("open upgraded v2 pak");
        assert_eq!(new_reader.version(), regia_asset::pak::FPAK_VERSION);
        assert_eq!(
            new_reader.read_decompressed(entry_id).expect("upgraded v2 read"),
            expected_payload
        );
        assert!(new_reader.entry_verified(entry_id));
        assert_eq!(new_reader.entry_hashes_computed(), 1);
        drop(new_reader);

        // Corrupt one stored byte of the entry in the upgraded v2 pak at the same length: first
        // read catches it with `pak_entry_corrupt`.
        let mut damaged = std::fs::read(&pak_path).expect("read v2");
        damaged[entry_offset] ^= 0x01;
        let damaged_len = damaged.len() as u64;
        let damaged_reader =
            regia_asset::PakReader::from_bytes(damaged, "damaged.fpak", damaged_len).expect("open damaged");
        let err = damaged_reader
            .read_decompressed(entry_id)
            .expect_err("same-length corruption in upgraded v2 pak must fail first read");
        assert!(
            err.to_string().contains(regia_asset::pak::PAK_ENTRY_CORRUPT),
            "{err}"
        );
        assert!(!damaged_reader.entry_verified(entry_id));

        std::fs::remove_dir_all(&project).ok();
    }

    /// Spec 146 (format batch 4, ADR-16641): the five crowd formats at v1 are listed up to date and left byte for
    /// byte by `--write`; a v1 file that does not load and any other version are refused.
    #[test]
    fn upgrade_project_recognizes_crowd_files_v1() {
        let formats = formats();
        let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus");
        let dir = regia_test_utils::unique_temp_dir("upgrade-crowds");
        std::fs::create_dir_all(dir.join("crowds")).expect("crowds dir");
        let mut expected = Vec::new();
        for (name, suffix) in [
            ("crowd-archetype", ".crowdarchetype.ron"),
            ("crowd-bake", ".crowdbake.bin"),
            ("crowd-brain", ".crowdbrain.ron"),
            ("crowd-motion-tree", ".motiontree.ron"),
            ("crowd-place", ".crowdplace.ron"),
        ] {
            let row = formats.iter().find(|f| f.name == name).expect(name);
            assert_eq!((row.suffixes, row.current), ([suffix].as_slice(), 1), "{name}");
            let bytes = std::fs::read(corpus.join(name).join(format!("v1{suffix}"))).expect(name);
            assert_eq!((row.migrate)(&bytes, 1).expect(name), bytes, "{name}");
            let err = (row.migrate)(&bytes, 2).expect_err(name);
            assert!(err.contains(&format!("no migrator from {name} v2")), "{err}");
            let half = &bytes[..bytes.len() / 2];
            assert!((row.migrate)(half, 1).is_err(), "{name}: half a file is refused");
            let file = format!("crowds/a{suffix}");
            std::fs::write(dir.join(&file), &bytes).expect(name);
            expected.push((name, file, bytes));
        }
        let plan = plan_with(&dir, &formats).expect("plan");
        for (name, file, _) in &expected {
            let rows: Vec<_> = plan.iter().filter(|p| p.format == *name).collect();
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!(rows[0].path.to_string_lossy().replace('\\', "/"), *file);
            assert_eq!(
                (rows[0].found, rows[0].status().as_str()),
                (1, "up to date"),
                "{name}"
            );
        }
        let args = UpgradeProjectArgs {
            project: dir.clone(),
            write: true,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &formats).expect("--write with current crowd files");
        for (name, file, bytes) in &expected {
            assert_eq!(&std::fs::read(dir.join(file)).expect(name), bytes, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod geometry_graph_tests {
    use super::*;
    #[test]
    fn upgrade_project_geometry_graph_preserves_all_nodes_and_is_idempotent() {
        let mut raw =
            serde_json::to_value(regia_gen::geometry_graph::Graph::scattered_rocks()).expect("graph");
        raw["version"] = 0.into();
        let bytes = serde_json::to_vec(&raw).expect("old graph");
        let registry = formats();
        let format = registry
            .iter()
            .find(|f| f.name == "geometry-graph")
            .expect("registered");
        assert_eq!(geometry_graph_version(&bytes).expect("version"), Some(0));
        let migrated = (format.migrate)(&bytes, 0).expect("migrate");
        assert_eq!(geometry_graph_version(&migrated).expect("version"), Some(1));
        assert_eq!(migrated, (format.migrate)(&migrated, 1).expect("idempotent"));
        let graph =
            regia_gen::geometry_graph::Graph::from_json(std::str::from_utf8(&migrated).expect("utf8"))
                .expect("graph");
        assert_eq!(graph, regia_gen::geometry_graph::Graph::scattered_rocks());
    }

    #[test]
    fn upgrade_project_geometry_graph_dry_run_write_and_backup() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-geometry-graph");
        let path = dir.join("rocks.geonodes.json");
        let mut raw =
            serde_json::to_value(regia_gen::geometry_graph::Graph::scattered_rocks()).expect("graph");
        raw["version"] = 0.into();
        let original = serde_json::to_vec(&raw).expect("json");
        regia_procgen::pgout::write_atomic(&path, &original).expect("write prototype");
        let registry = formats();
        let plan = plan_with(&dir, &registry).expect("plan");
        assert!(
            plan.iter()
                .any(|row| row.format == "geometry-graph" && row.found == 0)
        );
        let mut args = UpgradeProjectArgs {
            project: dir.clone(),
            write: false,
            engine: None,
            json: false,
            backup: None,
        };
        run_with(&args, &registry).expect("dry run");
        assert_eq!(std::fs::read(&path).expect("unchanged"), original);
        args.write = true;
        run_with(&args, &registry).expect("write migration");
        assert_eq!(
            std::fs::read(dir.join("rocks.geonodes.json.bak")).expect("backup"),
            original
        );
        let migrated = std::fs::read(&path).expect("migrated");
        assert_eq!(geometry_graph_version(&migrated).expect("version"), Some(1));
        run_with(&args, &registry).expect("second run");
        assert_eq!(std::fs::read(&path).expect("unchanged second run"), migrated);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[cfg(test)]
mod gaussian_splat_tests {
    use super::*;
    #[test]
    fn gaussian_splat_upgrade_registry_validates_current_and_refuses_unknown_versions() {
        use regia_asset::gaussian_splats::{GaussianSplat, SplatAsset};
        let bytes = SplatAsset::new(0, vec![GaussianSplat::default()])
            .expect("valid test fixture")
            .encode()
            .expect("valid test fixture");
        let formats = formats();
        let format = formats
            .iter()
            .find(|f| f.name == "gaussian-splat")
            .expect("valid test fixture");
        assert_eq!(format.current, 1);
        assert_eq!(format.suffixes, &[".gsplat"]);
        assert_eq!(read_version(format, &bytes).expect("valid test fixture"), Some(1));
        assert_eq!((format.migrate)(&bytes, 1).expect("valid test fixture"), bytes);
        let mut future = bytes.clone();
        future[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            read_version(format, &future).expect("valid test fixture"),
            Some(2)
        );
        assert!((format.migrate)(&future, 2).is_err());
        assert!((format.migrate)(&bytes, 0).is_err());
        let mut corrupt = bytes;
        *corrupt.last_mut().expect("valid test fixture") ^= 1;
        assert!(read_version(format, &corrupt).is_err());
    }
}
