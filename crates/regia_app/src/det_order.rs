// SPDX-License-Identifier: MPL-2.0
//! Sets the headless battle uses to keep one order between systems that share data.
//!
//! A system joins the set named for it. The battle then weak-chains the sets in the
//! single-threaded executable order. A weak edge is kept only when the two systems conflict, so
//! that order stays put and systems that do not share data can run in one wave.

use regia_ecs::prelude::*;

/// `FixedUpdate` anchors. Each set holds the one system of that name.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FixedAnchor {
    /// `steer`.
    Steer,
    /// `mark_stream_guarded`.
    MarkStream,
    /// `shift_vfx_origin`.
    ShiftVfx,
    /// `shift_physics_origin`.
    ShiftPhysics,
    /// `animate_parts`.
    Animate,
    /// `shift_net_origin`.
    ShiftNet,
    /// `apply_stream_teleports`.
    StreamTeleports,
    /// `target`.
    Target,
    /// `fire`.
    Fire,
    /// `publish`.
    Publish,
    /// `deliver`.
    Deliver,
    /// `sounds`.
    Sounds,
    /// `effects`.
    Effects,
}

/// `PreUpdate` anchors. [`PreAnchor::Levels`] holds the level, placed-level and prefab systems,
/// which already run in that order.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreAnchor {
    /// `take_orders`.
    TakeOrders,
    /// `attach_mesh_colliders`.
    AttachMesh,
    /// `apply_net_profile_assets`.
    ApplyNetProfile,
    /// `attach_authored_colliders`.
    AttachAuthored,
    /// `apply_step_policy`.
    ApplyStepPolicy,
    /// `apply_physics_materials`.
    ApplyMaterials,
    /// `level_lifecycle`, `spawn_placed_levels` and `resolve_pending_prefabs`.
    Levels,
}

/// `Update` anchors, one system each. `lua_mods_update` stays in `LuaModsSet::Update`.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpdateAnchor {
    /// `tick_camera_shake`.
    TickCameraShake,
    /// `sync_vfx_medium`.
    SyncVfxMedium,
    /// `gather_vfx_lights`.
    GatherVfxLights,
    /// `reload_sound_files`.
    ReloadSoundFiles,
    /// `attach_media_feeds`.
    AttachMediaFeeds,
    /// `drive_fire_lights`.
    DriveFireLights,
    /// `drain_one_shots`.
    DrainOneShots,
    /// `start_level_weather`.
    StartLevelWeather,
    /// `update_decals`.
    UpdateDecals,
    /// `follow_anchored_decals`.
    FollowAnchoredDecals,
    /// `reload_vfx_files`.
    ReloadVfxFiles,
    /// `apply_effect_requests`.
    ApplyEffectRequests,
    /// `drive_hover_washes`.
    DriveHoverWashes,
    /// `drive_thruster_plumes`.
    DriveThrusterPlumes,
    /// `drive_crash_sequences`.
    DriveCrashSequences,
    /// `publish_blast_gusts`.
    PublishBlastGusts,
    /// `sync_vfx_significance_view`.
    SyncVfxSignificance,
    /// `apply_decal_requests`.
    ApplyDecalRequests,
    /// `apply_shake_requests`.
    ApplyShakeRequests,
    /// `collect_hidden_static_decals`.
    CollectHiddenDecals,
    /// `register_glass_effects`.
    RegisterGlassEffects,
    /// `tick_vfx_scene`.
    TickVfxScene,
    /// `glass_level_effects`.
    GlassLevelEffects,
    /// `apply_glass_breach`.
    ApplyGlassBreach,
    /// `expire_breach_sounds`.
    ExpireBreachSounds,
}

/// `PostUpdate` anchors for systems that are not already in a shared set.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PostAnchor {
    /// `warn_parented_bodies`.
    WarnParented,
    /// `collect_physics_debug`.
    CollectDebug,
    /// `ambient_spot_sync`.
    AmbientSpot,
    /// `ambience_bed_sync`.
    AmbienceBed,
    /// `patch_binding_sync`.
    PatchBinding,
    /// `ambience_file_sync`.
    AmbienceFile,
    /// `ambience_bed_cleanup`.
    AmbienceCleanup,
    /// `audio_session_update`.
    AudioSession,
    /// `audio_propagation_sync`.
    AudioPropagation,
    /// `audio_supersonic_sync`.
    AudioSupersonic,
    /// `audio_sync`.
    AudioSync,
    /// `send_sonic_booms`.
    SendSonicBooms,
    /// `send_music_beats`.
    SendMusicBeats,
    /// `audio_output_gate`.
    AudioOutputGate,
    /// `audio_stall_watchdog`.
    AudioStall,
    /// `audio_resume_retry`.
    AudioResume,
    /// `ground_haptics`.
    GroundHaptics,
    /// `blend_weather_volumes`.
    BlendWeatherVolumes,
    /// `drive_cloud_weather`.
    DriveCloudWeather,
    /// `drive_scene_wind`.
    DriveSceneWind,
    /// `drive_surface_weather`.
    DriveSurfaceWeather,
    /// `drive_weather_air`.
    DriveWeatherAir,
    /// `step_precipitation`.
    StepPrecipitation,
    /// `step_ambient_life`.
    StepAmbientLife,
    /// `step_ambient_birds`.
    StepAmbientBirds,
    /// `follow_ambient_birds`.
    FollowAmbientBirds,
}

/// `Startup` anchors, one system each.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StartupAnchor {
    /// `load_net_profile_assets`.
    LoadNetProfile,
    /// `load_decal_library`.
    LoadDecalLibrary,
    /// `init_decal_pool`.
    InitDecalPool,
    /// `load_pending_mods`.
    LoadPendingMods,
    /// `spawn_battle`.
    SpawnBattle,
    /// `share_rows`.
    ShareRows,
    /// `insert_empty_scene`.
    InsertEmptyScene,
    /// `init_vfx_scene`.
    InitVfxScene,
    /// `ingest_static_decals`.
    IngestStaticDecals,
    /// `load_weather_config`.
    LoadWeather,
}

/// `Last` anchors, one system each.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LastAnchor {
    /// `close_physics_event_frame`.
    ClosePhysicsEvents,
    /// `sync_state_pacing`.
    SyncStatePacing,
    /// `update_diagnostics`.
    UpdateDiagnostics,
    /// `update_loop_control`.
    UpdateLoopControl,
}
