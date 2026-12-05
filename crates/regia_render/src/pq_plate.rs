// SPDX-License-Identifier: MPL-2.0
//! HDR10 test plate (S-19, ADR-10221): a known luminance ramp and color patches drawn through the
//! display stage's HDR10 path into an `Rgb10a2Unorm` target, read back before scan-out and
//! decoded to cd/m².
//!
//! The plate is defined in absolute luminance (linear Rec.709 cd/m² per channel). It is written
//! into the HDR intermediate (`Rgba16Float`, paper-white units) exactly as the frame writes it, and
//! the display stage encodes it as it encodes a frame for an HDR10 swapchain: Rec.709 to Rec.2020
//! (ITU-R BT.2087), then the SMPTE ST 2084 inverse EOTF. [`render_pq_plate`] reads the target back
//! and compares every texel's 10-bit code values with a reference computed in `f64` from the
//! published constants; a plate passes when no channel of any patch is more than
//! [`PQ_PLATE_MAX_CODE_ERROR`] code value away.
//!
//! The target can be an offscreen texture (the unit test) or the swapchain texture of an HDR10
//! window before it is presented (the `hdr_pq_plate` example, the Windows proof on DX12 and
//! Vulkan).

use crate::calibration::DisplayCalibration;
use crate::display_stage::{DisplayStage, HDR_INTERMEDIATE, StageOutput, StageSlot};
use crate::{RenderDevice, RenderError};

/// Side of one square patch, pixels.
pub const PQ_PLATE_PATCH_PX: u32 = 16;
/// Patches per row.
pub const PQ_PLATE_COLUMNS: u32 = 8;
/// Paper white the plate is drawn at, cd/m² (ITU-R BT.2408 graphics white). The plate is
/// absolute: this only sets the intermediate's units.
pub const PQ_PLATE_PAPER_WHITE_NITS: f32 = 203.0;
/// Largest code-value error a passing plate may show on any channel of any texel.
pub const PQ_PLATE_MAX_CODE_ERROR: u16 = 1;
/// The target format of the plate: the HDR10 swapchain format.
pub const PQ_PLATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgb10a2Unorm;

/// One patch of the plate: a constant linear Rec.709 color in absolute luminance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PqPatch {
    /// Stable name (`grey_203`, `red_100`, ...).
    pub name: &'static str,
    /// Linear Rec.709 red, green and blue, cd/m².
    pub nits: [f32; 3],
}

const fn grey(name: &'static str, n: f32) -> PqPatch {
    PqPatch { name, nits: [n; 3] }
}

/// The plate: a 16-step grey ramp from black to the PQ maximum, then primaries, secondaries, a
/// bright red and a warm mixed color. Row-major, [`PQ_PLATE_COLUMNS`] per row.
pub const PQ_PLATE_PATCHES: [PqPatch; 24] = [
    grey("grey_0", 0.0),
    grey("grey_0.05", 0.05),
    grey("grey_0.5", 0.5),
    grey("grey_1", 1.0),
    grey("grey_5", 5.0),
    grey("grey_10", 10.0),
    grey("grey_25", 25.0),
    grey("grey_50", 50.0),
    grey("grey_100", 100.0),
    grey("grey_203", 203.0),
    grey("grey_400", 400.0),
    grey("grey_600", 600.0),
    grey("grey_1000", 1_000.0),
    grey("grey_2000", 2_000.0),
    grey("grey_4000", 4_000.0),
    grey("grey_10000", 10_000.0),
    PqPatch {
        name: "red_100",
        nits: [100.0, 0.0, 0.0],
    },
    PqPatch {
        name: "green_100",
        nits: [0.0, 100.0, 0.0],
    },
    PqPatch {
        name: "blue_100",
        nits: [0.0, 0.0, 100.0],
    },
    PqPatch {
        name: "cyan_100",
        nits: [0.0, 100.0, 100.0],
    },
    PqPatch {
        name: "magenta_100",
        nits: [100.0, 0.0, 100.0],
    },
    PqPatch {
        name: "yellow_100",
        nits: [100.0, 100.0, 0.0],
    },
    PqPatch {
        name: "red_1000",
        nits: [1_000.0, 0.0, 0.0],
    },
    PqPatch {
        name: "warm_500",
        nits: [500.0, 250.0, 50.0],
    },
];

