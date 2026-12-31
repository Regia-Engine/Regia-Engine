// SPDX-License-Identifier: MIT-0
//! Weak chains that keep the headless battle's single-threaded order where two systems share
//! data. Systems that do not share data stay unordered and can run in one wave.
//!
//! The chains follow the executable order of that battle. A weak edge is dropped when the systems
//! do not conflict, and a strict edge already in a plugin stays. `sounds` and `effects` stay
//! after `send_system` only when nothing else places them before `NetSet::Assign`: a churn step
//! is after `effects` and before `Assign`, and `Assign` is before `Send`.

use regia_app::{
    FixedAnchor, FixedUpdate, Last, LastAnchor, PostAnchor, PostUpdate, PostUpdateSet, PreAnchor, PreUpdate,
    Startup, StartupAnchor, Update, UpdateAnchor,
};
use regia_ecs::prelude::*;
use regia_net::NetSet;
use regia_physics::{PhysicsPostUpdateWriters, PhysicsStep};
use regia_scene::layers::LayerSwitch;
use regia_script_lua::LuaModsSet;

use crate::config::{ArmyConfig, Mode};

/// Installs the weak chains. Empty sets (a plugin the battle did not add) collapse, so the
/// systems on either side stay ordered.
pub fn install(app: &mut regia_app::App, config: &ArmyConfig) {
    install_fixed(app, config);
    install_pre(app);
    install_update(app);
    install_post(app);
    install_startup(app);
    install_last(app);
}

fn install_fixed(app: &mut regia_app::App, config: &ArmyConfig) {
    if config.mode == Mode::Windowed {
        // `DefaultPlugins` streams the world: the origin shifts follow the rebase, which follows
        // the physics step.
        app.configure_sets(
            FixedUpdate,
            (
                FixedAnchor::Steer,
                FixedAnchor::MarkStream,
                LuaModsSet::Tick,
                FixedAnchor::Animate,
                NetSet::Apply,
                NetSet::Predict,
                FixedAnchor::StreamTeleports,
                PhysicsStep,
                FixedAnchor::ShiftVfx,
                FixedAnchor::ShiftPhysics,
                FixedAnchor::ShiftNet,
                FixedAnchor::Target,
                FixedAnchor::Fire,
                FixedAnchor::Publish,
                NetSet::Send,
                FixedAnchor::Deliver,
            )
                .chain_weak(),
        );
    } else {
        app.configure_sets(
            FixedUpdate,
            (
                FixedAnchor::Steer,
                FixedAnchor::MarkStream,
                LuaModsSet::Tick,
                FixedAnchor::ShiftVfx,
                FixedAnchor::ShiftPhysics,
                FixedAnchor::Animate,
                NetSet::Apply,
                NetSet::Predict,
                FixedAnchor::ShiftNet,
                FixedAnchor::StreamTeleports,
                PhysicsStep,
                FixedAnchor::Target,
                FixedAnchor::Fire,
                FixedAnchor::Publish,
                NetSet::Send,
                FixedAnchor::Deliver,
            )
                .chain_weak(),
        );
    }
    // Churn places `effects` before `NetSet::Assign`, which is already before `Send`.
    if config.clients > 0 && config.churn.is_none() {
        app.configure_sets(
            FixedUpdate,
            (NetSet::Send, FixedAnchor::Sounds, FixedAnchor::Effects).chain_weak(),
        );
    } else {
        app.configure_sets(
            FixedUpdate,
            (FixedAnchor::Fire, FixedAnchor::Sounds, FixedAnchor::Effects).chain_weak(),
        );
    }
}

fn install_pre(app: &mut regia_app::App) {
    app.configure_sets(
        PreUpdate,
        (
            PreAnchor::TakeOrders,
            PreAnchor::AttachMesh,
            PreAnchor::ApplyNetProfile,
            PreAnchor::AttachAuthored,
            PreAnchor::ApplyStepPolicy,
            NetSet::Receive,
            PreAnchor::ApplyMaterials,
            PreAnchor::Levels,
        )
            .chain_weak(),
    );
}

