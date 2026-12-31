// SPDX-License-Identifier: MPL-2.0
//! The detector against a tiny network written here, whose right answer is known: it finds the only
//! bright pixel of its input.

use super::*;

/// Input side of the tiny network, pixels.
const SIDE: usize = 16;
const ELEMENT_FLOAT: u64 = 1;
const ELEMENT_U8: u64 = 2;
const ELEMENT_I32: u64 = 6;
const ELEMENT_I64: u64 = 7;

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// One whole-number field of a protocol-buffer message.
fn number(field: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(&mut out, field << 3);
    varint(&mut out, value);
    out
}

/// One text, bytes or message field.
fn block(field: u64, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(&mut out, field << 3 | 2);
    varint(&mut out, body.len() as u64);
    out.extend_from_slice(body);
    out
}

fn value_info(name: &str, element: u64, shape: &[usize]) -> Vec<u8> {
    let dims: Vec<u8> = shape
        .iter()
        .flat_map(|d| block(1, &number(1, *d as u64)))
        .collect();
    let tensor = [number(1, element), block(2, &dims)].concat();
    [block(1, name.as_bytes()), block(2, &block(1, &tensor))].concat()
}

fn constant(name: &str, element: u64, shape: &[usize], raw: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = shape.iter().flat_map(|d| number(1, *d as u64)).collect();
    out.extend(number(2, element));
    out.extend(block(8, name.as_bytes()));
    out.extend(block(9, raw));
    out
}

fn node(kind: &str, inputs: &[&str], output: &str, attributes: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = inputs.iter().flat_map(|i| block(1, i.as_bytes())).collect();
    out.extend(block(2, output.as_bytes()));
    out.extend(block(3, output.as_bytes()));
    out.extend(block(4, kind.as_bytes()));
    out.extend_from_slice(attributes);
    out
}

/// An ONNX network: `picture -> float -> flat -> flat * weights + bias -> 1 x 1 x points x 3`.
///
/// With one white pixel on black, the weights add up to that pixel's row and column (the middle of
/// it, as a fraction of the side) and a score of 1. The bias moves point `k` right by `k / 100`.
fn bright_spot_network(element: u64, points: usize) -> Vec<u8> {
    let inputs = SIDE * SIDE * 3;
    let mut weights = Vec::new();
    for i in 0..inputs {
        let pixel = i / 3;
        let at = |cell: usize| (cell as f32 + 0.5) / SIDE as f32 / 765.0;
        for _ in 0..points {
            for w in [at(pixel / SIDE), at(pixel % SIDE), 1.0 / 765.0] {
                weights.extend(w.to_le_bytes());
            }
        }
    }
    let bias: Vec<u8> = (0..points)
        .flat_map(|k| [0.0, k as f32 / 100.0, 0.0])
        .flat_map(f32::to_le_bytes)
        .collect();
    let whole = |v: &[i64]| -> Vec<u8> { v.iter().flat_map(|v| v.to_le_bytes()).collect() };
    let cast_to_float = block(
        5,
        &[block(1, b"to"), number(3, ELEMENT_FLOAT), number(20, 2)].concat(),
    );
    let graph = [
        block(1, &node("Cast", &["picture"], "float", &cast_to_float)),
        block(1, &node("Reshape", &["float", "flat_shape"], "flat", &[])),
        block(1, &node("MatMul", &["flat", "weights"], "sum", &[])),
        block(1, &node("Add", &["sum", "bias"], "moved", &[])),
        block(1, &node("Reshape", &["moved", "out_shape"], "points", &[])),
        block(2, b"bright_spot"),
        block(
            5,
            &constant("weights", ELEMENT_FLOAT, &[inputs, points * 3], &weights),
        ),
        block(5, &constant("bias", ELEMENT_FLOAT, &[1, points * 3], &bias)),
        block(
            5,
            &constant("flat_shape", ELEMENT_I64, &[2], &whole(&[1, inputs as i64])),
        ),
        block(
            5,
            &constant("out_shape", ELEMENT_I64, &[4], &whole(&[1, 1, points as i64, 3])),
        ),
        block(11, &value_info("picture", element, &[1, SIDE, SIDE, 3])),
        block(12, &value_info("points", ELEMENT_FLOAT, &[1, 1, points, 3])),
    ]
    .concat();
    // Model: format version 8, operator set 13, the graph.
    [number(1, 8), block(8, &number(2, 13)), block(7, &graph)].concat()
}

