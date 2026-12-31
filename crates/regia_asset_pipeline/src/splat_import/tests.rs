// SPDX-License-Identifier: MPL-2.0
//! Reader tests against files written by [`super::fixture`], which shares no code with the readers.
use super::fixture::{GltfFixture, gltf, splats, spz_gzip, spz_streams, spz_v4};
use super::*;
use regia_asset::gaussian_splats::GaussianSplat;
use serde_json::{Value, json};

/// Code and message of a refused import.
#[track_caller]
fn refused<T>(result: Result<T, impl Into<ImportError>>) -> (&'static str, String) {
    match result.map_err(Into::into) {
        Ok(_) => panic!("the file imported"),
        Err(e) => (e.code().unwrap_or_default(), e.to_string()),
    }
}

#[track_caller]
fn assert_refused<T>(result: Result<T, impl Into<ImportError>>, code: &str, part: &str) {
    let (found, message) = refused(result);
    assert_eq!(found, code, "{message}");
    assert!(message.contains(part), "`{part}` is not in `{message}`");
}

#[track_caller]
fn close(a: &[f32], b: &[f32], tolerance: f32, what: &str) {
    assert_eq!(a.len(), b.len(), "{what}");
    for (x, y) in a.iter().zip(b) {
        assert!((x - y).abs() <= tolerance, "{what}: {a:?} is not {b:?}");
    }
}

/// Rotations are equal up to sign: `q` and `-q` turn the same way.
#[track_caller]
fn close_rotation(a: [f32; 4], b: [f32; 4], tolerance: f32, what: &str) {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    close(&a, &b.map(|v| v * dot.signum()), tolerance, what);
}

/// Every value of `found` within the quantization step of `known`.
#[track_caller]
fn assert_quantized(found: &[GaussianSplat], known: &[GaussianSplat], degree: u32, rotation: f32) {
    assert_eq!(found.len(), known.len());
    for (i, (f, k)) in found.iter().zip(known).enumerate() {
        close(&f.position, &k.position, 0.51 / 4096.0, &format!("position {i}"));
        for (a, b) in f.scale.iter().zip(k.scale) {
            assert!((a / b).ln().abs() <= 0.51 / 16.0, "scale {i}: {a} is not {b}");
        }
        close_rotation(f.rotation, k.rotation, rotation, &format!("rotation {i}"));
        close(&[f.opacity], &[k.opacity], 0.51 / 255.0, &format!("opacity {i}"));
        close(&f.sh[0], &k.sh[0], 0.51 / 255.0 / 0.15, &format!("color {i}"));
        for (c, (a, b)) in f.sh.iter().zip(&k.sh).enumerate().skip(1) {
            // Half a bucket (4 or 8 steps), half a step of rounding, and one step clipped at the top.
            let steps = if c < 4 { 4.5 } else { 8.5 };
            close(a, b, steps / 128.0, &format!("coefficient {c} of {i}"));
        }
        let used = ((degree + 1) * (degree + 1)) as usize;
        assert!(
            f.sh[used..].iter().flatten().all(|v| *v == 0.0),
            "unused bands of {i}"
        );
    }
}

fn record(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = kind.to_le_bytes().to_vec();
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(payload);
    out
}

const AXES_RECORD: u32 = 0xADBE_0003;

// --- SPZ ------------------------------------------------------------------------------------------

#[test]
fn every_spz_version_and_degree_decodes_within_its_step() {
    for degree in 0..=3 {
        let known = splats(degree);
        for version in 2..=4 {
            let streams = spz_streams(&known, degree, version);
            let file = if version == 4 {
                spz_v4(&streams, 7, degree as u8, 0, &[])
            } else {
                spz_gzip(&streams, 7, degree as u8, version, 0, &[])
            };
            let found =
                import_spz(&file).unwrap_or_else(|e| panic!("version {version} degree {degree}: {e}"));
            assert_eq!(found.asset.degree(), degree);
            assert_eq!(found.info.version, Some(version));
            assert_eq!(found.info.warnings, Vec::<String>::new());
            assert!(!found.info.antialiased);
            // Eight bits a component cost more near W = 0, where W comes from a difference of squares.
            let rotation = if version == 2 { 0.01 } else { 0.003 };
            assert_quantized(found.asset.splats(), &known, degree, rotation);
        }
    }
}

