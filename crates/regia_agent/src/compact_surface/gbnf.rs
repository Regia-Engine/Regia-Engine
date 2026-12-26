// SPDX-License-Identifier: MPL-2.0
//! GBNF export of one compact act, and a matcher that interprets that grammar text.
//!
//! The dialect is the one documented for llama.cpp grammars: rules, `|`, juxtaposition,
//! quoted terminals, character classes, `*`, `+`, `?` and groups. The matcher does not share
//! the act parser. It only accepts an input when `root` consumes every byte.

use std::collections::BTreeMap;

/// Inputs longer than this are rejected without a match.
pub const MAX_GRAMMAR_INPUT: usize = 8192;

/// A grammar the matcher cannot run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GbnfError {
    /// Two rules use the same name.
    DuplicateRule,
    /// The grammar has no `root` rule.
    NoRoot,
    /// A rule body, string or character class is not valid GBNF.
    BadGrammar,
    /// Matching exceeded the work limit.
    Limit,
}

#[derive(Clone, Debug)]
enum Expr {
    Lit(String),
    Class {
        negated: bool,
        bits: [u64; 4],
    },
    Ref(String),
    Seq(Vec<Expr>),
    Alt(Vec<Expr>),
    Repeat {
        inner: Box<Expr>,
        min: u32,
        max: Option<u32>,
    },
}

impl Expr {
    fn class_has(bits: &[u64; 4], byte: u8) -> bool {
        let index = usize::from(byte) / 64;
        let shift = usize::from(byte) % 64;
        bits[index] & (1u64 << shift) != 0
    }

    fn class_set(bits: &mut [u64; 4], byte: u8) {
        let index = usize::from(byte) / 64;
        let shift = usize::from(byte) % 64;
        bits[index] |= 1u64 << shift;
    }
}

/// The act grammar. Keys are in this order, integers have no leading zeros, and `ws` may be empty.
#[must_use]
pub fn export_act_gbnf() -> String {
    let mut lines = Vec::new();
    lines.push("# One act object. Keys stay in this order. Integers have no leading zeros.".to_string());
    lines.push("root ::= spawn | move | remove".to_string());
    // A space, then the two-character escapes for tab, newline and carriage return.
    lines.push("ws ::= [ \\t\\n\\r]*".to_string());
    lines.push("int ::= \"0\" | neg | pos".to_string());
    lines.push("neg ::= \"-\" pos".to_string());
    lines.push("pos ::= nz digit".to_string());
    lines.push("nz ::= [1-9]".to_string());
    lines.push("digit ::= [0-9]*".to_string());
    lines.push("extent ::= pos".to_string());
    lines.push(format!("ident ::= {} idbody {}", term("\""), term("\"")));
    lines.push("idbody ::= [a-z] idtail".to_string());
    lines.push("idtail ::= [a-z0-9_]*".to_string());
    lines.push(format!(
        "spawn ::= {}",
        object(
            "spawn",
            &[
                ("id", "ident"),
                ("x", "int"),
                ("y", "int"),
                ("z", "int"),
                ("hx", "extent"),
                ("hy", "extent"),
                ("hz", "extent")
            ]
        )
    ));
    lines.push(format!(
        "move ::= {}",
        object(
            "move",
            &[("id", "ident"), ("x", "int"), ("y", "int"), ("z", "int")]
        )
    ));
    lines.push(format!("remove ::= {}", object("remove", &[("id", "ident")])));
    lines.push(String::new());
    lines.join("\n")
}

/// Fifty act strings. Call `i` uses verb `i % 3`, coordinate `i * 3 - 40` and id `a`.. then `a0`..
#[must_use]
pub fn sample_act_calls() -> Vec<String> {
    (0..50)
        .map(|i| {
            let n = i * 3 - 40;
            let extent = 1 + (i % 5);
            let id = if i < 26 {
                char::from(b'a' + u8::try_from(i).unwrap_or(0)).to_string()
            } else {
                format!("a{}", i - 26)
            };
            match i % 3 {
                0 => format!(
                    "{{\"verb\":\"spawn\",\"id\":\"{id}\",\"x\":{n},\"y\":{n},\"z\":{n},\"hx\":{extent},\"hy\":{extent},\"hz\":{extent}}}"
                ),
                1 => format!("{{\"verb\":\"move\",\"id\":\"{id}\",\"x\":{n},\"y\":{n},\"z\":{n}}}"),
                _ => format!("{{\"verb\":\"remove\",\"id\":\"{id}\"}}"),
            }
        })
        .collect()
}

