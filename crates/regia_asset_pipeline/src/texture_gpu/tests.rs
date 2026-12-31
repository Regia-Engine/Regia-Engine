// SPDX-License-Identifier: MPL-2.0
//! Both backends on the same work, and the rules around them.

use super::*;

fn noise(width: u32, height: u32, seed: u32) -> Arc<SourceImage> {
    let mut state = seed | 1;
    let texels = (0..width * height * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 11) as u8
        })
        .collect();
    SourceImage::new(width, height, texels).expect("source")
}

fn gpu() -> TextureProcessor {
    let device = RenderDevice::shared_headless().expect("a GPU or software adapter");
    TextureProcessor::with_device(&device, TextureBackendChoice::Gpu)
}

fn effects(json: &str) -> Vec<TextureEffect> {
    serde_json::from_str(json).expect("effects")
}

#[test]
fn every_effect_gives_the_same_bytes_on_both_backends() {
    let (gpu, cpu) = (gpu(), TextureProcessor::cpu());
    let chains = [
        r#"[]"#,
        r#"[{"effect": "invert"}]"#,
        r#"[{"effect": "invert", "channels": "ga"}]"#,
        r#"[{"effect": "levels", "in_black": 0.25, "in_white": 0.26, "channels": "rgba"}]"#,
        r#"[{"effect": "levels", "out_black": 1.0, "out_white": 0.0}]"#,
        r#"[{"effect": "channels", "r": "luma", "g": "a", "b": 0.3, "a": "r"}]"#,
        r#"[{"effect": "box_blur", "radius": 1}]"#,
        r#"[{"effect": "box_blur", "radius": 32, "wrap": true}]"#,
        r#"[{"effect": "box_blur", "radius": 5}, {"effect": "invert"}, {"effect": "channels", "g": "luma"},
            {"effect": "levels", "in_white": 0.7}, {"effect": "box_blur", "radius": 2, "wrap": true}]"#,
    ];
    // An image narrower than the widest blur, a single texel, and one over several workgroups.
    for source in [noise(5, 90, 1), noise(1, 1, 2), noise(131, 47, 3)] {
        for chain in chains {
            for encoding in [TextureEncoding::Linear, TextureEncoding::Srgb] {
                let run = |processor: &TextureProcessor| {
                    let image = processor
                        .apply(&source, encoding, &effects(chain))
                        .expect("chain");
                    processor.read(&image, encoding).expect("read").rgba8
                };
                assert!(
                    run(&gpu) == run(&cpu),
                    "{}x{} {encoding:?} {chain}",
                    source.width,
                    source.height
                );
            }
        }
    }
}

#[test]
fn a_blur_is_the_average_of_its_square() {
    let (w, h) = (9i32, 7i32);
    let source = noise(w as u32, h as u32, 5);
    let texels = cpu::convert(&source, Conversion::Linear);
    for wrap in [false, true] {
        let blur = TextureEffect::BoxBlur(BoxBlur { radius: 2, wrap });
        let mut got = texels.clone();
        for pass in effects::passes(&[blur]).expect("passes") {
            got = cpu::run_pass(&got, w as u32, h as u32, &pass);
        }
        let edge = |v: i32, n: i32| if wrap { v.rem_euclid(n) } else { v.clamp(0, n - 1) };
        for y in 0..h {
            for x in 0..w {
                let mut sum = 0.0;
                for (dy, dx) in (-2..=2).flat_map(|dy| (-2..=2).map(move |dx| (dy, dx))) {
                    sum += f64::from(texels[(edge(y + dy, h) * w + edge(x + dx, w)) as usize][0]);
                }
                let got = f64::from(got[(y * w + x) as usize][0]);
                // Each of the two passes rounds by at most half a step.
                assert!((got - sum / 25.0).abs() <= 1.0, "wrap {wrap} ({x}, {y}): {got}");
            }
        }
    }
}

#[test]
fn every_byte_survives_both_encodings() {
    let bytes: Vec<u8> = (0..=255u8).flat_map(|v| [v, 255 - v, v, v]).collect();
    let source = SourceImage::new(16, 16, bytes).expect("source");
    for processor in [gpu(), TextureProcessor::cpu()] {
        for encoding in [TextureEncoding::Linear, TextureEncoding::Srgb] {
            let image = processor.apply(&source, encoding, &[]).expect("upload");
            assert!(
                processor.read(&image, encoding).expect("read").rgba8 == source.rgba8,
                "{encoding:?}"
            );
        }
    }
}

