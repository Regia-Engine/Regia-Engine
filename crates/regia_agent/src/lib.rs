// SPDX-License-Identifier: MPL-2.0
//! Agent protocol server: the JSON-RPC 2.0 surface over the engine for AI agents and tools
//! (MCP adapter in `regia_cli`).
//!
//! Specification: `docs/specs/23-agent-native.md`; transport: ADR-014. [`AgentPlugin`] starts a
//! loopback WebSocket server, writes `<project>/.regia/agent/endpoint.json` and a bearer token,
//! and answers requests at frame boundaries. Every method of the protocol is described in
//! [`schema`] — the MCP tool list and `agent.schema` are generated from the same table, so they
//! cannot drift apart.
//!
//! The runtime handlers live in private area modules: `discovery` (§ 3.1), `scene` (§ 3.2),
//! `assets` (§ 3.3), `seeing` (§ 3.4), `playtest` (§ 3.5), `events` (§ 3.7) and `framework`
//! (specs/14 M9); `safety` holds the permission profiles, audit log and provenance records
//! (§ 5). Editor-side tools (import, cook, staged review) arrive with the editor surface.
//!
//! # How the pieces fit
//!
//! [`AgentPlugin`] starts a loopback WebSocket server at `finish`, writes the endpoint/token into
//! `.regia/agent/`, and injects an [`AgentInbox`]. Each frame `PreUpdate` drains requests and
//! routes them to the area handlers — `play.*` ([`AgentTimeControl`] drives pause, step, time
//! scale, `wait_until`, `expect`, input injection) and `seeing.*` (screenshots, image comparison)
//! are the two most-used groups. [`schema`] describes every method and feeds `agent.schema`,
//! `agent.hello` and the MCP tool list from one table.
//!
//! See `book/user-guide/agent-protocol.md` and `book/agents/protocol.md`.

use regia_agent_content::assets;
use regia_agent_content::assets_texture_sets;
use regia_agent_core::closest;
#[cfg(test)]
use regia_agent_core::error_explanations;
use regia_agent_core::golden_paths;
use regia_agent_core::method_limits;
use regia_agent_core::owner_only;
#[cfg(test)]
use regia_agent_core::param_shapes;
use regia_agent_core::render_out_values;
use regia_agent_core::settings;
use regia_agent_play::audio;
use regia_agent_play::audio_convolution;
use regia_agent_play::audio_emitters;
use regia_agent_play::audio_loudness;
use regia_agent_play::audio_meters;
use regia_agent_play::audio_mix;
use regia_agent_play::audio_session;
use regia_agent_sim::ai_reasoners;
use regia_agent_sim::ai_squads;
use regia_agent_sim::anim;
// The live program-loudness meter (ADR-7227).
use regia_agent_play::audio_music;
use regia_agent_play::audio_program_loudness;
use regia_agent_play::audio_voice_selection;
use regia_agent_play::audio_zones;
use regia_agent_play::calibration;
pub use regia_agent_play::capabilities;
use regia_agent_render::ambient_tint;
use regia_agent_render::baked_gi_visibility;
use regia_agent_render::bindless_report;
use regia_agent_render::camera_cut;
pub use regia_agent_world::bake_export;
use regia_agent_world::camera_raycast;
pub mod client;
use regia_agent_render::clouds;
use regia_agent_sim::convex_decomposition;
#[cfg(test)]
mod core_tests;
#[cfg(test)]
mod coverage_calls;
use regia_agent_content::crash;
use regia_agent_render::csm_splits;
mod demo;
mod discovery;
mod dispatch;
use regia_agent_render::draw_integrity;
pub mod endpoint;
use regia_agent_content::endpoint_conflict;
pub use regia_agent_core::error_codes;
pub use regia_agent_core::extension;
pub use regia_agent_core::json_depth;
pub use regia_agent_play::events;
use regia_agent_play::explosion;
use regia_agent_play::feedback;
use regia_agent_render::exposure;
use regia_agent_render::exposure_settings;
// The compact agent tool list (ADR-15305): find_tool / describe_tool / call_tool.
mod agent_tools;
// `privacy.scrub_preview`: the crash, log and settings redaction pipelines (ADR-14441).
use regia_agent_play::fire_shock;
use regia_agent_render::forward_lite;
use regia_agent_render::frame_gen;
pub mod frame_watch;
use regia_agent_play::framework;
mod functest;
// Material quality levels and the flat ambient's own color (ADR-14655).
/// The services the functional-test runner needs from the agent: a play session installs them too.
pub use functest::hooks as functional_test_hooks;
use regia_agent_content::privacy;
use regia_agent_render::blue_noise;
use regia_agent_render::frame_pipelining;
use regia_agent_render::gi_debug;
use regia_agent_render::gi_denoise;
use regia_agent_render::gizmos;
use regia_agent_render::glass;
use regia_agent_render::hair;
use regia_agent_render::headless_draw;
use regia_agent_render::material_quality;
use regia_agent_render::output_dither;
use regia_agent_render::sun_shadow_range;
use regia_agent_world::gi_mode;
mod hitch;
use regia_agent_content::import_report;
use regia_agent_content::loading;
pub use regia_agent_content::manifest_edit;
use regia_agent_content::pacing;
use regia_agent_core::image;
use regia_agent_core::params;
#[cfg(test)]
use regia_agent_core::path_testing;
use regia_agent_play::inspector;
use regia_agent_play::mobile;
use regia_agent_play::perf_overlay;
use regia_agent_render::hwrt;
use regia_agent_render::level_baked_gi_stream;
use regia_agent_render::look;
use regia_agent_render::mask_decals;
use regia_agent_render::material;
use regia_agent_render::material_clock;
use regia_agent_render::material_detail;
use regia_agent_render::material_rough_transmission;
use regia_agent_render::material_shading;
use regia_agent_render::material_thin_film;
use regia_agent_render::material_vertex_ao;
use regia_agent_render::material_weathering;
use regia_agent_render::memory;
use regia_agent_render::mist;
use regia_agent_render::oit;
use regia_agent_render::parallel_encode;
use regia_agent_sim::morph;
use regia_agent_sim::motion_matching;
use regia_agent_sim::nav;
use regia_agent_sim::nav_authoring;
use regia_agent_sim::nav_lanes;
use regia_agent_sim::nav_links_stream;
use regia_agent_sim::nav_world;
use regia_agent_world::level_baked_gi;
use regia_agent_world::lightmaps;
use regia_agent_world::physics;
use regia_agent_world::pick;
mod playtest;
pub use regia_agent_core::protocol;
pub use regia_agent_play::plugins;
use regia_agent_render::primitive;
use regia_agent_render::probe_specular;
use regia_agent_render::quality;
use regia_agent_world::quick;
use regia_agent_world::quick_app;
mod reference;
use regia_agent_render::render;
mod render_out;
use regia_agent_render::render_profile;
use regia_agent_render::render_stats;
mod replay;
// Replays recorded input against the frame-time budget (book/agents/replay-budget.md, ADR-16866).
mod replay_budget;
use regia_agent_core::result_schema;
use regia_agent_core::safety;
use regia_agent_core::scene;
pub use regia_agent_core::schema;
use regia_agent_play::runloop;
use regia_agent_play::runtime;
use regia_agent_sim::rig;
mod seeing;
pub mod server;
use regia_agent_content::states;
use regia_agent_play::spacemouse;
use regia_agent_play::sprite2d;
use regia_agent_play::state_hash;
use regia_agent_render::shadow_stability;
use regia_agent_render::shots;
use regia_agent_render::skinning;
use regia_agent_render::subsurface;
use regia_agent_sim::spatial_query;
use regia_agent_world::smart_object;
use regia_agent_world::smart_object_v2;
// `render.set_light_profile`: IES light profiles (ADR-2592).
use regia_agent_content::telemetry;
use regia_agent_play::light_profiles;
use regia_agent_play::tags;
use regia_agent_render::temporal_chart;
use regia_agent_render::temporal_quality;
use regia_agent_render::texture_sets;
use regia_agent_world::terrain;
use regia_agent_world::terrain_parity;
// `render.set_anisotropy`: run-time material anisotropic filtering (ADR-14590).
use regia_agent_render::material_anisotropy;
// Bindless step 5 (ADR-1110): texture table growth and GPU residency feedback.
pub use regia_agent_play::os_accessibility;
use regia_agent_render::debris;
use regia_agent_render::texture_residency;
// Planar reflection views (ADR-14607).
use regia_agent_render::planar_reflections;
mod ui;
use regia_agent_play::ui_a11y;
use regia_agent_play::ui_a11y_audit;
use regia_agent_play::ui_a11y_platform;
use regia_agent_play::ui_accessibility;
use regia_agent_play::ui_icons;
use regia_agent_play::ui_layers;
// `ui.screens` (book/agents/ui-screens.md, ADR-1563 l).
use regia_agent_play::conversation;
use regia_agent_play::dialogue_ui;
use regia_agent_play::input_rebind;
use regia_agent_play::ui_inspect;
use regia_agent_play::ui_list;
use regia_agent_play::ui_localization;
use regia_agent_play::ui_motion;
use regia_agent_play::ui_nav;
use regia_agent_play::ui_parity;
use regia_agent_play::ui_parity2;
// Lobby list, scoreboard, radar, world markers, target brackets (book/agents/ui-game-widgets.md, ADR-2958).
use regia_agent_play::ui_game_widgets;
use regia_agent_play::ui_screens;
use regia_agent_play::ui_shortcuts;
use regia_agent_play::ui_text;
use regia_agent_play::ui_text_shape;
use regia_agent_play::ui_theme_mode;
use regia_agent_play::ui_tween;
use regia_agent_render::upscalers;
use regia_agent_render::vfx;
use regia_agent_render::visbuffer;
use regia_agent_render::weather;
use regia_agent_render::weather_effects;
// Scroll containers (book/agents/ui-scroll.md, ADR-520).
use regia_agent_play::ui_scroll;
// `render.swapchain` and `platform.paths` (ADR-525).
use regia_agent_content::icc_profiles;
use regia_agent_render::paths;
// `platform.cache_cap` (ADR-8011).
use regia_agent_content::cache_cap;
use regia_agent_render::swapchain;
// `render.set_gi_sampling`: ZH3 or L1 evaluation of the baked GI SH (ADR-1377).
use regia_agent_render::gi_sampling;
// Split baked GI volumes and the brick-loop probe (ADR-2618).
use regia_agent_world::baked_gi_volumes;
// Per-method contract: example, error codes, limits, cost (ADR-1034).
pub use regia_agent_core::contract;
// Froxel fog local-light pick (ADR-1365).
use regia_agent_render::fog_lights;
use regia_agent_render::fog_shadow;
// Draw counters and skinned instancing (book/agents/skinned-instancing.md, ADR-1368).
use regia_agent_render::skinned_stats;
// Water bodies in the runtime frame (book/agents/water.md, ADR-1399).
use regia_agent_world::water;
// Grass field (book/agents/terrain-grass.md, ADR-1400).
use regia_agent_render::vfx_crash;
use regia_agent_world::terrain_grass;

// Terrain ground variation and late-winter surfaces (book/agents/terrain-late-winter.md, ADR-1408).
use regia_agent_world::ground_look;
// The haze's Ångström colour (book/agents/low-sun.md, ADR-1408).
use regia_agent_render::aerosol;
// The daylight grey-card calibration (book/agents/daylight-calibration.md, ADR-1425).
use regia_agent_render::daylight;
// Terrain debug views on a running frame (book/agents/terrain-debug-views.md, ADR-1447).
use regia_agent_world::terrain_debug;
// Post volumes and the physical camera (book/agents/post-volumes.md, ADR-1464).
use regia_agent_render::post_volumes;
// The frame profiler: flame capture, the call tree, capture files (ADR-2323).
mod profiler;
// Ranked profiler causes (book/agents/profiler.md, ADR-16416).
pub mod profiler_advise;
// Material physical tile size and 16-bit height-map inspection (ADR-15974).
use regia_agent_render::material_real_size;
// Montages, sync groups and motion warping (book/agents/montages.md, ADR-1465).
use regia_agent_sim::anim_montage;
use regia_agent_sim::anim_warps;
// Data tables: list, read, edit, validate, export (book/agents/data-tables.md, ADR-1466).
use regia_agent_content::tables;
// Asset registry queries without loading assets (book/agents/asset-registry.md, ADR-1466).
use regia_agent_content::registry;
// Localization: locale, fallback chain, resolve, pseudo, validator, plural (book/agents/localization.md, ADR-1466).
use regia_agent_play::loc_tools;
use regia_agent_play::localization;
// `physics.cloth_stats` for the XPBD cloth solver (book/agents/cloth.md).
pub use regia_agent_render::breadcrumbs;
pub use regia_agent_sim::cloth;

