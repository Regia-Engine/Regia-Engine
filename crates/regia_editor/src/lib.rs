// SPDX-License-Identifier: MPL-2.0
//! The editor: docking UI, viewport, outliner, inspector, content browser, output log, PIE,
//! hot reload host.
//!
//! Specifications: `docs/specs/19-editor.md`, `docs/specs/20-hot-reload.md`. M10 brings the
//! editor shell ([`shell`]): an `egui_dock` layout with the Viewport, Outliner, Inspector,
//! Content Browser and Output Log panels, all editing through the [`command`] module's undo
//! stack and exposed to the agent protocol by [`agent_ext`] (`book/agents/editor.md`).
//! [`HotReloadHost`] builds a salted game dylib, snapshots reflected state, swaps, never
//! unloads the old mapping (ADR-015).
//!
//! [`anim`] is the animation editor (`docs/specs/17-animation.md` § 5): anim graph, clip and
//! skeleton panels, partly ported from Fyrox (MIT, `docs/ported-sources.toml`).
//!
//! This crate provides [`inspector_rows`] (flat inspector rows) and [`HotReloadHost`].

// `MeshLibrary` (a `Resource`, so `Send + Sync`) holds `CpuMaterial`s, which can hold a counted
// texture (`MaterialImage::Asset`, ADR-7330) and with it a `wgpu::Device`; proving that type
// `Sync` walks wgpu-core's pipeline and bind-group types past the default depth of 128 (E0275,
// ADR-7422). No unsafe and no lint: only the compiler's search depth.
#![recursion_limit = "256"]

#[macro_use]
pub mod l10n;
pub mod agent_ext;
pub mod anim;
pub mod asset_panels;
pub mod asset_panels_agent;
pub mod asset_viewer;
pub mod asset_watch;
pub mod audio_gizmo;
pub mod autosave;
pub mod bake_panel;
pub mod bake_runner;
pub mod budget;
pub mod clean_capture;
mod cli_agent;
pub mod code_reload;
pub mod command;
pub mod command_palette;
pub mod content;
pub mod content_index;
pub mod dcc_feed;
pub mod dnd;
pub mod engine;
// Extensions: dynamic libraries behind the ABI stamp, editor registries, the panel (specs/57).
pub mod extension;
mod file_dialog;
mod file_swap;
pub mod gltf_hierarchy;
pub mod handles;
pub mod hierarchy_dnd;
mod hot_reload;
pub mod inspector;
pub mod instance_brush;
pub mod kit;
pub mod kit_view;
pub mod layers_panel;
pub mod level_io;

#[cfg(test)]
mod save_loss_tests;

pub mod lightmap_panel;
pub mod log_panel;
pub mod lua_inspector;
pub mod lua_mods;
pub mod material_editor;
pub mod mesh_source;
pub mod model_report;
// The per-node glTF view over the agent protocol (`editor.model_nodes`).
pub mod model_nodes;
// The per-part placement and tint preview over the agent protocol (`editor.model_preview`).
pub mod model_preview;
pub mod outliner;
pub mod outliner_folders;
pub mod outliner_query;
pub mod overlays;
pub mod pane_bench;
pub mod pane_texture;
pub mod picking;
pub mod pie;
pub mod pie_net;
pub mod placed_create;
pub mod prefab_edit;
// The procedural graph editor and placement tools (spec 67, ADR-1675).
pub mod procgen;
pub mod project;
pub mod project_settings;
pub mod reference;
mod release_agent;
pub mod render;
mod scaffold;
pub mod scalar_overlay_agent;
pub mod scatter_brush;
pub mod scripts;
pub mod selection;
pub mod seq_curve_panel;
pub mod shapes;
pub mod shell;
pub mod shot_panel;
pub mod static_moves;
pub mod system_info;
pub mod terrain_tool;
pub mod tests_panel;
pub mod texture_targets;
pub mod theme;
pub mod theme_panel;
pub mod theme_panel_agent;
/// Project Settings → XR (spec 58 § 6).
pub mod xr_settings;
pub mod xr_simulator;

pub mod asset_search;
pub mod asset_validate_agent;
pub mod atlas_agent;
pub mod fbx_agent;
pub mod save_validation;
// The BVH importer's inspector (`editor.bvh_inspect`, ADR-2532).
pub mod bvh_agent;
// The PLY, STL and PSD importers' inspectors (`editor.ply_inspect` and friends, ADR-3244).
pub mod fracture_agent;
pub mod fracture_panel;
pub mod fracture_tools;
pub mod hierarchy_agent;
pub mod hierarchy_ops;
pub mod mesh_image_agent;
pub mod svg_agent;
pub mod thumb_cache;
pub mod thumbnails;
pub mod treemap;
pub mod ui_capture;
pub mod ui_roles;
pub mod ui_routes;
pub mod undo_agent;
pub mod viewport;
pub mod viewport_agent;
pub mod viewport_blur;
pub mod viewport_instance;
pub mod viewport_instance_agent;
pub mod views;
pub mod visibility;
pub mod window_capture;
// Out-of-process editor tools: manifests, scoped tokens, the Tools panel (ADR-1523).
pub mod tools;
// Agent `quit.request` in the edit world (ADR-1582).
pub mod chunks_panel;
mod path_norm;
pub mod quit;
// The gameplay debug panels: state trees, smart objects, camera assets and rig graphs (ADR-2030).
pub mod camera_graph;
pub mod camera_panel;
pub mod gameplay_panel;
pub mod smart_object_panel;
pub mod spacemouse;
pub mod state_tree_panel;
// The 2D mode: tile and auto-tiled terrain painting in the front view (ADR-1889).
pub mod mode2d;
// The UI designer: WYSIWYG `.ui.ron` editing with view-model bindings (ADR-1811).
pub mod ui_anim_agent;
pub mod ui_anim_doc;
pub mod ui_anim_panel;
pub mod ui_designer;
pub mod ui_designer_agent;
pub mod ui_designer_gpu;
pub mod ui_designer_panel;
pub mod ui_designer_preview;
pub mod ui_inspector;
// Gameplay data panels: tables, abilities, montage timeline, ragdoll (ADR-2031).
pub mod abilities_panel;
pub mod audio_mixer_panel;
pub mod cue_editor_panel;
pub mod data_panels;
pub mod montage_panel;
pub mod ragdoll_panel;
pub mod tables_panel;
// The Video panel: preview, transport, stream info, decode stats and the boot movie list (ADR-2720).
pub mod video_panel;
// The section strip of the Sequence Curves tab: clip, audio and sub-sequence sections (ADR-2135).
pub mod seq_sections;
// Sequence authoring: tracks, bindings, new sequences, keys from the scene, preview (ADR-9710).
pub mod seq_tracks;

/// The glTF and OBJ importer fuzz targets the editor adds to the agent's fuzz registry (ADR-2084).
pub mod import_fuzz;
// The material graph editor: node canvas, live preview, `editor.matgraph_*` (ADR-2318).
pub mod matgraph_editor;
// The editor baseline (ADR-2321): preferences, keymap and layout persistence, Project Settings.
pub mod baseline_agent;
pub mod baseline_fuzz;
pub mod diagnostics_agent;
pub mod diagnostics_panel;
pub mod editor_keymap;
pub mod editor_layout;
pub mod editor_prefs;
mod layout_state;
/// Prefab variants: create, register and edit `.variant.ron` files (ADR-2323).
pub mod prefab_variant_edit;
pub mod prefs_panel;
/// Ranked causes in the Profiler window (ADR-16416).
pub mod profiler_advise_list;
/// The Profiler panel: flame view, GPU passes, capture files (ADR-2323).
pub mod profiler_panel;
/// The `[game2d]` table of the project manifest: agent methods, the `is_2d` query (spec 86 § 15).
pub mod project2d;
/// Project Settings ▸ 2D: the `[game2d]` editor section (spec 86 § 15.2).
pub mod project2d_panel;
pub mod project_settings_ext;
pub mod trace_timeline;

