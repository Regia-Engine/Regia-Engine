// SPDX-License-Identifier: MPL-2.0
//! `check-gpu-devices`: fail when a multi-test GPU binary opens a fresh headless device per test.
//!
//! ADR-1439: concurrent `RenderDevice::headless()` create-and-drop in one process live-locks the
//! NVIDIA driver (ADR-1438). A binary is clean when every such test uses `shared_headless`, one
//! `OnceLock` / `get_or_init`, `serial_device`, or holds `SERIAL_GPU` for the whole test body.
//! `crates/regia_render/src` unit tests are out of scope (they open devices on purpose). Integration
//! tests are in scope. The check is a source scan of one file's call graph, same rules as the
//! ADR-8618 inventory. It is not a `preflight` step.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Context;

/// One function after comments and strings are blanked.
struct FnRec {
    name: String,
    is_test: bool,
    ignored: bool,
    fresh: bool,
    shared: bool,
    locks: bool,
    returns_guard: bool,
    calls: Vec<String>,
    external_headless: bool,
    fresh_sites: usize,
    two_ctors: bool,
    lines: usize,
}

struct SourceInfo {
    unsafe_tests: Vec<String>,
    sites: usize,
    two_ctors: bool,
}

struct Finding {
    binary: String,
    tests: Vec<String>,
    sites: usize,
    own_device: bool,
}

struct Gates {
    editor: bool,
    looks: bool,
    viewer: bool,
}

#[derive(Clone, Copy)]
enum Strip {
    Code,
    Line,
    Block,
    Str,
    Raw { hashes: usize },
}

fn compile(pattern: &str) -> regex::Regex {
    match regex::Regex::new(pattern) {
        Ok(re) => re,
        Err(err) => panic!("check-gpu-devices pattern is invalid: {pattern}: {err}"),
    }
}

fn fresh_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(
            r"RenderDevice::headless\(\)|RenderDevice::headless_with_flags|RenderDevice::headless_with_profile|RenderDevice::new\(",
        )
    })
}

fn fn_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?(?:async[ \t]+)?fn[ \t]+([A-Za-z_][A-Za-z0-9_]*)")
    })
}

fn call_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    // The regex crate has no look-around. A word boundary is the same cut for an ASCII identifier.
    RE.get_or_init(|| compile(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\("))
}

fn lock_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| compile(r"\bSERIAL(?:_GPU)?\b"))
}

fn own_device_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(
            r"frame_path_counters|headless_with_flags|headless_with_profile|per_device|other_than_the_ngx|another_device",
        )
    })
}

fn own_name_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(
            r"compiles_nothing|compiles_no|creates_nothing|creates_no|no_pipeline|no_bind|fresh_renderer|per_device|another_device",
        )
    })
}

fn mod_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?mod[ \t]+([A-Za-z_][A-Za-z0-9_]*)[ \t]*;")
    })
}

fn skipped_call(name: &str) -> bool {
    name.starts_with("assert")
        || matches!(
            name,
            "if" | "while"
                | "for"
                | "match"
                | "loop"
                | "return"
                | "fn"
                | "async"
                | "await"
                | "break"
                | "continue"
                | "else"
                | "in"
                | "where"
                | "move"
                | "unsafe"
                | "const"
                | "static"
                | "type"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "pub"
                | "crate"
                | "super"
                | "self"
                | "Self"
                | "true"
                | "false"
                | "as"
                | "ref"
                | "mut"
                | "box"
                | "yield"
                | "vec"
                | "format"
                | "println"
                | "eprintln"
                | "write"
                | "writeln"
                | "panic"
                | "todo"
                | "unreachable"
                | "dbg"
                | "Some"
                | "Ok"
                | "Err"
                | "Box"
                | "Arc"
                | "Vec"
                | "String"
        )
}

fn push_blank(ch: char, out: &mut String) {
    if ch == '\n' {
        out.push('\n');
    } else {
        for _ in 0..ch.len_utf8() {
            out.push(' ');
        }
    }
}

fn raw_open_hashes(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'r') {
        return None;
    }
    let mut j = i + 1;
    let mut hashes = 0usize;
    while chars.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    if hashes > 0 && chars.get(j) == Some(&'"') {
        Some(hashes)
    } else {
        None
    }
}

