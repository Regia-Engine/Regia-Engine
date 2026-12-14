// SPDX-License-Identifier: MPL-2.0
//! Facts read from a built wasm module, for `web_threads_optimized_artifacts_validate`.
//!
//! A small reader of the WebAssembly binary format's import (2), memory (5) and export (7) sections and the
//! `target_features` custom section (public WebAssembly core specification § 5.5 and the tool-conventions
//! `target_features` note). It checks the optimized outputs, after wasm-bindgen and wasm-opt, not the
//! compiler's input.

use serde::{Deserialize, Serialize};

/// 64 KiB wasm pages in the spec's 512 MiB linear-memory maximum (spec 141 § 2.2).
pub const MAX_MEMORY_PAGES: u64 = 8192;

/// A memory's limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryLimits {
    /// Initial pages.
    pub min: u64,
    /// Maximum pages, if declared.
    pub max: Option<u64>,
    /// Shared (threads proposal).
    pub shared: bool,
}

/// What a module declares.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmFacts {
    /// An imported memory (the threaded artifact imports its shared memory).
    pub imported_memory: Option<MemoryLimits>,
    /// A memory the module defines itself.
    pub defined_memory: Option<MemoryLimits>,
    /// Export names.
    pub exports: Vec<String>,
    /// `target_features` entries, e.g. `+atomics` (empty when the section was stripped).
    pub features: Vec<String>,
}

impl WasmFacts {
    /// The module's memory, imported or defined.
    pub fn memory(&self) -> Option<MemoryLimits> {
        self.imported_memory.or(self.defined_memory)
    }
}

/// Why a module could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(pub &'static str);

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, ParseError> {
        let v = *self.b.get(self.at).ok_or(ParseError("truncated"))?;
        self.at += 1;
        Ok(v)
    }

    fn leb(&mut self) -> Result<u64, ParseError> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(ParseError("leb128 too long"))
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        let end = self.at.checked_add(n).ok_or(ParseError("overflow"))?;
        let s = self.b.get(self.at..end).ok_or(ParseError("truncated"))?;
        self.at = end;
        Ok(s)
    }

    fn name(&mut self) -> Result<String, ParseError> {
        let n = usize::try_from(self.leb()?).map_err(|_| ParseError("name length"))?;
        let s = self.bytes(n)?;
        String::from_utf8(s.to_vec()).map_err(|_| ParseError("name not utf-8"))
    }

    fn limits(&mut self) -> Result<MemoryLimits, ParseError> {
        let flags = self.byte()?;
        if flags & !0x07 != 0 {
            return Err(ParseError("unknown limits flags"));
        }
        let min = self.leb()?;
        let max = if flags & 1 != 0 { Some(self.leb()?) } else { None };
        Ok(MemoryLimits {
            min,
            max,
            shared: flags & 2 != 0,
        })
    }

    fn skip_import_desc(&mut self, kind: u8) -> Result<(), ParseError> {
        match kind {
            0 => {
                self.leb()?;
            }
            1 => {
                self.byte()?;
                self.limits()?;
            }
            3 => {
                self.byte()?;
                self.byte()?;
            }
            4 => {
                self.byte()?;
                self.leb()?;
            }
            _ => return Err(ParseError("unknown import kind")),
        }
        Ok(())
    }
}

/// Read a module's facts.
pub fn inspect(module: &[u8]) -> Result<WasmFacts, ParseError> {
    let mut r = Reader { b: module, at: 0 };
    if r.bytes(4)? != b"\0asm" || r.bytes(4)? != [1, 0, 0, 0] {
        return Err(ParseError("not a wasm module"));
    }
    let mut f = WasmFacts::default();
    while r.at < module.len() {
        let id = r.byte()?;
        let len = usize::try_from(r.leb()?).map_err(|_| ParseError("section length"))?;
        let body = r.bytes(len)?;
        let mut s = Reader { b: body, at: 0 };
        match id {
            0 => {
                if s.name()? == "target_features" {
                    for _ in 0..s.leb()? {
                        let prefix = s.byte()? as char;
                        f.features.push(format!("{prefix}{}", s.name()?));
                    }
                }
            }
            2 => {
                for _ in 0..s.leb()? {
                    s.name()?;
                    s.name()?;
                    let kind = s.byte()?;
                    if kind == 2 {
                        f.imported_memory = Some(s.limits()?);
                    } else {
                        s.skip_import_desc(kind)?;
                    }
                }
            }
            5 => {
                if s.leb()? > 0 {
                    f.defined_memory = Some(s.limits()?);
                }
            }
            7 => {
                for _ in 0..s.leb()? {
                    f.exports.push(s.name()?);
                    s.byte()?;
                    s.leb()?;
                }
            }
            _ => {}
        }
    }
    Ok(f)
}

/// Exports the threaded artifact must keep: the worker's job entry, and the two the generated glue and worker
/// module call (`__wbindgen_start` at instantiation, `__wbindgen_thread_destroy` at shutdown).
pub const THREADED_EXPORTS: [&str; 3] = [
    "regia_web_jobs_worker_run",
    "__wbindgen_start",
    "__wbindgen_thread_destroy",
];

/// `target_features` entries the threaded artifact must declare (a module without the section fails).
pub const THREADED_FEATURES: [&str; 2] = ["+atomics", "+bulk-memory"];

