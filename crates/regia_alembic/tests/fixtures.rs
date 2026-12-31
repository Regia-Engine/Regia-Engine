// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// examples/{points,points_edge_cases,empty}.rs
// (https://github.com/Algebraic-UG/alembic_rust). Copyright (c) 2026 Algebraic UG. Changed for Regia Engine.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Archives with the content of the source project's examples have the structure it expects of them. Its listings in
//! `tests/fixtures` show what the reference tools print for such files.
#![allow(clippy::unwrap_used)]

mod common;

use std::fmt::Write;

use common::{Reader, open, write};
use regia_alembic::{
    AttributeValues, GeomParam, GeomScope, ObjectId, PointsSample, Property, PropertyKind, TimeSamplingId,
};

const CORNERS: [[f32; 3]; 4] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

fn varying<T>(values: Vec<T>) -> GeomParam<T> {
    GeomParam {
        scope: GeomScope::Varying,
        values,
        indices: None,
    }
}

fn floats(name: &str, values: &[f32]) -> (String, AttributeValues) {
    (name.to_owned(), AttributeValues::Float(varying(values.to_vec())))
}

fn vectors(name: &str, values: &[[f32; 3]]) -> (String, AttributeValues) {
    (name.to_owned(), AttributeValues::Float3(varying(values.to_vec())))
}

fn point_archive(objects: &[(&str, PointsSample)]) -> Vec<u8> {
    write(|archive| {
        for (name, sample) in objects {
            let id = archive
                .add_points(ObjectId::ROOT, name, TimeSamplingId::STATIC)
                .unwrap();
            archive.write_points(id, sample).unwrap();
        }
    })
}

/// Lists the objects and properties in the form of the expected listings.
fn listing(archive: &mut Reader) -> String {
    let mut text = String::new();
    let objects: Vec<ObjectId> = archive.objects().skip(1).map(|(id, _)| id).collect();
    for id in objects {
        writeln!(text, "Object name={}", archive.path(id)).unwrap();
        let mut lines = Vec::new();
        for property in archive.object(id).unwrap().properties() {
            list(property, &mut Vec::new(), &mut lines);
        }
        for (path, line) in lines {
            text.push_str(&line);
            if !path.is_empty() {
                let path: Vec<&str> = path.iter().map(String::as_str).collect();
                let elements = archive.element_count(id, &path, 0).unwrap();
                let object = archive.object(id).unwrap();
                let extent = scalar_extent(object.properties(), &path);
                write!(text, ";arraysize={};numsamps=1", elements * extent).unwrap();
            }
            text.push('\n');
        }
    }
    text
}

/// The listings count the components of a scalar and the elements of an array.
fn scalar_extent(properties: &[Property], path: &[&str]) -> usize {
    let property = properties
        .iter()
        .find(|property| property.name() == path[0])
        .unwrap();
    match property.kind() {
        PropertyKind::Compound => scalar_extent(property.children(), &path[1..]),
        PropertyKind::Scalar => usize::from(property.data_type().unwrap().extent),
        PropertyKind::Array => 1,
    }
}

/// Appends the line of a property and its children. The path is empty for compounds.
fn list(property: &Property, path: &mut Vec<String>, lines: &mut Vec<(Vec<String>, String)>) {
    path.push(property.name().to_owned());
    let indent = "  ".repeat(path.len());
    let name = property.name();
    let entry = |key| property.metadata().get(key).unwrap_or_default();
    match property.data_type() {
        None => {
            let line = format!("{indent}CompoundProperty name={name};schema={}", entry("schema"));
            lines.push((Vec::new(), line));
            for child in property.children() {
                list(child, path, lines);
            }
        }
        Some(data_type) => {
            assert_eq!(property.sample_count(), 1);
            let mut type_name = data_type.pod.name().to_owned();
            if data_type.extent > 1 {
                write!(type_name, "[{}]", data_type.extent).unwrap();
            }
            let line = format!(
                "{indent}{:?}Property name={name};interpretation={};datatype={type_name}",
                property.kind(),
                entry("interpretation"),
            );
            lines.push((path.clone(), line));
        }
    }
    path.pop();
}

/// The expected listing without the lines about the file.
fn objects_of(expected: &str) -> &str {
    expected
        .find("Object name=")
        .map_or("", |start| &expected[start..])
}

#[test]
fn points_example_has_the_expected_structure() {
    let particles = PointsSample {
        positions: CORNERS.to_vec(),
        velocities: Some(vec![[0.0, 1.0, 0.0]; 4]),
        widths: Some(varying(vec![0.1, 0.2, 0.3, 0.4])),
        attributes: vec![
            vectors("Cd", &[[1.0, 0.0, 0.0]; 4]),
            vectors("N", &[[0.0, 0.0, 1.0]; 4]),
            vectors("rest", &CORNERS),
            (
                "uv".to_owned(),
                AttributeValues::Float2(varying(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]])),
            ),
            floats("temperature", &[20.0, 21.0, 22.0, 23.0]),
        ],
        ..PointsSample::default()
    };
    let debris = PointsSample {
        positions: vec![[5.0; 3], [6.0; 3]],
        attributes: vec![floats("mass", &[1.0, 2.0])],
        ..PointsSample::default()
    };
    let positions_only = PointsSample {
        positions: CORNERS.to_vec(),
        ..PointsSample::default()
    };
    let mut archive = open(point_archive(&[
        ("particles", particles),
        ("debris", debris),
        ("positions_only", positions_only),
    ]));
    let expected = include_str!("fixtures/points.txt");
    assert_eq!(listing(&mut archive).trim_end(), objects_of(expected).trim_end());
}

#[test]
fn edge_cases_have_the_expected_structure() {
    let no_points = PointsSample {
        velocities: Some(Vec::new()),
        widths: Some(varying(Vec::new())),
        attributes: vec![vectors("Cd", &[])],
        ..PointsSample::default()
    };
    let one_point = PointsSample {
        positions: vec![[1.0, 2.0, 3.0]],
        widths: Some(varying(vec![0.5])),
        attributes: vec![vectors("Cd", &[[0.0, 1.0, 0.0]])],
        ..PointsSample::default()
    };
    let long_name = "a".repeat(300);
    let long_named = PointsSample {
        positions: vec![[0.0; 3]; 2],
        attributes: vec![floats(&long_name, &[1.0, 2.0])],
        ..PointsSample::default()
    };
    let mut archive = open(point_archive(&[
        ("no_points", no_points),
        ("one_point", one_point),
        (&long_name, long_named),
    ]));
    let expected = include_str!("fixtures/points_edge_cases.txt");
    assert_eq!(listing(&mut archive).trim_end(), objects_of(expected).trim_end());
}

#[test]
fn an_empty_archive_has_no_objects() {
    let mut archive = open(write(|_| {}));
    assert_eq!(
        listing(&mut archive),
        objects_of(include_str!("fixtures/empty.txt"))
    );
}
