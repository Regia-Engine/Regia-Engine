// SPDX-License-Identifier: MPL-2.0
//! Screenshot comparison for functional tests (the Tests panel's review list,
//! `editor.tests_panel_screenshot_review`, `editor.tests_panel_screenshot_accept`).
//!
//! A test's picture is compared with a stored reference at
//! `tests/screenshots/<test>/<backend-key>.png` under the project root. Variants of one backend sit
//! next to it as `<backend-key>.<variant>.png`. A backend with no reference of its own falls back to
//! the software rasterizer's `lavapipe.png` (and its variants). The candidate passes when it matches
//! any one of them.
//!
//! Two pixels match when every channel differs by at most the tolerance's channel step. Two
//! switches relax that:
//! - **Luminance only** compares brightness (Rec. 709 weights in integer form) and ignores hue, for
//!   pictures whose colors drift between drivers while the shapes stay put.
//! - **Allow one-pixel shift** also accepts a pixel that matches one of its eight neighbors in the
//!   other picture, in either direction, for rasterizers that place edges half a pixel apart.
//!
//! Two bounds then judge the mismatched pixels:
//! - the **local** bound is the largest fraction of mismatched pixels allowed in any 16x16 block
//!   (edge blocks count only the pixels they hold), so a small object that moved fails even when
//!   the picture as a whole is nearly the same;
//! - the **global** bound is the largest fraction of mismatched pixels in the whole picture, for
//!   noise spread thinly everywhere.
//!
//! A test with no reference reports "needs review". Accepting writes the candidate as the
//! backend's reference (atomically), after which the same picture passes. The candidate and a
//! difference mask (mismatched pixels in red over a dimmed copy) go to the run folder.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Side of the square blocks the local bound is measured on, in pixels.
pub const BLOCK: u32 = 16;

/// The backend key the software rasterizer's references use, and the fallback for any backend
/// without references of its own.
pub const FALLBACK_BACKEND: &str = "lavapipe";

/// A named tolerance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TolerancePreset {
    /// Every pixel identical.
    Exact,
    /// Small rounding differences (the default).
    #[default]
    Low,
    /// Filtering and blending differences.
    Medium,
    /// Loose: noisy effects, dithering.
    High,
    /// The numbers in [`CompareOptions::tolerance`] as given.
    Custom,
}

impl TolerancePreset {
    /// Every preset, in the order the panel lists them.
    pub const ALL: [Self; 5] = [Self::Exact, Self::Low, Self::Medium, Self::High, Self::Custom];

    /// The preset's numbers; `None` for [`TolerancePreset::Custom`].
    #[must_use]
    pub fn tolerance(self) -> Option<Tolerance> {
        let (channel, local, global) = match self {
            Self::Exact => (0, 0.0, 0.0),
            Self::Low => (2, 0.02, 0.001),
            Self::Medium => (8, 0.05, 0.005),
            Self::High => (24, 0.15, 0.02),
            Self::Custom => return None,
        };
        Some(Tolerance {
            channel,
            local,
            global,
        })
    }

    /// The name agents use.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Custom => "custom",
        }
    }

    /// Parses [`TolerancePreset::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == text)
    }
}

/// How far two pictures may differ.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tolerance {
    /// Largest per-channel (or luminance) difference two matching pixels may have, 0 to 255.
    pub channel: u8,
    /// Largest fraction of mismatched pixels in any 16x16 block, 0 to 1.
    pub local: f32,
    /// Largest fraction of mismatched pixels in the whole picture, 0 to 1.
    pub global: f32,
}

impl Default for Tolerance {
    fn default() -> Self {
        TolerancePreset::Low.tolerance().unwrap_or(Self {
            channel: 2,
            local: 0.02,
            global: 0.001,
        })
    }
}

/// The comparison settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompareOptions {
    /// The preset the tolerance came from.
    pub preset: TolerancePreset,
    /// The bounds.
    pub tolerance: Tolerance,
    /// Compare brightness only.
    pub luminance_only: bool,
    /// Accept a match with a neighboring pixel.
    pub allow_shift: bool,
}