use std::collections::HashMap;

pub use hot_reload::{
    CompileState, GameExports, GameLibraryError, HotReloadConfig, HotReloadHost, HotReloaded,
    LoadedGameLibrary, ReloadPhase, ReloadReport, dylib_extension, host_abi_hash, load_game_exports,
    load_game_library, process_links_dynamic_std, reflected_count, reflected_number, toast_line,
    with_game_owner,
};

use crate::engine::ecs::prelude::*;
use crate::engine::ecs::reflect::AppTypeRegistry;

/// One row in the debug inspector: an entity and its components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorRow {
    /// Entity identifier as a stable `u64` (the result of [`Entity::to_bits`]).
    pub entity: u64,
    /// Component type names, sorted. Empty when the type registry is unavailable.
    pub components: Vec<String>,
}

/// Collects every entity in `world`, sorted by entity id, with its component type names.
///
/// Component names come from the [`AppTypeRegistry`] resource in the world. When the registry is
/// missing or a component's type is not registered for reflection, that component is omitted from
/// the list. Callers that need a count rather than names can use `row.components.len()`.
pub fn inspector_rows(world: &World) -> Vec<InspectorRow> {
    let registry = world.get_resource::<AppTypeRegistry>();
    let registry_read = registry.map(|r| r.read());

    // Map TypeId → type_path for every type in the registry.
    let mut type_names: HashMap<std::any::TypeId, String> = HashMap::new();
    if let Some(ref reg) = registry_read {
        for registration in reg.iter() {
            type_names.insert(
                registration.type_id(),
                registration.type_info().type_path().to_string(),
            );
        }
    }

    let components = world.components();
    let archetypes = world.archetypes();

    // Collect (entity_bits, component_names) pairs, then sort.
    let mut rows: Vec<(u64, Vec<String>)> = Vec::new();

    for archetype in archetypes.iter() {
        let comp_ids = archetype.components();

        // Resolve component names once per archetype (shared by all entities in it).
        let mut comp_names: Vec<String> = Vec::new();
        for comp_id in comp_ids {
            if let Some(info) = components.get_info(*comp_id)
                && let Some(type_id) = info.type_id()
                && let Some(name) = type_names.get(&type_id)
            {
                comp_names.push(name.clone());
            }
        }
        comp_names.sort();

        for entity_ref in archetype.entities() {
            let entity = entity_ref.id();
            rows.push((entity.to_bits(), comp_names.clone()));
        }
    }

    rows.sort_by_key(|(id, _)| *id);
    rows.into_iter()
        .map(|(entity, components)| InspectorRow { entity, components })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ecs::prelude::{Component, Entity, Reflect};

    #[derive(Component, Reflect, Default)]
    #[reflect(Component)]
    struct Marker;

    #[test]
    fn inspector_rows_finds_spawned_entities() {
        let mut app = crate::engine::app::App::new();
        app.register_type::<Marker>();

        // Count rows before spawning.
        let before = inspector_rows(app.world()).len();

        // Spawn two entities.
        let e1 = app.world_mut().spawn(Marker).id();
        let e2 = app.world_mut().spawn(Marker).id();

        let rows = inspector_rows(app.world());
        // App::new() creates internal entities (schedules, registry, etc.);
        // we verify that exactly two more entities exist now.
        assert_eq!(rows.len(), before + 2, "two more entities after spawn");

        // Find the rows for our two spawned entities.
        let bits = |e: Entity| e.to_bits();
        let row1 = rows.iter().find(|r| r.entity == bits(e1)).expect("e1 not found");
        let row2 = rows.iter().find(|r| r.entity == bits(e2)).expect("e2 not found");

        // Both should report the Marker component.
        for row in [row1, row2] {
            assert!(
                row.components.iter().any(|n| n.contains("Marker")),
                "entity {}: expected Marker in {:?}",
                row.entity,
                row.components
            );
        }

        // Rows are sorted by entity id.
        for w in rows.windows(2) {
            assert!(w[0].entity <= w[1].entity, "rows must be sorted");
        }
    }

    #[test]
    fn inspector_rows_empty_world() {
        let app = crate::engine::app::App::new();
        let rows = inspector_rows(app.world());
        // Internal entities exist, but no user-spawned ones.
        // Just verify the function runs without error and returns sorted rows.
        for w in rows.windows(2) {
            assert!(w[0].entity <= w[1].entity);
        }
    }
}

// The Agent Changes panel and the `agent.open_in_editor` hook (specs/23 § 5, ADR-2346).
pub mod agent_changes;

// The Terrain panel: the level's terrain, heightmap import/export, grass density, scatter rules (ADR-2411).
pub mod terrain_panel;

// Provenance and review badges in the Content Browser (ADR-2428).
pub mod content_provenance;
// `editor.asset_provenance`, `editor.asset_repair_metas`, `editor.asset_subasset_changes` (ADR-2428).
pub mod asset_provenance_agent;

// The headless editor (`--headless`: no window, offscreen views) and the `gen.*`, `editor.open_level`,
// `editor.headless_status` and `agent.shutdown` methods (ADR-2412).
pub mod headless;

// One ECS world and one view per play-in-editor client (`editor.pie_net_clients`, ADR-2623).
pub mod pie_worlds;

// The behavior tree editor: outline panel, live node status, `editor.bt_*` (ADR-2408).
pub mod bt_editor;
// The Motion Matching debug panel (spec 52 § 6, ADR-2409).
pub mod mm_panel;

// Outliner row icons: kind glyph and color, derived role, unclassified marker (spec 101, ADR-2488).
pub mod kind_icons;
// File → Export selection to glTF… (ADR-2554, book/agents/export-glb.md).
pub mod export_glb;

// Viewport and panel tools (ADR-2696): vertex snap, drop to floor, collider handles, World Settings,
// Output Log links.
pub mod collider_handles;
pub mod log_links;
pub mod surface_tools;
// Settle props under physics and push overlapping props apart (book/agents/viewport-tools.md).
pub mod placement_settle;
pub mod world_settings;
// UI components in the designer: make component, instance parameters, palette (spec 111, ADR-3147).
pub mod ui_designer_component;
// UI components' agent methods (`editor.ui_designer_make_component`, ..., spec 111, ADR-3147).
pub mod ui_designer_component_agent;
// The VFX editor: module stacks, curves, live preview, per-emitter cost (spec 26 § 3, ADR-3171).
pub mod vfx_editor;

// The state tree editor: node view, palette, inspector, live active path, `editor.statetree_*` (ADR-3342).
pub mod state_tree_editor;
// The Logic Graph panel: node canvas, palette, inspector, live activity, `editor.logic_*` (spec 102 P2, ADR-7224).
pub mod logic_graph_editor;

// Per-client play-in-editor conditioner presets (`editor.pie_net_client_conditioner`, ADR-3996).
pub mod pie_client_conditioner;

// UI designer pictures: the inspector picker and the previews of `.ui.ron` images named by asset
// path or icon (ADR-3148, book/agents/ui-image-assets.md).
pub mod ui_designer_images;