fn raw_close_at(chars: &[char], i: usize, hashes: usize) -> bool {
    if chars.get(i) != Some(&'"') {
        return false;
    }
    for k in 1..=hashes {
        if chars.get(i + k) != Some(&'#') {
            return false;
        }
    }
    true
}

fn step_code(chars: &[char], i: usize, out: &mut String, mode: &mut Strip) -> usize {
    let ch = chars[i];
    let nxt = chars.get(i + 1).copied();
    if ch == '/' && nxt == Some('/') {
        push_blank('/', out);
        push_blank('/', out);
        *mode = Strip::Line;
        return i + 2;
    }
    if ch == '/' && nxt == Some('*') {
        push_blank('/', out);
        push_blank('*', out);
        *mode = Strip::Block;
        return i + 2;
    }
    if let Some(hashes) = raw_open_hashes(chars, i) {
        let mut j = i;
        while j < chars.len() {
            let c = chars[j];
            push_blank(c, out);
            j += 1;
            if c == '"' {
                break;
            }
        }
        *mode = Strip::Raw { hashes };
        return j;
    }
    if ch == '"' {
        push_blank('"', out);
        *mode = Strip::Str;
        return i + 1;
    }
    if ch == '\''
        && let (Some(mid), Some('\'')) = (nxt, chars.get(i + 2).copied())
        && mid != '\\'
    {
        push_blank('\'', out);
        push_blank(mid, out);
        push_blank('\'', out);
        return i + 3;
    }
    out.push(ch);
    i + 1
}

fn step_line(chars: &[char], i: usize, out: &mut String, mode: &mut Strip) -> usize {
    if chars[i] == '\n' {
        *mode = Strip::Code;
        return i;
    }
    push_blank(chars[i], out);
    i + 1
}

fn step_block(chars: &[char], i: usize, out: &mut String, mode: &mut Strip) -> usize {
    if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
        push_blank('*', out);
        push_blank('/', out);
        *mode = Strip::Code;
        return i + 2;
    }
    push_blank(chars[i], out);
    i + 1
}

fn step_str(chars: &[char], i: usize, out: &mut String, mode: &mut Strip) -> usize {
    if chars[i] == '\\' {
        push_blank('\\', out);
        if let Some(next) = chars.get(i + 1).copied() {
            push_blank(next, out);
            return i + 2;
        }
        return i + 1;
    }
    if chars[i] == '"' {
        push_blank('"', out);
        *mode = Strip::Code;
        return i + 1;
    }
    push_blank(chars[i], out);
    i + 1
}

fn step_raw(chars: &[char], i: usize, hashes: usize, out: &mut String, mode: &mut Strip) -> usize {
    if raw_close_at(chars, i, hashes) {
        push_blank('"', out);
        for _ in 0..hashes {
            push_blank('#', out);
        }
        *mode = Strip::Code;
        return i + 1 + hashes;
    }
    push_blank(chars[i], out);
    i + 1
}

fn strip_code(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut mode = Strip::Code;
    let mut i = 0;
    while i < chars.len() {
        let hashes = match mode {
            Strip::Raw { hashes } => hashes,
            _ => 0,
        };
        i = match mode {
            Strip::Code => step_code(&chars, i, &mut out, &mut mode),
            Strip::Line => step_line(&chars, i, &mut out, &mut mode),
            Strip::Block => step_block(&chars, i, &mut out, &mut mode),
            Strip::Str => step_str(&chars, i, &mut out, &mut mode),
            Strip::Raw { .. } => step_raw(&chars, i, hashes, &mut out, &mut mode),
        };
    }
    out
}

fn brace_end(text: &str, open_at: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = open_at;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len().saturating_sub(1)
}

struct Span {
    name: String,
    sig_start: usize,
    body_open: usize,
    body_close: usize,
}

