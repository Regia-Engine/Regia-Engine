// SPDX-License-Identifier: MPL-2.0
//! Agent protocol handlers for terrain, water, networking, procedural generation, vehicles and world geometry.
//!
//! `regia_agent` holds the dispatcher that calls these handlers and re-exports the public modules under
//! their own names; use that crate. Items marked `doc(hidden)` are shared with it only.

pub(crate) use regia_agent_core::confined_fs;
pub(crate) use regia_agent_core::jobs;
pub(crate) use regia_agent_core::params;
pub(crate) use regia_agent_core::protocol;
pub(crate) use regia_agent_core::req_path;
pub(crate) use regia_agent_core::scene;
pub(crate) use regia_agent_core::settings::AgentSettings;
// Tests go through the dispatcher.
#[cfg(test)]
pub(crate) use regia_agent::AgentInbox;
#[cfg(test)]
pub(crate) use regia_agent::LocalReply;
#[cfg(test)]
pub(crate) use regia_agent::call_local;
#[cfg(test)]
pub(crate) use regia_agent::guide_mentions;
#[cfg(test)]
pub(crate) use regia_agent::internals::discovery;
#[cfg(test)]
pub(crate) use regia_agent::internals::dispatch;
#[cfg(test)]
pub(crate) use regia_agent::internals::fuzz_targets;
#[cfg(test)]
pub(crate) use regia_agent::internals::playtest;
#[cfg(test)]
pub(crate) use regia_agent::internals::seeing;
#[cfg(test)]
pub(crate) use regia_agent::internals::server;
#[cfg(test)]
pub(crate) use regia_agent_core::contract;
#[cfg(test)]
pub(crate) use regia_agent_core::path_testing;
#[cfg(test)]
pub(crate) use regia_agent_core::safety;
#[cfg(test)]
pub(crate) use regia_agent_core::safety::AgentConfig;
#[cfg(test)]
pub(crate) use regia_agent_core::safety::AgentPermissions;
#[cfg(test)]
pub(crate) use regia_agent_core::schema;

