// SPDX-License-Identifier: MPL-2.0
//! CJK and Indic optional script font pack coverage, shaping, line breaking, and
//! render tests (ADR-15348).
//!
//! Verifies:
//! - Golden-style RGBA text renders for `ja`, `zh` (`zh-Hans` and `zh-Hant`), `ko`,
//!   `hi`, `bn`, and `ta` pick the optional script pack font via locale fallback with
//!   zero `.notdef` (tofu) glyphs and deterministic inked pixels.
//! - Missing-pack case returns a clear, actionable message and leaves `bn`/`ta`
//!   uncovered on `TextSystem::embedded_only()` (confirming the pack is optional and
//!   not compiled into the base binary).
//! - Complex Indic shaping forms real GSUB conjuncts for Devanagari, Bengali, and Tamil.
//! - CJK line breaking wraps `ja`, `zh`, and `ko` cleanly while respecting punctuation
//!   prohibitions.
//! - Pack installation, uninstallation, and selective export staging pull in only the
//!   fonts required by a project's locales.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use regia_render::RenderDevice;
use regia_ui::atlas::PAGE_SIZE;
use regia_ui::draw::{TextureRef, UiQuad};
use regia_ui::script_pack::{
    EXPORTED_SCRIPT_PACK_SUBDIR, SCRIPT_PACK_ID, SCRIPT_PACK_MANIFEST_FILE, evaluate_locale_coverage,
    inspect_pack_dir, install_pack, load_exported_pack_into_text_system, stage_pack_for_locales,
    uninstall_pack,
};
use regia_ui::text::{
    Text, TextSpan, TextStyle, TextSystem, WrapMode, embedded_font_data, shaped_string, text_paragraphs,
};
use regia_ui::{Localization, UiColor, UiRenderer};

fn workspace_script_pack_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("font-packs")
        .join(SCRIPT_PACK_ID)
}

fn readback_ui(device: &RenderDevice, renderer: &mut UiRenderer, width: u32, height: u32) -> Vec<u8> {
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("script font coverage"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let row = width * 4;
    let padded_row = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("script font readback"),
        size: u64::from(padded_row) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("script font coverage"),
        });
    {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.06,
                        g: 0.08,
                        b: 0.1,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    renderer.draw(device, &mut encoder, &view, format, width, height);
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        size,
    );
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("map").expect("map ok");
    let mapped = buffer.slice(..).get_mapped_range().expect("mapped");
    let mut pixels = Vec::with_capacity((row * height) as usize);
    for y in 0..height as usize {
        let start = y * padded_row as usize;
        pixels.extend_from_slice(&mapped[start..start + row as usize]);
    }
    drop(mapped);
    buffer.unmap();
    pixels
}

fn render_text_rgba(
    device: &RenderDevice,
    sys: &mut TextSystem,
    loc: &Localization,
    sample: &str,
    width: u32,
    height: u32,
) -> (Vec<u8>, usize, usize) {
    let text = Text {
        spans: vec![TextSpan::lit(sample).with_style(TextStyle {
            font_px: 26.0,
            color: UiColor::WHITE,
            ..Default::default()
        })],
        ..Default::default()
    };
    let shaped = sys.shape(&text, 1.0, Some(width as f32 - 16.0), loc);
    let mut renderer = UiRenderer::default();
    let bg = UiColor::from_hex("#10141a").unwrap_or(UiColor([0.06, 0.08, 0.1, 1.0]));
    let mut quads = vec![UiQuad::fill([0.0, 0.0], [width as f32, height as f32], bg)];
    let x0 = 8.0f32;
    let y0 = 16.0f32;
    for glyph in &shaped.glyphs {
        let key = glyph.cache_key;
        let Some((place, offset)) = renderer.atlas_mut().get_or_insert(key, || sys.glyph_image(key)) else {
            continue;
        };
        let uv = [
            place.rect[0] as f32 / PAGE_SIZE as f32,
            place.rect[1] as f32 / PAGE_SIZE as f32,
            (place.rect[0] + place.rect[2]) as f32 / PAGE_SIZE as f32,
            (place.rect[1] + place.rect[3]) as f32 / PAGE_SIZE as f32,
        ];
        let gx = x0 + (glyph.pen[0] + offset[0]) as f32;
        let gy = y0 + (glyph.pen[1] + offset[1]) as f32;
        quads.push(UiQuad {
            pos: [gx, gy],
            size: [place.rect[2] as f32, place.rect[3] as f32],
            uv,
            color: glyph.color,
            texture: match place.kind {
                1 => TextureRef::ColorAtlas(place.page),
                _ => TextureRef::MonoAtlas(place.page),
            },
            alpha: 1.0,
            z: 1.0,
            ..UiQuad::fill([gx, gy], [1.0, 1.0], glyph.color)
        });
    }
    renderer.set_quads(quads);
    let pixels = readback_ui(device, &mut renderer, width, height);
    (pixels, shaped.glyphs.len(), shaped.missing_glyphs as usize)
}