fn find_body_open(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut angle = 0i32;
    while i < bytes.len() {
        let c = bytes[i];
        if c >= 128 {
            i += 1;
            continue;
        }
        match c {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' if paren == 0 && bracket == 0 => angle += 1,
            b'>' if angle > 0 && paren == 0 && bracket == 0 => angle -= 1,
            b'{' if paren == 0 && bracket == 0 && angle == 0 => return Some(i),
            b';' if paren == 0 && bracket == 0 && angle == 0 => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_functions(stripped: &str) -> Vec<Span> {
    let mut fns = Vec::new();
    for found in fn_re().captures_iter(stripped) {
        let (Some(name), Some(whole)) = (found.get(1), found.get(0)) else {
            continue;
        };
        let name = name.as_str().to_string();
        let sig_start = whole.start();
        let sig_end = whole.end();
        let Some(body_open) = find_body_open(stripped, sig_end) else {
            continue;
        };
        fns.push(Span {
            name,
            sig_start,
            body_open,
            body_close: brace_end(stripped, body_open),
        });
    }
    fns
}

fn direct_body(stripped: &str, span: &Span, all: &[Span]) -> String {
    let start = span.body_open + 1;
    let end = span.body_close;
    if end <= start {
        return String::new();
    }
    let mut chars: Vec<char> = stripped[start..end].chars().collect();
    for other in all {
        if other.sig_start == span.sig_start {
            continue;
        }
        if other.sig_start > span.body_open && other.body_close < span.body_close {
            let rel_s = stripped[start..other.sig_start].chars().count();
            let rel_e = stripped[start..other.body_close].chars().count();
            for ch in chars.iter_mut().take(rel_e).skip(rel_s) {
                if *ch != '\n' {
                    *ch = ' ';
                }
            }
        }
    }
    chars.into_iter().collect()
}

fn classify(body: &str, signature: &str) -> FnRec {
    let fresh_hits = fresh_re().find_iter(body).count();
    let singleton = (body.contains("get_or_init") && fresh_hits > 0) || body.contains("static SHARED");
    let shares = body.contains("shared_headless(") || singleton;
    let mut calls = Vec::new();
    for found in call_re().captures_iter(body) {
        let Some(name) = found.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if skipped_call(name) {
            continue;
        }
        calls.push(name.to_string());
    }
    FnRec {
        name: String::new(),
        is_test: false,
        ignored: false,
        fresh: fresh_hits > 0 && !shares,
        shared: shares || body.contains("serial_device("),
        locks: lock_re().is_match(body),
        // An `RwLock`'s write side is exclusive like a `Mutex` (ADR-11276); its read side is shared, so not a guard.
        returns_guard: signature.contains("MutexGuard")
            || signature.contains("SerialGpu")
            || signature.contains("RwLockWriteGuard"),
        external_headless: calls.iter().any(|name| name == "headless_device"),
        calls,
        fresh_sites: if singleton { 0 } else { fresh_hits },
        two_ctors: fresh_hits >= 2 && !singleton,
        lines: body.bytes().filter(|byte| *byte == b'\n').count() + 1,
    }
}

fn function_records(stripped: &str) -> Vec<FnRec> {
    let spans = find_functions(stripped);
    let mut prev_end = 0usize;
    let mut fns = Vec::with_capacity(spans.len());
    for span in &spans {
        let gap = if prev_end <= span.sig_start {
            &stripped[prev_end..span.sig_start]
        } else {
            ""
        };
        let body = direct_body(stripped, span, &spans);
        let signature = &stripped[span.sig_start..span.body_open];
        let mut rec = classify(&body, signature);
        rec.name = span.name.clone();
        rec.is_test = gap.contains("#[test") || gap.contains("#[tokio::test") || gap.contains("#[rstest");
        rec.ignored = gap.contains("#[ignore");
        prev_end = prev_end.max(span.body_close.saturating_add(1));
        fns.push(rec);
    }
    fns
}

fn device_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("device")
        || lower.contains("renderer")
        || lower.contains("headless")
        || lower.contains("gpu")
}

fn no_headless_fn(by_name: &HashMap<String, Vec<usize>>) -> bool {
    by_name.get("headless_device").is_none_or(|ids| ids.is_empty())
}

fn opens_fresh(
    fns: &[FnRec],
    idx: usize,
    memo: &mut [Option<bool>],
    stack: &mut [bool],
    by_name: &HashMap<String, Vec<usize>>,
    external: bool,
    follow: bool,
) -> bool {
    if let Some(known) = memo[idx] {
        return known;
    }
    if stack[idx] {
        return false;
    }
    stack[idx] = true;
    if fns[idx].fresh {
        memo[idx] = Some(true);
        return true;
    }
    if fns[idx].external_headless && external && !fns[idx].shared && no_headless_fn(by_name) {
        memo[idx] = Some(true);
        return true;
    }
    let calls = fns[idx].calls.clone();
    let mut hit = false;
    for name in &calls {
        let Some(callees) = by_name.get(name) else {
            continue;
        };
        for &callee in callees {
            if callee == idx {
                continue;
            }
            let like = device_like(&fns[callee].name);
            if follow {
                if !fns[callee].fresh && fns[callee].lines > 80 && !like {
                    continue;
                }
            } else if !fns[callee].fresh && !like {
                continue;
            }
            if opens_fresh(fns, callee, memo, stack, by_name, external, follow) {
                hit = true;
                break;
            }
        }
        if hit {
            break;
        }
    }
    memo[idx] = Some(hit);
    hit
}

fn holds_lock(fns: &[FnRec], idx: usize, by_name: &HashMap<String, Vec<usize>>) -> bool {
    if fns[idx].locks {
        return true;
    }
    for name in &fns[idx].calls {
        let Some(callees) = by_name.get(name) else {
            continue;
        };
        for &callee in callees {
            if callee != idx && fns[callee].returns_guard && fns[callee].locks {
                return true;
            }
        }
    }
    false
}

fn analyze_source(text: &str, external_headless_is_fresh: bool, follow_wrappers: bool) -> SourceInfo {
    let stripped = strip_code(text);
    let fns = function_records(&stripped);
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, func) in fns.iter().enumerate() {
        by_name.entry(func.name.clone()).or_default().push(idx);
    }
    let mut memo = vec![None; fns.len()];
    let mut stack = vec![false; fns.len()];
    let mut unsafe_tests = Vec::new();
    for idx in 0..fns.len() {
        if !fns[idx].is_test || fns[idx].ignored {
            continue;
        }
        let fresh = opens_fresh(
            &fns,
            idx,
            &mut memo,
            &mut stack,
            &by_name,
            external_headless_is_fresh,
            follow_wrappers,
        );
        if fresh && !holds_lock(&fns, idx, &by_name) {
            unsafe_tests.push(fns[idx].name.clone());
        }
    }
    SourceInfo {
        sites: fns.iter().map(|func| func.fresh_sites).sum(),
        two_ctors: fns.iter().any(|func| func.two_ctors),
        unsafe_tests,
    }
}

fn read_text(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

fn gate_of(path: &Path) -> bool {
    match read_text(path) {
        Ok(text) => text.contains("process_is_cargo_test_binary"),
        Err(_) => false,
    }
}

fn library_gates(root: &Path) -> Gates {
    Gates {
        editor: gate_of(&root.join("crates/regia_editor/src/render.rs")),
        looks: gate_of(&root.join("crates/regia_looks/src/gpu.rs")),
        viewer: gate_of(&root.join("crates/regia_viewer/src/gpu.rs")),
    }
}

fn crate_name(rel: &str) -> &str {
    let mut parts = rel.split('/');
    match (parts.next(), parts.next()) {
        (Some("crates" | "samples"), Some(name)) => name,
        _ => "",
    }
}

fn external_is_fresh(crate_name: &str, gates: &Gates, text: &str) -> bool {
    if strip_code(text).contains("fn headless_device") {
        return false;
    }
    let uses_looks = text.contains("regia_looks");
    let uses_viewer = text.contains("regia_viewer");
    if crate_name == "regia_editor" {
        return !gates.editor;
    }
    if crate_name == "regia_looks" || uses_looks {
        if uses_viewer && !gates.viewer {
            return true;
        }
        return !gates.looks;
    }
    if crate_name == "regia_viewer" || uses_viewer {
        return !gates.viewer;
    }
    if text.contains("headless_device(") && crate_name == "regia_web" {
        return !gates.viewer;
    }
    false
}

fn is_rs(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

fn sorted_dirs(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        if entry.path().is_dir() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn integration_roots(tests: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if !tests.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(tests).with_context(|| format!("read {}", tests.display()))? {
        entries.push(entry.with_context(|| format!("read {}", tests.display()))?.path());
    }
    entries.sort();
    let stems: Vec<String> = entries
        .iter()
        .filter(|path| path.is_file() && is_rs(path))
        .filter_map(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
        })
        .collect();
    let mut roots = Vec::new();
    for path in entries {
        if path.is_file() && is_rs(&path) {
            roots.push(path);
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let main = path.join("main.rs");
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if main.is_file() && !stems.iter().any(|stem| stem == name) {
            roots.push(main);
        }
    }
    Ok(roots)
}

fn module_dir(file: &Path) -> PathBuf {
    match file.file_name().and_then(|name| name.to_str()) {
        Some("main.rs" | "mod.rs") => file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        _ => match (file.parent(), file.file_stem()) {
            (Some(parent), Some(stem)) => parent.join(stem),
            (None, Some(stem)) => PathBuf::from(stem),
            (Some(parent), None) => parent.to_path_buf(),
            (None, None) => PathBuf::from("."),
        },
    }
}

fn collect_binary_files(root_file: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = vec![root_file.to_path_buf()];
    let mut seen = vec![root_file.to_path_buf()];
    let mut i = 0;
    while i < files.len() {
        let text = read_text(&files[i])?;
        let base = module_dir(&files[i]);
        for found in mod_re().captures_iter(&strip_code(&text)) {
            let Some(name) = found.get(1).map(|m| m.as_str()) else {
                continue;
            };
            for cand in [base.join(format!("{name}.rs")), base.join(name).join("mod.rs")] {
                if cand.is_file() && !seen.iter().any(|have| have == &cand) {
                    seen.push(cand.clone());
                    files.push(cand);
                    break;
                }
            }
        }
        i += 1;
    }
    Ok(files)
}

fn rel_string(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn own_device(text: &str, tests: &[String], two_ctors: bool) -> bool {
    two_ctors || own_device_re().is_match(text) || tests.iter().any(|name| own_name_re().is_match(name))
}

fn analyze_binary(files: &[PathBuf], root: &Path, gates: &Gates) -> anyhow::Result<Option<Finding>> {
    let mut unsafe_tests = Vec::new();
    let mut sites = 0usize;
    let mut two = false;
    let mut own = false;
    for file in files {
        let text = read_text(file)?;
        let rel = rel_string(root, file);
        let info = analyze_source(&text, external_is_fresh(crate_name(&rel), gates, &text), true);
        for name in &info.unsafe_tests {
            if files.len() > 1 {
                let file_name = file.file_name().and_then(|n| n.to_str()).unwrap_or("test");
                unsafe_tests.push(format!("{file_name}::{name}"));
            } else {
                unsafe_tests.push(name.clone());
            }
        }
        sites += info.sites;
        two |= info.two_ctors;
        if own_device(&text, &info.unsafe_tests, info.two_ctors) {
            own = true;
        }
    }
    if unsafe_tests.len() < 2 {
        return Ok(None);
    }
    let binary = rel_string(root, &files[0]);
    Ok(Some(Finding {
        binary,
        tests: unsafe_tests,
        sites,
        own_device: own || two,
    }))
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        entries.push(entry.with_context(|| format!("read {}", dir.display()))?.path());
    }
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs(&path, out)?;
        } else if is_rs(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn lib_finding(crate_dir: &Path, root: &Path, gates: &Gates) -> anyhow::Result<Option<Finding>> {
    let rel_crate = rel_string(root, crate_dir);
    if rel_crate == "crates/regia_render" {
        return Ok(None);
    }
    let src = crate_dir.join("src");
    let mut files = Vec::new();
    collect_rs(&src, &mut files)?;
    let mut unsafe_tests = Vec::new();
    let mut sites = 0usize;
    let mut own = false;
    for file in files {
        let text = read_text(&file)?;
        if !text.contains("#[test") && !text.contains("#[tokio::test") {
            continue;
        }
        let rel = rel_string(root, &file);
        let mut ext = external_is_fresh(crate_name(&rel), gates, &text);
        if rel_crate == "crates/regia_editor" {
            ext = false;
        }
        let info = analyze_source(&text, ext, false);
        if info.unsafe_tests.is_empty() {
            continue;
        }
        let from_src = file.strip_prefix(&src).unwrap_or(file.as_path());
        for name in &info.unsafe_tests {
            unsafe_tests.push(format!(
                "{}::{name}",
                from_src.to_string_lossy().replace('\\', "/")
            ));
        }
        sites += info.sites;
        if own_device(&text, &info.unsafe_tests, info.two_ctors) {
            own = true;
        }
    }
    if unsafe_tests.len() < 2 {
        return Ok(None);
    }
    Ok(Some(Finding {
        binary: format!("{rel_crate} (lib tests)"),
        tests: unsafe_tests,
        sites,
        own_device: own,
    }))
}

fn scan(root: &Path) -> anyhow::Result<(Vec<Finding>, Vec<String>)> {
    let root = root
        .canonicalize()
        .with_context(|| format!("canonicalize {}", root.display()))?;
    let gates = library_gates(&root);
    let mut library = Vec::new();
    let labels = [
        ("editor", "crates/regia_editor/src/render.rs", gates.editor),
        ("looks", "crates/regia_looks/src/gpu.rs", gates.looks),
        ("viewer", "crates/regia_viewer/src/gpu.rs", gates.viewer),
    ];
    for (_name, rel, gated) in labels {
        if !gated {
            library.push(format!(
                "{rel}: headless_device() opens a new device per call in a cargo test process"
            ));
        }
    }
    let mut findings = Vec::new();
    for top_name in ["crates", "samples"] {
        for crate_dir in sorted_dirs(&root.join(top_name))? {
            for root_file in integration_roots(&crate_dir.join("tests"))? {
                let files = collect_binary_files(&root_file)?;
                if let Some(finding) = analyze_binary(&files, &root, &gates)? {
                    findings.push(finding);
                }
            }
            if let Some(finding) = lib_finding(&crate_dir, &root, &gates)? {
                findings.push(finding);
            }
        }
    }
    Ok((findings, library))
}

fn report_line(finding: &Finding) -> String {
    let kind = if finding.own_device { "SERIAL" } else { "SHARE" };
    let shown: Vec<&str> = finding.tests.iter().take(8).map(String::as_str).collect();
    let extra = finding.tests.len().saturating_sub(shown.len());
    let more = if extra == 0 {
        String::new()
    } else {
        format!(" +{extra}")
    };
    format!(
        "{kind} {} sites={} {}  {}{more}",
        finding.tests.len(),
        finding.sites,
        finding.binary,
        shown.join(",")
    )
}

/// Scan the workspace. Fails when a library `headless_device` is per-call in test processes, or a
/// binary has two or more tests that open a fresh device.
pub fn run(root: &Path) -> anyhow::Result<std::process::ExitCode> {
    let (findings, library) = scan(root)?;
    if findings.is_empty() && library.is_empty() {
        println!("check-gpu-devices: clean");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    for line in &library {
        eprintln!("error: LIBRARY {line}");
    }
    for finding in &findings {
        eprintln!("error: {}", report_line(finding));
    }
    eprintln!(
        "check-gpu-devices: {} library finding(s), {} binary finding(s)",
        library.len(),
        findings.len()
    );
    Ok(std::process::ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(source: &str, external: bool, follow: bool) -> Vec<String> {
        analyze_source(source, external, follow).unsafe_tests
    }

    #[test]
    fn shared_locked_and_once_helpers_are_clean() {
        let share = r#"
fn device() -> RenderDevice {
    RenderDevice::shared_headless().unwrap()
}
#[test]
fn a() { let _d = device(); }
#[test]
fn b() { let _d = device(); }
"#;
        let lock = r#"
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn device() -> RenderDevice { RenderDevice::headless().unwrap() }
#[test]
fn a() { let _g = SERIAL_GPU.lock().unwrap(); let _d = device(); }
#[test]
fn b() { let _g = SERIAL_GPU.lock().unwrap(); let _d = device(); }
"#;
        let once = r#"
fn device() -> &'static RenderDevice {
    static D: OnceLock<RenderDevice> = OnceLock::new();
    D.get_or_init(|| RenderDevice::headless().unwrap())
}
#[test]
fn a() { let _d = device(); }
#[test]
fn b() { let _d = device(); }
"#;
        assert!(names(share, false, true).is_empty());
        assert!(names(lock, false, true).is_empty());
        assert!(names(once, false, true).is_empty());
    }

    /// A helper that returns an `RwLock`'s write guard serializes like a `Mutex` guard (asset_cooked_model's
    /// `measuring`); one that returns the read guard does not, since read guards run side by side (ADR-11276).
    #[test]
    fn an_rwlock_write_helper_serializes_and_a_read_helper_does_not() {
        let helpers = r#"
static SERIAL: std::sync::RwLock<()> = std::sync::RwLock::new(());
fn measuring() -> std::sync::RwLockWriteGuard<'static, ()> { SERIAL.write().unwrap() }
fn sharing() -> std::sync::RwLockReadGuard<'static, ()> { SERIAL.read().unwrap() }
fn own_device() -> RenderDevice { RenderDevice::headless().unwrap() }
"#;
        let write = format!(
            "{helpers}#[test]\nfn a() {{ let _s = measuring(); let _d = own_device(); }}\n\
             #[test]\nfn b() {{ let _s = measuring(); let _d = own_device(); }}\n"
        );
        let read = format!(
            "{helpers}#[test]\nfn a() {{ let _s = sharing(); let _d = own_device(); }}\n\
             #[test]\nfn b() {{ let _s = sharing(); let _d = own_device(); }}\n"
        );
        assert!(
            names(&write, false, true).is_empty(),
            "{:?}",
            names(&write, false, true)
        );
        assert_eq!(names(&read, false, true), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn two_fresh_tests_are_a_binary_and_one_is_not() {
        let churn = r#"
fn device() -> RenderDevice { RenderDevice::headless().unwrap() }
#[test]
fn a() { let _d = device(); }
#[test]
fn b() { let _d = device(); }
"#;
        let one = r#"
#[test]
fn only() { let _d = RenderDevice::headless().unwrap(); }
"#;
        assert_eq!(names(churn, false, true), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(names(one, false, true), vec!["only".to_string()]);
        assert!(names(one, false, true).len() < 2);
    }

    #[test]
    fn an_external_headless_device_is_fresh_until_the_library_gates_it() {
        let ext = r#"
fn renderer() { let _d = headless_device(); }
#[test]
fn a() { renderer(); }
#[test]
fn b() { renderer(); }
"#;
        assert_eq!(names(ext, true, true), vec!["a".to_string(), "b".to_string()]);
        assert!(names(ext, false, true).is_empty());
    }

    #[test]
    fn a_cfg_split_that_shares_in_unit_tests_is_not_fresh() {
        let src = r#"
fn headless_render_device() {
    let _shared = RenderDevice::shared_headless();
    let _fresh = RenderDevice::headless();
}
#[test]
fn a() { headless_render_device(); }
#[test]
fn b() { headless_render_device(); }
"#;
        assert!(names(src, true, false).is_empty());
    }

    #[test]
    fn a_long_dispatcher_is_not_followed() {
        let mut body = String::from("fn call() {\n");
        for _ in 0..90 {
            body.push_str("    let _x = 1;\n");
        }
        body.push_str("    render_preview();\n}\n");
        body.push_str("fn render_preview() { let _d = RenderDevice::headless(); }\n");
        body.push_str("#[test]\nfn a() { call(); }\n#[test]\nfn b() { call(); }\n");
        assert!(names(&body, false, true).is_empty());
        assert!(names(&body, false, false).is_empty());
    }

    #[test]
    fn the_workspace_shares_or_serializes_every_multi_test_gpu_binary() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let (findings, library) = match scan(&root) {
            Ok(pair) => pair,
            Err(err) => panic!("check-gpu-devices scan failed: {err}"),
        };
        let listed = findings
            .iter()
            .map(|finding| format!("{} [{}]", finding.binary, finding.tests.join(",")))
            .collect::<Vec<_>>()
            .join("; ");
        assert!(
            library.is_empty() && findings.is_empty(),
            "library={library:?} binaries={listed}"
        );
    }
}