/// Version 1 stores positions as binary16.
#[test]
fn version_one_reads_half_float_positions() {
    let mut streams = spz_streams(&splats(0)[..1], 0, 2);
    // 1.0, -2.5 and 2^-24, the smallest subnormal.
    streams[0] = [0x3C00_u16, 0xC100, 0x0001]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let found = import_spz(&spz_gzip(&streams, 1, 0, 1, 0, &[])).expect("version 1");
    assert_eq!(found.info.version, Some(1));
    assert_eq!(found.asset.splats()[0].position, [1.0, -2.5, 2.0_f32.powi(-24)]);

    streams[0][0..2].copy_from_slice(&0x7C00_u16.to_le_bytes());
    assert_refused(
        import_spz(&spz_gzip(&streams, 1, 0, 1, 0, &[])),
        "splat_spz_invalid",
        "",
    );
}

/// Bytes with known values: the arithmetic, not only agreement with the fixture's encoder.
#[test]
fn spz_quantities_have_their_documented_values() {
    let streams = vec![
        vec![0x00, 0x10, 0x00, 0x00, 0xF0, 0xFF, 0x01, 0x00, 0x00],
        vec![51],
        vec![255, 0, 127],
        vec![160, 176, 144],
        // Largest component W; Z is +511/511 of 1/sqrt 2, X and Y are zero.
        ((3_u32 << 30) | 511).to_le_bytes().to_vec(),
        [128, 255, 0].repeat(3),
    ];
    let found = import_spz(&spz_v4(&streams, 1, 1, 1, &[])).expect("imports");
    assert!(found.info.antialiased);
    let splat = &found.asset.splats()[0];
    assert_eq!(splat.position, [1.0, -1.0, 1.0 / 4096.0]);
    close(&[splat.opacity], &[0.2], 1.0e-6, "opacity");
    close(
        &splat.sh[0],
        &[0.5 / 0.15, -0.5 / 0.15, -0.5 / 255.0 / 0.15],
        1.0e-5,
        "color",
    );
    close(
        &splat.scale,
        &[1.0, 1.0_f32.exp(), (-1.0_f32).exp()],
        1.0e-5,
        "scale",
    );
    let half = std::f32::consts::FRAC_1_SQRT_2;
    close(&splat.rotation, &[0.0, 0.0, half, half], 1.0e-6, "rotation");
    assert_eq!(splat.sh[1..4], [[0.0, 127.0 / 128.0, -1.0]; 3]);
}

/// Every named axis order lands the stored axes on the engine's: X right, Y up, Z back.
#[test]
fn the_coordinate_record_turns_every_axis_order() {
    let known = splats(3);
    let streams = spz_streams(&known, 3, 4);
    let plain = import_spz(&spz_v4(&streams, 7, 3, 0, &[]))
        .expect("imports")
        .asset;
    for system in 1..=16_u32 {
        let index = system - 1;
        let sign = |bit: u32| if index & bit == 0 { -1.0_f32 } else { 1.0 };
        let turn = |[x, y, z]: [f32; 3]| {
            if index < 8 {
                [x * sign(1), y * sign(2), -z * sign(4)]
            } else {
                [x * sign(1), z * sign(2), y * sign(4)]
            }
        };
        for (version, file) in [
            (
                4,
                spz_v4(&streams, 7, 3, 2, &record(AXES_RECORD, &system.to_le_bytes())),
            ),
            (
                3,
                spz_gzip(&streams, 7, 3, 3, 2, &record(AXES_RECORD, &system.to_le_bytes())),
            ),
        ] {
            let found = import_spz(&file).unwrap_or_else(|e| panic!("{system} in {version}: {e}"));
            assert_eq!(found.info.warnings, Vec::<String>::new());
            for (f, p) in found.asset.splats().iter().zip(plain.splats()) {
                close(
                    &f.position,
                    &turn(p.position),
                    1.0e-5,
                    &format!("system {system}"),
                );
                assert_eq!(f.opacity, p.opacity);
                close(&f.sh[0], &p.sh[0], 1.0e-6, "the base color has no direction");
            }
        }
    }
    // Right, up, back is the default, and so is an unspecified system.
    for system in [0_u32, 4] {
        let file = spz_v4(&streams, 7, 3, 2, &record(AXES_RECORD, &system.to_le_bytes()));
        assert_eq!(
            import_spz(&file).expect("imports").asset.splats(),
            plain.splats(),
            "{system}"
        );
    }
    let file = spz_v4(&streams, 7, 3, 2, &record(AXES_RECORD, &17_u32.to_le_bytes()));
    assert_refused(import_spz(&file), "splat_spz_invalid", "coordinate system 17");
}