fn install_update(app: &mut regia_app::App) {
    app.configure_sets(
        Update,
        (
            UpdateAnchor::TickCameraShake,
            LuaModsSet::Update,
            UpdateAnchor::SyncVfxMedium,
            UpdateAnchor::GatherVfxLights,
            UpdateAnchor::ReloadSoundFiles,
            UpdateAnchor::AttachMediaFeeds,
            UpdateAnchor::DriveFireLights,
            UpdateAnchor::DrainOneShots,
            UpdateAnchor::StartLevelWeather,
            UpdateAnchor::UpdateDecals,
            UpdateAnchor::FollowAnchoredDecals,
            UpdateAnchor::ReloadVfxFiles,
            UpdateAnchor::ApplyEffectRequests,
            UpdateAnchor::DriveHoverWashes,
            UpdateAnchor::DriveThrusterPlumes,
        )
            .chain_weak(),
    );
    app.configure_sets(
        Update,
        (
            UpdateAnchor::DriveThrusterPlumes,
            UpdateAnchor::DriveCrashSequences,
            UpdateAnchor::PublishBlastGusts,
            UpdateAnchor::SyncVfxSignificance,
            UpdateAnchor::ApplyDecalRequests,
            UpdateAnchor::ApplyShakeRequests,
            UpdateAnchor::CollectHiddenDecals,
            UpdateAnchor::RegisterGlassEffects,
            UpdateAnchor::TickVfxScene,
            UpdateAnchor::GlassLevelEffects,
            UpdateAnchor::ApplyGlassBreach,
            UpdateAnchor::ExpireBreachSounds,
        )
            .chain_weak(),
    );
}

fn install_post(app: &mut regia_app::App) {
    app.configure_sets(
        PostUpdate,
        (
            PostAnchor::WarnParented,
            PostAnchor::CollectDebug,
            PhysicsPostUpdateWriters,
            PostAnchor::AmbientSpot,
            PostAnchor::AmbienceBed,
            LayerSwitch,
            PostAnchor::PatchBinding,
            PostAnchor::AmbienceFile,
            PostAnchor::AmbienceCleanup,
            PostUpdateSet::PhysicsSync,
            PostUpdateSet::TransformPropagate,
            PostAnchor::AudioSession,
        )
            .chain_weak(),
    );
    app.configure_sets(
        PostUpdate,
        (
            PostAnchor::AudioSession,
            PostAnchor::AudioPropagation,
            PostAnchor::AudioSupersonic,
            PostAnchor::AudioSync,
            PostAnchor::SendSonicBooms,
            PostAnchor::SendMusicBeats,
            PostAnchor::AudioOutputGate,
            PostAnchor::AudioStall,
            PostAnchor::AudioResume,
            PostAnchor::GroundHaptics,
        )
            .chain_weak(),
    );
    app.configure_sets(
        PostUpdate,
        (
            PostAnchor::GroundHaptics,
            PostAnchor::BlendWeatherVolumes,
            PostAnchor::DriveCloudWeather,
            PostAnchor::DriveSceneWind,
            PostAnchor::DriveSurfaceWeather,
            PostAnchor::DriveWeatherAir,
            PostAnchor::StepPrecipitation,
            PostAnchor::StepAmbientLife,
            PostAnchor::StepAmbientBirds,
            PostAnchor::FollowAmbientBirds,
        )
            .chain_weak(),
    );
}

fn install_startup(app: &mut regia_app::App) {
    app.configure_sets(
        Startup,
        (
            StartupAnchor::LoadNetProfile,
            StartupAnchor::LoadDecalLibrary,
            StartupAnchor::InitDecalPool,
            StartupAnchor::LoadPendingMods,
            StartupAnchor::SpawnBattle,
            StartupAnchor::ShareRows,
            StartupAnchor::InsertEmptyScene,
            StartupAnchor::InitVfxScene,
            StartupAnchor::IngestStaticDecals,
            StartupAnchor::LoadWeather,
        )
            .chain_weak(),
    );
}

fn install_last(app: &mut regia_app::App) {
    app.configure_sets(
        Last,
        (
            LastAnchor::ClosePhysicsEvents,
            LastAnchor::SyncStatePacing,
            LastAnchor::UpdateDiagnostics,
            LastAnchor::UpdateLoopControl,
        )
            .chain_weak(),
    );
}
