// SPDX-License-Identifier: MPL-2.0
//! Native Rust driver for `web_lockstep_hash_corpus` (spec 141 § 9, ADR-11354). It records the native
//! trace, serves the wasm corpus to a real browser and collects that browser's trace, and compares the
//! traces into a proof ledger.
//!
//! ```text
//! web_lockstep_matrix trace <label> <out.trace>
//! web_lockstep_matrix serve <corpus.wasm> <label> <out.trace> [--timeout-secs N] [--port P] [-- <browser> <args>...]
//! web_lockstep_matrix compare <reference.trace> <out.proof> <candidate.trace>...
//! web_lockstep_matrix shell-script <corpus.wasm> <out.js>
//! web_lockstep_matrix adopt <label> <raw.trace> <out.trace> [--ua TEXT] [--wasm <corpus.wasm>]
//! web_lockstep_matrix inspect <corpus.wasm>
//! ```
//!
//! The corpus wasm comes in two builds, like a browser game (spec 141 § 4, ADR-11435): `single`
//! (imports nothing, exports its memory) and `threaded` (atomics and bulk memory, imports one shared
//! memory). `inspect` prints which one a file is. `serve` refuses a row whose label names the other
//! variant or a `native-*` label (`native-*` rows must be recorded with `trace`, ADR-11879). `adopt`
//! also refuses `native-*` labels, requires `--wasm` (and checks the artifact) for every `threaded`
//! label, and checks any supplied `--wasm` against the label. `serve` and `adopt` also refuse a
//! browser row whose user agent is another browser than the label's first word names (`safari-single`
//! must come from Safari, ADR-11509). The corpus wasm stamps every trace it records `target=wasm32-single`
//! or `target=wasm32-threaded` from its build flags; `serve` and `adopt` refuse a trace whose stamp is
//! not the variant the row label names (a native trace, the other build's capture, or the unsplit
//! `wasm32` stamp of older builds), and `trace` accepts only `native-*` labels (ADR-12310). The row's
//! `.meta` keeps the stamp as `build=`. For a threaded artifact, `serve` sends
//! `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp` on every
//! response, and its page refuses to run unless the page is cross-origin
//! isolated and the memory is a `SharedArrayBuffer`; it creates the shared memory, runs the corpus in a
//! dedicated Web Worker, and checks that the main thread reads the same trace bytes out of the shared
//! memory as the worker wrote. It never falls back to the single build: a row that cannot run threaded
//! fails.
//!
//! `serve` listens on 127.0.0.1 only, serves `/` (a generated page whose inline module instantiates
//! the wasm and posts its trace back) and `/corpus.wasm`, starts the browser command with the page URL
//! appended, and exits non-zero when the browser cannot start, exits first, reports an error, sends a
//! malformed trace or nothing arrives before the timeout. A missing browser fails the row; it is never
//! a skip. Without a browser command it prints the URL and waits (for a browser started by hand or by
//! `open -a Safari <url>`). It writes `<out.trace>` and `<out.trace>.meta` (user agent, wasm size and
//! FNV-1a 64 of the wasm bytes).
//!
//! `shell-script` writes a loader for a JavaScript engine shell (JavaScriptCore's `jsc`, V8's `d8`,
//! SpiderMonkey's `js`): it reads the wasm at the given path, runs the same two exports the page runs
//! and prints the trace text byte for byte. `adopt` strictly parses a trace captured that way (or saved
//! by hand from a browser), sets its target label and writes `<out.trace>` and `<out.trace>.meta` like
//! `serve`; a damaged or partial capture fails. An engine-shell row is evidence for that engine's wasm
//! compiler, not a browser row: label it as such (for example `jsc-shell`), never `safari-single`.
//!
//! `compare` writes a `regia-web-lockstep-proof-1` ledger with a row per candidate (the reference
//! included as its own row), prints each row's verdict and first divergence, and exits non-zero if
//! any row diverged. The ledger is evidence; lockstep stays refused until every required row matches.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::Duration;

use regia_detsim::web_lockstep::{
    ArtifactInfo, ArtifactVariant, CORPUS_TICKS, CorpusTrace, LockstepProof, MemoryImport, ProofRow,
    REQUIRED_TARGETS, check_adopt_artifact, check_native_trace_label, check_row_artifact, check_row_browser,
    check_trace_build, first_divergence, inspect_artifact, is_native_label, record_corpus,
};

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(50);

/// The generated page: a tiny inline module (ADR-11301's platform-resource rule, ADR-11354). All corpus
/// arithmetic is in the Rust wasm; the page only instantiates it and posts the bytes back.
fn page(ticks: u32) -> String {
    format!(
        r#"<!doctype html><meta charset="utf-8"><title>regia web lockstep corpus</title><pre id="s">running</pre>
<script type="module">
const s=document.getElementById('s');
const post=(p,b)=>fetch(p,{{method:'POST',body:b,headers:{{'x-regia-ua':navigator.userAgent}}}});
try{{const{{instance}}=await WebAssembly.instantiateStreaming(fetch('/corpus.wasm'));const e=instance.exports;
const n=e.regia_web_lockstep_run({ticks});if(n===0)throw new Error('corpus export returned no trace');
await post('/trace',new Uint8Array(e.memory.buffer,e.regia_web_lockstep_ptr(),n).slice());s.textContent='done';}}
catch(err){{await post('/error',String((err&&err.stack)||err));s.textContent='error';}}
</script>
"#
    )
}

