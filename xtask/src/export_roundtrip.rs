// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask export-roundtrip`: export one sample triangle, re-import it, and run external
//! checkers as separate processes when they are installed (ADR-15571).
//!
//! The sample is three positions. The check writes a glTF binary, a Wavefront OBJ file and, when
//! the USD importer is in this build, a USDA stage. Each file is read back through the existing
//! importers. `gltf-validator`, `f3d` and `usdchecker` are optional programs on `PATH` (or in
//! `--tools-dir`). A program that is not installed is a skip with the note `tool missing`. The
//! check is a nightly job. It is not part of the merge gate.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use image::{Rgba, RgbaImage};
use serde::Serialize;

use regia_asset::AssetId;
use regia_asset_pipeline::obj_import::import_obj_path;
use regia_asset_pipeline::usd_import::import_usd_path;
use regia_asset_pipeline::{Forward, ImportError, TextureCookQuality, import_gltf};

/// Report schema version.
pub const REPORT_VERSION: u32 = 1;

/// Re-import matched the sample triangle.
pub const CODE_OK: &str = "ok";

/// The external program is not installed.
pub const CODE_TOOL_MISSING: &str = "tool_missing";

/// The external program ran and exited non-zero, or it could not be started.
pub const CODE_TOOL_FAILED: &str = "tool_failed";

/// The external program did not exit before the wait limit.
pub const CODE_TOOL_TIMEOUT: &str = "tool_timeout";

/// A headless render did not show a subject against its background.
pub const CODE_RENDER_MISMATCH: &str = "render_mismatch";

/// Re-import did not contain the sample triangle.
pub const CODE_REIMPORT_MISMATCH: &str = "reimport_mismatch";

/// The sample file could not be written.
pub const CODE_EXPORT_FAILED: &str = "export_failed";

/// This build of the asset pipeline has no USD importer.
pub const CODE_USD_NOT_PRESENT: &str = "usd_not_present";

/// Note used when a program is not on `PATH` and not in `--tools-dir`.
pub const NOTE_TOOL_MISSING: &str = "tool missing";

const TOOL_WAIT: Duration = Duration::from_secs(20);
const RENDER_SIDE: u32 = 32;

/// Sample triangle, meters, in the order written into every file.
const SAMPLE: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];

/// `cargo xtask export-roundtrip`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Write the JSON report to this path. Without it, the report is printed.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Directory for the exported files. A temporary directory is used when omitted.
    #[arg(long)]
    pub work: Option<PathBuf>,
    /// Directory searched before `PATH` for `gltf-validator`, `f3d` and `usdchecker`.
    #[arg(long)]
    pub tools_dir: Option<PathBuf>,
    /// Do not search `PATH`. A tool that is not in `--tools-dir` is skipped.
    #[arg(long)]
    pub no_path: bool,
    /// Leave the work directory in place after the run.
    #[arg(long)]
    pub keep: bool,
}

/// Pass, skip or fail for one format or one external program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// The check matched.
    Pass,
    /// The check did not run, and that is not a failure.
    Skip,
    /// The check ran and did not match.
    Fail,
}

/// One external program's result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolRow {
    /// Program id: `gltf-validator`, `f3d` or `usdchecker`.
    pub tool: String,
    /// Pass, skip or fail.
    pub status: CheckStatus,
    /// Stable lowercase code. See the book page.
    pub code: String,
    /// Short reason. `tool missing` when the program is not installed.
    pub note: String,
}

/// One exported format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FormatRow {
    /// `gltf`, `obj` or `usd`.
    pub format: String,
    /// Pass, skip or fail for the format as a whole.
    pub status: CheckStatus,
    /// Stable lowercase code for the format row.
    pub code: String,
    /// Short reason.
    pub note: String,
    /// External programs that apply to this format.
    pub tools: Vec<ToolRow>,
}

/// The JSON report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// glTF, then OBJ, then USD.
    pub formats: Vec<FormatRow>,
}