// Atomic file writes for editor saves (`.animgraph.ron`, `.animedit.ron`, capture PNGs) with a
// Windows-friendly rename retry. Public helper shared by the editor's save paths.
pub mod atomic_write;
pub mod gltf_ext_agent;
// The USD importer on the agent protocol (`editor.usd_inspect`, ADR-3235).
pub mod usd_agent;

// The conversation graph editor (spec 56 § 13, ADR-3298).
pub mod conversation_panel;
// The Localization panel: key-by-locale table, edits, gather, usages (ADR-3260).
pub mod loc_panel;
// The cloth inspector and paint mode, `editor.cloth_panel_*` (spec 55 § 6, ADR-2884).
pub mod cloth_panel;
// Asset file operations as agent calls (specs/23 § 3.3, `book/agents/asset-ops.md`, ADR-5706):
// `editor.edit_asset`, `editor.reimport`, `editor.move_asset`, `editor.delete_asset`,
// `editor.set_import_settings`.
pub mod asset_ops_agent;

// Editor crash reports: the game panic hook, play-in-editor `pie` reports, and
// `editor.crash_reports` / `editor.crash_report_read` (ADR-3931).
pub mod crash_reports;
// Play-in-editor with separate server and client processes (`editor.pie_processes`, ADR-2682).
pub mod pie_process;
// The Look-dev panel: a reference path trace of the level from the editor (specs/27 § 1.1, ADR-5896).
pub mod lookdev_panel;
// Prefab break link and file-backed apply override (spec 14 § A3, ADR-7203): `editor.prefab_break_link`.
pub mod prefab_link;
// The editor feeds the per-level dirty set and saves only it (spec 37 § 3.4, ADR-7203).
pub mod level_dirty;
// `editor.layer_delete`: the `layer_in_use` refusal (spec 37 § 4.4, ADR-7203).
pub mod layer_delete_agent;
// Viewport tools and menu actions of specs/19 §§ 2-3 (ADR-7204): CPU mesh picking, view presets
// with eased moves, pivot modes, snap toggle, Alt+drag duplicate, File/Edit menu items, clipboard,
// Outliner visibility and lock; `editor.view_preset`, `editor.menu_invoke`, ... (book/agents/viewport-tools.md).
pub mod viewport_ops;
pub mod viewport_ops_agent;
// Data assets (`.data.ron`) and the Data Asset panel, `editor.data_asset_*` (specs/19 § 2, ADR-7234).
pub mod data_asset;
// Project Settings pages for physics layers, packaging, localization and audio buses, and the
// New script wizard (specs/19 § 2, § 5, ADR-7234).
pub mod creators;
// The physics layer matrix editor: config/physics.ron in Project Settings and
// `editor.physics_layers_get` / `editor.physics_layers_edit` (ADR-7233).
pub mod physics_matrix;
// Pictures outside the project, decoded on a background thread (sample previews, recent projects; ADR-16857).
pub mod picture_loader;
// Play-in-editor modes and robustness (specs/19 § 1, § 4, § 7; ADR-7205; `book/agents/pie-modes.md`):
// game panics with a backtrace, "keep simulation changes", the `EditorOnly` save filter.
pub mod editor_jobs;
pub mod editor_only;
pub mod panic_trace;
pub mod pie_keep;
pub mod play_input;
// UI designer direct manipulation, typed widget rows, multi-select and clipboard: transform and
// snap, align, zoom and pan, `widget.<field>` keys, group, copy and paste (ADR-9730, spec 81 § 4.7-4.9).
pub mod ui_designer_canvas;
pub mod ui_designer_multi;
pub mod ui_designer_widget;
// Layout variants in the UI designer (P-271, ADR-7858).
pub mod ui_designer_variants;
// The Vehicle Tuning panel: `.vehicle.ron` sections, plots, live Apply in play, recorded runs
// (`editor.vehicle_tuning_*`, ADR-9760).
pub mod vehicle_tuning;
pub mod vehicle_tuning_panel;
pub mod vehicle_tuning_plots;
// The editor's view state per project: File ▸ Recent and per level the camera, bookmarks and
// Outliner locks in `.regia/editor_view.ron` (ADR-7275, book/agents/viewport-tools.md).
pub mod view_state;