/// The threaded page (module docs): isolation and shared-memory checks, the corpus in a dedicated
/// worker, and a main-thread read of the same bytes from the shared memory.
fn threaded_page(ticks: u32, imp: &MemoryImport) -> String {
    let (module, field, min, max) = (&imp.module, &imp.field, imp.min_pages, imp.max_pages);
    format!(
        r#"<!doctype html><meta charset="utf-8"><title>regia web lockstep corpus (threaded)</title><pre id="s">running</pre>
<script type="module">
const s=document.getElementById('s');let th='variant=threaded';
const post=(p,b)=>fetch(p,{{method:'POST',body:b,headers:{{'x-regia-ua':navigator.userAgent,'x-regia-threads':th}}}});
try{{th+=` isolated=${{self.crossOriginIsolated}} sab=${{typeof SharedArrayBuffer!=='undefined'}} worker=${{typeof Worker!=='undefined'}}`;
if(!self.crossOriginIsolated)throw new Error('web_threads_not_isolated: the page is not cross-origin isolated');
if(typeof Worker==='undefined')throw new Error('web_threads_workers_unavailable: no Worker');
const memory=new WebAssembly.Memory({{initial:{min},maximum:{max},shared:true}});
if(!(memory.buffer instanceof SharedArrayBuffer))throw new Error('web_threads_shared_memory_blocked: memory is not a SharedArrayBuffer');
const module=await WebAssembly.compileStreaming(fetch('/corpus.wasm'));
const w=new Worker('/worker.js');
const r=await new Promise((res,rej)=>{{w.onmessage=e=>res(e.data);w.onerror=e=>rej(new Error('web_threads_worker_bootstrap_failed: '+(e.message||'worker error')));w.postMessage({{module,memory,ticks:{ticks},m:'{module}',f:'{field}'}});}});
w.terminate();if(!r.ok)throw new Error('worker: '+r.error);
const mine=new Uint8Array(memory.buffer,r.ptr,r.n);let same=mine.length===r.bytes.length;
for(let i=0;same&&i<mine.length;i++)same=mine[i]===r.bytes[i];
th+=` in_worker=${{r.inWorker}} worker_shared=${{r.shared}} main_read=${{same?'match':'differs'}}`;
if(!r.inWorker||!r.shared||!same)throw new Error('threaded run did not use shared memory from a worker: '+th);
await post('/trace',r.bytes);s.textContent='done';}}
catch(err){{await post('/error',String((err&&err.stack)||err));s.textContent='error';}}
</script>
"#
    )
}

/// The dedicated worker of the threaded page: instantiate the shared-memory module, run the corpus and
/// hand back a private copy of the trace text plus where it lies in the shared memory.
const WORKER_JS: &str = r#"onmessage=e=>{try{const{module,memory,ticks,m,f}=e.data;
const x=new WebAssembly.Instance(module,{[m]:{[f]:memory}}).exports;
const n=x.regia_web_lockstep_run(ticks);if(n===0)throw new Error('corpus export returned no trace');
const ptr=x.regia_web_lockstep_ptr();const bytes=new Uint8Array(memory.buffer,ptr,n).slice();
postMessage({ok:true,bytes,ptr,n,shared:memory.buffer instanceof SharedArrayBuffer,
inWorker:typeof WorkerGlobalScope!=='undefined'&&self instanceof WorkerGlobalScope},[bytes.buffer]);}
catch(err){postMessage({ok:false,error:String((err&&err.stack)||err)});}};
"#;

