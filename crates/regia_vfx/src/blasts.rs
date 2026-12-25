// SPDX-License-Identifier: MPL-2.0
//! Effects for scenes with many explosions at once: a compact blast and an expanding ground ring.
//!
//! [`crate::showcase::explosion`] is the hero explosion: seven emitters with a heat haze, seen
//! alone and close. These two carry the same palette and sheets in fewer emitters and particles,
//! so a hundred of them fit one particle pool:
//!
//! - [`blast`]: a flash, a fireball, sparks, mesh debris and a lit smoke puff.
//! - [`ground_ring`]: a dust front that runs outward on the ground. The front starts evenly on a
//!   circle ([`ShapeDef::Ring`]), moves in the ground plane ([`VelocityMode::Planar`]) and keeps
//!   its height over the terrain on the GPU ([`GroundFollowDef`]): no ray per particle, no readback.
//!
//! Both scale with the instance's spatial scale ([`crate::sim::VfxInstance::set_scale`]).

use crate::format::{
    BlendMode, ColorKey, EmitterDef, FlipbookDef, FlipbookMode, FloatKey, GroundFollowDef, InitModule,
    LodDef, ParticleLightDef, RangeDef, RenderMode, RenderModule, ShapeDef, SpawnMode, SpawnModule, SpriteId,
    StretchDef, SystemModule, UpdateModule, VFX_FORMAT_VERSION, VelocityDef, VelocityMode, VfxSystemDef,
};
use crate::showcase::{hot_streak_ramp, puff_flipbook};

/// `(min, max)` range shorthand.
fn r(min: f32, max: f32) -> RangeDef {
    RangeDef { min, max }
}

/// Keys of a float curve from `(t, value)` pairs.
fn keys(points: &[(f32, f32)]) -> Vec<FloatKey> {
    points.iter().map(|&(t, v)| FloatKey { t, v }).collect()
}

/// Keys of a color curve from `(t, hex)` pairs.
fn colors(points: &[(f32, &str)]) -> Vec<ColorKey> {
    points
        .iter()
        .map(|&(t, color)| ColorKey {
            t,
            color: color.into(),
        })
        .collect()
}

/// A burst of `count` particles living `lifetime` seconds.
fn burst(count: u32, lifetime: RangeDef) -> SpawnModule {
    SpawnModule {
        mode: SpawnMode::Burst(count),
        lifetime,
        count_scale: 1.0,
    }
}

/// The system module both effects share: full detail to 60 m, half to 160 m, a tenth past it.
fn system(budget: u32) -> SystemModule {
    SystemModule {
        bounds: None,
        budget,
        lod: Some(LodDef {
            distances: vec![60.0, 160.0],
            rate_scale: vec![1.0, 0.5, 0.1],
        }),
        parameters: Vec::new(),
        param_bindings: Vec::new(),
    }
}