pub mod view_scroll;
// Open documents for agents (`editor.documents`, ADR-16904).
pub mod open_documents;
// Large-project scaling (ADR-7306): per-panel draw times for soak scripts (`editor.panel_timings`,
// book/agents/editor-panel-timings.md).
pub mod panel_timings;
// Long lists drawn a screenful at a time (ADR-7306).
pub mod virtual_list;
// The sequencer timeline of the Sequence Curves tab: dope sheet, markers, cuts, transport (ADR-7322).
pub mod seq_timeline;
// The Profiler panel's model and sources (ADR-9740).
pub mod profiler_model;
pub mod profiler_source;
// Editor agent parity: the UI action registry, the button allowlist and `editor.actions` (ADR-7307).
pub mod agent_parity;
// Document autosave and recovery of the asset editors (`specs/19` § 7, ADR-9770).
pub mod doc_autosave;
// The asset editors registered for document autosave (ADR-9770).
pub mod doc_autosave_providers;
// Cancellable background tasks: the game build's row and Cancel, and `editor.cancel_task` on the
// content import job (`specs/19` § 7, ADR-9770, ADR-7381).
pub mod tasks;
// `editor.autosave_*`, `editor.recovery_*` and `editor.cancel_task` (ADR-9770).
pub mod autosave_agent;
// Editor accessibility: accessible names, theme contrast, the AccessKit audit (`editor.a11y_contrast`, ADR-9810).
pub mod a11y_audit;
// The Profiler panel's per-thread Timeline tab and the timelines' shared geometry (ADR-7325).
pub mod thread_timeline;
pub mod timeline_geometry;
// Document autosave of the UI animation editor (`specs/19` § 7, ADR-9770, ADR-7340).
pub(crate) mod ui_anim_autosave;
// Keyboard routes and named list views for the painted canvases (graphs, sequencer, profiler; ADR-7383).
pub mod canvas_keys;
// Document autosave of the sequence editor: per-document dirty flags (`specs/19` § 7, ADR-7382).
pub mod seq_autosave;
// Document autosave of prefab edit mode (`specs/19` § 7, ADR-7382).
pub(crate) mod prefab_autosave;
// The separate play window (specs/19 § 4, ADR-7272; `book/agents/pie-modes.md`).
pub mod play_window;
// The play window's letterbox blit for a chosen play resolution (ADR-7283).
pub mod play_blit;
// Every agent document path through one rule (ADR-7388).
#[cfg(test)]
mod doc_path_tests;
// Undo, duplicate and respawn of entities added on top of prefab instances (ADR-7412).
#[cfg(test)]
mod undo_prefab_added_tests;
// The Shots panel's shot list as a document: path, saved copy, dirty, save and open (ADR-8730).
pub mod shot_document;
// Content ▸ Import settings…: the typed import-settings panel (`editor.import_settings_*`, ADR-7469).
pub mod import_settings_panel;
// Create prefab from selection: Outliner menu item and `editor.create_prefab` (ADR-7468).
pub mod prefab_create;
// The menu tree, `editor.menu_list`, the Tools/Play/Help menus and Rebuild asset database (ADR-7475).
pub mod menus;
// File ▸ Package for platform and Tools ▸ Clear caches as cancellable `regia` jobs (ADR-7475).
pub mod package_job;
// Help ▸ Documentation, Agent guide and About (ADR-7475).
pub mod about;
// Project Settings ▸ Icon: assets/branding/icon.png (ADR-7475).
pub mod project_icon;
// Launch standalone and Launch on Android device (`editor.launch`, `specs/19` § 4, ADR-8980).
pub mod launch;
// Run grants for the games the editor starts.
mod launch_grant;
// Android device screen mirroring with tap forwarding (P-299, ADR-7836).
pub mod device_mirror;
// The navigation preview: Show ▸ Build navigation preview, `editor.nav_preview` (ADR-7593).
pub mod nav_preview;
// Navigation bake settings: Tools ▸ Navigation bake, `nav.bake` (ADR-8431).
pub mod nav_bake_panel;
// Show ▸ Post volumes: every post volume's outline in the viewport (ADR-7593).
pub mod volume_overlay;
// The viewport's resolution preview: the play window's letterbox frame and safe-area guides (ADR-7744).
pub mod resolution_preview;
// Break a placed level as one undo step (`editor.break_placed`, spec 37 § 6.5, ADR-7614).
pub mod placed_break;
// The Inspector's prefab-variant overrides with Clear override (spec 83 § 2.4, ADR-7614); declared
// here so `inspector/mod.rs` carries only the one-line hook.
#[path = "inspector/variant.rs"]
pub mod inspector_variant;
// Tools ▸ Bake reflection captures, a cancellable job writing the level's `.fcap` (ADR-7592).
pub mod capture_bake;
// The selected reflection capture's influence box and blend margin helper (ADR-7592).
pub mod capture_helper;
// One asset-open dispatcher for the Content Browser, log links and editor.open_asset (ADR-7725).
pub mod asset_open;
// Sequence ▸ Render movie…, a cancellable editor job running `render.out_job` in process (ADR-7726).
pub mod render_out_job;
// The path-shot host: `--headless --render-job FILE`, and the extraction render-out jobs read (ADR-16650).
pub mod path_shot;
// Terrain ▸ New terrain and `editor.terrain_create`: create, cook and name a terrain (ADR-7727).
pub mod terrain_create;
// The smart-object definition editor (`.smartobject.ron` forms, `editor.smart_object_def_*`, ADR-7736).
pub mod smart_object_def_panel;
// Slot and entrance handles of the open smart-object definition in the viewport (ADR-7736).
pub mod smart_object_handles;
// Named layouts, workspaces, maximize, full-screen viewport and pane changes (ADR-7753).
pub mod workspaces;
// Editor feature profiles (`.editor_profile.ron`, ADR-7753).
pub mod feature_profiles;
// The main window's state per project (`editor_window_state.ron`, ADR-7753).
pub mod window_state;
// The motion-database editor: schema form, clip list, tag chips, in-memory rebuild, `editor.mm_db_*` (spec 52 § 6, ADR-7740).
pub mod mm_db_editor;
// The Biome editor: typed forms over a `.biome.ron` (spec 65 § 3).
pub mod biome_panel;
// Incremental level autosave: entity snapshots kept between ticks by change tick (ADR-7748).
pub mod autosave_incremental;
// Fuzz targets of the editor state files: editor_view.ron, the autosave index, tool manifests.
pub mod state_fuzz;
// The editor window's screen-reader bridge: egui's AccessKit tree to the OS adapter, reader requests back (ADR-7746).
pub mod a11y_bridge;
// The status bar's indicators and the main toolbar's Quick settings (`editor.status_bar`, ADR-7754).
pub mod shell_status;
// The content and log drawers over the dock area (`editor.drawer`, ADR-7754).
pub mod drawers;
// The console line under the Output Log (`editor.console_run`, `editor.console_complete`, ADR-7754).
pub mod console;
// Viewport camera navigation: invert, speed steps, orbit around the selection, zoom toward the
// cursor, navigation presets, camera to selection (ADR-7755).
pub mod camera_nav;
// Its agent surface (ADR-7755).
pub mod camera_nav_agent;
// Content Browser navigation: folder tree, breadcrumbs, history, favorites, browser settings (ADR-7759).
pub mod content_favorites;
// Content Browser collections: static lists and saved searches, personal or shared (ADR-7759).
pub mod content_collections;
// Universal search over assets, entities, commands, settings and agent methods (ADR-7766).
pub mod universal_search;
// Saved universal searches, personal and project-shared (ADR-7766).
pub mod saved_searches;
// Rich tooltips for menu items, palette entries, preferences and Inspector fields (ADR-7767).
pub mod tooltips;
// Pilot an entity, look through scene cameras, the viewport's Camera menu (ADR-7768).
pub mod viewport_pilot;
// Picture-in-picture preview of the selected scene camera (ADR-7768).
pub mod camera_preview;
// File ▸ Screenshot…: high-resolution viewport screenshots (ADR-7768).
pub mod screenshot;
// Pick from the stack under the cursor, select similar and the selection root (P-073, P-065,
// P-074; ADR-7769).
pub mod pick_stack;
// The viewport's measure tool (P-069, ADR-7769).
pub mod measure_tool;
// The viewport pane badges: realtime off, non-default pane settings with reset (ADR-7770).
pub mod viewport_badges;
// Level audio in edit mode: a pane's camera is the listener of the level's emitters, with
// Doppler and occlusion (ADR-12904).
pub mod viewport_audio;
// Window ▸ Rendering Debug: view modes, render overrides, pass timings, legend (ADR-7770).
pub mod render_debug_panel;
// The shared preview scene of the asset editors: lighting presets, environment intensity, floor and
// auto-rotate, `editor.preview_scene` (ADR-7771).
pub mod preview_scene;
// The viewport's preview sun and sky: its direction, the popup that aims it and the one-step add to
// the level (ADR-13270).
pub mod preview_sun;
// Outliner rows (ADR-7772): configuration warnings, change kind in place, columns, tags, row
// colors, badges and the unique-name marker.
pub mod change_kind;
pub mod config_checks;
pub mod outliner_columns;
// The editor's persisted files as frozen formats: the live shapes behind regia_core::editor_formats (ADR-7902).
pub mod user_formats;
// The Bulk Edit panel: a spreadsheet of entities or data assets by one type's fields, TSV copy
// and paste, fill down, one undo step per commit (`editor.bulk_edit_*`, ADR-7787).
pub mod bulk_edit_panel;
// OS file drops onto the editor (spec addendum § 8.7, ADR-7788).
pub mod os_drop;
// The chrome follows the OS contrast, text size and reduced motion (ADR-16831).
pub mod os_accessibility;
// Window ▸ Asset Jobs (spec addendum § 8.9, ADR-7788).
pub mod asset_jobs_panel;
// Export with dependencies and Import package (spec addendum § 8.9, ADR-7788).
pub mod asset_package;
// Window ▸ Project Health: one ranked list of the project's checks (ADR-7789).
pub mod project_health;
// The prefab Overrides window and Edit in place (UI parity addendum § 9.1-9.2, ADR-7790).
pub mod prefab_overrides_panel;
// Asset and graph diff against a git revision, and its read-only window (P-182, ADR-7799).
pub mod asset_diff;
pub mod diff_view;
// The World Map: a streamed level's cells loaded and unloaded in the edit world, saved per cell
// (`editor.world_*`, P-241, ADR-7802).
pub mod world_edit;
pub mod world_panel;

// Project debug palette, shared by settings and the agent.
mod debug_colors;
/// Modular kit palette and grid painting.
pub mod kit_paint;
/// Terrain rectangle selection, clipboard and heightmap interchange.
pub mod terrain_region;
// Terrain splines: roads that flatten the terrain under a spline (module docs in the file).
pub mod terrain_spline;

