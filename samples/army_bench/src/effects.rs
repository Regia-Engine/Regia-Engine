// SPDX-License-Identifier: MIT-0
//! The two effects of a hit: a blast and an expanding ground ring.

use regia_vfx::VfxScene;
use regia_vfx::format::{
    BlendMode, ColorKey, EmitterDef, FloatKey, InitModule, RangeDef, RenderModule, ShapeDef, SpawnMode,
    SpawnModule, SpriteId, SystemModule, UpdateModule, VFX_FORMAT_VERSION, VelocityDef, VfxSystemDef,
};
use regia_vfx::scene::VfxLibrary;

/// The scene with `army_blast` and `army_ring`.
///
/// # Errors
/// The message of the effect format's own check.
pub fn scene() -> Result<VfxScene, String> {
    let mut library = VfxLibrary::new();
    for def in [blast(), ring()] {
        library.add(def).map_err(|e| e.to_string())?;
    }
    Ok(VfxScene::new(library))
}

fn range(min: f32, max: f32) -> RangeDef {
    RangeDef { min, max }
}

fn fade(keys: [(f32, f32); 2]) -> Vec<FloatKey> {
    keys.map(|(t, v)| FloatKey { t, v }).to_vec()
}

/// What the two effects differ in.
struct Burst {
    name: &'static str,
    count: u32,
    life: RangeDef,
    size: RangeDef,
    color: &'static str,
    /// How many times its first size a particle is at the end of its life.
    growth: f32,
    sprite: SpriteId,
}

fn burst(effect: Burst) -> VfxSystemDef {
    let Burst {
        name,
        count,
        life,
        size,
        color,
        growth,
        sprite,
    } = effect;
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: name.to_owned(),
        system: SystemModule::default(),
        emitters: vec![EmitterDef {
            name: name.to_owned(),
            delay: 0.0,
            duration: Some(0.05),
            spawn: SpawnModule {
                mode: SpawnMode::Burst(count),
                lifetime: life,
                count_scale: 1.0,
            },
            init: InitModule {
                shape: ShapeDef::Point,
                velocity: VelocityDef::default(),
                size,
                rotation: RangeDef::default(),
                spin: RangeDef::default(),
                color: vec![ColorKey {
                    t: 0.0,
                    color: color.to_owned(),
                }],
            },
            update: UpdateModule {
                size_over_life: fade([(0.0, 1.0), (1.0, growth)]),
                alpha_over_life: fade([(0.0, 1.0), (1.0, 0.0)]),
                ..UpdateModule::default()
            },
            render: RenderModule {
                sprite,
                blend: BlendMode::Additive,
                ..RenderModule::default()
            },
        }],
    }
}

fn blast() -> VfxSystemDef {
    burst(Burst {
        name: "army_blast",
        count: 24,
        life: range(0.3, 0.7),
        size: range(0.5, 1.2),
        color: "#ffb060",
        growth: 2.5,
        sprite: SpriteId::default(),
    })
}

fn ring() -> VfxSystemDef {
    burst(Burst {
        name: "army_ring",
        count: 1,
        life: range(0.8, 0.8),
        size: range(1.0, 1.0),
        color: "#ffd8a0",
        growth: 9.0,
        sprite: SpriteId::Ring,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_effects_pass_the_format_checks() {
        super::scene().expect("both effects are valid");
    }
}