#[test]
fn unknown_extension_records_are_skipped_with_a_warning() {
    let streams = spz_streams(&splats(0), 0, 4);
    let mut records = record(0x1234_5678, &[1, 2, 3]);
    records.extend(record(AXES_RECORD, &1_u32.to_le_bytes()));
    let found = import_spz(&spz_v4(&streams, 7, 0, 2, &records)).expect("imports");
    assert_eq!(found.info.warnings.len(), 1);
    assert!(
        found.info.warnings[0].contains("0x12345678"),
        "{:?}",
        found.info.warnings
    );
    // The coordinate record after it still applies: stored X points left.
    assert_eq!(found.asset.splats()[0].position[0], 3.0);

    let cut = &records[..records.len() - 1];
    assert_refused(
        import_spz(&spz_v4(&streams, 7, 0, 2, cut)),
        "splat_spz_invalid",
        "truncated",
    );
    // Without the flag the bytes are not records.
    let found = import_spz(&spz_gzip(&spz_streams(&splats(0), 0, 3), 7, 0, 3, 0, &records)).expect("imports");
    assert!(
        found.info.warnings[0].contains("are ignored"),
        "{:?}",
        found.info.warnings
    );
}

/// Real frames: compressed blocks with a checksum, and skippable frames after the last stream only.
#[test]
fn compressed_checked_and_skippable_zstandard_frames_read() {
    let compress =
        |data: &[u8]| ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest);
    let known: Vec<GaussianSplat> = splats(2).into_iter().cycle().take(700).collect();
    let streams = spz_streams(&known, 2, 4);
    let build = |frames: &[Vec<u8>]| {
        let mut file = spz_v4(&streams, 700, 2, 0, &[]);
        file.truncate(32);
        for (frame, stream) in frames.iter().zip(&streams) {
            file.extend((frame.len() as u64).to_le_bytes());
            file.extend((stream.len() as u64).to_le_bytes());
        }
        file.extend(frames.iter().flatten());
        file
    };
    let frames: Vec<Vec<u8>> = streams.iter().map(|s| compress(s)).collect();
    let size = |parts: &[Vec<u8>]| parts.iter().map(Vec::len).sum::<usize>();
    assert!(
        size(&frames) < size(&streams),
        "the frames hold compressed blocks"
    );
    let found = import_spz(&build(&frames)).expect("compressed frames");
    assert_quantized(found.asset.splats(), &known, 2, 0.003);

    // The encoder ends each frame with the content checksum.
    let mut wrong = frames.clone();
    let end = wrong[1].len() - 1;
    wrong[1][end] ^= 1;
    assert_refused(
        import_spz(&build(&wrong)),
        "splat_spz_invalid",
        "opacities: the Zstandard checksum",
    );

    let skippable = [&0x184D_2A53_u32.to_le_bytes()[..], &3_u32.to_le_bytes(), &[9; 3]].concat();
    let mut last = frames.clone();
    last[5].extend(&skippable);
    import_spz(&build(&last)).expect("a skippable frame after the last stream");
    let mut first = frames;
    first[0].extend(&skippable);
    assert_refused(
        import_spz(&build(&first)),
        "splat_spz_invalid",
        "positions: data follows",
    );
}