impl Report {
    /// `true` when no format failed. A skip is not a failure.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.formats.iter().all(|row| row.status != CheckStatus::Fail)
    }
}

/// Runs the check and prints one line per format.
///
/// # Errors
///
/// The work directory or the report file could not be created. A failed format is a non-zero
/// exit code, not an error.
pub fn run(args: &Args) -> Result<ExitCode> {
    let owned_work;
    let work = if let Some(dir) = &args.work {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        dir.clone()
    } else {
        owned_work = fresh_work_dir()?;
        owned_work.clone()
    };
    let report = execute(&ExecuteOpts {
        work: &work,
        tools_dir: args.tools_dir.as_deref(),
        search_path: !args.no_path,
    })?;
    let json = serde_json::to_string_pretty(&report).context("serializing the export-roundtrip report")?;
    if let Some(out) = &args.out {
        write_atomic(out, json.as_bytes()).with_context(|| format!("writing {}", out.display()))?;
    } else {
        println!("{json}");
    }
    for row in &report.formats {
        println!("export-roundtrip: {} {}", row.format, status_word(row.status));
        if !row.note.is_empty() {
            println!("  {}: {}", row.code, row.note);
        }
        for tool in &row.tools {
            println!(
                "  {} {} ({}): {}",
                tool.tool,
                status_word(tool.status),
                tool.code,
                tool.note
            );
        }
    }
    if args.work.is_none() && !args.keep {
        let _ = std::fs::remove_dir_all(&work);
    }
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

struct ExecuteOpts<'a> {
    work: &'a Path,
    tools_dir: Option<&'a Path>,
    search_path: bool,
}

fn execute(opts: &ExecuteOpts<'_>) -> Result<Report> {
    let reference = reference_render();
    write_atomic(&opts.work.join("reference.png"), &encode_png(&reference)?)
        .context("writing the reference render")?;
    let glb = sample_glb().context("building the sample glTF")?;
    let glb_path = opts.work.join("tri.glb");
    let obj_path = opts.work.join("tri.obj");
    let usd_path = opts.work.join("tri.usda");
    let formats = vec![
        check_gltf(opts, &glb_path, &glb, &reference),
        check_obj(opts, &obj_path, &reference),
        check_usd(opts, &usd_path, &reference),
    ];
    Ok(Report {
        version: REPORT_VERSION,
        formats,
    })
}

fn check_gltf(opts: &ExecuteOpts<'_>, path: &Path, bytes: &[u8], reference: &RgbaImage) -> FormatRow {
    if let Err(err) = write_atomic(path, bytes) {
        return failed_format("gltf", CODE_EXPORT_FAILED, err.to_string());
    }
    let reimport = std::fs::read(path)
        .map_err(|err| err.to_string())
        .and_then(|file| import_gltf(&file, Forward::Keep).map_err(|err| err.to_string()))
        .and_then(|mesh| mesh_note(&mesh.positions, &mesh.indices));
    let tools = vec![
        run_validator(
            opts,
            "gltf-validator",
            &["gltf-validator", "gltf_validator"],
            path,
        ),
        run_render(opts, path, &opts.work.join("tri-gltf.png"), reference),
    ];
    finish_format("gltf", reimport, tools)
}

fn check_obj(opts: &ExecuteOpts<'_>, path: &Path, reference: &RgbaImage) -> FormatRow {
    let text = sample_obj();
    if let Err(err) = write_atomic(path, text.as_bytes()) {
        return failed_format("obj", CODE_EXPORT_FAILED, err.to_string());
    }
    let reimport = match import_obj_path(
        path,
        AssetId::new_random(),
        Forward::Keep,
        "linux",
        None,
        TextureCookQuality::High,
    ) {
        Ok(imported) => match imported.gltf.primary_mesh.to_cpu_mesh() {
            Ok(mesh) => mesh_note(&mesh.positions, &mesh.indices),
            Err(err) => Err(err.to_string()),
        },
        Err(err) => Err(err.to_string()),
    };
    let tools = vec![run_render(opts, path, &opts.work.join("tri-obj.png"), reference)];
    finish_format("obj", reimport, tools)
}

