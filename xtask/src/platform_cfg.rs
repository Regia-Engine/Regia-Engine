// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask platform-cfg`: one spelling per platform set, no new procfs or sysfs read above the
//! platform seam, and the FreeBSD port inventory (ADR-15360, `docs/04-conventions.md` § 8).
//!
//! The scan walks every `.rs` file and `Cargo.toml` under the workspace root (not `target/`, not
//! dot directories), skipping comments and reading string, raw-string and character literals as
//! literals. It reads the predicate of every `#[cfg(..)]`, `#![cfg(..)]`, `cfg!(..)`, the first
//! argument of every `cfg_attr(..)` and every `[target.'cfg(..)'...]` table, and evaluates the
//! platform part of each over the supported targets ([`TARGETS`]).
//!
//! **Spelling lint.** The platform atoms are `target_os`, `unix`, `windows`, `target_family`,
//! `target_arch = "wasm32"` and `target_vendor = "apple"`; every other atom (`feature`, `test`,
//! `target_env`, ..) is opaque. A unit is a largest sub-expression made of platform atoms only, or
//! the platform children of one `any(..)` or `all(..)` that also has opaque children. A unit passes
//! when it is written exactly as one row of [`SANCTIONED`] or as `not(..)` of one row. Anything else
//! is a hit, reported with the sanctioned spelling that selects the same targets when there is one.
//!
//! **Literal lint.** A string literal that starts with the procfs or sysfs root, outside
//! `crates/regia_platform`, is a hit: such reads belong behind the platform seam, where the other
//! targets get a typed "unavailable" value.
//!
//! Both lints are a one-sided ratchet against [`BASELINE`]: a crate above its row fails, a crate
//! below it passes and is told the lower number. A crate with no row has a baseline of zero.
//! `vendor/` keeps its upstream spelling and is not linted.
//!
//! **Inventory.** `--inventory` prints and `--write` writes [`INVENTORY`]: every line that names
//! Linux in a cfg, every predicate that mixes `unix` with an OS name, every procfs or sysfs literal
//! and every `Cargo.toml` target table that names Linux or `unix`, each put in one class by the
//! ordered `RULES` table. A site no rule matches fails the command.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::LazyLock;

use anyhow::{Context, Result};

/// Workspace-relative path of the generated inventory.
pub const INVENTORY: &str = "docs/freebsd-port-inventory.md";

/// Workspace-relative path of the policy text that must name every sanctioned spelling.
pub const POLICY_DOC: &str = "docs/04-conventions.md";

/// The targets a platform predicate is evaluated over, in the order a spelling lists them.
/// `web` is `wasm32-unknown-unknown`: neither `unix` nor `windows`.
pub const TARGETS: [&str; 7] = ["linux", "freebsd", "android", "macos", "ios", "windows", "web"];

const LINUX: u8 = 1;
const FREEBSD: u8 = 1 << 1;
const ANDROID: u8 = 1 << 2;
const MACOS: u8 = 1 << 3;
const IOS: u8 = 1 << 4;
const WINDOWS: u8 = 1 << 5;
const WEB: u8 = 1 << 6;
const UNIX: u8 = LINUX | FREEBSD | ANDROID | MACOS | IOS;
const EVERY: u8 = (1 << 7) - 1;

/// This file: its tables and tests quote the text the scan looks for.
const SELF_PATH: &str = "xtask/src/platform_cfg.rs";

/// The crate whose job is to hold procfs and sysfs reads.
const SEAM_PREFIX: &str = "crates/regia_platform/";

/// Command-line arguments.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Args {
    /// Only these crates (`regia_core`, `samples/lookdev`, ..; repeatable): list their hits and
    /// fail on theirs only.
    #[arg(short = 'p', long = "package")]
    pub package: Vec<String>,
    /// List every hit, not only those of a crate above its baseline.
    #[arg(long)]
    pub list: bool,
    /// Print each distinct platform expression with its count and verdict.
    #[arg(long)]
    pub census: bool,
    /// Print the sanctioned spellings as markdown table rows.
    #[arg(long)]
    pub print_policy: bool,
    /// Print the current counts as rows of the baseline table.
    #[arg(long)]
    pub print_baseline: bool,
    /// Print the FreeBSD port inventory.
    #[arg(long)]
    pub inventory: bool,
    /// Write the FreeBSD port inventory to `docs/freebsd-port-inventory.md`.
    #[arg(long)]
    pub write: bool,
    /// Exit 1 when `docs/freebsd-port-inventory.md` differs from a fresh run.
    #[arg(long)]
    pub check_inventory: bool,
    /// Rewrite each non-sanctioned spelling that has a sanctioned one selecting the same targets.
    /// Needs `-p`.
    #[arg(long)]
    pub fix: bool,
}

/// One platform set and the only way to spell it.
#[derive(Debug, Clone, Copy)]
pub struct Spelling {
    /// What the set is for.
    pub name: &'static str,
    /// The cfg predicate, in the canonical form the lint prints.
    pub cfg: &'static str,
}

/// The sanctioned spellings. `not(..)` of a row is the sanctioned spelling of its complement.
pub const SANCTIONED: &[Spelling] = &[
    Spelling {
        name: "Linux only",
        cfg: r#"target_os = "linux""#,
    },
    Spelling {
        name: "FreeBSD only",
        cfg: r#"target_os = "freebsd""#,
    },
    Spelling {
        name: "Android only",
        cfg: r#"target_os = "android""#,
    },
    Spelling {
        name: "macOS only",
        cfg: r#"target_os = "macos""#,
    },
    Spelling {
        name: "iOS only",
        cfg: r#"target_os = "ios""#,
    },
    Spelling {
        name: "Windows",
        cfg: "windows",
    },
    Spelling {
        name: "the web",
        cfg: r#"target_arch = "wasm32""#,
    },
    Spelling {
        name: "any Unix (POSIX calls)",
        cfg: "unix",
    },
    Spelling {
        name: "Linux or FreeBSD desktop (X11 and Wayland, ELF shared objects, evdev)",
        cfg: r#"any(target_os = "linux", target_os = "freebsd")"#,
    },
    Spelling {
        name: "Linux kernel (Linux or Android)",
        cfg: r#"any(target_os = "linux", target_os = "android")"#,
    },
    Spelling {
        name: "Apple",
        cfg: r#"any(target_os = "macos", target_os = "ios")"#,
    },
    Spelling {
        name: "the BSD kernels (socket options, routing sysctl)",
        cfg: r#"any(target_os = "freebsd", target_os = "macos", target_os = "ios")"#,
    },
    Spelling {
        name: "phones and tablets",
        cfg: r#"any(target_os = "android", target_os = "ios")"#,
    },
    Spelling {
        name: "FreeBSD or Android (its `not(..)` is the gilrs gamepad targets)",
        cfg: r#"any(target_os = "freebsd", target_os = "android")"#,
    },
    Spelling {
        name: "Android or macOS (in-process crash handler)",
        cfg: r#"any(target_os = "android", target_os = "macos")"#,
    },
    Spelling {
        name: "Unix except Apple",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", target_os = "android")"#,
    },
    Spelling {
        name: "Linux, Android or macOS",
        cfg: r#"any(target_os = "linux", target_os = "android", target_os = "macos")"#,
    },
    Spelling {
        name: "Unix except iOS (processes and signals)",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", target_os = "android", target_os = "macos")"#,
    },
    Spelling {
        name: "Unix except Android",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", target_os = "macos", target_os = "ios")"#,
    },
    Spelling {
        name: "Linux, FreeBSD or macOS (the Unix desktops)",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", target_os = "macos")"#,
    },
    Spelling {
        name: "the desktops (the agent's local transport)",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows)"#,
    },
    Spelling {
        name: "Linux or Windows",
        cfg: r#"any(target_os = "linux", windows)"#,
    },
    Spelling {
        name: "Linux, FreeBSD or Windows (the PC desktops)",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", windows)"#,
    },
    Spelling {
        name: "Linux, Android or Windows",
        cfg: r#"any(target_os = "linux", target_os = "android", windows)"#,
    },
    Spelling {
        name: "Linux, macOS or Windows (raw HID)",
        cfg: r#"any(target_os = "linux", target_os = "macos", windows)"#,
    },
    Spelling {
        name: "the Vulkan backend's targets",
        cfg: r#"any(target_os = "linux", target_os = "freebsd", target_os = "android", windows)"#,
    },
    Spelling {
        name: "Linux, Android, macOS or Windows (OS keymap, crash handler, accessibility adapter)",
        cfg: r#"any(target_os = "linux", target_os = "android", target_os = "macos", windows)"#,
    },
    Spelling {
        name: "Unix or Windows (its `not(..)` is the fallback arm)",
        cfg: "any(unix, windows)",
    },
    Spelling {
        name: "Android or the web (its `not(..)` is the shared desktop module: the desktops and iOS)",
        cfg: r#"any(target_os = "android", target_arch = "wasm32")"#,
    },
    Spelling {
        name: "iOS or the web",
        cfg: r#"any(target_os = "ios", target_arch = "wasm32")"#,
    },
    Spelling {
        name: "Android, iOS or the web (its `not(..)` is the desktops)",
        cfg: r#"any(target_os = "android", target_os = "ios", target_arch = "wasm32")"#,
    },
    Spelling {
        name: "Android, macOS or the web",
        cfg: r#"any(target_os = "android", target_os = "macos", target_arch = "wasm32")"#,
    },
];

/// A cfg predicate. `start..end` is its byte range in the text it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    pred: Pred,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pred {
    Any(Vec<Node>),
    All(Vec<Node>),
    Not(Box<Node>),
    KeyValue(String, String),
    Flag(String),
}

/// The targets a single atom selects, or `None` for an atom that says nothing about the platform.
fn atom_mask(pred: &Pred) -> Option<u8> {
    match pred {
        Pred::Flag(flag) => match flag.as_str() {
            "unix" => Some(UNIX),
            "windows" => Some(WINDOWS),
            _ => None,
        },
        Pred::KeyValue(key, value) => match (key.as_str(), value.as_str()) {
            ("target_os", os) => Some(match os {
                "linux" => LINUX,
                "freebsd" => FREEBSD,
                "android" => ANDROID,
                "macos" => MACOS,
                "ios" => IOS,
                "windows" => WINDOWS,
                "unknown" => WEB,
                _ => 0,
            }),
            ("target_family", "unix") => Some(UNIX),
            ("target_family", "windows") => Some(WINDOWS),
            ("target_family", "wasm") => Some(WEB),
            ("target_family", _) => Some(0),
            ("target_arch", "wasm32") => Some(WEB),
            ("target_vendor", "apple") => Some(MACOS | IOS),
            _ => None,
        },
        _ => None,
    }
}

impl Node {
    /// The targets the predicate selects, or `None` when any atom in it is not a platform atom.
    fn mask(&self) -> Option<u8> {
        match &self.pred {
            Pred::Any(children) => children.iter().try_fold(0, |acc, c| Some(acc | c.mask()?)),
            Pred::All(children) => children.iter().try_fold(EVERY, |acc, c| Some(acc & c.mask()?)),
            Pred::Not(inner) => Some(!inner.mask()? & EVERY),
            atom => atom_mask(atom),
        }
    }

    /// Whether any atom in the predicate matches `test`.
    fn any_atom(&self, test: &dyn Fn(&Pred) -> bool) -> bool {
        match &self.pred {
            Pred::Any(children) | Pred::All(children) => children.iter().any(|c| c.any_atom(test)),
            Pred::Not(inner) => inner.any_atom(test),
            atom => test(atom),
        }
    }

    fn has_platform_atom(&self) -> bool {
        self.any_atom(&|atom| atom_mask(atom).is_some())
    }

    /// `unix` or `target_family = "unix"`.
    fn has_unix_atom(&self) -> bool {
        self.any_atom(&|atom| atom_mask(atom) == Some(UNIX))
    }

    /// An atom that names one operating system or the Apple vendor.
    fn has_os_atom(&self) -> bool {
        self.any_atom(
            &|atom| matches!(atom, Pred::KeyValue(key, _) if key == "target_os" || key == "target_vendor"),
        )
    }

