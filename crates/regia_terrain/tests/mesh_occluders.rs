// SPDX-License-Identifier: MPL-2.0
//! The large-mesh proxy WGSL (`regia_render::mesh_occluders`) is duplicated in the terrain
//! shader, which is plain WGSL without the engine's module composer: both copies must agree.
//! On the forward side the structs and pure helpers are the `mesh occluder geometry` block of
//! the `regia::forward::occluder_geometry` module (ADR-1552) and the functions that read the
//! occluder uniform are the `mesh occluders` block of `lab_forward.wgsl`; terrain.wgsl holds a
//! copy of each.

/// The text from `// BEGIN <name>` up to `// END <name>`; each marker occurs exactly once.
fn block<'a>(source: &'a str, name: &str) -> &'a str {
    let begin = format!("// BEGIN {name}");
    let end = format!("// END {name}");
    assert_eq!(source.matches(begin.as_str()).count(), 1, "one `{begin}` marker");
    assert_eq!(source.matches(end.as_str()).count(), 1, "one `{end}` marker");
    let start = source.find(begin.as_str()).expect("begin marker");
    let stop = source.find(end.as_str()).expect("end marker");
    assert!(start < stop, "`{begin}` comes before `{end}`");
    &source[start..stop]
}

/// The structs and pure form factors (`regia::forward::occluder_geometry`).
const GEOMETRY: &str = "mesh occluder geometry";
/// The functions that read the `mesh_occ` uniform (`lab_forward.wgsl`).
const OCCLUDERS: &str = "mesh occluders";

/// The per-frame and device forward flags (ADR-10767, ADR-14739) the forward block may branch on.
const FORWARD_VARIANT_FLAGS: &[&str] = &["FORWARD_NO_FAR_BAND", "MESH_OCCLUDER_FAR_STORAGE"];

/// `text` as the composer writes it with `defined` enabled and every other flag in
/// [`FORWARD_VARIANT_FLAGS`] disabled: an `#ifdef` branch is kept only when its flag is in
/// `defined`, and an `#ifndef` branch is kept only when its flag is not in `defined`.
fn compose_forward_variants(text: &str, defined: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    // `Some(active)` inside a directive: whether its current branch is written.
    let mut open: Option<bool> = None;
    for line in text.split_inclusive('\n') {
        let directive = line.trim();
        if let Some(rest) = directive.strip_prefix('#') {
            let (word, flag) = rest.split_once(' ').unwrap_or((rest, ""));
            let flag = flag.trim();
            match word {
                "ifdef" | "ifndef" => {
                    assert!(open.is_none(), "nested `{directive}` in the forward block");
                    assert!(
                        FORWARD_VARIANT_FLAGS.contains(&flag),
                        "`{directive}`: the forward block may branch only on {FORWARD_VARIANT_FLAGS:?}"
                    );
                    let is_def = defined.contains(&flag);
                    open = Some(if word == "ifdef" { is_def } else { !is_def });
                }
                "else" => {
                    let active = open.expect("`#else` without `#ifdef`");
                    open = Some(!active);
                }
                "endif" => {
                    assert!(open.take().is_some(), "`#endif` without `#ifdef`");
                }
                _ => panic!("unexpected directive `{directive}` in the forward block"),
            }
            continue;
        }
        if open != Some(false) {
            out.push_str(line);
        }
    }
    assert!(open.is_none(), "unterminated directive in the forward block");
    out
}