fn check_usd(opts: &ExecuteOpts<'_>, path: &Path, reference: &RgbaImage) -> FormatRow {
    if !usd_importer_present() {
        return FormatRow {
            format: "usd".into(),
            status: CheckStatus::Skip,
            code: CODE_USD_NOT_PRESENT.into(),
            note: "usd importer is not in this build".into(),
            tools: Vec::new(),
        };
    }
    let text = sample_usda();
    if let Err(err) = write_atomic(path, text.as_bytes()) {
        return failed_format("usd", CODE_EXPORT_FAILED, err.to_string());
    }
    let reimport = match import_usd_path(
        path,
        AssetId::new_random(),
        Forward::Keep,
        "linux",
        None,
        TextureCookQuality::High,
    ) {
        Ok(imported) => match imported.gltf.primary_mesh.to_cpu_mesh() {
            Ok(mesh) => mesh_note(&mesh.positions, &mesh.indices),
            Err(err) => Err(err.to_string()),
        },
        Err(ImportError::ImporterDisabled { .. }) => {
            return FormatRow {
                format: "usd".into(),
                status: CheckStatus::Skip,
                code: CODE_USD_NOT_PRESENT.into(),
                note: "usd importer is not in this build".into(),
                tools: Vec::new(),
            };
        }
        Err(err) => Err(err.to_string()),
    };
    let tools = vec![
        run_validator(opts, "usdchecker", &["usdchecker"], path),
        run_render(opts, path, &opts.work.join("tri-usd.png"), reference),
    ];
    finish_format("usd", reimport, tools)
}

fn finish_format(format: &str, reimport: Result<(), String>, tools: Vec<ToolRow>) -> FormatRow {
    let (status, code, mut note) = match reimport {
        Ok(()) => (CheckStatus::Pass, CODE_OK, "reimport matched".to_string()),
        Err(err) => (CheckStatus::Fail, CODE_REIMPORT_MISMATCH, clip_note(&err)),
    };
    if tools.iter().any(|tool| tool.status == CheckStatus::Fail) {
        let failed = tools.iter().find(|tool| tool.status == CheckStatus::Fail);
        let (code, note) = match failed {
            Some(tool) => (tool.code.clone(), format!("{}: {}", tool.tool, tool.note)),
            None => (CODE_TOOL_FAILED.to_string(), note),
        };
        return FormatRow {
            format: format.into(),
            status: CheckStatus::Fail,
            code,
            note: clip_note(&note),
            tools,
        };
    }
    let missing: Vec<&str> = tools
        .iter()
        .filter(|tool| tool.code == CODE_TOOL_MISSING)
        .map(|tool| tool.tool.as_str())
        .collect();
    if !missing.is_empty() && status == CheckStatus::Pass {
        note = format!("{note}; {}: {NOTE_TOOL_MISSING}", missing.join(", "));
    }
    FormatRow {
        format: format.into(),
        status,
        code: code.into(),
        note: clip_note(&note),
        tools,
    }
}

fn failed_format(format: &str, code: &str, note: String) -> FormatRow {
    FormatRow {
        format: format.into(),
        status: CheckStatus::Fail,
        code: code.into(),
        note: clip_note(&note),
        tools: Vec::new(),
    }
}