#[test]
fn effects_parse_from_json_and_check_their_parameters() {
    let parsed = effects(r#"[{"effect": "levels", "in_black": 0.2}, {"effect": "channels", "a": 1.0}]"#);
    let levels = Levels {
        in_black: 0.2,
        ..Levels::default()
    };
    let channels = Channels {
        a: ChannelPick::Constant(1.0),
        ..Channels::default()
    };
    assert_eq!(
        parsed,
        [TextureEffect::Levels(levels), TextureEffect::Channels(channels)]
    );
    let text = serde_json::to_string(&parsed).expect("json");
    assert_eq!(effects(&text), parsed, "{text}");

    for bad in [
        r#"{"effect": "sharpen"}"#,
        r#"{"effect": "invert", "channels": "rx"}"#,
        r#"{"effect": "invert", "channels": ""}"#,
        r#"{"effect": "invert", "channel": "r"}"#,
        r#"{"effect": "levels", "gamma": 2.0}"#,
        r#"{"effect": "box_blur"}"#,
    ] {
        assert!(serde_json::from_str::<TextureEffect>(bad).is_err(), "{bad}");
    }
    let processor = TextureProcessor::cpu();
    let source = noise(2, 2, 1);
    for bad in [
        r#"[{"effect": "levels", "in_black": 0.5, "in_white": 0.5}]"#,
        r#"[{"effect": "levels", "out_white": 1.5}]"#,
        r#"[{"effect": "channels", "r": -0.1}]"#,
        r#"[{"effect": "box_blur", "radius": 33}]"#,
    ] {
        let error = processor
            .apply(&source, TextureEncoding::Linear, &effects(bad))
            .err()
            .unwrap_or_else(|| panic!("{bad} ran"));
        assert_eq!(error.code(), codes::BAD_EFFECT, "{bad}");
    }
    let long = vec![
        TextureEffect::BoxBlur(BoxBlur {
            radius: 0,
            wrap: false
        });
        MAX_EFFECTS + 1
    ];
    assert!(processor.apply(&source, TextureEncoding::Linear, &long).is_err());
}

#[test]
fn packs_check_their_images() {
    let cpu = TextureProcessor::cpu();
    let image = |w, h| {
        cpu.apply(&noise(w, h, 1), TextureEncoding::Linear, &[])
            .expect("image")
    };
    let (a, b) = (image(4, 4), image(4, 5));
    let slots = |image, channel| {
        [PackSlot::Image {
            image,
            channel,
            invert: false,
        }; 4]
    };
    let run = |images: &[&WorkingImage], slots| cpu.pack(images, &slots, TextureEncoding::Linear);
    assert!(run(&[&a], slots(0, 3)).is_ok());
    for (images, slots) in [
        (&[][..], slots(0, 0)),
        (&[&a, &b][..], slots(0, 0)),
        (&[&a][..], slots(1, 0)),
        (&[&a][..], slots(0, 4)),
        (&[&a; 5][..], slots(0, 0)),
    ] {
        assert_eq!(run(images, slots).expect_err("bad pack").code(), codes::BAD_PACK);
    }
    let gpu = gpu();
    let held = gpu
        .apply(&noise(4, 4, 1), TextureEncoding::Linear, &[])
        .expect("image");
    let error = cpu
        .read(&held, TextureEncoding::Linear)
        .expect_err("another processor's image");
    assert_eq!(error.code(), codes::BAD_PACK);
    // An image a processor holds in memory packs with one it holds on the GPU.
    let mixed = gpu
        .pack(&[&held, &a], &slots(1, 2), TextureEncoding::Linear)
        .expect("mixed");
    assert_eq!(mixed.backend, TextureBackend::Cpu);
    assert!(SourceImage::new(0, 4, Vec::new()).is_err());
    assert!(SourceImage::new(2, 2, vec![0; 15]).is_err());
}

#[test]
fn work_over_the_device_limits_runs_on_the_cpu_unless_the_gpu_is_required() {
    let device = RenderDevice::shared_headless().expect("device");
    let limits = device.device.limits();
    let over = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size) / gpu::TEXEL_BYTES + 1;
    let error = gpu::Gpu::new(&device).groups(over).expect_err("over the limit");
    assert_eq!(error.code(), codes::LIMIT);

    let mut processor = gpu();
    assert_eq!(processor.declined(error.clone()), Err(error.clone()), "required");
    assert_eq!(processor.fallback(), None);
    processor.required = false;
    assert_eq!(processor.declined(error), Ok(()));
    assert!(processor.fallback().expect("a reason").contains(codes::LIMIT));
}