    /// Whether the predicate holds only in a test build: `test`, an `all(..)` with such a child, or an
    /// `any(..)` whose every child is one. `any(target_os = "linux", test)` gates product code.
    fn requires_test(&self) -> bool {
        match &self.pred {
            Pred::All(children) => children.iter().any(Node::requires_test),
            Pred::Any(children) => !children.is_empty() && children.iter().all(Node::requires_test),
            Pred::Flag(flag) => flag == "test",
            _ => false,
        }
    }
}

/// The canonical text of a predicate: one space after each comma, none inside the parentheses.
fn render(node: &Node) -> String {
    match &node.pred {
        Pred::Any(children) => format!("any({})", render_list(children.iter())),
        Pred::All(children) => format!("all({})", render_list(children.iter())),
        Pred::Not(inner) => format!("not({})", render(inner)),
        Pred::KeyValue(key, value) => format!("{key} = \"{value}\""),
        Pred::Flag(flag) => flag.clone(),
    }
}

fn render_list<'a>(nodes: impl Iterator<Item = &'a Node>) -> String {
    nodes.map(render).collect::<Vec<_>>().join(", ")
}

/// The names of the targets in `mask`.
fn target_names(mask: u8) -> String {
    match mask {
        0 => "no supported target".to_owned(),
        EVERY => "every supported target".to_owned(),
        _ => {
            let names: Vec<&str> = TARGETS
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, n)| *n)
                .collect();
            names.join(", ")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tk {
    Ident,
    /// A string literal; the token range is its content, without the quotes.
    Str,
    Num,
    Punct(u8),
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: Tk,
    start: usize,
    end: usize,
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_continue(c: u8) -> bool {
    is_ident_start(c) || c.is_ascii_digit()
}

/// The index of the quote that ends a string whose content starts at `from`.
fn string_end(b: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return i,
            _ => i += 1,
        }
    }
    b.len()
}

/// A string literal with a prefix (`r`, `b`, `c`, `br`, `cr`, with or without hashes) at `i`:
/// its content range and the index after it.
fn prefixed_string(b: &[u8], i: usize) -> Option<(usize, usize, usize)> {
    let mut j = i;
    if matches!(b.get(j), Some(b'b' | b'c')) {
        j += 1;
    }
    let raw = b.get(j) == Some(&b'r');
    if raw {
        j += 1;
    }
    if j == i {
        return None;
    }
    let mut hashes = 0;
    if raw {
        while b.get(j + hashes) == Some(&b'#') {
            hashes += 1;
        }
    }
    if b.get(j + hashes) != Some(&b'"') {
        return None;
    }
    let content = j + hashes + 1;
    if !raw {
        let end = string_end(b, content);
        return Some((content, end, (end + 1).min(b.len())));
    }
    let mut k = content;
    while k < b.len() {
        if b[k] == b'"' && (0..hashes).all(|h| b.get(k + 1 + h) == Some(&b'#')) {
            return Some((content, k, k + 1 + hashes));
        }
        k += 1;
    }
    Some((content, b.len(), b.len()))
}

/// The index after a character literal whose opening quote is at `i`, or `None` for a lifetime.
fn char_literal_end(b: &[u8], i: usize) -> Option<usize> {
    let first = *b.get(i + 1)?;
    if first == b'\\' {
        let mut j = i + 3;
        while j < b.len() && b[j] != b'\'' {
            j += 1;
        }
        return Some((j + 1).min(b.len()));
    }
    let width = match first {
        0xf0.. => 4,
        0xe0.. => 3,
        0xc0.. => 2,
        _ => 1,
    };
    (b.get(i + 1 + width) == Some(&b'\'')).then_some(i + 2 + width)
}

/// Rust tokens of `src` without comments. Good enough to find attributes, macros and literals;
/// it does not validate the source.
fn lex(src: &str) -> Vec<Tok> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut depth = 1;
                i += 2;
                while i < b.len() && depth > 0 {
                    if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => {
                let end = string_end(b, i + 1);
                out.push(Tok {
                    kind: Tk::Str,
                    start: i + 1,
                    end,
                });
                i = (end + 1).min(b.len());
            }
            b'\'' => match char_literal_end(b, i) {
                Some(end) => i = end,
                None => i += 1,
            },
            _ if is_ident_start(c) => {
                if let Some((start, end, next)) = prefixed_string(b, i) {
                    out.push(Tok {
                        kind: Tk::Str,
                        start,
                        end,
                    });
                    i = next;
                } else if c == b'b' && b.get(i + 1) == Some(&b'\'') {
                    i = char_literal_end(b, i + 1).unwrap_or(i + 2);
                } else {
                    if c == b'r'
                        && b.get(i + 1) == Some(&b'#')
                        && b.get(i + 2).is_some_and(|n| is_ident_start(*n))
                    {
                        i += 2;
                    }
                    let start = i;
                    while i < b.len() && is_ident_continue(b[i]) {
                        i += 1;
                    }
                    out.push(Tok {
                        kind: Tk::Ident,
                        start,
                        end: i,
                    });
                }
            }
            _ if c.is_ascii_digit() => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(Tok {
                    kind: Tk::Num,
                    start,
                    end: i,
                });
            }
            _ => {
                out.push(Tok {
                    kind: Tk::Punct(c),
                    start: i,
                    end: i + 1,
                });
                i += 1;
            }
        }
    }
    out
}

/// Recursive-descent parser for one cfg predicate over a token slice.
struct Parser<'a> {
    src: &'a str,
    toks: &'a [Tok],
    pos: usize,
}

impl Parser<'_> {
    fn eat(&mut self, punct: u8) -> bool {
        let hit = self
            .toks
            .get(self.pos)
            .is_some_and(|t| t.kind == Tk::Punct(punct));
        if hit {
            self.pos += 1;
        }
        hit
    }

    /// One predicate, or `None` when the tokens are not a plain cfg predicate (a macro
    /// metavariable, `version(..)`).
    fn pred(&mut self) -> Option<Node> {
        let name_tok = *self.toks.get(self.pos)?;
        if name_tok.kind != Tk::Ident {
            return None;
        }
        let name = &self.src[name_tok.start..name_tok.end];
        self.pos += 1;
        if self.eat(b'(') {
            let mut children = Vec::new();
            let end = loop {
                if self.eat(b')') {
                    break self.toks[self.pos - 1].end;
                }
                children.push(self.pred()?);
                if !self.eat(b',') {
                    if !self.eat(b')') {
                        return None;
                    }
                    break self.toks[self.pos - 1].end;
                }
            };
            let pred = match name {
                "any" => Pred::Any(children),
                "all" => Pred::All(children),
                "not" if children.len() == 1 => Pred::Not(Box::new(children.pop()?)),
                _ => return None,
            };
            return Some(Node {
                pred,
                start: name_tok.start,
                end,
            });
        }
        if self.eat(b'=') {
            let value = *self.toks.get(self.pos)?;
            if value.kind != Tk::Str {
                return None;
            }
            self.pos += 1;
            let pred = Pred::KeyValue(name.to_owned(), self.src[value.start..value.end].to_owned());
            return Some(Node {
                pred,
                start: name_tok.start,
                end: value.end + 1,
            });
        }
        Some(Node {
            pred: Pred::Flag(name.to_owned()),
            start: name_tok.start,
            end: name_tok.end,
        })
    }
}

/// Parse `text` as one cfg predicate.
fn parse_pred(text: &str) -> Option<Node> {
    let toks = lex(text);
    let mut parser = Parser {
        src: text,
        toks: &toks,
        pos: 0,
    };
    let node = parser.pred()?;
    (parser.pos == toks.len()).then_some(node)
}

/// The sanctioned spellings with the targets each selects.
static SANCTIONED_MASKS: LazyLock<Vec<(&'static Spelling, u8)>> = LazyLock::new(|| {
    SANCTIONED
        .iter()
        .filter_map(|s| Some((s, parse_pred(s.cfg).and_then(|node| node.mask())?)))
        .collect()
});

fn is_sanctioned_text(text: &str) -> bool {
    SANCTIONED.iter().any(|s| s.cfg == text)
}

/// One platform unit of a predicate: a largest platform-only sub-expression, or the platform
/// children of one mixed `any(..)` or `all(..)` taken together.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unit {
    /// Canonical text.
    text: String,
    /// The targets it selects.
    mask: u8,
    /// The byte range to replace when the unit is one whole sub-expression.
    span: Option<(usize, usize)>,
}

/// What the lint says about a unit.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Sanctioned,
    /// Not sanctioned; this spelling selects the same targets.
    Respell(String),
    /// Not sanctioned and no row selects these targets.
    NoSpelling,
}

impl Unit {
    fn verdict(&self) -> Verdict {
        let negated = self
            .text
            .strip_prefix("not(")
            .and_then(|rest| rest.strip_suffix(')'));
        if is_sanctioned_text(&self.text) || negated.is_some_and(is_sanctioned_text) {
            return Verdict::Sanctioned;
        }
        let table = &*SANCTIONED_MASKS;
        if let Some((s, _)) = table.iter().find(|(_, mask)| *mask == self.mask) {
            return Verdict::Respell(s.cfg.to_owned());
        }
        if let Some((s, _)) = table.iter().find(|(_, mask)| *mask == !self.mask & EVERY) {
            return Verdict::Respell(format!("not({})", s.cfg));
        }
        Verdict::NoSpelling
    }
}

/// Collect the platform units of `node`.
fn units(node: &Node, out: &mut Vec<Unit>) {
    if !node.has_platform_atom() {
        return;
    }
    if let Some(mask) = node.mask() {
        out.push(Unit {
            text: render(node),
            mask,
            span: Some((node.start, node.end)),
        });
        return;
    }
    match &node.pred {
        Pred::Not(inner) => units(inner, out),
        Pred::Any(children) | Pred::All(children) => {
            let platform: Vec<&Node> = children.iter().filter(|c| c.mask().is_some()).collect();
            for child in children.iter().filter(|c| c.mask().is_none()) {
                units(child, out);
            }
            match platform.as_slice() {
                [] => {}
                [one] => units(one, out),
                many => {
                    let is_any = matches!(node.pred, Pred::Any(_));
                    let masks = many.iter().filter_map(|c| c.mask());
                    let mask = if is_any {
                        masks.fold(0, |a, m| a | m)
                    } else {
                        masks.fold(EVERY, |a, m| a & m)
                    };
                    let list = render_list(many.iter().copied());
                    let text = if is_any {
                        format!("any({list})")
                    } else {
                        format!("all({list})")
                    };
                    out.push(Unit {
                        text,
                        mask,
                        span: None,
                    });
                }
            }
        }
        Pred::KeyValue(..) | Pred::Flag(_) => {}
    }
}

/// Where a predicate was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// `#[cfg(..)]` or `#![cfg(..)]`.
    Attr,
    /// `cfg!(..)`.
    Macro,
    /// The first argument of `cfg_attr(..)`.
    CfgAttr,
    /// A `[target.'cfg(..)'...]` table header.
    Table,
}

/// One predicate in a file.
#[derive(Debug, Clone)]
struct CfgSite {
    origin: Origin,
    node: Node,
    /// 1-based line of the predicate's first token.
    line: usize,
    /// 1-based line of its last token.
    last_line: usize,
}

/// One string literal that starts with the procfs or sysfs root.
#[derive(Debug, Clone)]
struct RootLiteral {
    line: usize,
    text: String,
}

/// What the scan read from one file.
#[derive(Debug, Clone, Default)]
struct FileScan {
    rel: String,
    lines: Vec<String>,
    cfgs: Vec<CfgSite>,
    literals: Vec<RootLiteral>,
    /// Byte ranges of the bodies of `#[cfg(test)] mod name { .. }`.
    test_ranges: Vec<(usize, usize)>,
    /// Byte offset of each line start.
    line_starts: Vec<usize>,
    /// Predicates the parser could not read (a macro metavariable, an unknown form).
    unparsed: usize,
}

impl FileScan {
    fn line_of(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|start| *start <= offset)
    }

    fn in_test_range(&self, line: usize) -> bool {
        let Some(offset) = self.line_starts.get(line.saturating_sub(1)) else {
            return false;
        };
        self.test_ranges
            .iter()
            .any(|(start, end)| (*start..*end).contains(offset))
    }
}