/// A black picture with one white rectangle.
fn picture(size: [usize; 2], from: [usize; 2], to: [usize; 2]) -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..size[1] {
        for x in 0..size[0] {
            let lit = (from[0]..to[0]).contains(&x) && (from[1]..to[1]).contains(&y);
            out.extend([[0, 0, 0, 255], [255; 4]][usize::from(lit)]);
        }
    }
    out
}

#[test]
fn network_points_come_back_in_picture_pixels() {
    // 64 x 32 into 16 x 16: a quarter of the size, with four black rows above and below. The white
    // square covers input pixel (12, 5), whose middle is picture pixel (50, 6).
    let lit = picture([64, 32], [48, 4], [52, 8]);
    for element in [ELEMENT_FLOAT, ELEMENT_I32, ELEMENT_U8] {
        let network = PoseNetwork::from_bytes(&bright_spot_network(element, KEYPOINTS)).unwrap();
        let person = network.find(&lit, 64, 32).unwrap();
        for (k, point) in person.points.iter().enumerate() {
            let x = 50.0 + 64.0 * k as f64 / 100.0;
            assert!(
                (point.x - x).abs() < 0.05,
                "element {element} point {k}: {point:?}"
            );
            assert!(
                (point.y - 6.0).abs() < 0.05,
                "element {element} point {k}: {point:?}"
            );
            assert!(
                (point.confidence - 1.0).abs() < 1e-3,
                "element {element}: {point:?}"
            );
        }
    }
}

#[test]
fn a_point_outside_the_picture_was_not_seen() {
    let network = PoseNetwork::from_bytes(&bright_spot_network(ELEMENT_FLOAT, KEYPOINTS)).unwrap();
    // The last column: point 16 is pushed 0.16 of the side further, past the right edge.
    let person = network
        .find(&picture([16, 16], [15, 8], [16, 9]), 16, 16)
        .unwrap();
    assert!(person.points[0].confidence > 0.99);
    assert_eq!(person.points[16].confidence, 0.0);
    assert!(person.points[16].x <= 16.0);
}

#[test]
fn files_that_are_not_a_pose_network_are_refused() {
    assert!(matches!(
        PoseNetwork::from_bytes(b"not a network"),
        Err(MocapError::Detector(_))
    ));
    let five = PoseNetwork::from_bytes(&bright_spot_network(ELEMENT_FLOAT, 5)).unwrap();
    let error = five.find(&picture([16, 16], [3, 3], [4, 4]), 16, 16).unwrap_err();
    assert_eq!(error.code(), "mocap_detector", "{error}");
}

#[test]
fn a_video_gives_one_frame_of_points_per_picture() {
    let folder = regia_test_utils::TempDir::new("mocap-video");
    let path = folder.join("pattern.webm");
    std::fs::write(
        &path,
        regia_media::mux::PatternClip::new(64, 48, 10, 25).to_webm(),
    )
    .unwrap();
    let mut video = VideoPoses::open(&path, &bright_spot_network(ELEMENT_U8, KEYPOINTS)).unwrap();
    assert_eq!(video.info().image_size, [64.0, 48.0]);
    let mut times = Vec::new();
    while let Some(frame) = video.next_frame().unwrap() {
        assert_eq!(frame.people.len(), 1);
        times.push(frame.time);
    }
    assert_eq!(times.len(), 10);
    for (k, time) in times.iter().enumerate() {
        // Matroska times are whole milliseconds.
        assert!((time - k as f64 / 25.0).abs() < 1.5e-3, "picture {k}: {time}");
    }

    std::fs::write(&path, b"not a video").unwrap();
    let error = VideoPoses::open(&path, &bright_spot_network(ELEMENT_U8, KEYPOINTS)).unwrap_err();
    assert_eq!(error.code(), "mocap_video", "{error}");
    let error = VideoPoses::open(&folder.join("none.webm"), &[]).unwrap_err();
    assert_eq!(error.code(), "mocap_detector", "{error}");
}