/// Whether `input` is a full match of `grammar`'s `root` rule.
///
/// An input longer than [`MAX_GRAMMAR_INPUT`] is `Ok(false)`.
pub fn gbnf_accepts(grammar: &str, input: &str) -> Result<bool, GbnfError> {
    if input.len() > MAX_GRAMMAR_INPUT {
        return Ok(false);
    }
    let rules = parse_grammar(grammar)?;
    let Some(root) = rules.get("root").cloned() else {
        return Err(GbnfError::NoRoot);
    };
    let mut fuel = 1_000_000u32;
    let ends = eval(&rules, &root, input.as_bytes(), 0, 0, &mut fuel)?;
    Ok(ends.contains(&input.len()))
}

fn term(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn object(verb: &str, fields: &[(&str, &str)]) -> String {
    let mut atoms = Vec::new();
    atoms.push(term("{"));
    atoms.push(term("\"verb\""));
    atoms.push(term(":"));
    atoms.push(term(&format!("\"{verb}\"")));
    for (key, atom) in fields {
        atoms.push(term(","));
        atoms.push(term(&format!("\"{key}\"")));
        atoms.push(term(":"));
        atoms.push((*atom).to_string());
    }
    atoms.push(term("}"));
    atoms.join(" ws ")
}

fn parse_grammar(grammar: &str) -> Result<BTreeMap<String, Expr>, GbnfError> {
    let mut rules = BTreeMap::new();
    for line in grammar.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((name, body)) = trimmed.split_once("::=") else {
            return Err(GbnfError::BadGrammar);
        };
        let name = name.trim();
        if !is_rule_name(name) {
            return Err(GbnfError::BadGrammar);
        }
        let mut parser = Parser { s: body.trim(), i: 0 };
        let expr = parser.parse_alt()?;
        parser.skip();
        if parser.i != parser.s.len() {
            return Err(GbnfError::BadGrammar);
        }
        if rules.insert(name.to_string(), expr).is_some() {
            return Err(GbnfError::DuplicateRule);
        }
    }
    Ok(rules)
}

fn is_rule_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

struct Parser<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> Parser<'a> {
    fn skip(&mut self) {
        let bytes = self.s.as_bytes();
        while self.i < bytes.len() && matches!(bytes[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn parse_alt(&mut self) -> Result<Expr, GbnfError> {
        let first = self.parse_seq()?;
        self.skip();
        if !self.s[self.i..].starts_with('|') {
            return Ok(first);
        }
        let mut alts = vec![first];
        while self.s[self.i..].starts_with('|') {
            self.i += 1;
            alts.push(self.parse_seq()?);
            self.skip();
        }
        Ok(Expr::Alt(alts))
    }

    fn parse_seq(&mut self) -> Result<Expr, GbnfError> {
        let mut parts = Vec::new();
        loop {
            self.skip();
            if self.i >= self.s.len()
                || self.s[self.i..].starts_with('|')
                || self.s[self.i..].starts_with(')')
            {
                break;
            }
            parts.push(self.parse_suf()?);
        }
        if parts.is_empty() {
            return Err(GbnfError::BadGrammar);
        }
        if parts.len() == 1 {
            return Ok(parts.remove(0));
        }
        Ok(Expr::Seq(parts))
    }

    fn parse_suf(&mut self) -> Result<Expr, GbnfError> {
        let atom = self.parse_atom()?;
        self.skip();
        let (min, max) = if self.s[self.i..].starts_with('*') {
            self.i += 1;
            (0, None)
        } else if self.s[self.i..].starts_with('+') {
            self.i += 1;
            (1, None)
        } else if self.s[self.i..].starts_with('?') {
            self.i += 1;
            (0, Some(1))
        } else {
            return Ok(atom);
        };
        Ok(Expr::Repeat {
            inner: Box::new(atom),
            min,
            max,
        })
    }

    fn parse_atom(&mut self) -> Result<Expr, GbnfError> {
        self.skip();
        if self.s[self.i..].starts_with('"') {
            let (text, next) = parse_string(self.s, self.i)?;
            self.i = next;
            return Ok(Expr::Lit(text));
        }
        if self.s[self.i..].starts_with('[') {
            let (expr, next) = parse_class(self.s, self.i)?;
            self.i = next;
            return Ok(expr);
        }
        if self.s[self.i..].starts_with('(') {
            self.i += 1;
            let inner = self.parse_alt()?;
            self.skip();
            if !self.s[self.i..].starts_with(')') {
                return Err(GbnfError::BadGrammar);
            }
            self.i += 1;
            return Ok(inner);
        }
        let start = self.i;
        let bytes = self.s.as_bytes();
        if start >= bytes.len() || !is_name_start(bytes[start]) {
            return Err(GbnfError::BadGrammar);
        }
        self.i += 1;
        while self.i < bytes.len() && is_name_cont(bytes[self.i]) {
            self.i += 1;
        }
        Ok(Expr::Ref(self.s[start..self.i].to_string()))
    }
}

fn is_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_name_cont(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn parse_string(text: &str, start: usize) -> Result<(String, usize), GbnfError> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let escaped = *bytes.get(i + 1).ok_or(GbnfError::BadGrammar)?;
                out.push(unescape(escaped)?);
                i += 2;
            }
            b'"' => return Ok((out, i + 1)),
            byte => {
                out.push(char::from(byte));
                i += 1;
            }
        }
    }
    Err(GbnfError::BadGrammar)
}