#[test]
fn occluder_wgsl_copies_match() {
    let geometry = include_str!("../../regia_render/shaders/forward_occluder_geometry.wgsl");
    let forward = include_str!("../../regia_render/shaders/lab_forward.wgsl");
    let terrain = include_str!("../src/gpu/terrain.wgsl");
    assert_eq!(block(geometry, GEOMETRY), block(terrain, GEOMETRY));
    // The forward block branches on `FORWARD_NO_FAR_BAND` (ADR-10767) and
    // `MESH_OCCLUDER_FAR_STORAGE` (ADR-14739); terrain.wgsl has no composer, so its base copy
    // holds the uniform `Full` variant and `with_far_occluder_storage` produces the storage copy.
    let terrain_block = block(terrain, OCCLUDERS);
    assert!(
        !terrain_block.lines().any(|l| l.trim_start().starts_with('#')),
        "terrain.wgsl is plain WGSL: no directive in its `{OCCLUDERS}` copy"
    );
    assert_eq!(
        compose_forward_variants(block(forward, OCCLUDERS), &[]),
        terrain_block
    );
    let terrain_storage = regia_terrain::gpu::with_far_occluder_storage(terrain);
    assert_eq!(
        compose_forward_variants(block(forward, OCCLUDERS), &["MESH_OCCLUDER_FAR_STORAGE"]),
        block(&terrain_storage, OCCLUDERS)
    );
    // The forward shader reaches the geometry block only through the module import.
    assert!(forward.contains("#import regia::forward::occluder_geometry::"));
}

