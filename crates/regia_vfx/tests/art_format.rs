// SPDX-License-Identifier: MPL-2.0
//! `.vfx.ron` v10 art inputs (ADR-16083) at the format level: a v10 file with a texture,
//! sampler settings, explicit UV rects, a premultiplied blend and a lit particle material
//! round-trips; a v9 file loads with none of them and saves at v10; the validator refuses the
//! combinations the GPU cannot draw; the art record packs what the shaders unpack. No GPU.

use regia_vfx::art::{ArtImage, ArtSlot, RectRun, VfxArtError, VfxTexture, art_record, flags};
use regia_vfx::format::{
    BlendMode, MAX_UV_RECTS, ParticleShading, TextureAddress, TextureFilter, VFX_FORMAT_VERSION,
    VfxFormatError, VfxSystemDef,
};

/// A one-emitter effect at `version` with the render module `render` (a `Billboard` unless the
/// text starts with its mode), so a refusal is the validator's, not a missing field's.
fn effect(version: u32, render: &str) -> String {
    let mode = if render.starts_with("mode:") {
        ""
    } else {
        "mode: Billboard, "
    };
    format!(
        r##"(
    version: {version},
    name: "art",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: 1.0, max: 1.0)),
        init: (size: (min: 1.0, max: 1.0), color: [(t: 0.0, color: "#ffffff")]),
        render: ({mode}{render}),
    )],
)"##
    )
}

const FULL: &str = r#"mode: Billboard, blend: Premultiplied,
    texture: Some((name: "fx/smoke", filter: Nearest, address: Mirror, mipmaps: false)),
    flipbook: Some((cols: 4, rows: 4, frames: 16, mode: OverLife, random_start: true)),
    uv_rects: [(u: 0.0, v: 0.0, w: 0.5, h: 0.5), (u: 0.5, v: 0.5, w: 0.5, h: 0.5)],
    material: Some((shading: Lit, normal_map: Some("fx/smoke_n")))"#;

#[test]
fn the_format_is_v10() {
    assert_eq!(VFX_FORMAT_VERSION, 10);
}

#[test]
fn a_v10_art_emitter_round_trips() {
    let def = VfxSystemDef::from_ron(&effect(10, FULL)).expect("v10 parses");
    let r = &def.emitters[0].render;
    let tex = r.texture.as_ref().expect("texture");
    assert_eq!(tex.name, "fx/smoke");
    assert_eq!(
        (tex.filter, tex.address, tex.mipmaps),
        (TextureFilter::Nearest, TextureAddress::Mirror, false)
    );
    assert_eq!(r.blend, BlendMode::Premultiplied);
    assert_eq!(r.uv_rects.len(), 2);
    let material = r.material.as_ref().expect("material");
    assert_eq!(material.shading, ParticleShading::Lit);
    assert_eq!(material.normal_map.as_deref(), Some("fx/smoke_n"));
    let saved = def.to_ron().expect("saves");
    assert_eq!(VfxSystemDef::from_ron(&saved).expect("re-parses"), def);
}