// `abilities.*`: attributes, effects and abilities (book/agents/abilities.md, spec 53).
pub use regia_agent_play::abilities;
pub mod trace;
// `update.status` / `update.check`: a game's self-update state (book/agents/update.md).
pub use regia_agent_content::update;
// `startup.report`: start-up ladder rung, open-files limit, update-check switch (book/agents/startup.md).
pub use regia_agent_play::startup_report;
// LAN bundle handoff (book/agents/companion-handoff.md, ADR-16512).
use regia_agent_content::handoff;
// Ray-cast vehicles (book/agents/vehicles.md).
use regia_agent_world::vehicles;
// Hover craft and `.vehicle.ron` (book/agents/vehicles.md, ADR-2301).
use regia_agent_world::hovercraft;
// Scoped callers: out-of-process tools on their own tokens (book/agents/editor-tools.md, ADR-1523).
#[cfg(test)]
mod liveness_tests;
#[cfg(test)]
mod plugins_tests;
pub mod scope;
#[cfg(test)]
mod scope_tests;
// Show your work: the dispatcher's pacing hook for a mounted presenter (book/agents/presenter.md,
// ADR-15799, ADR-16639).
pub mod presenter;
// Voice capture and loopback (book/agents/voice.md, specs/16 § 3b).
use regia_agent_play::voice;
use regia_agent_play::voice_chat;
// World streaming and HLOD data model (book/agents/world-streaming.md, ADR-1566).
use regia_agent_world::stream;
mod world_streaming;
// The OpenXR seam on the agent protocol (book/agents/xr.md, ADR-1571).
use regia_agent_play::xr;
// The frame graph: passes, slots and registered host passes (book/agents/render-graph.md, ADR-1552).
use regia_agent_render::render_graph;
// The `.render_job.ron` job file of sequence-driven render-out (book/agents/render-jobs.md, ADR-1616).
pub use regia_agent_play::render_job;
// Sequence players: .seq.ron + .shots.ron playback and camera takeover (book/agents/sequence-player.md, ADR-1614).
use regia_agent_content::sequence_player;
// Per-camera shake sensors and plain shakes (book/agents/camera-shake.md, ADR-1619).
use regia_agent_play::camera_shake;
use regia_agent_play::walk_bob;
use regia_agent_render::showcase_camera;
use regia_agent_world::camera_framework;
use regia_agent_world::camera_interior;
use regia_agent_world::camera_rail;
pub use regia_agent_world::panel_calls;
// Per-object shadow LOD hints (book/agents/shadow-lod-hint.md, ADR-1622).
use regia_agent_render::shadow_lod_hint;
// The shader-permutation policy (book/agents/permutation-policy.md, ADR-2026).
use regia_agent_render::render_permutations;
// `curves.*` over curve tables (book/agents/curve-tables.md, spec 51, ADR-1649).
pub use regia_agent_play::curve_tables;
// `chooser.*` over chooser tables and bindings (book/agents/choosers.md, spec 51, ADR-1649).
pub use regia_agent_play::choosers;
// Named terrain holes and runtime height patches (book/agents/terrain-runtime.md, ADR-1595).
use regia_agent_world::terrain_runtime;
// Mesh-layer seam report (book/agents/terrain-mesh-layers.md, ADR-8291).
use regia_agent_world::terrain_seam;
// Heightmap export/import and the shared wind (book/agents/terrain-editing.md, ADR-1853).
use regia_agent_world::terrain_heights;
// Tilemap writes and auto-tiling rules (book/agents/2d.md, ADR-1889).
use regia_agent_play::tilemap_edit;
// Painted mesh instances (ADR-1936).
use regia_agent_world::terrain_scatter_paint;
// Destruction level 2 on the agent protocol (book/agents/destruction.md, ADR-1597).
use regia_agent_world::destruction;
// Networking status, peers and the network conditioner (book/agents/net.md, ADR-1600).
use regia_agent_world::net;
// Lockstep desync diagnosis: net.desync, net.desync_inject (book/agents/net-desync.md, ADR-8455).
use regia_agent_world::net_desync;
// Lockstep match replays: net.replays, net.replay_audit (book/agents/net-lsreplay.md, ADR-8513).
use regia_agent_world::net_lsreplay;
// Published external replication stats: net.external_stats (book/agents/net-external-replication.md, ADR-8892).
use regia_agent_world::net_external_stats;
// Published shared base stats: net.shared_base_stats (book/agents/net-shared-base.md, ADR-16965).
use regia_agent_world::net_shared_base_stats;
// Contact-lead drawn pose blending: net.drawn_contact (book/agents/net-drawn-contact.md, ADR-17379).
use regia_agent_world::net_drawn_contact;
// The net model and replication layer (book/agents/net-model.md, net-replication.md, ADR-1643).
use regia_agent_world::net_model;
// State-tree compile / control / reload / debug (book/agents/state-tree.md, spec 38, ADR-1639).
use regia_agent_sim::logic;
use regia_agent_world::state_tree;
// Behavior tree get / edit / validate / live (book/agents/behavior-tree-editor.md, ADR-2408).
use regia_agent_world::ai_bt;
// The studio gradient / equirect environment (ADR-1653).
mod studio_environment;
// Foliage wind and the dynamic-caster shadow class (book/agents/foliage-wind.md, ADR-2028).
use regia_agent_render::foliage_wind;
// `fuzz.targets` / `fuzz.run` (book/agents/fuzzing.md, ADR-1917).
mod fuzz;
pub mod fuzz_targets;
mod studio_lighting;
// Procedural generators and graphs (book/agents/procgen.md, ADR-1640).
mod procgen;
// Net relevance, priority and budgets (book/agents/net-relevance.md, ADR-1662).
use regia_agent_world::net_relevance;
// `net.replay_*` (book/agents/net-replay.md, ADR-3021).
use regia_agent_world::net_replay;
// Net proxy interpolation (book/agents/net-interpolation.md, ADR-1662).
use regia_agent_world::net_interp;
// The net state channel and send-loop scale (book/agents/net-state-channel.md, ADR-1950).
use regia_agent_world::net_state;
// The entropy stage's per-connection counters (book/agents/net-entropy.md, spec 72 § 18, ADR-3315).
use regia_agent_world::net_entropy;
// Content chunks, DLC and chunk delivery (book/agents/content-chunks.md, spec 40, ADR-1667).
use regia_agent_content::content;
// Level directories, data layers and placed levels (book/agents/levels-layers-instances.md, spec 37).
use regia_agent_world::level_tools;
// The session lifecycle and the dedicated-server host (book/agents/net-session.md,
// net-dedicated-server.md, ADR-1663).
use regia_agent_world::net_server;
// A dedicated server's kept world: server.save_now, server.persistence_status, server.restore
// (book/agents/net-server-persistence.md, ADR-3354).
mod net_server_persistence;
use regia_agent_world::net_session;
// Spline components (book/agents/splines.md, specs/64 § 2.3, ADR-1664).
use regia_agent_render::splines;
// Biome areas, claims, statistics and definitions (book/agents/biomes.md, ADR-1665).
use regia_agent_world::biome;
mod procgen_tiles;
// Wave Function Collapse on an inline tileset or sample (book/agents/procgen.md).
use regia_agent_world::procgen_wfc;
// Schedule profiling: a generator's graph at chosen thread counts (book/agents/procgen.md, ADR-2724).
use regia_agent_world::procgen_profile;
// Video playback (specs/50, ADR-1670, book/agents/video-playback.md).
use regia_agent_play::video;
// The video renderer half: frame source state and transport controls (ADR-2044, book/agents/media-render.md).
use regia_agent_play::media;
// Save stores, quicksave, save status and character move-to (book/agents/save-flow.md, spec 91, ADR-1691).
use regia_agent_play::save_flow;
// Character controller polish and the ragdoll budget (book/agents/character-physics.md, ADR-1693).
use regia_agent_sim::character_physics;
// Active ragdolls: PD motors, balance and get-up (book/agents/ragdoll-active.md, ADR-2498).
use regia_agent_sim::ragdoll_active;

// Traversal moves: swim, ladders, mantle and vault (book/agents/character-traversal.md, ADR-2971).
use regia_agent_sim::character_traversal;
// Dynamic GI tiers over the SDF-traced probes (book/agents/dynamic-gi.md, ADR-1679).
use regia_agent_world::dynamic_gi;
// Net client prediction (book/agents/net-prediction.md, ADR-1793).
use regia_agent_world::net_predict;
// Net lag compensation (book/agents/net-lag-compensation.md, ADR-1752).
use regia_agent_world::net_lagcomp;
// Montage authoring: describe, edit, slot tables, reverse and time-stretch (spec 34, ADR-1870).
use regia_agent_sim::anim_montage_edit;
// Retarget quality report and crowd animation status (book/agents/retarget-crowds.md, ADR-1857).
use regia_agent_sim::anim_crowd;
// Live retargeting sessions (book/agents/bvh-import.md).
use regia_agent_sim::anim_retarget_live;
// Runtime lens effects: ghost flare, dirt, chromatic aberration (book/agents/lens-effects.md, ADR-1863).
use regia_agent_render::lens_effects;
// The crash fireball as a level camera sees it (book/agents/crash-fireball.md, ADR-1498).
use regia_agent_render::vfx_crash_fireball;
use regia_agent_render::vfx_systems;
// Two-phase occlusion of the depth prepass (book/agents/occlusion.md, ADR-1887).
use regia_agent_render::occlusion;
use regia_agent_render::radiance_cache;
// Lobbies and matchmaking (book/agents/net-lobbies.md, ADR-1877).
use regia_agent_world::net_lobby;
// Networked characters: moving bases and root motion (book/agents/net-character.md, ADR-1905).
use regia_agent_world::net_character;
use regia_agent_world::net_vehicle;
// Networked hover hulls (book/agents/net-hover.md, ADR-8819).
use regia_agent_world::net_hover;
// Dialogue lines (book/agents/dialogue-subtitles.md, ADR-1882).
use regia_agent_play::dialogue;
// Cue sets on the caption board (book/agents/dialogue-subtitles.md, ADR-1882).
use regia_agent_play::subtitle_sets;
// The destruction chunk draw path (book/agents/destruction-draw.md).
use regia_agent_play::destruction_draw;
// Start-up work and idle memory: `app.startup_work`, `memory.idle_ledger` (book/agents/startup-idle.md, ADR-2987).
pub mod startup_idle;
// Pak update diffs: what shipping new paks over old ones costs (book/agents/content-chunks.md,
// spec 22 T2.14, ADR-3322).
use regia_agent_content::pak_diff;
// Sight acquire and lose cones (book/agents/perception-hysteresis.md, ADR-4586).
use regia_agent_sim::perception_hysteresis;
// The camera as a physical actor and the startled bird (book/agents/camera-body.md, ADR-1502).
use regia_agent_play::bird;
use regia_agent_play::camera_body;
// The local transport (spec 23 § 2): a Unix domain socket or a Windows named pipe beside the
// WebSocket listener, with the platform seam in `platform/` (book/agents/local-transport.md,
// ADR-5708).
pub mod local;
mod platform;
// Forest flythrough: placement queries, corridor clearance and carve, motion LOD, wake sway (book/agents/forest-flythrough.md, ADR-1503).
use regia_agent_world::forest;
// Covered overview flags for one viewer (book/agents/covered-overview.md, ADR-8333).
use regia_agent_world::unit_view;
// Presentation physics counters (book/agents/presentation-physics.md, ADR-8356).
use regia_agent_play::presentation_physics;
// Dev versus package access traces (book/agents/package-parity.md, ADR-8428).
use regia_agent_content::package_parity;
// Leashed photo mode (book/agents/photo-mode.md, ADR-8415).
use regia_agent_play::photo;
// In-world AI debug layers (book/agents/ai.md, ADR-8463).
use regia_agent_sim::debug_layers;
// Bounded frame summary for a separate process (book/agents/remote-profiling.md, ADR-15242).
use regia_agent_content::frame_capture_remote;
// Silhouette-clipped parallax occlusion (book/agents/silhouette-pom.md, ADR-16683).
pub use frame_capture_remote::PreparedFrameSummary;
use regia_agent_render::material_silhouette_pom;
// Playtest detectors and the replay evidence frame (spec 41 §§ 14.1 and 14.4, ADR-16403).
mod play_detect;
// Navmesh player driver through input bindings (spec 41 § 14.2, ADR-16452).
mod play_driver;
// Far-field horizon panorama (book/agents/horizon-backdrop.md, ADR-16492).
use regia_agent_world::horizon;

use std::path::PathBuf;

use regia_app::prelude::*;

// The stats overlay and bandwidth view JSON, shared with the editor's play-in-editor methods.
pub use agent_tools::{ProvidedMethods, ToolFilter, find_tools};
pub use discovery::{GUIDE_TOPICS, GuideTopic, guide_mentions, mentions_token};
pub use dispatch::AgentInbox;
pub use dispatch::process_requests;
pub use dispatch::{LocalReply, call_local};
pub use events::AgentEventLog;
pub use hitch::{HitchDrive, HitchSessions};
pub use net_session::{stats_value as net_stats_value, traffic_value as net_traffic_value};
pub use pick::{Pick2dHandler, Pick2dHook};
pub use playtest::{AgentTimeControl, INJECTED_PAD_DEVICE, INJECTED_PADS, evaluate_predicate, is_waiting};
pub use procgen::{PlantExportHook, ProcGraphDocRoute, ProcGraphRouteDeny};
pub use replay_budget::ReplayBudgetSessions;
pub use safety::params_hash;
pub use safety::{AgentConfig, AgentPermissions};
pub use safety::{
    AuditEntry, AuditLog, AuditObserver, ChangeLog, MAX_AUDIT_ENTITIES, MAX_AUDIT_PATH_BYTES, audit_targets,
    unix_ms_now,
};
pub(crate) use settings::{AGENT_DISPATCH_SCHEDULE, scratch_out_dir};
pub use settings::{AgentEndpoint, AgentSettings};
pub use splines::{SplineEdit, SplineEditLog};
pub use ui::{UiAgentHost, UiHostCall, UiHostError};

