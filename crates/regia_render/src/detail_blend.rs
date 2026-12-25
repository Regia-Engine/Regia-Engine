// SPDX-License-Identifier: MPL-2.0
//! Weights for the second detail set and the triplanar cliff blend (ADR-16444).
//!
//! The hard-surface shader (`shaders/lab_forward.wgsl`, `detail_axis_weight`) evaluates the
//! same expressions. The operation order is the text of each function: a disabled axis returns
//! before any division, a non-positive width is a step, and a positive width is Hermite
//! smoothstep on `(value - start) / width`.

/// Slope from horizontal, radians, of a unit normal's up component.
///
/// `acos(|ny|)`: a flat face (`|ny| = 1`) is 0 and a vertical face (`ny = 0`) is π/2.
/// A non-finite component is treated as flat (0). `|ny|` is clamped to `0..=1` before `acos`.
#[must_use]
pub fn slope_from_horizontal(normal_y: f32) -> f32 {
    if !normal_y.is_finite() {
        return 0.0;
    }
    normal_y.abs().clamp(0.0, 1.0).acos()
}

/// One blend axis. `start == 0` and `width == 0` leaves the axis at 1 (authored "off").
///
/// Otherwise a non-positive `width` is a step: 1 when `value >= start`, else 0. A positive
/// `width` is `t² (3 − 2t)` with `t = clamp((value − start) / width, 0, 1)`. A non-finite
/// input leaves the axis at 1.
#[must_use]
pub fn detail_axis_weight(value: f32, start: f32, width: f32) -> f32 {
    if start == 0.0 && width == 0.0 {
        return 1.0;
    }
    if !value.is_finite() || !start.is_finite() || !width.is_finite() {
        return 1.0;
    }
    if width <= 0.0 {
        return if value >= start { 1.0 } else { 0.0 };
    }
    let t = ((value - start) / width).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Weight of the second detail set: the product of the slope axis and the height axis.
///
/// Both scale components `0`, or a non-finite scale, forces the weight to 0 and the shader
/// does not sample that set. The axes use [`detail_axis_weight`].
#[must_use]
pub fn detail_set_b_weight(
    slope: f32,
    height: f32,
    slope_start: f32,
    slope_width: f32,
    height_start: f32,
    height_width: f32,
    uv_scale_b: [f32; 2],
) -> f32 {
    if !uv_scale_b[0].is_finite() || !uv_scale_b[1].is_finite() {
        return 0.0;
    }
    if uv_scale_b[0] == 0.0 && uv_scale_b[1] == 0.0 {
        return 0.0;
    }
    detail_axis_weight(slope, slope_start, slope_width)
        * detail_axis_weight(height, height_start, height_width)
}

/// How far a world-projected detail sample has blended from planar to triplanar.
///
/// `0` keeps the planar projection. The packed default (`start == 0` and `width == 0`, which
/// is what an unauthored π/2 threshold stores) and any `start` at or above π/2 stay at 0.
/// Otherwise the result is [`detail_axis_weight`] of the slope.
#[must_use]
pub fn triplanar_amount(slope: f32, start: f32, width: f32) -> f32 {
    if (start == 0.0 && width == 0.0) || start >= std::f32::consts::FRAC_PI_2 {
        return 0.0;
    }
    detail_axis_weight(slope, start, width)
}

/// Geiss blend weights: `|N| / (|Nx| + |Ny| + |Nz|)`, in `(yz, xz, xy)` order.
///
/// A zero-length normal returns equal thirds. Non-finite components are treated as 0.
#[must_use]
pub fn triplanar_weights(normal: [f32; 3]) -> [f32; 3] {
    let a = normal.map(|c| if c.is_finite() { c.abs() } else { 0.0 });
    let sum = a[0] + a[1] + a[2];
    if sum <= 1e-8 {
        return [1.0 / 3.0; 3];
    }
    [a[0] / sum, a[1] / sum, a[2] / sum]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disabled_axis_stays_at_one_and_a_step_is_sharp() {
        assert_eq!(detail_axis_weight(0.0, 0.0, 0.0), 1.0);
        assert_eq!(detail_axis_weight(4.0, 0.0, 0.0), 1.0);
        assert_eq!(detail_axis_weight(0.4, 0.5, 0.0), 0.0);
        assert_eq!(detail_axis_weight(0.5, 0.5, 0.0), 1.0);
        assert_eq!(detail_axis_weight(f32::NAN, 0.2, 0.1), 1.0);
    }

    #[test]
    fn smoothstep_is_hermite_between_the_authored_ends() {
        let mid = detail_axis_weight(1.0, 0.0, 2.0);
        assert!((mid - 0.5).abs() < 1e-6, "{mid}");
        assert_eq!(detail_axis_weight(-1.0, 0.0, 2.0), 0.0);
        assert_eq!(detail_axis_weight(3.0, 0.0, 2.0), 1.0);
        // t = 0.25 → 0.25² * (3 − 0.5) = 0.15625.
        let q = detail_axis_weight(0.5, 0.0, 2.0);
        assert!((q - 0.15625).abs() < 1e-6, "{q}");
    }

    #[test]
    fn the_second_set_is_off_until_its_scale_is_authored() {
        assert_eq!(detail_set_b_weight(1.0, 2.0, 0.0, 0.0, 0.0, 0.0, [0.0, 0.0]), 0.0);
        assert_eq!(detail_set_b_weight(1.0, 2.0, 0.0, 0.0, 0.0, 0.0, [0.0, 2.0]), 1.0);
        let w = detail_set_b_weight(1.0, 0.0, 0.0, 2.0, 0.0, 0.0, [1.0, 1.0]);
        assert!((w - 0.5).abs() < 1e-6, "{w}");
        assert_eq!(
            detail_set_b_weight(1.0, 2.0, 0.0, 0.0, 0.0, 0.0, [f32::NAN, 1.0]),
            0.0
        );
    }

    #[test]
    fn triplanar_stays_off_at_the_default_and_tracks_the_slope() {
        assert_eq!(triplanar_amount(1.0, 0.0, 0.0), 0.0);
        assert_eq!(triplanar_amount(1.0, std::f32::consts::FRAC_PI_2, 0.1), 0.0);
        assert_eq!(triplanar_amount(0.4, 0.5, 0.0), 0.0);
        assert_eq!(triplanar_amount(0.5, 0.5, 0.0), 1.0);
        let mid = triplanar_amount(1.0, 0.0, 2.0);
        assert!((mid - 0.5).abs() < 1e-6, "{mid}");
    }

    #[test]
    fn slope_and_geiss_weights_match_the_axis_lengths() {
        assert!((slope_from_horizontal(1.0)).abs() < 1e-6);
        assert!((slope_from_horizontal(0.0) - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert_eq!(slope_from_horizontal(f32::NAN), 0.0);
        let w = triplanar_weights([0.0, 1.0, 0.0]);
        assert!((w[1] - 1.0).abs() < 1e-6 && w[0].abs() < 1e-6 && w[2].abs() < 1e-6);
        let even = triplanar_weights([1.0, -1.0, 1.0]);
        assert!((even[0] - 1.0 / 3.0).abs() < 1e-6);
        assert_eq!(triplanar_weights([0.0, 0.0, 0.0]), [1.0 / 3.0; 3]);
    }

    #[test]
    fn the_forward_shader_spells_the_same_axis_rule() {
        let src = include_str!("../shaders/lab_forward.wgsl");
        assert!(src.contains("fn detail_axis_weight"), "shader helper missing");
        assert!(src.contains("t * t * (3.0 - 2.0 * t)"), "smoothstep polynomial");
        assert!(src.contains("start == 0.0 && width == 0.0"), "disabled axis");
    }
}