#[test]
fn texture_defaults_are_linear_clamp_mipmapped() {
    let def = VfxSystemDef::from_ron(&effect(10, r#"texture: Some((name: "t"))"#)).expect("parses");
    let tex = def.emitters[0].render.texture.as_ref().expect("texture");
    assert_eq!(
        (tex.filter, tex.address, tex.mipmaps),
        (TextureFilter::Linear, TextureAddress::Clamp, true)
    );
}

#[test]
fn a_v9_file_loads_without_art_and_saves_at_v10() {
    let def = VfxSystemDef::from_ron(&effect(9, "mode: Billboard, blend: Alpha")).expect("v9 loads");
    let r = &def.emitters[0].render;
    assert!(r.texture.is_none() && r.uv_rects.is_empty() && r.material.is_none());
    assert_eq!(def.version, VFX_FORMAT_VERSION);
    let saved = def.to_ron().expect("saves");
    assert!(saved.contains("version: 10"), "{saved}");
    // The ribbon look always writes its own `texture` key; the v10 art fields are left out.
    assert!(
        !saved.contains("texture: Some") && !saved.contains("material:") && !saved.contains("uv_rects:"),
        "{saved}"
    );
}

#[test]
fn v9_refuses_the_v10_fields() {
    for render in [
        r#"texture: Some((name: "t"))"#,
        "blend: Premultiplied",
        "mode: Mesh, material: Some((shading: Lit))",
    ] {
        let got = VfxSystemDef::from_ron(&effect(9, render));
        assert!(
            matches!(got, Err(VfxFormatError::Migration(_))),
            "{render}: {got:?}"
        );
    }
}

#[test]
fn the_validator_refuses_what_the_gpu_cannot_draw() {
    let refused = [
        ("empty texture name", r#"texture: Some((name: ""))"#.to_string()),
        (
            "ribbon texture",
            r#"mode: Ribbon, texture: Some((name: "t"))"#.into(),
        ),
        (
            "haze texture",
            r#"heat_haze: 2.0, texture: Some((name: "t"))"#.into(),
        ),
        (
            "rects without texture",
            "uv_rects: [(u: 0.0, v: 0.0, w: 1.0, h: 1.0)]".into(),
        ),
        (
            "zero-width rect",
            r#"texture: Some((name: "t")), uv_rects: [(u: 0.0, v: 0.0, w: 0.0, h: 1.0)]"#.into(),
        ),
        (
            "too many rects",
            format!(
                r#"texture: Some((name: "t")), uv_rects: [{}]"#,
                vec!["(u: 0.0, v: 0.0, w: 1.0, h: 1.0)"; MAX_UV_RECTS + 1].join(", ")
            ),
        ),
        (
            "oversized grid",
            r#"texture: Some((name: "t")), flipbook: Some((cols: 65, rows: 1, frames: 1, mode: OverLife))"#
                .into(),
        ),
        (
            "sprite material without texture",
            "material: Some((shading: Lit))".into(),
        ),
        (
            "ribbon material",
            r#"mode: Ribbon, material: Some((shading: Unlit))"#.into(),
        ),
        (
            "empty normal map",
            r#"texture: Some((name: "t")), material: Some((shading: Lit, normal_map: Some("")))"#.into(),
        ),
    ];
    for (what, render) in refused {
        let got = VfxSystemDef::from_ron(&effect(10, &render));
        assert!(
            matches!(got, Err(VfxFormatError::Invalid(_))),
            "{what} is refused: {got:?}"
        );
    }
    // A mesh particle may use a material without a texture (vertex colours, lit).
    VfxSystemDef::from_ron(&effect(10, "mode: Mesh, material: Some((shading: Lit))")).expect("mesh material");
}

#[test]
fn the_art_record_packs_what_the_shaders_unpack() {
    let def = VfxSystemDef::from_ron(&effect(10, FULL)).expect("parses");
    let render = &def.emitters[0].render;
    let r = art_record(
        render,
        Some(ArtSlot {
            first_layer: 3,
            layers: 2,
        }),
        Some(ArtSlot {
            first_layer: 40,
            layers: 2,
        }),
        Some(RectRun { first: 100, count: 2 }),
    );
    // The WGSL reads: colour first layer `y & 0xff`, normal first `(y >> 8) & 0xff`, normal
    // layers `(y >> 16) & 0xff`; rects `z & 0xffff` and `z >> 16`; grid `w & 0xff`,
    // `(w >> 8) & 0xff`, colour layers `w >> 16`.
    assert_eq!(r[1] & 0xff, 3);
    assert_eq!((r[1] >> 8) & 0xff, 40);
    assert_eq!((r[1] >> 16) & 0xff, 2);
    assert_eq!((r[2] & 0xffff, r[2] >> 16), (100, 2));
    assert_eq!((r[3] & 0xff, (r[3] >> 8) & 0xff, r[3] >> 16), (4, 4, 2));
    for bit in [
        flags::TEXTURED,
        flags::PREMULTIPLIED,
        flags::NEAREST,
        flags::NO_MIPS,
        flags::LIT,
        flags::NORMAL_MAP,
        flags::RECTS,
        flags::MATERIAL,
    ] {
        assert_ne!(r[0] & bit, 0, "flag {bit} set");
    }
    assert_eq!((r[0] >> flags::ADDRESS_SHIFT) & 3, 2, "mirror");
}

#[test]
fn art_images_and_arrays_refuse_bad_input() {
    assert_eq!(
        ArtImage::from_rgba8(2, 2, vec![0; 15])
            .map(|_| ())
            .map_err(|e| e.code()),
        Err("bad_texture")
    );
    assert!(ArtImage::from_rgba8(0, 2, Vec::new()).is_err());
    assert!(VfxTexture::array(Vec::new()).is_err());
    assert_eq!(VfxArtError::Missing("x".into()).code(), "missing_texture");
}

const MOTION: &str = r#"texture: Some((name: "s")),
    flipbook: Some((cols: 4, rows: 4, frames: 16, mode: OverLife, blend_frames: true)),
    motion_vectors: Some((texture: "s_mv", strength: 0.125))"#;

#[test]
fn motion_vectors_round_trip_and_stay_out_of_files_without_them() {
    let def = VfxSystemDef::from_ron(&effect(10, MOTION)).expect("parses");
    let saved = def.to_ron().expect("saves");
    assert!(saved.contains("s_mv") && saved.contains("0.125"), "{saved}");
    assert_eq!(VfxSystemDef::from_ron(&saved).expect("re-parses"), def);
    let plain = VfxSystemDef::from_ron(&effect(10, "blend: Alpha")).expect("parses");
    assert!(!plain.to_ron().expect("saves").contains("motion_vectors"));
}

#[test]
fn v9_refuses_motion_vectors() {
    let render = MOTION.replace(r#"texture: Some((name: "s")),"#, "");
    let got = VfxSystemDef::from_ron(&effect(9, &render));
    assert!(matches!(got, Err(VfxFormatError::Migration(_))), "{got:?}");
}

#[test]
fn motion_vectors_need_a_cross_faded_textured_sprite() {
    for (what, from, to) in [
        ("no texture", r#"texture: Some((name: "s")),"#, ""),
        ("no cross-fade", ", blend_frames: true", ""),
        ("one frame", "frames: 16", "frames: 1"),
        ("no name", "s_mv", ""),
        ("no strength", "0.125", "0.0"),
        ("too strong", "0.125", "1.5"),
        ("not finite", "0.125", "NaN"),
    ] {
        let got = VfxSystemDef::from_ron(&effect(10, &MOTION.replace(from, to)));
        assert!(matches!(got, Err(VfxFormatError::Invalid(_))), "{what}: {got:?}");
    }
    let mesh = format!("mode: Mesh, {MOTION}");
    let got = VfxSystemDef::from_ron(&effect(10, &mesh));
    assert!(matches!(got, Err(VfxFormatError::Invalid(_))), "mesh: {got:?}");
}