/// Problems with a threaded artifact (empty when it is valid).
pub fn threaded_problems(f: &WasmFacts) -> Vec<String> {
    let mut p = Vec::new();
    match f.imported_memory {
        Some(m) => {
            if !m.shared {
                p.push("imported memory is not shared".to_owned());
            }
            if m.max != Some(MAX_MEMORY_PAGES) {
                p.push(format!(
                    "memory maximum {:?} pages, want {MAX_MEMORY_PAGES}",
                    m.max
                ));
            }
        }
        None => p.push("no imported memory (threaded artifacts import their shared memory)".to_owned()),
    }
    for e in THREADED_EXPORTS {
        if !f.exports.iter().any(|x| x == e) {
            p.push(format!("missing export {e}"));
        }
    }
    if f.features.iter().any(|x| x == "-atomics") {
        p.push("target_features disallows atomics".to_owned());
    }
    for feature in THREADED_FEATURES {
        if !f.features.iter().any(|x| x == feature) {
            p.push(format!("target_features lacks {feature}"));
        }
    }
    p
}

/// Problems with a single artifact (empty when it is valid).
pub fn single_problems(f: &WasmFacts) -> Vec<String> {
    let mut p = Vec::new();
    match f.memory() {
        Some(m) => {
            if m.shared {
                p.push("single artifact has shared memory".to_owned());
            }
            if m.max != Some(MAX_MEMORY_PAGES) {
                p.push(format!(
                    "memory maximum {:?} pages, want {MAX_MEMORY_PAGES}",
                    m.max
                ));
            }
        }
        None => p.push("no memory".to_owned()),
    }
    if f.exports.iter().any(|x| x == "__wbindgen_thread_destroy") {
        p.push("single artifact carries the threads transform".to_owned());
    }
    if f.features.iter().any(|x| x == "+atomics") {
        p.push("single artifact was compiled with atomics".to_owned());
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leb(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    fn name(s: &str, out: &mut Vec<u8>) {
        leb(s.len() as u64, out);
        out.extend_from_slice(s.as_bytes());
    }

    fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        leb(body.len() as u64, out);
        out.extend_from_slice(body);
    }

    /// A hand-assembled module: imported shared memory (1..8192), two exports, a feature section.
    fn threaded_module(shared: bool, max: u64, exports: &[&str]) -> Vec<u8> {
        let mut m = b"\0asm\x01\0\0\0".to_vec();
        let mut imp = Vec::new();
        leb(1, &mut imp);
        name("env", &mut imp);
        name("memory", &mut imp);
        imp.push(2);
        imp.push(if shared { 3 } else { 1 });
        leb(17, &mut imp);
        leb(max, &mut imp);
        section(2, &imp, &mut m);
        let mut exp = Vec::new();
        leb(exports.len() as u64, &mut exp);
        for (i, e) in exports.iter().enumerate() {
            name(e, &mut exp);
            exp.push(0);
            leb(i as u64, &mut exp);
        }
        section(7, &exp, &mut m);
        let mut tf = Vec::new();
        name("target_features", &mut tf);
        leb(2, &mut tf);
        for feature in ["atomics", "bulk-memory"] {
            tf.push(b'+');
            name(feature, &mut tf);
        }
        section(0, &tf, &mut m);
        m
    }

    #[test]
    fn reads_a_shared_imported_memory_and_exports() {
        let m = threaded_module(true, MAX_MEMORY_PAGES, &THREADED_EXPORTS);
        let f = inspect(&m).ok().unwrap_or_default();
        assert_eq!(
            f.imported_memory,
            Some(MemoryLimits {
                min: 17,
                max: Some(8192),
                shared: true
            })
        );
        assert_eq!(f.features, vec!["+atomics".to_owned(), "+bulk-memory".to_owned()]);
        assert!(threaded_problems(&f).is_empty(), "{:?}", threaded_problems(&f));
        assert!(!single_problems(&f).is_empty());
    }

    #[test]
    fn names_each_threaded_problem() {
        let f = inspect(&threaded_module(false, 100, &["x"]))
            .ok()
            .unwrap_or_default();
        let p = threaded_problems(&f);
        // Not shared, wrong maximum, and every required export missing.
        assert_eq!(p.len(), 2 + THREADED_EXPORTS.len(), "{p:?}");
    }

    /// A threaded module must declare `+atomics` and `+bulk-memory` in its `target_features`
    /// section; a later optimizer pass that strips the section (or drops a feature) is a problem.
    #[test]
    fn threaded_problems_require_the_atomics_and_bulk_memory_features() {
        let full = inspect(&threaded_module(true, MAX_MEMORY_PAGES, &THREADED_EXPORTS))
            .ok()
            .unwrap_or_default();
        let stripped = WasmFacts {
            features: Vec::new(),
            ..full.clone()
        };
        let p = threaded_problems(&stripped);
        assert!(
            p.iter().any(|x| x.contains("+atomics")) && p.iter().any(|x| x.contains("+bulk-memory")),
            "a module without a target_features section: {p:?}"
        );
        let no_bulk = WasmFacts {
            features: vec!["+atomics".to_owned()],
            ..full
        };
        let p = threaded_problems(&no_bulk);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("+bulk-memory"), "{p:?}");
    }

    #[test]
    fn refuses_garbage() {
        assert!(inspect(b"nope").is_err());
        assert!(inspect(b"\0asm\x01\0\0\0\x02\x05\x01").is_err());
    }
}