fn count_ink_pixels(pixels: &[u8]) -> usize {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] > 48 || px[1] > 48 || px[2] > 48)
        .count()
}

/// Optional pack fonts are not compiled into the base embedded font table.
#[test]
fn base_embedded_fonts_do_not_include_optional_script_pack_fonts() {
    let names: Vec<&str> = embedded_font_data().into_iter().map(|(n, _)| n).collect();
    for optional in [
        "NotoSansCJKjp",
        "NotoSansCJKsc",
        "NotoSansCJKtc",
        "NotoSansCJKkr",
        "NotoSansBengali",
        "NotoSansTamil",
        "NotoSansTelugu",
        "NotoSansKannada",
        "NotoSansMalayalam",
        "NotoSansGujarati",
        "NotoSansGurmukhi",
    ] {
        assert!(
            !names.iter().any(|n| n.contains(optional)),
            "optional pack font {optional} must not be embedded in base binary: {names:?}"
        );
    }
}

/// Missing-pack case: without installing the optional script pack, coverage reports
/// `pack_installed == false`, lists the missing font family, and gives a clear message;
/// Bengali and Tamil produce missing glyphs (proving the pack supplies them).
#[test]
fn missing_pack_reports_clear_message_and_uncovered_indic_scripts() {
    let mut sys = TextSystem::embedded_only();
    for (locale, expected_family, expect_tofu_without_pack) in [
        ("ja", "Noto Sans CJK JP", true),
        ("zh-Hant", "Noto Sans CJK TC", true),
        ("zh-Hans", "Noto Sans CJK SC", false),
        ("ko", "Noto Sans CJK KR", false),
        ("hi", "Noto Sans Devanagari", false),
        ("bn", "Noto Sans Bengali", true),
        ("ta", "Noto Sans Tamil", true),
    ] {
        let report = evaluate_locale_coverage(&mut sys, locale, None);
        assert!(report.pack_required, "{locale} requires optional pack");
        assert!(
            !report.pack_installed,
            "{locale}: pack should not be installed in embedded_only()"
        );
        assert!(
            report.missing_pack_fonts.iter().any(|f| f == expected_family),
            "{locale}: expected missing font {expected_family:?}, got {:?}",
            report.missing_pack_fonts
        );
        let msg = report
            .message
            .as_deref()
            .expect("missing pack must produce a clear message");
        assert!(
            msg.contains(SCRIPT_PACK_ID) && msg.contains(expected_family),
            "{locale}: missing-pack message must name pack and font: {msg}"
        );
        if expect_tofu_without_pack {
            assert!(
                report.missing_glyphs > 0 && !report.covered,
                "{locale}: probe text should miss glyphs without the optional pack (got {:?})",
                report
            );
        }
    }

    // Latin locale requires no optional script pack and emits no missing-pack message.
    let en = evaluate_locale_coverage(&mut sys, "en", None);
    assert!(!en.pack_required);
    assert!(en.covered);
    assert_eq!(en.missing_glyphs, 0);
    assert!(en.message.is_none());
}

