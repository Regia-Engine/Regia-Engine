// SPDX-License-Identifier: MPL-2.0
//! A passage marked by several adjoining interior volumes (one per slice, as the showcase tunnels
//! slice each cell) shades every slice it shows as interior, while the sunlit exterior seen through
//! the mouth keeps its sky (ADR-14801).
//!
//! The forward passes used to test fragments against the one volume that contains the eye: the
//! eye's slice took the interior shade and every other visible slice the sky, so the tube printed
//! dim and bright bands at the slice boundaries, and the bands moved as the camera crossed them.
//! Each view here is drawn three times: with the sliced volumes, with one volume covering the whole
//! tube (every tube surface interior: the reference), and with the interior shade off (every surface
//! sky-lit: the control that shows the two shades differ). Pixels are classified by casting the
//! pixel's ray through the analytic scene, so the comparison reads the color image itself.
//!
//! The camera stands on both sides of two slice boundaries, looking down the tube and out of the
//! mouth, for both forward variant modes, both lite tiers, and the texture-view path.

use regia_core::glam::Vec3;
use regia_render::forward_lite::ForwardLite;
use regia_render::{
    DirectionalLightUniform, ForwardVariantMode, FrameQuality, FrameRenderer, INTERIOR_AMBIENT_FLOOR_LUX,
    INTERIOR_EXPOSURE_EV, InteriorVolume, LabMaterial, LabMesh, LabScene, LabVertex, OutdoorParams,
    PostSettings, RenderDevice, TextureViewSettings,
};

const W: u32 = 192;
const H: u32 = 108;
const FOV_Y: f32 = 1.0;
/// Tube cross-section: x in [-HALF_X, HALF_X], y in [0, TUBE_H]; it runs from the mouth at z = 0 to
/// a closed end at z = -TUBE_LEN.
const HALF_X: f32 = 2.0;
const TUBE_H: f32 = 3.0;
const TUBE_LEN: f32 = 40.0;
/// Length of one interior volume slice along the tube.
const SLICE: f32 = 5.0;
const SLICES: usize = 8;
/// The exterior: ground at y = 0 from the mouth to a far wall at z = FAR_Z.
const FAR_Z: f32 = 60.0;
const OUT_HALF_X: f32 = 40.0;
const FAR_TOP: f32 = 20.0;

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip interior membership: {err}");
            None
        }
    }
}