/// Inspect `bytes` as a corpus artifact and refuse a row label that names the other variant.
fn check_artifact(label: &str, path: &Path, bytes: &[u8]) -> Result<ArtifactInfo, String> {
    let info = inspect_artifact(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    check_row_artifact(label, &info).map_err(|e| format!("{}: {e}", path.display()))?;
    plain_import_names(path, &info)?;
    Ok(info)
}

/// The generated scripts embed the memory import's names, so they must be plain identifiers.
fn plain_import_names(path: &Path, info: &ArtifactInfo) -> Result<(), String> {
    if let Some(imp) = &info.memory_import {
        let plain = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !plain(&imp.module) || !plain(&imp.field) {
            return Err(format!(
                "{}: memory import {}.{} is not a plain identifier",
                path.display(),
                imp.module,
                imp.field
            ));
        }
    }
    Ok(())
}

fn describe(info: &ArtifactInfo) -> String {
    match &info.memory_import {
        Some(m) => format!(
            "{} (imports shared memory {}.{}, {} to {} pages)",
            info.variant, m.module, m.field, m.min_pages, m.max_pages
        ),
        None => format!("{} (no imports, exports its memory)", info.variant),
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Write `bytes` to `path` through a temporary file and a rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_trace(path: &Path) -> Result<CorpusTrace, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    CorpusTrace::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// One HTTP request: method, path, the `x-regia-ua` header and the body.
struct Request {
    method: String,
    path: String,
    ua: String,
    threads: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed in headers".into());
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        if bytes.len() > MAX_HEADER {
            return Err("headers too long".into());
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_owned();
    let path = first
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .to_owned();
    let header = |name: &str| {
        head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
        })
    };
    let length: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if length > MAX_BODY {
        return Err(format!("body of {length} bytes is over the limit"));
    }
    while bytes.len() < header_end + length {
        let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed in body".into());
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let body = bytes[header_end..header_end + length].to_vec();
    Ok(Request {
        method,
        path,
        ua: header("x-regia-ua").unwrap_or_default(),
        threads: header("x-regia-threads").unwrap_or_default(),
        body,
    })
}

/// Cross-origin isolation headers, sent on every response of a threaded row (spec 141 § 4).
const ISOLATION_HEADERS: &str = "Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Embedder-Policy: require-corp\r\nCross-Origin-Resource-Policy: same-origin\r\n";

fn respond(stream: &mut TcpStream, isolated: bool, status: &str, kind: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{}Connection: close\r\n\r\n",
        body.len(),
        if isolated { ISOLATION_HEADERS } else { "" }
    );
    // The browser may have gone; a failed write only loses this response.
    let _ = stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body));
}

/// What the page sent back.
#[derive(Debug)]
enum Outcome {
    Trace {
        text: String,
        ua: String,
        threads: String,
    },
    PageError {
        message: String,
        ua: String,
        threads: String,
    },
}

/// Kills and reaps a spawned browser child on every exit path (completion, timeout, or early error).
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        ChildGuard(Some(child))
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.0.as_mut() {
            Some(c) => {
                let status = c.try_wait()?;
                if status.is_some() {
                    self.0 = None;
                }
                Ok(status)
            }
            None => Ok(None),
        }
    }

    fn stop(&mut self) {
        if let Some(mut c) = self.0.take() {
            // The browser has done its work (or failed/timed out); stop it either way.
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn poll_for_outcome<F>(
    isolated: bool,
    html: &str,
    wasm: &[u8],
    polls: u64,
    mut child: Option<ChildGuard>,
    mut accept_next: F,
) -> Result<Option<Outcome>, String>
where
    F: FnMut() -> std::io::Result<TcpStream>,
{
    let mut outcome = None;
    for _ in 0..polls {
        match accept_next() {
            Ok(mut stream) => {
                stream.set_nonblocking(false).map_err(|e| e.to_string())?;
                let req = match read_request(&mut stream) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("web_lockstep_matrix: bad request: {e}");
                        continue;
                    }
                };
                match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/") => respond(
                        &mut stream,
                        isolated,
                        "200 OK",
                        "text/html; charset=utf-8",
                        html.as_bytes(),
                    ),
                    ("GET", "/corpus.wasm") => {
                        respond(&mut stream, isolated, "200 OK", "application/wasm", wasm)
                    }
                    ("GET", "/worker.js") if isolated => respond(
                        &mut stream,
                        isolated,
                        "200 OK",
                        "text/javascript; charset=utf-8",
                        WORKER_JS.as_bytes(),
                    ),
                    ("POST", "/trace") => {
                        respond(&mut stream, isolated, "200 OK", "text/plain", b"ok");
                        let text = String::from_utf8_lossy(&req.body).into_owned();
                        outcome = Some(Outcome::Trace {
                            text,
                            ua: req.ua,
                            threads: req.threads,
                        });
                        break;
                    }
                    ("POST", "/error") => {
                        respond(&mut stream, isolated, "200 OK", "text/plain", b"ok");
                        let message = String::from_utf8_lossy(&req.body).into_owned();
                        outcome = Some(Outcome::PageError {
                            message,
                            ua: req.ua,
                            threads: req.threads,
                        });
                        break;
                    }
                    _ => respond(&mut stream, isolated, "404 Not Found", "text/plain", b"not found"),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(c) = child.as_mut()
                    && let Ok(Some(status)) = c.try_wait()
                {
                    return Err(format!("browser exited ({status}) before sending a trace"));
                }
                std::thread::sleep(POLL);
            }
            Err(e) => return Err(format!("accept: {e}")),
        }
    }
    if let Some(c) = child.as_mut() {
        c.stop();
    }
    Ok(outcome)
}