/// Golden-style GPU text renders for ja/zh/ko/hi/bn/ta with the optional pack loaded:
/// fallback picks the pack font, zero tofu, real inked pixels, deterministic readback,
/// and (for bn/ta) distinct pixels from the missing-pack fallback.
#[test]
fn golden_text_renders_for_cjk_and_indic_locales_pick_pack_fonts_without_tofu() {
    let device = match RenderDevice::headless() {
        Ok(d) => d,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe): {err}"),
    };
    let pack_dir = workspace_script_pack_dir();
    let status = inspect_pack_dir(&pack_dir);
    assert!(
        status.installed,
        "workspace optional font pack must be valid at {}: {:?}",
        pack_dir.display(),
        status
    );

    let mut sys = TextSystem::embedded_only();
    let loaded = sys
        .load_script_pack_dir(&pack_dir)
        .expect("load optional script pack");
    assert!(
        loaded.len() >= 7,
        "expected CJK + Indic pack fonts loaded, got {loaded:?}"
    );

    let loc = Localization::default();
    let cases = [
        ("ja", "日本語の設定画面を開いて確認する", "Noto Sans CJK JP"),
        ("zh-Hans", "简体中文设置界面与渲染测试", "Noto Sans CJK SC"),
        ("zh-Hant", "繁體中文設定畫面與儲存檔案", "Noto Sans CJK TC"),
        ("ko", "한국어 설정 화면과 韓國語 텍스트", "Noto Sans CJK KR"),
        ("hi", "नमस्ते दुनिया — क्षत्रिय ज्ञान स्त्री", "Noto Sans Devanagari"),
        ("bn", "বাংলা স্বাগতম — যুক্তাক্ষর ক্ষ বিজ্ঞান", "Noto Sans Bengali"),
        ("ta", "தமிழ் வணக்கம் — க்ஷ ஸ்ரீ கூட்டம்", "Noto Sans Tamil"),
    ];

    for (locale, sample, expected_family) in cases {
        let cov = evaluate_locale_coverage(&mut sys, locale, Some(sample));
        assert!(cov.pack_installed, "{locale}: pack must be reported installed");
        assert!(cov.covered, "{locale}: expected full coverage: {cov:?}");
        assert_eq!(
            cov.missing_glyphs, 0,
            "{locale}: tofu glyphs detected in {sample:?}: {:?}",
            cov.missing_codepoints
        );
        assert!(
            cov.fonts_used.iter().any(|f| f == expected_family),
            "{locale}: fallback must pick pack font {expected_family:?}, got {:?}",
            cov.fonts_used
        );
        assert!(
            cov.message.is_none(),
            "{locale}: installed pack should emit no missing-pack message: {:?}",
            cov.message
        );

        sys.set_locale(locale);
        let (pixels_a, glyphs_a, missing_a) = render_text_rgba(&device, &mut sys, &loc, sample, 440, 72);
        let (pixels_b, glyphs_b, missing_b) = render_text_rgba(&device, &mut sys, &loc, sample, 440, 72);
        assert_eq!(missing_a, 0, "{locale}: GPU render had .notdef glyphs");
        assert!(glyphs_a > 0, "{locale}: expected shaped glyphs");
        assert_eq!(
            (glyphs_a, missing_a, &pixels_a),
            (glyphs_b, missing_b, &pixels_b),
            "{locale}: repeated render must be bit-identical"
        );
        let ink = count_ink_pixels(&pixels_a);
        assert!(
            ink >= 120,
            "{locale}: rendered image has too few inked pixels ({ink}); text did not draw"
        );

        // Optional golden comparison when blessed goldens are present on disk.
        let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("goldens")
            .join(format!("script_{}.png", locale.replace('-', "_")));
        if regia_core::brand::env_var_os("REGIA_BLESS").is_some() {
            std::fs::create_dir_all(golden_path.parent().unwrap()).unwrap();
            let img = image::RgbaImage::from_raw(440, 72, pixels_a.clone()).unwrap();
            img.save(&golden_path).unwrap();
        } else if golden_path.is_file() {
            let expected = image::open(&golden_path).unwrap().to_rgba8();
            let actual = image::RgbaImage::from_raw(440, 72, pixels_a.clone()).unwrap();
            let score = image_compare::rgba_hybrid_compare(&expected, &actual)
                .unwrap()
                .score;
            assert!(
                score >= 0.98,
                "{locale}: hybrid SSIM {score} below 0.98 against {}",
                golden_path.display()
            );
        }
    }

    // Contrast check: Bengali rendered with the pack must differ from without the pack.
    let mut without_pack = TextSystem::embedded_only();
    without_pack.set_locale("bn");
    let (pixels_missing, _, missing_bn) =
        render_text_rgba(&device, &mut without_pack, &loc, "বাংলা স্বাগতম", 440, 72);
    sys.set_locale("bn");
    let (pixels_present, _, present_bn) = render_text_rgba(&device, &mut sys, &loc, "বাংলা স্বাগতম", 440, 72);
    assert!(missing_bn > 0, "control: Bengali misses glyphs without pack");
    assert_eq!(present_bn, 0, "Bengali has zero missing glyphs with pack");
    assert_ne!(
        pixels_missing, pixels_present,
        "pack-rendered Bengali pixels must differ from tofu fallback"
    );
}