/// Installs the built-in extension methods on the world's
/// [`AgentExtension`](extension::AgentExtension) (ADR-1809): `curves.*` (spec 51 curve tables),
/// `chooser.*` (spec 51 choosers), `abilities.*` (spec 53), `physics.cloth_stats`, and (ADR-2307)
/// `render.breadcrumbs` plus the `telemetry.mark`/`range_open`/`range_close`/`trace`/
/// `screenshot_mark` trace methods (spec 54), `update.status`/`update.check` (ADR-14850), and
/// `handoff.serve` / `handoff.status` / `handoff.cancel` / `handoff.receive` (ADR-16512). They live on
/// the extension (ADR-1649) rather than the runtime schema table, and answer
/// `{ available: false }` (`{ plugin: false }` for cloth) in an app without their plugin.
/// [`AgentPlugin`] calls this; calling it again (or a module's own installer) replaces the rows
/// with the same ones.
pub fn install_builtin_extensions(world: &mut World) {
    curve_tables::install_curve_table_methods(world);
    choosers::install_chooser_methods(world);
    abilities::install_ability_methods(world);
    cloth::install_cloth_methods(world);
    // GPU breadcrumbs and the trace recorder (spec 54, ADR-2307): registering costs nothing per
    // frame; the fault injector stays with test hosts (`breadcrumbs::install_breadcrumb_methods`).
    breadcrumbs::install_breadcrumb_read_methods(world);
    trace::install_trace_methods(world);
    // Self-update state and a background check (ADR-14850); neither downloads nor installs.
    update::install_update_methods(world);
    // This launch's start-up decisions (ADR-16006): ladder rung, open-files limit, update checks.
    startup_report::install_startup_methods(world);
    handoff::install_handoff_methods(world);
}

/// The names of the methods [`install_builtin_extensions`] registers, in registration order
/// (`cargo xtask agent-coverage` checks their guide topic, book row, tests and contract).
#[must_use]
pub fn builtin_extension_methods() -> Vec<&'static str> {
    let mut world = World::new();
    install_builtin_extensions(&mut world);
    world
        .get_resource::<extension::AgentExtension>()
        .map(extension::AgentExtension::method_names)
        .unwrap_or_default()
}

/// Starts the protocol server. Included in `regia::DefaultPlugins` with the `agent` feature
/// (dev builds).
#[derive(Default)]
pub struct AgentPlugin;

impl Plugin for AgentPlugin {
    fn build(&self, app: &mut App) {
        // `render.sequence` plays shot sequences on game time (no-op when a game added it).
        regia_framework::shots::player::install(app);
        // `sequence.player` runs sequence players and their camera takeover (no-op when a game added it).
        regia_framework::sequencer::player::install(app);
        // The resource inspector reads render targets back: they need COPY_SRC, which only a
        // dev build with the agent adds (`regia_render::resource_inspector`).
        regia_render::set_debug_readback(true);
        // Curve tables, choosers, abilities and cloth: extension methods every agent app lists
        // (ADR-1809); a host's own `AgentExtension` rows are added on top of these.
        install_builtin_extensions(app.world_mut());
        app.init_resource::<AgentSettings>()
            .init_resource::<AgentTimeControl>()
            .init_resource::<hitch::HitchSessions>()
            .init_resource::<replay_budget::ReplayBudgetSessions>()
            .init_resource::<render_out::RenderOutJobs>()
            .init_resource::<live_capture::LiveCaptureController>()
            .init_resource::<dispatch::RateLimit>()
            .init_resource::<safety::AgentSession>()
            .init_resource::<safety::ChangeLog>()
            .init_resource::<events::AgentEventLog>()
            .init_resource::<AppTypeRegistry>();
        // Off unless `Regia.toml [dcc_feed]` enables it; costs one atomic load when idle.
        #[cfg(feature = "dcc-feed")]
        app.add_plugins(dcc_feed::DccFeedPlugin::default());
        // `kinds::describe` names this schedule as `unread` while the system-access record is
        // pending, so `AGENT_DISPATCH_SCHEDULE` must match the label below (spec 101 § 6.3).
        debug_assert_eq!(format!("{:?}", PreUpdate), AGENT_DISPATCH_SCHEDULE);
        app
            // `quit.request` writes a close message and reads the policy; a host without
            // `PlatformPlugin` (editor, headless tools) still needs both registered (ADR-1582).
            .add_message::<regia_platform::WindowCloseRequested>()
            .init_resource::<regia_platform::ClosePolicy>()
            .add_systems(
                PreUpdate,
                // Requests that queue UI input (`ui.click`) must land before the UI drains its
                // bridge in the same frame; the drain is conditional, so without this edge it can
                // be skipped before the queue is filled and the input arrives a frame late.
                (
                    seat::refresh_network,
                    dispatch::process_requests,
                    // Scoped tokens (out-of-process tools, ADR-1523): no-op without a ScopedInbox.
                    dispatch::process_scoped_requests,
                )
                    .chain()
                    .before(regia_ui::agent_bridge::drain_bridge),
            )
            // `replay.play` on a player that has no sim bridge (ADR-1519).
            .add_systems(PreUpdate, replay::drive_unbridged_replay)
            // A level-loaded map's cooked geometry for the terrain mesh-layer methods (KI-WD-023,
            // ADR-10491): mirrored before the dispatcher answers.
            .add_systems(
                PreUpdate,
                terrain_mesh_layers::mirror_level_geometry.before(dispatch::process_requests),
            )
            .add_systems(
                Last,
                (
                    playtest::advance_step,
                    playtest::advance_waiters,
                    procgen_tiles::advance_tile_waits,
                    hitch::advance_hitch_report,
                    profiler_advise::advance_advise_verify,
                    seeing::advance_captures,
                    render_out::advance_render_out,
                    live_capture::advance_live_capture,
                    loading::advance_offscreen_warm,
                    events::record_events,
                ),
            )
            // In `First` the published phases, spans and frame index are all the ended frame's.
            .add_systems(First, replay_budget::advance_replay_budget)
            // A frame-bound request's connection reads this mark (ADR-16903).
            .add_systems(
                Last,
                (seeing::expire_captures, dispatch::end_agent_frame)
                    .chain()
                    .after(seeing::advance_captures)
                    .after(render_out::advance_render_out),
            )
            // `input.pointer_claims` watches (ADR-7976): idle until a watch is armed.
            .add_systems(
                Last,
                input_pointer_claims::record_pointer_claim_watch
                    .run_if(resource_exists::<input_pointer_claims::PointerClaimWatch>),
            )
            // A `render.out_job` seeks the shot player to its render clock before the player
            // drives the camera (ADR-1616).
            .add_systems(
                PostUpdate,
                render_out::drive_job_shots.before(regia_framework::shots::ShotDriveSet),
            )
            // ... and every external-clock sequence player before the sequencer advances (ADR-1614).
            .add_systems(
                PostUpdate,
                render_out::drive_job_sequences.before(regia_framework::sequencer::SequencerSet::Advance),
            )
            .add_systems(
                PostUpdate,
                stream::draw_overlay
                    .run_if(stream::overlay_on)
                    .run_if(resource_exists::<regia_render::gizmos::GizmoConfigStore>),
            )
            .add_systems(
                Lifecycle,
                (remove_endpoint_on_exit, follow_lifecycle_with_advertiser),
            )
            .add_systems(Last, remove_endpoint_on_headless_exit);
        // `project.describe` runs inside `PreUpdate`: `Last` records that schedule's system access
        // once, after the first request asks for it (spec 101 § 6.3). Idle until then.
        app.init_resource::<regia_scene::kind::systems::SystemAccessRecord>()
            .add_systems(
                Last,
                regia_scene::kind::systems::record_system_access
                    .run_if(regia_scene::kind::systems::record_pending),
            );
        // A game started muted (`REGIA_PLAY_MUTED=1`, the editor's Game tab clients) stays muted
        // until `play.mute` unmutes it; the system is idle while not muted.
        play_view::install_start_muted(
            app.world_mut(),
            regia_core::brand::env_var(play_view::START_MUTED_ENV)
                .ok()
                .as_deref(),
        );
        app.add_systems(Last, play_view::keep_muted.run_if(play_view::play_muted));
        // `app.startup_work`'s snapshot and `memory.idle_ledger`'s frame count (ADR-2987).
        if !app.has_plugin(std::any::type_name::<startup_idle::StartupWorkPlugin>()) {
            app.add_plugins(startup_idle::StartupWorkPlugin);
        }
        // Playtest detectors (spec 41 § 14.1). The sampler is idle until a detector is armed.
        play_detect::install(app);
        // Navmesh player driver (spec 41 § 14.2). Idle until playtest.drive starts.
        play_driver::install(app);
        // Live audio, water, display and look writes for the in-game settings panel (ADR-16502).
        crate::settings_panel::install_host(app);
    }

