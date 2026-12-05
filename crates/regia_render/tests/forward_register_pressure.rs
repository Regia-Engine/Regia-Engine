// SPDX-License-Identifier: MPL-2.0
//! Source guards for the forward shader's register-pressure rules (ADR-10804). They read
//! `lab_forward.wgsl` as text and need no GPU. Each rule kept registers live through the light
//! loops of every pixel when it was broken; the goldens cannot see that (the image is the same),
//! so these tests keep the source from drifting back.
//!
//! - `emitter_radiance_has_one_exit`: the fitted-emitter function returns only at its end (and in
//!   the Adreno trim branch). An early `return` makes the inliner keep the result in a variable of
//!   the caller, which the local-light loop then carries from one iteration to the next.
//! - `probe_depth_moments_read_the_probe_buffer`: the DDGI depth moments are read from
//!   `gi_probes` by row; a by-value `GiProbe` copy kept all 32 moments in registers.
//! - `skin_state_is_rebuilt_where_a_light_uses_it`: the skin kernel and per-channel normals are
//!   not carried as values through the lights (`skin_diffuse_falloff` builds them per light).

const FORWARD: &str = include_str!("../shaders/lab_forward.wgsl");

/// The text of the module-scope function `name`, from its `fn` line to its closing brace at
/// column 0.
fn function_body(source: &str, name: &str) -> String {
    let head = format!("\nfn {name}(");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("`fn {name}` not found in lab_forward.wgsl"));
    let rest = &source[start + 1..];
    let end = rest
        .find("\n}\n")
        .unwrap_or_else(|| panic!("`fn {name}` has no closing brace at column 0"));
    rest[..end + 2].to_string()
}

/// Lines of `body` that are a `return` statement (comments excluded).
fn return_lines(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("return ") || *line == "return;")
        .map(str::to_string)
        .collect()
}

#[test]
fn emitter_radiance_has_one_exit() {
    let body = function_body(FORWARD, "emitter_radiance");
    let returns = return_lines(&body);
    // The Adreno trim branch (`FORWARD_TRIM`, ADR-3145) and the single exit at the end.
    assert_eq!(
        returns.len(),
        2,
        "emitter_radiance must return once (plus the FORWARD_TRIM stub): {returns:?}"
    );
    assert!(
        returns
            .last()
            .is_some_and(|line| line.starts_with("return EmitterLight(total, diffuse_part)")),
        "the last return must be the single exit: {returns:?}"
    );
    let trim = body.find("#ifdef FORWARD_TRIM").expect("the FORWARD_TRIM branch");
    let other = body.find("#else").expect("the full branch");
    let first_return = body.find("return ").expect("a return");
    assert!(
        trim < first_return && first_return < other,
        "the only early return is the FORWARD_TRIM stub"
    );
}

#[test]
fn probe_depth_moments_read_the_probe_buffer() {
    let moment = function_body(FORWARD, "probe_moment");
    assert!(
        moment.starts_with("fn probe_moment(idx: u32,"),
        "probe_moment takes the probe index, not a GiProbe value: {moment}"
    );
    assert!(
        moment.contains("gi_probes[idx].depth_mean[row]") && moment.contains("gi_probes[idx].depth_msq[row]"),
        "probe_moment reads the row from the buffer: {moment}"
    );
    let moments = function_body(FORWARD, "depth_moments");
    assert!(
        moments.starts_with("fn depth_moments(idx: u32,"),
        "depth_moments takes the probe index: {moments}"
    );
    assert!(
        !FORWARD.contains("probe: GiProbe"),
        "no function takes a GiProbe by value (its depth arrays would be copied into registers)"
    );
}

#[test]
fn skin_state_is_rebuilt_where_a_light_uses_it() {
    let shade = function_body(FORWARD, "shade_forward");
    for carried in ["var sk1", "var skin_nr", "var skin_t "] {
        assert!(
            !shade.contains(carried),
            "shade_forward carries `{carried}` through the lights again (ADR-10804)"
        );
    }
    // The sun and the local lights each rebuild the falloff and the transmittance.
    assert_eq!(
        shade.matches("skin_diffuse_falloff(").count(),
        2,
        "falloff call sites"
    );
    assert_eq!(
        shade.matches("skin_transmitted(").count(),
        2,
        "transmittance call sites"
    );
}