impl CompareOptions {
    /// Options with `preset`'s tolerance.
    #[must_use]
    pub fn preset(preset: TolerancePreset) -> Self {
        Self {
            preset,
            tolerance: preset.tolerance().unwrap_or_default(),
            ..Self::default()
        }
    }
}

/// An 8-bit RGBA picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Rows top to bottom, four bytes a pixel.
    pub rgba: Vec<u8>,
}

impl Picture {
    /// A picture of one color.
    #[must_use]
    pub fn filled(width: u32, height: u32, color: [u8; 4]) -> Self {
        Self {
            width,
            height,
            rgba: color.repeat(width as usize * height as usize),
        }
    }

    /// Decodes a PNG.
    ///
    /// # Errors
    ///
    /// Not an 8-bit PNG, or out of the size range screenshots allow.
    pub fn from_png(bytes: &[u8]) -> Result<Self, String> {
        let (width, height, rgba) = crate::device_mirror::decode_screencap_png(bytes)?;
        Ok(Self { width, height, rgba })
    }

    /// Encodes as a PNG.
    ///
    /// # Errors
    ///
    /// The encoder failed.
    pub fn to_png(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&self.rgba).map_err(|e| e.to_string())?;
        drop(writer);
        Ok(out)
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        match self.rgba.get(at..at + 4) {
            Some(&[r, g, b, a]) => [r, g, b, a],
            _ => [0; 4],
        }
    }

    /// Sets one pixel (ignored outside the picture).
    pub fn set(&mut self, x: u32, y: u32, color: [u8; 4]) {
        if x >= self.width || y >= self.height {
            return;
        }
        let at = (y as usize * self.width as usize + x as usize) * 4;
        if let Some(px) = self.rgba.get_mut(at..at + 4) {
            px.copy_from_slice(&color);
        }
    }
}

/// The result of one comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct Comparison {
    /// Both bounds held.
    pub passed: bool,
    /// The pictures differ in size (nothing else was compared).
    pub size_mismatch: bool,
    /// Mismatched pixels.
    pub mismatched: usize,
    /// Mismatched pixels over all pixels.
    pub global_fraction: f32,
    /// The largest block's mismatched fraction.
    pub worst_block_fraction: f32,
    /// That block's top-left pixel.
    pub worst_block: [u32; 2],
    /// The local bound held.
    pub local_ok: bool,
    /// The global bound held.
    pub global_ok: bool,
    /// One flag a pixel, set where they mismatch (empty on a size mismatch).
    pub mask: Vec<bool>,
}

impl Comparison {
    /// The agent's view (without the mask).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "passed": self.passed,
            "size_mismatch": self.size_mismatch,
            "mismatched": self.mismatched,
            "global_fraction": self.global_fraction,
            "worst_block_fraction": self.worst_block_fraction,
            "worst_block": self.worst_block,
            "local_ok": self.local_ok,
            "global_ok": self.global_ok,
        })
    }
}

/// Rec. 709 luma in integer form (weights 54, 183, 19 over 256).
fn luma(p: [u8; 4]) -> i32 {
    (54 * i32::from(p[0]) + 183 * i32::from(p[1]) + 19 * i32::from(p[2])) >> 8
}

fn close(a: [u8; 4], b: [u8; 4], opts: &CompareOptions) -> bool {
    let step = i32::from(opts.tolerance.channel);
    if opts.luminance_only {
        (luma(a) - luma(b)).abs() <= step && (i32::from(a[3]) - i32::from(b[3])).abs() <= step
    } else {
        a.iter()
            .zip(b)
            .all(|(x, y)| (i32::from(*x) - i32::from(y)).abs() <= step)
    }
}