/// Whether `content` is the procfs or sysfs root or a path under one.
fn is_root_literal(content: &str) -> bool {
    let Some(rest) = content.strip_prefix('/') else {
        return false;
    };
    ["proc", "sys"].iter().any(|root| {
        rest.strip_prefix(root)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    })
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

/// The index of the token that closes the bracket opened at `open`.
fn matching_close(toks: &[Tok], open: usize, open_c: u8, close_c: u8) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in toks.iter().enumerate().skip(open) {
        if tok.kind == Tk::Punct(open_c) {
            depth += 1;
        } else if tok.kind == Tk::Punct(close_c) {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// The body range of the module that the attribute ending at token `close` (its `]`) gates, when
/// the gated item is an inline module.
fn gated_module_body(src: &str, toks: &[Tok], close: usize) -> Option<(usize, usize)> {
    let mut i = close + 1;
    loop {
        let tok = toks.get(i)?;
        let text = &src[tok.start..tok.end];
        if tok.kind == Tk::Punct(b'#') && toks.get(i + 1).is_some_and(|t| t.kind == Tk::Punct(b'[')) {
            i = matching_close(toks, i + 1, b'[', b']')? + 1;
        } else if tok.kind == Tk::Ident && text == "pub" {
            i += 1;
            if toks.get(i).is_some_and(|t| t.kind == Tk::Punct(b'(')) {
                i = matching_close(toks, i, b'(', b')')? + 1;
            }
        } else if tok.kind == Tk::Ident && text == "mod" {
            let open = i + 2;
            if toks.get(open)?.kind != Tk::Punct(b'{') {
                return None;
            }
            let end = matching_close(toks, open, b'{', b'}')?;
            return Some((toks[open].start, toks[end].end));
        } else {
            return None;
        }
    }
}

/// Scan one Rust source text.
fn scan_rust(rel: &str, text: &str) -> FileScan {
    let toks = lex(text);
    let mut scan = FileScan {
        rel: rel.to_owned(),
        lines: text.lines().map(str::to_owned).collect(),
        line_starts: line_starts(text),
        ..FileScan::default()
    };
    for (i, tok) in toks.iter().enumerate() {
        match tok.kind {
            Tk::Str => {
                let content = &text[tok.start..tok.end];
                if is_root_literal(content) {
                    scan.literals.push(RootLiteral {
                        line: scan.line_of(tok.start),
                        text: content.to_owned(),
                    });
                }
                continue;
            }
            Tk::Ident => {}
            _ => continue,
        }
        let name = &text[tok.start..tok.end];
        let next = |n: usize| toks.get(i + n).map(|t| t.kind);
        let after_bracket = i > 0 && toks[i - 1].kind == Tk::Punct(b'[');
        let (origin, first) = match name {
            "cfg" if after_bracket && next(1) == Some(Tk::Punct(b'(')) => (Origin::Attr, i + 2),
            "cfg" if next(1) == Some(Tk::Punct(b'!')) && next(2) == Some(Tk::Punct(b'(')) => {
                (Origin::Macro, i + 3)
            }
            "cfg_attr" if next(1) == Some(Tk::Punct(b'(')) => (Origin::CfgAttr, i + 2),
            _ => continue,
        };
        let mut parser = Parser {
            src: text,
            toks: &toks,
            pos: first,
        };
        let closer = if origin == Origin::CfgAttr { b',' } else { b')' };
        let Some(node) = parser.pred().filter(|_| parser.eat(closer)) else {
            scan.unparsed += 1;
            continue;
        };
        if origin == Origin::Attr && node.requires_test() {
            let inner = i >= 2 && toks[i - 2].kind == Tk::Punct(b'!');
            if inner {
                // `#![cfg(test)]` gates the whole file.
                scan.test_ranges.push((0, text.len()));
            } else if let Some(body) = gated_module_body(text, &toks, parser.pos) {
                // `parser.pos` is past the `)`; the attribute's `]` follows.
                scan.test_ranges.push(body);
            }
        }
        let (line, last_line) = (scan.line_of(node.start), scan.line_of(node.end.saturating_sub(1)));
        scan.cfgs.push(CfgSite {
            origin,
            node,
            line,
            last_line,
        });
    }
    scan
}

/// Scan one `Cargo.toml`: the cfg of every `[target.'cfg(..)'...]` table header.
fn scan_manifest(rel: &str, text: &str) -> FileScan {
    let mut scan = FileScan {
        rel: rel.to_owned(),
        lines: text.lines().map(str::to_owned).collect(),
        line_starts: line_starts(text),
        ..FileScan::default()
    };
    for (index, raw) in text.lines().enumerate() {
        let header = raw.trim();
        let Some(rest) = header.strip_prefix("[target.") else {
            continue;
        };
        let (quote, body) = match rest.as_bytes().first() {
            Some(b'\'') => ('\'', &rest[1..]),
            Some(b'"') => ('"', &rest[1..]),
            _ => continue,
        };
        let Some(inner) = body.strip_prefix("cfg(") else {
            continue;
        };
        // A basic string escapes its inner quotes; a literal string holds them as they are.
        let (cfg, closed) = if quote == '"' {
            let unescaped = inner.replace("\\\"", "\u{1}");
            let cut = unescaped.find('"').unwrap_or(unescaped.len());
            (unescaped[..cut].replace('\u{1}', "\""), cut < unescaped.len())
        } else {
            let cut = inner.find('\'').unwrap_or(inner.len());
            (inner[..cut].to_owned(), cut < inner.len())
        };
        let Some(pred_text) = cfg.strip_suffix(')').filter(|_| closed) else {
            scan.unparsed += 1;
            continue;
        };
        match parse_pred(pred_text) {
            Some(node) => scan.cfgs.push(CfgSite {
                origin: Origin::Table,
                node,
                line: index + 1,
                last_line: index + 1,
            }),
            None => scan.unparsed += 1,
        }
    }
    scan
}

/// Directory names the walk never enters. Dot directories are skipped as well.
const SKIP_DIRS: &[&str] = &["target", "node_modules"];

fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry
            .file_type()
            .with_context(|| format!("reading {}", entry.path().display()))?;
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if kind.is_dir() {
            if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            walk(&entry.path(), &child, out)?;
        } else if kind.is_file() && (name.ends_with(".rs") || name == "Cargo.toml") {
            out.push(child);
        }
    }
    Ok(())
}

/// Scan every Rust source and manifest under `root`, in path order.
fn scan_tree(root: &Path) -> Result<Vec<FileScan>> {
    let mut files = Vec::new();
    walk(root, "", &mut files)?;
    files.sort();
    let mut scans = Vec::with_capacity(files.len());
    for rel in files {
        let path = root.join(&rel);
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        scans.push(if rel.ends_with(".rs") {
            scan_rust(&rel, &text)
        } else {
            scan_manifest(&rel, &text)
        });
    }
    Ok(scans)
}

/// The baseline key of a workspace-relative path: the crate directory name under `crates/`, the
/// first two components under `samples/`, `spikes/`, `vendor/`, `extensions/` and `examples/`, the
/// first component elsewhere.
pub fn crate_of(rel: &str) -> String {
    let mut parts = rel.split('/');
    let first = parts.next().unwrap_or_default();
    match (first, parts.next()) {
        ("crates", Some(name)) => name.to_owned(),
        ("samples" | "spikes" | "vendor" | "extensions" | "examples", Some(name))
            if rel.matches('/').count() > 1 =>
        {
            format!("{first}/{name}")
        }
        _ => first.to_owned(),
    }
}

/// One lint hit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hit {
    rel: String,
    line: usize,
    /// The unit or literal as written.
    text: String,
    /// What to do about it.
    advice: String,
    /// The replacement, for a hit `--fix` can rewrite.
    fix: Option<(usize, usize, String)>,
}

/// Lint hits per crate: spellings and literals.
#[derive(Debug, Clone, Default)]
struct CrateHits {
    spellings: Vec<Hit>,
    literals: Vec<Hit>,
}

/// Whether the lints skip `rel`: vendored sources keep their upstream text, and this file quotes
/// what the scan looks for.
fn lint_exempt(rel: &str) -> bool {
    rel.starts_with("vendor/") || rel == SELF_PATH
}

fn spelling_hits(scan: &FileScan) -> Vec<Hit> {
    let mut hits = Vec::new();
    for site in &scan.cfgs {
        let mut found = Vec::new();
        units(&site.node, &mut found);
        for unit in found {
            let (advice, replacement) = match unit.verdict() {
                Verdict::Sanctioned => continue,
                Verdict::Respell(spelling) => (format!("spell as `{spelling}`"), Some(spelling)),
                Verdict::NoSpelling => (
                    format!("no sanctioned spelling selects {}", target_names(unit.mask)),
                    None,
                ),
            };
            let fix = match (unit.span, replacement, site.origin) {
                (Some((start, end)), Some(spelling), origin) if origin != Origin::Table => {
                    Some((start, end, spelling))
                }
                _ => None,
            };
            hits.push(Hit {
                rel: scan.rel.clone(),
                line: site.line,
                text: unit.text,
                advice,
                fix,
            });
        }
    }
    hits
}

fn literal_hits(scan: &FileScan) -> Vec<Hit> {
    scan.literals
        .iter()
        .map(|lit| Hit {
            rel: scan.rel.clone(),
            line: lit.line,
            text: format!("{:?}", lit.text),
            advice: "read it behind the `regia_platform` seam".to_owned(),
            fix: None,
        })
        .collect()
}

fn lint(scans: &[FileScan]) -> BTreeMap<String, CrateHits> {
    let mut by_crate: BTreeMap<String, CrateHits> = BTreeMap::new();
    for scan in scans.iter().filter(|s| !lint_exempt(&s.rel)) {
        let entry = by_crate.entry(crate_of(&scan.rel)).or_default();
        entry.spellings.extend(spelling_hits(scan));
        if !scan.rel.starts_with(SEAM_PREFIX) {
            entry.literals.extend(literal_hits(scan));
        }
    }
    by_crate
}

/// The allowed hit counts of one crate.
#[derive(Debug, Clone, Copy)]
pub struct Baseline {
    /// The key [`crate_of`] gives the crate's files.
    pub krate: &'static str,
    /// Non-sanctioned spellings.
    pub spellings: usize,
    /// Procfs and sysfs literals.
    pub literals: usize,
}

/// The ratchet: hits each crate had when the lint started. Lower a row when its crate improves;
/// never raise one. `regia_core` and `regia_platform` stay at zero spellings.
pub const BASELINE: &[Baseline] = &[
    base("regia", 0, 2),
    base("regia_agent", 3, 1),
    base("regia_agent_world", 1, 0),
    base("regia_app", 0, 1),
    base("regia_asset_pipeline", 0, 3),
    base("regia_audio", 0, 2),
    base("regia_cli", 1, 7),
    base("regia_core", 0, 9),
    base("regia_crash", 3, 2),
    base("regia_detsim", 2, 2),
    base("regia_dlss", 35, 0),
    base("regia_editor", 17, 14),
    base("regia_framework", 6, 4),
    base("regia_input", 0, 1),
    base("regia_media", 1, 0),
    base("regia_net", 37, 9),
    base("regia_net_soak", 0, 5),
    // The solver bench keeps its own per-OS host probes (benches/solver_baseline/platform/).
    base("regia_physics", 0, 2),
    base("regia_platform", 0, 0),
    base("regia_procgen", 0, 1),
    base("regia_project_upgrade", 2, 0),
    base("regia_pt", 0, 1),
    base("regia_render", 22, 7),
    base("regia_rules", 0, 1),
    base("regia_scene", 0, 1),
    base("regia_steam", 0, 1),
    base("regia_terrain", 0, 2),
    base("regia_test_utils", 0, 1),
    base("regia_ui", 5, 0),
    base("regia_vfx", 0, 2),
    base("regia_viewer_pack", 1, 0),
    base("regia_xess", 2, 0),
    base("samples/boot_probe", 0, 1),
    base("samples/lookdev", 0, 12),
    base("samples/showcase", 0, 1),
    base("samples/vfx_lab", 0, 1),
    base("spikes/hot_reload", 0, 1),
    base("xtask", 7, 6),
];