#[test]
fn spz_headers_outside_the_format_are_refused() {
    let known = splats(1);
    let file = spz_v4(&spz_streams(&known, 1, 4), 7, 1, 0, &[]);
    let with = |at: usize, bytes: &[u8]| {
        let mut file = file.clone();
        file[at..at + bytes.len()].copy_from_slice(bytes);
        import_spz(&file)
    };
    assert_refused(with(0, b"XGSP"), "splat_spz_invalid", "NGSP");
    for version in [0_u32, 3, 5] {
        assert_refused(
            with(4, &version.to_le_bytes()),
            "splat_spz_unsupported",
            "version",
        );
    }
    assert_refused(with(8, &0_u32.to_le_bytes()), "splat_spz_invalid", "no splats");
    assert_refused(with(8, &8_u32.to_le_bytes()), "splat_spz_invalid", "expected");
    assert_refused(with(8, &1_000_001_u32.to_le_bytes()), "splat_limit", "1000001");
    assert_refused(with(8, &u32::MAX.to_le_bytes()), "splat_limit", "");
    assert_refused(with(12, &[4]), "splat_spz_unsupported", "degree 4");
    assert_refused(with(13, &[31]), "splat_spz_invalid", "fractional");
    assert_refused(with(15, &[5]), "splat_spz_invalid", "streams");
    for toc in [0_u32, 31, u32::MAX] {
        assert_refused(
            with(16, &toc.to_le_bytes()),
            "splat_spz_invalid",
            "table of contents",
        );
    }
    assert_refused(
        with(32, &u64::MAX.to_le_bytes()),
        "splat_spz_invalid",
        "positions",
    );
    assert_refused(
        with(40, &u64::MAX.to_le_bytes()),
        "splat_spz_invalid",
        "positions",
    );
    let mut longer = file.clone();
    longer.push(0);
    assert_refused(import_spz(&longer), "splat_spz_invalid", "follow the last stream");

    let gzip = |version: u32| spz_gzip(&spz_streams(&known, 1, 3), 7, 1, version, 0, &[]);
    for version in [0, 5] {
        assert_refused(import_spz(&gzip(version)), "splat_spz_unsupported", "version");
    }
}

/// Every proper prefix is an error, in both containers.
#[test]
fn a_cut_spz_file_is_an_error_at_every_length() {
    let known = splats(1);
    let axes = record(AXES_RECORD, &4_u32.to_le_bytes());
    for file in [
        spz_v4(&spz_streams(&known, 1, 4), 7, 1, 2, &axes),
        spz_gzip(&spz_streams(&known, 1, 3), 7, 1, 3, 2, &axes),
        spz_gzip(&spz_streams(&known, 1, 2), 7, 1, 2, 0, &[]),
    ] {
        import_spz(&file).expect("the whole file imports");
        for length in 0..file.len() {
            assert!(
                import_spz(&file[..length]).is_err(),
                "{length} of {} bytes",
                file.len()
            );
        }
    }
}

/// The arrays grow as data arrives: a tiny file cannot ask for the memory of a million splats.
#[test]
fn a_header_with_a_million_splats_and_no_data_is_an_error() {
    let file = spz_gzip(&[vec![0; 64]], 1_000_000, 3, 3, 0, &[]);
    assert_refused(import_spz(&file), "splat_spz_invalid", "positions");
}

#[test]
fn spz_takes_no_settings() {
    let file = spz_v4(&spz_streams(&splats(0), 0, 4), 7, 0, 0, &[]);
    for settings in [None, Some(""), Some(" () ")] {
        import_splat_bytes(&file, "spz", None, settings).expect("imports");
    }
    assert_refused(
        import_splat_bytes(&file, "spz", None, Some("(scale: 2.0)")),
        "splat_settings",
        "SPZ",
    );
    assert_refused(
        import_splat_bytes(&file, "splat", None, None),
        "splat_io",
        ".splat",
    );
}

// --- glTF -----------------------------------------------------------------------------------------

fn import(file: &GltfFixture) -> Result<SplatImport, ImportError> {
    import_gaussian_gltf(&file.glb(), None, None)
}

fn attribute(name: &str) -> String {
    format!("KHR_gaussian_splatting:{name}")
}

/// The scene with `change` made to its splat primitive.
fn with_primitive(degree: u32, change: impl FnOnce(&mut Value)) -> GltfFixture {
    let mut file = gltf(&splats(degree), degree);
    change(&mut file.json["meshes"][0]["primitives"][0]);
    file
}

#[test]
fn an_unmoved_gltf_capture_keeps_its_values() {
    for degree in 0..=3 {
        let known = splats(degree);
        let found = import(&gltf(&known, degree)).expect("imports");
        assert_eq!(found.asset.degree(), degree);
        assert_eq!(found.info.color_space.as_deref(), Some("srgb_rec709_display"));
        assert_eq!(found.info.warnings, Vec::<String>::new());
        for (f, k) in found.asset.splats().iter().zip(&known) {
            assert_eq!((f.position, f.scale, f.opacity), (k.position, k.scale, k.opacity));
            assert_eq!(f.sh, k.sh);
            close(&f.rotation, &k.rotation, 1.0e-6, "rotation");
        }
    }
}