/// Whether `p` (from one picture) matches a neighbor of `(x, y)` in `other`.
fn near(p: [u8; 4], other: &Picture, x: u32, y: u32, opts: &CompareOptions) -> bool {
    for dy in -1i64..=1 {
        for dx in -1i64..=1 {
            let (nx, ny) = (i64::from(x) + dx, i64::from(y) + dy);
            if nx < 0 || ny < 0 || nx >= i64::from(other.width) || ny >= i64::from(other.height) {
                continue;
            }
            // In range by the checks above.
            if close(p, other.pixel(nx as u32, ny as u32), opts) {
                return true;
            }
        }
    }
    false
}

/// Compares `candidate` with `reference`.
#[must_use]
pub fn compare(reference: &Picture, candidate: &Picture, opts: &CompareOptions) -> Comparison {
    let _span = tracing::debug_span!(target: "regia_editor", "screenshot_compare").entered();
    if reference.width != candidate.width || reference.height != candidate.height {
        return Comparison {
            passed: false,
            size_mismatch: true,
            mismatched: 0,
            global_fraction: 1.0,
            worst_block_fraction: 1.0,
            worst_block: [0, 0],
            local_ok: false,
            global_ok: false,
            mask: Vec::new(),
        };
    }
    let (w, h) = (reference.width, reference.height);
    let mut mask = vec![false; w as usize * h as usize];
    let mut mismatched = 0usize;
    for y in 0..h {
        for x in 0..w {
            let (a, b) = (reference.pixel(x, y), candidate.pixel(x, y));
            let ok = close(a, b, opts)
                || (opts.allow_shift && (near(a, candidate, x, y, opts) || near(b, reference, x, y, opts)));
            if !ok {
                mismatched += 1;
                if let Some(flag) = mask.get_mut(y as usize * w as usize + x as usize) {
                    *flag = true;
                }
            }
        }
    }
    let mut worst = (0.0f32, [0u32, 0u32]);
    for by in (0..h).step_by(BLOCK as usize) {
        for bx in (0..w).step_by(BLOCK as usize) {
            let (bw, bh) = (BLOCK.min(w - bx), BLOCK.min(h - by));
            let mut count = 0usize;
            for y in by..by + bh {
                let row = y as usize * w as usize;
                count += mask
                    .get(row + bx as usize..row + (bx + bw) as usize)
                    .map_or(0, |r| r.iter().filter(|m| **m).count());
            }
            let fraction = count as f32 / (bw * bh) as f32;
            if fraction > worst.0 {
                worst = (fraction, [bx, by]);
            }
        }
    }
    let total = (w as usize * h as usize).max(1);
    let global_fraction = mismatched as f32 / total as f32;
    let local_ok = worst.0 <= opts.tolerance.local;
    let global_ok = global_fraction <= opts.tolerance.global;
    Comparison {
        passed: local_ok && global_ok,
        size_mismatch: false,
        mismatched,
        global_fraction,
        worst_block_fraction: worst.0,
        worst_block: worst.1,
        local_ok,
        global_ok,
        mask,
    }
}

/// The difference picture: a dimmed copy of `candidate` with mismatched pixels in red.
#[must_use]
pub fn diff_picture(candidate: &Picture, comparison: &Comparison) -> Picture {
    let mut out = candidate.clone();
    for (px, bad) in out.rgba.chunks_mut(4).zip(&comparison.mask) {
        if *bad {
            px.copy_from_slice(&[255, 0, 0, 255]);
        } else {
            for c in px.iter_mut().take(3) {
                *c /= 3;
            }
            if let Some(alpha) = px.get_mut(3) {
                *alpha = 255;
            }
        }
    }
    out
}

/// Whether `name` can name a folder under `tests/screenshots` (and `key` a file in it): not empty,
/// no path separators, no `..`, no leading dot.
#[must_use]
pub fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.contains("..")
        && !name.chars().any(char::is_control)
}

/// The folder of one test's references.
#[must_use]
pub fn reference_dir(project_root: &Path, test: &str) -> PathBuf {
    project_root.join("tests").join("screenshots").join(test)
}