    fn finish(&self, app: &mut App) {
        let settings = app.world().resource::<AgentSettings>().clone();
        let project = endpoint::resolve_project_dir(settings.project_dir.as_deref());
        // `REGIA_AGENT_DIR` first, with or without a project (specs/41 § 2.8), then the project,
        // then the per-user data directory.
        let private_endpoint = app.world().contains_resource::<PerUserAgentEndpoint>();
        let advertisement = if private_endpoint {
            endpoint::reader_dir(project.as_deref(), default_data_dir(app))
        } else {
            endpoint::advertise_dir(project.as_deref(), || {
                default_data_dir(app).map(|logs| logs.with_file_name("agent"))
            })
        };
        let Some(dir) = advertisement else {
            tracing::warn!(target: "regia_agent", "no project or data directory; agent server disabled");
            return;
        };

        // Permissions (.regia/agent.toml) and the audit log live in the project (specs/23 § 5).
        if let Err(err) = endpoint::prepare_dir(&dir) {
            tracing::warn!(target: "regia_agent", "cannot create {}: {err}", dir.display());
        }
        let permissions = match &project {
            Some(project) => safety::AgentPermissions::load(project),
            None => safety::AgentPermissions::default(),
        };
        let allow_fast_quit = permissions.allows(schema::Permission::Play);
        if permissions.config.read_only {
            tracing::info!(
                target: "regia_agent",
                "read_only mode: every permission class except \"read\" will be denied"
            );
        }
        app.insert_resource(permissions);
        // A stage change carries the open audit log (ADR-11635): the same file and the same line
        // numbering, so the next stage's lines continue `seq` instead of restarting at 1.
        let audit_path = dir.join("audit.jsonl");
        let carried_log = app
            .world()
            .get_resource::<safety::AuditLog>()
            .is_some_and(|log| log.path.as_deref() == Some(audit_path.as_path()));
        if !carried_log {
            app.insert_resource(safety::AuditLog::open(audit_path));
        }
        if let Some(observer) = app.world().get_resource::<safety::AuditObserver>().copied() {
            (observer.ready)(app.world_mut());
        }

        // `plugin.*` read the project's extensions even when the game linked none of them. A game
        // with `regia::register_extensions!` installs the plugin itself (specs/57 § 3.1). The
        // engine's `extensions/` is discovered too, as the editor and a game's dev run do.
        if !private_endpoint
            && let Some(project) = &project
            && !app
                .world()
                .contains_resource::<regia_framework::extension::ExtensionRegistry>()
        {
            plugins::project_extension_plugin(project).build(app);
        }

        // A stage change keeps the server (ADR-11184): the client stays connected, the endpoint
        // stays advertised, and no second listener opens.
        regia_app::stage::carry_resource::<AgentInbox>(app);
        // A wait can name the next stage: retain its reply channel and absolute deadline.
        regia_app::stage::carry_resource::<playtest::WaitQueue>(app);
        regia_app::stage::carry_resource::<render_out::RenderOutBoard>(app);
        regia_app::stage::carry_resource::<AgentEndpoint>(app);
        regia_app::stage::carry_resource::<regia_platform::bonjour::ServiceAdvertiser>(app);
        regia_app::stage::carry_resource::<server::ListenerBinding>(app);
        regia_app::stage::carry_resource::<local::LocalServer>(app);
        regia_app::stage::carry_resource::<transport::TransportStatus>(app);
        regia_app::stage::carry_resource::<safety::AuditLog>(app);
        // The connection's identity and its `events.read` / `agent.changes` cursors stay valid.
        regia_app::stage::carry_resource::<safety::AgentSession>(app);
        regia_app::stage::carry_resource::<safety::ChangeLog>(app);
        // A collision observed at startup stays on `agent.hello` after a stage change.
        regia_app::stage::carry_resource::<endpoint_conflict::EndpointConflict>(app);
        regia_app::stage::carry_resource::<automation::AutomationTokens>(app);
        regia_app::stage::carry_resource::<seat::ProjectSeat>(app);
        events::AgentEventLog::carry_across_stages(app);
        // A running `play.step` is answered `stage_changed` before its world drops.
        playtest::answer_step_at_stage_change(app);
        if app.world().contains_resource::<AgentInbox>() {
            tracing::debug!(target: "regia_agent", "agent server kept by the stage change");
            return;
        }
        // A dev launch on a device (ADR-8472, dev builds only) names the loopback port the editor
        // forwards to and the one-time token it made; otherwise a new token, and the port the host or
        // `REGIA_AGENT_PORT` names, or a random one (ADR-16022).
        let dev_agent = app
            .world()
            .get_resource::<regia_framework::dev_launch::DevLaunch>()
            .and_then(|launch| launch.agent.clone())
            .filter(|_| regia_framework::dev_launch::ENABLED);
        let transport = app
            .world()
            .get_resource::<transport::AgentTransport>()
            .copied()
            .unwrap_or_default();
        let dev_grant = dev_agent.as_ref().map(|agent| agent.token.clone());
        let token = endpoint::new_token();
        let (port, lan_host, port_named) = match dev_agent {
            Some(agent) => (agent.port, agent.host, false),
            None => {
                let named = match transport.named_port(|name| std::env::var(name).ok()) {
                    Ok(named) => named,
                    Err(text) => {
                        // Whoever set it waits for the app at a port it would never hear about.
                        tracing::warn!(
                            target: "regia_agent",
                            "agent server not started: {}={text:?} is not a port (0 to 65535)",
                            transport::AGENT_PORT_ENV
                        );
                        return;
                    }
                };
                (named.unwrap_or(0), None, named.is_some())
            }
        };
        let lan_host = if seat::current(app.world_mut()) == seat::Seat::Off {
            None
        } else {
            lan_host
        };
        // A dev launch that names its host (iOS, no port forward; spec 140 § 6.5) gets the LAN
        // listener that admits only that host; everything else keeps loopback.
        let grants = automation::AutomationTokens::from_launch(seat::root(app.world()));
        if let Some(token) = dev_grant {
            grants.issue_device_launch(token);
        }
        app.insert_resource(grants.clone());
        let started = server::start_project_grants(
            token.clone(),
            port,
            lan_host,
            transport::ListenerRules::new(transport.limits, allow_fast_quit),
            dir.clone(),
            grants,
        );
        let server = match started {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(target: "regia_agent", "agent server not started (port {port}): {err}");
                return;
            }
        };
        if let Some(host) = lan_host {
            // stdout, so `devicectl device process launch --console` shows the address to dial.
            println!("regia agent listening {} (dev host {host})", server.addr);
            // An agent-driven device gets no touches, so the OS idle timer would lock the screen
            // and suspend the app mid-run (iPhone, ADR-10786): keep it on for the dev session.
            app.insert_resource(regia_platform::KeepScreenOn(true));
            // The Mac also finds the listener without the console (spec 140 § 6.5).
            if let Some(id) = regia_platform::bonjour::bundle_id() {
                advertise_lan_listener(app, &id, server.addr.port());
            }
        }
        // The local transport (spec 23 § 2): a Unix domain socket or a Windows named pipe in
        // the agent directory, same messages, no TCP port. Failure never takes the WebSocket
        // listener down; an unwritable advertisement just leaves the transport undiscoverable.
        let local = local::start_project(
            token.clone(),
            &dir,
            Some(server.progress.clone()),
            transport.limits,
        );
        let url = format!("ws://{}", server.addr);
        let advertised = protocol::Endpoint {
            url: url.clone(),
            pid: std::process::id(),
            protocol: protocol::PROTOCOL_VERSION.into(),
            token_file: dir.join("token").display().to_string(),
            app: regia_platform::paths::exe_stem(),
        };
        // Read the previous file before this process replaces it. A live other pid, with
        // `REGIA_AGENT_DIR` unset, is a collision; the write below still wins.
        if let Some(owner) = endpoint_conflict::observe(&dir) {
            app.insert_resource(owner);
        }
        let written = endpoint::write(&dir, &advertised, &token);
        if let Err(err) = &written {
            tracing::warn!(target: "regia_agent", "cannot write {}: {err}", dir.display());
        }
        let mut status = transport::TransportStatus {
            limits: transport.limits,
            url: url.clone(),
            port: server.addr.port(),
            port_named,
            websocket: server.stats.clone(),
            local: None,
        };
        match local {
            Ok(Some(local)) => {
                status.local = Some((local.address.clone(), local.stats.clone()));
                if let Err(err) = endpoint::write_socket(&dir, &local.address) {
                    tracing::warn!(target: "regia_agent", "local transport not advertised: {err}");
                }
                app.insert_resource(local);
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(target: "regia_agent", "local transport not started: {err}");
                // The socket's listener is the better answer: it is the process a client reaches.
                // One that `observe` found already keeps the start time read from its own file.
                let known = app
                    .world()
                    .get_resource::<endpoint_conflict::EndpointConflict>()
                    .map(|known| known.pid);
                if let Some(owner) = endpoint_conflict::socket_owner(&err)
                    && known != Some(owner.pid)
                {
                    app.insert_resource(owner);
                }
            }
        }
        let endpoint_file = dir.join("endpoint.json");
        tracing::info!(
            target: "regia_agent",
            "agent protocol {} listening on {url} (endpoint: {})",
            protocol::PROTOCOL_VERSION,
            endpoint_file.display()
        );
        if port_named {
            // Last, so the discovery files are in place when a script reads the line. One write
            // keeps it whole beside other output; a closed stdout is the reader's choice.
            let file = written.is_ok().then_some(endpoint_file.as_path());
            let mut line = transport::listening_line(&url, server.addr.port(), std::process::id(), file);
            line.push('\n');
            let mut out = std::io::stdout().lock();
            let _ = std::io::Write::write_all(&mut out, line.as_bytes())
                .and_then(|()| std::io::Write::flush(&mut out));
        }
        app.insert_resource(status)
            .insert_resource(server.binding)
            .insert_resource(AgentInbox(server.inbox))
            .insert_resource(server.progress)
            .insert_resource(AgentEndpoint { dir, url });
    }
}

/// Requests a per-process advertisement and audit log outside the project. The project's
/// configured permission grants are still loaded for this server.
#[derive(regia_ecs::prelude::Resource)]
pub struct PerUserAgentEndpoint;

/// Fallback location when there is no project directory: next to the session logs.
pub(crate) fn default_data_dir(app: &App) -> Option<PathBuf> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        regia_platform::paths::default_log_dir()
    }
    #[cfg(target_os = "android")]
    {
        let android = app.world().get_resource::<regia_platform::AndroidAppHandle>()?;
        regia_platform::paths::default_log_dir(&android.0)
    }
}

/// Advertises the LAN listener over Bonjour. The listener works without it, so a refusal is only
/// reported (`lifecycle.get`).
fn advertise_lan_listener(app: &mut App, bundle_id: &str, port: u16) {
    use regia_platform::bonjour::{ServiceAdvert, ServiceAdvertiser, system_registrar};
    match ServiceAdvert::agent(bundle_id, port) {
        Ok(advert) => {
            app.insert_resource(ServiceAdvertiser::new(advert, system_registrar()));
        }
        Err(code) => {
            tracing::warn!(target: "regia_agent", code, "the agent listener is not advertised");
        }
    }
}

/// Withdraws the Bonjour advertisement while the app is suspended.
fn follow_lifecycle_with_advertiser(
    lifecycle: Res<regia_platform::AppLifecycle>,
    advertiser: Option<ResMut<regia_platform::bonjour::ServiceAdvertiser>>,
) {
    if let (Some(event), Some(mut advertiser)) = (lifecycle.last_event, advertiser) {
        advertiser.on_lifecycle(event);
    }
}

fn remove_endpoint_on_exit(
    lifecycle: Res<regia_platform::AppLifecycle>,
    endpoint: Option<Res<AgentEndpoint>>,
) {
    if lifecycle.last_event == Some(regia_platform::LifecycleEvent::WillTerminate)
        && let Some(endpoint) = endpoint
    {
        // Only our own advertisement: a successor started during the overlap keeps its file.
        endpoint::remove_if_advertising(&endpoint.dir, &endpoint.url);
        endpoint::remove_socket_if_ours(&endpoint.dir);
    }
}

/// `Last`: an app without a window runner ends its run loop on the update that writes [`AppExit`]
/// (`quit.request`, `--exit-after-frames`) and never sees the window runner's `WillTerminate`, so
/// it removes its own endpoint here; clients then find no app instead of a refused connection
/// (ADR-5131). That is a headless renderer (`HeadlessRender(true)`), and an agent host without
/// the render plugin (a dedicated server, a CLI tool) unless a window runner gave it a primary
/// window. Windowed apps keep removing it at `WillTerminate` (an editor may still cancel a quit).
fn remove_endpoint_on_headless_exit(
    mut exits: MessageReader<AppExit>,
    headless: Option<Res<regia_render::HeadlessRender>>,
    windows: Query<(), With<regia_platform::PrimaryWindow>>,
    endpoint: Option<Res<AgentEndpoint>>,
) {
    if exits.read().count() == 0 {
        return;
    }
    let windowed = match headless {
        Some(headless) => !headless.0,
        None => !windows.is_empty(),
    };
    if windowed {
        return;
    }
    if let Some(endpoint) = endpoint {
        endpoint::remove_if_advertising(&endpoint.dir, &endpoint.url);
        endpoint::remove_socket_if_ours(&endpoint.dir);
    }
}

// The DCC scene feed (book/agents/dcc-feed.md, specs/60, ADR-1669, ADR-1891).
#[cfg(feature = "dcc-feed")]
pub mod dcc_feed;
mod dcc_feed_surface;
pub use scene::require_not_feed_owned;

// Reading and writing the files those paths name, checked again at the open (ADR-16773).
pub use regia_agent_core::confined_fs;
// Confining file paths from requests (ADR-1816).
pub use regia_agent_core::req_path;
// Post-volume format v3: per-volume LUT switch and gizmo outlines (book/agents/post-volumes.md, ADR-2323).
use regia_agent_render::post_volume_extras;
// Photographic grade curve samples (book/agents/grade-tools.md, ADR-15276).
pub use image::base64 as base64_encode;
use regia_agent_render::grade_curve;
pub use render_out::{BOARD_ANSWER_AFTER, RenderOutBoard, RenderOutFileSync, SyncFile, run_product_job};
pub use replay::ReplayRoots;
pub use seeing::GpuDisabled;
// The editor's Montage timeline calls the `anim.montage_*` handlers directly (ADR-2031).
pub use anim_montage_edit::{MontageEditHistory, montage_describe, montage_edit};
// The Montage panel's slot-table editor calls the slot handlers directly (sprint w9-anim-authoring).
pub use anim_montage_edit::{montage_slot_edit, montage_slots};
// Direct `anim.montage_slot_edit` notices for the Montage panel's journal (ADR-10513).
pub use anim_montage_edit::{SlotEditNotice, SlotEditObserver, SlotReplacedText};
// The forward shader's frame-level studio axis (book/agents/forward-studio-axis.md, ADR-2308).
use regia_agent_render::render_forward_studio;
// The terrain's caster proxy for the ray-traced sun (book/agents/hwrt.md, ADR-2310).
use regia_agent_world::terrain_trace_proxy;
// Per-material foliage sway (book/agents/foliage-wind.md, ADR-2304).
use regia_agent_render::material_sway;
// `assets.collision_report`: cooked `collision_*` proxies of a glTF (ADR-2341).
pub use regia_agent_content::collision_report;
// Ambience that matches the picture: wind bed, point spots, footsteps (book/agents/audio-ambience.md, ADR-2442).
use regia_agent_play::audio_ambience;
// `assets.voxel_far`: a cooked voxel far proxy's levels, memory and switch distances (ADR-2445).
pub use regia_agent_content::voxel_far;
// The stochastic SSR cost probe and cost bound (book/agents/ssr-cost.md, ADR-2557).
use regia_agent_render::ssr_cost;
// Ambient life: motes, insects, leaves and birds (book/agents/ambient-life.md, ADR-3024).
use regia_agent_render::ambient_life;

// Spec 23 agent-protocol gaps (ADR-2346): long-running jobs (`agent.job_status`, `agent.job_cancel`),
// `agent.run_tests`, `agent.open_in_editor`, staged review (`review.*`) and the request side of
// `regia mcp --http`.
#[cfg(test)]
mod gaps_tests;
pub use regia_agent_content::mcp_http;
pub use regia_agent_content::open_in_editor;
pub use regia_agent_core::jobs;
pub mod review;
pub mod run_tests;

// Spec 23 § 3.6 code methods (ADR-5707): `agent.build_game` and the agent side of
// `agent.hot_reload` (the editor hook lives in `regia_editor::code_reload`).
pub mod build_game;
pub use regia_agent_content::hot_reload;

// `agent.golden_test`, `agent.bless_golden` and the owner-only accept behind `regia golden accept`
// (ADR-2821).
pub mod golden_tools;

// An exiting app removes only its own advertised endpoint (audit-concurrency-1103 agent M4).
#[cfg(test)]
mod endpoint_exit_tests {
    use super::*;

