// SPDX-License-Identifier: MPL-2.0
//! `regia upgrade-project` over the old-bytes format corpus (ADR-2743, `docs/specs/12-assets.md` § 4a).
//!
//! Copies every older-version fixture of `crates/regia_agent/tests/fixtures/format-corpus/` into one project and
//! checks that the dry run reports what the real run does, that every file reaches its format's current version,
//! and that a second run changes no byte. A corpus file the command does not recognize is listed in
//! `NOT_HANDLED` with the reason; an unlisted one fails the test.

#[path = "../../regia_agent/tests/format_corpus_support/mod.rs"]
mod format_corpus_support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use format_corpus_support::{corpus_dir, load_all_indexes};
use regia_test_utils::unique_temp_dir;
use serde_json::Value;

/// Corpus formats `upgrade-project` does not read, with the reason.
const NOT_HANDLED: &[(&str, &str)] = &[
    (
        "physics-layers",
        "config/physics.ron: the runtime and the editor read v1 (no version field) and migrate it in memory with each id equal to its old index, and the editor's first matrix edit writes v2 (ADR-10531); the `upgrade-project` row is owed to the format batch 3 freeze (lane v08-phys-layer-stable-ids did not own upgrade_project.rs)",
    ),
    (
        "post-volume",
        "a reflected component inside .level.ron / .prefab.ron: the scene loader runs its migrate(); upgrade-project rewrites only the scene's own version",
    ),
    (
        "procgen-generator",
        "a reflected component inside .level.ron / .prefab.ron: the scene loader runs its migrate(); upgrade-project rewrites only the scene's own version",
    ),
    (
        "procgen-painted-points",
        "a reflected component stored inside .level.ron / .prefab.ron and level dirs, never a file of its own: upgrade-project migrates it there (upgrade_components, ADR-7215; unit test painted_points_v1_upgrade_to_v2_with_yaw_zero); the corpus fixture is the bare component value",
    ),
    (
        "lobby-keys",
        "lobby platform data (the Steam or hub lobby's key-value map), never a project file, so the ADR-2316 sweep gave it no upgrade-project entry; a v1 lobby reads unchanged under v2 (two optional keys, ADR-8897; integ-v07b ADR-10076)",
    ),
    (
        "nav-cell",
        "the cooked nav cell is not a standalone file (bytes inside a cell blob), so the ADR-2316 sweep gave it no upgrade-project entry",
    ),
    (
        "gpu-mesh",
        "a pak entry only (desktop paks; the cooked cache keeps the compact mesh), never a project file: v1, v2 and v3 entries still load (GpuMeshView::parse, gpu_mesh_migration_sources) and the next cook writes v4; the loader's migrate-and-reencode is checked by format_corpus (ADR-10080, ADR-16579, ADR-15400, ADR-16983)",
    ),
    (
        "detlog",
        "a recording, not project content: version 1 reads with no start save and is not rewritten; `regia match upgrade` rewrites one match save, not an input log (ADR-10372)",
    ),
    (
        "feel-recording",
        "a run output, not project content: a `.feelrec` is captured from a play session and compared against another run, then thrown away or kept as a test fixture; v1 is the first version and the parser refuses any other (ADR-14443)",
    ),
    (
        "feel-tolerance",
        "a test input read by the caller of `regia_feel::compare`, not engine-loaded project content; v1 is the first version and the loader refuses any other before decoding, so there is nothing to migrate yet (ADR-14443)",
    ),
    (
        "level-dir",
        "a directory format (<name>.level.d/ holding level.ron and entities/*.ron), upgraded via plan_level_dirs rather than the single-file format table; covered by upgrade_project unit tests and upgrade_project_upgrades_level_dir_v1_to_v2 (ADR-14432)",
    ),
    (
        "physrec",
        "a play capture, not project content: a `.physrec` is written from a recording and opened on another machine with no project; v1 is the first version and the reader refuses any other before the frames, so there is nothing to migrate (ADR-15324)",
    ),
    (
        "handoff-route",
        "live handoff network payloads, never project files; the reader and migrate_handoff_route_payload migrate v1 direct routes in memory (ADR-16153)",
    ),
    (
        "regiabundle",
        "a transfer file a player shares between devices, never project content; v1 is the first version and the reader refuses any other before the manifest, so there is nothing to migrate (ADR-16560)",
    ),
];

/// Formats upgrade-project owns by whole file name, not by suffix (`"/input_overrides.ron"`): the fixture goes into
/// its own folder under that name.
const WHOLE_NAME: &[(&str, &str)] = &[
    ("input-overrides", "input_overrides.ron"),
    ("server-toml", "server.toml"),
    ("bans", "bans.ron"),
    ("net-settings", "net.ron"),
    // `luamod.ron` v2 (ADR-16075) made `luamod/v1.ron` an old fixture.
    ("luamod", "luamod.ron"),
    ("launch-profiles", "launch_profiles.ron"),
    // `config/audio.ron` (ADR-8354): the versionless v0 shape v0.5.0 shipped upgrades to v1.
    ("audio-buses", "audio.ron"),
    // `config/audio_graph.ron` (dsp-graph, ADR-10313): upgrade-project owns the whole file name `/audio_graph.ron`.
    ("dsp-graph", "audio_graph.ron"),
    ("release-chunks", "release-chunks.json"),
    ("hub-toml", "hub.toml"),
    // `<kit>/kit.json` (kit-manifest, now v2): upgrade-project owns it by whole name (ADR-10756).
    ("kit-manifest", "kit.json"),
    // `config/source_lint.ron` v1 -> v2 (ADR-13212): upgrade-project owns it by whole name.
    ("source-lint", "source_lint.ron"),
    // `.regia/editor_view.ron` v1 -> v2 (ADR-12507): upgrade-project owns `/editor_view.ron` by whole name.
    ("editor-view-state", "editor_view.ron"),
    // `editor_keymap.ron` v1 -> v2 (ADR-16754): upgrade-project owns `/editor_keymap.ron` by whole name.
    ("editor-keymap", "editor_keymap.ron"),
    // `.regia/history/markers.ron` v1 (ADR-16448): upgrade-project owns `/markers.ron` by whole name.
    ("history-markers", "markers.ron"),
    // `config/foliage.ron` (foliage-config, spec 141, ADR-10994): upgrade-project owns `/foliage.ron` by whole name.
    ("foliage-config", "foliage.ron"),
    // `asset_collections.ron` v1 -> v2 (ADR-14936) and `content-manifest.ron` v1 -> v2 (ADR-14077): upgrade-project
    // owns both by whole name (`content-manifest.adopted.ron` stays unclaimed).
    ("asset-collections", "asset_collections.ron"),
    ("content-manifest", "content-manifest.ron"),
    // `config/validation.ron` v1 -> v2 (ADR-16449) and `config/weather.ron` v1 -> v2 (ADR-16458): upgrade-project
    // owns both by whole name.
    ("validation", "validation.ron"),
    ("weather", "weather.ron"),
];