#[test]
fn a_software_adapter_is_used_only_when_asked_for() {
    let device = RenderDevice::shared_headless().expect("device");
    let software = device.adapter.get_info().device_type == wgpu::DeviceType::Cpu;
    let auto = TextureProcessor::with_device(&device, TextureBackendChoice::Auto);
    assert_eq!(auto.has_gpu(), !software);
    assert_eq!(auto.fallback().is_some(), software);
    assert!(TextureProcessor::with_device(&device, TextureBackendChoice::Gpu).has_gpu());
    assert!(!TextureProcessor::with_device(&device, TextureBackendChoice::Cpu).has_gpu());
}

#[test]
fn outputs_are_checked_before_any_work() {
    let root = regia_test_utils::unique_temp_dir("texture-gpu-outputs");
    std::fs::create_dir_all(&root).expect("root");
    let source = root.join("a.png");
    image::save_buffer(
        &source,
        &noise(4, 4, 1).rgba8,
        4,
        4,
        image::ExtendedColorType::Rgba8,
    )
    .expect("png");
    let output = |name: &str| EffectOutput {
        out: root.join(name),
        effects: Vec::new(),
        encoding: TextureEncoding::Linear,
    };
    let processor = TextureProcessor::cpu();
    let run =
        |outputs: &[EffectOutput]| export_effects(&source, TextureEncoding::Linear, outputs, &processor);
    for outputs in [
        vec![],
        vec![output("b.jpg")],
        vec![output("a.png")],
        vec![output("b.png"), output("./b.png")],
    ] {
        assert_eq!(
            run(&outputs).expect_err("bad outputs").code(),
            codes::BAD_OUTPUT,
            "{outputs:?}"
        );
    }
    let mut bad = output("c.png");
    bad.effects = effects(r#"[{"effect": "box_blur", "radius": 99}]"#);
    assert_eq!(
        run(&[output("b.png"), bad]).expect_err("bad effect").code(),
        codes::BAD_EFFECT
    );
    assert!(
        !root.join("b.png").exists(),
        "nothing is written when one output is wrong"
    );
    let missing = export_effects(
        &root.join("no.png"),
        TextureEncoding::Linear,
        &[output("b.png")],
        &processor,
    );
    assert_eq!(missing.expect_err("missing").code(), "texpack_missing_source");
    assert_eq!(run(&[output("b.png")]).expect("export").files.len(), 1);
}

/// Edges whose byte count does not fit in 64 bits are a wrong image, not an overflow.
#[test]
fn a_size_past_64_bits_is_a_bad_image() {
    for (width, height) in [(u32::MAX, u32::MAX), (1 << 31, 1 << 31)] {
        let error = SourceImage::new(width, height, Vec::new()).expect_err("too large");
        assert_eq!(error.code(), codes::BAD_IMAGE, "{width}x{height}");
    }
}

/// A write that fails for a later output leaves every output as it was: the earlier files keep
/// their bytes, a file that was not there is not there, and no temporary file is left.
#[test]
fn a_failed_write_leaves_the_earlier_outputs_as_they_were() {
    let root = regia_test_utils::TempDir::new("texture-export-atomic");
    let source = root.join("a.png");
    image::save_buffer(&source, &[9u8; 4 * 4 * 4], 4, 4, image::ExtendedColorType::Rgba8).expect("png");
    // The first cannot hold a file, the second is a folder.
    std::fs::create_dir(root.join("folder.png")).expect("folder");
    for bad in ["missing/c.png", "folder.png"] {
        std::fs::write(root.join("old.png"), b"previous").expect("old output");
        let outputs: Vec<EffectOutput> = ["old.png", "new.png", bad]
            .iter()
            .map(|name| EffectOutput {
                out: root.join(name),
                effects: Vec::new(),
                encoding: TextureEncoding::Linear,
            })
            .collect();
        let error = export_effects(
            &source,
            TextureEncoding::Linear,
            &outputs,
            &TextureProcessor::cpu(),
        )
        .expect_err("the last output cannot be written");
        assert_eq!(error.code(), codes::WRITE, "{bad}");
        assert_eq!(
            std::fs::read(root.join("old.png")).expect("old output"),
            b"previous",
            "{bad}"
        );
        let mut left: Vec<String> = std::fs::read_dir(&*root)
            .expect("folder")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["a.png", "folder.png", "old.png"], "{bad}");
    }
}