// Polygon BSP blockout evaluation (ADR-7809).
pub mod csg;

/// Blockout brush authoring and background baking.
pub mod blockout;

/// Isolated, sample-driven UI designer runtime and source inspection.
pub mod ui_designer_interactive;

/// Runtime-rendered theme gallery and document preview pages.
pub mod theme_gallery;
// Content Browser selection list, bulk actions, retarget / delete with replace, rich tooltip (ADR-7822).
pub mod content_actions;
// The Save all dialog: every dirty document with checkboxes, used by File ▸ Save all and the close (ADR-7822).
pub mod save_all_dialog;
// The missing-references dialog on opening a level or prefab: Fix, Fix all, Open anyway (ADR-13301).
pub mod missing_refs;
// The Outliner and Inspector on a launched or separate-process game (ADR-7833).
pub mod remote_world;
// Live link: edit-world edits mirrored into a running session by entity guid (ADR-7833).
pub mod live_link;

/// Undo history dock panel.
pub mod history_panel;

/// Recovery startup policy, markers and banner.
pub mod safe_mode;

/// Frozen-frame inspection and output previews.
pub mod frame_debugger;
// Revision control: git status badges, the Revision Control window, `editor.vcs_*` (ADR-7837).
pub mod vcs;
// View ▸ Color Vision for the editor chrome and the viewport (`editor.color_vision`, ADR-7838).
pub mod chrome_color_vision;

/// Named project launch recipes and their dialog.
pub mod launch_profiles;
/// Platform setup checks and actionable fixes.
pub mod platforms_panel;

/// Desktop and Android package byte reports.
pub mod size_report_panel;

// Selected gameplay inspection and bounded visual-log playback (P-319/P-320).
pub mod debug_overlay_selected;
pub mod visual_log_panel;

/// Session activity timeline (ADR-7841).
pub mod activity_panel;
/// Level review notes and their editor controls (ADR-7841).
pub mod review_notes;
// Floated panels as OS windows; single-window mode (ADR-7821).
pub mod os_windows;
// Hidden windows are not painted; what the editor does while its main window is hidden (ADR-16811).
pub mod window_visibility;
// Level variants: File ▸ New level variant…, diff saves, override marks, Revert to base (ADR-7823).
pub mod level_variant;
// The Terrain panel's non-destructive edit layers (P-236, ADR-7825).
pub mod terrain_layers;
// Play start options (player start, editor camera, a chosen start), time scale and mute (ADR-7829).
pub mod pie_controls;
// Device simulation in the play window: presets with cutout and safe area, touch emulation, a virtual gamepad (ADR-7829).
pub mod play_device;
// Game dock tabs: a separate-process play session shown in the editor (ADR-7831).
pub mod pie_process_view;

// Explicit LAN admission and editor presence (ADR-7842).
pub mod collab;

/// The in-editor hosted Agent panel.
pub mod agent_panel;
/// Hosted agent session lifecycle and protocol.
pub mod agent_sessions;
/// Preview of a staged proposal: the calls run in an aborted transaction (ADR-16409).
pub mod agent_staged_preview;
// The project browser's per-project tags, thumbnails and search, and the New level dialog's
// templates (`editor.recent_projects`, `editor.recent_projects_edit`, `editor.new_level`,
// `editor.level_templates`; ADR-7856, `book/agents/project-browser.md`).
pub mod level_templates;
pub mod recent_meta;
pub mod recording;
// The samples browser: Help ▸ Samples… and `editor.samples`. (A `///` here would join the
// module's own docs and resolve their links in this scope: rustdoc -D warnings.)
pub mod samples_browser;
// Import presets and the import dialog (P-150/P-151, ADR-7904).
pub mod import_dialog;
pub mod import_presets;

/// Read-only glTF geometry and rig diagnostics over the agent protocol.
pub mod gltf_lint_agent;

// Source-material check/fix extension methods (ADR-8061).
mod gltf_material_lint_agent;

/// Sound delivery-policy lint (ADR-8548).
pub mod audio_lint_agent;
/// Source and cooked clip diagnostics over the agent protocol (ADR-8549).
pub mod clip_lint_agent;
/// Read-only source-lint policy and rule catalog (ADR-8248).
pub mod content_lint_agent;
/// Kit check of a drop folder over the agent protocol: `kit.check`.
pub mod kit_check_agent;
/// The starter content pack's verify and list methods (ADR-12508).
pub mod starter_agent;

/// Cross-project user asset library.
pub mod content_library;

/// The Profiler's GPU resource browser with previews (ADR-8142).
pub mod gpu_browser;
/// The Profiler's Memory tab: categories with current and peak bytes, named snapshots and their
/// diff (ADR-8142).
pub mod memory_browser;
// Panel instances: several Outliners, Content Browsers and Inspectors (P-003, ADR-8105 (a)); the
// module documents itself (see `samples_browser`).
pub mod panel_instances;
/// Prefab edit mode's logic actions: Open graph / New graph for this prefab (P-165, ADR-8566).
pub mod prefab_logic;
// The Profiler's percent-of-frame mode, subsystem modules, monitors, loads and marks (P-304, P-307,
// P-312, P-314, P-318; ADR-8141).
pub mod profiler_modules;
/// Asset panels on the shared undo history (P-322 part b).
mod shared_panel_history;
/// Utility panels: UI-designer documents with a logic graph or Lua driver as dock panels (ADR-8189).
pub mod utility_panel;
/// Movable viewport control groups and per-user presets.
pub mod viewport_overlays;
// Version history of levels and documents, project duplicate (File ▸ Version History, ADR-7928).
pub mod version_history;

/// Source-lint jobs, Problems rows, and threshold edits (ADR-8391).
pub mod content_lint_jobs;
/// The dev transport between the editor and a game it launched on an Android device (ADR-8472).
pub mod device_transport;
/// The viewport's fog of war debug view (Show ▸ Fog of war).
pub mod fog_debug;
/// Package-hygiene policy, waivers and audit review (ADR-8399).
pub mod hygiene_policy;
// The graph toolkit every node-graph panel shares (P-186).
pub mod graph_kit;
// Content-chunk closure settings: content mode and entry roots, previews, unshipped pages (CT-26, ADR-8543).
pub mod closure_settings;
/// Preview renders off the UI thread: the Material Graph and rig previews, the camera preview warm-up (ADR-8584).
pub mod preview_worker;
// Default positions of the floating tool windows: a cascade inside the dock area (ADR-8589).
pub mod tool_windows;
// Terrain ▸ Import source (ADR-8541): count-source preview, staged off-thread import, guarded apply,
// cancel and reimport.
pub mod terrain_source_import;
// Terrain ▸ Erosion (ADR-16079): water carving and slope settling as a cancellable job, with its maps.
pub mod terrain_erosion_job;
// Terrain ▸ Overview (ADR-8596): registered overview bake as a cancellable job.
pub mod terrain_overview_job;
// The Match Rules panel: rule sets, playlists, the Game Rules picker (ADR-8738).
pub mod match_rules_panel;
// Play-in-editor match controls, the live match view and the match-rules overlays (ADR-8738).
pub mod match_rules_play;
// The editor's window and taskbar icon and its desktop app id (ADR-20000).
pub mod app_icon;
// Fast iterate: changed cooked files pushed into a launched game (P-300 part 1, ADR-10223).
pub mod fast_iterate;