fn serve(
    wasm_path: &Path,
    label: &str,
    out: &Path,
    timeout_secs: u64,
    port: u16,
    browser: &[String],
) -> Result<(), String> {
    if is_native_label(label) {
        return Err(format!(
            "row {label} is a native row; record it with `trace`, not `serve`"
        ));
    }
    let wasm = std::fs::read(wasm_path).map_err(|e| format!("{}: {e}", wasm_path.display()))?;
    let info = check_artifact(label, wasm_path, &wasm)?;
    let isolated = info.variant == ArtifactVariant::Threaded;
    let html = match &info.memory_import {
        Some(imp) => threaded_page(CORPUS_TICKS, imp),
        None => page(CORPUS_TICKS),
    };
    let listener =
        TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("bind 127.0.0.1:{port}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let url = format!("http://{addr}/");
    println!(
        "web_lockstep_matrix: serving {} [{}] for {label} at {url}",
        wasm_path.display(),
        describe(&info)
    );
    let child = if let Some((program, args)) = browser.split_first() {
        let spawned = Command::new(program).args(args).arg(&url).spawn().map_err(|e| {
            format!("browser {program:?} did not start: {e} (row fails: required browser missing)")
        })?;
        Some(ChildGuard::new(spawned))
    } else {
        None
    };
    let polls = timeout_secs.saturating_mul(1000) / POLL.as_millis() as u64;
    let outcome = poll_for_outcome(isolated, &html, &wasm, polls, child, || {
        listener.accept().map(|(stream, _)| stream)
    })?;
    match outcome {
        None => Err(format!("no trace from {label} within {timeout_secs} s")),
        Some(Outcome::PageError { message, ua, threads }) => Err(format!(
            "page error in {label} ({ua}{}{threads}): {message}",
            if threads.is_empty() { "" } else { "; " }
        )),
        Some(Outcome::Trace { text, ua, threads }) => {
            check_row_browser(label, &ua).map_err(|e| e.to_string())?;
            if isolated && !threads.contains("main_read=match") {
                return Err(format!(
                    "{label}: the threaded page did not report a shared-memory worker run ({threads})"
                ));
            }
            let row = RowMeta {
                ua: &ua,
                variant: info.variant.as_str(),
                threads: &threads,
            };
            let trace = write_row(label, &text, &row, Some((wasm_path, &wasm)), out)?;
            println!(
                "web_lockstep_matrix: {label}: {} ticks, digest {:016x}, ua {ua}{}{threads}",
                trace.ticks.len(),
                trace.digest(),
                if threads.is_empty() { "" } else { ", " }
            );
            Ok(())
        }
    }
}

/// What a row's `.meta` records besides the trace and the wasm.
struct RowMeta<'a> {
    ua: &'a str,
    /// `single`, `threaded` or `unknown` (an adopted capture without `--wasm`).
    variant: &'a str,
    /// The threaded page's isolation and worker report (empty for single rows).
    threads: &'a str,
}

/// Strictly parse `text`, refuse it unless its `target=` stamp is the corpus wasm build `label` names
/// (`wasm32-single` or `wasm32-threaded`, ADR-12310), label it `label` and write `<out>` plus
/// `<out>.meta` (user agent, artifact variant, the trace's build stamp, threads report, wasm size and
/// FNV-1a 64 of the wasm bytes when known).
fn write_row(
    label: &str,
    text: &str,
    row: &RowMeta<'_>,
    wasm: Option<(&Path, &[u8])>,
    out: &Path,
) -> Result<CorpusTrace, String> {
    let mut trace = CorpusTrace::parse(text).map_err(|e| format!("{label}: {e}"))?;
    check_trace_build(label, &trace.target).map_err(|e| e.to_string())?;
    let build = std::mem::replace(&mut trace.target, label.to_owned());
    write_atomic(out, trace.to_text().as_bytes())?;
    let (wasm_name, wasm_len, wasm_hash) = match wasm {
        Some((path, bytes)) => (
            path.display().to_string(),
            bytes.len().to_string(),
            format!("{:016x}", fnv1a(bytes)),
        ),
        None => ("unknown".to_owned(), "unknown".to_owned(), "unknown".to_owned()),
    };
    let meta = format!(
        "label={label}\nua={}\nvariant={}\nbuild={build}\nthreads={}\nwasm={wasm_name}\nwasm_bytes={wasm_len}\nwasm_fnv1a64={wasm_hash}\ndigest={:016x}\ntrace_digest={:016x}\ncoverage={:?}\n",
        row.ua,
        row.variant,
        row.threads,
        trace.digest(),
        trace.trace_digest(),
        trace.coverage
    );
    write_atomic(&out.with_extension("trace.meta"), meta.as_bytes())?;
    Ok(trace)
}