fn quad(corners: [[f32; 3]; 4]) -> LabMesh {
    let [a, b, _, d] = corners.map(Vec3::from_array);
    let normal = (b - a).cross(d - a).normalize_or_zero().to_array();
    LabMesh {
        vertices: corners
            .iter()
            .zip([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]])
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(*p, normal, uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

/// The tube (floor, roof, two walls, closed end; open at the mouth) and the exterior it opens on.
fn meshes() -> Vec<LabMesh> {
    let (x, y, z) = (HALF_X, TUBE_H, -TUBE_LEN);
    vec![
        quad([[-x, 0.0, z], [x, 0.0, z], [x, 0.0, 0.0], [-x, 0.0, 0.0]]),
        quad([[-x, y, z], [-x, y, 0.0], [x, y, 0.0], [x, y, z]]),
        quad([[-x, 0.0, z], [-x, 0.0, 0.0], [-x, y, 0.0], [-x, y, z]]),
        quad([[x, 0.0, z], [x, y, z], [x, y, 0.0], [x, 0.0, 0.0]]),
        quad([[-x, 0.0, z], [-x, y, z], [x, y, z], [x, 0.0, z]]),
        // Exterior ground and the far wall facing the mouth.
        quad([
            [-OUT_HALF_X, 0.0, 0.0],
            [-OUT_HALF_X, 0.0, FAR_Z],
            [OUT_HALF_X, 0.0, FAR_Z],
            [OUT_HALF_X, 0.0, 0.0],
        ]),
        quad([
            [-OUT_HALF_X, 0.0, FAR_Z],
            [-OUT_HALF_X, FAR_TOP, FAR_Z],
            [OUT_HALF_X, FAR_TOP, FAR_Z],
            [OUT_HALF_X, 0.0, FAR_Z],
        ]),
    ]
}

/// The tube cut into `SLICES` adjoining volumes, each fitted to the walls (their faces lie on them).
fn sliced_volumes() -> Vec<InteriorVolume> {
    (0..SLICES)
        .map(|k| {
            InteriorVolume::with_floor(
                [0.0, TUBE_H * 0.5, -SLICE * (k as f32 + 0.5)],
                [HALF_X, TUBE_H * 0.5, SLICE * 0.5],
            )
        })
        .collect()
}

/// One volume over the whole tube: every tube surface is interior.
fn whole_volume() -> Vec<InteriorVolume> {
    vec![InteriorVolume::with_floor(
        [0.0, TUBE_H * 0.5, -TUBE_LEN * 0.5],
        [HALF_X, TUBE_H * 0.5, TUBE_LEN * 0.5],
    )]
}

/// The draw path a case exercises.
#[derive(Clone, Copy, Debug)]
enum Path {
    /// `render_offscreen` with the given forward variant mode.
    Offscreen(ForwardVariantMode),
    /// `render_offscreen` through the lite forward shader at the given tier.
    Lite(ForwardLite),
    /// `render_texture_view` (its own view state and frame uniform), read back.
    TextureView,
}

struct Case {
    renderer: FrameRenderer,
    path: Path,
}

impl Case {
    fn new(path: Path) -> Self {
        let mut renderer = FrameRenderer::new();
        match path {
            Path::Offscreen(mode) => renderer.set_forward_variant_mode(Some(mode)),
            Path::Lite(tier) => {
                renderer.set_forward_variant_mode(Some(ForwardVariantMode::Full));
                renderer.set_forward_lite(Some(tier));
            }
            Path::TextureView => renderer.set_forward_variant_mode(Some(ForwardVariantMode::Full)),
        }
        Self { renderer, path }
    }

    fn render(
        &mut self,
        device: &RenderDevice,
        interiors: Vec<InteriorVolume>,
        interior_ambient: bool,
        eye: [f32; 3],
        target: [f32; 3],
    ) -> Vec<u8> {
        let mut quality = FrameQuality::LAB;
        quality.interior_ambient = interior_ambient;
        let post = PostSettings {
            exposure_ev: INTERIOR_EXPOSURE_EV,
            ..PostSettings::golden_deterministic()
        };
        let scene = LabScene {
            width: W,
            height: H,
            eye,
            target,
            fov_y: FOV_Y,
            near: 0.05,
            far: 200.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: true,
            exposure_ev: INTERIOR_EXPOSURE_EV,
            ambient_lux: INTERIOR_AMBIENT_FLOOR_LUX,
            double_sided: true,
            post: Some(post.clone()),
            // No direct sun: without shadows it would light the tube floor whatever the shade.
            directional: DirectionalLightUniform::new([0.2, -1.0, 0.15], [1.0, 1.0, 1.0], 0.0),
            local_lights: Vec::new(),
            materials: vec![LabMaterial {
                base_color: [0.6, 0.6, 0.6, 1.0],
                roughness: 0.8,
                ..LabMaterial::default()
            }],
            meshes: meshes(),
        };
        self.renderer.set_outdoor(OutdoorParams {
            interiors,
            ..OutdoorParams::default()
        });
        // Each draw is a separate shot: no temporal state carries between them.
        self.renderer.camera_cut();
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        match self.path {
            Path::Offscreen(_) | Path::Lite(_) => {
                self.renderer
                    .render_offscreen(device, &frame)
                    .expect("offscreen frame")
                    .pixels
            }
            Path::TextureView => {
                const VIEW: u64 = 0x14801;
                self.renderer
                    .render_texture_view(device, VIEW, frame, &TextureViewSettings::default())
                    .expect("texture view");
                self.renderer
                    .read_texture_target(device, VIEW)
                    .expect("texture view readback")
                    .pixels
            }
        }
    }
}

fn luma(px: &[u8], i: usize) -> f32 {
    let i = i * 4;
    0.2126 * f32::from(px[i]) + 0.7152 * f32::from(px[i + 1]) + 0.0722 * f32::from(px[i + 2])
}

/// What a pixel's ray hits first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    /// A tube surface inside slice `n` (0 at the mouth).
    Tube(usize),
    /// The exterior ground or far wall, seen through the mouth.
    Outdoor,
    /// Nothing (the sky background) or an ambiguous ray.
    Other,
}

/// The ray from `eye` (inside the tube) along `d` through the analytic scene.
fn trace(eye: Vec3, d: Vec3) -> Hit {
    let lo = Vec3::new(-HALF_X, 0.0, -TUBE_LEN);
    let hi = Vec3::new(HALF_X, TUBE_H, 0.0);
    let exit = |axis: usize| {
        let v = d[axis];
        if v > 1.0e-6 {
            (hi[axis] - eye[axis]) / v
        } else if v < -1.0e-6 {
            (lo[axis] - eye[axis]) / v
        } else {
            f32::INFINITY
        }
    };
    let (tx, ty, tz) = (exit(0), exit(1), exit(2));
    let t = tx.min(ty).min(tz);
    let p = eye + d * t;
    let side = tz > tx.min(ty);
    if !side && d.z < 0.0 {
        return Hit::Tube(SLICES - 1);
    }
    if side {
        // A wall, the floor or the roof: the slice the point is in. A point on a slice boundary is
        // ambiguous.
        let along = -p.z / SLICE;
        let frac = along - along.floor();
        if !(0.02..=0.98).contains(&frac) {
            return Hit::Other;
        }
        return Hit::Tube((along.floor().max(0.0) as usize).min(SLICES - 1));
    }
    // Out through the mouth: the ground, then the far wall.
    if d.y < 0.0 {
        let tg = -eye.y / d.y;
        let g = eye + d * tg;
        if g.z > 0.0 && g.z < FAR_Z && g.x.abs() < OUT_HALF_X {
            return Hit::Outdoor;
        }
    }
    if d.z > 0.0 {
        let tw = (FAR_Z - eye.z) / d.z;
        let w = eye + d * tw;
        if w.x.abs() < OUT_HALF_X && w.y > 0.0 && w.y < FAR_TOP {
            return Hit::Outdoor;
        }
    }
    Hit::Other
}

/// Per pixel, the hit its centre's ray and its four neighbours' centres agree on, else
/// [`Hit::Other`]: edges where the rasterizer and this tracer could
/// disagree are left out.
fn classify(eye: [f32; 3], target: [f32; 3]) -> Vec<Hit> {
    let eye = Vec3::from_array(eye);
    let forward = (Vec3::from_array(target) - eye).normalize();
    let right = forward.cross(Vec3::Y).normalize();
    let up = right.cross(forward);
    let tan_half = (FOV_Y * 0.5).tan();
    let aspect = W as f32 / H as f32;
    let ray = |x: f32, y: f32| {
        let ndc_x = 2.0 * x / W as f32 - 1.0;
        let ndc_y = 1.0 - 2.0 * y / H as f32;
        (forward + right * (ndc_x * tan_half * aspect) + up * (ndc_y * tan_half)).normalize()
    };
    let mut hits = Vec::with_capacity((W * H) as usize);
    for py in 0..H {
        for px in 0..W {
            let (x, y) = (px as f32, py as f32);
            let samples = [
                (x - 0.5, y + 0.5),
                (x + 1.5, y + 0.5),
                (x + 0.5, y - 0.5),
                (x + 0.5, y + 1.5),
                (x + 0.5, y + 0.5),
            ];
            let first = trace(eye, ray(samples[0].0, samples[0].1));
            let agreed = samples[1..]
                .iter()
                .all(|&(sx, sy)| trace(eye, ray(sx, sy)) == first);
            hits.push(if agreed { first } else { Hit::Other });
        }
    }
    hits
}

/// Mean luma of `px` over the pixels `pick` selects, and how many there are.
fn mean_over(px: &[u8], hits: &[Hit], pick: impl Fn(Hit) -> bool) -> (f32, usize) {
    let (mut sum, mut n) = (0.0, 0);
    for (i, &hit) in hits.iter().enumerate() {
        if pick(hit) {
            sum += luma(px, i);
            n += 1;
        }
    }
    (if n == 0 { 0.0 } else { sum / n as f32 }, n)
}

/// Mean absolute luma difference between two images over the pixels `pick` selects.
fn mean_abs_diff(a: &[u8], b: &[u8], hits: &[Hit], pick: impl Fn(Hit) -> bool) -> f32 {
    let (mut sum, mut n) = (0.0, 0);
    for (i, &hit) in hits.iter().enumerate() {
        if pick(hit) {
            sum += (luma(a, i) - luma(b, i)).abs();
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { sum / n as f32 }
}

/// Eyes on both sides of the boundaries between slices 0 and 1 (z = -5) and 4 and 5 (z = -25).
const DOWN_EYES: [[f32; 3]; 4] = [
    [0.3, 1.6, -4.8],
    [0.3, 1.6, -5.2],
    [0.3, 1.6, -24.8],
    [0.3, 1.6, -25.2],
];
/// Eyes near the mouth (either side of the first boundary) for the views out of it.
const MOUTH_EYES: [[f32; 3]; 2] = [[0.3, 1.6, -4.8], [0.3, 1.6, -5.2]];

fn check_path(path: Path) {
    let Some(device) = device() else {
        return;
    };
    let mut case = Case::new(path);
    // Down the tube: every visible slice must match the whole-tube reference.
    for eye in DOWN_EYES {
        let target = [eye[0] - 0.4, eye[1] - 0.5, eye[2] - 10.0];
        let hits = classify(eye, target);
        let sliced = case.render(&device, sliced_volumes(), true, eye, target);
        let whole = case.render(&device, whole_volume(), true, eye, target);
        let sky = case.render(&device, sliced_volumes(), false, eye, target);
        let tube = |h: Hit| matches!(h, Hit::Tube(_));
        let control = mean_abs_diff(&whole, &sky, &hits, tube);
        let off = mean_abs_diff(&sliced, &whole, &hits, tube);
        eprintln!("{path:?} down eye {eye:?}: tube |sliced-whole| {off:.2}, |sky-whole| {control:.2}");
        assert!(
            control > 10.0,
            "{path:?} eye {eye:?}: the interior and sky shades must differ for the test to see a \
             sky-lit slice ({control:.2})"
        );
        let mut slices_seen = 0;
        for slice in 0..SLICES {
            let in_slice = |h: Hit| h == Hit::Tube(slice);
            let (l_sliced, n) = mean_over(&sliced, &hits, in_slice);
            if n < 30 {
                continue;
            }
            slices_seen += 1;
            let (l_whole, _) = mean_over(&whole, &hits, in_slice);
            let (l_sky, _) = mean_over(&sky, &hits, in_slice);
            eprintln!(
                "  slice {slice}: {n} px, mean luma sliced {l_sliced:.1}, whole-tube {l_whole:.1}, sky-lit {l_sky:.1}"
            );
            assert!(
                (l_sliced - l_whole).abs() <= 2.0,
                "{path:?} eye {eye:?}: slice {slice} prints {l_sliced:.1} where the whole-tube volume \
                 prints {l_whole:.1} (sky-lit {l_sky:.1}): a visible slice lost the interior shade"
            );
        }
        assert!(
            slices_seen >= 3,
            "{path:?} eye {eye:?}: the view must show several slices ({slices_seen})"
        );
        assert!(
            off <= 1.5,
            "{path:?} eye {eye:?}: tube pixels differ from the whole-tube reference by {off:.2} on average"
        );
    }
    // Out of the mouth: the exterior keeps the sky; the tube around the mouth stays interior.
    for eye in MOUTH_EYES {
        let target = [eye[0] - 0.3, eye[1] - 0.4, eye[2] + 10.0];
        let hits = classify(eye, target);
        let sliced = case.render(&device, sliced_volumes(), true, eye, target);
        let whole = case.render(&device, whole_volume(), true, eye, target);
        let sky = case.render(&device, sliced_volumes(), false, eye, target);
        let outdoor = |h: Hit| h == Hit::Outdoor;
        let tube = |h: Hit| matches!(h, Hit::Tube(_));
        let (l_out, n_out) = mean_over(&sliced, &hits, outdoor);
        let (l_out_sky, _) = mean_over(&sky, &hits, outdoor);
        let (l_tube, n_tube) = mean_over(&sliced, &hits, tube);
        let out_vs_sky = mean_abs_diff(&sliced, &sky, &hits, outdoor);
        let tube_vs_whole = mean_abs_diff(&sliced, &whole, &hits, tube);
        eprintln!(
            "{path:?} mouth eye {eye:?}: exterior {n_out} px luma {l_out:.1} (all sky-lit {l_out_sky:.1}, \
             mean |diff| {out_vs_sky:.2}); tube {n_tube} px luma {l_tube:.1}, |sliced-whole| {tube_vs_whole:.2}"
        );
        assert!(
            n_out >= 200,
            "{path:?} eye {eye:?}: the mouth must show the exterior ({n_out} px)"
        );
        assert!(
            out_vs_sky <= 2.0,
            "{path:?} eye {eye:?}: the exterior through the mouth must keep its daylight \
             (mean |diff| {out_vs_sky:.2} from the sky-lit frame)"
        );
        assert!(
            tube_vs_whole <= 1.5,
            "{path:?} eye {eye:?}: tube pixels around the mouth differ from the whole-tube reference \
             by {tube_vs_whole:.2}"
        );
    }
}

#[test]
fn sliced_passage_is_interior_lit_in_every_slice_full_variants() {
    check_path(Path::Offscreen(ForwardVariantMode::Full));
}

#[test]
fn sliced_passage_is_interior_lit_in_every_slice_per_frame_variants() {
    check_path(Path::Offscreen(ForwardVariantMode::PerFrame));
}

#[test]
fn sliced_passage_is_interior_lit_in_every_slice_lite_low() {
    check_path(Path::Lite(ForwardLite::Low));
}

#[test]
fn sliced_passage_is_interior_lit_in_every_slice_lite_high() {
    check_path(Path::Lite(ForwardLite::High));
}

#[test]
fn sliced_passage_is_interior_lit_in_every_slice_texture_view() {
    check_path(Path::TextureView);
}
