// SPDX-License-Identifier: MPL-2.0
//! Plain 3DGS PLY records, using the shared bounded Stanford PLY reader.
use super::{Body, PlyEncoding, PlyError, PlyLimits, PropKind, parse_header};
use regia_asset::gaussian_splats::{GaussianSplat, MAX_SPLATS, SplatAsset};

/// Recognizes 3DGS fields without interpreting ordinary mesh PLY files as captures.
/// Malformed PLY headers are returned as errors.
pub fn is_gaussian_ply(bytes: &[u8]) -> Result<bool, PlyError> {
    let header = parse_header(bytes, &PlyLimits::default())?;
    Ok(header.elements.iter().any(|e| {
        e.name == "vertex"
            && e.props.iter().any(|p| p.name == "scale_0")
            && e.props.iter().any(|p| p.name == "f_dc_0")
    }))
}

/// Imports ASCII, binary little-endian or binary big-endian plain 3DGS PLY.
/// Positions stay in the source coordinate system. Log scales become positive
/// deviations, logit opacity becomes alpha, and WXYZ rotations become unit XYZW.
/// SH coefficients are converted from channel-major PLY to RGB-interleaved records.
///
/// # Errors
/// Rejects compressed/list properties, missing fields, incomplete SH bands,
/// duplicate properties, invalid records, excessive counts, truncation and trailing data.
#[tracing::instrument(skip_all)]
pub fn import_gaussian_ply(bytes: &[u8]) -> Result<SplatAsset, PlyError> {
    let bad = |message: &str| PlyError::Parse(message.into());
    if bytes.len() > 512 * 1024 * 1024 {
        return Err(PlyError::Limit("splat source exceeds 512 MiB".into()));
    }
    let limits = PlyLimits {
        max_vertices: MAX_SPLATS,
        max_header_items: 128,
        ..Default::default()
    };
    let header = parse_header(bytes, &limits)?;
    if header.elements.len() != 1 || header.elements[0].name != "vertex" {
        return Err(bad("plain 3DGS requires one vertex element"));
    }
    let e = &header.elements[0];
    if e.count > MAX_SPLATS as u64 {
        return Err(PlyError::Limit("too many splats".into()));
    }
    let mut names = std::collections::BTreeSet::new();
    for p in &e.props {
        if !names.insert(p.name.as_str()) || !matches!(p.kind, PropKind::Scalar(_)) {
            return Err(bad("duplicate or list splat property"));
        }
    }
    let required = [
        "x", "y", "z", "scale_0", "scale_1", "scale_2", "rot_0", "rot_1", "rot_2", "rot_3", "opacity",
        "f_dc_0", "f_dc_1", "f_dc_2",
    ];
    for name in required {
        if !names.contains(name) {
            return Err(bad("missing 3DGS property"));
        }
    }
    let rest = names.iter().filter(|n| n.starts_with("f_rest_")).count();
    let degree = match rest {
        0 => 0,
        9 => 1,
        24 => 2,
        45 => 3,
        _ => return Err(bad("unsupported or incomplete SH band")),
    };
    for i in 0..rest {
        if !names.contains(format!("f_rest_{i}").as_str()) {
            return Err(bad("noncontiguous SH properties"));
        }
    }
    let mut body = Body {
        data: &bytes[header.body..],
        pos: 0,
        encoding: header.encoding,
    };
    let mut records = Vec::with_capacity((e.count as usize).min(4096));
    let mut values = vec![0.0f32; e.props.len()];
    let index = |name: &str| {
        e.props
            .iter()
            .position(|p| p.name == name)
            .ok_or_else(|| bad("missing splat property"))
    };
    let pos = [index("x")?, index("y")?, index("z")?];
    let scale = [index("scale_0")?, index("scale_1")?, index("scale_2")?];
    let rotation = [index("rot_1")?, index("rot_2")?, index("rot_3")?, index("rot_0")?];
    let dc = [index("f_dc_0")?, index("f_dc_1")?, index("f_dc_2")?];
    let opacity = index("opacity")?;
    let sh_indices = (0..rest)
        .map(|i| index(&format!("f_rest_{i}")))
        .collect::<Result<Vec<_>, _>>()?;
    for _ in 0..e.count {
        for (v, p) in values.iter_mut().zip(&e.props) {
            let PropKind::Scalar(ty) = p.kind else {
                return Err(bad("list splat property"));
            };
            *v = body.scalar(ty)? as f32;
            if !v.is_finite() {
                return Err(bad("nonfinite splat property"));
            }
        }
        let mut s = GaussianSplat {
            position: pos.map(|i| values[i]),
            scale: scale.map(|i| values[i].exp()),
            rotation: rotation.map(|i| values[i]),
            opacity: 1.0 / (1.0 + (-values[opacity]).exp()),
            ..Default::default()
        };
        let length = s.rotation.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !length.is_finite() || length < 1e-12 {
            return Err(bad("invalid splat rotation"));
        }
        s.rotation = s.rotation.map(|v| v / length);
        s.sh[0] = dc.map(|i| values[i]);
        let per_channel = rest / 3;
        for (i, coeff) in s.sh.iter_mut().skip(1).take(per_channel).enumerate() {
            for (channel, value) in coeff.iter_mut().enumerate() {
                *value = values[sh_indices[channel * per_channel + i]];
            }
        }
        records.push(s);
    }
    let tail = &body.data[body.pos..];
    if (header.encoding == PlyEncoding::Ascii && tail.iter().any(|b| !b.is_ascii_whitespace()))
        || (header.encoding != PlyEncoding::Ascii && !tail.is_empty())
    {
        return Err(bad("trailing splat data"));
    }
    SplatAsset::new(degree, records).map_err(|e| PlyError::Parse(e.to_string()))
}