fn run_validator(opts: &ExecuteOpts<'_>, id: &str, names: &[&str], file: &Path) -> ToolRow {
    let Some(bin) = find_tool(names, opts.tools_dir, opts.search_path) else {
        return missing_tool(id);
    };
    match run_process(&bin, &[file.display().to_string()]) {
        ProcOut::Exited(0, _) => ToolRow {
            tool: id.into(),
            status: CheckStatus::Pass,
            code: CODE_OK.into(),
            note: "exit 0".into(),
        },
        ProcOut::Exited(code, stderr) => ToolRow {
            tool: id.into(),
            status: CheckStatus::Fail,
            code: CODE_TOOL_FAILED.into(),
            note: clip_note(&format!("exit {code}: {stderr}")),
        },
        ProcOut::TimedOut => ToolRow {
            tool: id.into(),
            status: CheckStatus::Fail,
            code: CODE_TOOL_TIMEOUT.into(),
            note: "the program did not exit".into(),
        },
        ProcOut::Spawn(err) => ToolRow {
            tool: id.into(),
            status: CheckStatus::Fail,
            code: CODE_TOOL_FAILED.into(),
            note: clip_note(&err.to_string()),
        },
    }
}

fn run_render(opts: &ExecuteOpts<'_>, file: &Path, png: &Path, reference: &RgbaImage) -> ToolRow {
    let Some(bin) = find_tool(&["f3d"], opts.tools_dir, opts.search_path) else {
        return missing_tool("f3d");
    };
    if !image_has_subject(reference) {
        return ToolRow {
            tool: "f3d".into(),
            status: CheckStatus::Fail,
            code: CODE_RENDER_MISMATCH.into(),
            note: "reference render is blank".into(),
        };
    }
    // A reused work directory can still contain a picture from an earlier run.
    if let Err(err) = std::fs::remove_file(png)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return ToolRow {
            tool: "f3d".into(),
            status: CheckStatus::Fail,
            code: CODE_RENDER_MISMATCH.into(),
            note: clip_note(&format!("cannot clear previous render: {err}")),
        };
    }
    let args = vec![
        "--output".into(),
        png.display().to_string(),
        "--resolution".into(),
        format!("{RENDER_SIDE},{RENDER_SIDE}"),
        file.display().to_string(),
    ];
    match run_process(&bin, &args) {
        ProcOut::Exited(0, _) => match image::open(png) {
            Ok(opened) if image_has_subject(&opened.to_rgba8()) => ToolRow {
                tool: "f3d".into(),
                status: CheckStatus::Pass,
                code: CODE_OK.into(),
                note: "render shows a subject".into(),
            },
            Ok(_) => ToolRow {
                tool: "f3d".into(),
                status: CheckStatus::Fail,
                code: CODE_RENDER_MISMATCH.into(),
                note: "render is blank".into(),
            },
            Err(err) => ToolRow {
                tool: "f3d".into(),
                status: CheckStatus::Fail,
                code: CODE_RENDER_MISMATCH.into(),
                note: clip_note(&format!("no render image: {err}")),
            },
        },
        ProcOut::Exited(code, stderr) => ToolRow {
            tool: "f3d".into(),
            status: CheckStatus::Fail,
            code: CODE_TOOL_FAILED.into(),
            note: clip_note(&format!("exit {code}: {stderr}")),
        },
        ProcOut::TimedOut => ToolRow {
            tool: "f3d".into(),
            status: CheckStatus::Fail,
            code: CODE_TOOL_TIMEOUT.into(),
            note: "the program did not exit".into(),
        },
        ProcOut::Spawn(err) => ToolRow {
            tool: "f3d".into(),
            status: CheckStatus::Fail,
            code: CODE_TOOL_FAILED.into(),
            note: clip_note(&err.to_string()),
        },
    }
}

fn missing_tool(id: &str) -> ToolRow {
    ToolRow {
        tool: id.into(),
        status: CheckStatus::Skip,
        code: CODE_TOOL_MISSING.into(),
        note: NOTE_TOOL_MISSING.into(),
    }
}

enum ProcOut {
    Exited(i32, String),
    TimedOut,
    Spawn(std::io::Error),
}