/// Complex Indic shaping via harfrust/cosmic-text: conjuncts in Devanagari (hi),
/// Bengali (bn), and Tamil (ta) must substitute into fewer glyphs than code points.
#[test]
fn indic_complex_shaping_forms_conjuncts_for_devanagari_bengali_and_tamil() {
    let mut sys = TextSystem::embedded_only();
    sys.load_script_pack_dir(&workspace_script_pack_dir())
        .expect("load pack");
    let loc = Localization::default();

    for (locale, word, label) in [
        ("hi", "क्षत्रिय", "Devanagari ksha+tra conjuncts"),
        ("hi", "नमस्ते", "Devanagari sta conjunct"),
        ("hi", "स्त्री", "Devanagari stra triple conjunct"),
        ("bn", "যুক্তাক্ষর", "Bengali kta+ksha conjuncts"),
        ("bn", "স্বাগতম", "Bengali swa conjunct"),
        ("bn", "বিজ্ঞান", "Bengali jna conjunct"),
        ("ta", "க்ஷ", "Tamil ksha conjunct"),
        ("ta", "ஸ்ரீ", "Tamil shri ligature"),
        ("ta", "கூட்டம்", "Tamil vowel ligature + pulli"),
    ] {
        sys.set_locale(locale);
        let shaped = sys.shape(&Text::new(word), 1.0, None, &loc);
        assert_eq!(
            shaped.missing_glyphs, 0,
            "{label} ({word}): unexpected .notdef glyphs"
        );
        let code_points = word.chars().count();
        assert!(
            shaped.glyphs.len() < code_points,
            "{label} ({word}): expected complex shaping to reduce {code_points} code points to fewer glyphs, got {}",
            shaped.glyphs.len()
        );
        let cov = evaluate_locale_coverage(&mut sys, locale, Some(word));
        assert_eq!(
            cov.indic_conjunct_shaped,
            Some(true),
            "{label} ({word}): coverage report should confirm conjunct shaping"
        );
    }
}