/// The integer forms the extension allows: normalized rotations and opacities, scales either way.
#[test]
fn quantized_attributes_decode() {
    let mut file = gltf(&splats(0), 0);
    let quarter = [0_i8, 0, 90, 90].map(|v| v as u8).repeat(7);
    let rotation = file.accessor(5120, "VEC4", true, 7, &quarter);
    // Three bytes a row, padded to four.
    let scale = file.accessor(5121, "VEC3", false, 7, &[1, 2, 3].repeat(7));
    let opacity: Vec<u8> = 13_107_u16.to_le_bytes().repeat(7);
    let opacity = file.accessor(5123, "SCALAR", true, 7, &opacity);
    let attributes = &mut file.json["meshes"][0]["primitives"][0]["attributes"];
    attributes[attribute("ROTATION")] = json!(rotation);
    attributes[attribute("SCALE")] = json!(scale);
    attributes[attribute("OPACITY")] = json!(opacity);
    let found = import(&file).expect("imports");
    let half = std::f32::consts::FRAC_1_SQRT_2;
    for splat in found.asset.splats() {
        close(&splat.rotation, &[0.0, 0.0, half, half], 1.0e-6, "rotation");
        assert_eq!(splat.scale, [1.0, 2.0, 3.0]);
        close(&[splat.opacity], &[0.2], 1.0e-6, "opacity");
    }
}

#[test]
fn attributes_of_another_type_or_length_are_refused() {
    let set = |name: &str, build: &dyn Fn(&mut GltfFixture) -> usize| {
        let mut file = gltf(&splats(1), 1);
        let index = build(&mut file);
        file.json["meshes"][0]["primitives"][0]["attributes"][name] = json!(index);
        import(&file)
    };
    let bytes = |n: usize| vec![1_u8; n];
    for (name, component, kind, normalized, size) in [
        ("ROTATION", 5120, "VEC4", false, 28),
        ("ROTATION", 5126, "VEC3", false, 84),
        ("SCALE", 5120, "VEC3", true, 21),
        ("OPACITY", 5121, "SCALAR", false, 7),
        ("SH_DEGREE_0_COEF_0", 5121, "VEC3", true, 21),
        ("SH_DEGREE_1_COEF_2", 5126, "VEC4", false, 112),
    ] {
        assert_refused(
            set(&attribute(name), &|file| {
                file.accessor(component, kind, normalized, 7, &bytes(size))
            }),
            "splat_gltf_invalid",
            "accessor type",
        );
    }
    assert_refused(
        set(&attribute("OPACITY"), &|file| file.floats("SCALAR", 6, &[0.5; 6])),
        "splat_gltf_invalid",
        "6 elements, POSITION has 7",
    );
    for (name, kind, values, part) in [
        ("OPACITY", "SCALAR", vec![1.5; 7], "splat 0 is outside 0 to 1"),
        ("OPACITY", "SCALAR", vec![f32::NAN; 7], "outside 0 to 1"),
        ("SCALE", "VEC3", vec![-1.0; 21], "negative or not finite"),
        ("ROTATION", "VEC4", vec![0.0; 28], "not a rotation"),
    ] {
        assert_refused(
            set(&attribute(name), &|file| file.floats(kind, 7, &values)),
            "splat_gltf_invalid",
            part,
        );
    }
    assert_refused(
        set(&attribute("SCALE"), &|_| 999),
        "splat_gltf_invalid",
        "accessor 999 does not exist",
    );
}

/// A flat splat is legal in glTF; the asset stores the thinnest one it can.
#[test]
fn a_zero_scale_becomes_the_smallest_extent() {
    let mut file = gltf(&splats(0), 0);
    let scale = file.floats("VEC3", 7, &[0.5, 0.0, 0.5].repeat(7));
    file.json["meshes"][0]["primitives"][0]["attributes"][attribute("SCALE")] = json!(scale);
    let found = import(&file).expect("imports");
    assert_eq!(found.asset.splats()[0].scale, [0.5, 1.0e-7, 0.5]);
}