fn run_process(bin: &Path, args: &[String]) -> ProcOut {
    let mut command = Command::new(bin);
    command.args(args).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return ProcOut::Spawn(err),
    };
    let stderr = child.stderr.take();
    let reader = stderr.map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 256];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if buf.len() < 400 {
                            let room = 400 - buf.len();
                            let take = n.min(room);
                            buf.extend_from_slice(&chunk[..take]);
                        }
                    }
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });
    let exited = wait_child(&mut child);
    let stderr = reader.and_then(|handle| handle.join().ok()).unwrap_or_default();
    match exited {
        Ok(status) => ProcOut::Exited(status.code().unwrap_or(1), stderr),
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => ProcOut::TimedOut,
        Err(err) => ProcOut::Spawn(err),
    }
}

/// The process exit status, or an error when waiting fails or the wait limit is reached.
fn wait_child(child: &mut std::process::Child) -> std::io::Result<std::process::ExitStatus> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if start.elapsed() >= TOOL_WAIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "tool wait"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(err) => return Err(err),
        }
    }
}

fn find_tool(names: &[&str], tools_dir: Option<&Path>, search_path: bool) -> Option<PathBuf> {
    if let Some(dir) = tools_dir {
        for name in names {
            let path = dir.join(name);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    if !search_path {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let path = dir.join(name);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

fn usd_importer_present() -> bool {
    regia_asset_pipeline::enabled_features().contains(&"usd_import")
}

fn mesh_note(positions: &[[f32; 3]], indices: &[u32]) -> Result<(), String> {
    if indices.len() < 3 || !indices.len().is_multiple_of(3) {
        return Err(format!("index count {}", indices.len()));
    }
    if positions.len() < 3 {
        return Err(format!("vertex count {}", positions.len()));
    }
    if !bounds_match(positions) {
        let (min, max) = aabb(positions);
        return Err(format!("bounds {min:?} .. {max:?}"));
    }
    // Bounds alone also match a collapsed face with unused vertices elsewhere in the mesh.
    for triangle in indices.as_chunks::<3>().0 {
        let mut matched = [false; 3];
        for &index in triangle {
            let Some(&[x, y, z]) = positions.get(index as usize) else {
                return Err(format!("index {index} outside the vertex buffer"));
            };
            if let Some(slot) = SAMPLE.iter().position(|&p| near3([x.abs(), y, z], p)) {
                matched[slot] = true;
            }
        }
        if matched == [true; 3] {
            return Ok(());
        }
    }
    Err("no indexed face contains the sample triangle".into())
}

fn bounds_match(positions: &[[f32; 3]]) -> bool {
    let (min, max) = aabb(positions);
    let keep = near3(min, [0.0, 0.0, 0.0]) && near3(max, [1.0, 1.0, 0.0]);
    // The importer's axis turn is (x, y, z) -> (-x, y, -z). The sample then spans x in [-1, 0].
    let turned = near3(min, [-1.0, 0.0, 0.0]) && near3(max, [0.0, 1.0, 0.0]);
    keep || turned
}

fn aabb(positions: &[[f32; 3]]) -> ([f32; 3], [f32; 3]) {
    let mut min = [f32::MAX; 3];
    let mut max = [f32::MIN; 3];
    for position in positions {
        for axis in 0..3 {
            min[axis] = min[axis].min(position[axis]);
            max[axis] = max[axis].max(position[axis]);
        }
    }
    (min, max)
}

fn near3(got: [f32; 3], want: [f32; 3]) -> bool {
    got.iter().zip(want).all(|(a, b)| (a - b).abs() <= 1.0e-2)
}

fn sample_obj() -> String {
    let mut text = String::from("o Tri\n");
    for position in SAMPLE {
        text.push_str(&format!(
            "v {:.6} {:.6} {:.6}\n",
            position[0], position[1], position[2]
        ));
    }
    text.push_str("f 1 2 3\n");
    text
}

fn sample_usda() -> String {
    "\
#usda 1.0
(
    metersPerUnit = 1
)
def Mesh \"Tri\"
{
    int[] faceVertexCounts = [3]
    int[] faceVertexIndices = [0, 1, 2]
    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
}
"
    .to_string()
}

fn sample_glb() -> Result<Vec<u8>> {
    let mut bin = Vec::with_capacity(44);
    for position in SAMPLE {
        for component in position {
            bin.extend(component.to_le_bytes());
        }
    }
    let index_at = bin.len();
    // UNSIGNED_INT (5125). The importer's triangle fixtures use this component type.
    for index in [0u32, 1, 2] {
        bin.extend(index.to_le_bytes());
    }
    let index_len = bin.len() - index_at;
    let data_len = bin.len();
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let json = serde_json::json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "name": "Tri"}],
        "meshes": [{
            "name": "Tri",
            "primitives": [{
                "attributes": {"POSITION": 0},
                "indices": 1,
                "mode": 4
            }]
        }],
        "accessors": [
            {
                "bufferView": 0,
                "componentType": 5126,
                "count": 3,
                "type": "VEC3",
                "min": [0.0, 0.0, 0.0],
                "max": [1.0, 1.0, 0.0]
            },
            {
                "bufferView": 1,
                "componentType": 5125,
                "count": 3,
                "type": "SCALAR"
            }
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": index_at},
            {"buffer": 0, "byteOffset": index_at, "byteLength": index_len}
        ],
        "buffers": [{"byteLength": data_len}]
    });
    let mut json_bytes = serde_json::to_vec(&json).context("sample glTF json")?;
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend(u32::try_from(total).context("glb length")?.to_le_bytes());
    push_chunk(&mut out, 0x4E4F_534A, &json_bytes)?;
    push_chunk(&mut out, 0x004E_4942, &bin)?;
    Ok(out)
}