/// Size of the plate in pixels (width, height).
#[must_use]
pub fn pq_plate_size() -> (u32, u32) {
    let rows = (PQ_PLATE_PATCHES.len() as u32).div_ceil(PQ_PLATE_COLUMNS);
    (PQ_PLATE_COLUMNS * PQ_PLATE_PATCH_PX, rows * PQ_PLATE_PATCH_PX)
}

/// The calibration the plate is encoded with: neutral, paper white
/// [`PQ_PLATE_PAPER_WHITE_NITS`], black 0 and the peak at the PQ maximum, so the stage passes
/// absolute luminance through unchanged and only the encoding is measured.
#[must_use]
pub fn pq_plate_calibration() -> DisplayCalibration {
    DisplayCalibration {
        paper_white_nits: PQ_PLATE_PAPER_WHITE_NITS,
        peak_nits: 10_000.0,
        min_nits: 0.0,
        ..DisplayCalibration::NEUTRAL
    }
}

/// The patch at pixel `(x, y)`, `None` outside the plate.
#[must_use]
pub fn pq_plate_patch_at(x: u32, y: u32) -> Option<&'static PqPatch> {
    let index = (y / PQ_PLATE_PATCH_PX) * PQ_PLATE_COLUMNS + x / PQ_PLATE_PATCH_PX;
    (x < PQ_PLATE_COLUMNS * PQ_PLATE_PATCH_PX)
        .then(|| PQ_PLATE_PATCHES.get(index as usize))
        .flatten()
}

/// The 10-bit code values (Rec.2020 red, green, blue) a correct HDR10 encoder writes for
/// `nits` (linear Rec.709 cd/m²), computed in `f64` from the published constants: the BT.2087
/// Rec.709 to Rec.2020 matrix and the ST 2084 inverse EOTF, full range (`round(1023 · E′)`).
#[must_use]
pub fn pq_reference_codes(nits: [f32; 3]) -> [u16; 3] {
    // ITU-R BT.2087 (linear Rec.709 to linear Rec.2020).
    const M: [[f64; 3]; 3] = [
        [0.627_404, 0.329_283, 0.043_313],
        [0.069_097, 0.919_540, 0.011_362],
        [0.016_391, 0.088_013, 0.895_595],
    ];
    // SMPTE ST 2084 constants as published (exact rationals).
    let m1 = 2610.0 / 16384.0;
    let m2 = 2523.0 / 4096.0 * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;
    let n = nits.map(f64::from);
    std::array::from_fn(|r| {
        let lin = (M[r][0] * n[0] + M[r][1] * n[1] + M[r][2] * n[2]).max(0.0);
        let y = (lin / 10_000.0).clamp(0.0, 1.0);
        let ym = y.powf(m1);
        let e = ((c1 + c2 * ym) / (1.0 + c3 * ym)).powf(m2);
        (e * 1023.0).round() as u16
    })
}

/// Red, green and blue 10-bit code values of one `Rgb10a2Unorm` texel (little-endian, red in
/// the low bits: DXGI `R10G10B10A2_UNORM`, Vulkan `A2B10G10R10_UNORM_PACK32`).
#[must_use]
pub fn rgb10a2_codes(texel: [u8; 4]) -> [u16; 3] {
    let v = u32::from_le_bytes(texel);
    [
        (v & 0x3ff) as u16,
        ((v >> 10) & 0x3ff) as u16,
        ((v >> 20) & 0x3ff) as u16,
    ]
}

/// Absolute luminance of a 10-bit PQ code value, cd/m²
/// ([`crate::output::decode_pq_st2084`]).
#[must_use]
pub fn pq_code_to_nits(code: u16) -> f32 {
    crate::output::decode_pq_st2084(f32::from(code.min(1023)) / 1023.0)
}

/// What the read-back plate shows for one patch.
#[derive(Debug, Clone, PartialEq)]
pub struct PqPatchResult {
    /// The patch.
    pub patch: PqPatch,
    /// Reference 10-bit codes (Rec.2020 red, green, blue).
    pub reference_codes: [u16; 3],
    /// Reference luminance per Rec.2020 channel, cd/m² (the reference codes decoded).
    pub reference_nits: [f32; 3],
    /// Codes read at the patch center.
    pub codes: [u16; 3],
    /// The center codes decoded to cd/m².
    pub decoded_nits: [f32; 3],
    /// Largest code-value error of any channel of any texel of the patch.
    pub worst_code_error: u16,
}