/// Where accepting stores `backend`'s reference of `test`.
#[must_use]
pub fn reference_path(project_root: &Path, test: &str, backend: &str) -> PathBuf {
    reference_dir(project_root, test).join(format!("{backend}.png"))
}

/// The references a candidate of `backend` is compared with: the backend's own reference and
/// variants, else the fallback backend's. Sorted by file name.
#[must_use]
pub fn find_references(project_root: &Path, test: &str, backend: &str) -> Vec<PathBuf> {
    let dir = reference_dir(project_root, test);
    let of = |key: &str| -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let exact = format!("{key}.png");
        let variant = format!("{key}.");
        let mut found: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == exact || (n.starts_with(&variant) && n.ends_with(".png")))
            })
            .collect();
        found.sort();
        found
    };
    let own = of(backend);
    if own.is_empty() && backend != FALLBACK_BACKEND {
        of(FALLBACK_BACKEND)
    } else {
        own
    }
}

/// What reviewing one candidate found.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// The candidate matched this reference.
    Passed(PathBuf),
    /// The candidate matched no reference; the comparison with the closest one.
    Failed(PathBuf, Comparison),
    /// No reference exists yet.
    NeedsReview,
}

impl Verdict {
    /// The agent's name of the verdict.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Passed(_) => "passed",
            Self::Failed(..) => "failed",
            Self::NeedsReview => "needs_review",
        }
    }
}

/// One reviewed screenshot.
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    /// The test.
    pub test: String,
    /// The backend key.
    pub backend: String,
    /// The verdict.
    pub verdict: Verdict,
    /// The candidate's copy in the run folder.
    pub candidate: PathBuf,
    /// The difference picture in the run folder (on a failure).
    pub diff: Option<PathBuf>,
}

impl Review {
    /// The agent's view.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let (reference, comparison) = match &self.verdict {
            Verdict::Passed(path) => (Some(path.display().to_string()), None),
            Verdict::Failed(path, cmp) => (Some(path.display().to_string()), Some(cmp.to_json())),
            Verdict::NeedsReview => (None, None),
        };
        json!({
            "test": self.test,
            "backend": self.backend,
            "verdict": self.verdict.name(),
            "reference": reference,
            "comparison": comparison,
            "candidate": self.candidate.display().to_string(),
            "diff": self.diff.as_ref().map(|p| p.display().to_string()),
        })
    }
}