/// Formats upgrade-project classifies by a compound suffix that a blessed fixture name (`v<N>.ron`, as the corpus
/// bless step writes it) does not carry: every fixture of the format is placed as `<format>_v<N>.<suffix>`.
const SUFFIX: &[(&str, &str)] = &[
    ("camera", "camera.ron"),
    ("terrain-layers", "terrain.layers.ron"),
    ("bt", "bt.ron"),
    ("decal", "decal.ron"),
    // `cue/v3.ron` was the current fixture until v4 (ADR-16443).
    ("cue", "cue.ron"),
    // `v3.ron` was the current fixture until v5 (ADR-2948); an old one keeps the `.seq.ron` the command reads.
    ("sequence", "seq.ron"),
    // The current fixtures were blessed as `v<N>.ron` / `v<N>.json`; the command reads `.ui.ron` and `.rprof.json`
    // (the v11 and profile-capture v2 bumps made `ui/v10.ron` and `profile-capture/v1.json` old fixtures; ADR-7422).
    ("ui", "ui.ron"),
    ("profile-capture", "rprof.json"),
    // Fixtures named `vN.ron` / `vN.bin` (ADR-7346 (3)): the project files keep their real suffixes.
    ("vfx", "vfx.ron"),
    ("audiopatch", "audiopatch.ron"),
    ("vehicle-audio", "vehicleaudio.ron"),
    ("pgout", "pgout"),
    // The editor's dock layouts (ADR-7902): `v1.ron` is placed as `editor-layout_v1.editor_layout.ron`, a named
    // layout's suffix.
    ("editor-layout", "editor_layout.ron"),
    // `.formation.ron` (ADR-8358): the corpus file is `v1.ron`.
    ("ai-formation", "formation.ron"),
    // ADR-7819 made `meta/v1.ron` an old fixture; the command reads sidecars by `.meta` and needs no sibling source
    // file (ADR-8580).
    ("meta", "meta"),
    // The v0.6 bumps of matfunc (v4), matgraph (v5) and theme (v2) made `matfunc/v3.ron`, `matgraph/v4.ron` and
    // `theme/v1.ron` old fixtures (ADR-8580).
    ("matfunc", "matfunc.ron"),
    ("matgraph", "matgraph.ron"),
    ("theme", "theme.ron"),
    // `aircraft/v1.ron` was the current fixture until v2 (ADR-16843).
    ("aircraft", "aircraft.ron"),
    // Rows for format bumps not yet in `format-hashes.ron` (ADR-8580): each one's old fixture is `v<N>.ron` / `v<N>.bin`. Harmless
    // while every fixture of the format is current (populate places only older ones).
    ("shots", "shots.ron"),
    ("uisettings", "uisettings.ron"),
    ("terrain-editlayers", "terrain.editlayers"),
    ("retarget", "retarget.ron"),
    ("netprofile", "netprofile.ron"),
    // `.detutility.ron` (gap AI-7): the corpus file is `v1.ron`.
    ("ai-det-utility", "detutility.ron"),
    // The det line's v4 (chain IK, stride warp) made `animgraph/v3.ron` an old fixture.
    ("animgraph", "animgraph.ron"),
    // The cooked mesh layers (ADR-8816): `v1.bin` (v0.6.0) is placed as `<name>.meshlayers`, the suffix the
    // command reads; v2 stores fixed-width counts behind a hashed head. Version 3 (ADR-10407) adds the
    // packed support pages; `v1.bin` and `v2.bin` both upgrade.
    ("terrain-mesh-layers-cooked", "meshlayers"),
    // `.meshlayers.ron` v2 (ADR-10408) made `terrain-mesh-layers/v1.ron` an old fixture. The
    // passages fixture is already at v2, so it is not placed.
    ("terrain-mesh-layers", "meshlayers.ron"),
    // Format batch 2 (ADR-8900): `.logic.ron` v2 and `.uianim.ron` v2 made `logic/v1.ron` and `uianim/v1.ron` old
    // fixtures.
    ("logic", "logic.ron"),
    ("uianim", "uianim.ron"),
    // `.gait.ron` (gap G7): the corpus file is `v1.ron`.
    ("gait", "gait.ron"),
    // Scene 14 (TerrainMap spacing, ADR-10079) made `scene/v13.ron`, blessed under the bare `.ron` name, an old
    // fixture; the command reads levels by `.level.ron` (ADR-10183). The older `v<N>.level.ron` fixtures keep it.
    ("scene", "level.ron"),
    // `.playlist.ron` v2 (format batch 2, ADR-10064) made `playlist-ron/v1.ron` an old fixture (ADR-10183).
    ("playlist-ron", "playlist.ron"),
    // Format batch 3 (ADR-10405): the v0.7.0 hash file still says soft v1, so this suffix is
    // unused until `check-formats --update` makes v1 an old fixture. The command reads `.soft.ron`.
    ("soft", "soft.ron"),
    // The same for `luastate` v1 → v2: the command reads a standalone blob by `.luastate`.
    ("luastate", "luastate"),
    // `.sight.ron` (fog-sight). Absent from format-hashes.ron until `check-formats --update` runs.
    ("fog-sight", "sight.ron"),
    // `.goap.ron` (gap BA-1): the corpus file is `v1.ron`.
    ("ai-goap", "goap.ron"),
    // `.riggraph.ron` (spec 104, format batch 3): the corpus file is `v1.ron`; a later version makes it an old
    // fixture, placed under the suffix the command reads.
    ("rig-graph", "riggraph.ron"),
    // ADR-10756: formats whose current version is past v1/v2; each old fixture is placed under the suffix the
    // command classifies by.
    ("matinst", "matinst.ron"),
    ("scatter", "scatter.ron"),
    ("rules-ron", "rules.ron"),
    ("terrain-overview", "overview.json"),
    // `.model.ron` (modeling-document, ADR-10789): only v1 exists, so nothing is placed until a v2.
    ("modeling-document", "model.ron"),
    // `.netdemoset.ron` (netdemo-set, spec 103 § 15.2, ADR-10868, format batch 3): only v1 exists; a later version
    // makes it an old fixture, placed under the suffix the command reads.
    ("netdemo-set", "netdemoset.ron"),
    // Binary recording fixtures keep `.bin` in the corpus, but project recordings use `.netdemo`.
    // v2 makes v1 an old fixture that must reach the real migrator (ADR-10903).
    ("netdemo", "netdemo"),
    // `.plantdyn.ron` / `.plantdyn.bin` (spec 141, ADR-10974, format batch 4): only v1 exists, so nothing is placed
    // until a v2; an older fixture then goes under the suffix the command reads.
    ("plantdyn-ron", "plantdyn.ron"),
    ("plantdyn-bin", "plantdyn.bin"),
    // `.render_job.ron` v5 (ADR-17263) made `render-job/v4.ron`, blessed under the bare `.ron` name, an old fixture;
    // the command reads jobs by `.render_job.ron`. The older fixtures already carry that suffix.
    ("render-job", "render_job.ron"),
    // `.animedit.ron` v2 and `.tilemap.ron` v3 (ADR-12509): older fixtures (`v1.ron`, `v2.ron`)
    // carry bare `.ron` names and must be placed under the compound suffixes upgrade-project reads.
    ("animedit", "animedit.ron"),
    ("tilemap", "tilemap.ron"),
    // `.variant.ron` and `.levelvariant.ron` v1 -> v2 (ADR-12507 (6a)): older fixtures carry bare `.ron` names.
    ("prefab-variant", "variant.ron"),
    ("level-variant", "levelvariant.ron"),
    // Format batch 3 & 4 (ADR-14432): `.statetree.ron` v2 and `.drivers.ron` v1 fixtures carry bare
    // `v<N>.ron` names, and new batch-4 families `.matparams.ron` / `.matlayer.ron` register their suffixes.
    ("statetree", "statetree.ron"),
    ("drivers", "drivers.ron"),
    ("matparams", "matparams.ron"),
    ("matlayer", "matlayer.ron"),
    // `.material.ron` v7 -> v8 -> v9 (ADR-14859, ADR-15797), `.spring.ron` v2, `.motiondb.ron` v3.
    ("material", "material.ron"),
    ("spring", "spring.ron"),
    ("motiondb", "motiondb.ron"),
    ("render-queue", "render_queue.ron"),
    ("corridor", "corridor.ron"),
    // `heightfield.raster.json` v1 -> v2 (ADR-16594): `terrain-raster-descriptor/v1.json` carries a bare
    // `.json` name and must land under `.raster.json` so `upgrade-project` classifies and migrates it.
    ("terrain-raster-descriptor", "raster.json"),
    ("crowd-brain", "crowdbrain.ron"),
    ("crowd-motion-tree", "motiontree.ron"),
    ("crowd-place", "crowdplace.ron"),
    ("crowd-archetype", "crowdarchetype.ron"),
    ("crowd-bake", "crowdbake.bin"),
    // `.groom.ron` (hair groom format v1, format batch 4; ADR-15803): only v1 exists at baseline.
    ("groom", "groom.ron"),
    // `.atlas.ron` v2 (filter and normal images) made `atlas/v1.ron`, blessed under the bare `.ron` name, an old fixture.
    ("atlas", "atlas.ron"),
    ("gaussian-splat", "gsplat"),
    ("webvg-pack", "vgpack"),
    ("voxel-field", "voxfield"),
    // `<take stem>.take.json` (ADR-16647): only v1 exists, so nothing is placed until a v2.
    ("take-record", "take.json"),
    // `hlod-voxels/v1.bin` is already a cooked envelope (FCKD). v2 made that fixture old. Copy the
    // bytes unchanged under `.fckd`, the suffix the probe classifies. A second cooked header would
    // hide the table from the probe.
    ("hlod-voxels", "fckd"),
];