#[test]
fn malformed_extension_objects_are_refused() {
    let extension = |value: Value| {
        import(&with_primitive(0, |p| {
            p["extensions"]["KHR_gaussian_splatting"] = value
        }))
    };
    let invalid = "splat_gltf_invalid";
    let unsupported = "splat_gltf_unsupported";
    assert_refused(extension(json!(3)), invalid, "not an object");
    assert_refused(
        extension(json!({"colorSpace": "srgb_rec709_display"})),
        invalid,
        "`kernel` is missing",
    );
    assert_refused(
        extension(json!({"kernel": "ellipse"})),
        invalid,
        "`colorSpace` is missing",
    );
    assert_refused(
        extension(json!({"kernel": 1, "colorSpace": "srgb_rec709_display"})),
        invalid,
        "`kernel` is not a string",
    );
    assert_refused(
        extension(json!({"kernel": "cone", "colorSpace": "srgb_rec709_display"})),
        unsupported,
        "kernel `cone`",
    );
    assert_refused(
        extension(json!({"kernel": "ellipse", "colorSpace": "aces"})),
        unsupported,
        "color space `aces`",
    );
    for mode in [Value::Null, json!(4), json!(-1), json!("POINTS")] {
        let file = with_primitive(0, |p| p["mode"] = mode);
        assert_refused(import(&file), invalid, "not POINTS");
    }
    let remove = |degree: u32, name: &str| {
        import(&with_primitive(degree, |p| {
            if let Some(attributes) = p["attributes"].as_object_mut() {
                attributes.remove(name);
            }
        }))
    };
    for name in ["ROTATION", "SCALE", "OPACITY", "SH_DEGREE_0_COEF_0"].map(attribute) {
        assert_refused(remove(0, &name), invalid, &name);
    }
    assert_refused(remove(0, "POSITION"), invalid, "POSITION");
    assert_refused(remove(2, &attribute("SH_DEGREE_2_COEF_3")), invalid, "degree 2");
    assert_refused(remove(2, &attribute("SH_DEGREE_1_COEF_0")), invalid, "degree 1");
    let degree_four = with_primitive(0, |p| p["attributes"][attribute("SH_DEGREE_4_COEF_0")] = json!(0));
    assert_refused(import(&degree_four), invalid, "SH_DEGREE_4_COEF_0");
    let index = with_primitive(0, |p| p["attributes"]["POSITION"] = json!(-1));
    assert_refused(import(&index), invalid, "not an accessor index");
}

#[test]
fn choices_the_renderer_does_not_have_are_warnings() {
    let file = with_primitive(0, |p| {
        let extension = &mut p["extensions"]["KHR_gaussian_splatting"];
        extension["projection"] = json!("orthographic");
        extension["sortingMethod"] = json!("zDepth");
        extension["extensions"] = json!({"EXT_other": {}});
        p["attributes"][attribute("LABEL")] = json!(0);
    });
    let warnings = import(&file).expect("imports").info.warnings.join("\n");
    for part in ["orthographic", "zDepth", "EXT_other", "LABEL"] {
        assert!(warnings.contains(part), "{part}: {warnings}");
    }
    // A nested extension that replaces the attributes is the reason nothing can be read.
    let packed = with_primitive(0, |p| {
        p["extensions"]["KHR_gaussian_splatting"]["extensions"] = json!({"EXT_packed": {}});
        p["attributes"] = json!({"POSITION": p["attributes"]["POSITION"]});
    });
    assert_refused(import(&packed), "splat_gltf_unsupported", "EXT_packed");
}

#[test]
fn a_file_mixing_splats_and_meshes_is_refused() {
    let mut file = gltf(&splats(0), 0);
    let mesh = json!({"primitives": [{"attributes": {"POSITION": 0}}]});
    if let Some(meshes) = file.json["meshes"].as_array_mut() {
        meshes.push(mesh);
    }
    assert_refused(import(&file), "splat_gltf_unsupported", "mesh 1 primitive 0");

    let mut spaces = gltf(&splats(0), 0);
    let mut second = spaces.json["meshes"][0]["primitives"][0].clone();
    second["extensions"]["KHR_gaussian_splatting"]["colorSpace"] = json!("lin_rec709_display");
    if let Some(primitives) = spaces.json["meshes"][0]["primitives"].as_array_mut() {
        primitives.push(second);
    }
    assert_refused(import(&spaces), "splat_gltf_unsupported", "one color space");
}