const fn base(krate: &'static str, spellings: usize, literals: usize) -> Baseline {
    Baseline {
        krate,
        spellings,
        literals,
    }
}

fn baseline_of(krate: &str) -> Baseline {
    BASELINE
        .iter()
        .copied()
        .find(|b| b.krate == krate)
        .unwrap_or(Baseline {
            krate: "",
            spellings: 0,
            literals: 0,
        })
}

/// A class of port site, with the recipe that ports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Widen,
    Procfs,
    Syscall,
    FastPath,
    Desktop,
    FileWatch,
    Crash,
    Gpu,
    Cgroup,
    Decision,
    Android,
    Ported,
    Tooling,
    Test,
    Vendored,
    Mention,
    PlainUnix,
}

impl Class {
    const ALL: [Class; 17] = [
        Class::Widen,
        Class::Procfs,
        Class::Syscall,
        Class::FastPath,
        Class::Desktop,
        Class::FileWatch,
        Class::Crash,
        Class::Gpu,
        Class::Cgroup,
        Class::Decision,
        Class::Android,
        Class::Ported,
        Class::Tooling,
        Class::Test,
        Class::Vendored,
        Class::Mention,
        Class::PlainUnix,
    ];

    /// Short id used in the tables.
    fn id(self) -> &'static str {
        match self {
            Class::Widen => "widen",
            Class::Procfs => "procfs",
            Class::Syscall => "syscall",
            Class::FastPath => "fast-path",
            Class::Desktop => "desktop",
            Class::FileWatch => "file-watch",
            Class::Crash => "crash",
            Class::Gpu => "gpu",
            Class::Cgroup => "cgroup",
            Class::Decision => "linux-only",
            Class::Android => "android",
            Class::Ported => "ported",
            Class::Tooling => "tooling",
            Class::Test => "test",
            Class::Vendored => "vendored",
            Class::Mention => "mention",
            Class::PlainUnix => "posix",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Class::Widen => "Works unchanged: widen the cfg",
            Class::Procfs => "procfs or sysfs read",
            Class::Syscall => "Linux-only system call with a FreeBSD equivalent",
            Class::FastPath => "Linux-only fast path with a portable fallback",
            Class::Desktop => "Desktop integration",
            Class::FileWatch => "File watching at asset-tree scale",
            Class::Crash => "Crash handling and stack sampling",
            Class::Gpu => "GPU and driver probing",
            Class::Cgroup => "cgroup limits",
            Class::Decision => "Stays Linux-only by decision",
            Class::Android => "Android-only code",
            Class::Ported => "Already names FreeBSD",
            Class::Tooling => "Developer tooling on the build host",
            Class::Test => "Test-only",
            Class::Vendored => "Vendored third party",
            Class::Mention => "Mention in a comment or string",
            Class::PlainUnix => "Plain `unix` predicate",
        }
    }

    fn recipe(self) -> &'static str {
        match self {
            Class::Widen => {
                "The gated code is POSIX, ELF, X11 or Wayland code that is right on FreeBSD as written. Replace \
                 the Linux atom by the sanctioned spelling of the set the code really serves: \"Linux or FreeBSD \
                 desktop\" for a desktop arm, the wider row when Android or macOS already share it, `unix` when \
                 every Unix target takes the arm. Give a `not(..)` fallback arm the same list. When the crate \
                 has no `libc` (or other) dependency for FreeBSD, add it to the matching `Cargo.toml` target \
                 table. Run the FreeBSD cross-check for the crate; no behavior change on the other targets."
            }
            Class::Procfs => {
                "FreeBSD mounts no procfs by default and has no sysfs. Move the read behind the \
                 `regia_platform` seam when it is not there yet, and give the FreeBSD arm the `sysctl`, `kvm` \
                 or `libc` equivalent (`kern.proc.pid.<pid>` for process facts, `hw.*` and `kern.*` for the \
                 machine; `crates/regia_platform/src/platform/freebsd.rs` is the worked example). When FreeBSD \
                 has no equivalent, return the typed \"unavailable\" value the other targets return (`None`, \
                 `Unsupported`), never a made-up number. A literal that is only a path filter or a test fixture \
                 needs no port: keep it Linux-gated."
            }
            Class::Syscall => {
                "The call exists only on the Linux kernel but FreeBSD has one that does the same job: parent \
                 death `prctl(PR_SET_PDEATHSIG)` → `procctl(PROC_PDEATHSIG_CTL)`, thread affinity \
                 `sched_setaffinity` → `cpuset_setaffinity`, thread id `gettid` → `pthread_getthreadid_np`, \
                 event notification `epoll`/`eventfd`/`inotify` → `kqueue`, anonymous shared memory \
                 `memfd_create` → `memfd_create` (FreeBSD 13) or `shm_open(SHM_ANON)`, per-thread CPU clock \
                 `CLOCK_THREAD_CPUTIME_ID` (same name), `CLOCK_BOOTTIME` → `CLOCK_UPTIME` (does not count a \
                 suspend). Add a `target_os = \"freebsd\"` arm beside the Linux arm, behind the `regia_platform` \
                 seam when the crate has more than a handful of such sites, keep the same typed result, and \
                 extend the arm's test to FreeBSD. `crates/regia_platform/src/platform/freebsd.rs` is the \
                 worked example for `sysctl` and `procctl`."
            }
            Class::FastPath => {
                "The Linux arm is an optimization (batched or segmented socket sends, `io_uring`, allocator \
                 trimming, huge pages) and a portable arm already exists. Leave the Linux arm alone, make sure \
                 the fallback arm's cfg is the `not(..)` of the Linux arm's so FreeBSD takes it, and run the \
                 crate's tests on FreeBSD against the fallback. A FreeBSD fast path is a later, measured change."
            }
            Class::Desktop => {
                "Window-system and session integration: drag and drop, the virtual keyboard, the splash \
                 window, application identity, accessibility, power and idle inhibition, portals. X11 and \
                 Wayland protocol code is the same on FreeBSD: widen to \"Linux or FreeBSD desktop\", move the \
                 dependency from the Linux target table to that set, and fix the `libc` field types the \
                 cross-check reports (`socklen_t` fields in `msghdr` and `cmsghdr`). A site that talks to a \
                 Linux-only service (logind, a Linux input device node) gets a FreeBSD arm that returns the \
                 typed \"unavailable\" value until a backend exists."
            }
            Class::FileWatch => {
                "The watcher backend on FreeBSD is kqueue, which holds one descriptor per watched file. Do not \
                 widen an inotify arm. Whether an asset tree fits the descriptor limit is measured on the \
                 FreeBSD box before anything is changed; the choice between raising the limit, polling above \
                 a file count and watching directories only belongs to the asset-watch lane of \
                 `docs/freebsd-port.md` and gets its own decision record."
            }
            Class::Crash => {
                "Signal handlers, the signal context layout, minidump writing and stack sampling read \
                 per-OS structures. Give FreeBSD its own arm: `ucontext_t`/`mcontext_t` field names differ \
                 (`mc_rip`, `mc_rsp`, `mc_rbp`), thread ids come from `pthread_getthreadid_np`, and the \
                 `crash-handler` crate has no FreeBSD backend. Until the arm exists FreeBSD takes the fallback \
                 arm each site already has, which returns the typed \"unavailable\" value; do not widen a Linux \
                 arm that reads a signal context."
            }
            Class::Gpu => {
                "Driver and adapter probing: vendor quirks, driver file paths, NVIDIA procfs nodes, present \
                 timing, raw Vulkan handles through `ash`. Widen what is plain Vulkan or X11/Wayland (add \
                 FreeBSD to the `ash` target table with it); a probe that reads a Linux driver path gets a \
                 FreeBSD arm that returns the typed \"unavailable\" value. Check each widened site on the \
                 FreeBSD box with a real driver."
            }
            Class::Cgroup => {
                "FreeBSD has no cgroups. The FreeBSD arm returns the typed \"unavailable\" value (`None`); \
                 callers already handle it for the other targets. Do not substitute `rctl` or jail limits \
                 without a decision record."
            }
            Class::Decision => {
                "Not ported by decision (ADR-15360): the Steam client integration with its Steam Deck checks, \
                 DLSS and XeSS stay off FreeBSD by the owner's order, and XR is proposed as out. Leave the cfg \
                 as it is; the feature reports itself unavailable on FreeBSD through the path it already has \
                 for a host without it."
            }
            Class::Android => {
                "The file or the arm is compiled only for Android, or the path is read on an Android device \
                 (a command sent over `adb`). Nothing to port: a FreeBSD build never compiles or runs it."
            }
            Class::Ported => {
                "The predicate already names FreeBSD: the arm, or the fallback it negates, was written with \
                 FreeBSD in view. Nothing to do; the row is listed so the Linux line total stays equal to the \
                 plain search."
            }
            Class::Tooling => {
                "Code that runs on the developer's or the build farm's host (`xtask`, packaging, soak and \
                 bench drivers). Port it when the tool is needed on a FreeBSD host: apply the recipe of the \
                 class the gated code would have in an engine crate. Not needed for the runtime port."
            }
            Class::Test => {
                "A test, bench or example gated to Linux. After the crate's product sites are ported, widen \
                 the cfg when the test covers code that now runs on FreeBSD and its helpers are ported (a \
                 procfs helper needs the `procfs` recipe); leave it when it tests a Linux-only path. No product \
                 code changes."
            }
            Class::Vendored => {
                "Third-party source under `vendor/`. Do not respell it. When it lacks FreeBSD support the \
                 port needs, record the gap in the crate's vendoring notes and carry the smallest patch."
            }
            Class::Mention => {
                "The line names the cfg in a comment, a doc or a string, or belongs to a tool that prints or \
                 checks cfg text. Nothing to port; update the wording when the code it describes changes."
            }
            Class::PlainUnix => {
                "`unix` alone (with or without non-platform atoms) is the sanctioned spelling for POSIX code \
                 and now also selects FreeBSD. Nothing to respell: the crate's FreeBSD cross-check proves each \
                 site compiles, and a site that fails it is really Linux code and moves to the class that fits."
            }
        }
    }
}