/// Formats whose corpus fixture is the bare payload of a cooked `.fckd` file (the cook writes no standalone file):
/// the fixture is wrapped in a cooked header of this type path and placed as `<format>_v<N>.fckd`.
const COOKED_PAYLOAD: &[(&str, &str)] = &[
    ("voxel-far", regia::render::visbuffer::VOXEL_FAR_TYPE_PATH),
    // ADR-7817: cooked motion databases v1 and v2 upgrade to v3.
    (
        "motiondb-cooked",
        regia_animation::motion_matching::MOTION_DATABASE_TYPE_PATH,
    ),
    // ADR-8024: cooked terrain indexes v1 upgrade to v2.
    ("terrain-index", regia_terrain::stream::TERRAIN_INDEX_TYPE_PATH),
    // Cooked models v1 (no node table) upgrade to v2; the corpus fixture is the bare `model` payload.
    ("cooked-model", "regia_asset::CookedModel"),
    // ADR-13582: cooked model prefabs (`prefab/model` sub-asset) are wrapped in `.fckd`.
    ("model-prefab", regia_asset::MODEL_PREFAB_TYPE_PATH),
];

/// `payload` in a cooked file of `type_path`, with a fixed asset id so every run writes the same bytes.
fn cooked_file(type_path: &str, payload: &[u8]) -> Vec<u8> {
    let header = regia_asset::CookedHeader {
        format_version: regia_asset::COOKED_FORMAT_VERSION,
        type_tag: regia_core::id::TypePathHash::of(type_path),
        asset_id: regia_asset::AssetId(regia_core::id::Guid::from_u128(
            0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100,
        )),
        importer_version: 1,
        dependencies: vec![],
        payload_len: payload.len() as u64,
    };
    regia_asset::encode_cooked_file(&header, payload).expect("wrap the payload in a cooked file")
}

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("spawn the regia binary")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn plan(project: &Path, write: bool) -> Value {
    let mut args = vec![
        "upgrade-project",
        "--project",
        project.to_str().expect("UTF-8"),
        "--json",
    ];
    if write {
        args.push("--write");
    }
    let out = regia(&args);
    assert!(out.status.success(), "upgrade-project failed: {}", stderr(&out));
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(&out.stdout)))
}

/// Every non-backup file of the project: relative path → bytes.
fn snapshot(project: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut all = BTreeMap::new();
    let mut stack = vec![project.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read the project").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_none_or(|e| e != "bak") {
                let rel = path.strip_prefix(project).expect("inside the project");
                all.insert(
                    rel.to_string_lossy().replace('\\', "/"),
                    std::fs::read(&path).expect("read"),
                );
            }
        }
    }
    all
}

