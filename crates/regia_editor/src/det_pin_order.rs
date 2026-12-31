// SPDX-License-Identifier: MPL-2.0
//! Fixed single-threaded order of the systems that share data in the editor app (ADR-16559, ADR-16664).
//!
//! Each list is the executable order of those systems. `install` gives each list to
//! `regia_app::pin_deterministic_order`, which orders conflicting pairs and stabilizes barrier
//! segments and main-lane order while keeping disjoint `Send` systems parallel. These lists are
//! not installed on `DefaultPlugins`.

use regia_app::pin_deterministic_order;
use regia_app::{First, FixedUpdate, Last, PostUpdate, PreUpdate, Render, Startup, Update};

/// Systems on `First` in single-threaded order.
const FIRST: &[&str] = &[
    "advance_replay_budget",
    "extension_schedule_boundary",
    "message_update_system",
    "enforce_freeze_pause",
    "update_time",
];

/// Systems on `FixedUpdate` in single-threaded order.
const FIXED_UPDATE: &[&str] = &[
    "lua_mods_tick",
    "step_driver",
    "shift_impact_fx_origin",
    "shift_vfx_origin",
    "sample_fixed",
];

/// Systems on `Render` in single-threaded order.
const RENDER: &[&str] = &["extract_proc_instances", "push_particle_lights"];

/// Systems on `Startup` in single-threaded order.
const STARTUP: &[&str] = &[
    "load_decal_library",
    "load_weather_config",
    "init_decal_pool",
    "ingest_static_decals",
    "load_pending_mods",
    "insert_empty_scene",
    "init_vfx_scene",
    "feedback_startup",
];

/// Systems on `Update` in single-threaded order.
const UPDATE: &[&str] = &[
    "tick_camera_shake",
    "update_decals",
    "tick",
    "sync_vfx_medium",
    "apply_pending_prefab_overrides",
    "drive_attached_emitters",
    "drive_far_flashes",
    "drive_shock_front_rings",
    "drive_persistent_fires",
    "gather_vfx_lights",
    "drive_fire_lights",
    "start_level_weather",
    "reload_vfx_files",
    "apply_effect_requests",
    "apply_crowd_caps",
    "sync_vfx_significance_view",
    "drive_hover_washes",
    "drive_thruster_plumes",
    "drive_crash_sequences",
    "publish_blast_gusts",
    "apply_decal_requests",
    "follow_anchored_decals",
    "collect_hidden_static_decals",
    "reload_changed_camera_files",
    "register_glass_effects",
    "glass_level_effects",
    "apply_glass_breach",
    "persist_extension_settings",
    "lua_mods_update",
    "procgen_schedule",
    "despawn_orphan_outputs",
    "reload_engine_shaders",
    "apply_shake_requests",
    "tick_vfx_scene",
    "ensure_runtime_layer",
    "upload_runtime_frame",
    "drive_precipitation_runtime",
    "drive_ambient_runtime",
    "sync_level_lightmap",
    "sync_additive_level_lightmaps",
    "sync_cell_lightmaps",
    "resolve_additive_receivers",
    "attach_level_receivers",
    "procgen_level_loaded",
    "procgen_update",
    "refresh_instance_colliders",
    "sync_output_root_layers",
    "biome_grass_handoff",
    "grass_rebake",
    "expire_breach_sounds",
    "feedback_update",
];

/// Systems on `PreUpdate` in single-threaded order.
const PRE_UPDATE: &[&str] = &[
    "refresh_network",
    "asset_hot_reload_system",
    "data_asset_hot_reload_system",
    "asset_server_update_system",
    "forward_asset_events<CookedImage>",
    "forward_asset_events<CookedTexture>",
    "forward_asset_events<CpuMesh>",
    "forward_asset_events<CookedStandardMaterial>",
    "drive_unbridged_replay",
    "update_spacemouse",
    "mirror_level_geometry",
    "process_requests",
    "process_scoped_requests",
    "ingest",
    "apply",
    "mesh_swap",
    "resolve_attachments",
    "refresh_load_sets",
    "level_lifecycle",
    "spawn_placed_levels",
    "resolve_pending_prefabs",
];

/// Systems on `PostUpdate` in single-threaded order.
const POST_UPDATE: &[&str] = &[
    "shift_takeover_poses",
    "drive_lightning",
    "update_prefetch_sources",
    "drive_job_shots",
    "drive_job_sequences",
    "apply_layer_switches",
    "follow_parked_parents",
    "follow_generator_layers",
    "collect_overlay",
    "draw_overlay",
    "draw_overlay",
    "run_cutscenes",
    "preroll_spawnables",
    "advance_players",
    "sync_spawnables",
    "apply_tracks",
    "sync_videos",
    "sync_subtitles",
    "sync_audio",
    "prepare_takeover",
    "drive_camera",
    "sync_effects",
    "drive_takeover",
    "drive_fade",
    "collect_take_cues",
    "record_take",
    "propagate_transforms",
    "blend_weather_volumes",
    "drive_cloud_weather",
    "drive_scene_wind",
    "drive_surface_weather",
    "drive_weather_air",
    "step_precipitation",
    "step_ambient_life",
    "step_ambient_birds",
    "follow_ambient_birds",
];

/// Systems on `Last` in single-threaded order.
const LAST: &[&str] = &[
    "tick",
    "advance_offscreen_warm",
    "capture_startup_work",
    "advance_live_capture",
    "tick",
    "advance_render_out",
    "tick_vcs_status_system",
    "advance_captures",
    "record_events",
    "advance_advise_verify",
    "tick_tools",
    "advance_hitch_report",
    "keep_muted",
    "advance_tile_waits",
    "tick_save_validation_system",
    "advance_waiters",
    "extension_frame",
    "advance_step",
    "observe_quit",
    "join_feedback_writers_on_exit",
    "dispatch",
    "tick_system",
    "sync_crash_pipeline_cache",
    "record_feedback_frame",
    "advance_idle_ledger",
    "edit_app::{{closure}}",
    "tick_write_check_worker_system",
    "remove_endpoint_on_headless_exit",
    "update_diagnostics",
    "tick",
    "record_pointer_claim_watch",
    "sync_state_pacing",
    "record_system_access",
    "sync",
    "update_loop_control",
];

/// Orders conflicting systems on the editor app's schedules while preserving
/// the single-threaded observable order.
pub(crate) fn install(app: &mut regia_app::App) {
    let world = app.world_mut();
    world.schedule_scope(First, |_world, schedule| {
        pin_deterministic_order(schedule, FIRST);
    });
    world.schedule_scope(FixedUpdate, |_world, schedule| {
        pin_deterministic_order(schedule, FIXED_UPDATE);
    });
    world.schedule_scope(Render, |_world, schedule| {
        pin_deterministic_order(schedule, RENDER);
    });
    world.schedule_scope(Startup, |_world, schedule| {
        pin_deterministic_order(schedule, STARTUP);
    });
    world.schedule_scope(Update, |_world, schedule| {
        pin_deterministic_order(schedule, UPDATE);
    });
    world.schedule_scope(PreUpdate, |_world, schedule| {
        pin_deterministic_order(schedule, PRE_UPDATE);
    });
    world.schedule_scope(PostUpdate, |_world, schedule| {
        pin_deterministic_order(schedule, POST_UPDATE);
    });
    world.schedule_scope(Last, |_world, schedule| {
        pin_deterministic_order(schedule, LAST);
    });
}
