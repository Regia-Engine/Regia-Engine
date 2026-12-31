// SPDX-License-Identifier: MPL-2.0
//! Agent protocol handlers for the gameplay framework, audio, UI, input, media, XR and 2D.
//!
//! `regia_agent` holds the dispatcher that calls these handlers and re-exports the public modules under
//! their own names; use that crate. Items marked `doc(hidden)` are shared with it only.

pub(crate) use regia_agent_core::confined_fs;
pub(crate) use regia_agent_core::extension;
#[cfg(feature = "xr")]
pub(crate) use regia_agent_core::image;
pub(crate) use regia_agent_core::method_limits;
pub(crate) use regia_agent_core::params;
pub(crate) use regia_agent_core::protocol;
pub(crate) use regia_agent_core::req_path;
pub(crate) use regia_agent_core::safety;
pub(crate) use regia_agent_core::scene;
pub(crate) use regia_agent_core::schema;
pub(crate) use regia_agent_core::settings::AgentEndpoint;
pub(crate) use regia_agent_core::settings::scratch_out_dir;
// Tests go through the dispatcher.
#[cfg(test)]
pub(crate) use regia_agent::AgentInbox;
#[cfg(test)]
pub(crate) use regia_agent::AgentPlugin;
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
pub(crate) use regia_agent::internals::procgen;
#[cfg(test)]
pub(crate) use regia_agent::internals::seeing;
#[cfg(test)]
pub(crate) use regia_agent::internals::server;
#[cfg(test)]
pub(crate) use regia_agent::internals::ui;
#[cfg(test)]
pub(crate) use regia_agent_core::contract;
#[cfg(test)]
pub(crate) use regia_agent_core::path_testing;
#[cfg(test)]
pub(crate) use regia_agent_core::settings::AgentSettings;