/// The engine-shell loader (module docs). `jsc` and `d8` have `readFile`/`readbuffer`, SpiderMonkey has
/// `os.file.readFile`; all three have `print`, which appends the newline the trace text already ends
/// with, so the script prints the text without its last byte.
fn shell_script(wasm_path: &Path, out: &Path) -> Result<(), String> {
    let path = wasm_path.to_str().ok_or("wasm path is not UTF-8")?;
    if path.chars().any(|c| c == '\'' || c == '\\' || c.is_control()) {
        return Err(format!("wasm path {path:?} needs quoting; use a plain path"));
    }
    let bytes = std::fs::read(wasm_path).map_err(|e| format!("{path}: {e}"))?;
    let info = inspect_artifact(&bytes).map_err(|e| format!("{path}: {e}"))?;
    plain_import_names(wasm_path, &info)?;
    // A threaded build runs on the shell's main thread against a shared memory the script creates; it is
    // evidence for that engine's compiler of the threaded build, not a worker run.
    let (imports, memory) = match &info.memory_import {
        Some(m) => (
            format!(
                "{{{}:{{{}:new WebAssembly.Memory({{initial:{},maximum:{},shared:true}})}}}}",
                m.module, m.field, m.min_pages, m.max_pages
            ),
            format!("i.{}.{}", m.module, m.field),
        ),
        None => ("{}".to_owned(), "e.memory".to_owned()),
    };
    let script = format!(
        r#"// Generated by web_lockstep_matrix shell-script (ADR-11354): the lockstep corpus in a JS engine shell.
const w='{path}';
const bytes=typeof readFile==='function'?readFile(w,'binary'):typeof readbuffer==='function'?new Uint8Array(readbuffer(w)):os.file.readFile(w,'binary');
const i={imports};
const e=new WebAssembly.Instance(new WebAssembly.Module(bytes),i).exports;
const n=e.regia_web_lockstep_run({CORPUS_TICKS});
if(n===0)throw new Error('corpus export returned no trace');
const b=new Uint8Array({memory}.buffer,e.regia_web_lockstep_ptr(),n);
let s='';for(let i=0;i<n-1;i+=8192)s+=String.fromCharCode.apply(null,b.subarray(i,Math.min(n-1,i+8192)));
print(s);
"#
    );
    write_atomic(out, script.as_bytes())
}

fn compare(reference: &Path, proof_out: &Path, candidates: &[PathBuf]) -> Result<bool, String> {
    let reference = read_trace(reference)?;
    let mut rows = vec![ProofRow {
        label: reference.target.clone(),
        digest: reference.digest(),
        divergence: None,
    }];
    let mut all_match = true;
    for path in candidates {
        let trace = read_trace(path)?;
        let divergence = match first_divergence(&reference, &trace) {
            Ok(None) => None,
            Ok(Some(d)) => Some(d.to_string()),
            Err(e) => Some(e.to_string()),
        };
        println!(
            "web_lockstep_matrix: {:<20} {:016x} {}",
            trace.target,
            trace.digest(),
            divergence.as_deref().unwrap_or("match")
        );
        all_match &= divergence.is_none();
        if rows.iter().any(|r| r.label == trace.target) {
            return Err(format!("duplicate row {}", trace.target));
        }
        rows.push(ProofRow {
            label: trace.target.clone(),
            digest: trace.digest(),
            divergence,
        });
    }
    let proof = LockstepProof {
        arithmetic_hash: reference.arithmetic_hash,
        reference_digest: reference.digest(),
        rows,
    };
    write_atomic(proof_out, proof.to_text().as_bytes())?;
    match proof.verify(reference.arithmetic_hash) {
        Ok(()) => println!("web_lockstep_matrix: proof complete: every required row matches"),
        Err(refusal) => println!("web_lockstep_matrix: lockstep stays refused: {refusal}"),
    }
    println!(
        "web_lockstep_matrix: required rows: {}",
        REQUIRED_TARGETS.join(", ")
    );
    Ok(all_match)
}

/// `adopt` (module docs).
fn adopt(label: &str, raw: &Path, out: &Path, ua: &str, wasm_path: Option<&Path>) -> Result<bool, String> {
    if wasm_path.is_none() {
        check_adopt_artifact(label, None).map_err(|e| e.to_string())?;
    } else if is_native_label(label) {
        return Err(format!(
            "row {label} is a native row; record it with `trace`, not `adopt`"
        ));
    }
    check_row_browser(label, ua).map_err(|e| format!("{e}: pass the capturing browser's --ua"))?;
    let wasm = match wasm_path {
        Some(p) => Some((p, std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?)),
        None => None,
    };
    let variant = match &wasm {
        Some((p, b)) => check_artifact(label, p, b)?.variant.as_str(),
        None => "unknown",
    };
    let text = std::fs::read_to_string(raw).map_err(|e| format!("{}: {e}", raw.display()))?;
    let row = RowMeta {
        ua,
        variant,
        threads: "",
    };
    let trace = write_row(
        label,
        &text,
        &row,
        wasm.as_ref().map(|(p, b)| (*p, b.as_slice())),
        out,
    )?;
    println!(
        "web_lockstep_matrix: {label}: {} ticks, digest {:016x}, adopted from {} ({ua})",
        trace.ticks.len(),
        trace.digest(),
        raw.display()
    );
    Ok(true)
}

/// `trace` (module docs): record this host's corpus run as row `label` and write it to `out`. Only a
/// `native-*` label is accepted: browser rows come from a browser through `serve` or `adopt`.
fn trace_row(label: &str, out: &Path) -> Result<bool, String> {
    check_native_trace_label(label).map_err(|e| e.to_string())?;
    let trace = record_corpus(label, CORPUS_TICKS);
    println!(
        "web_lockstep_matrix: {label}: digest {:016x}, coverage {:?}",
        trace.digest(),
        trace.coverage
    );
    write_atomic(out, trace.to_text().as_bytes()).map(|()| true)
}