#[allow(missing_docs)]
pub mod ai_bt;
pub mod bake_export;
#[allow(missing_docs)]
pub mod baked_gi_volumes;
#[allow(missing_docs)]
pub mod biome;
#[allow(missing_docs)]
pub mod camera_framework;
#[allow(missing_docs)]
pub mod camera_interior;
#[allow(missing_docs)]
pub mod camera_rail;
#[allow(missing_docs)]
pub mod camera_raycast;
#[allow(missing_docs)]
pub mod contact_ripples;
#[allow(missing_docs)]
pub mod destruction;
#[allow(missing_docs)]
pub mod dynamic_gi;
#[allow(missing_docs)]
pub mod foliage_trample;
#[allow(missing_docs)]
pub mod forest;
#[allow(missing_docs)]
pub mod gen_contour;
#[allow(missing_docs)]
pub mod gen_mesh;
#[allow(missing_docs)]
pub mod gen_texture;
#[allow(missing_docs)]
pub mod geometry_probe;
/// Explicit editable-mesh processing shared with editor mesh tools.
pub mod geometry_processing;
#[allow(missing_docs)]
pub mod gi_mode;
#[allow(missing_docs)]
pub mod ground_look;
#[allow(missing_docs)]
pub mod horizon;
#[allow(missing_docs)]
pub mod hovercraft;
#[allow(missing_docs)]
pub mod hull_water;
#[allow(missing_docs)]
pub mod level_baked_gi;
#[allow(missing_docs)]
pub mod level_tools;
#[allow(missing_docs)]
pub mod lightmaps;
#[allow(missing_docs)]
pub mod match_save;
#[allow(missing_docs)]
pub mod mesh_boolean;
#[allow(missing_docs)]
pub mod net;
#[allow(missing_docs)]
pub mod net_bots;
#[allow(missing_docs)]
pub mod net_byte_profile;
#[allow(missing_docs)]
pub mod net_capture;
#[allow(missing_docs)]
pub mod net_character;
#[allow(missing_docs)]
pub mod net_desync;
#[allow(missing_docs)]
pub mod net_drawn_contact;
#[allow(missing_docs)]
pub mod net_encode_jobs;
#[allow(missing_docs)]
pub mod net_entropy;
#[allow(missing_docs)]
pub mod net_external_byte_profile;
#[allow(missing_docs)]
pub mod net_external_stats;
#[allow(missing_docs)]
pub mod net_host_check;
#[allow(missing_docs)]
pub mod net_hover;
#[allow(missing_docs)]
pub mod net_interp;
#[allow(missing_docs)]
pub mod net_lagcomp;
#[allow(missing_docs)]
pub mod net_lobby;
#[allow(missing_docs)]
pub mod net_lobby_hub;
#[allow(missing_docs)]
pub mod net_lsreplay;
#[allow(missing_docs)]
pub mod net_model;
#[allow(missing_docs)]
pub mod net_play_feel;
#[allow(missing_docs)]
pub mod net_predict;
#[allow(missing_docs)]
pub mod net_quic;
#[allow(missing_docs)]
pub mod net_relay;
#[allow(missing_docs)]
pub mod net_relevance;
#[allow(missing_docs)]
pub mod net_replay;
#[allow(missing_docs)]
pub mod net_seat_health;
#[allow(missing_docs)]
pub mod net_server;
#[allow(missing_docs)]
pub mod net_session;
#[allow(missing_docs)]
pub mod net_shared_base_stats;
#[allow(missing_docs)]
pub mod net_socket_buffers;
#[allow(missing_docs)]
pub mod net_state;
#[allow(missing_docs)]
pub mod net_telemetry;
#[allow(missing_docs)]
pub mod net_trust;
#[allow(missing_docs)]
pub mod net_vehicle;
pub mod panel_calls;
#[allow(missing_docs)]
pub mod physics;
#[allow(missing_docs)]
pub mod physics_contacts;
#[allow(missing_docs)]
pub mod pick;
#[allow(missing_docs)]
pub mod plant_light;
#[allow(missing_docs)]
pub mod procgen_fingerprint;
#[allow(missing_docs)]
pub mod procgen_profile;
#[allow(missing_docs)]
pub mod procgen_wfc;
#[allow(missing_docs)]
pub mod quick;
#[allow(missing_docs)]
pub mod quick_app;
#[allow(missing_docs)]
pub mod sand_wet;
#[allow(missing_docs)]
pub mod sculpt;
#[allow(missing_docs)]
pub mod shallow_water;
#[allow(missing_docs)]
pub mod smart_object;
#[allow(missing_docs)]
pub mod smart_object_v2;
#[allow(missing_docs)]
pub mod state_tree;
#[allow(missing_docs)]
pub mod stream;
#[allow(missing_docs)]
pub mod stream_cell_relevance;
#[allow(missing_docs)]
pub mod terrain;
#[allow(missing_docs)]
pub mod terrain_bake;
#[allow(missing_docs)]
pub mod terrain_corridor;
#[allow(missing_docs)]
pub mod terrain_crater;
#[allow(missing_docs)]
pub mod terrain_debug;
#[allow(missing_docs)]
pub mod terrain_deform;
#[allow(missing_docs)]
pub mod terrain_display;
#[allow(missing_docs)]
pub mod terrain_edit_layers;
#[allow(missing_docs)]
pub mod terrain_erosion_maps;
#[allow(missing_docs)]
pub mod terrain_grass;
#[allow(missing_docs)]
pub mod terrain_heights;
#[allow(missing_docs)]
pub mod terrain_imprint;
#[allow(missing_docs)]
pub mod terrain_level;
pub mod terrain_mesh_layers;
pub mod terrain_offline;
#[allow(missing_docs)]
pub mod terrain_ops;
#[allow(missing_docs)]
pub mod terrain_ops_b;
#[allow(missing_docs)]
pub mod terrain_parity;
#[allow(missing_docs)]
pub mod terrain_runtime;
#[allow(missing_docs)]
pub mod terrain_sand;
#[allow(missing_docs)]
pub mod terrain_scatter_colliders;
#[allow(missing_docs)]
pub mod terrain_scatter_paint;
#[allow(missing_docs)]
pub mod terrain_seam;
#[allow(missing_docs)]
pub mod terrain_source;
#[allow(missing_docs)]
pub mod terrain_tile_atlas;
#[allow(missing_docs)]
pub mod terrain_trace_proxy;
#[allow(missing_docs)]
pub mod unit_view;
#[allow(missing_docs)]
pub mod vehicles;
#[allow(missing_docs)]
pub mod water;
#[allow(missing_docs)]
pub mod wave_wet;
#[allow(missing_docs)]
pub mod world_displacement;