/// Resolves the engine-workspace inheritance of a copied sample's `Cargo.toml` (KI-ED-012).
pub mod sample_manifest;
// Comment-preserving writes of the forms' RON text (ADR-10209).
pub mod ron_comments;
// The Terrain panel's brush sliders as `editor.terrain_brush_set` (ADR-10218).
pub mod terrain_brush_set;

/// The read-only Audio Patch inspector (`.audiopatch.ron`, ADR-10464).
pub mod audio_patch_panel;
// SpaceMouse in the editor's 2D panes and its fly camera (spec 29 § 2.3, ADR-7235):
// `editor.spacemouse_panes`.
pub mod spacemouse_panes;
// The Motion database inspector (spec 52 § 6, ADR-7235): `editor.motiondb_inspect`,
// `editor.motiondb_edit`.
pub mod motiondb_inspector;

// The interaction and motion layer: instant state changes, 100 ms overlay fades, the delayed braille spinner, density and tone (ADR-8705).
pub mod brand_motion;
// The Utility AI editor: `.utility.ron` / `.detutility.ron` curves, preview, live decision (gap AI-8).
pub mod utility_editor;
// The GOAP editor: `.goap.ron` facts, actions, goals, plan-from-state preview (gap BA-1).
pub mod goap_editor;
// The DSP graph editor: `config/audio_graph.ron` modulators and modulations (spec 130, ADR-10788).
pub mod dsp;

/// Content scale proof jobs and the read-only report method (CT-32, ADR-8684).
pub mod content_scale_jobs;
// The main viewport's last presented frame: the project thumbnail's source (ADR-8886).
pub mod last_viewport_frame;
// macOS editor conventions: Cmd shortcuts and Mac glyphs, Control+click, trackpad gestures, window
// scale, the native menu model (ADR-10152).
pub mod os_input;
// The AppKit menu bar of `os_input` (ADR-10152), compiled on the Mac only.
#[cfg(target_os = "macos")]
mod os_input_macos;
// The Rig Graph panel and viewport: posing a `.riggraph.ron` over the preview rig (spec 104 § 7, ADR-10769).
pub mod rig_graph_panel;
// The DSP graph's offline audition, `editor.dsp_audition` (spec 130 § 7, ADR-10787).
pub mod dsp_audition;
// Kept egui textures for viewport pane pictures and grid/outline stamps: one texture per pane,
// updated in place; unchanged stamps are not uploaded again (ADR-10809).
pub mod pane_stamps;
// The polygon-modeling mode of the viewport: selection, tools and the gizmo path over the `regia_gen::edit`
// kernel (spec 127 § 8, ADR-10879).
pub mod modeling;
// The play session's runtime renderer warmed for a game camera off the UI thread (PO-323).
pub mod play_warm;

/// Project upgrade confirmation and archive backups (ADR-11497).
pub mod project_upgrade;
// The acoustics section of the audio mixer dock (ADR-11235).
pub mod audio_acoustics_panel;
// Large-project editor soak: generated project, fixed command list, crash counter (ADR-11220).
pub mod large_project_soak;
// Navigation placement tools: links, anchors and per-triangle area paint (`editor.nav_place_link`, ADR-11424).
pub mod nav_link_tools;
// Entity references as text: copy a guid or hierarchy path, resolve it, paste it into a field (ADR-13232).
pub mod entity_reference;
// The dock tab brought forward on play and on stop, and the Output Log cleared on play (ADR-13414).
pub mod pie_dock;
// Where the play window opens and whether it stays on top (`editor.play_window_placement`, ADR-13414).
pub mod play_placement;
// IDE workspace and debug-launch files for the open project (`editor.ide_files`, ADR-13414).
pub mod ide_files;
// The viewport pane context menu: Play from here (ADR-13225).
pub mod viewport_context_menu;
// The launch bar's debug overlays: what a launched or separate-process game draws (ADR-13225).
pub mod launch_overlays_ui;
// Theme recipes: a whole UI theme from base color, accent, contrast, border width and corner radius (ADR-13113).
pub mod theme_recipe;
// The notification center: toasts, history, status-bar button, `editor.notifications*` (LAY-03, ADR-13107).
pub mod notifications;

mod curve_widget;

pub mod mesh_brush;
// The keyboard-only focus ring on every focusable widget (`editor.focus_ring`, ADR-12734).
pub mod focus_visible;
// The adaptive viewport grid: snap-step levels, distance fade, plane and major interval (VPD-01,
// ADR-13190).
pub mod grid_display;
// The menu bar's Prefab menu: the prefab actions on the selection (ADR-13419).
pub mod prefab_menu;

/// Window titles, startup display preferences and crash-safe session restore.
pub mod window_session;
// The Play button repeats the last play mode; Quick settings chooses the default (ADR-13366).
pub mod play_memory;
// Every pane's editor camera across a play session: the restore-after-play preference (ADR-14929).
pub mod play_cameras;
// The Console Variables panel: the console variable registry in list order, park and value source (ADR-13366).
pub mod console_vars_panel;
// The 2D pane zoom readout, steps, presets and selection framing (ADR-12771).
pub mod zoom2d;
// Go to a typed world position in the active viewport pane (ADR-12771).
pub mod go_to_position;
// Reset the selection's position, rotation or scale from the keyboard (ADR-12771).
pub mod transform_reset;
// Content Browser Unused and Recently opened filters, Delete unused (`editor.content_unused`, ADR-12785).
pub mod content_unused;
// Content Browser user filter chips kept in the preferences (`editor.content_chips`, ADR-12785).
pub mod content_chips;
// VFX emission-shape handles in the level viewport (`editor.vfx_shape_handles`, ADR-13331).
pub mod vfx_shape_handles;
// Collision from mesh: fitted colliders with a viewport preview, applied in one undo step (`editor.mesh_collision`, ADR-13310).
pub mod mesh_collision;
// Navigation that rebuilds itself while editing: dirty nav tiles, debounced preview rebuild (`editor.nav_auto_rebuild`, ADR-13247).
pub mod nav_auto_rebuild;
// Bake cost estimates and budgets before lightmap and GI bakes (`editor.bake_estimate`, ADR-13247).
pub mod bake_estimate;
// Dock tab appearance: tint by asset kind, close-button policy, label style (`editor.tab_appearance`, ADR-13317).
pub mod tab_appearance;
// Viewport UI preview: theme and language for runtime UI without project changes (`editor.preview_theme`, ADR-13377).
pub mod ui_theme_preview;
// Sprite sheet cutting: grid or island cuts into sprite images, a frame strip and an atlas (`editor.sprite_cut`, ADR-13237).
pub mod sprite_cut;
// Polygon-modeling agent surface and GLB export (`editor.model_new`, `editor.model_export`, ADR-13239).
pub mod modeling_export;
// Play-in-editor per-instance settings, per-instance output and console broadcast (`editor.pie_instances`, ADR-13432).
pub mod pie_instances;
// The Net tab's packet view: journaled play-world frames as bit trees, per-entity traffic (ADR-13396).
pub mod pie_packets;
// Scene statistics: textures, meshes, lights and entities of a scope, with costs and an agent twin (ADR-13396).
pub mod scene_stats;
// Audio session analysis in the mixer dock: event timeline, filter mute/solo, scope, spectrum, loudness (ADR-13425).
pub mod audio_debug_panel;
// Voice chat in the mixer dock: transmit and gate state, noise suppression, speakers with a mute switch (ADR-16837).
pub mod voice_chat_panel;
// Find usages for animation, procedural, state tree and behavior tree graphs (`editor.graph_find_usages`, ADR-13196).
pub mod graph_usages;
// The API reference viewer's model: agent methods, reflected types and the Lua mod API, searched
// and paged offline (`editor.api_reference*`, ADR-13556).
pub mod api_reference;
// Meaning-based asset search: the opt-in universal-search provider and `editor.meaning_search` (ADR-13135).
pub mod meaning_search;
// The level a play session starts from: open, default or picked, and the default-level dialog (ADR-13224).
pub mod play_target;
// Allocation queries with callstacks over memory snapshots (`editor.memory_allocations`, ADR-13385).
pub mod memory_callstacks;