fn unescape(byte: u8) -> Result<char, GbnfError> {
    Ok(match byte {
        b'\\' => '\\',
        b'"' => '"',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        _ => return Err(GbnfError::BadGrammar),
    })
}

fn parse_class(text: &str, start: usize) -> Result<(Expr, usize), GbnfError> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let negated = if bytes.get(i) == Some(&b'^') {
        i += 1;
        true
    } else {
        false
    };
    let mut bits = [0u64; 4];
    let mut pending: Option<u8> = None;
    while i < bytes.len() && bytes[i] != b']' {
        if bytes[i] == b'-' {
            if let Some(lo) = pending.take() {
                i += 1;
                if i >= bytes.len() || bytes[i] == b']' {
                    Expr::class_set(&mut bits, lo);
                    Expr::class_set(&mut bits, b'-');
                    continue;
                }
                let (hi, next) = class_byte(bytes, i)?;
                i = next;
                let (from, to) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                let mut value = from;
                loop {
                    Expr::class_set(&mut bits, value);
                    if value == to {
                        break;
                    }
                    value += 1;
                }
            } else {
                pending = Some(b'-');
                i += 1;
            }
            continue;
        }
        if let Some(byte) = pending.take() {
            Expr::class_set(&mut bits, byte);
        }
        let (byte, next) = class_byte(bytes, i)?;
        pending = Some(byte);
        i = next;
    }
    if let Some(byte) = pending.take() {
        Expr::class_set(&mut bits, byte);
    }
    if i >= bytes.len() || bytes[i] != b']' {
        return Err(GbnfError::BadGrammar);
    }
    Ok((Expr::Class { negated, bits }, i + 1))
}

fn class_byte(bytes: &[u8], i: usize) -> Result<(u8, usize), GbnfError> {
    let byte = *bytes.get(i).ok_or(GbnfError::BadGrammar)?;
    if byte != b'\\' {
        return Ok((byte, i + 1));
    }
    let escaped = *bytes.get(i + 1).ok_or(GbnfError::BadGrammar)?;
    let value = match escaped {
        b'\\' => b'\\',
        b']' => b']',
        b'-' => b'-',
        b't' => b'\t',
        b'n' => b'\n',
        b'r' => b'\r',
        _ => return Err(GbnfError::BadGrammar),
    };
    Ok((value, i + 2))
}

fn eval(
    rules: &BTreeMap<String, Expr>,
    expr: &Expr,
    input: &[u8],
    pos: usize,
    depth: u32,
    fuel: &mut u32,
) -> Result<Vec<usize>, GbnfError> {
    if *fuel == 0 {
        return Err(GbnfError::Limit);
    }
    *fuel -= 1;
    match expr {
        Expr::Lit(text) => {
            if input[pos..].starts_with(text.as_bytes()) {
                Ok(vec![pos + text.len()])
            } else {
                Ok(Vec::new())
            }
        }
        Expr::Class { negated, bits } => {
            let Some(byte) = input.get(pos) else {
                return Ok(Vec::new());
            };
            let inside = Expr::class_has(bits, *byte);
            if inside == *negated {
                Ok(Vec::new())
            } else {
                Ok(vec![pos + 1])
            }
        }
        Expr::Ref(name) => {
            if depth >= 32 {
                return Ok(Vec::new());
            }
            let Some(body) = rules.get(name).cloned() else {
                return Err(GbnfError::BadGrammar);
            };
            eval(rules, &body, input, pos, depth + 1, fuel)
        }
        Expr::Seq(parts) => {
            let mut ends = vec![pos];
            for part in parts {
                let mut next = Vec::new();
                for at in &ends {
                    next.extend(eval(rules, part, input, *at, depth, fuel)?);
                }
                next.sort_unstable();
                next.dedup();
                if next.len() > 16_384 {
                    return Err(GbnfError::Limit);
                }
                ends = next;
                if ends.is_empty() {
                    break;
                }
            }
            Ok(ends)
        }
        Expr::Alt(alts) => {
            let mut ends = Vec::new();
            for alt in alts {
                ends.extend(eval(rules, alt, input, pos, depth, fuel)?);
            }
            ends.sort_unstable();
            ends.dedup();
            Ok(ends)
        }
        Expr::Repeat { .. } => eval_repeat(rules, expr, input, pos, depth, fuel),
    }
}

