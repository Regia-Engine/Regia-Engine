// SPDX-License-Identifier: MPL-2.0
//! High-speed velocity-inheriting VFX, bright far flashes, shock-front rings with radial
//! distortion, coordinated impact effect sets, and long-running distance-LOD persistent fire
//! (`ADR-15935`).

mod attached;
mod far_flash;
mod persistent_fire;
mod shock_impact;

use regia_app::prelude::*;
use regia_core::math::Vec3;

pub use attached::{
    AttachedEmitter, AttachedEmitterLinks, AttachedEmitterStatus, AttachedHeatHaze, HighSpeedTrailSpec,
    attached_heat_haze_def, drive_attached_emitters, high_speed_trail_def,
};
pub use far_flash::{
    FarFlashExposure, FarFlashSnapshot, FarFlashSpec, FarFlashes, MAX_FAR_FLASH_RADIANCE, drive_far_flashes,
};
pub use persistent_fire::{
    MAX_PERSISTENT_FIRE_SEATS, PersistentFireBand, PersistentFireLod, PersistentFireSite,
    PersistentFireSiteReport, PersistentFireSiteSpec, PersistentFireSites, drive_persistent_fires,
};
pub use shock_impact::{
    ImpactDebrisSpec, ImpactEffectHandle, ImpactEffectSetSpec, ImpactEjectaSpec, ShockFrontRingSpec,
    ShockFrontRingState, ShockFrontRings, drive_shock_front_rings, spawn_impact_effect_set,
};

/// Installs resources, reflection registrations, origin-rebase hooks and per-frame systems for
/// high-speed trails, far flashes, shock-front rings, and persistent fire sites.
///
/// Automatically added by [`crate::VfxPlugin`].
pub struct ImpactFxPlugin;

impl Plugin for ImpactFxPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<AttachedEmitterLinks>()
            .init_resource::<FarFlashes>()
            .init_resource::<FarFlashExposure>()
            .init_resource::<ShockFrontRings>()
            .init_resource::<PersistentFireSites>()
            .register_type::<AttachedEmitter>()
            .register_type::<AttachedHeatHaze>()
            .add_systems(
                FixedUpdate,
                shift_impact_fx_origin
                    .after(regia_scene::streaming::StreamSet::Rebase)
                    .before(regia_scene::streaming::StreamSet::Plan),
            )
            .add_systems(
                Update,
                (
                    drive_attached_emitters,
                    drive_far_flashes,
                    drive_shock_front_rings,
                    drive_persistent_fires,
                )
                    .chain()
                    .before(crate::plugin::tick_vfx_scene),
            );
    }
}

/// The name of a definition in `library` with the content `build` gives, which is added as
/// `<prefix><n>` when none of that prefix has it yet. A library never drops a definition, so an
/// effect that comes and goes all session must not add one each time.
fn shared_def(
    library: &mut crate::scene::VfxLibrary,
    prefix: &str,
    build: impl FnOnce(&str) -> crate::format::VfxSystemDef,
) -> Option<String> {
    let mut n = library.defs().len();
    let mut name = format!("{prefix}{n}");
    while library.index(&name).is_some() {
        n += 1;
        name = format!("{prefix}{n}");
    }
    let def = build(&name);
    let same = library.defs().iter().enumerate().find(|(at, have)| {
        have.name.starts_with(prefix)
            && library.index(&have.name) == u32::try_from(*at).ok()
            && have.version == def.version
            && have.system == def.system
            && have.emitters == def.emitters
    });
    if let Some((_, have)) = same {
        return Some(have.name.clone());
    }
    match library.add(def) {
        Ok(_) => Some(name),
        Err(err) => {
            tracing::warn!(target: "regia_vfx", "{name} rejected: {err}");
            None
        }
    }
}

/// Shifts active impact-FX world positions with the floating origin (`spec 78 § 12.2`).
fn shift_impact_fx_origin(
    mut shifted: MessageReader<regia_scene::streaming::OriginShifted>,
    mut attached: Option<ResMut<AttachedEmitterLinks>>,
    mut flashes: Option<ResMut<FarFlashes>>,
    mut rings: Option<ResMut<ShockFrontRings>>,
    mut fires: Option<ResMut<PersistentFireSites>>,
) {
    for message in shifted.read() {
        let shift = Vec3::from_array(message.rebase.shift);
        if let Some(attached) = attached.as_deref_mut() {
            attached.shift_origin(shift);
        }
        if let Some(flashes) = flashes.as_deref_mut() {
            flashes.shift_origin(shift);
        }
        if let Some(rings) = rings.as_deref_mut() {
            rings.shift_origin(shift);
        }
        if let Some(fires) = fires.as_deref_mut() {
            fires.shift_origin(shift);
        }
    }
}