/// Two nodes place the same primitive: the capture holds both copies, each in its own place.
#[test]
fn nodes_move_and_repeat_a_primitive() {
    let known = splats(1);
    let mut file = gltf(&known, 1);
    file.json["scenes"][0]["nodes"] = json!([0]);
    file.json["nodes"] = json!([
        {"mesh": 0, "children": [1], "translation": [10.0, 0.0, 0.0]},
        {"mesh": 0, "translation": [0.0, 5.0, 0.0], "scale": [2.0, 2.0, 2.0]},
        {"mesh": 0, "translation": [99.0, 0.0, 0.0]},
    ]);
    let found = import(&file).expect("imports").asset.splats().to_vec();
    assert_eq!(found.len(), 14, "a node outside the scene places nothing");
    for (i, k) in known.iter().enumerate() {
        let [x, y, z] = k.position;
        close(&found[i].position, &[x + 10.0, y, z], 1.0e-5, "the parent");
        close(
            &found[7 + i].position,
            &[2.0 * x + 10.0, 2.0 * y + 5.0, 2.0 * z],
            1.0e-5,
            "the child",
        );
        close(
            &found[7 + i].scale,
            &k.scale.map(|v| 2.0 * v),
            1.0e-6,
            "its extent",
        );
        assert_eq!(found[7 + i].sh, k.sh, "a scale does not turn the color");
    }

    file.json["scenes"][0]["nodes"] = json!([]);
    assert_refused(import(&file), "splat_gltf_invalid", "no node");
    for (node, part) in [
        (json!({"mesh": 0, "scale": [1.0, -1.0, 1.0]}), "mirrors"),
        (json!({"mesh": 0, "scale": [1.0, 0.0, 1.0]}), "zero"),
    ] {
        let mut file = gltf(&known, 1);
        file.json["nodes"] = json!([node]);
        assert_refused(import(&file), "splat_gltf_unsupported", part);
    }
}

/// The `.meta` scale and an explicit half turn apply; without `forward` the axes stay.
#[test]
fn gltf_settings_scale_and_turn_the_capture() {
    let known = splats(1);
    let file = gltf(&known, 1).glb();
    let import = |settings| {
        import_splat_bytes(&file, "glb", None, Some(settings))
            .expect("imports")
            .asset
            .splats()
            .to_vec()
    };
    let scaled = import("(scale: 0.5)");
    let turned = import("(forward: Convert)");
    for (i, k) in known.iter().enumerate() {
        let [x, y, z] = k.position;
        close(
            &scaled[i].position,
            &[0.5 * x, 0.5 * y, 0.5 * z],
            1.0e-6,
            "scaled",
        );
        close(&turned[i].position, &[-x, y, -z], 1.0e-6, "turned");
        // Degree 1 follows the axes: Y keeps its coefficient, Z and X change sign.
        close(&turned[i].sh[1], &k.sh[1], 1.0e-5, "Y");
        close(&turned[i].sh[2], &k.sh[2].map(|v| -v), 1.0e-5, "Z");
        close(&turned[i].sh[3], &k.sh[3].map(|v| -v), 1.0e-5, "X");
    }
}

#[test]
fn only_a_file_with_splats_or_a_requirement_is_a_capture() {
    let file = gltf(&splats(0), 0);
    assert!(is_gaussian_gltf(&file.glb()));
    assert!(is_gaussian_gltf(file.json.to_string().as_bytes()));

    let mut required = file.clone();
    required.json["meshes"] = json!([]);
    assert!(is_gaussian_gltf(&required.glb()));
    assert_refused(import(&required), "splat_gltf_invalid", "no splat primitive");

    let mut used = required;
    used.json["extensionsRequired"] = json!([]);
    assert!(!is_gaussian_gltf(&used.glb()));
    assert!(!is_gaussian_gltf(b""));
    assert!(!is_gaussian_gltf(b"glTF KHR_gaussian_splatting"));
}

/// Every proper prefix is an error; the last few cuts only lose padding of the binary chunk.
#[test]
fn a_cut_gltf_file_is_an_error_at_every_length() {
    let file = gltf(&splats(0), 0).glb();
    import_gaussian_gltf(&file, None, None).expect("the whole file imports");
    for length in 0..file.len() {
        assert!(
            import_gaussian_gltf(&file[..length], None, None).is_err(),
            "{length} of {} bytes",
            file.len()
        );
    }
}
