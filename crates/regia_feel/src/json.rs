// SPDX-License-Identifier: MPL-2.0
//! A minimal JSON writer for the report. Keys are written in the order the caller gives (the report
//! writes them sorted), numbers in Rust's shortest round-trip form, so the bytes depend only on the
//! values.

use crate::recording::push_number;

/// Appends `s` as a JSON string literal.
pub(crate) fn string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => {
                use std::fmt::Write as _;
                // Writing to a String cannot fail.
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Appends a number; JSON has no NaN or infinity, so those are `null`.
pub(crate) fn number(out: &mut String, v: f64) {
    if v.is_finite() {
        push_number(out, v);
    } else {
        out.push_str("null");
    }
}

/// Appends a number or `null`.
pub(crate) fn opt_number(out: &mut String, v: Option<f64>) {
    match v {
        Some(v) => number(out, v),
        None => out.push_str("null"),
    }
}

/// Writes an object one key at a time with two-space indentation.
pub(crate) struct Obj<'a> {
    out: &'a mut String,
    indent: usize,
    first: bool,
}

impl<'a> Obj<'a> {
    /// Opens an object at nesting depth `indent`.
    pub(crate) fn open(out: &'a mut String, indent: usize) -> Self {
        out.push('{');
        Self {
            out,
            indent,
            first: true,
        }
    }

    /// Starts member `key` and returns the buffer to write its value into.
    pub(crate) fn key(&mut self, key: &str) -> &mut String {
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
        self.out.push('\n');
        push_indent(self.out, self.indent + 1);
        string(self.out, key);
        self.out.push_str(": ");
        self.out
    }

    /// The nesting depth of this object's members.
    pub(crate) fn depth(&self) -> usize {
        self.indent + 1
    }

    /// Closes the object.
    pub(crate) fn close(self) {
        if !self.first {
            self.out.push('\n');
            push_indent(self.out, self.indent);
        }
        self.out.push('}');
    }
}

/// Appends an array whose items `item` writes, one per line.
pub(crate) fn array<T>(
    out: &mut String,
    indent: usize,
    items: &[T],
    mut item: impl FnMut(&mut String, usize, &T),
) {
    out.push('[');
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('\n');
        push_indent(out, indent + 1);
        item(out, indent + 1, x);
    }
    if !items.is_empty() {
        out.push('\n');
        push_indent(out, indent);
    }
    out.push(']');
}

fn push_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn strings_are_escaped() {
        let mut out = String::new();
        string(&mut out, "a\"b\\c\nd\u{1}é");
        assert_eq!(out, "\"a\\\"b\\\\c\\nd\\u0001é\"");
    }

    #[test]
    fn numbers_and_nulls() {
        let mut out = String::new();
        number(&mut out, 0.1);
        out.push(' ');
        number(&mut out, f64::NAN);
        out.push(' ');
        opt_number(&mut out, None);
        out.push(' ');
        number(&mut out, -0.0);
        assert_eq!(out, "0.1 null null -0");
    }

    #[test]
    fn nested_layout() {
        let mut out = String::new();
        let mut obj = Obj::open(&mut out, 0);
        obj.key("a").push('1');
        let depth = obj.depth();
        array(obj.key("b"), depth, &[1, 2], |o, _, x| o.push_str(&x.to_string()));
        array(obj.key("c"), depth, &[] as &[i32], |_, _, _| {});
        let inner = obj.key("d");
        Obj::open(inner, depth).close();
        obj.close();
        assert_eq!(
            out,
            "{\n  \"a\": 1,\n  \"b\": [\n    1,\n    2\n  ],\n  \"c\": [],\n  \"d\": {}\n}"
        );
    }
}
