// SPDX-License-Identifier: MPL-2.0
//! USDA text: indentation, numbers, arrays, time samples, quoted strings and prim names.

use std::collections::HashSet;

/// A 4x4 matrix as glTF stores it: `matrix[column][row]`, translation in column 3.
///
/// USDA's `matrix4d` is row-vector, so each written row is that glTF column and the translation
/// sits in the last row.
pub(super) type Matrix = [[f32; 4]; 4];

pub(super) const IDENTITY: Matrix = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

pub(super) fn push_line(out: &mut String, indent: usize, text: &str) {
    push_indent(out, indent);
    out.push_str(text);
    out.push('\n');
}

pub(super) fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push_str("    ");
    }
}

/// Writes the shortest text that reads back as `value`; negative zero is written as `0`.
pub(super) fn push_f32(out: &mut String, value: f32) {
    let _ = std::fmt::Write::write_fmt(out, format_args!("{}", value + 0.0));
}

/// `(a, b, c)` for any number of components.
pub(super) fn push_tuple(out: &mut String, values: &[f32]) {
    out.push('(');
    push_joined(out, values, |out, value| push_f32(out, *value));
    out.push(')');
}

/// A glTF quaternion (x, y, z, w) in USDA's (w, x, y, z) order.
pub(super) fn push_quat(out: &mut String, value: &[f32]) {
    match value {
        [x, y, z, w] => push_tuple(out, &[*w, *x, *y, *z]),
        _ => push_tuple(out, value),
    }
}

pub(super) fn push_matrix(out: &mut String, matrix: &Matrix) {
    out.push_str("( ");
    push_joined(out, matrix, |out, row| push_tuple(out, row));
    out.push_str(" )");
}

/// `[a, b]` with each item written by `push`.
pub(super) fn push_list<T>(out: &mut String, items: &[T], push: impl FnMut(&mut String, &T)) {
    out.push('[');
    push_joined(out, items, push);
    out.push(']');
}

fn push_joined<T>(out: &mut String, items: &[T], mut push: impl FnMut(&mut String, &T)) {
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        push(out, item);
    }
}

/// A double-quoted USDA string. Control characters become spaces.
pub(super) fn push_quoted(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ch if ch.is_control() => out.push(' '),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// `decl = <value>` on one line, the value written by `push`.
pub(super) fn write_value(out: &mut String, indent: usize, decl: &str, push: impl FnOnce(&mut String)) {
    push_indent(out, indent);
    out.push_str(decl);
    out.push_str(" = ");
    push(out);
    out.push('\n');
}

pub(super) fn write_f32(out: &mut String, indent: usize, decl: &str, value: f32) {
    write_value(out, indent, decl, |out| push_f32(out, value));
}

pub(super) fn write_tuple(out: &mut String, indent: usize, decl: &str, values: &[f32]) {
    write_value(out, indent, decl, |out| push_tuple(out, values));
}

/// A token or string array. Every item is quoted.
pub(super) fn write_tokens<S: AsRef<str>>(out: &mut String, indent: usize, decl: &str, items: &[S]) {
    write_value(out, indent, decl, |out| {
        push_list(out, items, |out, item| push_quoted(out, item.as_ref()));
    });
}

pub(super) fn write_matrices(out: &mut String, indent: usize, decl: &str, items: &[Matrix]) {
    write_value(out, indent, decl, |out| push_list(out, items, push_matrix));
}

/// An array of points, vectors or UVs, with its `interpolation` when it is a primvar.
pub(super) fn write_vectors<const N: usize>(
    out: &mut String,
    indent: usize,
    decl: &str,
    values: &[[f32; N]],
    interpolation: Option<&str>,
) {
    write_value(out, indent, decl, |out| {
        push_list(out, values, |out, value| push_tuple(out, value));
        if let Some(interpolation) = interpolation {
            out.push_str(" (\n");
            push_line(out, indent + 1, &format!("interpolation = \"{interpolation}\""));
            push_indent(out, indent);
            out.push(')');
        }
    });
}

pub(super) fn push_int(out: &mut String, value: &i32) {
    let _ = std::fmt::Write::write_fmt(out, format_args!("{value}"));
}

pub(super) fn write_ints(out: &mut String, indent: usize, decl: &str, values: &[i32]) {
    write_value(out, indent, decl, |out| push_list(out, values, push_int));
}

/// `decl.timeSamples = { time: value, ... }`, one sample to a line.
pub(super) fn write_samples<T>(
    out: &mut String,
    indent: usize,
    decl: &str,
    samples: &[(f32, T)],
    mut push: impl FnMut(&mut String, &T),
) {
    push_line(out, indent, &format!("{decl}.timeSamples = {{"));
    for (time, value) in samples {
        push_indent(out, indent + 1);
        push_f32(out, *time);
        out.push_str(": ");
        push(out, value);
        out.push_str(",\n");
    }
    push_line(out, indent, "}");
}

/// Opens a prim: `def Kind "name"`, the schemas applied to it, and the brace.
pub(super) fn open_prim(out: &mut String, indent: usize, kind: &str, name: &str, schemas: &[&str]) {
    if schemas.is_empty() {
        push_line(out, indent, &format!("def {kind} \"{name}\""));
    } else {
        push_line(out, indent, &format!("def {kind} \"{name}\" ("));
        write_tokens(out, indent + 1, "prepend apiSchemas", schemas);
        push_line(out, indent, ")");
    }
    push_line(out, indent, "{");
}

/// `raw` as a prim name that is not in `used` yet, and records it there.
pub(super) fn unique_name(raw: &str, fallback: &str, used: &mut HashSet<String>) -> String {
    let base = sanitize(raw, fallback);
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2_u64;
    loop {
        let candidate = format!("{base}_{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn sanitize(raw: &str, fallback: &str) -> String {
    let source = if raw.is_empty() { fallback } else { raw };
    let mut out: String = source
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if out.as_bytes().first().is_none_or(u8::is_ascii_digit) {
        out.insert(0, '_');
    }
    out
}