/// A compact explosion (5 emitters, 59 particles) for scenes that set off many at once.
///
/// The fireball carries the only light, so a hundred blasts ask for a hundred lights and the
/// profile's light budget keeps the strongest ones.
pub fn blast() -> VfxSystemDef {
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: "blast".into(),
        system: system(256),
        emitters: vec![
            EmitterDef {
                name: "flash".into(),
                delay: 0.0,
                duration: Some(0.08),
                spawn: burst(1, r(0.06, 0.08)),
                init: InitModule {
                    shape: ShapeDef::Point,
                    velocity: VelocityDef::default(),
                    size: r(1.1, 1.5),
                    rotation: r(-0.35, 0.35),
                    spin: r(0.0, 0.0),
                    color: colors(&[(0.0, "#fff4c8")]),
                },
                update: UpdateModule {
                    size_over_life: keys(&[(0.0, 0.7), (1.0, 1.35)]),
                    alpha_over_life: keys(&[(0.0, 1.0), (0.55, 0.7), (1.0, 0.0)]),
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::FireballAnim,
                    flipbook: Some(fire_flipbook()),
                    blend: BlendMode::Additive,
                    emissive: 12.0,
                    ..Default::default()
                },
            },
            EmitterDef {
                name: "smoke".into(),
                // The smoke starts inside the cooling fire and fades in once it has climbed over it.
                delay: 0.3,
                duration: None,
                spawn: burst(20, r(1.6, 2.6)),
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: r(0.0, 0.4),
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 1.0, 0.0),
                            spread: 24.0,
                            speed: r(1.6, 3.0),
                        },
                        inherit: 0.0,
                    },
                    size: r(0.8, 1.5),
                    rotation: r(0.0, std::f32::consts::TAU),
                    spin: r(-0.5, 0.5),
                    color: colors(&[(0.0, "#6b635a"), (1.0, "#8a8279")]),
                },
                update: UpdateModule {
                    gravity: (0.0, 0.8, 0.0),
                    drag: 0.7,
                    curl: Some((1.2, 0.4, 0.3)),
                    size_over_life: keys(&[(0.0, 0.65), (1.0, 2.0)]),
                    alpha_over_life: keys(&[(0.0, 0.0), (0.12, 0.0), (0.32, 0.62), (0.7, 0.36), (1.0, 0.0)]),
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::PuffAnim,
                    flipbook: Some(puff_flipbook()),
                    blend: BlendMode::Alpha,
                    softness: 1.0,
                    lit: true,
                    self_shadow: 0.75,
                    ..Default::default()
                },
            },
            EmitterDef {
                name: "fireball".into(),
                delay: 0.0,
                duration: None,
                spawn: burst(4, r(0.55, 0.8)),
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: r(0.0, 0.15),
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Radial { speed: r(0.1, 0.5) },
                        inherit: 0.0,
                    },
                    size: r(2.2, 2.9),
                    rotation: r(-0.35, 0.35),
                    spin: r(-0.25, 0.25),
                    color: colors(&[(0.0, "#ffffff")]),
                },
                update: UpdateModule {
                    gravity: (0.0, 1.4, 0.0),
                    drag: 1.2,
                    // Neutral gray: the body cools by dimming, the sheet keeps the hue.
                    color_over_life: colors(&[
                        (0.0, "#8e8e8e"),
                        (0.45, "#8a8a8a"),
                        (0.75, "#6a6a6a"),
                        (1.0, "#3f3f3f"),
                    ]),
                    size_over_life: keys(&[(0.0, 0.55), (0.25, 1.0), (1.0, 1.4)]),
                    alpha_over_life: keys(&[(0.0, 1.0), (0.6, 0.9), (0.85, 0.5), (1.0, 0.0)]),
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::FireballAnim,
                    flipbook: Some(fire_flipbook()),
                    blend: BlendMode::Alpha,
                    softness: 0.5,
                    emissive: 6.0,
                    light: Some(ParticleLightDef {
                        color: "#ffa850".into(),
                        intensity: 14.0,
                        radius: 10.0,
                    }),
                    ..Default::default()
                },
            },
            EmitterDef {
                name: "sparks".into(),
                delay: 0.0,
                duration: None,
                spawn: burst(28, r(0.35, 0.85)),
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: r(0.02, 0.15),
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 1.0, 0.0),
                            spread: 62.0,
                            speed: r(7.0, 16.0),
                        },
                        inherit: 0.0,
                    },
                    size: r(0.045, 0.09),
                    rotation: r(0.0, 0.0),
                    spin: r(0.0, 0.0),
                    color: colors(&[(0.0, "#ffffff")]),
                },
                update: UpdateModule {
                    gravity: (0.0, -7.0, 0.0),
                    drag: 0.4,
                    color_over_life: hot_streak_ramp(),
                    alpha_over_life: keys(&[(0.0, 1.0), (0.7, 0.8), (1.0, 0.0)]),
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Stretched,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    emissive: 3.5,
                    stretch: StretchDef {
                        velocity_scale: 0.12,
                        min_length: 0.55,
                    },
                    ..Default::default()
                },
            },
            EmitterDef {
                name: "debris".into(),
                delay: 0.02,
                duration: None,
                spawn: burst(6, r(0.7, 1.3)),
                init: InitModule {
                    shape: ShapeDef::Sphere {
                        radius: r(0.05, 0.25),
                        surface: false,
                    },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 1.0, 0.0),
                            spread: 70.0,
                            speed: r(4.0, 9.0),
                        },
                        inherit: 0.0,
                    },
                    size: r(0.03, 0.08),
                    rotation: r(0.0, std::f32::consts::TAU),
                    spin: r(-8.0, 8.0),
                    color: colors(&[(0.0, "#5a564f")]),
                },
                update: UpdateModule {
                    gravity: (0.0, -9.8, 0.0),
                    drag: 0.3,
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Mesh,
                    sprite: SpriteId::Shard,
                    blend: BlendMode::Alpha,
                    ..Default::default()
                },
            },
        ],
    }
}