#[test]
fn terrain_shared_draw_shades_storage_far_band_past_128_and_survives_floating_origin_rebase() {
    use regia_render::{
        DirectionalLightUniform, FrameQuality, FrameRenderer, FrameScene, MAX_MESH_OCCLUDERS, MeshOccluder,
        MinspecProfile, OccluderFarBackend, OutdoorParams, PostSettings, RenderDevice,
    };
    use regia_terrain::{CdlodConfig, TerrainLayers, TerrainMap, TerrainSharedDraw};

    const W: u32 = 96;
    const H: u32 = 64;

    let layers = TerrainLayers::from_ron(
        r#"
        TerrainLayers(
            version: 1,
            wetness_default: 0.0,
            layers: [
                LayerDesc(
                    name: "ground",
                    albedo: (0.75, 0.75, 0.75),
                    roughness: 0.95,
                    tiling: 4.0,
                    slope_min: 0.0,
                    slope_max: 1.6,
                    altitude_min: -1000.0,
                    altitude_max: 5000.0,
                    blend_sharpness: 0.15,
                    triplanar: false,
                ),
            ],
        )
        "#,
    )
    .expect("layers");
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 512.0, 1.0, 0.0).expect("flat map");

    let make_proxies = |shift: [f32; 3]| -> Vec<MeshOccluder> {
        let mut list: Vec<MeshOccluder> = (0..199)
            .map(|k| {
                let col = (k % 15) as f32 - 7.0;
                let row = (k / 15) as f32;
                MeshOccluder {
                    center: [col * 6.0 - shift[0], 1.0 - shift[1], -10.0 - row * 7.0 - shift[2]],
                    axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                    half_extents: [2.0, 1.0, 1.5],
                    albedo: [0.35; 3],
                    ground_y: -shift[1],
                    far_band: true,
                }
            })
            .collect();
        // 200th proxy placed at world (120, 3, -180): both furthest from the eye (rank 199)
        // and strictly largest X so after X-sorting it lands at storage index 167 (>= 128),
        // beyond the 128-entry uniform array.
        list.push(MeshOccluder {
            center: [120.0 - shift[0], 3.0 - shift[1], -180.0 - shift[2]],
            axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            half_extents: [16.0, 3.0, 16.0],
            albedo: [0.35; 3],
            ground_y: -shift[1],
            far_band: true,
        });
        list
    };

    let center_luma = |pixels: &[u8]| -> f32 {
        let px = ((H / 2) * W + (W / 2)) as usize * 4;
        0.2126 * f32::from(pixels[px])
            + 0.7152 * f32::from(pixels[px + 1])
            + 0.0722 * f32::from(pixels[px + 2])
    };

    let render_terrain = |device: &RenderDevice,
                          renderer: &mut FrameRenderer,
                          proxies: Vec<MeshOccluder>,
                          shift: [f32; 3]|
     -> Vec<u8> {
        let mut quality = FrameQuality::LAB;
        quality.physical_atmosphere = true;
        let post = PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 12.5,
            ..PostSettings::default()
        };
        let scene = FrameScene {
            width: W,
            height: H,
            eye: [-shift[0], 14.0 - shift[1], -shift[2]],
            target: [120.0 - shift[0], -shift[1], -180.0 - shift[2]],
            fov_y: 0.14,
            near: 0.5,
            far: 500.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: true,
            exposure_ev: 12.5,
            ambient_lux: 0.0,
            double_sided: false,
            post: Some(&post),
            fog: regia_render::FogSettings::default(),
            directional: DirectionalLightUniform {
                direction: [0.0, -0.25, -0.9682],
                _pad_dir: 0,
                color: [1.0; 3],
                illuminance: 20_000.0,
            },
            local_lights: &[],
            quality,
            meshes: Vec::new(),
        };
        renderer.set_outdoor(OutdoorParams::default());
        renderer.set_mesh_occluders(proxies);
        let out = renderer
            .render_offscreen(device, &scene)
            .expect("terrain offscreen");
        device.wait_idle().expect("wait idle");
        out.pixels
    };

    let device = RenderDevice::headless().expect("headless adapter");
    assert!(regia_render::far_occluder_storage_supported(
        &device.device.limits()
    ));
    let draw = TerrainSharedDraw::new_runtime(&device, map.clone(), &layers, CdlodConfig::default(), 0)
        .expect("terrain shared draw");
    let mut renderer = FrameRenderer::new();
    renderer.set_shared_draw(Some(Box::new(draw)));

    let all_proxies = make_proxies([0.0; 3]);
    let without_last = all_proxies[..199].to_vec();
    let px_without = render_terrain(&device, &mut renderer, without_last, [0.0; 3]);
    let px_with = render_terrain(&device, &mut renderer, all_proxies, [0.0; 3]);

    assert_eq!(
        renderer.mesh_occluder_far_diagnostics().backend,
        OccluderFarBackend::Storage
    );
    assert_eq!(renderer.mesh_occluder_bands().near, MAX_MESH_OCCLUDERS);
    assert_eq!(renderer.mesh_occluder_bands().far, 200 - MAX_MESH_OCCLUDERS);
    assert_eq!(renderer.mesh_occluder_bands().dropped, 0);
    assert_eq!(renderer.mesh_occluder_far_band().blobs[167].geom[0], 120.0);

    let luma_without = center_luma(&px_without);
    let luma_with = center_luma(&px_with);
    assert!(
        luma_without > 15.0,
        "terrain ground under open sky should be lit: {luma_without}"
    );
    assert!(
        luma_with + 3.0 < luma_without,
        "terrain must darken under storage far proxy #200: with={luma_with}, without={luma_without}"
    );

    // Floating-origin rebase: shift renderer origin by (512, 0, -512) and move local scene/proxies
    // by (-512, 0, 512) so world positions stay identical.
    let origin_shift = [512.0, 0.0, -512.0];
    renderer.shift_history(origin_shift);
    let px_rebased = render_terrain(&device, &mut renderer, make_proxies(origin_shift), origin_shift);
    let luma_rebased = center_luma(&px_rebased);
    assert!(
        (luma_rebased - luma_with).abs() < 3.0,
        "rebased terrain far-band shade must agree with unshifted: rebased={luma_rebased}, unshifted={luma_with}"
    );

    // Forced-low-limit Mobile device runs terrain uniform fallback cleanly without validation errors.
    let mobile =
        RenderDevice::headless_with_profile(MinspecProfile::Mobile).expect("mobile headless adapter");
    let mobile_draw = TerrainSharedDraw::new_runtime(&mobile, map, &layers, CdlodConfig::default(), 0)
        .expect("mobile terrain draw");
    let mut mobile_renderer = FrameRenderer::new();
    mobile_renderer.set_shared_draw(Some(Box::new(mobile_draw)));
    let _ = render_terrain(&mobile, &mut mobile_renderer, make_proxies([0.0; 3]), [0.0; 3]);
    assert_eq!(
        mobile_renderer.mesh_occluder_far_diagnostics().backend,
        OccluderFarBackend::Uniform
    );
}
