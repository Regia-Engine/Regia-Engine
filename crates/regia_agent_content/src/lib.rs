// SPDX-License-Identifier: MPL-2.0
//! Agent protocol handlers for assets, packages, logs, project tools and reports.
//!
//! `regia_agent` holds the dispatcher that calls these handlers and re-exports the public modules under
//! their own names; use that crate. Items marked `doc(hidden)` are shared with it only.

pub(crate) use regia_agent_core::confined_fs;
pub(crate) use regia_agent_core::extension;
pub(crate) use regia_agent_core::image;
pub(crate) use regia_agent_core::jobs;
pub(crate) use regia_agent_core::params;
pub(crate) use regia_agent_core::protocol;
pub(crate) use regia_agent_core::req_path;
pub(crate) use regia_agent_core::safety;
pub(crate) use regia_agent_core::schema;
pub(crate) use regia_agent_core::settings::AgentSettings;
// Tests go through the dispatcher.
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
pub(crate) use regia_agent::internals::seeing;
#[cfg(test)]
pub(crate) use regia_agent::internals::seeing_overlays;
#[cfg(test)]
pub(crate) use regia_agent::internals::server;
#[cfg(test)]
pub(crate) use regia_agent::package_parity_proof;
#[cfg(test)]
pub(crate) use regia_agent_core::contract;
#[cfg(test)]
pub(crate) use regia_agent_core::path_testing;
#[cfg(test)]
pub(crate) use regia_agent_core::safety::AgentConfig;
#[cfg(test)]
pub(crate) use regia_agent_core::safety::AgentPermissions;

pub mod agent_outline;
#[allow(missing_docs)]
pub mod asset_ids;
#[allow(missing_docs)]
pub mod asset_redirects;
#[allow(missing_docs)]
pub mod assets;
#[allow(missing_docs)]
pub mod assets_texture_sets;
#[allow(missing_docs)]
pub mod audit_gate;
#[allow(missing_docs)]
pub mod cache_cap;
pub mod check_contract;
#[allow(missing_docs)]
pub mod collision_decompose;
pub mod collision_report;
#[cfg(feature = "compact-surface")]
pub mod compact_surface;
#[allow(missing_docs)]
pub mod configurator;
#[allow(missing_docs)]
pub mod configurator_runtime;
#[allow(missing_docs)]
pub mod content;
#[allow(missing_docs)]
pub mod cook_cache;
#[allow(missing_docs)]
pub mod cook_overlay;
#[allow(missing_docs)]
pub mod crash;
pub mod diag_push;
pub mod diet_report;
#[allow(missing_docs)]
pub mod endpoint_conflict;
#[allow(missing_docs)]
pub mod executor;
#[allow(missing_docs)]
pub mod frame_capture_remote;
#[allow(missing_docs)]
pub mod handoff;
pub mod hot_reload;
#[allow(missing_docs)]
pub mod icc_profiles;
#[allow(missing_docs)]
pub mod import_report;
#[allow(missing_docs)]
pub mod import_rules;
#[allow(missing_docs)]
pub mod loading;
#[allow(missing_docs)]
pub mod log_retention;
#[allow(missing_docs)]
pub mod log_sharing;
pub mod log_triage;
pub mod manifest_edit;
pub mod mcp_content;
pub mod mcp_http;
#[allow(missing_docs)]
pub mod media_catalog;
pub mod open_in_editor;
#[allow(missing_docs)]
pub mod pacing;
#[allow(missing_docs)]
pub mod package_parity;
#[allow(missing_docs)]
pub mod pak_diff;
pub mod perf_gate;
pub mod physical_play;
#[allow(missing_docs)]
pub mod platform_power;
#[allow(missing_docs)]
pub mod privacy;
pub mod project_brief;
#[allow(missing_docs)]
pub mod provenance_import;
#[allow(missing_docs)]
pub mod registry;
/// Offline crash grouping and release proof primitives (ADR-11298).
pub mod release_tools;
#[allow(missing_docs)]
pub mod report_outbox;
#[allow(missing_docs)]
pub mod sequence_player;
pub mod shot_list;
/// Desktop deformation decomposition jobs and backend registration.
pub mod skin_decompose;
#[allow(missing_docs)]
pub mod stage;
#[allow(missing_docs)]
pub mod states;
#[allow(missing_docs)]
pub mod tables;
#[allow(missing_docs)]
pub mod telemetry;
#[allow(missing_docs)]
pub mod terrain_tiles;
#[allow(missing_docs)]
pub mod texture_coverage;
pub mod update;
#[allow(missing_docs)]
pub mod viewer_view_pack;
pub mod voxel_far;
#[allow(missing_docs)]
pub mod window_vfs;
