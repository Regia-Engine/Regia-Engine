// SPDX-License-Identifier: MPL-2.0
//! Overlap of mesh-particle instances (KIF-0400).
//!
//! Mesh particles blend premultiplied, back to front, and do not write the scene depth. Within
//! that contract a nearer instance's visible face must cover a farther instance, and where two
//! opaque meshes cross the nearer fragment must win on each side of the crossing.

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use regia_core::math::Vec3;
    use regia_render::RenderDevice;

    use crate::format::{VFX_FORMAT_VERSION, VfxSystemDef};
    use crate::gpu::VfxLighting;
    use crate::mesh_shape::VfxMesh;
    use crate::offscreen::VfxHarness;
    use crate::scene::{VfxLibrary, VfxScene};
    use crate::sim::LodInput;
    use crate::{VfxCamera, VfxProfile};

    const W: u32 = 160;
    const H: u32 = 120;
    const DT: f32 = 1.0 / 60.0;
    const FRAMES: u32 = 4;
    /// Above the harness ground so the ground plane does not cover the quads.
    const AT: Vec3 = Vec3::new(0.0, 2.5, 0.0);

    fn device() -> &'static RenderDevice {
        static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
        DEVICE.get_or_init(|| match RenderDevice::headless() {
            Ok(device) => device,
            Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
        })
    }

    fn profile() -> VfxProfile {
        VfxProfile {
            particle_capacity: 1024,
            soft_particle_res: crate::gpu::SoftParticleRes::Full,
            ..VfxProfile::desktop_high()
        }
    }

    /// One still mesh particle, 2 m across, no spin, opaque `color` (`#rrggbb`).
    fn system(name: &str, mesh: &str, color: &str, lit: bool) -> VfxSystemDef {
        VfxSystemDef::from_ron(&format!(
            r##"(
    version: {VFX_FORMAT_VERSION},
    name: "{name}",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: 30.0, max: 30.0)),
        init: (
            size: (min: 2.0, max: 2.0),
            rotation: (min: 0.0, max: 0.0),
            color: [(t: 0.0, color: "{color}")],
        ),
        render: (mode: Mesh, blend: Alpha, lit: {lit}, mesh: Some("{mesh}")),
    )],
)"##
        ))
        .expect("mesh overlap effect parses")
    }

    /// Unit quad in the xy plane. `toward_plus_z` winds the front face toward +z (the camera at
    /// -z then sees the back).
    fn quad(toward_plus_z: bool) -> VfxMesh {
        let positions = [
            [-0.5, -0.5, 0.0],
            [0.5, -0.5, 0.0],
            [0.5, 0.5, 0.0],
            [-0.5, 0.5, 0.0],
        ];
        let indices: &[u32] = if toward_plus_z {
            &[0, 1, 2, 0, 2, 3]
        } else {
            &[0, 2, 1, 0, 3, 2]
        };
        VfxMesh::from_triangles(&positions, indices).expect("quad")
    }

    /// One quad tilted about y: `z_left` / `z_right` are the local z of the x = ±0.5 edges.
    fn tilted(z_left: f32, z_right: f32) -> VfxMesh {
        let positions = [
            [-0.5, -0.5, z_left],
            [0.5, -0.5, z_right],
            [0.5, 0.5, z_right],
            [-0.5, 0.5, z_left],
        ];
        VfxMesh::from_triangles(&positions, &[0, 1, 2, 0, 2, 3]).expect("tilted quad")
    }

    struct Shot {
        hdr: Vec<f32>,
        pixels: Vec<u8>,
        mesh_particles: u32,
    }

    /// Plays `spawns` (effect name, origin) with `meshes` registered. The sun sits on the
    /// camera's side of the world so a back face toward the camera is lit.
    fn shoot(meshes: Vec<(&str, VfxMesh)>, spawns: Vec<(&str, Vec3)>, lit_defs: Vec<VfxSystemDef>) -> Shot {
        let mut library = VfxLibrary::new();
        for (name, mesh) in meshes {
            library.add_mesh(name, mesh);
        }
        for def in lit_defs {
            library.add(def).expect("valid effect");
        }
        let mut scene = VfxScene::new(library);
        for (name, at) in spawns {
            scene.spawn(name, at, Vec3::Z, 3).expect("spawned");
        }
        let camera = VfxCamera::looking_at(AT + Vec3::new(0.0, 0.0, -6.0), AT);
        let mut harness = VfxHarness::new(device(), profile()).expect("harness");
        harness.set_bloom(false);
        harness.set_capture_hdr(true);
        harness.set_lighting(VfxLighting {
            sun_direction: [0.0, 0.0, -1.0],
            sun_color: [1.0, 1.0, 1.0],
            ambient: 0.2,
            exposure: 1.0,
        });
        let mut last = None;
        for _ in 0..FRAMES {
            scene.update(
                DT,
                &LodInput {
                    camera_pos: camera.eye,
                },
                1024,
            );
            scene.upload(harness.gpu());
            last = Some(harness.render(device(), &camera, W, H, DT).expect("frame"));
        }
        let frame = last.expect("frames ran");
        Shot {
            hdr: frame.hdr.expect("linear capture"),
            pixels: frame.pixels,
            mesh_particles: frame.counters[2],
        }
    }

    fn hdr_at(hdr: &[f32], x: u32, y: u32) -> [f32; 4] {
        let i = ((y * W + x) * 4) as usize;
        [hdr[i], hdr[i + 1], hdr[i + 2], hdr[i + 3]]
    }

    fn px_at(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    }

    /// `near` is the colour that must win at `at`: its primary channel beats the other.
    fn assert_primary(label: &str, rgba: [f32; 4], red_wins: bool) {
        let (win, lose, name) = if red_wins {
            (rgba[0], rgba[2], "red")
        } else {
            (rgba[2], rgba[0], "blue")
        };
        assert!(
            win > lose + 0.15 && win > 0.25,
            "{label}: {name} must cover the other (linear RGBA {rgba:?})"
        );
    }

    /// Near open lit quad shows the camera its back; the far open lit quad shows its front.
    /// The nearer back must cover the farther front (KIF-0400).
    #[test]
    fn kib_vfx_mesh_depth_open_lit_near_back_covers_far_front() {
        let shot = shoot(
            vec![("red", quad(true)), ("blue", quad(false))],
            vec![("near", AT), ("far", AT + Vec3::new(0.0, 0.0, 1.5))],
            vec![
                system("near", "red", "#ff0000", true),
                system("far", "blue", "#0000ff", true),
            ],
        );
        let centre = hdr_at(&shot.hdr, W / 2, H / 2);
        println!(
            "open lit centre linear {centre:?} display {:?} mesh {}",
            px_at(&shot.pixels, W / 2, H / 2),
            shot.mesh_particles
        );
        assert_eq!(shot.mesh_particles, 2, "both quads simulate");
        assert_primary("near red back over far blue front", centre, true);
    }

    /// The same pair with the depths swapped: the nearer blue back covers the farther red front.
    #[test]
    fn kib_vfx_mesh_depth_open_lit_reversed_near_back_covers_far_front() {
        let shot = shoot(
            vec![("red", quad(false)), ("blue", quad(true))],
            vec![("far", AT + Vec3::new(0.0, 0.0, 1.5)), ("near", AT)],
            vec![
                system("far", "red", "#ff0000", true),
                system("near", "blue", "#0000ff", true),
            ],
        );
        let centre = hdr_at(&shot.hdr, W / 2, H / 2);
        println!(
            "reversed centre linear {centre:?} display {:?} mesh {}",
            px_at(&shot.pixels, W / 2, H / 2),
            shot.mesh_particles
        );
        assert_eq!(shot.mesh_particles, 2, "both quads simulate");
        assert_primary("near blue back over far red front", centre, false);
    }

    /// Two opaque unlit quads share an origin and cross. The camera looks along +Z, so its
    /// right is −X and a quad's local −X edge lands on the right of the image. Red is closer
    /// on that edge; blue is closer on the other. Each side must show its nearer colour.
    #[test]
    fn kib_vfx_mesh_depth_opaque_intersection_nearer_fragment_wins() {
        let shot = shoot(
            vec![("red", tilted(-0.35, 0.35)), ("blue", tilted(0.35, -0.35))],
            vec![("reds", AT), ("blues", AT)],
            vec![
                system("reds", "red", "#ff0000", false),
                system("blues", "blue", "#0000ff", false),
            ],
        );
        let y = H / 2;
        let left = hdr_at(&shot.hdr, W / 2 - 12, y);
        let right = hdr_at(&shot.hdr, W / 2 + 12, y);
        println!(
            "intersection left {left:?} display {:?} right {right:?} display {:?} mesh {}",
            px_at(&shot.pixels, W / 2 - 12, y),
            px_at(&shot.pixels, W / 2 + 12, y),
            shot.mesh_particles
        );
        assert_eq!(shot.mesh_particles, 2, "both quads simulate");
        assert_primary("image left, blue closer", left, false);
        assert_primary("image right, red closer", right, true);
    }

    /// Two translucent lit particles of one mesh (alpha about 0.8), so the opaque depth
    /// target does not apply. They share a winding, so each shows the camera the same face.
    /// Back-to-front order must still put the nearer colour on top after the per-instance
    /// face split.
    #[test]
    fn kib_vfx_mesh_depth_same_mesh_translucent_near_back_covers_far_front() {
        let leaf = quad(true);
        let far_leaf = quad(false);
        let near = shoot(
            vec![("leaf", leaf)],
            vec![("near", AT), ("far", AT + Vec3::new(0.0, 0.0, 1.5))],
            vec![
                system("near", "leaf", "#ff0000cc", true),
                system("far", "leaf", "#0000ffcc", true),
            ],
        );
        let centre = hdr_at(&near.hdr, W / 2, H / 2);
        println!(
            "same mesh translucent centre linear {centre:?} display {:?} mesh {}",
            px_at(&near.pixels, W / 2, H / 2),
            near.mesh_particles
        );
        assert_eq!(near.mesh_particles, 2, "both particles simulate");
        assert_primary("translucent near red back over far blue front", centre, true);

        let reversed = shoot(
            vec![("leaf", far_leaf)],
            vec![("far", AT + Vec3::new(0.0, 0.0, 1.5)), ("near", AT)],
            vec![
                system("far", "leaf", "#ff0000cc", true),
                system("near", "leaf", "#0000ffcc", true),
            ],
        );
        let centre = hdr_at(&reversed.hdr, W / 2, H / 2);
        println!(
            "same mesh translucent reversed linear {centre:?} display {:?} mesh {}",
            px_at(&reversed.pixels, W / 2, H / 2),
            reversed.mesh_particles
        );
        assert_eq!(reversed.mesh_particles, 2, "both particles simulate");
        assert_primary("translucent near blue back over far red front", centre, false);
    }
}