/// The version each format is at now (`docs/formats/format-hashes.ron`).
fn current_versions() -> BTreeMap<String, u32> {
    #[derive(serde::Deserialize)]
    struct Hashes {
        formats: BTreeMap<String, Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        version: u32,
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/formats/format-hashes.ron");
    let text = std::fs::read_to_string(&path).expect("read format-hashes.ron");
    let hashes: Hashes = ron::from_str(&text).expect("parse format-hashes.ron");
    hashes.formats.into_iter().map(|(k, v)| (k, v.version)).collect()
}

/// Places one corpus fixture of `format` in `project` under the name upgrade-project classifies it by
/// (`<format>_v<N>.<suffix>`, or `<format>_v<N>/<whole name>`); returns that project path.
fn place(project: &Path, format: &str, entry: &format_corpus_support::Entry) -> String {
    // `v3.material.ron` → `material_v3.material.ron`: keep the suffix the command classifies by.
    let cooked = COOKED_PAYLOAD.iter().find(|(f, _)| *f == format);
    let suffix = match (SUFFIX.iter().find(|(f, _)| *f == format), cooked) {
        (Some((_, suffix)), _) => suffix,
        (None, Some(_)) => "fckd",
        (None, None) => entry.file.split_once('.').map_or("", |(_, rest)| rest),
    };
    let name = match WHOLE_NAME.iter().find(|(f, _)| *f == format) {
        Some((_, whole)) => format!("{format}_v{}/{whole}", entry.version),
        None => format!("{format}_v{}.{suffix}", entry.version),
    };
    let from: PathBuf = corpus_dir().join(format).join(&entry.file);
    let to = project.join(&name);
    std::fs::create_dir_all(to.parent().expect("a parent")).expect("create the folder");
    let bytes = std::fs::read(&from).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
    let bytes = match cooked {
        Some((_, type_path)) => cooked_file(type_path, &bytes),
        None => bytes,
    };
    std::fs::write(&to, bytes).unwrap_or_else(|e| panic!("{}: {e}", to.display()));
    name
}

/// `dsp-graph` is registered as the whole file name `/audio_graph.ron` (`owns_name` accepts
/// `audio_graph.ron` and rejects `dsp-graph_v1.audio_graph.ron`). An older corpus fixture has to
/// land in a folder under that name, the way `audio-buses` lands as `audio.ron`. The SUFFIX row
/// writes `dsp-graph_v1.audio_graph.ron`, which the upgrade-project walker does not classify, so
/// the v2 sweep would report the fixture as unrecognized.
#[test]
fn an_older_dsp_graph_fixture_lands_on_the_whole_file_name() {
    let project = unique_temp_dir("dsp-graph-place");
    let entry = format_corpus_support::Entry {
        version: 1,
        file: "v1.ron".into(),
        origin: "review placement check".into(),
        exercises: "the whole file name upgrade-project owns".into(),
    };
    let name = place(&project, "dsp-graph", &entry);
    let _ = std::fs::remove_dir_all(&project);
    let file_name = std::path::Path::new(&name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    assert_eq!(
        file_name, "audio_graph.ron",
        "place wrote {name}; `/audio_graph.ron` owns only the exact file name audio_graph.ron. \
         Move dsp-graph from SUFFIX to WHOLE_NAME (beside audio-buses)."
    );
}

/// Copies the older fixtures into `project` as `<format>_v<N>.<suffix>`; returns project path → (format, version).
fn populate(project: &Path) -> BTreeMap<String, (String, u32)> {
    let current = current_versions();
    let mut placed = BTreeMap::new();
    for (format, entries) in load_all_indexes() {
        // A format that `format-hashes.ron` does not name yet.
        // `cargo xtask check-formats --update` adds the row; the dedicated tests below cover its
        // upgrade-project row until then. Once the row exists, this sweep places every older fixture.
        let Some(&now) = current.get(&format) else {
            continue;
        };
        for entry in entries.iter().filter(|e| e.version < now) {
            let name = place(project, &format, entry);
            placed.insert(name, (format.clone(), entry.version));
        }
    }
    placed
}

#[test]
fn upgrade_project_brings_every_old_fixture_to_the_current_version() {
    let project = unique_temp_dir("format_corpus_upgrade");
    let placed = populate(&project);
    assert!(!placed.is_empty(), "no older fixtures in the corpus");

    // The dry run: what the command would do, and nothing written.
    let before = snapshot(&project);
    let dry = plan(&project, false);
    assert_eq!(snapshot(&project), before, "the dry run wrote something");
    let files = dry["files"].as_array().expect("files");
    let mut would_migrate = Vec::new();
    let mut unhandled = Vec::new();
    for (name, (format, version)) in &placed {
        match files
            .iter()
            .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(name.as_str())))
        {
            None => unhandled.push(format!("{name} ({format} v{version})")),
            Some(f) => {
                assert_eq!(f["status"], "migrate", "{name}: dry run says {f}");
                assert_eq!(
                    f["found"], *version,
                    "{name}: dry run read the wrong version: {f}"
                );
                would_migrate.push(name.clone());
            }
        }
    }
    let unexpected: Vec<&String> = unhandled
        .iter()
        .filter(|u| !NOT_HANDLED.iter().any(|(f, _)| u.contains(&format!("({f} v"))))
        .collect();
    assert!(
        unexpected.is_empty(),
        "upgrade-project does not recognize these corpus files (fix it or list them in NOT_HANDLED): {unexpected:?}"
    );

    // The real run changes exactly the files the dry run named.
    let written = plan(&project, true);
    assert_eq!(written["ok"], true);
    let after = snapshot(&project);
    let mut changed: Vec<String> = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(v))
        .map(|(k, _)| k.clone())
        .collect();
    changed.sort();
    would_migrate.sort();
    assert_eq!(
        changed, would_migrate,
        "the real run changed other files than the dry run reported"
    );

    // Every file is at its current version now, and the originals are kept as backups.
    let check = plan(&project, false);
    for f in check["files"].as_array().expect("files") {
        assert_eq!(f["status"], "current", "after --write: {f}");
    }
    for name in &would_migrate {
        let bak = project.join(format!("{name}.bak"));
        assert_eq!(
            std::fs::read(&bak).expect("a backup"),
            before[name],
            "{name}: the backup is not the original"
        );
    }

    // A second run changes no byte.
    let again = plan(&project, true);
    assert_eq!(again["ok"], true);
    assert_eq!(snapshot(&project), after, "a second --write changed bytes");
    let _ = std::fs::remove_dir_all(&project);
}

/// The gap audit named `.uianim.ron`: upgrade-project reads it, and a current file is left alone. Since format
/// batch 2 (ADR-8900) the current fixture is `uianim/v2.ron`; the v1 one is planned for migration.
#[test]
fn upgrade_project_reads_uianim_files() {
    let project = unique_temp_dir("format_corpus_uianim");
    std::fs::copy(
        corpus_dir().join("uianim/v2.ron"),
        project.join("menu.uianim.ron"),
    )
    .expect("copy the fixture");
    let before = snapshot(&project);
    let dry = plan(&project, false);
    let files = dry["files"].as_array().expect("files");
    let entry = files
        .iter()
        .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with("menu.uianim.ron")))
        .expect("upgrade-project lists the .uianim.ron file");
    assert_eq!(entry["format"], "uianim");
    assert_eq!(entry["status"], "current", "{entry}");
    let _ = plan(&project, true);
    assert_eq!(snapshot(&project), before, "a current .uianim.ron was rewritten");
    std::fs::copy(corpus_dir().join("uianim/v1.ron"), project.join("old.uianim.ron"))
        .expect("copy the v1 fixture");
    let dry = plan(&project, false);
    let old = dry["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with("old.uianim.ron")))
        .cloned()
        .expect("upgrade-project lists the v1 file");
    assert_eq!(old["status"], "migrate", "{old}");
    let _ = std::fs::remove_dir_all(&project);
}