fn eval_repeat(
    rules: &BTreeMap<String, Expr>,
    expr: &Expr,
    input: &[u8],
    pos: usize,
    depth: u32,
    fuel: &mut u32,
) -> Result<Vec<usize>, GbnfError> {
    let Expr::Repeat { inner, min, max } = expr else {
        return Err(GbnfError::BadGrammar);
    };
    let min = *min;
    let max = *max;
    let mut accepted = Vec::new();
    if min == 0 {
        accepted.push(pos);
    }
    let mut frontier = vec![pos];
    let mut reps = 0u32;
    loop {
        if max.is_some_and(|limit| reps >= limit) || reps > u32::try_from(input.len()).unwrap_or(u32::MAX) {
            break;
        }
        let mut next = Vec::new();
        for at in &frontier {
            for end in eval(rules, inner, input, *at, depth, fuel)? {
                if end > *at {
                    next.push(end);
                }
            }
        }
        next.sort_unstable();
        next.dedup();
        if next.is_empty() {
            break;
        }
        reps += 1;
        if reps >= min {
            accepted.extend(next.iter().copied());
        }
        frontier = next;
        if accepted.len() > 16_384 {
            return Err(GbnfError::Limit);
        }
    }
    accepted.sort_unstable();
    accepted.dedup();
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::super::world::{self, Act};
    use super::*;

    #[test]
    fn gbnf_export_accepts_fifty_generated_calls() {
        let grammar = export_act_gbnf();
        let calls = sample_act_calls();
        assert_eq!(calls.len(), 50);
        for call in &calls {
            match gbnf_accepts(&grammar, call) {
                Ok(true) => {}
                other => panic!("{call} -> {other:?}"),
            }
            let value = serde_json::from_str::<serde_json::Value>(call).unwrap_or(serde_json::Value::Null);
            assert!(world::parse_act(&value).is_ok(), "{call}");
        }
        let spaced = "{ \"verb\" : \"move\" , \"id\" : \"a\" , \"x\" : 0 , \"y\" : -40 , \"z\" : 0 }";
        assert_eq!(gbnf_accepts(&grammar, spaced), Ok(true));
    }

    #[test]
    fn gbnf_rejects_invalid_act_text() {
        let grammar = export_act_gbnf();
        let rejected = [
            r#"{"verb":"jump","id":"a","x":0,"y":0,"z":0}"#,
            r#"{"verb":"move","id":"a","x":0,"y":0}"#,
            r#"{"verb":"move","id":"a","x":01,"y":0,"z":0}"#,
            r#"{"verb":"move","id":"a","x":0,"y":0,"z":0,"w":1}"#,
            r#"{"id":"a","verb":"remove"}"#,
            r#"{"verb":"remove","id":"A"}"#,
            r#"{"verb":"remove","id":"a"} "#,
            r#"{"verb":"spawn","id":"a","x":0,"y":0,"z":0,"hx":0,"hy":1,"hz":1}"#,
        ];
        for call in rejected {
            assert_eq!(gbnf_accepts(&grammar, call), Ok(false), "{call}");
        }
    }

    #[test]
    fn gbnf_matcher_reads_the_grammar_text() {
        let grammar = "root ::= \"ab\" | \"a\"\n";
        assert_eq!(gbnf_accepts(grammar, "ab"), Ok(true));
        assert_eq!(gbnf_accepts(grammar, "a"), Ok(true));
        assert_eq!(gbnf_accepts(grammar, "abc"), Ok(false));
        assert_eq!(gbnf_accepts(grammar, "b"), Ok(false));
        let numbers = "root ::= \"0\" | pos\npos ::= nz digit\nnz ::= [1-9]\ndigit ::= [0-9]*\n";
        assert_eq!(gbnf_accepts(numbers, "0"), Ok(true));
        assert_eq!(gbnf_accepts(numbers, "10"), Ok(true));
        assert_eq!(gbnf_accepts(numbers, "01"), Ok(false));
        assert_eq!(gbnf_accepts(numbers, "-1"), Ok(false));
        assert!(gbnf_accepts("a ::= \"a\"\n", "a").is_err());
        assert!(gbnf_accepts("root ::= \"a\"\nroot ::= \"b\"\n", "a").is_err());
        let huge = "x".repeat(MAX_GRAMMAR_INPUT + 1);
        assert_eq!(gbnf_accepts(grammar, &huge), Ok(false));
    }

    #[test]
    fn generated_calls_parse_as_the_matching_verb() {
        let call = &sample_act_calls()[0];
        let value = serde_json::from_str::<serde_json::Value>(call).unwrap_or(serde_json::Value::Null);
        assert!(matches!(world::parse_act(&value), Ok(Act::Spawn { .. })));
    }
}