/// Compares `candidate` with the test's references and writes the candidate (and a difference
/// picture on a failure) to `run_dir/<test>/`.
///
/// # Errors
///
/// An unsafe test or backend name, an unreadable reference, or a failed artifact write.
pub fn review(
    project_root: &Path,
    run_dir: &Path,
    test: &str,
    backend: &str,
    candidate: &Picture,
    opts: &CompareOptions,
) -> Result<Review, String> {
    if !safe_component(test) || !safe_component(backend) {
        return Err(format!("`{test}` / `{backend}` cannot name a reference file"));
    }
    let out_dir = run_dir.join(test);
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let candidate_path = out_dir.join(format!("{backend}.candidate.png"));
    crate::atomic_write::write_atomic(&candidate_path, &candidate.to_png()?)?;
    let mut closest: Option<(PathBuf, Comparison)> = None;
    for path in find_references(project_root, test, backend) {
        let bytes = regia_agent::confined_fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let reference = Picture::from_png(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let cmp = compare(&reference, candidate, opts);
        if cmp.passed {
            return Ok(Review {
                test: test.to_owned(),
                backend: backend.to_owned(),
                verdict: Verdict::Passed(path),
                candidate: candidate_path,
                diff: None,
            });
        }
        // A reference of the candidate's size beats any of another size, whose count means nothing.
        if closest.as_ref().is_none_or(|(_, best)| {
            !cmp.size_mismatch && (best.size_mismatch || cmp.mismatched < best.mismatched)
        }) {
            closest = Some((path, cmp));
        }
    }
    let Some((path, cmp)) = closest else {
        return Ok(Review {
            test: test.to_owned(),
            backend: backend.to_owned(),
            verdict: Verdict::NeedsReview,
            candidate: candidate_path,
            diff: None,
        });
    };
    let diff = if cmp.size_mismatch {
        None
    } else {
        let diff_path = out_dir.join(format!("{backend}.diff.png"));
        crate::atomic_write::write_atomic(&diff_path, &diff_picture(candidate, &cmp).to_png()?)?;
        Some(diff_path)
    };
    Ok(Review {
        test: test.to_owned(),
        backend: backend.to_owned(),
        verdict: Verdict::Failed(path, cmp),
        candidate: candidate_path,
        diff,
    })
}

/// Stores `candidate` as `backend`'s reference of `test` (atomically). Answers the path.
///
/// # Errors
///
/// An unsafe name or a failed write.
pub fn accept(
    project_root: &Path,
    test: &str,
    backend: &str,
    candidate: &Picture,
) -> Result<PathBuf, String> {
    if !safe_component(test) || !safe_component(backend) {
        return Err(format!("`{test}` / `{backend}` cannot name a reference file"));
    }
    let path = reference_path(project_root, test, backend);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    crate::atomic_write::write_atomic(&path, &candidate.to_png()?)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    fn square(at: u32) -> Picture {
        let mut p = Picture::filled(64, 64, BLACK);
        for y in at..at + 4 {
            for x in at..at + 4 {
                p.set(x, y, WHITE);
            }
        }
        p
    }

    fn ramp(shift: u32) -> Picture {
        let mut p = Picture::filled(64, 64, BLACK);
        for y in 0..64 {
            for x in 0..64u32 {
                let v = (x.saturating_sub(shift) * 4) as u8;
                p.set(x, y, [v, v, v, 255]);
            }
        }
        p
    }

    #[test]
    fn identical_pictures_pass_every_preset() {
        let a = square(4);
        for preset in TolerancePreset::ALL {
            assert!(
                compare(&a, &a, &CompareOptions::preset(preset)).passed,
                "{preset:?}"
            );
        }
    }

    #[test]
    fn a_moved_object_fails_the_local_bound_while_the_global_bound_holds() {
        let opts = CompareOptions {
            preset: TolerancePreset::Custom,
            tolerance: Tolerance {
                channel: 2,
                local: 0.05,
                global: 0.01,
            },
            ..CompareOptions::default()
        };
        let cmp = compare(&square(4), &square(40), &opts);
        assert_eq!(cmp.mismatched, 32);
        assert!(cmp.global_ok, "{cmp:?}");
        assert!(!cmp.local_ok, "{cmp:?}");
        assert!(!cmp.passed);
        assert_eq!(cmp.worst_block, [0, 0]);
    }

    #[test]
    fn luminance_only_passes_a_hue_change_of_equal_brightness() {
        let reference = Picture::filled(32, 32, [128, 128, 128, 255]);
        let candidate = Picture::filled(32, 32, [160, 119, 124, 255]);
        let mut opts = CompareOptions::default();
        assert!(!compare(&reference, &candidate, &opts).passed);
        opts.luminance_only = true;
        assert!(compare(&reference, &candidate, &opts).passed);
    }

    #[test]
    fn allowing_a_one_pixel_shift_passes_a_picture_moved_by_one_pixel() {
        let mut opts = CompareOptions::default();
        assert!(!compare(&ramp(0), &ramp(1), &opts).passed);
        opts.allow_shift = true;
        let cmp = compare(&ramp(0), &ramp(1), &opts);
        assert!(cmp.passed, "{cmp:?}");
        // Two pixels of shift are still a failure.
        assert!(!compare(&ramp(0), &ramp(3), &opts).passed);
    }

    #[test]
    fn a_size_change_fails_without_comparing_pixels() {
        let cmp = compare(
            &Picture::filled(8, 8, BLACK),
            &Picture::filled(8, 9, BLACK),
            &CompareOptions::default(),
        );
        assert!(cmp.size_mismatch && !cmp.passed);
    }

    #[test]
    fn png_round_trip_keeps_the_pixels() {
        let p = square(10);
        let back = Picture::from_png(&p.to_png().expect("encodes")).expect("decodes");
        assert_eq!(back, p);
    }

    #[test]
    fn unsafe_names_never_reach_the_file_system() {
        for bad in ["", "..", "../x", "a/b", "a\\b", ".hidden", "c:"] {
            assert!(!safe_component(bad), "{bad}");
        }
        assert!(safe_component("door_opens"));
        assert!(safe_component("vulkan-amd"));
    }

    #[test]
    fn prf_16_needs_review_then_accept_then_pass_with_variant_and_fallback() {
        let root = regia_test_utils::unique_temp_dir("screenshot-review");
        let run = root.join("saved").join("test-runs").join("run-1");
        let shot = square(8);
        let opts = CompareOptions::default();
        let first = review(&root, &run, "door", "vulkan-amd", &shot, &opts).expect("reviews");
        assert_eq!(first.verdict, Verdict::NeedsReview);
        assert!(first.candidate.is_file(), "the candidate is in the run folder");
        // Accept: the reference is written and the same picture passes.
        let path = accept(&root, "door", "vulkan-amd", &shot).expect("accepts");
        assert_eq!(path, root.join("tests/screenshots/door/vulkan-amd.png"));
        let second = review(&root, &run, "door", "vulkan-amd", &shot, &opts).expect("reviews");
        assert_eq!(second.verdict, Verdict::Passed(path.clone()));
        // A moved object fails and leaves a difference picture.
        let moved = review(&root, &run, "door", "vulkan-amd", &square(40), &opts).expect("reviews");
        assert!(matches!(moved.verdict, Verdict::Failed(..)));
        assert!(moved.diff.as_ref().is_some_and(|d| d.is_file()));
        // A variant of the backend is accepted too.
        let variant = root.join("tests/screenshots/door/vulkan-amd.night.png");
        std::fs::write(&variant, square(40).to_png().expect("png")).expect("writes");
        let night = review(&root, &run, "door", "vulkan-amd", &square(40), &opts).expect("reviews");
        assert_eq!(night.verdict, Verdict::Passed(variant));
        // Another backend without references falls back to lavapipe's.
        assert!(matches!(
            review(&root, &run, "door", "metal-apple", &shot, &opts)
                .expect("reviews")
                .verdict,
            Verdict::NeedsReview
        ));
        accept(&root, "door", FALLBACK_BACKEND, &shot).expect("accepts");
        assert!(matches!(
            review(&root, &run, "door", "metal-apple", &shot, &opts)
                .expect("reviews")
                .verdict,
            Verdict::Passed(_)
        ));
        assert!(review(&root, &run, "../escape", "vulkan-amd", &shot, &opts).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A failing candidate is reported against the closest reference of its own size, whatever
    /// order the files come in, and gets a difference picture.
    #[test]
    fn a_reference_of_another_size_does_not_hide_the_closest_same_size_one() {
        let root = regia_test_utils::unique_temp_dir("screenshot-sizes");
        let run = root.join("run");
        let dir = root.join("tests/screenshots/door");
        std::fs::create_dir_all(&dir).expect("dir");
        let small = Picture::filled(32, 32, BLACK);
        for (name, picture) in [
            ("lavapipe.png", &small),
            ("lavapipe.v2.png", &square(8)),
            ("lavapipe.v3.png", &small),
        ] {
            std::fs::write(dir.join(name), picture.to_png().expect("png")).expect("writes");
        }
        let opts = CompareOptions::default();
        let out = review(&root, &run, "door", "lavapipe", &square(40), &opts).expect("reviews");
        let Verdict::Failed(path, cmp) = &out.verdict else {
            panic!("{:?}", out.verdict)
        };
        assert!(path.ends_with("lavapipe.v2.png"), "{}", path.display());
        assert!(!cmp.size_mismatch);
        assert!(out.diff.as_ref().is_some_and(|d| d.is_file()));
        let _ = std::fs::remove_dir_all(root);
    }
}