/// A partner game CONTENT_050 (ADR-7978): every older terrain-layers corpus fixture stored under the plain per-map name
/// `maps/<map>/textures/terrain.layers.ron` (and a mixed-case `Terrain.Layers.ron`), the names the cook and the live
/// loader take as a layer stack, is planned as `terrain-layers` at its version, reaches the current version under
/// `--write` with a `.bak` of the original bytes, and a second run changes no byte.
#[test]
fn upgrade_project_migrates_terrain_layers_under_the_names_the_cook_accepts() {
    let project = unique_temp_dir("format_corpus_terrain_plain_name");
    let now = current_versions()["terrain-layers"];
    let entries = load_all_indexes()
        .remove("terrain-layers")
        .expect("terrain-layers is in the corpus");
    let mut placed = BTreeMap::new();
    for entry in entries.iter().filter(|e| e.version < now) {
        let bytes =
            std::fs::read(corpus_dir().join("terrain-layers").join(&entry.file)).expect("read the fixture");
        for name in [
            format!("maps/map_v{}/textures/terrain.layers.ron", entry.version),
            format!("maps/map_v{}/Terrain.Layers.ron", entry.version),
        ] {
            let to = project.join(&name);
            // The engine's own readers take this name as a terrain layer stack.
            assert!(
                !regia_asset_pipeline::discover_terrains(std::slice::from_ref(&to)).is_empty(),
                "{name}: the cook does not discover it"
            );
            assert_eq!(
                regia_asset::SourceKind::of(&to),
                regia_asset::SourceKind::TerrainLayers,
                "{name}: the live loader does not classify it as terrain layers"
            );
            std::fs::create_dir_all(to.parent().expect("a parent")).expect("create the folder");
            std::fs::write(&to, &bytes).expect("place the fixture");
            placed.insert(name, entry.version);
        }
    }
    assert!(
        placed.len() >= 2,
        "no older terrain-layers fixtures in the corpus"
    );

    let before = snapshot(&project);
    let dry = plan(&project, false);
    let files = dry["files"].as_array().expect("files");
    for (name, version) in &placed {
        let f = files
            .iter()
            .find(|f| {
                f["path"]
                    .as_str()
                    .is_some_and(|p| p.replace('\\', "/").ends_with(name.as_str()))
            })
            .unwrap_or_else(|| panic!("upgrade-project does not list {name} (v{version}): {dry}"));
        assert_eq!(f["format"], "terrain-layers", "{name}: {f}");
        assert_eq!(f["status"], "migrate", "{name}: {f}");
        assert_eq!(f["found"], *version, "{name}: {f}");
    }

    let written = plan(&project, true);
    assert_eq!(written["ok"], true);
    for name in placed.keys() {
        let text = std::fs::read_to_string(project.join(name)).expect("read the migrated file");
        let layers = regia_terrain::TerrainLayers::from_ron(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            !layers.layers.is_empty(),
            "{name}: the migrated stack lost its layers"
        );
        assert_eq!(
            std::fs::read(project.join(format!("{name}.bak"))).expect("a backup"),
            before[name],
            "{name}: the backup is not the original"
        );
    }
    let check = plan(&project, false);
    for f in check["files"].as_array().expect("files") {
        assert_eq!(f["status"], "current", "after --write: {f}");
    }
    let after = snapshot(&project);
    let again = plan(&project, true);
    assert_eq!(again["ok"], true);
    assert_eq!(snapshot(&project), after, "a second --write changed bytes");
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-7819 / ADR-8580 / ADR-10405 / ADR-10569 / ADR-14068: the corpus's v1 `.meta` sidecar (no `lossless_clips`
/// key) upgrades to the current version (v4) with only its version number rewritten, every other byte kept; no sibling
/// source file is needed.
#[test]
fn the_v1_meta_fixture_upgrades_to_v4_by_bytes() {
    let project = unique_temp_dir("format_corpus_meta_v1");
    let v1 = std::fs::read(corpus_dir().join("meta/v1.ron")).expect("read the v1 fixture");
    let meta = project.join("DamagedHelmet.glb.meta");
    std::fs::write(&meta, &v1).expect("place the fixture");
    let dry = plan(&project, false);
    let entry = dry["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|f| {
            f["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("DamagedHelmet.glb.meta"))
        })
        .cloned()
        .expect("upgrade-project lists the .meta sidecar");
    assert_eq!(entry["format"], "meta", "{entry}");
    assert_eq!(entry["status"], "migrate", "{entry}");
    assert_eq!(entry["found"], 1, "{entry}");
    // The fixture walks every step to the current version. None of those steps touch its settings.
    assert_eq!(entry["current"], regia_asset::META_FORMAT_VERSION, "{entry}");
    assert_eq!(plan(&project, true)["ok"], true);
    let expected = String::from_utf8(v1.clone()).expect("UTF-8 fixture").replacen(
        "format_version: 1,",
        &format!("format_version: {},", regia_asset::META_FORMAT_VERSION),
        1,
    );
    assert_eq!(
        String::from_utf8(std::fs::read(&meta).expect("read back")).expect("UTF-8"),
        expected,
        "only the version moves"
    );
    assert_eq!(
        std::fs::read(project.join("DamagedHelmet.glb.meta.bak")).expect("a backup"),
        v1
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-14068, ADR-16599: the corpus's v3 `.meta` fixtures upgrade to the current version through the
/// real `regia upgrade-project` binary with only `format_version` rewritten.
#[test]
fn the_v3_meta_fixtures_upgrade_to_the_current_version_by_bytes() {
    let project = unique_temp_dir("format_corpus_meta_v3");
    let cases = [
        ("meta/v3.ron", "DamagedHelmet.glb.meta"),
        ("meta/v3-fracture-sites.ron", "Wall.glb.meta"),
    ];
    let mut originals = Vec::new();
    for (fixture, name) in cases {
        let bytes = std::fs::read(corpus_dir().join(fixture)).expect("read v3 fixture");
        std::fs::write(project.join(name), &bytes).expect("place v3 fixture");
        originals.push((name, bytes));
    }
    let dry = plan(&project, false);
    let files = dry["files"].as_array().expect("files");
    for (name, _) in &originals {
        let entry = files
            .iter()
            .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .unwrap_or_else(|| panic!("upgrade-project must list {name}: {dry}"));
        assert_eq!(entry["format"], "meta", "{entry}");
        assert_eq!(entry["status"], "migrate", "{entry}");
        assert_eq!(entry["found"], 3, "{entry}");
        assert_eq!(entry["current"], regia_asset::META_FORMAT_VERSION, "{entry}");
    }
    assert_eq!(plan(&project, true)["ok"], true);
    for (name, bytes) in &originals {
        let expected = String::from_utf8(bytes.clone()).expect("UTF-8 fixture").replacen(
            "format_version: 3,",
            &format!("format_version: {},", regia_asset::META_FORMAT_VERSION),
            1,
        );
        let actual = std::fs::read_to_string(project.join(name)).expect("read back");
        assert_eq!(actual, expected, "{name}: only format_version moves");
        assert_eq!(
            std::fs::read(project.join(format!("{name}.bak"))).expect("backup"),
            *bytes
        );
    }
    // A second dry run reports both files up to date.
    let again = plan(&project, false);
    let again_files = again["files"].as_array().expect("files");
    assert!(
        again_files
            .iter()
            .filter(|f| f["format"] == "meta")
            .all(|f| f["status"] == "current"),
        "upgraded v3 fixtures must be current on the next plan: {again}"
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-10405: the v0.7.0 `.soft.ron` corpus fixture (pressure, no plasticity) upgrades to v2.
/// `format-hashes.ron` still records soft v1 until `check-formats --update` runs, so the
/// sweep above does not place this file yet.
#[test]
fn the_v1_soft_fixture_upgrades_to_v2_without_plasticity() {
    let project = unique_temp_dir("format_corpus_soft_v1");
    let v1 = std::fs::read(corpus_dir().join("soft/v1.ron")).expect("read the v1 fixture");
    let path = project.join("ball.soft.ron");
    std::fs::write(&path, &v1).expect("place the fixture");
    let dry = plan(&project, false);
    let entry = dry["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with("ball.soft.ron")))
        .cloned()
        .expect("upgrade-project lists the soft source");
    assert_eq!(entry["format"], "soft", "{entry}");
    assert_eq!(entry["status"], "migrate", "{entry}");
    assert_eq!(entry["found"], 1, "{entry}");
    assert_eq!(entry["current"], 2, "{entry}");
    assert_eq!(plan(&project, true)["ok"], true);
    let text = std::fs::read_to_string(&path).expect("read back");
    assert!(text.contains("format_version: 2"), "{text}");
    assert!(!text.contains("plasticity"), "v1 has no plasticity: {text}");
    assert!(text.contains("Pressure"), "{text}");
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-10405: a v1 `luastate` blob upgrades to v2. Each entry's mount stays absent.
#[test]
fn the_v1_luastate_fixture_upgrades_to_v2() {
    let project = unique_temp_dir("format_corpus_luastate_v1");
    let v1 = std::fs::read(corpus_dir().join("luastate/v1.bin")).expect("read the v1 fixture");
    assert_eq!(u32::from_le_bytes(v1[4..8].try_into().expect("version")), 1);
    let path = project.join("mods.luastate");
    std::fs::write(&path, &v1).expect("place the fixture");
    let dry = plan(&project, false);
    let entry = dry["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with("mods.luastate")))
        .cloned()
        .expect("upgrade-project lists the luastate blob");
    assert_eq!(entry["format"], "luastate", "{entry}");
    assert_eq!(entry["status"], "migrate", "{entry}");
    assert_eq!(entry["found"], 1, "{entry}");
    assert_eq!(entry["current"], 2, "{entry}");
    assert_eq!(plan(&project, true)["ok"], true);
    let out = std::fs::read(&path).expect("read back");
    assert_eq!(&out[..4], b"RLST");
    assert_eq!(u32::from_le_bytes(out[4..8].try_into().expect("version")), 2);
    let decoded =
        regia_script_lua::decode_luastate(&out, &regia_script_lua::LuaLimits::default()).expect("decodes");
    assert!(decoded.mods.iter().all(|mod_state| mod_state.mount.is_none()));
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-10405: a version-0 sight table upgrades to v1. The format is new, so `format-hashes.ron`
/// does not name it until `check-formats --update` runs.
#[test]
fn a_v0_sight_table_upgrades_to_v1() {
    let project = unique_temp_dir("format_corpus_fog_sight_v0");
    let v0 = std::fs::read(corpus_dir().join("fog-sight/v0.ron")).expect("read the v0 fixture");
    let path = project.join("scout.sight.ron");
    std::fs::write(&path, &v0).expect("place the fixture");
    let dry = plan(&project, false);
    let entry = dry["files"]
        .as_array()
        .expect("files")
        .iter()
        .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with("scout.sight.ron")))
        .cloned()
        .expect("upgrade-project lists the sight table");
    assert_eq!(entry["format"], "fog-sight", "{entry}");
    assert_eq!(entry["status"], "migrate", "{entry}");
    assert_eq!(entry["found"], 0, "{entry}");
    assert_eq!(entry["current"], 1, "{entry}");
    assert_eq!(plan(&project, true)["ok"], true);
    let text = std::fs::read_to_string(&path).expect("read back");
    assert!(text.contains("format_version: 1"), "{text}");
    assert!(text.contains("unit_m"), "{text}");
    let _ = std::fs::remove_dir_all(&project);
}

/// ADR-7980: `TestReport::from_json` migrates a historical report and keeps its fields.
/// `upgrade-project` rewrites the same v1 fixture (ADR-14068); the corpus sweep checks that path.
#[test]
fn historical_test_reports_migrate_through_the_report_loader() {
    use regia_framework::functional::report::TestReport;

    let current = current_versions()["test-report"];
    let indexes = load_all_indexes();
    let old: Vec<_> = indexes["test-report"]
        .iter()
        .filter(|entry| entry.version < current)
        .collect();
    assert!(!old.is_empty(), "the corpus must retain historical reports");
    for entry in old {
        let path = corpus_dir().join("test-report").join(&entry.file);
        let text = std::fs::read_to_string(path).expect("historical report");
        let report = TestReport::from_json(&text).expect("report migrator");
        assert_eq!(report.format_version, current);
        let before: Value = serde_json::from_str(&text).expect("original JSON");
        let after = serde_json::to_value(&report).expect("migrated JSON");
        assert_eq!(after["build"], before["build"]);
        assert_eq!(after["seed"], before["seed"]);
        let before_tests = before["tests"].as_array().expect("original test records");
        let after_tests = after["tests"].as_array().expect("migrated test records");
        assert_eq!(after_tests.len(), before_tests.len());
        for (before_test, after_test) in before_tests.iter().zip(after_tests) {
            for (key, value) in before_test.as_object().expect("test record") {
                assert_eq!(&after_test[key], value, "report field {key} must survive");
            }
        }
        if entry.version == 1 {
            assert!(report.tests.iter().all(|test| test.notes.is_empty()));
        }
    }
}

/// KI-TD-022: the `test-report` 1 → 2 step has its row in the format table of `docs/specs/12-assets.md`
/// § 4a, and the newest row states how an old report upgrades today: `regia upgrade-project` rewrites a v1
/// report it finds by its JSON probe (ADR-14068, which replaced the ADR-8580 "no entry" reason), and the
/// report reader still migrates one on load, which `historical_test_reports_migrate_through_the_report_loader`
/// checks. Because `test-report` is not in `NOT_HANDLED`, the corpus sweep above requires the rewrite.
#[test]
fn the_test_report_step_has_its_upgrade_row() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let spec_path = root.join("docs/specs/12-assets.md");
    let spec = std::fs::read_to_string(&spec_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", spec_path.display()));
    let mut section = spec.lines().skip_while(|line| !line.starts_with("## 4a."));
    let section: Vec<&str> = {
        let mut out = Vec::new();
        for line in section.by_ref() {
            if line.starts_with("## ") && !out.is_empty() {
                break;
            }
            out.push(line);
        }
        out
    };
    assert!(section.len() > 2, "spec 12 has a § 4a table");
    let rows: Vec<&str> = section
        .iter()
        .copied()
        .filter(|line| line.starts_with('|') && line.contains("`test-report`"))
        .collect();
    assert!(!rows.is_empty(), "spec 12 § 4a has no `test-report` row");
    // The table is an append log: the newest row is the state of the step.
    let newest = *rows.last().expect("a `test-report` row");
    assert!(
        !newest.contains("no row yet"),
        "the newest `test-report` row of spec 12 § 4a still says the step has no row:\n{newest}"
    );
    assert!(
        newest.contains("1 → 2")
            && newest.contains("ADR-14068")
            && newest.contains("historical_test_reports_migrate_through_the_report_loader"),
        "the newest `test-report` row does not state the 1 → 2 step, its upgrade-project rewrite \
         (ADR-14068) and its loader migration:\n{newest}"
    );
    assert!(
        !newest.contains("no entry"),
        "the newest `test-report` row of spec 12 § 4a still says upgrade-project has no entry:\n{newest}"
    );
    // The row and the corpus sweep name the same decision: upgrade-project owns the step.
    assert!(
        !NOT_HANDLED.iter().any(|(format, _)| *format == "test-report"),
        "test-report is listed in NOT_HANDLED although upgrade-project rewrites it (ADR-14068)"
    );
    assert_eq!(current_versions()["test-report"], 2);
    assert_eq!(
        regia_framework::functional::report::test_report_migration_sources(),
        vec![1]
    );
}

/// The version each format had in a release's frozen table (`docs/formats/format-hashes-<release>.ron`, the
/// one-step baselines of `cargo xtask check-formats`, ADR-7724).
fn release_versions(release: &str) -> BTreeMap<String, u32> {
    #[derive(serde::Deserialize)]
    struct Hashes {
        formats: BTreeMap<String, Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        version: u32,
    }
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../docs/formats/format-hashes-{release}.ron"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let hashes: Hashes = ron::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    hashes.formats.into_iter().map(|(k, v)| (k, v.version)).collect()
}

/// The corpus versions that cannot have a fixture (`docs/formats/format-corpus-exceptions.ron`): (format, version),
/// version 0 meaning every version.
fn corpus_exceptions() -> Vec<(String, u32)> {
    #[derive(serde::Deserialize)]
    struct Exceptions {
        exceptions: Vec<Exception>,
    }
    #[derive(serde::Deserialize)]
    struct Exception {
        format: String,
        version: u32,
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/formats/format-corpus-exceptions.ron");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let parsed: Exceptions = ron::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    parsed
        .exceptions
        .into_iter()
        .map(|x| (x.format, x.version))
        .collect()
}

/// Format batch 2's exit bar (ADR-10183, plan v0.7 exit bar 6): a project as `release` wrote it upgrades to the
/// current versions. For every format whose version moved since that release, the corpus fixtures of the version
/// the release wrote (a missing one is a failure unless the corpus exceptions excuse it) go into one project; the
/// dry run plans each as `migrate` from exactly that version (formats upgrade-project never reads are `NOT_HANDLED`),
/// `--write` brings every one to its current version, and a second run changes no byte. Returns the problems.
fn upgrade_from_release(release: &str) -> Vec<String> {
    let shipped = release_versions(release);
    let current = current_versions();
    let indexes = load_all_indexes();
    let exceptions = corpus_exceptions();
    let project = unique_temp_dir(&format!("format_corpus_upgrade_from_{release}"));
    let mut problems = Vec::new();
    let mut placed = BTreeMap::new();
    for (format, then) in &shipped {
        let Some(&now) = current.get(format) else {
            problems.push(format!(
                "{format}: v{then} in {release} but gone from format-hashes.ron"
            ));
            continue;
        };
        if *then >= now {
            continue;
        }
        let entries: Vec<_> = indexes
            .get(format)
            .map(|es| es.iter().filter(|e| e.version == *then).collect())
            .unwrap_or_default();
        if entries.is_empty() {
            let excused = exceptions
                .iter()
                .any(|(f, v)| f == format && (*v == *then || *v == 0));
            if !excused {
                problems.push(format!(
                    "{format}: {release} wrote v{then} (now v{now}) but the corpus has no v{then} fixture"
                ));
            }
            continue;
        }
        for entry in entries {
            placed.insert(place(&project, format, entry), (format.clone(), *then, now));
        }
    }
    if placed.is_empty() {
        problems.push(format!(
            "{release}: no format moved since the release, nothing to upgrade"
        ));
        return problems;
    }
    let before = snapshot(&project);
    let dry = plan(&project, false);
    if snapshot(&project) != before {
        problems.push(format!("{release}: the dry run wrote something"));
    }
    let files = dry["files"].as_array().cloned().unwrap_or_default();
    let listed = |files: &[Value], name: &str| {
        files
            .iter()
            .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .cloned()
    };
    let mut would_migrate = Vec::new();
    for (name, (format, then, now)) in &placed {
        match listed(&files, name) {
            None if NOT_HANDLED.iter().any(|(f, _)| *f == format.as_str()) => {}
            None => problems.push(format!(
                "{name} ({format} v{then} -> v{now}): upgrade-project does not recognize a {release} file"
            )),
            Some(f) if f["status"] != "migrate" || f["found"] != *then => problems.push(format!(
                "{name} ({format} v{then} -> v{now}): the dry run says {f}"
            )),
            Some(_) => would_migrate.push(name.clone()),
        }
    }
    let written = plan(&project, true);
    if written["ok"] != true {
        problems.push(format!("{release}: --write did not succeed: {written}"));
    }
    let after = snapshot(&project);
    let mut changed: Vec<String> = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(v))
        .map(|(k, _)| k.clone())
        .collect();
    changed.sort();
    would_migrate.sort();
    if changed != would_migrate {
        problems.push(format!(
            "{release}: --write changed {changed:?}, the dry run planned {would_migrate:?}"
        ));
    }
    let check = plan(&project, false);
    for f in check["files"].as_array().cloned().unwrap_or_default() {
        if f["status"] != "current" {
            problems.push(format!("{release}: after --write: {f}"));
        }
    }
    let again = plan(&project, true);
    if again["ok"] != true || snapshot(&project) != after {
        problems.push(format!("{release}: a second --write changed bytes"));
    }
    let _ = std::fs::remove_dir_all(&project);
    problems
}

/// A v0.5.0 project upgrades to v0.7 (format batch 2's exit bar, ADR-10183).
#[test]
fn a_v050_project_upgrades_to_the_current_formats() {
    let problems = upgrade_from_release("v0.5.0");
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// A v0.6.0 project upgrades to v0.7 (format batch 2's exit bar, ADR-10183).
#[test]
fn a_v060_project_upgrades_to_the_current_formats() {
    let problems = upgrade_from_release("v0.6.0");
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// The `gait` v1 freeze (format batch 2, ADR-10266): every gait corpus file, placed under the `.gait.ron` name the
/// command reads, is listed as `gait` v1 and current, a v2 file is listed as newer and skipped, and `--write` run
/// twice changes no byte and writes no backup.
#[test]
fn upgrade_project_leaves_gait_v1_files_and_skips_a_newer_one() {
    let project = unique_temp_dir("format_corpus_gait");
    let mut placed = Vec::new();
    for (format, entries) in load_all_indexes() {
        if format != "gait" {
            continue;
        }
        for entry in &entries {
            let stem = entry.file.trim_end_matches(".ron");
            let name = format!("units/{stem}.gait.ron");
            let to = project.join(&name);
            std::fs::create_dir_all(to.parent().expect("a parent")).expect("create the folder");
            std::fs::copy(corpus_dir().join("gait").join(&entry.file), &to).expect("copy the fixture");
            placed.push((name, entry.version));
        }
    }
    assert!(placed.len() >= 4, "the gait corpus lost files: {placed:?}");
    let v1 = std::fs::read_to_string(corpus_dir().join("gait/v1.ron")).expect("read gait/v1.ron");
    let future = v1.replacen("format_version: 1,", "format_version: 2,", 1);
    assert_ne!(future, v1);
    std::fs::write(project.join("units/future.gait.ron"), future).expect("write the v2 file");

    let before = snapshot(&project);
    let dry = plan(&project, false);
    let files = dry["files"].as_array().expect("files");
    let entry = |name: &str| {
        files
            .iter()
            .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .unwrap_or_else(|| panic!("upgrade-project does not list {name}: {dry}"))
    };
    for (name, version) in &placed {
        let f = entry(name);
        assert_eq!(f["format"], "gait", "{f}");
        assert_eq!(f["found"], *version, "{f}");
        assert_eq!(f["status"], "current", "{f}");
    }
    let f = entry("units/future.gait.ron");
    assert_eq!(f["format"], "gait", "{f}");
    assert_eq!(f["found"], 2, "{f}");
    assert_eq!(f["status"], "newer", "{f}");
    assert_eq!(snapshot(&project), before, "the dry run wrote something");

    for run in 1..=2 {
        let _ = plan(&project, true);
        assert_eq!(
            snapshot(&project),
            before,
            "--write run {run} changed a gait file"
        );
    }
    let backups: Vec<String> = std::fs::read_dir(project.join("units"))
        .expect("read units")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".bak"))
        .collect();
    assert!(
        backups.is_empty(),
        "upgrade-project backed up gait files it did not change: {backups:?}"
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// The `model-prefab` v1 freeze (ADR-13582): the corpus v1 payload wrapped in a cooked `.fckd`
/// file is reported as `model-prefab` v1 and current, a v2 payload is reported as newer and
/// skipped, and `--write` changes no byte and writes no backup.
#[test]
fn upgrade_project_leaves_model_prefab_v1_and_skips_a_newer_one() {
    let project = unique_temp_dir("format_corpus_model_prefab");
    let cooked_dir = project.join("cooked");
    std::fs::create_dir_all(&cooked_dir).expect("create cooked dir");

    let v1_payload =
        std::fs::read(corpus_dir().join("model-prefab/v1.bin")).expect("read model-prefab/v1.bin");
    let v1_fckd = cooked_file(regia_asset::MODEL_PREFAB_TYPE_PATH, &v1_payload);
    std::fs::write(cooked_dir.join("current.fckd"), &v1_fckd).expect("write v1 cooked file");

    let mut future_payload = v1_payload.clone();
    future_payload[0] = (regia_asset::MODEL_PREFAB_FORMAT_VERSION + 1) as u8;
    let future_fckd = cooked_file(regia_asset::MODEL_PREFAB_TYPE_PATH, &future_payload);
    std::fs::write(cooked_dir.join("future.fckd"), &future_fckd).expect("write v2 cooked file");

    let before = snapshot(&project);
    let dry = plan(&project, false);
    let files = dry["files"].as_array().expect("files");
    let find = |name: &str| {
        files
            .iter()
            .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .unwrap_or_else(|| panic!("upgrade-project does not list {name}: {dry}"))
    };
    let cur = find("cooked/current.fckd");
    assert_eq!(cur["format"], "model-prefab", "{cur}");
    assert_eq!(cur["found"], regia_asset::MODEL_PREFAB_FORMAT_VERSION, "{cur}");
    assert_eq!(cur["status"], "current", "{cur}");
    let fut = find("cooked/future.fckd");
    assert_eq!(fut["format"], "model-prefab", "{fut}");
    assert_eq!(
        fut["found"],
        regia_asset::MODEL_PREFAB_FORMAT_VERSION + 1,
        "{fut}"
    );
    assert_eq!(fut["status"], "newer", "{fut}");
    assert_eq!(snapshot(&project), before, "the dry run wrote something");

    let _ = plan(&project, true);
    assert_eq!(
        snapshot(&project),
        before,
        "--write changed a model-prefab cooked file"
    );
    let backups: Vec<String> = std::fs::read_dir(&cooked_dir)
        .expect("read cooked dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".bak"))
        .collect();
    assert!(
        backups.is_empty(),
        "upgrade-project backed up model-prefab files it did not change: {backups:?}"
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// Batch-4 families `.matparams.ron` and `.matlayer.ron` (ADR-14432): v1 files report current and
/// stay untouched, while v2 files report newer and are skipped.
#[test]
fn upgrade_project_reads_matparams_and_matlayer_v1_and_skips_newer() {
    let project = unique_temp_dir("format_corpus_matparams_matlayer");
    let assets = project.join("assets");
    std::fs::create_dir_all(&assets).expect("create assets dir");

    let params_v1 =
        std::fs::read_to_string(corpus_dir().join("matparams/v1.matparams.ron")).expect("read matparams v1");
    let layer_v1 =
        std::fs::read_to_string(corpus_dir().join("matlayer/v1.matlayer.ron")).expect("read matlayer v1");
    std::fs::write(assets.join("weather.matparams.ron"), &params_v1).expect("write params");
    std::fs::write(assets.join("moss.matlayer.ron"), &layer_v1).expect("write layer");
    std::fs::write(
        assets.join("future.matparams.ron"),
        params_v1.replacen("format_version: 1", "format_version: 2", 1),
    )
    .expect("write future params");
    std::fs::write(
        assets.join("future.matlayer.ron"),
        layer_v1.replacen("format_version: 1", "format_version: 2", 1),
    )
    .expect("write future layer");

    let before = snapshot(&project);
    let dry = plan(&project, false);
    let files = dry["files"].as_array().expect("files");
    let find = |name: &str| {
        files
            .iter()
            .find(|f| f["path"].as_str().is_some_and(|p| p.ends_with(name)))
            .unwrap_or_else(|| panic!("upgrade-project does not list {name}: {dry}"))
    };
    assert_eq!(find("weather.matparams.ron")["format"], "matparams");
    assert_eq!(find("weather.matparams.ron")["status"], "current");
    assert_eq!(find("moss.matlayer.ron")["format"], "matlayer");
    assert_eq!(find("moss.matlayer.ron")["status"], "current");
    assert_eq!(find("future.matparams.ron")["status"], "newer");
    assert_eq!(find("future.matlayer.ron")["status"], "newer");

    let _ = plan(&project, true);
    assert_eq!(
        snapshot(&project),
        before,
        "--write changed v1/newer matparams/matlayer"
    );
    let _ = std::fs::remove_dir_all(&project);
}

/// Level-directory format v1 -> v2 (ADR-14432): a `.level.d/` directory whose `level.ron` is at
/// v1 (`level-dir/v1.ron`) is upgraded in place to v2 by `regia upgrade-project --write`.
#[test]
fn upgrade_project_upgrades_level_dir_v1_to_v2() {
    let project = unique_temp_dir("format_corpus_level_dir_v2");
    let level_dir = project.join("assets/levels/arena.level.d");
    std::fs::create_dir_all(&level_dir).expect("create level dir");
    std::fs::copy(corpus_dir().join("level-dir/v1.ron"), level_dir.join("level.ron"))
        .expect("copy v1 header");

    let write = plan(&project, true);
    assert_eq!(write["ok"], true, "upgrade failed: {write}");
    let upgraded = std::fs::read_to_string(level_dir.join("level.ron")).expect("read upgraded");
    assert!(
        upgraded.contains(&format!(
            "format_version: {}",
            regia_scene::level_dir::LEVEL_DIR_FORMAT_VERSION
        )),
        "expected v2 header: {upgraded}"
    );
    assert!(
        project
            .join("assets/levels/arena.level.d.bak/level.ron")
            .is_file()
    );
    let _ = std::fs::remove_dir_all(&project);
}