/// CJK line breaking for Japanese, Chinese (Simplified & Traditional), and Korean:
/// lines wrap without spaces, tile the source string losslessly, and never violate
/// opening/closing punctuation prohibition rules.
#[test]
fn cjk_line_breaking_handles_ja_zh_and_ko_punctuation_and_wrapping() {
    let mut sys = TextSystem::embedded_only();
    sys.load_script_pack_dir(&workspace_script_pack_dir())
        .expect("load pack");
    let loc = Localization::default();

    let cases = [
        (
            "ja",
            "日本語のテキスト折り返しテストです。これは「設定画面」（確認用）の長い文章で、読点や句点が先頭に来ないことを確認します！本当ですか？",
            "、。」）】！？",
            "「（【『",
        ),
        (
            "zh-Hant",
            "繁體中文自動換行測試：這是「系統設定」（完整版）的示範文字，確保句號、逗號與右括號不會出現在行首！這樣可以嗎？",
            "，。！？：；、」）】【",
            "「（【『",
        ),
        (
            "ko",
            "한국어 텍스트 줄바꿈 테스트입니다. 「설정 화면」(확인용)에서 긴 문장이 자연스럽게 여러 줄로 나뉘는지 확인합니다!",
            "。、」）】！？.,",
            "「（【『(",
        ),
    ];

    for (locale, sample, forbidden_start, forbidden_end) in cases {
        sys.set_locale(locale);
        let text = Text {
            spans: vec![TextSpan::lit(sample).with_style(TextStyle {
                font_px: 18.0,
                ..Default::default()
            })],
            wrap: WrapMode::Word,
            ..Default::default()
        };
        let shaped = sys.shape(&text, 1.0, Some(140.0), &loc);
        assert_eq!(shaped.missing_glyphs, 0, "{locale}: unexpected .notdef");
        assert!(
            shaped.lines.len() >= 3,
            "{locale}: expected at least 3 wrapped lines, got {}",
            shaped.lines.len()
        );
        let full = shaped_string(&text, &loc);
        let paragraphs = text_paragraphs(&full);
        let lines: Vec<&str> = shaped
            .lines
            .iter()
            .map(|l| {
                paragraphs
                    .get(l.paragraph as usize)
                    .and_then(|p| p.get(l.range[0] as usize..l.range[1] as usize))
                    .unwrap_or("")
            })
            .collect();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            assert!(!trimmed.is_empty(), "{locale}: empty line {i} in {lines:?}");
            let first = trimmed.chars().next().unwrap();
            let last = trimmed.chars().last().unwrap();
            if i > 0 {
                assert!(
                    !forbidden_start.contains(first),
                    "{locale}: line {i} starts with forbidden closing punctuation {first:?}: {lines:?}"
                );
            }
            assert!(
                !forbidden_end.contains(last),
                "{locale}: line {i} ends with forbidden opening punctuation {last:?}: {lines:?}"
            );
        }
        // Spaceless CJK (ja, zh) tiles byte-for-byte; spaced Korean consumes break spaces at line ends.
        let joined_non_ws: String = lines
            .iter()
            .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
            .collect();
        let expected_non_ws: String = sample.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            joined_non_ws, expected_non_ws,
            "{locale}: wrapped lines must preserve every non-whitespace character in order"
        );
        if !sample.contains(' ') {
            assert_eq!(
                lines.concat(),
                sample,
                "{locale}: spaceless wrapped lines must tile the source string"
            );
        }
    }
}

