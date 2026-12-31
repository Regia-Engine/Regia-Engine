// SPDX-License-Identifier: MPL-2.0
//! FLIP regression for the studio groom reference on lavapipe.

#[path = "../examples/hair_strands_lab/studio.rs"]
mod studio;

#[test]
#[ignore = "requires the first approved hair_strand_studio.png reference"]
fn studio_fibers_match_the_approved_reference() -> studio::Result<()> {
    let path = regia_test_utils::golden::golden_path("hair_strand_studio");
    let scene = studio::lab()?;
    let device = regia_render::RenderDevice::shared_headless()?;
    let actual = regia_render::FrameRenderer::new().render_offscreen(&device, &scene.as_frame_scene())?;
    studio::compare(&path, &actual)
}