// The guided first-hour walk-through: steps, checks and `editor.first_hour` (ADR-13133).
pub mod first_hour_guide;
// Sprite frame clips: sheet cells, per-frame durations, preview (`editor.sprite_clip_edit`, ADR-13636).
pub mod sprite_clip_editor;
// Content Browser Duplicate and drag onto folders: move, copy, name clashes (`editor.duplicate_assets`, ADR-12736).
pub mod content_copy;
// The backdrop blur behind overlays: markers, the paint-list split and the GPU blur (ADR-12879).
pub mod overlay_backdrop;
// What a screen reader says at each focus stop (`editor.a11y_speech`, ADR-13109).
pub mod a11y_reader;
// The Terrain panel's paint layer list: thumbnails, missing badges, Fill (`editor.terrain_paint_layers`, ADR-13278).
pub mod terrain_paint_layers;
// Delete warns about entity-field referrers and can clear them in the same undo step (`editor.delete_referrers`, ADR-13300).
pub mod delete_refs;
// Outliner batch rename: search and replace, tokens, counter, case (`editor.outliner_rename_many`, ADR-13300).
pub mod rename_many;
// Names entities after their mesh, material or main component (`editor.outliner_auto_name`, ADR-16857).
pub mod auto_name;
// Remote world branch actions: copy a live entity's path, save a live branch as a prefab (ADR-13624).
pub mod remote_branch;
// Pick in a separate-process game view, and the editor free camera over the game camera (ADR-13624).
pub mod remote_pick;
// The API Reference panel: search, pages, in-page find and example copy over the offline index (HLP-05, ADR-13621).
pub mod api_reference_panel;
// Outliner sibling reorder (between-row drops, Alt+Up/Down) and hover-open during drags (ADR-13586).
pub mod outliner_reorder;
// Box select modes, the keyboard box select, invert and descendants selection (`editor.select_invert`, ADR-13223).
pub mod region_select;
// Region growing from one seed over terrain cells, scatter, voxels and splats, and group transforms of the
// result (`editor.select_grow`, `editor.grow_transform`, ADR-16820).
pub mod grow_select;
// The Outliner's Prefab source cell (the prefab file by its .meta id) and Revision hover (ADR-13580).
pub mod outliner_prefab_source;
// Named render layers, config/render_layers.ron (format render-layers v1, ADR-13580).
pub mod render_layers;

/// Opt-in bounded loopback HTTP access for external extensions.
pub mod extension_http;

/// WGS84 anchor inspection for georeferenced terrain generation.
pub mod terrain_georeference;

/// Model-provider texture review staging and explicit asset publication.
pub mod generative_asset;

// Explicit source geometry repair (ADR-12145), editor-owned pipeline surface.
pub mod geometry_fix_agent;
// Build-profile pak encryption and the per-user content key (`editor.content_encryption`, ADR-13430).
pub mod content_encryption;
// Vertex painting on placed meshes: per-instance MeshPaint, one undo step per stroke (`editor.mesh_paint_stroke`).
pub mod mesh_paint;
// Writing vertex paint into the glTF source as vertex colors (`editor.mesh_paint_bake_source`).
pub mod mesh_paint_source;
// Painting the base color image of a placed mesh (`editor.mesh_paint_texture`).
pub mod mesh_paint_texture;
// Byte-preserving edits of vertex colors and images in a .gltf/.glb.
mod gltf_patch;
#[cfg(test)]
mod mesh_paint_persistence_tests;
// The editor icon set: vector icons in color families by domain, light-theme recolor and the
// icon saturation preference (`editor.icon_set`, ADR-13114).
pub mod icon_set;
// Icon color rules of the icon set: light-theme partners, saturation, readability floor.
pub mod icon_colors;
// Curve clean-up tools (bake, reduce, smooth, fix flips, remove redundant) and the retime box (`editor.curve_cleanup`, ADR-13589).
mod curve_cleanup;
// The curve editor's layouts (overlay, stacked, normalized), ghost, retime box and Clean up / View menus (ADR-13589).
mod curve_views;
// Quick settings on the project browser: language, theme, UI scale, default layout (ADR-13622).
pub mod quick_settings;

/// Editor radial context menu (spec 19 § 10.23).
pub mod radial_menu;
// Model-generated read-only prefabs and Create prefab from (`editor.prefab_from_model`, P-166, ADR-12509 (5)).
pub mod model_prefab;
// The input-method candidate window sits on the text caret (ADR-13934).
pub mod ime_place;

// Shared box handles for every volume-like component (`editor.volume_handles`, ADR-14141).
pub mod volume_handles;
// Per-pane camera modes: follow selection, rotation lock, field-of-view keys (`editor.pane_camera_mode`, ADR-14911).
pub mod pane_nav_modes;
// Launched-game IDE code watch, coalesced reload, structured diagnostics (`editor.launch_code_watch`, ADR-14453).
pub mod launch_code_watch;
// Terrain region mask: paint, subtract, show/hide, invert and clear (`editor.terrain_mask`, ADR-14465).
pub mod terrain_mask;
// Content Browser list columns, sorting, CSV export, flat recursive view and folder lock (`editor.content_columns`, ADR-13687).
pub mod content_columns;
// Place and replace with the Content Browser's asset, and the drop modifiers (ADR-14938).
pub mod content_place;

// A viewport pane's forced level of detail (`editor.set_viewport { lod }`, ADR-14956).
pub mod pane_lod;

// Mesh-data show flags: normals, tangents, vertices and pivots of the selection (ADR-14956).
pub mod mesh_data_overlay;

// The per-pane information overlay and `editor.viewport_info` (VPD-08, ADR-14912).
pub mod pane_info;
// Orthographic panes: the clip range fitted to the level or selection and linked pans and zooms (`editor.ortho_panes`, ADR-14910).
pub mod ortho_panes;