/// An expanding ground ring (2 emitters, 88 particles): a low dust front and the grit it throws.
///
/// The front leaves a 0.9 m circle at 10 to 12 m/s and slows to about 5 m radius. The dust rides
/// the visible ground within [`GroundFollowDef::reach`] a step; where no ground is in view it keeps
/// its height. Pair it with [`blast`] at the same point, or spawn it alone for a pressure wave.
pub fn ground_ring() -> VfxSystemDef {
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: "ground_ring".into(),
        system: system(256),
        emitters: vec![
            EmitterDef {
                name: "dust".into(),
                delay: 0.0,
                duration: None,
                spawn: burst(56, r(0.9, 1.5)),
                init: InitModule {
                    shape: ShapeDef::Ring { radius: r(0.8, 1.0) },
                    velocity: VelocityDef {
                        mode: VelocityMode::Planar {
                            speed: r(10.0, 12.0),
                            lift: r(0.0, 0.0),
                        },
                        inherit: 0.0,
                    },
                    size: r(0.55, 0.95),
                    rotation: r(0.0, std::f32::consts::TAU),
                    spin: r(-0.6, 0.6),
                    color: colors(&[(0.0, "#8f7f69"), (1.0, "#b0a08a")]),
                },
                update: UpdateModule {
                    drag: 2.4,
                    size_over_life: keys(&[(0.0, 0.5), (0.3, 1.2), (1.0, 2.3)]),
                    alpha_over_life: keys(&[(0.0, 0.0), (0.06, 0.55), (0.5, 0.3), (1.0, 0.0)]),
                    ground_follow: Some(GroundFollowDef {
                        reach: 0.75,
                        height: 0.35,
                    }),
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::PuffAnim,
                    flipbook: Some(puff_flipbook()),
                    blend: BlendMode::Alpha,
                    softness: 0.6,
                    lit: true,
                    self_shadow: 0.55,
                    ..Default::default()
                },
            },
            EmitterDef {
                name: "grit".into(),
                delay: 0.0,
                duration: None,
                spawn: burst(32, r(0.35, 0.7)),
                init: InitModule {
                    shape: ShapeDef::Ring { radius: r(0.6, 1.0) },
                    velocity: VelocityDef {
                        mode: VelocityMode::Directional {
                            dir: (0.0, 1.0, 0.0),
                            spread: 74.0,
                            speed: r(4.0, 10.0),
                        },
                        inherit: 0.0,
                    },
                    size: r(0.03, 0.06),
                    rotation: r(0.0, std::f32::consts::TAU),
                    spin: r(-6.0, 6.0),
                    color: colors(&[(0.0, "#6f6353"), (1.0, "#8a7c69")]),
                },
                update: UpdateModule {
                    gravity: (0.0, -9.8, 0.0),
                    drag: 0.6,
                    alpha_over_life: keys(&[(0.0, 1.0), (0.7, 0.8), (1.0, 0.0)]),
                    ..Default::default()
                },
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::Shard,
                    blend: BlendMode::Alpha,
                    lit: true,
                    ..Default::default()
                },
            },
        ],
    }
}

/// The fireball sheet of the stock explosion: 8 blended frames from a random start.
fn fire_flipbook() -> FlipbookDef {
    FlipbookDef {
        cols: 8,
        rows: 1,
        frames: 8,
        mode: FlipbookMode::Fps(10.0),
        random_start: true,
        blend_frames: true,
    }
}

/// The effects of this module, to register in one go.
pub fn blast_effects() -> Vec<VfxSystemDef> {
    vec![blast(), ground_ring()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_presets_validate_and_round_trip() {
        for def in blast_effects() {
            def.validate().expect("valid");
            let text = def.to_ron().expect("serializes");
            assert_eq!(
                VfxSystemDef::from_ron(&text).expect("parses"),
                def,
                "{}",
                def.name
            );
        }
    }

    /// The documented particle counts, which are what makes a hundred of them affordable.
    #[test]
    fn the_presets_stay_small() {
        let particles = |def: &VfxSystemDef| -> u32 {
            def.emitters
                .iter()
                .map(|e| match e.spawn.mode {
                    SpawnMode::Burst(n) => n,
                    _ => panic!("{}: a blast emitter is a burst", e.name),
                })
                .sum()
        };
        assert_eq!((blast().emitters.len(), particles(&blast())), (5, 59));
        assert_eq!((ground_ring().emitters.len(), particles(&ground_ring())), (2, 88));
        for def in blast_effects() {
            assert!(particles(&def) <= def.system.budget, "{}", def.name);
        }
    }
}