fn push_chunk(out: &mut Vec<u8>, kind: u32, payload: &[u8]) -> Result<()> {
    let len = u32::try_from(payload.len()).context("glb chunk longer than 4 GiB")?;
    out.extend(len.to_le_bytes());
    out.extend(kind.to_le_bytes());
    out.extend(payload);
    Ok(())
}

fn reference_render() -> RgbaImage {
    let mut image = RgbaImage::from_pixel(RENDER_SIDE, RENDER_SIDE, Rgba([255, 255, 255, 255]));
    let a = (8i32, 24i32);
    let b = (24i32, 24i32);
    let c = (16i32, 8i32);
    for y in 0..RENDER_SIDE {
        for x in 0..RENDER_SIDE {
            let px = i32::try_from(x).unwrap_or(0);
            let py = i32::try_from(y).unwrap_or(0);
            if point_in_triangle(px, py, a, b, c) {
                image.put_pixel(x, y, Rgba([200, 30, 30, 255]));
            }
        }
    }
    image
}

fn point_in_triangle(px: i32, py: i32, a: (i32, i32), b: (i32, i32), c: (i32, i32)) -> bool {
    let ab = edge(a, b, px, py);
    let bc = edge(b, c, px, py);
    let ca = edge(c, a, px, py);
    (ab >= 0 && bc >= 0 && ca >= 0) || (ab <= 0 && bc <= 0 && ca <= 0)
}

fn edge(from: (i32, i32), to: (i32, i32), px: i32, py: i32) -> i32 {
    (px - from.0) * (to.1 - from.1) - (py - from.1) * (to.0 - from.0)
}

fn image_has_subject(image: &RgbaImage) -> bool {
    if image.width() == 0 || image.height() == 0 {
        return false;
    }
    let corner = image.get_pixel(0, 0).0;
    image.pixels().any(|pixel| {
        pixel
            .0
            .iter()
            .zip(corner)
            .any(|(channel, background)| channel.abs_diff(background) > 16)
    })
}