/// The read-back plate against the reference.
#[derive(Debug, Clone, PartialEq)]
pub struct PqPlateReport {
    /// One row per patch, in plate order.
    pub patches: Vec<PqPatchResult>,
    /// Largest code-value error on the plate.
    pub worst_code_error: u16,
    /// The target format the plate was read from.
    pub format: wgpu::TextureFormat,
}

impl PqPlateReport {
    /// Every channel of every texel is within [`PQ_PLATE_MAX_CODE_ERROR`] of the reference.
    #[must_use]
    pub fn passes(&self) -> bool {
        self.worst_code_error <= PQ_PLATE_MAX_CODE_ERROR
    }

    /// Checks a read-back plate: `texel(x, y)` returns the 4 bytes of the `Rgb10a2Unorm` texel at
    /// `(x, y)` of the plate area.
    #[must_use]
    pub fn check(texel: impl Fn(u32, u32) -> [u8; 4]) -> Self {
        let patches: Vec<PqPatchResult> = PQ_PLATE_PATCHES
            .iter()
            .enumerate()
            .map(|(i, patch)| {
                let reference_codes = pq_reference_codes(patch.nits);
                let (x0, y0) = (
                    (i as u32 % PQ_PLATE_COLUMNS) * PQ_PLATE_PATCH_PX,
                    (i as u32 / PQ_PLATE_COLUMNS) * PQ_PLATE_PATCH_PX,
                );
                let mut worst = 0u16;
                for y in y0..y0 + PQ_PLATE_PATCH_PX {
                    for x in x0..x0 + PQ_PLATE_PATCH_PX {
                        let got = rgb10a2_codes(texel(x, y));
                        for (g, r) in got.iter().zip(&reference_codes) {
                            worst = worst.max(g.abs_diff(*r));
                        }
                    }
                }
                let half = PQ_PLATE_PATCH_PX / 2;
                let codes = rgb10a2_codes(texel(x0 + half, y0 + half));
                PqPatchResult {
                    patch: *patch,
                    reference_codes,
                    reference_nits: reference_codes.map(pq_code_to_nits),
                    codes,
                    decoded_nits: codes.map(pq_code_to_nits),
                    worst_code_error: worst,
                }
            })
            .collect();
        let worst_code_error = patches.iter().map(|p| p.worst_code_error).max().unwrap_or(0);
        Self {
            patches,
            worst_code_error,
            format: PQ_PLATE_FORMAT,
        }
    }

    /// One line per patch (`name ref_codes got_codes ref_nits decoded_nits err`), for logs.
    #[must_use]
    pub fn table(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::from(
            "patch             ref codes (R G B)   read codes (R G B)  ref nits (G)  decoded nits (G)  err\n",
        );
        for p in &self.patches {
            let _ = writeln!(
                out,
                "{:<16}  {:>4} {:>4} {:>4}      {:>4} {:>4} {:>4}      {:>11.4}  {:>16.4}  {}",
                p.patch.name,
                p.reference_codes[0],
                p.reference_codes[1],
                p.reference_codes[2],
                p.codes[0],
                p.codes[1],
                p.codes[2],
                p.reference_nits[1],
                p.decoded_nits[1],
                p.worst_code_error
            );
        }
        let _ = writeln!(
            out,
            "worst code error {} (bar {}): {}",
            self.worst_code_error,
            PQ_PLATE_MAX_CODE_ERROR,
            if self.passes() { "PASS" } else { "FAIL" }
        );
        out
    }
}

/// The plate's HDR intermediate texels for a `width`×`height` target (`Rgba16Float` bits,
/// paper-white units; black outside the plate).
#[must_use]
pub fn pq_plate_intermediate(width: u32, height: u32) -> Vec<u16> {
    let paper = PQ_PLATE_PAPER_WHITE_NITS;
    let one = crate::ibl::f16_bits(1.0);
    let mut texels = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let rgb = pq_plate_patch_at(x, y).map_or([0.0; 3], |p| p.nits.map(|n| n / paper));
            texels.extend(rgb.map(crate::ibl::f16_bits));
            texels.push(one);
        }
    }
    texels
}