// Spline water bodies: rivers, lakes and ocean edges that carve the terrain (`editor.water_spline`, ADR-14915).
pub mod water_spline;
// Content Browser Copy submenu forms and pasted-reference resolution (`editor.asset_copy`, ADR-14936).
pub mod content_copy_forms;
// Content Browser Open in terminal / external program / file manager (`editor.open_external`, ADR-14936).
pub mod content_external;
// Entity-per-file level storage options, conversion, and git entity status (VCS-12, ADR-14901).
pub mod level_storage;
// Picking a loaded model on the off-screen orbit stage (`editor.model_pick`).
pub mod model_pick;
// Multi-frame profiler timeline range analysis, worker, and editor methods (`editor.profiler_*`, ADR-14888).
pub mod profiler_range;
// Timeline tab range strip, virtualized timer table, and span search (ADR-15101).
pub mod profiler_timeline_ui;
// Task links, critical path and per-core context switches for one frame (ADR-15118).
pub mod profiler_task_graph;
pub mod task_graph;
pub mod task_graph_layout;
// Timeline tab drawing of one frame's task links, critical path and context switches (ADR-15124).
pub mod profiler_task_graph_ui;
// Profiler capture menu: snapshot, markers, recent captures, rename and delete (ADR-15117).
pub mod profiler_captures;
// CSV export of profiler tables (`editor.profiler_export`, ADR-15116).
pub mod profiler_csv;
// Interactive UV editor data model, deterministic UV ops, checker preview and agent surface (`editor.uv_*`, ADR-14250).
pub mod uv_editor;
// Face-by-face grid cubes on a movable plane, baked as ordinary blockout brushes (ADR-15105).
pub mod grid_block;
// Recent AI ticks for the behavior tree and state tree editors: scrub, change jumps, enter/exit breaks (ADR-15129).
pub mod ai_history;
// Screenshot references and tolerance comparison for functional tests (ADR-15129).
pub mod screenshot_compare;
// Tests panel view model: paths, filter, grouping, presets, CSV (ADR-15129).
pub mod tests_view;
// A pane's view changes and camera steps (`editor.pane_view`, `editor.camera_step`, ADR-12769).
pub mod pane_view;
// The viewport panes' axis orientation widget (ADR-12769).
pub mod axis_widget;
// Remote and separate-process profiling sessions, LAN discovery, device claims, and Tracy hand-off (ADR-14889).
pub mod remote_sessions;
// Sessions panel: instance groups, the discovery pump, and per-tool pins (ADR-15242).
pub mod physics_recorder_panel;
pub mod sessions_panel;
// Convert to graph: a preset material becomes an editable material graph (`editor.material_convert_to_graph`, ADR-13386).
pub mod material_convert;
// Material analyzer: groups preset materials by base and parameter set (`editor.material_analyze`, ADR-13386).
pub mod material_analyzer;
// Sequence ▸ Render Queue: batch sequence render queue panel and agent methods (ADR-14896).
pub mod render_queue_panel;
// Tag manager: the declared gameplay tag tree, tag edits as undo steps, redirects and the inspector tag picker (`editor.tag_*`, ADR-13416).
pub mod tag_manager;
// The entity-kind picker's list rules: recent picks, favorite toggle and reorder (ADR-13268).
pub mod kind_picks;
// Recently placed, favorites, kind descriptions and quick create, kept per project (`editor.create_picks`, ADR-13268).
pub mod create_picks;
// Dock drop targets and the Move to dock map (`editor.panel_move`, ADR-13290).
pub mod dock_targets;
// One-click conversion of mesh sources to virtual geometry (meshlets, ADR-15261).
pub mod virtual_geometry;
// Three-tier design tokens (primitives, semantic aliases, modes), hot-reload and WCAG 2.x contrast gate (ADR-15346).
pub mod design_tokens;
// Shared stroke sampler for every editor brush (ADR-15275).
pub mod brush_stroke;
// Linux pen probe: whether a pen should open through Xwayland (ADR-15275).
pub mod pen_probe;

pub mod terrain_cover;

/// Input-driven terrain layer and scatter recipe tools.
pub mod terrain_rules;

// Token-styled buttons, text fields and status banners (ADR-16115).
pub mod controls;

// The editor line icons: house set plus editor additions, rasterized with resvg (`editor.icons`, ADR-16115).
pub mod icons;

// The main toolbar chrome: icon tool buttons, outlined clusters, the transform cluster and the
// centered play cluster with an overflow menu (ADR-16180).
pub mod toolbar_chrome;
// Dock tab chrome from the theme tokens: strip, tab states, active indicator and quiet close
// buttons (ADR-16180).
pub mod dock_chrome;
// Status bar meters: repaint rate, frame interval and resident memory in monospace numbers
// (ADR-16180).
pub mod status_chrome;
// Filter chips: pill toggles with an optional icon for filter rows (ADR-16180).
pub mod chip;
// Spline cut-and-fill corridor tool in the Terrain panel (spec 82 § 16, ADR-16089).
pub mod terrain_corridor;

// Tree-row chrome: icon toggles, indent guides and the full-row hover and selection fill (ADR-16181).
pub mod tree_rows;
// Inspector chrome: section headers with component icons, vector axis tags and the number scrub track (ADR-16181).
pub mod section_chrome;
// Dialog chrome: the fixed dialog window, the footer row and its Primary, Secondary and Danger buttons (ADR-16181).
pub mod dialog_chrome;
// Viewport gizmos and Inspector helpers for gear, rack-and-pinion, pulley and Hermite path joints (ADR-16716).
pub mod joint_gizmo;
pub mod joint_inspector;
// Diagnostics lines for hosted children that accept them (spec 146 § 10, ADR-16399).
pub mod agent_diag_push;
// Child-reported usage totals, the session budget gate, and provider quote estimates (ADR-16400).
mod agent_usage;
// Project brief: editor.brief_open and hosted brief lines (ADR-16398).
pub mod project_brief;
// Playtest checklists: manual and auto items, saved as an existing functional-test script (ADR-16410).
pub mod playtest_checklist;
// Launch-to-play stamp: process start through the first presented play frame (ADR-16417).
pub mod launch_timing;
// Per-entry before/after for edits applied outside staged review (`editor.activity_diff`).
pub mod activity_diff;
// Post-write checks after agent writes and Play hold (`validation.ron` v2, spec 32 § 14, ADR-16449).
pub mod write_check;
// Authored undo history entries, agent turns and project-wide history markers (spec 146 § 2, ADR-16448).
pub mod agent_turns;
pub mod history_author;
pub mod history_markers;
// Live Tuning dock: dials on a running game, through its agent server (ADR-16404).
pub mod live_tuning;
// Live Tuning pins: a field, script property, or setting stored as a user preset (ADR-16404).
pub mod tune_pins;
// Agent focus marker, changes outline and camera follow (spec 146 § 7, ADR-16516).
pub mod agent_presence;
// Static-mesh attachment points in `.meta` v5, mesh viewer editing, inspector attach targets and `editor.mesh_attach_points` (ADR-16599).
pub mod mesh_attach_points;

// Regressions for editor target size, focus, names, undo feedback and curve extrapolation.
#[cfg(test)]
mod kib_editor_accessible_controls;
// Out-of-process add-on manager, local update and start-on-open allowlist (ADR-15350).
pub mod addon_manager;
// Mesh maps: tangent-space bakes from a high mesh onto a low mesh (ADR-15356).
pub mod mesh_map_panel;

mod skin_decompose_agent;

/// Typed geometry-node authoring and cached mesh evaluation.
pub mod geometry_nodes;

/// Background mesh processing operators and their agent surface.
pub mod geometry_processing;

/// Session subdivision modifier and crease preview.
pub mod model_subdivision;
// `asset.texture_pack_export` and `asset.texture_effects` (ADR-16020).
mod texture_gpu_agent;

// Typed editor command macros: record a sequence of editor commands and replay them as one
// undo step (`editor.macro_*`, ADR-15264).
pub mod macros;
// Letter shortcuts by key position and the labels of the active keyboard layout (ADR-16754).
pub mod letter_keys;
pub mod mouse_shortcuts;
pub mod object_jump;

// A draft/commit edit session for modal dialogs and inspectors (ADR-15264).
pub mod edit_session;

pub mod gpu_recovery;
pub mod guarded_save;
mod write_health;

#[cfg(test)]
mod guarded_save_tests;
// The modal dialog stack: keys to the top dialog, the veil, toasts under dialogs (`editor.dialogs`, ADR-16010).
pub mod dialog_stack;
// A narrow main window shows its docked columns as one tab strip (`editor.dock_narrow`, ADR-16010).
pub mod narrow_dock;