fn encode_png(image: &RgbaImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut bytes);
    image
        .write_to(&mut cursor, image::ImageFormat::Png)
        .context("encoding the reference png")?;
    Ok(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    // The three sample files share a stem. Keep their temporary names distinct too.
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}-{}.tmp", std::process::id(), next_id()));
    let tmp = PathBuf::from(name);
    let mut file = std::fs::File::create_new(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn next_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn fresh_work_dir() -> Result<PathBuf> {
    let n = next_id();
    let dir = std::env::temp_dir().join(format!("regia-export-roundtrip-{}-{n}", std::process::id()));
    std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

fn status_word(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Pass => "pass",
        CheckStatus::Skip => "skip",
        CheckStatus::Fail => "fail",
    }
}

fn clip_note(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in flat.chars() {
        if out.chars().count() == 240 {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn execute_in(work: &Path, tools: Option<&Path>, search_path: bool) -> Report {
        execute(&ExecuteOpts {
            work,
            tools_dir: tools,
            search_path,
        })
        .expect("roundtrip")
    }

    fn row<'a>(report: &'a Report, format: &str) -> &'a FormatRow {
        report
            .formats
            .iter()
            .find(|row| row.format == format)
            .expect("format")
    }

    #[cfg(unix)]
    fn tool<'a>(row: &'a FormatRow, id: &str) -> &'a ToolRow {
        row.tools.iter().find(|tool| tool.tool == id).expect("tool")
    }

    #[test]
    fn reference_render_has_a_subject_and_a_blank_image_does_not() {
        let reference = reference_render();
        assert!(image_has_subject(&reference));
        let blank = RgbaImage::from_pixel(8, 8, Rgba([255, 255, 255, 255]));
        assert!(!image_has_subject(&blank));
    }

    #[test]
    fn sample_bounds_match_keep_and_the_y_turn() {
        assert!(bounds_match(&SAMPLE));
        let turned = [[0.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        assert!(bounds_match(&turned));
        assert!(!bounds_match(&[
            [2.0, 2.0, 2.0],
            [3.0, 2.0, 2.0],
            [2.0, 3.0, 2.0]
        ]));
    }

    #[test]
    fn reimport_checks_the_referenced_triangle() {
        assert!(mesh_note(&SAMPLE, &[2, 1, 0]).is_ok());
        assert!(mesh_note(&SAMPLE, &[0, 0, 0]).is_err());
        assert!(mesh_note(&SAMPLE, &[0, 1, 3]).is_err());
        let wrong = [[0.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        assert!(mesh_note(&wrong, &[0, 1, 2]).is_err());
    }

    #[test]
    fn tool_missing_skips_the_programs_and_the_reimport_passes() {
        let dir = regia_test_utils::TempDir::new("rtci-missing");
        let report = execute_in(dir.path(), None, false);
        assert!(report.ok(), "{report:?}");
        for format in ["gltf", "obj", "usd"] {
            let row = row(&report, format);
            assert_eq!(row.status, CheckStatus::Pass, "{format}: {row:?}");
            assert!(
                row.tools.iter().all(|tool| tool.code == CODE_TOOL_MISSING),
                "{row:?}"
            );
            assert!(row.tools.iter().all(|tool| tool.note == NOTE_TOOL_MISSING));
            assert!(row.note.contains(NOTE_TOOL_MISSING), "{}", row.note);
        }
        let json = serde_json::to_string(&report).expect("json");
        assert!(json.contains("\"status\":\"pass\""));
        assert!(json.contains("\"status\":\"skip\""));
    }

    #[cfg(unix)]
    fn write_stub(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("stub");
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
    }

    #[cfg(unix)]
    fn write_png(path: &Path, subject: bool) {
        let mut image = RgbaImage::from_pixel(8, 8, Rgba([255, 255, 255, 255]));
        if subject {
            image.put_pixel(4, 4, Rgba([200, 30, 30, 255]));
        }
        image.save(path).expect("png");
    }

    #[cfg(unix)]
    const F3D_STUB: &str = "\
#!/bin/sh
out=\"\"
prev=\"\"
for arg in \"$@\"; do
  if [ \"$prev\" = \"--output\" ]; then
    out=\"$arg\"
  fi
  prev=\"$arg\"
done
if [ -n \"$out\" ]; then
  cp \"$RTCI_PNG\" \"$out\" || exit 2
fi
exit 0
";

    #[test]
    #[cfg(unix)]
    fn a_failing_validator_fails_gltf_only() {
        let dir = regia_test_utils::TempDir::new("rtci-fail");
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).expect("tools");
        write_stub(
            &tools,
            "gltf-validator",
            "#!/bin/sh\necho validator-rejected >&2\nexit 1\n",
        );
        let work = dir.join("work");
        std::fs::create_dir_all(&work).expect("work");
        let report = execute_in(&work, Some(&tools), false);
        let gltf = row(&report, "gltf");
        assert_eq!(gltf.status, CheckStatus::Fail, "{gltf:?}");
        let validator = tool(gltf, "gltf-validator");
        assert_eq!(validator.code, CODE_TOOL_FAILED);
        assert_eq!(tool(gltf, "f3d").code, CODE_TOOL_MISSING);
        assert_eq!(
            row(&report, "obj").status,
            CheckStatus::Pass,
            "{:?}",
            row(&report, "obj")
        );
        assert!(!report.ok());
    }

    #[test]
    #[cfg(unix)]
    fn missing_render_cannot_reuse_a_previous_picture() {
        let dir = regia_test_utils::TempDir::new("rtci-stale");
        write_stub(dir.path(), "f3d", "#!/bin/sh\nexit 0\n");
        write_png(&dir.join("tri-obj.png"), true);
        let report = execute_in(dir.path(), Some(dir.path()), false);
        assert_eq!(tool(row(&report, "obj"), "f3d").code, CODE_RENDER_MISMATCH);
        assert!(!report.ok());
    }

    #[test]
    #[cfg(unix)]
    fn a_blank_render_is_a_mismatch() {
        let dir = regia_test_utils::TempDir::new("rtci-mismatch");
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).expect("tools");
        let png = tools.join("blank.png");
        write_png(&png, false);
        write_stub(&tools, "gltf-validator", "#!/bin/sh\nexit 0\n");
        write_stub(&tools, "usdchecker", "#!/bin/sh\nexit 0\n");
        let script = F3D_STUB.replace("$RTCI_PNG", &png.display().to_string());
        write_stub(&tools, "f3d", &script);
        let work = dir.join("work");
        std::fs::create_dir_all(&work).expect("work");
        let report = execute_in(&work, Some(&tools), false);
        for format in ["gltf", "obj", "usd"] {
            let row = row(&report, format);
            assert_eq!(row.status, CheckStatus::Fail, "{format}: {row:?}");
            assert_eq!(tool(row, "f3d").code, CODE_RENDER_MISMATCH, "{format}");
        }
        assert_eq!(
            tool(row(&report, "gltf"), "gltf-validator").status,
            CheckStatus::Pass
        );
    }

    #[test]
    #[cfg(unix)]
    fn stubs_that_pass_mark_every_format_pass() {
        let dir = regia_test_utils::TempDir::new("rtci-pass");
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).expect("tools");
        let png = tools.join("subject.png");
        write_png(&png, true);
        write_stub(&tools, "gltf-validator", "#!/bin/sh\nexit 0\n");
        write_stub(&tools, "usdchecker", "#!/bin/sh\nexit 0\n");
        let script = F3D_STUB.replace("$RTCI_PNG", &png.display().to_string());
        write_stub(&tools, "f3d", &script);
        let work = dir.join("work");
        std::fs::create_dir_all(&work).expect("work");
        let report = execute_in(&work, Some(&tools), false);
        assert!(report.ok(), "{report:?}");
        for format in ["gltf", "obj", "usd"] {
            let row = row(&report, format);
            assert_eq!(row.status, CheckStatus::Pass, "{format}: {row:?}");
            assert!(
                row.tools.iter().all(|tool| tool.status == CheckStatus::Pass),
                "{row:?}"
            );
        }
    }
}