/// Draws the plate through the display stage's HDR10 path into `target` (an `Rgb10a2Unorm`
/// texture with `RENDER_ATTACHMENT | COPY_SRC`, at least [`pq_plate_size`]; a swapchain texture
/// before present works), reads the plate area back and checks it ([`PqPlateReport::check`]).
/// Waits for the GPU.
///
/// # Errors
///
/// [`RenderError::Readback`] when the target has the wrong format, size or usage, or the copy
/// fails; the stage's shader errors otherwise.
pub fn render_pq_plate(device: &RenderDevice, target: &wgpu::Texture) -> Result<PqPlateReport, RenderError> {
    let _span = tracing::info_span!("pq_plate").entered();
    let (pw, ph) = pq_plate_size();
    let (width, height) = (target.width(), target.height());
    if target.format() != PQ_PLATE_FORMAT {
        return Err(RenderError::Readback(format!(
            "pq plate needs an {PQ_PLATE_FORMAT:?} target, got {:?}",
            target.format()
        )));
    }
    if width < pw || height < ph {
        return Err(RenderError::Readback(format!(
            "pq plate needs at least {pw}x{ph}, target is {width}x{height}"
        )));
    }
    let needed = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
    if !target.usage().contains(needed) {
        return Err(RenderError::Readback(format!(
            "pq plate target usage {:?} lacks {needed:?}",
            target.usage()
        )));
    }
    let mut stage = DisplayStage::default();
    let texels = pq_plate_intermediate(width, height);
    let input = stage.intermediate(&device.device, (width, height), HDR_INTERMEDIATE);
    device.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &input.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&texels),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 8),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("pq plate"),
        });
    stage.record(
        &device.device,
        &device.queue,
        &mut encoder,
        &view,
        PQ_PLATE_FORMAT,
        StageOutput::Pq,
        &pq_plate_calibration(),
        None,
        StageSlot::Present,
    )?;
    let padded_row =
        (pw * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("pq plate readback"),
        size: u64::from(padded_row) * u64::from(ph),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(ph),
            },
        },
        wgpu::Extent3d {
            width: pw,
            height: ph,
            depth_or_array_layers: 1,
        },
    );
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .tracked()
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(RenderError::Poll)?;
    rx.recv()
        .map_err(|_| RenderError::Readback("pq plate map callback dropped".into()))?
        .map_err(|e| RenderError::Readback(e.to_string()))?;
    let mapped = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| RenderError::Readback(e.to_string()))?;
    let report = PqPlateReport::check(|x, y| {
        let at = y as usize * padded_row as usize + x as usize * 4;
        [mapped[at], mapped[at + 1], mapped[at + 2], mapped[at + 3]]
    });
    drop(mapped);
    buffer.unmap();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_matches_published_pq_anchors() {
        // Full-range 10-bit PQ: 0 cd/m² is code 0, 10 000 cd/m² is 1023, 100 cd/m² is E′ 0.5081
        // (code 520), 1000 cd/m² is E′ 0.7518 (code 769) (ITU-R BT.2100 / BT.2408 tables).
        assert_eq!(pq_reference_codes([0.0; 3]), [0; 3]);
        assert_eq!(pq_reference_codes([10_000.0; 3]), [1023; 3]);
        assert_eq!(pq_reference_codes([100.0; 3]), [520; 3]);
        assert_eq!(pq_reference_codes([1_000.0; 3]), [769; 3]);
        // A grey is grey in Rec.2020 (the matrix rows sum to 1).
        let g = pq_reference_codes([203.0; 3]);
        assert_eq!(g[0], g[1]);
        assert_eq!(g[1], g[2]);
        // The f32 engine encoder agrees with the f64 reference on every patch.
        for p in &PQ_PLATE_PATCHES {
            let rgb2020 = crate::calibration::rec709_to_rec2020(p.nits);
            let engine = rgb2020.map(|n| (crate::output::encode_pq_st2084(n) * 1023.0).round() as u16);
            let reference = pq_reference_codes(p.nits);
            for (e, r) in engine.iter().zip(&reference) {
                assert!(
                    e.abs_diff(*r) <= 1,
                    "{}: engine {engine:?} vs reference {reference:?}",
                    p.name
                );
            }
        }
    }

    #[test]
    fn plate_layout_and_texel_decode() {
        assert_eq!(pq_plate_size(), (128, 48));
        assert_eq!(pq_plate_patch_at(0, 0).map(|p| p.name), Some("grey_0"));
        assert_eq!(pq_plate_patch_at(127, 15).map(|p| p.name), Some("grey_50"));
        assert_eq!(pq_plate_patch_at(16, 16).map(|p| p.name), Some("grey_203"));
        assert_eq!(pq_plate_patch_at(127, 47).map(|p| p.name), Some("warm_500"));
        assert_eq!(pq_plate_patch_at(128, 0), None);
        assert_eq!(pq_plate_patch_at(0, 48), None);
        // R in the low ten bits, then G, then B, alpha in the top two.
        let v: u32 = 1023 | (520 << 10) | (7 << 20) | (3 << 30);
        assert_eq!(rgb10a2_codes(v.to_le_bytes()), [1023, 520, 7]);
        assert!((pq_code_to_nits(1023) - 10_000.0).abs() < 1.0);
        assert!(pq_code_to_nits(0) < 1.0e-3);
        // A perfect read-back passes; one channel two codes off fails.
        let perfect = PqPlateReport::check(|x, y| {
            let c = pq_plate_patch_at(x, y).map_or([0; 3], |p| pq_reference_codes(p.nits));
            (u32::from(c[0]) | (u32::from(c[1]) << 10) | (u32::from(c[2]) << 20) | (3 << 30)).to_le_bytes()
        });
        assert!(perfect.passes());
        assert_eq!(perfect.worst_code_error, 0);
        let off = PqPlateReport::check(|x, y| {
            let mut c = pq_plate_patch_at(x, y).map_or([0; 3], |p| pq_reference_codes(p.nits));
            if (x, y) == (20, 20) {
                c[1] += 2;
            }
            (u32::from(c[0]) | (u32::from(c[1]) << 10) | (u32::from(c[2]) << 20)).to_le_bytes()
        });
        assert!(!off.passes());
        assert_eq!(off.worst_code_error, 2);
    }

    /// The plate drawn through the HDR10 display stage into an `Rgb10a2Unorm` target and read
    /// back: every channel of every texel within one 10-bit code value of the reference
    /// (S-19 acceptance; lavapipe or a card).
    #[test]
    fn pq_plate_decodes_to_reference_nits() {
        let device = crate::test_device();
        let (w, h) = pq_plate_size();
        let target = device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("pq plate target"),
            ..target_descriptor(w, h)
        });
        let report = render_pq_plate(&device, &target).expect("plate renders and reads back");
        let info = device.adapter.get_info();
        eprintln!(
            "pq plate on {} ({:?}):\n{}",
            info.name,
            info.backend,
            report.table()
        );
        assert_eq!(report.patches.len(), PQ_PLATE_PATCHES.len());
        for p in &report.patches {
            assert!(
                p.worst_code_error <= PQ_PLATE_MAX_CODE_ERROR,
                "{}: read {:?}, reference {:?} (worst {} codes)\n{}",
                p.patch.name,
                p.codes,
                p.reference_codes,
                p.worst_code_error,
                report.table()
            );
        }
        assert!(report.passes());
        // The decoded greys track the ramp: 203 cd/m² reads back within one code's span.
        let white = report
            .patches
            .iter()
            .find(|p| p.patch.name == "grey_203")
            .expect("plate has grey_203"); // invariant: PQ_PLATE_PATCHES lists it
        assert!(
            (white.decoded_nits[1] - 203.0).abs() < 2.0,
            "203 cd/m² decodes to {}",
            white.decoded_nits[1]
        );
        // A wrong target is refused, not drawn.
        let sdr = device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("pq plate sdr target"),
            format: wgpu::TextureFormat::Rgba8Unorm,
            ..target_descriptor(w, h)
        });
        assert!(matches!(
            render_pq_plate(&device, &sdr),
            Err(RenderError::Readback(_))
        ));
        let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
    }

    fn target_descriptor(w: u32, h: u32) -> wgpu::TextureDescriptor<'static> {
        wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: PQ_PLATE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        }
    }
}