/// When a rule applies to a site.
#[derive(Debug, Clone, Copy)]
enum When {
    /// Every site of the path.
    Always,
    /// The text occurs in the site's lines or the two lines after them. A site's lines are those of the
    /// predicate that covers it, or the one line of a literal or a mention.
    Needle(&'static str),
    /// The site is inside a module gated on `test`, its predicate holds only in a test build, or the
    /// file is a test, bench or example.
    InTest,
    /// The line is not part of a cfg predicate or a literal the scan read: a comment or a string.
    NotCode,
    /// The predicate names FreeBSD.
    NamesFreebsd,
}

/// One classification rule: sites of files whose path starts with `path`.
struct Rule {
    path: &'static str,
    when: When,
    class: Class,
}

/// The classification rules, first match wins. There is no default: a site no rule matches fails
/// the inventory.
const RULES: &[Rule] = &[
    // Third-party source, and this tool's own tables and fixtures.
    rule("vendor/", When::Always, Class::Vendored),
    rule("xtask/src/platform_cfg.rs", When::Always, Class::Mention),
    // Comments and strings that name the cfg.
    rule("crates/", When::NotCode, Class::Mention),
    rule("xtask/", When::NotCode, Class::Mention),
    // Features that stay off FreeBSD (ADR-15360).
    rule("crates/regia_dlss/", When::Always, Class::Decision),
    rule("crates/regia_xess/", When::Always, Class::Decision),
    rule("crates/regia_steam/", When::Always, Class::Decision),
    // Android-only files, and a path read on an Android device.
    rule(
        "crates/regia_platform/src/platform/android/",
        When::Always,
        Class::Android,
    ),
    rule(
        "crates/regia_platform/src/native_crash/android.rs",
        When::Always,
        Class::Android,
    ),
    rule(
        "crates/regia_editor/src/device_transport.rs",
        When::Needle("/proc/net/tcp"),
        Class::Android,
    ),
    // Predicates that already name FreeBSD.
    rule("crates/", When::NamesFreebsd, Class::Ported),
    // Tests, benches and examples.
    rule("crates/", When::InTest, Class::Test),
    rule("samples/", When::InTest, Class::Test),
    rule("xtask/", When::InTest, Class::Test),
    rule("crates/regia_test_utils/", When::Always, Class::Test),
    // The computer's name: `/etc/hostname` and the `hostname` command serve where procfs has none.
    rule(
        "crates/regia_cli/src/walkthrough/footage.rs",
        When::Needle("/proc/sys/kernel/hostname"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_core/src/privacy_share.rs",
        When::Needle("/proc/sys/kernel/hostname"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_presenter/src/scrub.rs",
        When::Needle("/proc/sys/kernel/hostname"),
        Class::Procfs,
    ),
    // regia_agent: the local endpoint (Unix sockets, peer credentials) and the start-up idle probe.
    rule(
        "crates/regia_agent_play/src/spacemouse.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_agent/src/startup_idle.rs",
        When::Always,
        Class::Procfs,
    ),
    // Whether another endpoint's owner is a zombie; FreeBSD takes the arm that trusts `kill(pid, 0)`.
    rule(
        "crates/regia_agent_content/src/endpoint_conflict.rs",
        When::Always,
        Class::Procfs,
    ),
    rule("crates/regia_agent/src/endpoint.rs", When::Always, Class::Widen),
    rule("crates/regia_agent/src/local", When::Always, Class::Widen),
    rule("crates/regia_agent/src/platform/", When::Always, Class::Widen),
    rule("crates/regia_agent/src/server.rs", When::Always, Class::Widen),
    // The executor's Steam Deck check reads the product name from sysfs.
    rule("crates/regia_app/src/executor.rs", When::Always, Class::Procfs),
    // `cfg(unix)` dependency tables.
    rule("crates/regia_asset/Cargo.toml", When::Always, Class::PlainUnix),
    rule("crates/regia_cli/Cargo.toml", When::Always, Class::PlainUnix),
    rule("crates/regia_net/Cargo.toml", When::Always, Class::PlainUnix),
    rule(
        "crates/regia_script_lua/Cargo.toml",
        When::Always,
        Class::PlainUnix,
    ),
    // The asset database's process liveness and lock-owner reads.
    rule(
        "crates/regia_asset_pipeline/src/db.rs",
        When::Always,
        Class::Procfs,
    ),
    // regia_cli: doctor reads the host; packaging and the play gate drive host tools.
    rule(
        "crates/regia_cli/src/commands/doctor.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_cli/src/commands/engine_update.rs",
        When::Always,
        Class::Tooling,
    ),
    rule(
        "crates/regia_cli/src/commands/package.rs",
        When::Always,
        Class::Tooling,
    ),
    rule(
        "crates/regia_cli/src/commands/package_",
        When::Always,
        Class::Tooling,
    ),
    rule(
        "crates/regia_cli/src/commands/play_gate.rs",
        When::Always,
        Class::Tooling,
    ),
    rule(
        "crates/regia_cli/src/play_physical.rs",
        When::Always,
        Class::Tooling,
    ),
    // The test fleet's CPU time and peak memory of its child processes.
    rule("crates/regia_cli/src/test_fleet.rs", When::Always, Class::Tooling),
    // regia_core: allocator trimming, the POSIX thread clock and open flags, residency reads.
    rule(
        "crates/regia_core/src/memory/release.rs",
        When::Always,
        Class::FastPath,
    ),
    rule(
        "crates/regia_core/src/profiling/thread_clock.rs",
        When::Always,
        Class::Widen,
    ),
    rule(
        "crates/regia_core/src/project_path.rs",
        When::Always,
        Class::Widen,
    ),
    rule(
        "crates/regia_core/src/residency/squeeze.rs",
        When::Always,
        Class::Cgroup,
    ),
    rule(
        "crates/regia_core/src/platform/mod.rs",
        When::Always,
        Class::Procfs,
    ),
    rule("crates/regia_core/src/residency/", When::Always, Class::Procfs),
    // The log relay's platform name and data directory.
    rule("crates/regia_crash/src/relay/", When::Always, Class::Widen),
    // The tick profiler's POSIX thread clock.
    rule("crates/regia_detsim/Cargo.toml", When::Always, Class::Widen),
    rule("crates/regia_detsim/src/platform/", When::Always, Class::Widen),
    // regia_editor: window identity, and process reads for loaded libraries and package jobs.
    rule(
        "crates/regia_editor/src/app_icon.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_editor/src/os_windows.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_editor/src/extension/load.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_editor/src/hot_reload/load.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_editor/src/package_job.rs",
        When::Always,
        Class::Procfs,
    ),
    // Launch timing: page-cache eviction and residency calls, and the process start time.
    rule(
        "crates/regia_editor/src/launch_timing.rs",
        When::Needle("linux_evict_"),
        Class::Syscall,
    ),
    rule(
        "crates/regia_editor/src/launch_timing.rs",
        When::Needle("cold_unavailable"),
        Class::Syscall,
    ),
    rule(
        "crates/regia_editor/src/launch_timing.rs",
        When::Needle("linux_resident_pages"),
        Class::Syscall,
    ),
    rule(
        "crates/regia_editor/src/launch_timing.rs",
        When::Needle("mod pages"),
        Class::Syscall,
    ),
    rule(
        "crates/regia_editor/src/launch_timing.rs",
        When::Always,
        Class::Procfs,
    ),
    // The pen probe reads the Linux input device list.
    rule(
        "crates/regia_editor/src/pen_probe.rs",
        When::Always,
        Class::Desktop,
    ),
    // regia_framework: native crash capture and the feedback bundle's system facts.
    rule("crates/regia_framework/Cargo.toml", When::Always, Class::Crash),
    rule(
        "crates/regia_framework/src/feedback/bundle.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_framework/src/feedback/native.rs",
        When::Always,
        Class::Crash,
    ),
    // The 3D mouse backend (a Linux input device node).
    rule("crates/regia_input/src/spacemouse/", When::Always, Class::Desktop),
    // regia_net: the gateway lookup, crash hooks of the hosted server, socket options and batching.
    rule(
        "crates/regia_net/src/port_map/route_table.rs",
        When::Always,
        Class::Syscall,
    ),
    rule(
        "crates/regia_net/src/port_map/platform/",
        When::Always,
        Class::Procfs,
    ),
    // The relay waits on a readiness set where there is one and reads every port elsewhere.
    rule("crates/regia_net/src/relay.rs", When::Always, Class::FastPath),
    rule(
        "crates/regia_net/src/server_host/platform/",
        When::Always,
        Class::Crash,
    ),
    rule(
        "crates/regia_net/src/socket",
        When::Needle("recv_batch"),
        Class::FastPath,
    ),
    rule(
        "crates/regia_net/src/socket",
        When::Needle("batches_receive"),
        Class::FastPath,
    ),
    rule(
        "crates/regia_net/src/socket",
        When::Needle("sockaddr_to_std"),
        Class::FastPath,
    ),
    rule("crates/regia_net/src/socket", When::Always, Class::Syscall),
    rule("crates/regia_net/src/stats.rs", When::Always, Class::Procfs),
    rule("crates/regia_net_soak/", When::Always, Class::Tooling),
    // regia_phys_gpu: the adapter picker's host name, and the benches.
    rule("crates/regia_phys_gpu/src/bin/", When::Always, Class::Tooling),
    rule("crates/regia_phys_gpu/src/picker.rs", When::Always, Class::Gpu),
    // regia_platform, the seam itself.
    rule("crates/regia_platform/Cargo.toml", When::Always, Class::Desktop),
    rule(
        "crates/regia_platform/src/background.rs",
        When::Always,
        Class::Syscall,
    ),
    rule(
        "crates/regia_platform/src/child_bind.rs",
        When::Needle("proc_stat"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/child_bind.rs",
        When::Needle("process_group_has_live_members"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/child_bind.rs",
        When::Needle("\"/proc"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/child_bind.rs",
        When::Always,
        Class::Syscall,
    ),
    rule(
        "crates/regia_platform/src/hid/",
        When::Needle("\"/sys/"),
        Class::Procfs,
    ),
    rule("crates/regia_platform/src/hid/", When::Always, Class::Desktop),
    rule(
        "crates/regia_platform/src/keymap.rs",
        When::Always,
        Class::Desktop,
    ),
    rule("crates/regia_platform/src/lib.rs", When::Always, Class::Desktop),
    rule("crates/regia_platform/src/procfs.rs", When::Always, Class::Procfs),
    // The desktop portal's color scheme over the session bus.
    rule(
        "crates/regia_platform/src/system_theme.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_platform/src/os_drop.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_platform/src/window_backend.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_platform/src/native_crash.rs",
        When::Always,
        Class::Crash,
    ),
    rule(
        "crates/regia_platform/src/platform/linux/cgroup.rs",
        When::Always,
        Class::Cgroup,
    ),
    rule(
        "crates/regia_platform/src/platform/linux/stack_sampling.rs",
        When::Always,
        Class::Crash,
    ),
    rule(
        "crates/regia_platform/src/stack_sampling",
        When::Always,
        Class::Crash,
    ),
    rule(
        "crates/regia_platform/src/platform/desktop.rs",
        When::Needle("os_info"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/platform/desktop.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("cgroup"),
        Class::Cgroup,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("target_env"),
        Class::FastPath,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("crate::services"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("fn read_trimmed"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("fn os_info"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("\"/proc"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Needle("\"/sys"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/platform/linux.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_platform/src/platform/mod.rs",
        When::Needle("target_env"),
        Class::FastPath,
    ),
    rule(
        "crates/regia_platform/src/platform/mod.rs",
        When::Needle("process_memory_limit_bytes"),
        Class::Cgroup,
    ),
    rule(
        "crates/regia_platform/src/platform/mod.rs",
        When::Always,
        Class::Desktop,
    ),
    rule(
        "crates/regia_platform/src/process.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/process_memory.rs",
        When::Needle("target_env"),
        Class::FastPath,
    ),
    rule(
        "crates/regia_platform/src/process_memory.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/services/mod.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/services/power.rs",
        When::Always,
        Class::Procfs,
    ),
    rule(
        "crates/regia_platform/src/services/parse.rs",
        When::Always,
        Class::Procfs,
    ),
    rule("crates/regia_platform/src/sleep.rs", When::Always, Class::Syscall),
    // regia_render: driver probing and present timing, the exit hook, the pre-device splash, XR.
    rule(
        "crates/regia_render/Cargo.toml",
        When::Needle("libc = "),
        Class::Widen,
    ),
    rule(
        "crates/regia_render/Cargo.toml",
        When::Needle("ash = "),
        Class::Gpu,
    ),
    rule("crates/regia_render/Cargo.toml", When::Always, Class::Desktop),
    rule("crates/regia_render/src/boot.rs", When::Always, Class::Desktop),
    rule("crates/regia_render/src/device.rs", When::Always, Class::Gpu),
    rule("crates/regia_render/src/gpu_select/", When::Always, Class::Gpu),
    rule(
        "crates/regia_render/src/pipeline_cache.rs",
        When::Always,
        Class::Gpu,
    ),
    rule("crates/regia_render/src/prepare/", When::Always, Class::Gpu),
    rule("crates/regia_render/src/present_timing", When::Always, Class::Gpu),
    rule(
        "crates/regia_render/src/profile.rs",
        When::Always,
        Class::Decision,
    ),
    rule("crates/regia_render/src/quality/", When::Always, Class::Gpu),
    rule(
        "crates/regia_render/src/pipeline_warm.rs",
        When::Always,
        Class::Widen,
    ),
    rule(
        "crates/regia_render/src/platform/linux.rs",
        When::Needle("\"/proc"),
        Class::Procfs,
    ),
    rule(
        "crates/regia_render/src/platform/linux.rs",
        When::Needle("splash"),
        Class::Desktop,
    ),
    rule(
        "crates/regia_render/src/platform/linux.rs",
        When::Always,
        Class::Gpu,
    ),
    rule(
        "crates/regia_render/src/platform/mod.rs",
        When::Needle("monotonic_clock_ns"),
        Class::Gpu,
    ),
    rule(
        "crates/regia_render/src/platform/mod.rs",
        When::Needle("splash"),
        Class::Desktop,
    ),
    rule(
        "crates/regia_render/src/platform/mod.rs",
        When::Needle("NativeSubmission"),
        Class::Desktop,
    ),
    rule(
        "crates/regia_render/src/platform/mod.rs",
        When::Always,
        Class::Widen,
    ),
    rule("crates/regia_render/src/upscaler/", When::Always, Class::Decision),
    rule(
        "crates/regia_render/src/xr_vulkan.rs",
        When::Always,
        Class::Decision,
    ),
    // Text input and accessibility on the desktop.
    rule("crates/regia_ui/src/a11y.rs", When::Always, Class::Desktop),
    rule("crates/regia_ui/src/text.rs", When::Always, Class::Desktop),
    // The per-user data directory: the XDG arm already covers FreeBSD.
    rule(
        "crates/regia_ui/src/script_pack.rs",
        When::Always,
        Class::PlainUnix,
    ),
    // Samples, spikes and xtask run on a developer or build-build-machine host.
    rule("samples/", When::Always, Class::Tooling),
    rule("spikes/", When::Always, Class::Tooling),
    rule("xtask/", When::Always, Class::Tooling),
];

const fn rule(path: &'static str, when: When, class: Class) -> Rule {
    Rule { path, when, class }
}

/// What put a line in the inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// The line contains the Linux `target_os` atom.
    LinuxLine,
    /// A predicate that mixes `unix` with an OS name starts here.
    UnixMix,
    /// A procfs or sysfs literal.
    Literal,
    /// A `Cargo.toml` target table that names Linux or `unix`.
    Table,
}

impl Kind {
    fn id(self) -> &'static str {
        match self {
            Kind::LinuxLine => "linux",
            Kind::UnixMix => "unix-mix",
            Kind::Literal => "literal",
            Kind::Table => "table",
        }
    }
}

/// One inventory row.
#[derive(Debug, Clone)]
struct Site {
    rel: String,
    line: usize,
    kinds: Vec<Kind>,
    /// The predicate or literal, or the trimmed line for a mention.
    text: String,
    in_test: bool,
    is_code: bool,
    class: Option<Class>,
}

/// The text the Linux `target_os` atom has in source.
fn linux_atom() -> String {
    format!("target_os = {:?}", "linux")
}

fn is_test_path(rel: &str) -> bool {
    rel.contains("/tests/")
        || rel.contains("/benches/")
        || rel.contains("/examples/")
        || rel.starts_with("examples/")
        || rel.starts_with("fuzz/")
        || rel.ends_with("/tests.rs")
        || rel.ends_with("_tests.rs")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max.saturating_sub(2)).collect();
    format!("{cut}..")
}

/// The inventory sites of one file and its count of plain `unix` predicates.
fn file_sites(scan: &FileScan) -> (Vec<Site>, usize) {
    let mut sites: BTreeMap<usize, Site> = BTreeMap::new();
    let test_path = is_test_path(&scan.rel);
    let mut add = |line: usize, kind: Kind, text: String, in_test: bool, is_code: bool| {
        let site = sites.entry(line).or_insert_with(|| Site {
            rel: scan.rel.clone(),
            line,
            kinds: Vec::new(),
            text: String::new(),
            in_test: false,
            is_code: false,
            class: None,
        });
        if !site.kinds.contains(&kind) {
            site.kinds.push(kind);
            site.kinds.sort();
        }
        if site.text.is_empty() || (is_code && !site.is_code) {
            site.text = text;
        } else if is_code && !site.text.contains(&text) {
            site.text = format!("{}; {text}", site.text);
        }
        site.in_test |= in_test;
        site.is_code |= is_code;
    };
    let mut plain_unix = 0;
    if scan.rel.ends_with(".rs") {
        let atom = linux_atom();
        for (index, raw) in scan.lines.iter().enumerate() {
            if !raw.contains(&atom) {
                continue;
            }
            let line = index + 1;
            let covering = scan.cfgs.iter().find(|c| (c.line..=c.last_line).contains(&line));
            let in_test =
                test_path || scan.in_test_range(line) || covering.is_some_and(|c| c.node.requires_test());
            match covering {
                Some(site) => add(line, Kind::LinuxLine, render(&site.node), in_test, true),
                None => add(line, Kind::LinuxLine, raw.trim().to_owned(), in_test, false),
            }
        }
        for lit in &scan.literals {
            let in_test = test_path || scan.in_test_range(lit.line);
            add(lit.line, Kind::Literal, format!("{:?}", lit.text), in_test, true);
        }
    }
    let atom = linux_atom();
    for site in &scan.cfgs {
        let text = render(&site.node);
        if site.origin == Origin::Table {
            if text.contains("linux") || site.node.has_unix_atom() {
                add(site.line, Kind::Table, text, false, true);
            }
            continue;
        }
        if !site.node.has_unix_atom() {
            continue;
        }
        if !site.node.has_os_atom() {
            plain_unix += 1;
            continue;
        }
        // A predicate already listed through one of its Linux lines keeps that row.
        let listed = (site.line..=site.last_line)
            .find(|line| scan.lines.get(line - 1).is_some_and(|raw| raw.contains(&atom)));
        let in_test = test_path || scan.in_test_range(site.line) || site.node.requires_test();
        add(listed.unwrap_or(site.line), Kind::UnixMix, text, in_test, true);
    }
    (sites.into_values().collect(), plain_unix)
}

/// The class the first matching rule gives `site`.
fn classify(site: &Site, scan: &FileScan) -> Option<Class> {
    let window = || {
        let last = scan
            .cfgs
            .iter()
            .filter(|c| (c.line..=c.last_line).contains(&site.line))
            .map(|c| c.last_line)
            .max()
            .unwrap_or(site.line);
        let from = site.line.saturating_sub(1);
        let to = (last + 2).min(scan.lines.len());
        scan.lines.get(from..to).unwrap_or_default().join("\n")
    };
    let freebsd = format!("target_os = {:?}", "freebsd");
    RULES
        .iter()
        .find(|rule| {
            site.rel.starts_with(rule.path)
                && match rule.when {
                    When::Always => true,
                    When::Needle(needle) => window().contains(needle),
                    When::InTest => site.in_test,
                    When::NotCode => !site.is_code,
                    When::NamesFreebsd => site.is_code && site.text.contains(&freebsd),
                }
        })
        .map(|rule| rule.class)
}

/// Everything the inventory lists.
#[derive(Debug, Clone, Default)]
struct Inventory {
    sites: Vec<Site>,
    /// Files with plain `unix` predicates and how many each has.
    plain_unix: Vec<(String, usize)>,
    /// Lines that contain the Linux `target_os` atom, in `.rs` files.
    linux_lines: usize,
}

fn inventory(scans: &[FileScan]) -> Inventory {
    let mut inv = Inventory::default();
    for scan in scans {
        let (mut sites, plain_unix) = file_sites(scan);
        for site in &mut sites {
            site.class = classify(site, scan);
        }
        inv.linux_lines += sites
            .iter()
            .filter(|s| s.kinds.contains(&Kind::LinuxLine))
            .count();
        inv.sites.extend(sites);
        if plain_unix > 0 {
            inv.plain_unix.push((scan.rel.clone(), plain_unix));
        }
    }
    inv
}

fn md_code(text: &str) -> String {
    format!("`{}`", text.replace('|', "\\|").replace('`', "'"))
}

/// The inventory as markdown.
fn inventory_markdown(inv: &Inventory) -> String {
    let mut out = String::new();
    let classified: Vec<(&Site, Class)> = inv.sites.iter().filter_map(|s| Some((s, s.class?))).collect();
    let plain_total: usize = inv.plain_unix.iter().map(|(_, n)| n).sum();
    let count = |kind: Kind| inv.sites.iter().filter(|s| s.kinds.contains(&kind)).count();
    // `writeln!` into a `String` cannot fail.
    let _ = writeln!(out, "# FreeBSD port inventory\n");
    let _ = writeln!(
        out,
        "Generated by `cargo xtask platform-cfg --write`; do not edit by hand. Regenerate after porting a\n\
         site or adding one; `cargo xtask platform-cfg --check-inventory` compares this file with a fresh\n\
         run. Line numbers are those of the tree the file was generated from. The classes and the rules\n\
         that assign them live in `xtask/src/platform_cfg.rs`; a site no rule matches fails the command,\n\
         so every row below was placed by a rule written for its file (ADR-15360).\n"
    );
    let _ = writeln!(out, "## What is listed\n");
    let _ = writeln!(
        out,
        "- **linux**: every line of a `.rs` file outside `target/` and dot directories that contains\n  \
         `{atom}`: {linux} lines, the count `grep -rn --include='*.rs' --exclude-dir=target\n  \
         --exclude-dir='.?*' '{atom}' .` prints.\n\
         - **unix-mix**: every cfg predicate that combines `unix` with an OS name, the spelling whose\n  \
         meaning changes when a new Unix target arrives: {mix} rows (a predicate that also has a\n  \
         **linux** line shares that row).\n\
         - **literal**: every string literal that starts with `/proc` or `/sys` as a path root: {literal} rows.\n\
         - **table**: every `Cargo.toml` target table whose cfg names Linux or `unix`: {table} rows.\n\
         - Plain `unix` predicates (no OS name in the predicate) are counted per file at the end:\n  \
         {plain_total} predicates in {plain_files} files.\n",
        atom = linux_atom(),
        linux = inv.linux_lines,
        mix = count(Kind::UnixMix),
        literal = count(Kind::Literal),
        table = count(Kind::Table),
        plain_files = inv.plain_unix.len(),
    );
    let _ = writeln!(out, "## Classes and recipes\n");
    for class in Class::ALL {
        let mut n = classified.iter().filter(|(_, c)| *c == class).count();
        if class == Class::PlainUnix {
            n += plain_total;
        }
        let _ = writeln!(
            out,
            "### {} (`{}`, {n})\n\n{}\n",
            class.title(),
            class.id(),
            class.recipe()
        );
    }
    let listed = Class::ALL;
    let mut matrix: BTreeMap<String, BTreeMap<Class, usize>> = BTreeMap::new();
    for (site, class) in &classified {
        *matrix
            .entry(crate_of(&site.rel))
            .or_default()
            .entry(*class)
            .or_default() += 1;
    }
    for (rel, n) in &inv.plain_unix {
        *matrix
            .entry(crate_of(rel))
            .or_default()
            .entry(Class::PlainUnix)
            .or_default() += n;
    }
    let mut linux_by_crate: BTreeMap<String, usize> = BTreeMap::new();
    for site in inv.sites.iter().filter(|s| s.kinds.contains(&Kind::LinuxLine)) {
        *linux_by_crate.entry(crate_of(&site.rel)).or_default() += 1;
    }
    let _ = writeln!(out, "## Sites per crate and class\n");
    let _ = writeln!(
        out,
        "`linux lines` is the crate's share of the **linux** line count above. The class columns count rows\n\
         of the site tables below and add up to `total`; the `posix` column counts the plain `unix`\n\
         predicates (listed per file at the end) and the `cfg(unix)` dependency tables.\n"
    );
    let header: Vec<&str> = listed.iter().map(|c| c.id()).collect();
    let _ = writeln!(out, "| crate | linux lines | {} | total |", header.join(" | "));
    let _ = writeln!(out, "|---|---:|{}---:|", "---:|".repeat(listed.len()));
    let mut totals: BTreeMap<Class, usize> = BTreeMap::new();
    for (krate, row) in &matrix {
        let cells: Vec<String> = listed
            .iter()
            .map(|c| row.get(c).map_or_else(|| "·".to_owned(), ToString::to_string))
            .collect();
        for (class, n) in row {
            *totals.entry(*class).or_default() += n;
        }
        let _ = writeln!(
            out,
            "| `{krate}` | {} | {} | {} |",
            linux_by_crate.get(krate).copied().unwrap_or(0),
            cells.join(" | "),
            row.values().sum::<usize>()
        );
    }
    let cells: Vec<String> = listed
        .iter()
        .map(|c| totals.get(c).copied().unwrap_or(0).to_string())
        .collect();
    let _ = writeln!(
        out,
        "| **total** | {} | {} | {} |\n",
        inv.linux_lines,
        cells.join(" | "),
        totals.values().sum::<usize>()
    );
    let _ = writeln!(out, "## Sites\n");
    let mut current = String::new();
    for (site, class) in &classified {
        let krate = crate_of(&site.rel);
        if krate != current {
            if !current.is_empty() {
                let _ = writeln!(out);
            }
            let _ = writeln!(
                out,
                "### `{krate}`\n\n| site | kind | predicate or literal | class |\n|---|---|---|---|"
            );
            current = krate;
        }
        let kinds: Vec<&str> = site.kinds.iter().map(|k| k.id()).collect();
        let _ = writeln!(
            out,
            "| `{}:{}` | {} | {} | {} |",
            site.rel,
            site.line,
            kinds.join(", "),
            md_code(&truncate(&site.text, 150)),
            class.id()
        );
    }
    let _ = writeln!(
        out,
        "\n## Plain `unix` predicates per file\n\n| file | predicates |\n|---|---:|"
    );
    for (rel, n) in &inv.plain_unix {
        let _ = writeln!(out, "| `{rel}` | {n} |");
    }
    out
}

/// Print the lint report; returns whether any selected crate is above its baseline.
fn report_lint(hits: &BTreeMap<String, CrateHits>, args: &Args) -> bool {
    let selected = |krate: &str| args.package.is_empty() || args.package.iter().any(|p| p == krate);
    let mut failed = false;
    let mut lower = Vec::new();
    let mut rows = Vec::new();
    let mut keys: Vec<&str> = hits.keys().map(String::as_str).collect();
    keys.extend(
        BASELINE
            .iter()
            .map(|b| b.krate)
            .filter(|k| !hits.contains_key(*k)),
    );
    keys.sort_unstable();
    let none = CrateHits::default();
    for krate in keys {
        let found = hits.get(krate).unwrap_or(&none);
        let base = baseline_of(krate);
        let (spellings, literals) = (found.spellings.len(), found.literals.len());
        let over = spellings > base.spellings || literals > base.literals;
        if selected(krate) {
            failed |= over;
            let show_spellings = args.list || !args.package.is_empty() || spellings > base.spellings;
            let show_literals = args.list || !args.package.is_empty() || literals > base.literals;
            for hit in found.spellings.iter().filter(|_| show_spellings) {
                println!("{}:{}: `{}`: {}", hit.rel, hit.line, hit.text, hit.advice);
            }
            for hit in found.literals.iter().filter(|_| show_literals) {
                println!("{}:{}: {}: {}", hit.rel, hit.line, hit.text, hit.advice);
            }
            if spellings < base.spellings {
                lower.push(format!(
                    "{krate}: the spelling baseline can be lowered to {spellings}"
                ));
            }
            if literals < base.literals {
                lower.push(format!(
                    "{krate}: the literal baseline can be lowered to {literals}"
                ));
            }
        }
        if spellings + literals > 0 || BASELINE.iter().any(|b| b.krate == krate) {
            rows.push((krate, spellings, base.spellings, literals, base.literals, over));
        }
    }
    println!(
        "{:<34} {:>9} {:>8}   {:>8} {:>8}",
        "crate", "spellings", "baseline", "literals", "baseline"
    );
    for (krate, spellings, base_s, literals, base_l, over) in rows {
        let mark = if over { "  ABOVE BASELINE" } else { "" };
        println!("{krate:<34} {spellings:>9} {base_s:>8}   {literals:>8} {base_l:>8}{mark}");
    }
    for line in lower {
        println!("platform-cfg: {line}");
    }
    failed
}

fn print_census(scans: &[FileScan], args: &Args) {
    let selected = |rel: &str| args.package.is_empty() || args.package.iter().any(|p| *p == crate_of(rel));
    let mut census: BTreeMap<String, (usize, u8, Verdict)> = BTreeMap::new();
    let mut unparsed = 0;
    for scan in scans.iter().filter(|s| selected(&s.rel)) {
        unparsed += scan.unparsed;
        if scan.unparsed > 0 {
            println!(
                "platform-cfg: {}: {} predicate(s) not read",
                scan.rel, scan.unparsed
            );
        }
        for site in &scan.cfgs {
            let mut found = Vec::new();
            units(&site.node, &mut found);
            for unit in found {
                let verdict = unit.verdict();
                census.entry(unit.text).or_insert((0, unit.mask, verdict)).0 += 1;
            }
        }
    }
    let mut rows: Vec<_> = census.into_iter().collect();
    rows.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    for (text, (n, mask, verdict)) in &rows {
        let verdict = match verdict {
            Verdict::Sanctioned => "ok".to_owned(),
            Verdict::Respell(spelling) => format!("spell as `{spelling}`"),
            Verdict::NoSpelling => "NO SPELLING".to_owned(),
        };
        println!("{n:5}  `{text}`  [{}]  {verdict}", target_names(*mask));
    }
    println!("platform-cfg: {unparsed} predicate(s) not read (macro metavariables or unknown forms)");
    // A row nothing in the selection spells, as written or negated, is a candidate for removal.
    let spelled = |cfg: &str| {
        rows.iter()
            .any(|(text, _)| text == cfg || *text == format!("not({cfg})"))
    };
    for row in SANCTIONED.iter().filter(|row| !spelled(row.cfg)) {
        println!(
            "platform-cfg: no site in this selection spells `{}` ({})",
            row.cfg, row.name
        );
    }
}

fn print_policy() {
    println!("| set | spelling | targets it selects |");
    println!("|---|---|---|");
    for (spelling, mask) in SANCTIONED_MASKS.iter() {
        println!(
            "| {} | `{}` | {} |",
            spelling.name,
            spelling.cfg,
            target_names(*mask)
        );
    }
}

fn print_baseline(hits: &BTreeMap<String, CrateHits>) {
    for (krate, found) in hits {
        if found.spellings.is_empty() && found.literals.is_empty() {
            continue;
        }
        println!(
            "    base({krate:?}, {}, {}),",
            found.spellings.len(),
            found.literals.len()
        );
    }
}

/// Rewrite the fixable spelling hits of the selected crates. Returns the number of rewrites.
fn apply_fixes(root: &Path, hits: &BTreeMap<String, CrateHits>, args: &Args) -> Result<usize> {
    let mut by_file: BTreeMap<&str, Vec<&(usize, usize, String)>> = BTreeMap::new();
    for (krate, found) in hits {
        if !args.package.iter().any(|p| p == krate) {
            continue;
        }
        for hit in &found.spellings {
            if let Some(fix) = &hit.fix {
                by_file.entry(hit.rel.as_str()).or_default().push(fix);
            }
        }
    }
    let mut applied = 0;
    for (rel, mut fixes) in by_file {
        let path = root.join(rel);
        let mut text =
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        // Later ranges first, so earlier offsets stay valid.
        fixes.sort_by_key(|fix| std::cmp::Reverse(fix.0));
        for (start, end, spelling) in fixes {
            text.replace_range(*start..*end, spelling);
            applied += 1;
        }
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        println!("platform-cfg: rewrote {rel}");
    }
    Ok(applied)
}

/// Build the inventory text, or list the unclassified sites and return `None`.
fn build_inventory(scans: &[FileScan]) -> Option<String> {
    let inv = inventory(scans);
    let by_rel: BTreeMap<&str, &FileScan> = scans.iter().map(|s| (s.rel.as_str(), s)).collect();
    let unclassified: Vec<&Site> = inv.sites.iter().filter(|s| s.class.is_none()).collect();
    if unclassified.is_empty() {
        return Some(inventory_markdown(&inv));
    }
    for site in &unclassified {
        let kinds: Vec<&str> = site.kinds.iter().map(|k| k.id()).collect();
        let test = if site.in_test { " [test]" } else { "" };
        let code = if site.is_code { "" } else { " [not code]" };
        eprintln!(
            "{}:{}: unclassified ({}){test}{code}: {}",
            site.rel,
            site.line,
            kinds.join(", "),
            site.text
        );
        if let Some(scan) = by_rel.get(site.rel.as_str()) {
            for raw in scan.lines.iter().skip(site.line).take(3) {
                eprintln!("      | {}", truncate(raw.trim_end(), 140));
            }
        }
    }
    eprintln!(
        "platform-cfg: {} site(s) match no rule; add a rule for each file to RULES in {SELF_PATH}",
        unclassified.len()
    );
    None
}

/// Run the command; prints the report and returns the exit code.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    if args.print_policy {
        print_policy();
        return Ok(ExitCode::SUCCESS);
    }
    let scans = scan_tree(root)?;
    if args.census {
        print_census(&scans, args);
        return Ok(ExitCode::SUCCESS);
    }
    if args.inventory || args.write || args.check_inventory {
        let Some(text) = build_inventory(&scans) else {
            return Ok(ExitCode::FAILURE);
        };
        let path = root.join(INVENTORY);
        if args.write {
            std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
            println!("platform-cfg: wrote {INVENTORY}");
        } else if args.check_inventory {
            let current =
                std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            if current != text {
                eprintln!("platform-cfg: {INVENTORY} is stale; run `cargo xtask platform-cfg --write`");
                return Ok(ExitCode::FAILURE);
            }
            println!("platform-cfg: {INVENTORY} is current");
        } else {
            print!("{text}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let hits = lint(&scans);
    if args.print_baseline {
        print_baseline(&hits);
        return Ok(ExitCode::SUCCESS);
    }
    if args.fix {
        anyhow::ensure!(!args.package.is_empty(), "--fix needs at least one -p <crate>");
        let applied = apply_fixes(root, &hits, args)?;
        println!("platform-cfg: {applied} spelling(s) rewritten; run rustfmt on the changed files");
        return Ok(ExitCode::SUCCESS);
    }
    if report_lint(&hits, args) {
        println!(
            "platform-cfg: FAILED: a crate is above its baseline. Spell each platform set as \
             {POLICY_DOC} § 8 lists it, and read procfs and sysfs behind the regia_platform seam"
        );
        return Ok(ExitCode::FAILURE);
    }
    println!("platform-cfg: ok");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict_of(cfg: &str) -> Vec<(String, Verdict)> {
        let node = parse_pred(cfg).unwrap_or_else(|| panic!("`{cfg}` does not parse"));
        let mut found = Vec::new();
        units(&node, &mut found);
        found.into_iter().map(|u| (u.text.clone(), u.verdict())).collect()
    }

    fn respell(spelling: &str) -> Verdict {
        Verdict::Respell(spelling.to_owned())
    }

    #[test]
    fn every_sanctioned_spelling_parses_to_its_own_canonical_text() {
        assert_eq!(SANCTIONED_MASKS.len(), SANCTIONED.len());
        for spelling in SANCTIONED {
            let node =
                parse_pred(spelling.cfg).unwrap_or_else(|| panic!("`{}` does not parse", spelling.cfg));
            assert_eq!(render(&node), spelling.cfg, "{}", spelling.name);
        }
    }

    #[test]
    fn no_two_sanctioned_spellings_select_the_same_targets() {
        for (i, (a, mask_a)) in SANCTIONED_MASKS.iter().enumerate() {
            assert!(
                *mask_a != 0 && *mask_a != EVERY,
                "`{}` selects nothing or everything",
                a.cfg
            );
            for (b, mask_b) in SANCTIONED_MASKS.iter().skip(i + 1) {
                assert_ne!(mask_a, mask_b, "`{}` and `{}`", a.cfg, b.cfg);
            }
        }
    }

    #[test]
    fn sanctioned_spellings_and_their_negations_pass() {
        for spelling in SANCTIONED {
            assert_eq!(
                verdict_of(spelling.cfg),
                vec![(spelling.cfg.to_owned(), Verdict::Sanctioned)]
            );
            let negated = format!("not({})", spelling.cfg);
            assert_eq!(verdict_of(&negated), vec![(negated.clone(), Verdict::Sanctioned)]);
        }
    }

    #[test]
    fn a_subtractive_unix_spelling_is_told_the_additive_one() {
        let desktop = r#"any(target_os = "linux", target_os = "freebsd")"#;
        let subtractive =
            r#"all(unix, not(any(target_os = "android", target_os = "macos", target_os = "ios")))"#;
        assert_eq!(
            verdict_of(subtractive),
            vec![(subtractive.to_owned(), respell(desktop))]
        );
        // The same set with opaque atoms beside it: the platform children are judged together.
        let mixed = r#"all(unix, not(target_os = "android"), not(target_os = "macos"), not(target_os = "ios"), feature = "window")"#;
        let group =
            r#"all(unix, not(target_os = "android"), not(target_os = "macos"), not(target_os = "ios"))"#;
        assert_eq!(verdict_of(mixed), vec![(group.to_owned(), respell(desktop))]);
    }

    #[test]
    fn order_and_synonyms_are_respelled() {
        let kernel = r#"any(target_os = "linux", target_os = "android")"#;
        let swapped = r#"any(target_os = "android", target_os = "linux")"#;
        assert_eq!(verdict_of(swapped), vec![(swapped.to_owned(), respell(kernel))]);
        let os_windows = r#"target_os = "windows""#;
        assert_eq!(
            verdict_of(os_windows),
            vec![(os_windows.to_owned(), respell("windows"))]
        );
        let family = r#"target_family = "unix""#;
        assert_eq!(verdict_of(family), vec![(family.to_owned(), respell("unix"))]);
        let wasm = r#"target_family = "wasm""#;
        assert_eq!(
            verdict_of(wasm),
            vec![(wasm.to_owned(), respell(r#"target_arch = "wasm32""#))]
        );
    }

    #[test]
    fn opaque_atoms_do_not_hide_or_join_platform_units() {
        // One platform child beside opaque ones is judged alone.
        let gnu = r#"all(target_os = "linux", target_env = "gnu")"#;
        assert_eq!(
            verdict_of(gnu),
            vec![(r#"target_os = "linux""#.to_owned(), Verdict::Sanctioned)]
        );
        // The platform children of a mixed `any` are judged in the order written.
        let with_test = r#"any(target_os = "linux", target_os = "android", test)"#;
        let kernel = r#"any(target_os = "linux", target_os = "android")"#;
        assert_eq!(
            verdict_of(with_test),
            vec![(kernel.to_owned(), Verdict::Sanctioned)]
        );
        // Units in different branches stay separate.
        let branches = r#"any(all(target_os = "linux", feature = "a"), all(windows, feature = "b"))"#;
        assert_eq!(
            verdict_of(branches),
            vec![
                (r#"target_os = "linux""#.to_owned(), Verdict::Sanctioned),
                ("windows".to_owned(), Verdict::Sanctioned)
            ]
        );
        assert_eq!(verdict_of(r#"all(feature = "a", test)"#), vec![]);
    }

    #[test]
    fn a_set_without_a_row_has_no_spelling() {
        let odd = r#"any(target_os = "freebsd", target_os = "ios")"#;
        assert_eq!(verdict_of(odd), vec![(odd.to_owned(), Verdict::NoSpelling)]);
        // An OS the engine does not build for selects nothing.
        let other = r#"target_os = "netbsd""#;
        assert_eq!(verdict_of(other), vec![(other.to_owned(), Verdict::NoSpelling)]);
    }

    const SAMPLE: &str = r##"
//! Module docs: #[cfg(target_os = "windows")] in a comment is not a predicate.
#[cfg(all(unix, not(target_os = "macos")))]
fn a() {}
/* block #[cfg(target_os = "windows")] /* nested */ still a comment */
#[cfg(any(
    target_os = "linux",
    target_os = "android",
))]
fn b() -> &'static str {
    let _quote = '"';
    let _escaped = '\'';
    let _raw = r#"#[cfg(target_os = "windows")] "/sys/in/raw""#;
    if cfg!(target_os = "windows") { "w" } else { "/proc/self/statm" }
}
#[cfg_attr(target_os = "windows", allow(dead_code))]
#[cfg_attr(docsrs, doc(cfg(target_os = "windows")))]
fn c() { let _ = ("/sys", "/system", "proc/x", b"/proc/1/stat"); }
#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    fn t() {}
}
#[cfg(target_os = "linux")]
fn after() {}
"##;

    #[test]
    fn the_scan_reads_predicates_and_literals_but_not_comments_or_other_strings() {
        let scan = scan_rust("crates/demo/src/lib.rs", SAMPLE);
        let read: Vec<(usize, Origin, String)> = scan
            .cfgs
            .iter()
            .map(|c| (c.line, c.origin, render(&c.node)))
            .collect();
        assert_eq!(
            read,
            vec![
                (
                    3,
                    Origin::Attr,
                    r#"all(unix, not(target_os = "macos"))"#.to_owned()
                ),
                (
                    6,
                    Origin::Attr,
                    r#"any(target_os = "linux", target_os = "android")"#.to_owned()
                ),
                (14, Origin::Macro, r#"target_os = "windows""#.to_owned()),
                (16, Origin::CfgAttr, r#"target_os = "windows""#.to_owned()),
                (17, Origin::CfgAttr, "docsrs".to_owned()),
                (19, Origin::Attr, "test".to_owned()),
                (21, Origin::Attr, r#"target_os = "linux""#.to_owned()),
                (24, Origin::Attr, r#"target_os = "linux""#.to_owned()),
            ]
        );
        assert_eq!(scan.cfgs[1].last_line, 9);
        let literals: Vec<(usize, &str)> = scan.literals.iter().map(|l| (l.line, l.text.as_str())).collect();
        assert_eq!(
            literals,
            vec![(14, "/proc/self/statm"), (18, "/sys"), (18, "/proc/1/stat")]
        );
        assert!(scan.in_test_range(21));
        assert!(!scan.in_test_range(24));
        assert_eq!(scan.unparsed, 0);
    }

    #[test]
    fn hits_carry_the_line_the_advice_and_a_rewrite() {
        let scan = scan_rust("crates/demo/src/lib.rs", SAMPLE);
        let hits = spelling_hits(&scan);
        let lines: Vec<(usize, &str)> = hits.iter().map(|h| (h.line, h.advice.as_str())).collect();
        assert_eq!(
            lines,
            vec![
                (3, "no sanctioned spelling selects linux, freebsd, android, ios"),
                (14, "spell as `windows`"),
                (16, "spell as `windows`"),
            ]
        );
        let mut text = SAMPLE.to_owned();
        let mut fixes: Vec<&(usize, usize, String)> = hits.iter().filter_map(|h| h.fix.as_ref()).collect();
        fixes.sort_by_key(|fix| std::cmp::Reverse(fix.0));
        for (start, end, spelling) in fixes {
            text.replace_range(*start..*end, spelling);
        }
        assert!(text.contains("if cfg!(windows) {"));
        assert!(text.contains("#[cfg_attr(windows, allow(dead_code))]"));
        assert_eq!(
            spelling_hits(&scan_rust("crates/demo/src/lib.rs", &text)).len(),
            1
        );
    }

    #[test]
    fn manifest_target_tables_are_read() {
        let manifest = "[package]\nname = \"demo\"\n\n[target.'cfg(target_os = \"linux\")'.dependencies]\nlibc = \"0.2\"\n\n\
                        [target.\"cfg(all(unix, not(target_vendor = \\\"apple\\\")))\".dependencies.drm]\nversion = \"1\"\n\n\
                        [target.x86_64-unknown-linux-gnu.dependencies]\n";
        let scan = scan_manifest("crates/demo/Cargo.toml", manifest);
        let read: Vec<(usize, String)> = scan.cfgs.iter().map(|c| (c.line, render(&c.node))).collect();
        assert_eq!(
            read,
            vec![
                (4, r#"target_os = "linux""#.to_owned()),
                (7, r#"all(unix, not(target_vendor = "apple"))"#.to_owned()),
            ]
        );
        assert!(scan.cfgs.iter().all(|c| c.origin == Origin::Table));
        // A table spelling is reported but never rewritten.
        let hits = spelling_hits(&scan);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].fix, None);
    }

    #[test]
    fn crate_keys_follow_the_directory_layout() {
        assert_eq!(crate_of("crates/regia_core/src/lib.rs"), "regia_core");
        assert_eq!(crate_of("samples/lookdev/src/chase.rs"), "samples/lookdev");
        assert_eq!(crate_of("vendor/gilrs/src/lib.rs"), "vendor/gilrs");
        assert_eq!(crate_of("xtask/src/main.rs"), "xtask");
        assert_eq!(crate_of("tools/web_browser_smoke.rs"), "tools");
        assert_eq!(crate_of("Cargo.toml"), "Cargo.toml");
    }

    #[test]
    fn inventory_rows_merge_kinds_and_mark_mentions_and_tests() {
        let scan = scan_rust("crates/demo/src/lib.rs", SAMPLE);
        let (sites, plain_unix) = file_sites(&scan);
        let rows: Vec<(usize, Vec<Kind>, bool, bool)> = sites
            .iter()
            .map(|s| (s.line, s.kinds.clone(), s.is_code, s.in_test))
            .collect();
        assert_eq!(
            rows,
            vec![
                (3, vec![Kind::UnixMix], true, false),
                (7, vec![Kind::LinuxLine], true, false),
                (14, vec![Kind::Literal], true, false),
                (18, vec![Kind::Literal], true, false),
                (21, vec![Kind::LinuxLine], true, true),
                (24, vec![Kind::LinuxLine], true, false),
            ]
        );
        assert_eq!(plain_unix, 0);
        let plain = scan_rust(
            "crates/demo/src/a.rs",
            "#[cfg(unix)]\nfn a() {}\n#[cfg(all(unix, feature = \"x\"))]\nfn b() {}\n",
        );
        assert_eq!(file_sites(&plain).1, 2);
        let mention = scan_rust(
            "crates/demo/src/b.rs",
            "// widen `target_os = \"linux\"` here\nfn a() {}\n",
        );
        let (sites, _) = file_sites(&mention);
        assert_eq!(sites.len(), 1);
        assert!(!sites[0].is_code);
    }

    #[test]
    fn only_a_predicate_that_needs_a_test_build_marks_a_test_site() {
        let needs = |text: &str| parse_pred(text).is_some_and(|node| node.requires_test());
        assert!(needs("test"));
        assert!(needs(r#"all(test, target_os = "linux")"#));
        assert!(needs(r#"any(test, all(test, unix))"#));
        assert!(!needs(r#"any(target_os = "linux", test)"#));
        assert!(!needs(r#"any(target_os = "linux", all(test, unix))"#));
        assert!(!needs("not(test)"));
    }

    #[test]
    fn every_rule_names_a_path_and_no_rule_is_shadowed_by_an_earlier_always_rule() {
        for (i, rule) in RULES.iter().enumerate() {
            assert!(
                !rule.path.is_empty() || !matches!(rule.when, When::Always),
                "rule {i} is a catch-all"
            );
            for earlier in &RULES[..i] {
                let shadowed = matches!(earlier.when, When::Always) && rule.path.starts_with(earlier.path);
                assert!(
                    !shadowed,
                    "rule {i} (`{}`) can never match after `{}`",
                    rule.path, earlier.path
                );
            }
        }
    }

    #[test]
    fn the_policy_page_names_every_sanctioned_spelling() -> Result<()> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(POLICY_DOC);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        for spelling in SANCTIONED {
            assert!(
                text.contains(&format!("`{}`", spelling.cfg)),
                "{POLICY_DOC} does not name `{}` ({})",
                spelling.cfg,
                spelling.name
            );
        }
        Ok(())
    }

    #[test]
    fn the_baseline_keeps_the_seam_crates_at_zero_spellings() {
        for krate in ["regia_core", "regia_platform"] {
            assert_eq!(baseline_of(krate).spellings, 0, "{krate}");
        }
        assert_eq!(baseline_of("regia_platform").literals, 0);
        let mut keys: Vec<&str> = BASELINE.iter().map(|b| b.krate).collect();
        let before = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), before, "a crate has two baseline rows");
    }
}