    fn advertised(url: &str, pid: u32) -> protocol::Endpoint {
        protocol::Endpoint {
            url: url.into(),
            pid,
            protocol: protocol::PROTOCOL_VERSION.into(),
            token_file: String::new(),
            app: "test".into(),
        }
    }

    fn exiting_app(dir: &std::path::Path, url: &str) -> App {
        let mut app = App::new();
        app.insert_resource(regia_platform::AppLifecycle {
            last_event: Some(regia_platform::LifecycleEvent::WillTerminate),
            ..Default::default()
        })
        .insert_resource(AgentEndpoint {
            dir: dir.to_path_buf(),
            url: url.into(),
        })
        .add_systems(Update, remove_endpoint_on_exit);
        app
    }

    /// During a restart overlap the successor has already advertised itself; the old instance's
    /// exit used to delete the successor's `endpoint.json`, so clients found no app.
    #[test]
    fn exit_keeps_a_successors_endpoint_and_removes_its_own() {
        let dir = regia_test_utils::unique_temp_dir("agent-endpoint-exit");
        let ours = "ws://127.0.0.1:40001";
        let successor = "ws://127.0.0.1:40002";
        endpoint::write(
            &dir,
            &advertised(successor, std::process::id().wrapping_add(1)),
            "next",
        )
        .expect("successor writes");
        let mut app = exiting_app(&dir, ours);
        app.update();
        let (kept, token) = endpoint::read(&dir).expect("the successor's endpoint is still there");
        assert_eq!(kept.url, successor);
        assert_eq!(token, "next");

        endpoint::write(&dir, &advertised(ours, std::process::id()), "ours").expect("we write");
        app.update();
        assert!(
            !dir.join("endpoint.json").exists(),
            "an app's own endpoint is removed at exit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn headless_app(dir: &std::path::Path, url: &str, headless: bool) -> App {
        let mut app = App::new();
        app.add_message::<AppExit>()
            .insert_resource(regia_render::HeadlessRender(headless))
            .insert_resource(AgentEndpoint {
                dir: dir.to_path_buf(),
                url: url.into(),
            })
            .add_systems(Update, remove_endpoint_on_headless_exit);
        app
    }

    /// ADR-5131 (demo defect 6): a headless app's exit left its `endpoint.json` behind, so the
    /// next client got "connection refused". It is removed on the update that writes `AppExit`;
    /// a windowed app keeps it until `WillTerminate`, and nothing is removed without an exit.
    #[test]
    fn a_headless_exit_removes_its_own_endpoint() {
        let dir = regia_test_utils::unique_temp_dir("agent-endpoint-headless-exit");
        let ours = "ws://127.0.0.1:40003";
        endpoint::write(&dir, &advertised(ours, std::process::id()), "ours").expect("we write");
        let mut windowed = headless_app(&dir, ours, false);
        windowed.world_mut().write_message(AppExit::Success);
        windowed.update();
        assert!(
            dir.join("endpoint.json").exists(),
            "the window runner removes it later"
        );

        let mut app = headless_app(&dir, ours, true);
        app.update();
        assert!(dir.join("endpoint.json").exists(), "no exit, no removal");
        app.world_mut().write_message(AppExit::Success);
        app.update();
        assert!(
            !dir.join("endpoint.json").exists(),
            "removed at the headless exit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An agent host without the render plugin (a dedicated server, a CLI tool): no
    /// `HeadlessRender`, and a primary window only when a window runner made one.
    fn render_less_app(dir: &std::path::Path, url: &str, window: bool) -> App {
        let mut app = App::new();
        app.add_message::<AppExit>()
            .insert_resource(AgentEndpoint {
                dir: dir.to_path_buf(),
                url: url.into(),
            })
            .add_systems(Update, remove_endpoint_on_headless_exit);
        if window {
            app.world_mut()
                .spawn((regia_platform::Window::default(), regia_platform::PrimaryWindow));
        }
        app
    }

    /// An agent host without the render plugin (no window runner, no `WillTerminate`) must not
    /// leave its `endpoint.json` behind, so the exit removal does not key on
    /// `HeadlessRender(true)`. Without a window it is removed at its exit; a render-less app that
    /// has a window keeps it until `WillTerminate`, like a windowed renderer.
    #[test]
    fn a_render_less_agent_host_removes_its_own_endpoint_at_exit() {
        let dir = regia_test_utils::unique_temp_dir("agent-endpoint-render-less-exit");
        let ours = "ws://127.0.0.1:40004";
        endpoint::write(&dir, &advertised(ours, std::process::id()), "ours").expect("we write");
        let mut windowed = render_less_app(&dir, ours, true);
        windowed.world_mut().write_message(AppExit::Success);
        windowed.update();
        assert!(
            dir.join("endpoint.json").exists(),
            "a window runner removes it later"
        );

        let mut app = render_less_app(&dir, ours, false);
        app.update();
        assert!(dir.join("endpoint.json").exists(), "no exit, no removal");
        app.world_mut().write_message(AppExit::Success);
        app.update();
        assert!(
            !dir.join("endpoint.json").exists(),
            "removed at the render-less exit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
// physics.time_of_impact: angular CCD sweep query (ADR-2423).
use regia_agent_sim::physics_toi;
// The particle liquid's `fluid.*` methods (book/agents/fluid.md, ADR-2441).
pub use regia_agent_sim::fluid;
// The trust-on-first-use store of server keys (book/agents/net-trust.md, ADR-2416).
use regia_agent_world::net_trust;
// The terrain editing remainder: the level's terrain, grass density, scatter rules (ADR-2411).
use regia_agent_world::terrain_level;
// Boot movies, text cues, visibility pause, decode pool and file validation (ADR-2410,
// book/agents/video-boot-and-cues.md).
use regia_agent_play::media_boot;
// The read-only `mods://` file system: mods.list/mount/unmount/order/hash/read (book/agents/mods.md, ADR-2418).
mod mods;
// Product viewer contracts: configurator.contract_check / contract_schema (book/agents/configurator-contracts.md, ADR-2480).
use regia_agent_content::configurator;
// Product configurator runtime: configurator.open_product/options/set_pick/build/resolve (book/agents/configurator.md, ADR-2534).
use regia_agent_content::configurator_runtime;
// Product viewer drag view and packages: viewer.view_simulate / pack_verify (book/agents/viewer-view.md, ADR-2540).
use regia_agent_content::viewer_view_pack;
// The product viewer's renderer: viewer.capabilities/render_still/env_info (book/agents/viewer-renderer.md, ADR-2539).
mod viewer;
// The product viewer's cheap looks: looks.list/material/cut/render_board (book/agents/product-looks.md, ADR-2538).
mod looks;
// XR walk mode (book/agents/xr-walk.md, ADR-2457).
use regia_agent_play::xr_walk;
// Stochastic many-light sampling: the evaluation pass and the CPU reference
// (book/agents/many-light-sampling.md, ADR-2470).
use regia_agent_render::many_light;
// Entity kinds and the project map: kinds.list/of/lint, project.describe (book/agents/entity-kinds.md, ADR-2488).
use regia_agent_core::kinds;
// The shared cook cache: cook.cache_stats (book/agents/cook-cache.md, ADR-2612).
use regia_agent_content::cook_cache;
// Wheel surface effects: vfx.vehicle_fx, vfx.vehicle_fx_set (book/agents/vehicle-fx.md, ADR-3274).
use regia_agent_render::vehicle_fx;
// Player accessibility assists (ADR-2646): input.assists, audio.mono, render.color_vision.
use regia_agent_play::audio_mono;
use regia_agent_play::input_assists;
use regia_agent_play::input_haptics;
use regia_agent_play::input_joysticks;
use regia_agent_play::render_color_vision;
// Culture formatting preview: ui.format_preview (book/agents/ui-localization.md, ADR-2698).
use regia_agent_play::ui_format;
// `render.frame_work`: device-independent frame work counts (book/agents/frame-work.md, ADR-2711).
use regia_agent_render::frame_work;
// Trailers: physics.trailers, trailer_couple, trailer_uncouple, trailer_config_check (ADR-3281).
use regia_agent_sim::trailers;
// Networked rigid bodies (book/agents/net-bodies.md, ADR-2902).
use regia_agent_play::net_body;
// `ui.components`: reusable .ui.ron components (book/agents/ui-components.md, ADR-3147).
use regia_agent_play::ui_components;
// Contact-scale calibration opt-ins: render.get/set_contact_calibration (book/agents/contact-calibration.md, ADR-3202).
use regia_agent_render::contact_calibration;
// Fixed-wing aircraft: physics.aircraft*, `.aircraft.ron` (book/agents/aircraft.md, ADR-3374).
use regia_agent_sim::aircraft;
// Loads from the outer shape: physics.aero_shell, physics.aero_shell_set (book/agents/aircraft.md).
use regia_agent_sim::aero_shell;
// AI drivers for physical vehicles on lane graphs: vehicle_ai.drive_to/status/set_params/stop
// (book/agents/vehicle-ai.md, ADR-3117).
use regia_agent_sim::vehicle_ai;
// Local reflection captures as level content: `.fcap` save, load and status (ADR-2860).
use regia_agent_render::reflection_captures;
// ReSTIR GI over hardware ray queries (book/agents/restir-gi.md, ADR-3349).
use regia_agent_render::restir_gi;

// Secondary rigid debris spawn cap: physics.debris_budget (book/agents/destruction-debris.md, ADR-3929).
use regia_agent_play::destruction_debris;

// Vehicle audio: audio.vehicle_audio, audio.vehicle_audio_set, audio.vehicle_audio_probe (book/agents/vehicle-audio.md, ADR-3271).
use regia_agent_play::vehicle_audio;

// Cell sleep for a speed grid: fluid.sleep_mask (book/agents/fluid.md, ADR-3949).
use regia_agent_sim::fluid_sleep;

// Two-wheel balance: physics.bike_step and physics.bike_state (book/agents/bike.md, ADR-4017).
use regia_agent_sim::bike;

// `platform.power_state`: host battery and AC supply (book/agents/platform-power.md, ADR-3997).
use regia_agent_content::platform_power;
// `window.*` and `vfs.*` (book/agents/window-and-vfs.md, ADR-7232).
use regia_agent_content::window_vfs;
// `assets.push`: assets the editor pushes into a launched game (book/agents/asset-push.md, ADR-7836).
use regia_agent_render::assets_push;

use regia_agent_render::minspec_explain;
// `geometry.body_probe` (W-30, ADR-8323).
use regia_agent_world::geometry_probe;

// `net.quic_status`: QUIC datagram socket counters (book/agents/net-quic.md, ADR-3970).
use regia_agent_world::net_quic;

// Photosensitivity check: seeing.flash_check (book/agents/seeing.md, ADR-3804).
mod seeing_flash;

// `render.get_visbuffer_residency` / `render.set_visbuffer_residency`: cluster residency (ADR-3118).
use regia_agent_render::visbuffer_residency;

// Plates and the reference overlay of the look reviews (book/agents/plates.md, ADR-2463).
mod plates;
mod reference_overlay;
pub use regia_agent_content::shot_list;
// WAV cue points: audio.cues (book/agents/audio.md, ADR-4632).
use regia_agent_play::audio_cues;
// Marker sheet CSV: sequencer.marker_sheet (book/agents/sequence-player.md, ADR-4597).
use regia_agent_play::marker_sheet;
// The outdoor composite's aerial perspective inside interior volumes (book/agents/aerial-interiors.md, ADR-4757).
use regia_agent_render::aerial_interiors;
// The direct BRDF's energy model (book/agents/brdf-energy.md, ADR-2632).
use regia_agent_render::render_brdf_energy;
// `seeing.frame_aov`: the frame's shading normal and roughness (book/agents/frame-aov.md, ADR-2951).
use regia_agent_render::frame_aov;
// `assets.import_rules`: effective import settings of one source (book/agents/import-rules.md, ADR-3321).
use regia_agent_content::import_rules;
// `import.materialx_report`: the MaterialX importer's mapping report (book/agents/materialx-import.md, ADR-3341).
pub use regia_agent_render::materialx_report;
// Connectionless server bots (book/agents/net-session-players.md, ADR-3346).
use regia_agent_world::net_bots;
// Contact sounds from physics: audio.impacts, audio.impact_probe, audio.impacts_set (book/agents/physics-audio.md, ADR-3270).
use regia_agent_play::physics_audio;
// Gameplay force fields: physics.fields, physics.field_set, physics.field_probe (ADR-3348).
use regia_agent_sim::physics_fields;
// The schedule executor: executor.get / executor.set (book/agents/schedule-executor.md, ADR-4933).
use regia_agent_content::executor;
// `assets.terrain_tiles`: tile counts and bcn/astc for a cooked terrain (book/agents/terrain-tiles.md, ADR-5294).
use regia_agent_content::terrain_tiles;

// A host's own quality detection for `quality.get_detected` (`host`, ADR-5131).
pub use quality::HostQualityDetection;

// Windows owner-only agent files read back with icacls (ADR-5489).
#[cfg(test)]
mod owner_only_tests;
// Stable entity references in saves: `save.inspect` (ADR-3239).
use regia_agent_play::save_refs;
// The cutscene flow around a sequence player (book/agents/cutscene.md, ADR-2948).
use regia_agent_play::cutscene;
// The sun's specular as a disc (book/agents/sun-specular-disc.md, ADR-3190).
use regia_agent_render::render_sun_specular_disc;
// Procedural evaluation digest (book/agents/procgen.md, ADR-4593).
use regia_agent_world::procgen_fingerprint;
// Loaded-cell relevance: stream.cell_relevance (book/agents/stream-cell-relevance.md, ADR-4011).
use regia_agent_world::stream_cell_relevance;

pub use stream_cell_relevance::{
    CellRelevanceCall, CellRelevanceHost, CellRelevanceReply, cell_relevance, cell_relevance_peer,
};
// assets.texture_coverage, assets.texpack_dry_run (book/agents/texture-coverage.md, ADR-3090).
use regia_agent_content::texture_coverage;
// Skid-steer tracks (book/agents/vehicle-track.md, ADR-4629).
use regia_agent_sim::vehicle_track;
// `input.glyph`: the button-prompt glyph per action and device family (book/agents/input.md, ADR-7070).
use regia_agent_play::input_glyph;
// `input.state`: held, edge and held-across-focus keys (ADR-14498).
use regia_agent_play::input_state;
// `render.lights`: directional lights and ambient volumes (book/agents/render-lights.md, ADR-7211).
use regia_agent_render::render_lights;
// Parametric audio patches: `audio.patch_state`, `audio.patch_trigger` (ADR-7226).
use regia_agent_play::audio_patch;
// What the last frame drew on screen: `render.visible_entities` (spec 14 § A1, ADR-7200).
use regia_agent_render::visible_entities;
// Indoor cells and portals: `render.viscells`, `render.set_viscells` (spec 25 § 7.7, ADR-7586).
use regia_agent_render::viscells;
// Screenshot debug overlays: colliders, light radii, bounds, grid (ADR-7217, book/agents/seeing.md).
pub mod seeing_overlays;
// `agent.cook` / `agent.package` jobs over the `regia` CLI (ADR-7217, book/agents/cook-package.md).
pub mod cook_package;
// Procedural mesh recipes: `gen.mesh` (book/agents/gen-mesh.md, ADR-7240).
use regia_agent_world::gen_mesh;
// Marching-squares contours: `gen.contour` (book/agents/gen-mesh.md, ADR-8044).
use regia_agent_world::gen_contour;

/// `memory.report` called in process (ADR-9740): the editor Profiler's Memory view reads the edit
/// world through it, so the panel and the protocol report the same numbers.
///
/// # Errors
/// `params` is not a valid `memory.report` request (`top` not a non-negative integer).
pub fn memory_report(
    world: &mut regia_app::prelude::World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, protocol::RpcError> {
    memory::report(world, params)
}
// `ui.glyph_atlas`: glyph atlas pages, recycles and thrash (book/agents/ui-glyph-atlas.md, ADR-8832).
use regia_agent_play::ui_glyph_atlas;
// Procedural textures and heightfields: `gen.texture`, `gen.heightfield` (book/agents/gen-textures.md, ADR-7280).
use regia_agent_world::gen_texture;

/// `render.out_job`, `render.out_progress` and `render.out_cancel` called in process (ADR-7726):
/// the editor's Sequence ▸ Render movie starts the same job an agent starts, on the editor's own
/// renderer, and follows it from its frame loop without a connection.
pub mod render_out_host {
    use regia_app::prelude::World;
    use serde_json::Value;

    use crate::protocol::RpcError;

    /// `render.out_job { job | file, date?, dry_run? }` (book/agents/render-jobs.md).
    ///
    /// # Errors
    /// What `render.out_job` answers: the job's refusal codes, `editor_headless`, `F0011`, `F0018`.
    pub fn out_job(world: &mut World, params: &Value) -> Result<Value, RpcError> {
        crate::render_out::out_job(world, params)
    }

    /// Starts a prepared scene render in the open scene (book/agents/scene-render.md); followed with
    /// [`progress`] and [`cancel`] like any job.
    ///
    /// # Errors
    /// What [`out_job`] answers.
    pub fn scene_job(
        world: &mut World,
        prepared: &crate::scene_render::PreparedRender,
    ) -> Result<Value, RpcError> {
        crate::scene_render::start(world, prepared, false)
    }

    /// `render.out_progress { job? }`.
    ///
    /// # Errors
    /// `NOT_FOUND` when no such job exists.
    pub fn progress(world: &mut World, params: &Value) -> Result<Value, RpcError> {
        crate::render_out::progress(world, params)
    }

    /// `render.out_cancel { job? }`: the running job ends at the next frame and keeps the frames
    /// delivered so far (each written whole: `.part` then a rename).
    ///
    /// # Errors
    /// `NOT_FOUND` when no such job exists.
    pub fn cancel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
        crate::render_out::note_cancel_request();
        crate::render_out::cancel(world, params)
    }

    /// Whether a render-out job holds the app's clock.
    #[must_use]
    pub fn job_running(world: &World) -> bool {
        crate::render_out::job_running(world)
    }
}

/// Optional scene authoring integration for editor hosts.
pub use scene::{SceneEditHandler, SceneEditHook};
// Non-destructive terrain edit layers: terrain.edit_layer_* (P-236, ADR-7825).
use regia_agent_world::terrain_edit_layers;
// Match rules core: rules.match_* (ADR-8102, book/agents/match-rules.md).
use regia_agent_play::match_results;
use regia_agent_play::match_rules;
// `play.frame` / `play.mute`: a game seen and driven from the editor's Game tabs (ADR-7831).
pub mod play_view;
// NM-1/NM-2 nav queries: nav.raycast, nav.random_point, nav.crowd_set_stuck (ADR-8380).
use regia_agent_sim::nav_query;
// `sim.desync_rows`: the per-system lockstep desync rows of `regia_framework::desync_hash` (ADR-8080).
use regia_agent_play::desync_rows;
// `assets.check_contract`: a `.contract.ron` judged against one observation (ADR-8401).
pub use regia_agent_content::check_contract;
// The host's keyed draws without entities: `render.draw_list` (ADR-8087).
use regia_agent_render::draw_list;
// Overlay asset roots: cook.overlay_roots (book/agents/cook-overlay-roots.md, ADR-8155).
use regia_agent_content::cook_overlay;
// `content.check_placement` and `content.install_tier` (ADR-8036).
use regia_agent_play::content_smalls;
// `terrain.surface_at`, `terrain.mesh_layers`, `terrain.bake_report`, `terrain.blockers`
// (spec 121 § 12, ADR-8386).
pub use regia_agent_world::terrain_mesh_layers;
// The announcer variation the simulation already chose (book/agents/audio-announcer.md, ADR-8010).
use regia_agent_play::audio_announce;
// `sim.lockstep_snapshot` / `sim.lockstep_restore`: lockstep ECS world snapshots (ADR-8527).
use regia_agent_sim::lockstep_snapshot;

// Trusted editor hosts apply an additional per-session permission policy (ADR-7844).
pub use dispatch::{next_hosted_request, process_hosted_request};

/// The ECS counts of `world` with its `top` component types ranked by entity count (spawned
/// entities, archetypes, `(name, entities)` most first): what `profiler.frame { entities }`
/// answers and the editor Profiler's in-process Entities tab shows (ADR-7849).
#[must_use]
pub fn profiler_entity_counts(
    world: &regia_app::prelude::World,
    top: usize,
) -> (u32, usize, Vec<(String, u64)>) {
    profiler::entity_counts(world, top)
}

/// The `top` non-empty archetypes of `world` by entity count, most first, each with its sorted
/// component type names: the rows `profiler.frame { entities }` answers as `archetype_rows` and
/// the editor Profiler's in-process Entities tab lists (KI-ED-099, ADR-10212).
#[must_use]
pub fn profiler_archetype_rows(world: &regia_app::prelude::World, top: usize) -> Vec<(u64, Vec<String>)> {
    profiler::archetype_rows(world, top)
}
// `fog.status` / `fog.set_viewer`: per-viewer fog of war over the sim bridge (plan row S-16, ADR-8154).
use regia_agent_play::fog;

// Count-based terrain sources and overview baking (ADR-8063).
use regia_agent_world::terrain_source;
// render.scene_hold, render.set_scene_hold (book/agents/frame-pacing.md, ADR-7890).
use regia_agent_render::scene_hold;
// play.freeze_state: what the gameplay pause holds (book/agents/game-pause-freeze.md, ADR-10105).
use regia_agent_play::pause_freeze;
// Frame caps per app state and the dynamic-resolution hold: app.pacing, app.set_pacing_state,
// render.dynres (book/agents/frame-pacing.md, ADR-7889).
use regia_agent_render::app_pacing;
// render.present_times: present timestamps, refresh period, next-present estimate
// (book/agents/present-timing.md, ADR-14604).
use regia_agent_render::present_times;
// The runtime renderer's per-frame load budget (book/agents/instant-load.md, ADR-7884).
use regia_agent_render::load_budget;
// `net.socket_buffers`: UDP buffer read-back and DSCP EF (book/agents/net-socket-buffers.md, ADR-7998).
use regia_agent_world::net_socket_buffers;

// Local diagnostic artifact inventory (ADR-8058).
mod report_sources;
// `net.relay_status`: relay allocations, caps and refusals (book/agents/net-relay.md, ADR-8183).
use regia_agent_world::net_relay;

// `nav.det_agents`: the host's deterministic agents report (plan row S-03, ADR-8405).
use regia_agent_sim::nav_det_agents;
// `nav.det_cell_search`: a budgeted deterministic cell search (ADR-16454).
use regia_agent_sim::nav_det_cell_search;
// `nav.det_tunnel_layer`: deterministic tunnel layer from floor triangles (ADR-16508).
use regia_agent_sim::nav_det_tunnel_layer;
// `assets.ids_export` / `assets.ids_import`: the `.assetids.ron` asset id manifest (ADR-8460).
use regia_agent_content::asset_ids;
// `assets.redirects` / `assets.remove_redirect`: the asset path redirect table (ADR-14445).
use regia_agent_content::asset_redirects;
// `assets.media_*`: the media catalog, missing media and relinking (ADR-16868).
use regia_agent_content::media_catalog;
// Plain-node hinges, spins and slews (ADR-8410, book/agents/node-drivers.md).
use regia_agent_sim::node_drivers;

pub use regia_agent_content::log_triage;
pub use regia_agent_content::perf_gate;
// Vertex-cluster far LOD (book/agents/cluster-lod.md, ADR-8464).
use regia_agent_render::cluster_lod;

// `assets.diet_report`: what the cook diet did to a build profile's pak (row C-04, ADR-8461).
pub use regia_agent_content::diet_report;

// `terrain.apply_operator`: heightfield operators over the first terrain (book/agents/terrain-ops.md, ADR-8465).
use regia_agent_world::terrain_ops;
// The incremental report outbox: `report.outbox_status` (book/agents/report-outbox.md, ADR-8402).
use regia_agent_content::report_outbox;

// Host project ceilings for count-based source imports (ADR-8362).
pub use terrain_source::TerrainSourcePolicy;
// Scatter gameplay colliders: terrain.scatter_colliders (book/agents/terrain-scatter-colliders.md, ADR-8029).
use regia_agent_world::terrain_scatter_colliders;
// Lockstep projectiles and the aim solver: detsim.projectile_simulate, detsim.aim_solve
// (book/agents/det-projectiles.md, ADR-8509).
use regia_agent_sim::det_projectiles;
// Swept-sphere hull hits: detsim.projectile_hull_cast (book/agents/projectile-hulls.md, ADR-15628).
use regia_agent_sim::det_projectile_hull;
// The deterministic articulated mount: detsim.mount_step (book/agents/phys-mount.md, ADR-14257).
use regia_agent_sim::det_mount;
// `net.host_check`: port mapping, port-forward self-check, capacity (book/agents/net-host-check.md,
// ADR-8370).
use regia_agent_world::net_host_check;
// Baked section volumes on `render.get_exposure` (plan row W-24, ADR-8384).
pub use exposure::BakedZoneList;
use regia_agent_play::keyboard_layout;
// UI pointer claims: input.pointer_claims (book/agents/ui-input.md, ADR-7976).
use regia_agent_play::input_pointer_claims;
// Input route trace: input.route_trace, input.route_query, input.route_why
// (book/agents/ui-input.md, ADR-16405).
use regia_agent_play::input_route_trace;
// `detsim.hover_*`: the lockstep hover on the protocol (book/agents/det-hover.md, plan row mp-hover-ecs-agent),
// and `detsim.hover_hull_check`, the `.hoverhull.ron` load check (ADR-8512) in its `hull_check` submodule (ADR-8637).
mod det_hover;
// `lobby.hub_status`: the self-hosted lobby hub (book/agents/net-lobby-hub.md, ADR-8559).
use regia_agent_world::net_lobby_hub;
// Lockstep ground vehicles: detsim.ground_vehicle_simulate (book/agents/det-ground-vehicles.md, ADR-8551).
use regia_agent_sim::det_ground_vehicle;
// Client capture on a NetLink: net.capture_start, net.capture_save (book/agents/net-capture.md, ADR-8890).
use regia_agent_world::net_capture;
// `sim.grid_flow`: flow fields on the host's published deterministic grid (book/agents/det-grid.md, ADR-8839).
use regia_agent_sim::sim_grid_flow;
// Locomotion quality: anim.locomotion_state, anim.gait_simulate, anim.foot_plant_simulate, anim.ik_report
// (book/agents/locomotion-quality.md, ADR-8708).
use regia_agent_sim::locomotion;
// `anim.gait_validate`: the `.gait.ron` load check (book/agents/procedural-gait.md, gap G7).
use regia_agent_sim::gait_asset;

// The shared count-source service (ADR-8541): the editor's Terrain ▸ Import source workflow and
// `regia terrain source-inspect` / `source-import` read and preview sources through it.
pub use terrain_source::{
    ProjectSource, mapping_document, publish_source_asset, read_project_source, resolve_project_path,
    source_inputs_digest, source_summary,
};
// Source tile sets (ADR-8595): the editor import reports tile progress and cancels through it.
pub use terrain_source::{inspect_project_source, read_project_source_observed};
// Registered terrain overviews (ADR-8596): `terrain.bake_overview`, `regia terrain source-overview` and
// the editor's `terrain_overview:<n>` job share the settings, markers and publication.
pub use terrain_source::{
    MAX_OVERVIEW_MARKERS, overview_markers, overview_settings, publish_project_overview,
};
// `rules.ruleset_*` and `rules.match_setup { ruleset }`: rule sets as content (ADR-8694).
use regia_agent_play::ruleset;

// `assets.provenance_import`: pack provenance records into `.meta` provenance (ADR-8834).
use regia_agent_content::provenance_import;

// `game.pause`, `game.resume`, `game.pause_state`: the game pause key and its screen (book/agents/game-pause.md, ADR-10104).
mod game_pause;
// `render.get_rt_reflections` / `render.set_rt_reflections`: ray-traced reflections (ADR-10115).
use regia_agent_render::rt_reflections;

// `display.list_monitors`, `display.output_size`, `display.set_fullscreen`: monitors, the size of the
// next fullscreen switch and exclusive fullscreen (ADR-10274, ADR-20134).
use regia_agent_play::display_modes;
// `match.save_info`, `match.verify`, `match.save`, `match.load`: match saves (book/agents/match-saves.md, ADR-10372, ADR-10403).
use regia_agent_world::match_save;

// The `.sight.ron` sight-table file (KI-GP-019, ADR-10405). `regia upgrade-project` reaches it here.
pub use regia_agent_sim::fog_sight;
// Runtime selection outline and entity-label screenshot overlays (book/agents/seeing.md, ADR-9461).
pub mod seeing_marks;
// `ui.pointer_gate`: what the runtime UI keeps from gameplay this frame (book/agents/ui-input.md, ADR-9450).
use regia_agent_play::ui_pointer_gate;

// `detsim.walker_simulate`: the lockstep walker on a flat floor (book/agents/det-walker.md).
use regia_agent_sim::detsim_walker;
// `nav.bake` / `nav.bake_status` (ADR-8431).
pub use regia_agent_sim::nav_bake;

// Peer-log retention status, inspect and prune (ADR-8552, book/agents/log-retention.md).
use regia_agent_content::log_retention;

// `play.input_latency`: sample time to the present return of the earliest frame that read it (ADR-10506).
use regia_agent_play::input_latency;

// `terrain.apply_operator` carving ops, `terrain.analyze`, `gen.visual_clamp` (book/agents/terrain-ops.md, ADR-8515).
use regia_agent_world::terrain_ops_b;
// `ai.goap_validate`: the runtime's verdict on a `.goap.ron` (gap BA-1).
use regia_agent_sim::ai_goap_asset;
// The DSP graph runtime: `audio.dsp_state`, `audio.dsp_set` (book/agents/dsp-graph.md, ADR-10768).
use regia_agent_play::audio_dsp;

// `logs.sharing_status`, `logs.sharing_set`, `logs.send`: opt-in log sharing (book/agents/log-sharing.md, ADR-10631).
use regia_agent_content::log_sharing;
// `render.forward_variants` / `render.set_forward_variants`: per-frame forward variants (ADR-10767).
use regia_agent_render::render_forward_variants;
// `seeing.hdr_check`: NaN / infinity count of the frame's linear HDR colour (book/agents/hdr-check.md, ADR-10908).
mod hdr_check;
// `foliage.plant`: a plant's cooked modal model or dynamics source (spec 141 § 12, ADR-10974).
use regia_agent_render::foliage_dynamics;
// Capsule occlusion by characters (book/agents/capsule-occlusion.md, ADR-11270).
use regia_agent_render::capsule_occlusion;
// Crowd promotion: `crowd.promote`, `crowd.demote`, `crowd.promotion_status` (ADR-10992).
use regia_agent_sim::crowd_promotion;
// Crowd file checks: `crowd.validate` and `regia crowd check` (book/agents/crowd-files.md, ADR-16641).
pub use regia_agent_sim::crowd_files;
// The wind field: `wind.field`, `wind.sample`, `wind.set_field`, `wind.gust`, `wind.add_source`,
// `wind.remove_source` (book/agents/wind-field.md, ADR-11450).
use regia_agent_render::wind_field;
// `anim.trail`: a rig's motion trail over a frame range (book/agents/anim-viewport-tools.md, ADR-11447).
pub use regia_agent_sim::anim_trail;
// `physics.v2_vehicle_simulate`: solver-substepped wheeled and tracked vehicles (book/agents/phys-core-vehicles.md, ADR-14303).
use regia_agent_sim::phys_core_vehicle;

/// Short tool entries for `tools/list` and `agent.find_tool`, and method tags.
pub mod tool_list;
/// Schema-derived MCP toolsets and method search.
pub mod toolsets;

// Host undo-history correlation for audit rows (ADR-11271).
pub use safety::AuditUndoSource;
// `anim.synthesize` / `anim.synthesize_preview`: motion synthesis from a motion database (ADR-10991).
pub use regia_agent_sim::anim_synth;
// Shadow filter mode and stochastic PCSS: render.get/set_shadow_filter
// (book/agents/stochastic-soft-shadows.md, ADR-10976).
use regia_agent_render::shadow_filter;

pub use regia_agent_content::release_tools;

/// Offline pixel or player proof through the package.parity protocol handler (ADR-11298).
///
/// # Errors
/// The structured parameter, image or rule error documented in book/agents/package-parity.md.
pub fn package_parity_proof(params: &serde_json::Value) -> Result<serde_json::Value, protocol::RpcError> {
    package_parity::call(params)
}
// Spatial acoustics: tier, room, spectral occlusion, extended sources (ADR-11235).
use regia_agent_play::audio_acoustics;
// `render.shadow_diagnose`: sun shadow numbers and hint codes (book/agents/shadow-diagnostics.md, ADR-10977).
use regia_agent_render::shadow_diagnose;
// Animation notify binding table editing and diagnostics (ADR-11403).
pub use regia_agent_sim::anim_notify_bindings;
// Crowd air control: nav.crowd_set_air_control, nav.crowd_set_air_input (ADR-11424).
use regia_agent_sim::nav_air;
// `render.get_fog` / `render.set_fog`: the analytic fog and its linear band (book/agents/fog.md, ADR-11442).
use regia_agent_render::distance_fog;
// `terrain.tile_atlas`: the map's own per-tile surface on the terrain pass (book/agents/terrain-tile-atlas.md, ADR-11442).
use regia_agent_world::terrain_tile_atlas;

use regia_agent_render::render_looks;
// Platform robustness: allocation failures, inheritable handles, device recovery (ADR-11031).
use regia_agent_render::platform_robustness;
// `stage.current` / `stage.request`: in-process stage changes (book/agents/stages.md, ADR-11184).
use regia_agent_content::stage;
// `agent.steps`: an ordered list of method calls in one call (book/agents/steps.md, ADR-16282).
mod steps;
// `material.graph_fallback` / `material.set_graph_fallback`: a graph draw while its set builds (ADR-13210).
use regia_agent_render::material_graph_fallback;
// New-extension checks and templates shared by `regia plugin new` and the editor (ADR-13147).
pub use regia_agent_play::extension_scaffold;

pub use regia_agent_render::sparse_volumes;
// Wingman plans and mode-bot orders on a given snapshot: ai.wingman_plan, ai.mode_orders
// (book/agents/ai-orders.md, ADR-12576).
use regia_agent_sim::ai_orders;

// Offline terrain grid tools and tube generation (ADR-12145).
pub use regia_agent_world::terrain_offline;

// External OS-input play planning (ADR-12145).
pub use regia_agent_content::physical_play;
// Profiler module tables and sampler shared by the editor panel and `profiler.counters` (ADR-12505).
/// Most counters one `profiler.counters` call may name (`names`).
pub use profiler::MAX_COUNTER_NAMES as PROFILER_COUNTER_NAMES;
pub use profiler::modules as profiler_modules;
// Bandwidth profiler per entity and component: net.profile_bytes, net.bandwidth_entities,
// net.bandwidth_components (book/agents/net-bandwidth-profiler.md, ADR-3258).
use regia_agent_world::net_byte_profile;
// `foliage.dynamics`, `foliage.set_dynamics`: the foliage dynamics tier, budgets and counters
// (spec 141 § 12, ADR-10994).
use regia_agent_render::foliage_runtime;
// `foliage.auto_rig`, `foliage.adopt`: the auto-rig and the adopt migrator (spec 141 § 9.1, § 11.2, ADR-10995).
mod foliage_auto_rig;
pub use foliage_auto_rig::{FoliageAdoptFn, FoliageHookAnswer, FoliageRigHook};
// `foliage.contacts`, `foliage.push`: the frame's pushers and contacts, and a synthetic pusher
// (spec 141 § 12, ADR-11019).
use regia_agent_render::foliage_contact;
// `foliage.trample`, `foliage.clear_trample`: the grass trample field (spec 141 § 12, ADR-11174).
use regia_agent_world::foliage_trample;
// `net.conversation_state`: conversations over the network (book/agents/net-conversations.md, ADR-3243).
use regia_agent_play::net_conversation;

// `render.pipeline_manifest`, `render.pipeline_manifest_record`, `render.pipeline_manifest_stop`: the
// pipeline manifest recorder (ADR-14654); `render.pipeline_manifest_replay` (ADR-14836).
use regia_agent_render::pipeline_manifest_agent;
// Test fixture: an eye in a sealed tube and a shared draw that records the outdoor portal list (ADR-14135).
#[cfg(any(test, feature = "test-support"))]
mod portal_probe;
// `render.weather_volumes`: the weather volumes at the camera or a point (ADR-14625).
use regia_agent_render::weather_volumes;
// `feel.compare`, `feel.record`: feel recordings against tolerances, the in-game feel recorder
// (book/agents/feel.md, ADR-14792).
use regia_agent_sim::feel;
// MCP image content blocks for image tools and for `call_tool` of those tools.
pub use regia_agent_content::mcp_content;

// Focus-loss audio policy: audio.state and audio.set_focus_policy (book/agents/audio-focus.md).
use regia_agent_play::audio_focus;
// Synthesized surf: audio.surf_enable, audio.surf_levels, audio.surf_voices (book/agents/audio-surf.md, ADR-16501).
use regia_agent_play::audio_surf;
use regia_agent_render::material_tint;
// Project-wide shared material values runtime methods (MAT-07, ADR-14897).
use regia_agent_render::shared_material_values;
// terrain.build_report and terrain.estimate (book/agents/terrain-build-report.md, ADR-15252).
use regia_agent_world::terrain_bake;
// Batch sequence render queues (`.render_queue.ron` v1, ADR-14896).
pub use regia_agent_play::render_queue;
// Browser games behind the agent endpoint: `web_bridge::serve` routes through `regia_web_bridge` (book/agents/web-games.md, ADR-11328).
pub mod web_bridge;

use regia_agent_sim::debris_replay;
// `physics.capture_probe`: the per-step capture hook over a fixed Strict scene (book/agents/physics-capture.md, ADR-14718).
use regia_agent_sim::physics_capture;
// Deterministic debris: physics.det_debris_step and physics.det_debris_state (book/agents/det-debris.md, ADR-14320).
use regia_agent_sim::det_debris;
// Client-side prediction with rewind: physics.prediction_stats and physics.prediction_inject (book/agents/physics-prediction.md, ADR-14720).
use regia_agent_sim::physics_prediction;
// Physics v2 ragdolls: spawn from skeleton, set per-part strength, read part poses (book/agents/ragdoll-v2.md, ADR-14307).
use regia_agent_sim::ragdoll_v2;
// `anim.dynamics_list`, `anim.dynamics_set_enabled`, `anim.dynamics_bake`: animation dynamics layers
// (book/agents/anim-dynamics-layer.md, ADR-14316).
pub use regia_agent_sim::anim_dynamics;
// Physics backend selection: physics.backend (book/agents/physics-backend.md, ADR-14796).
use regia_agent_sim::physics_backend;
// Deterministic vehicle seats, APC boarding/unloading and pilot ejection: detsim.seats_step (book/agents/phys-seats.md, ADR-15582).
use regia_agent_sim::det_seats;
use regia_agent_sim::vehicle_wreck;
// Face-only convex-hull SAT solver and per-part hull importer: physics.hull_model_import,
// physics.hull_sat_step (book/agents/phys-hull-sat.md, ADR-15577).
use regia_agent_sim::hull_sat;
// `physics.v2_walker_gait_simulate`: deterministic legged walker gait (book/agents/phys-core-walker-gait.md, ADR-15581).
use regia_agent_sim::phys_core_walker_gait;

use regia_agent_sim::presentation_world;
// Physics recorder: record, seek and inspect captured steps (book/agents/physics-recorder.md, ADR-15296).
use regia_agent_sim::physics_recorder;
// Mechanical joints (gear, rack-and-pinion, pulley, Hermite path): physics.joints, physics.joint_create,
// physics.joint_path_sample, physics.joint_set_motor (book/agents/physics-joints.md, ADR-16716).
use regia_agent_sim::physics_joints;
// Contact queries and report-only contacts: physics.overlap_contacts, physics.sweep_contacts,
// physics.signed_distance, physics.report_only, physics.report_only_set (book/agents/physics-contact-queries.md, ADR-16082).
use regia_agent_world::physics_contacts;
// Terrain display displacement: analytic display-only waves (book/agents/terrain-display-displacement.md, ADR-16086).
use regia_agent_world::terrain_display;
// terrain.erode_grid and terrain.erode_thermal_aniso (book/agents/terrain-erosion-maps.md, ADR-15404).
use regia_agent_world::terrain_erosion_maps;
// Playtest telemetry recorder switch and folder summary (book/agents/net-playtest-telemetry.md, ADR-16174).
use regia_agent_world::net_telemetry;
// Spline cut-and-fill corridors: terrain.corridor_preview, terrain.corridor_apply,
// terrain.corridor_volumes (book/agents/terrain-corridor.md, ADR-16089).
use regia_agent_world::terrain_corridor;
// ECS-free replication byte profile: net.external_bandwidth, net.external_byte_profile
// (book/agents/net-external-replication.md, ADR-16395).
use regia_agent_world::net_external_byte_profile;

// Debounced MCP resource subscriptions for logs and diagnostics (specs/23 § 3.7, ADR-16399).
pub use regia_agent_content::diag_push;
// Project brief: project.brief reads brief.md at the project root (book/agents/project-brief.md, ADR-16398).
pub use regia_agent_content::project_brief;
// Drops audit and provenance writes during a staged preview (ADR-16409).
pub use audit_gate::AuditWritesSuppressed;
use regia_agent_content::audit_gate;
// Per-client encode jobs of the last host tick: net.encode_jobs (book/agents/net-encode-jobs.md, ADR-16441).
use regia_agent_world::net_encode_jobs;
// Post-write checks after agent writes and `scene.check` (spec 32 § 14, ADR-16449).
pub use regia_agent_sim::write_check;
// Input device backends: which OS backends InputPlugin opened (book/agents/input.md, ADR-16463).
use regia_agent_play::input_devices;
// The shared world displacement field: world_displacement.set_waves, set_tick, status
// (book/agents/world-displacement.md, ADR-16462).
use regia_agent_world::world_displacement;
// Live dials: tune.list through tune.ab_record and tune.panel_state
// (book/agents/live-tuning.md, ADR-16389, ADR-16406, ADR-16413).
pub use regia_agent_play::tune;
// View-model camera: render.view_model (book/agents/view-model.md, ADR-16445).
use regia_agent_render::view_model;
// Rain and grit on the lens (book/agents/lens-weather.md, ADR-16458).
use regia_agent_render::lens_weather;
// Mesh-to-impostor handoff score: scatter.impostor_check (book/agents/impostor-switch-check.md, ADR-16493).
mod terrain_impostor_check;
// Runtime impact craters: carve, state inspection, and aftermath save/load (book/agents/terrain-crater.md, ADR-15936).
use regia_agent_world::terrain_crater;
// Transactional runtime terrain deformation: begin, submit, commit, restore, state, save/load (book/agents/terrain-deform.md, ADR-16495).
use regia_agent_world::terrain_deform;
// Far-field canopy density clipmap: render.canopy_medium, render.set_canopy_medium
// (book/agents/canopy-medium.md, ADR-16450).
use regia_agent_render::canopy_medium;
// Hull water forces and the density sidecar (book/agents/water.md, ADR-16500).
use regia_agent_world::hull_water;
// Shoreline sand wetness: terrain.sand_wet, terrain.sand_wet_step, terrain.sand_wet_write,
// terrain.sand_shade, terrain.sand_footprint (book/agents/sand-wet.md, ADR-16499).
use regia_agent_world::sand_wet;
// Crown sky and two-sided leaf light (book/agents/plant-light.md, ADR-16503).
use regia_agent_world::plant_light;
// `render.upload_stats`: cumulative mesh, material and texture upload counters (ADR-16490).
use regia_agent_render::render_uploads;
// `render.get_underwater` / `render.set_underwater`: the water-camera flag and the underwater
// shafts and marine snow (book/agents/underwater.md, ADR-14838).
use regia_agent_render::underwater_view;
// Screenshot overlay of entities an agent turn changed (`agent_changes`, spec 146 § 7, ADR-16516).
pub use agent_outline::AgentChangeOutline;
pub use regia_agent_content::agent_outline;
// In-game settings panel: settings.list_tabs, settings.apply_preset, panel paths (ADR-16502).
use regia_agent_play::settings_panel;
// Moving-water wetness: terrain.wave_wet, terrain.wave_wet_set, terrain.wave_wet_step
// (book/agents/wave-wet.md, ADR-16544).
use regia_agent_world::wave_wet;
// Beach lab: sidecar load, pebble step cost, crater flood, driftwood roll (book/agents/beach-lab.md, ADR-16534).
use regia_agent_sim::beach_lab;
// Render-only contact ripples (book/agents/water.md, ADR-16548).
use regia_agent_world::contact_ripples;
// Sand slump to the angle of repose (book/agents/terrain-sand.md, ADR-16530).
use regia_agent_world::terrain_sand;
// Player-felt netcode status and metrics: net.play_feel (book/agents/net-play-feel.md, ADR-17195).
use regia_agent_world::net_play_feel;
// Per-seat client health and host-side slow-seat degradation: net.seat_health
// (book/agents/net-seat-health.md, ADR-17190).
use regia_agent_world::net_seat_health;

use regia_agent_content::collision_decompose;

pub use regia_agent_content::skin_decompose;

use regia_agent_world::sculpt;

pub use regia_agent_world::geometry_processing;

pub use regia_agent_render::gaussian_splats;
// Compact agent surface: look, query, act and undo (ADR-15789).
// Compiled only with the `compact-surface` feature.
#[cfg(feature = "compact-surface")]
pub use regia_agent_content::compact_surface;
// mesh.bake_maps, mesh.bake_batch, mesh.bake_status and mesh.bake_cancel
// (book/agents/mesh-map-bake.md, ADR-15356, ADR-16813).
pub use mesh_map_bake::{MeshBakeFn, MeshBakeHook, MeshBakeStaleFn};
pub use regia_agent_render::mesh_map_bake;
// First-person weapon feel kit: fps_kit.state, fps_kit.set_params, fps_kit.action (book/agents/fps-kit.md, ADR-16614).
use regia_agent_play::fps_kit;
// Lava heat haze: render.lava_heat_haze (book/agents/lava-haze.md, ADR-16606).
use regia_agent_render::render_lava_heat_haze;

mod resim;
pub use resim::ResimHooks;
// Tier-1 GPU physics status, mode switching, body tagging, coupling, queries, and play.expect snapshot
// (docs/specs/146-gpu-physics.md, book/agents/gpu-physics.md, ADR-15690, ADR-15780, ADR-16922).
pub use regia_agent_sim::gpu_physics;
// High-speed camera zoom, stabilized gimbal and shock-wave shake (book/agents/camera-highspeed.md, ADR-15937).
use regia_agent_render::camera_highspeed;
// Playable multirotor drone: spawn, setpoints, shock impulse, state and gimbal/chase toggle (book/agents/drone-flight.md, ADR-15927).
use regia_agent_sim::drone;
// Simulation-driven sound emitters and event sound hooks (book/agents/sim-event-audio.md, ADR-15931).
use regia_agent_play::sim_event_audio;
// External foliage force sources and blowdown state: foliage.add_force_source,
// foliage.remove_force_source, foliage.force_sources, foliage.blowdown_state
// (book/agents/foliage-blowdown.md, ADR-15928).
use regia_agent_render::foliage_blowdown;
// Multirotor audio: audio.rotor_audio, audio.rotor_audio_set, audio.rotor_audio_probe (book/agents/rotor-audio.md, ADR-15930).
use regia_agent_play::rotor_audio;
// Supersonic Doppler, retarded-time propagation, Mach-cone state and sonic booms
// (book/agents/audio-supersonic.md, ADR-15929).
use regia_agent_play::audio_supersonic;
// High-speed trails, far flash, shock-front rings, impact sets and persistent fire (book/agents/impact-vfx.md, ADR-15935).
use regia_agent_render::vfx_impact;
// Off-screen water reflections across every tier (book/agents/water-offscreen-reflections.md, ADR-15932).
use regia_agent_play::text;
use regia_agent_render::water_reflections;
// `light2d.list`, `light2d.get`, `light2d.occluders`: point, spot, ambient lights and occluders (book/agents/2d.md).
use regia_agent_render::light2d;

pub mod seat;

/// Maker-issued automation grants scoped to a project and a running tool.
pub mod automation;
// Hair groom import and inspection: hair.groom_import and hair.groom_get (book/agents/hair-groom.md, ADR-15803).
pub use regia_agent_render::groom;

use regia_agent_world::mesh_boolean;
// Hair guide dynamics: hair.sim_get and hair.sim_set (book/agents/hair-dynamics.md, ADR-16734).
use regia_agent_render::hair_sim;
// The step language of the book's tutorial pages and the pages as titled steps
// (book/agents/walkthrough.md, ADR-9810, ADR-16894).
pub mod tutorial;
// Volumetric sparse-voxel-octree flight navigation (book/agents/navigation-flight.md, ADR-17305).
use regia_agent_sim::nav_flight;
// The web visibility path's switch and status (book/agents/web-virtual-geometry.md, ADR-16978).
use regia_agent_render::webvg;
// Limits of the listeners and the named port: agent.transport (book/agents/transport-limits.md, ADR-16022).
pub mod transport;
// Scene render requests: render.scene (book/agents/scene-render.md, ADR-16819).
pub mod scene_render;
// The URL of `regia render --serve` (book/agents/scene-render.md, ADR-16819).
pub mod render_http;
// Per-object motion blur limit through the component methods (book/agents/object-motion-blur.md, ADR-16999).
#[cfg(test)]
mod object_motion_blur_tests;
// Real-time live video+audio capture: capture.start, capture.stop, capture.status (book/agents/live-capture.md, ADR-15934).
mod live_capture;
// Real-time callback counters: audio.rt_stats (book/agents/audio-rt-stats.md).
use regia_agent_play::audio_rt;
// Audio editor tools: audio.editor_tools (book/agents/audio-editor-tools.md, ADR-16853).
use regia_agent_play::audio_editor_tools;
// Body imprints in sand: press, rim and settle (book/agents/terrain-sand.md, ADR-16982).
use regia_agent_world::terrain_imprint;
// Auroral curtain: sky.aurora_get and sky.aurora_set (book/agents/aurora.md, ADR-16556).
use regia_agent_render::aurora;
// Shallow water around the camera (book/agents/water-shallow.md, ADR-16945).
use regia_agent_world::shallow_water;

/// The dispatcher and server parts that the tests of the method crates drive.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[allow(missing_docs)]
pub mod internals {
    pub use regia_agent_content::agent_outline;
    pub use regia_agent_sim::anim_notify_bindings;
    pub mod discovery {
        pub use crate::discovery::*;
    }
    pub mod dispatch {
        pub use crate::dispatch::*;
    }
    pub use regia_agent_play::events;
    pub mod fuzz_targets {
        pub use crate::fuzz_targets::*;
    }
    pub use regia_agent_render::gaussian_splats;
    pub use regia_agent_world::mesh_boolean;
    pub use regia_agent_world::net_external_byte_profile;
    pub mod playtest {
        pub use crate::playtest::*;
    }
    pub mod portal_probe {
        pub use crate::portal_probe::*;
    }
    pub mod procgen {
        pub use crate::procgen::*;
    }
    pub use regia_agent_world::sculpt;
    pub mod seeing {
        pub use crate::seeing::*;
    }
    pub mod seeing_overlays {
        pub use crate::seeing_overlays::*;
    }
    pub mod server {
        pub use crate::server::*;
    }
    pub use regia_agent_content::skin_decompose;
    pub use regia_agent_world::stream_cell_relevance;
    pub mod studio_lighting {
        pub use crate::studio_lighting::*;
    }
    pub use regia_agent_world::terrain_erosion_maps;
    pub mod ui {
        pub use crate::ui::*;
    }
}