fn usage() -> ExitCode {
    eprintln!(
        "usage:\n  web_lockstep_matrix trace <label> <out.trace>\n  web_lockstep_matrix serve <corpus.wasm> <label> <out.trace> [--timeout-secs N] [--port P] [-- <browser> <args>...]\n  web_lockstep_matrix compare <reference.trace> <out.proof> <candidate.trace>...\n  web_lockstep_matrix shell-script <corpus.wasm> <out.js>\n  web_lockstep_matrix adopt <label> <raw.trace> <out.trace> [--ua TEXT] [--wasm <corpus.wasm>]\n  web_lockstep_matrix inspect <corpus.wasm>"
    );
    ExitCode::from(2)
}

#[expect(
    clippy::disallowed_methods,
    reason = "a host tool reads its command line; nothing here is a tick input (ADR-11354)"
)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("trace") if args.len() == 3 => trace_row(&args[1], Path::new(&args[2])),
        Some("serve") if args.len() >= 4 => {
            let (opts, browser) = match args.iter().position(|a| a == "--") {
                Some(i) => (&args[4..i], &args[i + 1..]),
                None => (&args[4..], &args[args.len()..]),
            };
            let mut timeout = 300u64;
            let mut port = 0u16;
            let mut it = opts.iter();
            let mut bad = false;
            while let Some(o) = it.next() {
                match (o.as_str(), it.next().map(|v| v.parse::<u64>())) {
                    ("--timeout-secs", Some(Ok(v))) => timeout = v,
                    ("--port", Some(Ok(v))) if v <= u64::from(u16::MAX) => port = v as u16,
                    _ => bad = true,
                }
            }
            if bad {
                return usage();
            }
            serve(
                Path::new(&args[1]),
                &args[2],
                Path::new(&args[3]),
                timeout,
                port,
                browser,
            )
            .map(|()| true)
        }
        Some("compare") if args.len() >= 4 => {
            let candidates: Vec<PathBuf> = args[3..].iter().map(PathBuf::from).collect();
            compare(Path::new(&args[1]), Path::new(&args[2]), &candidates)
        }
        Some("shell-script") if args.len() == 3 => {
            shell_script(Path::new(&args[1]), Path::new(&args[2])).map(|()| true)
        }
        Some("adopt") if args.len() >= 4 => {
            let mut ua = String::from("unknown");
            let mut wasm_path: Option<PathBuf> = None;
            let mut it = args[4..].iter();
            while let Some(o) = it.next() {
                match (o.as_str(), it.next()) {
                    ("--ua", Some(v)) => ua.clone_from(v),
                    ("--wasm", Some(v)) => wasm_path = Some(PathBuf::from(v)),
                    _ => return usage(),
                }
            }
            adopt(
                &args[1],
                Path::new(&args[2]),
                Path::new(&args[3]),
                &ua,
                wasm_path.as_deref(),
            )
        }
        Some("inspect") if args.len() == 2 => std::fs::read(&args[1])
            .map_err(|e| format!("{}: {e}", args[1]))
            .and_then(|b| inspect_artifact(&b).map_err(|e| format!("{}: {e}", args[1])))
            .map(|info| {
                println!("web_lockstep_matrix: {}: {}", args[1], describe(&info));
                true
            }),
        _ => return usage(),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("web_lockstep_matrix: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_detsim::web_lockstep::label_variant;
    use std::sync::atomic::{AtomicU64, Ordering};

    const CHROME_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/151.0.7922.34 Safari/537.36";

    fn unique_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "regia-web-lockstep-matrix-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn minimal_single_wasm() -> Vec<u8> {
        let mut out = b"\0asm".to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        // Type section: one `() -> ()`.
        out.extend_from_slice(&[1, 4, 1, 0x60, 0, 0]);
        // Function section: two functions of type 0.
        out.extend_from_slice(&[3, 3, 2, 0, 0]);
        // Memory section: one non-shared memory (17 pages).
        out.extend_from_slice(&[5, 3, 1, 0, 17]);
        // Export section: memory, regia_web_lockstep_run, regia_web_lockstep_ptr.
        let mut exp = vec![3];
        for (name, kind) in [
            ("memory", 2u8),
            ("regia_web_lockstep_run", 0u8),
            ("regia_web_lockstep_ptr", 0u8),
        ] {
            exp.push(name.len() as u8);
            exp.extend_from_slice(name.as_bytes());
            exp.push(kind);
            exp.push(0);
        }
        out.push(7);
        out.push(exp.len() as u8);
        out.extend_from_slice(&exp);
        // Code section: two empty bodies.
        out.extend_from_slice(&[10, 7, 2, 2, 0, 0x0b, 2, 0, 0x0b]);
        out
    }

    /// `adopt` must require `--wasm` (and check the artifact) for every
    /// `threaded` label, so a single trace cannot be adopted as `chrome-threaded`.
    #[test]
    fn adopt_refuses_threaded_row_without_wasm() {
        let dir = unique_dir("adopt-threaded");
        let raw = dir.join("single.trace");
        let out = dir.join("chrome-threaded.trace");
        std::fs::write(&raw, record_corpus("chrome-single", 10).to_text()).expect("write raw");

        let res = adopt("chrome-threaded", &raw, &out, CHROME_UA, None);
        let existed = out.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.is_err(),
            "adopt chrome-threaded without --wasm must be refused, got {res:?}"
        );
        assert!(!existed, "refused adopt must not write an output trace");
    }

    /// `adopt` must refuse `native-*` labels.
    #[test]
    fn adopt_refuses_native_label() {
        let dir = unique_dir("adopt-native");
        let raw = dir.join("single.trace");
        let out = dir.join("native-x86_64.trace");
        std::fs::write(&raw, record_corpus("chrome-single", 10).to_text()).expect("write raw");

        let res = adopt("native-x86_64", &raw, &out, "native", None);
        let existed = out.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "adopt native-x86_64 must be refused, got {res:?}");
        assert!(!existed, "refused adopt must not write an output trace");
    }

    /// `serve` must refuse `native-*` labels before binding or launching a
    /// browser.
    #[test]
    fn serve_refuses_native_label() {
        let dir = unique_dir("serve-native");
        let wasm = dir.join("single.wasm");
        let out = dir.join("native-x86_64.trace");
        std::fs::write(&wasm, minimal_single_wasm()).expect("write wasm");

        let err = serve(
            &wasm,
            "native-x86_64",
            &out,
            1,
            0,
            &["/nonexistent-browser-for-test".to_owned()],
        )
        .expect_err("serve native-x86_64 must fail");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.to_ascii_lowercase().contains("native"),
            "serve must reject native-x86_64 as a native label, not fail later: {err}"
        );
    }

    /// A threaded corpus artifact: imports one shared memory `env.memory` and exports the two corpus
    /// functions.
    fn minimal_threaded_wasm() -> Vec<u8> {
        let mut out = b"\0asm".to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[1, 4, 1, 0x60, 0, 0]);
        // Import section: env.memory, shared limits (flag 3), 17 to 17 pages.
        let mut imp = vec![1, 3];
        imp.extend_from_slice(b"env");
        imp.push(6);
        imp.extend_from_slice(b"memory");
        imp.extend_from_slice(&[0x02, 0x03, 17, 17]);
        out.push(2);
        out.push(imp.len() as u8);
        out.extend_from_slice(&imp);
        out.extend_from_slice(&[3, 3, 2, 0, 0]);
        let mut exp = vec![2];
        for name in ["regia_web_lockstep_run", "regia_web_lockstep_ptr"] {
            exp.push(name.len() as u8);
            exp.extend_from_slice(name.as_bytes());
            exp.push(0);
            exp.push(0);
        }
        out.push(7);
        out.push(exp.len() as u8);
        out.extend_from_slice(&exp);
        out.extend_from_slice(&[10, 7, 2, 2, 0, 0x0b, 2, 0, 0x0b]);
        out
    }

    fn write_wasm(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write wasm");
        assert!(
            inspect_artifact(bytes).is_ok(),
            "{name} must be a corpus artifact"
        );
        path
    }

    /// `trace` records this host's native run, so it refuses a browser row label: a native trace
    /// written as `chrome-threaded` or `safari-single` would fill a ledger row with no browser run.
    #[test]
    fn trace_refuses_browser_row_labels() {
        let dir = unique_dir("trace-label");
        let mut wrote = Vec::new();
        let mut accepted = Vec::new();
        for label in ["chrome-threaded", "safari-single", "chrome-single", "jsc-shell"] {
            let out = dir.join(format!("{label}.trace"));
            if trace_row(label, &out).is_ok() {
                accepted.push(label);
            }
            if out.exists() {
                wrote.push(label);
            }
        }
        let native_out = dir.join("native-x86_64.trace");
        let native = trace_row("native-x86_64", &native_out);
        let native_target = std::fs::read_to_string(&native_out)
            .ok()
            .and_then(|t| CorpusTrace::parse(&t).ok())
            .map(|t| t.target);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(accepted.is_empty(), "trace accepted browser labels {accepted:?}");
        assert!(wrote.is_empty(), "refused trace wrote files for {wrote:?}");
        assert_eq!(native, Ok(true), "trace of a native label must still work");
        assert_eq!(native_target.as_deref(), Some("native-x86_64"));
    }

    /// `adopt` of a capture from the single build must not satisfy a threaded row, even when the
    /// `--wasm` it names is the threaded build: the trace says which build produced it.
    #[test]
    fn adopt_refuses_single_build_trace_with_threaded_wasm() {
        let dir = unique_dir("adopt-stamp");
        let wasm = write_wasm(&dir, "threaded.wasm", &minimal_threaded_wasm());
        let raw = dir.join("single.trace");
        let out = dir.join("chrome-threaded.trace");
        std::fs::write(&raw, record_corpus("wasm32-single", 10).to_text()).expect("write raw");

        let res = adopt("chrome-threaded", &raw, &out, CHROME_UA, Some(&wasm));
        let existed = out.exists() || out.with_extension("trace.meta").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.is_err(),
            "a wasm32-single capture adopted as chrome-threaded must be refused, got {res:?}"
        );
        assert!(!existed, "refused adopt must not write an output trace or meta");
    }

    /// `adopt` of a native trace (or of a capture from a build that stamps no variant) as a browser
    /// row is refused, with or without `--wasm`.
    #[test]
    fn adopt_refuses_native_or_unstamped_trace_as_browser_row() {
        let dir = unique_dir("adopt-native-trace");
        let single = write_wasm(&dir, "single.wasm", &minimal_single_wasm());
        let mut accepted = Vec::new();
        for stamp in ["native-x86_64", "native-aarch64", "wasm32", "chrome-single"] {
            let raw = dir.join(format!("{stamp}.raw"));
            std::fs::write(&raw, record_corpus(stamp, 10).to_text()).expect("write raw");
            for wasm in [None, Some(single.as_path())] {
                let out = dir.join("chrome-single.trace");
                if adopt("chrome-single", &raw, &out, CHROME_UA, wasm).is_ok() || out.exists() {
                    accepted.push((stamp, wasm.is_some()));
                }
                let _ = std::fs::remove_file(&out);
                let _ = std::fs::remove_file(out.with_extension("trace.meta"));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            accepted.is_empty(),
            "adopt took traces not stamped wasm32-single as chrome-single (stamp, --wasm): {accepted:?}"
        );
    }

    /// The row writer `serve` and `adopt` share refuses a trace whose build stamp disagrees with the
    /// row's variant, so a browser that posts the other build's trace fails the `serve` row too.
    #[test]
    fn write_row_refuses_build_stamp_of_the_other_variant() {
        let dir = unique_dir("write-row-stamp");
        let mut accepted = Vec::new();
        for (label, stamp) in [
            ("chrome-single", "wasm32-threaded"),
            ("chrome-threaded", "wasm32-single"),
            ("firefox-single", "native-x86_64"),
        ] {
            let out = dir.join(format!("{label}.trace"));
            let row = RowMeta {
                ua: CHROME_UA,
                variant: label_variant(label).as_str(),
                threads: "",
            };
            let text = record_corpus(stamp, 10).to_text();
            if write_row(label, &text, &row, None, &out).is_ok() || out.exists() {
                accepted.push((label, stamp));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            accepted.is_empty(),
            "write_row accepted (label, stamp) {accepted:?}"
        );
    }

    /// A matching capture is adopted under the row label, and the `.meta` keeps the build stamp the
    /// trace arrived with.
    #[test]
    fn adopt_keeps_matching_build_stamp_in_meta() {
        let dir = unique_dir("adopt-match");
        let wasm = write_wasm(&dir, "threaded.wasm", &minimal_threaded_wasm());
        let raw = dir.join("threaded.raw");
        let out = dir.join("chrome-threaded.trace");
        std::fs::write(&raw, record_corpus("wasm32-threaded", 10).to_text()).expect("write raw");

        let res = adopt("chrome-threaded", &raw, &out, CHROME_UA, Some(&wasm));
        let target = std::fs::read_to_string(&out)
            .ok()
            .and_then(|t| CorpusTrace::parse(&t).ok())
            .map(|t| t.target);
        let meta = std::fs::read_to_string(out.with_extension("trace.meta")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(res, Ok(true));
        assert_eq!(target.as_deref(), Some("chrome-threaded"));
        assert!(
            meta.lines().any(|l| l == "build=wasm32-threaded"),
            "meta must record the capture's build stamp:\n{meta}"
        );
    }

    /// Whether process `pid` still exists (running or an unreaped zombie).
    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Whether process `pid` still exists.
    #[cfg(windows)]
    fn process_exists(pid: u32) -> bool {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
            .unwrap_or(false)
    }

    /// A non-`WouldBlock` accept error (or any early return after spawning)
    /// must kill and reap the spawned browser child through `ChildGuard` rather than leaking it.
    /// The proof is that the child's process is gone (killed and reaped) once `poll_for_outcome`
    /// returns; a guard that dropped the `Child` without `kill` and `wait` leaves it running.
    #[test]
    fn serve_kills_spawned_child_on_accept_error() {
        use std::process::Stdio;
        #[cfg(unix)]
        let mut child = Command::new("sleep")
            .arg("60")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        #[cfg(windows)]
        let mut child = Command::new("ping")
            .args(["-n", "61", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping");

        assert!(
            child.try_wait().expect("try_wait").is_none(),
            "child must still be running before poll_for_outcome"
        );
        let pid = child.id();
        assert!(process_exists(pid), "the probe must see the running child {pid}");
        let guard = ChildGuard::new(child);

        let err = poll_for_outcome(false, "", &[], 4, Some(guard), || {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "injected accept failure",
            ))
        })
        .expect_err("accept error must fail serve");
        assert!(err.contains("injected accept failure"), "{err}");
        assert!(
            !process_exists(pid),
            "child {pid} is still alive (or unreaped) after poll_for_outcome returned an accept error"
        );
    }
}