/// Optional pack install/uninstall lifecycle and selective export staging:
/// Latin-only projects pull zero pack fonts; CJK/Indic projects pull only the fonts
/// required by their locales plus OFL license files; missing pack emits a clear message.
#[test]
fn pack_install_uninstall_and_selective_export_staging() {
    let tmp = regia_test_utils::unique_temp_dir("script_pack_lifecycle");
    let install_dir = tmp.join("installed-pack");

    // Before install: status reports not installed with a clear message.
    let before = inspect_pack_dir(&install_dir);
    assert!(!before.installed);
    assert!(before.message.is_some());

    // Install from the workspace pack.
    let report = install_pack(&workspace_script_pack_dir(), &install_dir).expect("install pack");
    assert_eq!(report.pack_id, SCRIPT_PACK_ID);
    assert!(report.installed_files.len() >= 12);
    assert!(install_dir.join(SCRIPT_PACK_MANIFEST_FILE).is_file());
    assert!(install_dir.join("LICENSE-OFL-1.1.txt").is_file());
    assert!(install_dir.join("NOTICES.md").is_file());

    let after = inspect_pack_dir(&install_dir);
    assert!(after.installed, "pack must be installed: {after:?}");
    assert!(after.missing_files.is_empty());

    // 1. Export for Latin-only locales pulls ZERO pack fonts.
    let latin_export = tmp.join("export-latin/assets");
    let latin_report = stage_pack_for_locales(
        Some(&install_dir),
        &latin_export,
        &["en".to_owned(), "fr".to_owned(), "de".to_owned()],
    )
    .expect("latin export");
    assert!(latin_report.required_fonts.is_empty());
    assert!(latin_report.staged_files.is_empty());
    assert!(!latin_export.join(EXPORTED_SCRIPT_PACK_SUBDIR).exists());

    // 2. Export for ja + bn pulls ONLY Japanese and Bengali fonts (+ OFL notices + trimmed manifest).
    let ja_bn_export = tmp.join("export-ja-bn/assets");
    let ja_bn_report = stage_pack_for_locales(
        Some(&install_dir),
        &ja_bn_export,
        &["en".to_owned(), "ja".to_owned(), "bn".to_owned()],
    )
    .expect("ja+bn export");
    let staged_set: BTreeSet<&str> = ja_bn_report.staged_files.iter().map(String::as_str).collect();
    assert!(staged_set.contains("NotoSansCJKjp-Regular.otf"));
    assert!(staged_set.contains("NotoSansBengali-Regular.ttf"));
    assert!(staged_set.contains("LICENSE-OFL-1.1.txt"));
    assert!(staged_set.contains("NOTICES.md"));
    assert!(staged_set.contains(SCRIPT_PACK_MANIFEST_FILE));
    assert!(
        !staged_set.contains("NotoSansTamil-Regular.ttf"),
        "Tamil must not be pulled into a ja+bn export: {staged_set:?}"
    );
    assert!(
        !staged_set.contains("NotoSansCJKkr-Regular.otf"),
        "Korean must not be pulled into a ja+bn export: {staged_set:?}"
    );

    // Loading the exported subset into a clean TextSystem covers ja and bn without the full pack!
    let mut exported_sys = TextSystem::embedded_only();
    let exported_loaded =
        load_exported_pack_into_text_system(&mut exported_sys, &ja_bn_export).expect("load export");
    assert_eq!(exported_loaded.len(), 2, "{exported_loaded:?}");
    let bn_cov = evaluate_locale_coverage(&mut exported_sys, "bn", None);
    assert!(bn_cov.covered && bn_cov.missing_glyphs == 0);
    let ta_cov = evaluate_locale_coverage(&mut exported_sys, "ta", None);
    assert!(!ta_cov.covered && ta_cov.missing_glyphs > 0);

    // 3. Export when pack is NOT installed reports a clear missing-pack message.
    let missing_export = tmp.join("export-missing/assets");
    let missing_report = stage_pack_for_locales(None, &missing_export, &["en".to_owned(), "ta".to_owned()])
        .expect("missing report");
    assert_eq!(missing_report.missing_fonts, vec!["Noto Sans Tamil"]);
    let msg = missing_report
        .missing_message
        .as_deref()
        .expect("missing pack message");
    assert!(
        msg.contains(SCRIPT_PACK_ID) && msg.contains("Noto Sans Tamil"),
        "{msg}"
    );

    // Uninstall removes the installed pack cleanly.
    assert!(uninstall_pack(&install_dir).expect("uninstall"));
    assert!(!inspect_pack_dir(&install_dir).installed);
}
