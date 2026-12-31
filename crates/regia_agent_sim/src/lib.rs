// SPDX-License-Identifier: MPL-2.0
//! Agent protocol handlers for physics, deterministic simulation, animation, navigation, cloth, fluids and AI.
//!
//! `regia_agent` holds the dispatcher that calls these handlers and re-exports the public modules under
//! their own names; use that crate. Items marked `doc(hidden)` are shared with it only.

pub(crate) use regia_agent_core::confined_fs;
pub(crate) use regia_agent_core::contract;
pub(crate) use regia_agent_core::extension;
pub(crate) use regia_agent_core::jobs;
pub(crate) use regia_agent_core::kinds;
pub(crate) use regia_agent_core::method_limits;
pub(crate) use regia_agent_core::params;
pub(crate) use regia_agent_core::protocol;
pub(crate) use regia_agent_core::req_path;
pub(crate) use regia_agent_core::scene;
pub(crate) use regia_agent_core::schema;
// Tests go through the dispatcher.
#[cfg(test)]
pub(crate) use regia_agent::LocalReply;
#[cfg(test)]
pub(crate) use regia_agent::call_local;
#[cfg(test)]
pub(crate) use regia_agent::internals::discovery;
#[cfg(test)]
pub(crate) use regia_agent::internals::dispatch;
#[cfg(test)]
pub(crate) use regia_agent::internals::playtest;
#[cfg(test)]
pub(crate) use regia_agent::internals::server;
#[cfg(test)]
pub(crate) use regia_agent_core::path_testing;
#[cfg(test)]
pub(crate) use regia_agent_core::safety;
#[cfg(test)]
pub(crate) use regia_agent_core::safety::AgentPermissions;
#[cfg(test)]
pub(crate) use regia_agent_core::settings::AgentSettings;

#[allow(missing_docs)]
pub mod aero_shell;
#[allow(missing_docs)]
pub mod ai_goap_asset;
#[allow(missing_docs)]
pub mod ai_orders;
#[allow(missing_docs)]
pub mod ai_reasoners;
#[allow(missing_docs)]
pub mod ai_squads;
#[allow(missing_docs)]
pub mod aircraft;
#[allow(missing_docs)]
pub mod anim;
#[allow(missing_docs)]
pub mod anim_crowd;
pub mod anim_dynamics;
#[allow(missing_docs)]
pub mod anim_montage;
#[allow(missing_docs)]
pub mod anim_montage_edit;
pub mod anim_notify_bindings;
#[allow(missing_docs)]
pub mod anim_retarget_live;
pub mod anim_synth;
pub mod anim_trail;
#[allow(missing_docs)]
pub mod anim_warps;
#[allow(missing_docs)]
pub mod beach_lab;
#[allow(missing_docs)]
pub mod bike;
#[allow(missing_docs)]
pub mod character_physics;
#[allow(missing_docs)]
pub mod character_traversal;
pub mod cloth;
#[allow(missing_docs)]
pub mod cloth_fabric;
#[allow(missing_docs)]
pub mod cloth_garment;
#[allow(missing_docs)]
pub mod cloth_preview;
#[allow(missing_docs)]
pub mod cloth_tear;
#[allow(missing_docs)]
pub mod convex_decomposition;
pub mod crowd_files;
#[allow(missing_docs)]
pub mod crowd_promotion;
#[allow(missing_docs)]
pub mod debris_replay;
#[allow(missing_docs)]
pub mod debug_layers;
#[allow(missing_docs)]
pub mod det_debris;
#[allow(missing_docs)]
pub mod det_ground_vehicle;
#[allow(missing_docs)]
pub mod det_mount;
#[allow(missing_docs)]
pub mod det_projectile_hull;
#[allow(missing_docs)]
pub mod det_projectiles;
#[allow(missing_docs)]
pub mod det_seats;
#[allow(missing_docs)]
pub mod detsim_character_family;
#[allow(missing_docs)]
pub mod detsim_walker;
#[allow(missing_docs)]
pub mod drone;
#[allow(missing_docs)]
pub mod feel;
pub mod fluid;
#[allow(missing_docs)]
pub mod fluid_sleep;
pub mod fog_sight;
#[allow(missing_docs)]
pub mod gait_asset;
pub mod gpu_physics;
#[allow(missing_docs)]
pub mod hull_sat;
#[allow(missing_docs)]
pub mod lockstep_snapshot;
#[allow(missing_docs)]
pub mod locomotion;
#[allow(missing_docs)]
pub mod logic;
#[allow(missing_docs)]
pub mod morph;
#[allow(missing_docs)]
pub mod motion_matching;
#[allow(missing_docs)]
pub mod nav;
#[allow(missing_docs)]
pub mod nav_air;
#[allow(missing_docs)]
pub mod nav_authoring;
pub mod nav_bake;
#[allow(missing_docs)]
pub mod nav_det_agents;
#[allow(missing_docs)]
pub mod nav_det_cell_search;
#[allow(missing_docs)]
pub mod nav_det_tunnel_layer;
#[allow(missing_docs)]
pub mod nav_flight;
#[allow(missing_docs)]
pub mod nav_lanes;
#[allow(missing_docs)]
pub mod nav_links_stream;
#[allow(missing_docs)]
pub mod nav_query;
#[allow(missing_docs)]
pub mod nav_world;
#[allow(missing_docs)]
pub mod node_drivers;
#[allow(missing_docs)]
pub mod perception_hysteresis;
#[allow(missing_docs)]
pub mod phys_core_vehicle;
#[allow(missing_docs)]
pub mod phys_core_walker_gait;
#[allow(missing_docs)]
pub mod physics_backend;
#[allow(missing_docs)]
pub mod physics_capture;
#[allow(missing_docs)]
pub mod physics_fields;
#[allow(missing_docs)]
pub mod physics_joints;
#[allow(missing_docs)]
pub mod physics_prediction;
#[allow(missing_docs)]
pub mod physics_recorder;
#[allow(missing_docs)]
pub mod physics_toi;
#[allow(missing_docs)]
pub mod presentation_world;
#[allow(missing_docs)]
pub mod ragdoll_active;
#[allow(missing_docs)]
pub mod ragdoll_v2;
#[allow(missing_docs)]
pub mod rig;
#[allow(missing_docs)]
pub mod sim_grid_flow;
#[allow(missing_docs)]
pub mod spatial_query;
#[allow(missing_docs)]
pub mod trailers;
#[allow(missing_docs)]
pub mod vehicle_ai;
#[allow(missing_docs)]
pub mod vehicle_track;
#[allow(missing_docs)]
pub mod vehicle_wreck;
pub mod write_check;