pub mod abilities;
#[allow(missing_docs)]
pub mod audio;
#[allow(missing_docs)]
pub mod audio_acoustics;
#[allow(missing_docs)]
pub mod audio_ambience;
#[allow(missing_docs)]
pub mod audio_announce;
#[allow(missing_docs)]
pub mod audio_convolution;
#[allow(missing_docs)]
pub mod audio_cues;
#[allow(missing_docs)]
pub mod audio_dsp;
#[allow(missing_docs)]
pub mod audio_editor_tools;
#[allow(missing_docs)]
pub mod audio_emitters;
#[allow(missing_docs)]
pub mod audio_focus;
#[allow(missing_docs)]
pub mod audio_loudness;
#[allow(missing_docs)]
pub mod audio_meters;
#[allow(missing_docs)]
pub mod audio_mix;
#[allow(missing_docs)]
pub mod audio_mono;
#[allow(missing_docs)]
pub mod audio_music;
#[allow(missing_docs)]
pub mod audio_patch;
#[allow(missing_docs)]
pub mod audio_program_loudness;
#[allow(missing_docs)]
pub mod audio_rt;
#[allow(missing_docs)]
pub mod audio_session;
#[allow(missing_docs)]
pub mod audio_supersonic;
#[allow(missing_docs)]
pub mod audio_surf;
#[allow(missing_docs)]
pub mod audio_voice_selection;
#[allow(missing_docs)]
pub mod audio_zones;
#[allow(missing_docs)]
pub mod bird;
#[allow(missing_docs)]
pub mod calibration;
#[allow(missing_docs)]
pub mod camera_body;
#[allow(missing_docs)]
pub mod camera_shake;
pub mod capabilities;
pub mod choosers;
#[allow(missing_docs)]
pub mod content_smalls;
#[allow(missing_docs)]
pub mod conversation;
pub mod curve_tables;
#[allow(missing_docs)]
pub mod cutscene;
#[allow(missing_docs)]
pub mod destruction_debris;
#[allow(missing_docs)]
pub mod destruction_draw;
#[allow(missing_docs)]
pub mod desync_rows;
#[allow(missing_docs)]
pub mod dialogue;
#[allow(missing_docs)]
pub mod dialogue_ui;
#[allow(missing_docs)]
pub mod display_modes;
pub mod events;
#[allow(missing_docs)]
pub mod explosion;
pub mod extension_scaffold;
#[allow(missing_docs)]
pub mod feedback;
#[allow(missing_docs)]
pub mod fire_shock;
#[allow(missing_docs)]
pub mod fog;
#[allow(missing_docs)]
pub mod fps_kit;
#[allow(missing_docs)]
pub mod framework;
#[allow(missing_docs)]
pub mod input_assists;
#[allow(missing_docs)]
pub mod input_devices;
#[allow(missing_docs)]
pub mod input_glyph;
#[allow(missing_docs)]
pub mod input_haptics;
#[allow(missing_docs)]
pub mod input_joysticks;
#[allow(missing_docs)]
pub mod input_latency;
#[allow(missing_docs)]
pub mod input_pointer_claims;
#[allow(missing_docs)]
pub mod input_rebind;
#[allow(missing_docs)]
pub mod input_route_trace;
#[allow(missing_docs)]
pub mod input_state;
#[allow(missing_docs)]
pub mod inspector;
#[allow(missing_docs)]
pub mod keyboard_layout;
#[allow(missing_docs)]
pub mod light_profiles;
#[allow(missing_docs)]
pub mod loc_tools;
#[allow(missing_docs)]
pub mod localization;
#[allow(missing_docs)]
pub mod marker_sheet;
#[allow(missing_docs)]
pub mod match_results;
#[allow(missing_docs)]
pub mod match_rules;
#[allow(missing_docs)]
pub mod media;
#[allow(missing_docs)]
pub mod media_boot;
#[allow(missing_docs)]
pub mod mobile;
#[allow(missing_docs)]
pub mod net_body;
#[allow(missing_docs)]
pub mod net_conversation;
/// The OS accessibility settings the UI follows: `ui.os_accessibility`.
pub mod os_accessibility;
#[allow(missing_docs)]
pub mod pause_freeze;
#[allow(missing_docs)]
pub mod perf_overlay;
#[allow(missing_docs)]
pub mod photo;
#[allow(missing_docs)]
pub mod physics_audio;
pub mod plugins;
#[allow(missing_docs)]
pub mod presentation_physics;
#[allow(missing_docs)]
pub mod render_color_vision;
pub mod render_job;
pub mod render_queue;
#[allow(missing_docs)]
pub mod rotor_audio;
#[allow(missing_docs)]
pub mod ruleset;
#[allow(missing_docs)]
pub mod runloop;
#[allow(missing_docs)]
pub mod runtime;
#[allow(missing_docs)]
pub mod save_flow;
#[allow(missing_docs)]
pub mod save_refs;
#[allow(missing_docs)]
pub mod settings_panel;
#[allow(missing_docs)]
pub mod sim_event_audio;
#[allow(missing_docs)]
pub mod spacemouse;
#[allow(missing_docs)]
pub mod sprite2d;
pub mod startup_report;
#[allow(missing_docs)]
pub mod state_hash;
#[allow(missing_docs)]
pub mod subtitle_sets;
#[allow(missing_docs)]
pub mod tags;
#[allow(missing_docs)]
pub mod text;
#[allow(missing_docs)]
pub mod tilemap_edit;
pub mod tune;
#[allow(missing_docs)]
pub mod ui_a11y;
#[allow(missing_docs)]
pub mod ui_a11y_audit;
#[allow(missing_docs)]
pub mod ui_a11y_platform;
#[allow(missing_docs)]
pub mod ui_accessibility;
#[allow(missing_docs)]
pub mod ui_components;
#[allow(missing_docs)]
pub mod ui_format;
#[allow(missing_docs)]
pub mod ui_game_widgets;
#[allow(missing_docs)]
pub mod ui_glyph_atlas;
#[allow(missing_docs)]
pub mod ui_icons;
#[allow(missing_docs)]
pub mod ui_inspect;
#[allow(missing_docs)]
pub mod ui_layers;
#[allow(missing_docs)]
pub mod ui_list;
#[allow(missing_docs)]
pub mod ui_localization;
#[allow(missing_docs)]
pub mod ui_motion;
#[allow(missing_docs)]
pub mod ui_nav;
#[allow(missing_docs)]
pub mod ui_parity;
#[allow(missing_docs)]
pub mod ui_parity2;
#[allow(missing_docs)]
pub mod ui_pointer_gate;
#[allow(missing_docs)]
pub mod ui_screens;
#[allow(missing_docs)]
pub mod ui_scroll;
#[allow(missing_docs)]
pub mod ui_shortcuts;
#[allow(missing_docs)]
pub mod ui_text;
#[allow(missing_docs)]
pub mod ui_text_shape;
#[allow(missing_docs)]
pub mod ui_theme_mode;
#[allow(missing_docs)]
pub mod ui_tween;
#[allow(missing_docs)]
pub mod vehicle_audio;
#[allow(missing_docs)]
pub mod video;
#[allow(missing_docs)]
pub mod voice;
#[allow(missing_docs)]
pub mod voice_chat;
#[allow(missing_docs)]
pub mod walk_bob;
#[allow(missing_docs)]
pub mod xr;
#[allow(missing_docs)]
pub mod xr_walk;