/// A small plain 3DGS file for deterministic importer fuzzing.
#[must_use]
pub fn fuzz_fixture() -> Vec<u8> {
    let fields = [
        "x", "y", "z", "scale_0", "scale_1", "scale_2", "rot_0", "rot_1", "rot_2", "rot_3", "opacity",
        "f_dc_0", "f_dc_1", "f_dc_2",
    ];
    let mut text = String::from("ply\nformat ascii 1.0\nelement vertex 1\n");
    for field in fields {
        text.push_str(&format!("property float {field}\n"));
    }
    text.push_str("end_header\n0 0 -2 -2 -2 -2 1 0 0 0 0 0.1 0.2 0.3\n");
    text.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plain_mesh_custom_scale_property_is_not_a_capture() {
        let mesh = b"ply\nformat ascii 1.0\nelement vertex 0\nproperty float x\nproperty float y\nproperty float z\nproperty float scale_0\nend_header\n";
        assert!(!is_gaussian_ply(mesh).expect("mesh header"));
        assert!(is_gaussian_ply(&fuzz_fixture()).expect("capture header"));
    }
    fn fixture(binary: bool) -> Vec<u8> {
        let format = if binary { "binary_little_endian" } else { "ascii" };
        let mut out = format!("ply\nformat {format} 1.0\nelement vertex 1\n").into_bytes();
        for name in [
            "x", "y", "z", "scale_0", "scale_1", "scale_2", "rot_0", "rot_1", "rot_2", "rot_3", "opacity",
            "f_dc_0", "f_dc_1", "f_dc_2",
        ] {
            out.extend_from_slice(format!("property float {name}\n").as_bytes());
        }
        out.extend_from_slice(b"end_header\n");
        let values = [
            1.0f32, 2.0, -3.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.1, 0.2, 0.3,
        ];
        for v in values {
            if binary {
                out.extend_from_slice(&v.to_le_bytes());
            } else {
                out.extend_from_slice(format!("{v} ").as_bytes());
            }
        }
        out
    }
    #[test]
    fn plain_ply_encodings_agree_and_cook_exactly() {
        let a = import_gaussian_ply(&fixture(false)).expect("valid test fixture");
        let b = import_gaussian_ply(&fixture(true)).expect("valid test fixture");
        assert_eq!(a, b);
        assert_eq!(a.splats()[0].scale, [1.0; 3]);
        assert_eq!(a.splats()[0].rotation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(a.splats()[0].opacity, 0.5);
        assert_eq!(
            SplatAsset::decode(&a.encode().expect("valid test fixture")).expect("valid test fixture"),
            a
        );
        let bytes = fixture(true);
        for n in 0..bytes.len() {
            assert!(import_gaussian_ply(&bytes[..n]).is_err());
        }
    }
    #[test]
    fn invalid_splat_fields_are_not_dropped_silently() {
        let bytes = fixture(false);
        let text = std::str::from_utf8(&bytes).expect("valid test fixture");
        for bad in [
            text.replace("element vertex 1", "element vertex 4294967295"),
            text.replace("property float x", "property float x\nproperty float x"),
            text.replace("f_dc_2", "f_dc_4"),
            text.replace("1 2 -3", "NaN 2 -3"),
        ] {
            assert!(import_gaussian_ply(bad.as_bytes()).is_err());
        }
    }
}
