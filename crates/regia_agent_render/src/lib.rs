// SPDX-License-Identifier: MPL-2.0
//! Agent protocol handlers for rendering, materials, lighting, visual effects, weather and cameras.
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
pub(crate) use regia_agent::internals::fuzz_targets;
#[cfg(test)]
pub(crate) use regia_agent::internals::playtest;
#[cfg(test)]
pub(crate) use regia_agent::internals::portal_probe;
#[cfg(test)]
pub(crate) use regia_agent::internals::seeing;
#[cfg(test)]
pub(crate) use regia_agent::internals::server;
#[cfg(test)]
pub(crate) use regia_agent::internals::studio_lighting;
#[cfg(test)]
pub(crate) use regia_agent_core::contract;
#[cfg(test)]
pub(crate) use regia_agent_core::path_testing;
#[cfg(test)]
pub(crate) use regia_agent_core::safety;
#[cfg(test)]
pub(crate) use regia_agent_core::safety::AgentPermissions;
#[cfg(test)]
pub(crate) use regia_agent_core::settings::AgentSettings;

#[allow(missing_docs)]
pub mod aerial_interiors;
#[allow(missing_docs)]
pub mod aerosol;
#[allow(missing_docs)]
pub mod ambient_life;
#[allow(missing_docs)]
pub mod ambient_tint;
#[allow(missing_docs)]
pub mod app_pacing;
#[allow(missing_docs)]
pub mod assets_push;
#[allow(missing_docs)]
pub mod aurora;
#[allow(missing_docs)]
pub mod baked_gi_visibility;
#[allow(missing_docs)]
pub mod bindless_report;
#[allow(missing_docs)]
pub mod blue_noise;
pub mod breadcrumbs;
#[allow(missing_docs)]
pub mod camera_cut;
#[allow(missing_docs)]
pub mod camera_highspeed;
#[allow(missing_docs)]
pub mod canopy_medium;
#[allow(missing_docs)]
pub mod capsule_occlusion;
#[allow(missing_docs)]
pub mod clouds;
#[allow(missing_docs)]
pub mod clouds_pt_rows;
#[allow(missing_docs)]
pub mod cluster_lod;
#[allow(missing_docs)]
pub mod contact_calibration;
#[allow(missing_docs)]
pub mod csm_splits;
#[allow(missing_docs)]
pub mod daylight;
#[allow(missing_docs)]
pub mod debris;
#[allow(missing_docs)]
pub mod distance_fog;
#[allow(missing_docs)]
pub mod draw_integrity;
#[allow(missing_docs)]
pub mod draw_list;
#[allow(missing_docs)]
pub mod exposure;
#[allow(missing_docs)]
pub mod exposure_settings;
#[allow(missing_docs)]
pub mod fog_lights;
#[allow(missing_docs)]
pub mod fog_shadow;
#[allow(missing_docs)]
pub mod foliage_blowdown;
#[allow(missing_docs)]
pub mod foliage_contact;
#[allow(missing_docs)]
pub mod foliage_dynamics;
#[allow(missing_docs)]
pub mod foliage_runtime;
#[allow(missing_docs)]
pub mod foliage_wind;
#[allow(missing_docs)]
pub mod forward_lite;
#[allow(missing_docs)]
pub mod frame_aov;
#[allow(missing_docs)]
pub mod frame_gen;
#[allow(missing_docs)]
pub mod frame_pipelining;
#[allow(missing_docs)]
pub mod frame_work;
/// Gaussian capture loading and runtime render settings.
pub mod gaussian_splats;
#[allow(missing_docs)]
pub mod gi_debug;
#[allow(missing_docs)]
pub mod gi_denoise;
#[allow(missing_docs)]
pub mod gi_sampling;
#[allow(missing_docs)]
pub mod gizmos;
#[allow(missing_docs)]
pub mod glass;
#[allow(missing_docs)]
pub mod grade_curve;
pub mod groom;
#[allow(missing_docs)]
pub mod hair;
#[allow(missing_docs)]
pub mod hair_sim;
#[allow(missing_docs)]
pub mod headless_draw;
#[allow(missing_docs)]
pub mod hwrt;
#[allow(missing_docs)]
pub mod lens_effects;
#[allow(missing_docs)]
pub mod lens_weather;
#[allow(missing_docs)]
pub mod level_baked_gi_stream;
#[allow(missing_docs)]
pub mod light2d;
#[allow(missing_docs)]
pub mod load_budget;
#[allow(missing_docs)]
pub mod look;
#[allow(missing_docs)]
pub mod many_light;
#[allow(missing_docs)]
pub mod mask_decals;
#[allow(missing_docs)]
pub mod material;
#[allow(missing_docs)]
pub mod material_anisotropy;
#[allow(missing_docs)]
pub mod material_clock;
#[allow(missing_docs)]
pub mod material_detail;
#[allow(missing_docs)]
pub mod material_graph_fallback;
#[allow(missing_docs)]
pub mod material_quality;
#[allow(missing_docs)]
pub mod material_real_size;
#[allow(missing_docs)]
pub mod material_rough_transmission;
#[allow(missing_docs)]
pub mod material_shading;
#[allow(missing_docs)]
pub mod material_silhouette_pom;
#[allow(missing_docs)]
pub mod material_sway;
#[allow(missing_docs)]
pub mod material_thin_film;
#[allow(missing_docs)]
pub mod material_tint;
#[allow(missing_docs)]
pub mod material_vertex_ao;
#[allow(missing_docs)]
pub mod material_weathering;
pub mod materialx_report;
#[allow(missing_docs)]
pub mod memory;
pub mod mesh_map_bake;
#[allow(missing_docs)]
pub mod minspec_explain;
#[allow(missing_docs)]
pub mod mist;
#[allow(missing_docs)]
pub mod occlusion;
#[allow(missing_docs)]
pub mod oit;
#[allow(missing_docs)]
pub mod output_dither;
#[allow(missing_docs)]
pub mod parallel_encode;
#[allow(missing_docs)]
pub mod paths;
#[allow(missing_docs)]
pub mod pipeline_manifest_agent;
#[allow(missing_docs)]
pub mod planar_reflections;
#[allow(missing_docs)]
pub mod platform_robustness;
#[allow(missing_docs)]
pub mod post_volume_extras;
#[allow(missing_docs)]
pub mod post_volumes;
#[allow(missing_docs)]
pub mod present_times;
#[allow(missing_docs)]
pub mod primitive;
#[allow(missing_docs)]
pub mod probe_specular;
#[allow(missing_docs)]
pub mod quality;
#[allow(missing_docs)]
pub mod radiance_cache;
#[allow(missing_docs)]
pub mod reflection_captures;
#[allow(missing_docs)]
pub mod render;
#[allow(missing_docs)]
pub mod render_brdf_energy;
#[allow(missing_docs)]
pub mod render_cinematic;
#[allow(missing_docs)]
pub mod render_forward_studio;
#[allow(missing_docs)]
pub mod render_forward_variants;
#[allow(missing_docs)]
pub mod render_graph;
#[allow(missing_docs)]
pub mod render_lava_heat_haze;
#[allow(missing_docs)]
pub mod render_lights;
#[allow(missing_docs)]
pub mod render_looks;
#[allow(missing_docs)]
pub mod render_permutations;
#[allow(missing_docs)]
pub mod render_profile;
#[allow(missing_docs)]
pub mod render_stats;
#[allow(missing_docs)]
pub mod render_sun_specular_disc;
#[allow(missing_docs)]
pub mod render_uploads;
#[allow(missing_docs)]
pub mod restir_gi;
#[allow(missing_docs)]
pub mod rt_reflections;
#[allow(missing_docs)]
pub mod scene_hold;
#[allow(missing_docs)]
pub mod shadow_diagnose;
#[allow(missing_docs)]
pub mod shadow_filter;
#[allow(missing_docs)]
pub mod shadow_lod_hint;
#[allow(missing_docs)]
pub mod shadow_stability;
#[allow(missing_docs)]
pub mod shared_material_values;
#[allow(missing_docs)]
pub mod shots;
#[allow(missing_docs)]
pub mod showcase_camera;
#[allow(missing_docs)]
pub mod skinned_stats;
#[allow(missing_docs)]
pub mod skinning;
/// Sparse brick volume agent handlers (ADR-11222).
pub mod sparse_volumes;
#[allow(missing_docs)]
pub mod splines;
#[allow(missing_docs)]
pub mod ssr_cost;
#[allow(missing_docs)]
pub mod subsurface;
#[allow(missing_docs)]
pub mod sun_shadow_range;
#[allow(missing_docs)]
pub mod swapchain;
#[allow(missing_docs)]
pub mod temporal_chart;
#[allow(missing_docs)]
pub mod temporal_quality;
#[allow(missing_docs)]
pub mod texture_residency;
#[allow(missing_docs)]
pub mod texture_sets;
#[allow(missing_docs)]
pub mod underwater_view;
#[allow(missing_docs)]
pub mod upscalers;
#[allow(missing_docs)]
pub mod vehicle_fx;
#[allow(missing_docs)]
pub mod vfx;
#[allow(missing_docs)]
pub mod vfx_crash;
#[allow(missing_docs)]
pub mod vfx_crash_fireball;
#[allow(missing_docs)]
pub mod vfx_impact;
#[allow(missing_docs)]
pub mod vfx_systems;
#[allow(missing_docs)]
pub mod view_model;
#[allow(missing_docs)]
pub mod visbuffer;
#[allow(missing_docs)]
pub mod visbuffer_residency;
#[allow(missing_docs)]
pub mod viscells;
#[allow(missing_docs)]
pub mod visible_entities;
#[allow(missing_docs)]
pub mod water_reflections;
#[allow(missing_docs)]
pub mod weather;
#[allow(missing_docs)]
pub mod weather_effects;
#[allow(missing_docs)]
pub mod weather_volumes;
#[allow(missing_docs)]
pub mod webvg;
#[allow(missing_docs)]
pub mod wind_field;
