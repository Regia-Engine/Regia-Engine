// SPDX-License-Identifier: MPL-2.0
//! Launch-to-play measuring stamp (ADR-16417, spec 21 § 7).
//!
//! The editor writes one JSON object when `--play-on-start` has presented the requested number of
//! play frames. `process_start_unix_ms` is the operating system's process start, so time spent
//! before `main` is included. The other times are milliseconds after that instant on a monotonic
//! clock. The file is a measuring output: the engine never reads it back.
//!
//! A headless editor has no swapchain. The first completed play-world frame is the first presented
//! play frame there, and the window-shown time is the moment the headless loop is ready to draw.
//! A windowed editor records window-shown when the OS window is created and the present time after
//! the redraw that showed a play frame. `--play-on-start` exits without saving the level or the
//! view state. The pipeline cache is still written on the way out.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regia_ecs::prelude::*;

use crate::agent_ext::EditorProject;
use crate::level_io::OpenLevel;
use crate::pie::{PieRequest, PieRequests, PieStatus, PlayMode};

/// JSON `format` string.
pub const FORMAT: &str = "launch-timing";

/// JSON `version`.
pub const VERSION: u32 = 1;

/// Linux reports `starttime` in this many ticks per second (the user-space ABI clock).
#[cfg(target_os = "linux")]
const LINUX_USER_HZ: u64 = 100;

/// 100 ns ticks from 1601-01-01 to 1970-01-01.
const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

/// What `--play-on-start` and `--timing-stamp` ask the editor to do.
#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Queue play once the project level is open.
    pub play_on_start: bool,
    /// Presented play frames to run, counting the first presented frame. Values below 1 act as 1.
    pub exit_after_play_frames: u64,
    /// Where the stamp is written. `None` still exits after the play frames and writes nothing.
    pub stamp: Option<PathBuf>,
    /// The page cache was dropped before this process. Recorded on the stamp; this process does not drop it.
    pub cold: bool,
    /// Project directory from `--project`, when the flag was set.
    pub project: Option<PathBuf>,
}

/// Options when either measuring flag is set, otherwise `None` (the editor runs unchanged).
#[must_use]
pub fn options_from_flags(
    play_on_start: bool,
    exit_after_play_frames: Option<u64>,
    stamp: Option<&str>,
    cold: bool,
    project: Option<&str>,
) -> Option<LaunchOptions> {
    let stamp = stamp.filter(|path| !path.is_empty()).map(PathBuf::from);
    if !play_on_start && stamp.is_none() {
        return None;
    }
    Some(LaunchOptions {
        play_on_start,
        exit_after_play_frames: exit_after_play_frames.unwrap_or(1).max(1),
        stamp,
        cold,
        project: project.map(PathBuf::from),
    })
}

/// Monotonic milliseconds after the process start instant.
#[derive(Debug, Clone)]
struct MonoOrigin {
    process_start_unix_ms: u64,
    origin: Instant,
}

impl MonoOrigin {
    fn capture() -> Self {
        let wall_ms = unix_ms_now();
        let instant = Instant::now();
        let start = os_process_start_unix_ms().unwrap_or(wall_ms);
        let ahead = wall_ms.saturating_sub(start);
        let origin = instant
            .checked_sub(Duration::from_millis(ahead))
            .unwrap_or(instant);
        Self {
            process_start_unix_ms: start,
            origin,
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// The stamp fields, in the order the file writes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchStamp {
    /// Operating-system process start, Unix milliseconds.
    pub process_start_unix_ms: u64,
    /// Milliseconds from the process start to the window (or the headless ready point).
    pub window_shown_ms: u64,
    /// Milliseconds from the process start to the open project level.
    pub level_loaded_ms: u64,
    /// Milliseconds from the process start to play mode.
    pub play_started_ms: u64,
    /// Milliseconds from the process start to the first presented play frame.
    pub first_play_present_ms: u64,
    /// This process's executable path.
    pub binary: String,
    /// BLAKE3 of that executable.
    pub binary_hash: String,
    /// Project directory.
    pub project: String,
    /// GPU adapter name, or `unavailable` when no device was opened.
    pub gpu: String,
    /// Whether the launcher dropped the page cache before this process.
    pub cold: bool,
}

impl LaunchStamp {
    /// `window_shown <= level_loaded <= play_started <= first_play_present`.
    #[must_use]
    pub fn intervals_in_order(&self) -> bool {
        self.window_shown_ms <= self.level_loaded_ms
            && self.level_loaded_ms <= self.play_started_ms
            && self.play_started_ms <= self.first_play_present_ms
    }

    /// The measuring JSON object, one line, with a trailing newline.
    ///
    /// Field order is the declaration order below. A `serde_json` map sorts keys, so this uses
    /// a struct serializer, which writes fields in source order.
    #[must_use]
    pub fn to_json(&self) -> String {
        #[derive(serde::Serialize)]
        struct StampJson<'a> {
            format: &'static str,
            version: u32,
            process_start_unix_ms: u64,
            window_shown_ms: u64,
            level_loaded_ms: u64,
            play_started_ms: u64,
            first_play_present_ms: u64,
            binary: &'a str,
            binary_hash: &'a str,
            project: &'a str,
            gpu: &'a str,
            cold: bool,
        }
        let body = StampJson {
            format: FORMAT,
            version: VERSION,
            process_start_unix_ms: self.process_start_unix_ms,
            window_shown_ms: self.window_shown_ms,
            level_loaded_ms: self.level_loaded_ms,
            play_started_ms: self.play_started_ms,
            first_play_present_ms: self.first_play_present_ms,
            binary: &self.binary,
            binary_hash: &self.binary_hash,
            project: &self.project,
            gpu: &self.gpu,
            cold: self.cold,
        };
        let mut text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
        text.push('\n');
        text
    }
}

/// Edit-world state for one measuring run.
#[derive(Resource, Debug)]
pub struct LaunchTiming {
    play_on_start: bool,
    exit_after_play_frames: u64,
    stamp_path: Option<PathBuf>,
    cold: bool,
    project: Option<PathBuf>,
    origin: MonoOrigin,
    window_shown_ms: Option<u64>,
    level_loaded_ms: Option<u64>,
    play_started_ms: Option<u64>,
    first_play_present_ms: Option<u64>,
    frames_at_present: u64,
    presented_frames: u64,
    queued: bool,
    finished: bool,
    wrote: bool,
}

impl LaunchTiming {
    fn new(options: LaunchOptions) -> Self {
        Self {
            play_on_start: options.play_on_start,
            exit_after_play_frames: options.exit_after_play_frames.max(1),
            stamp_path: options.stamp,
            cold: options.cold,
            project: options.project,
            origin: MonoOrigin::capture(),
            window_shown_ms: None,
            level_loaded_ms: None,
            play_started_ms: None,
            first_play_present_ms: None,
            frames_at_present: 0,
            presented_frames: 0,
            queued: false,
            finished: false,
            wrote: false,
        }
    }

    fn note_window(&mut self, now_ms: u64) {
        if self.window_shown_ms.is_none() {
            self.window_shown_ms = Some(now_ms);
        }
    }

    fn observe(&mut self, level_open: bool, playing: bool, frames: u64, presented: bool, now_ms: u64) {
        if self.finished {
            return;
        }
        self.note_window(now_ms);
        if self.level_loaded_ms.is_none() && level_open {
            self.level_loaded_ms = Some(now_ms);
        }
        if self.play_started_ms.is_none() && playing {
            self.play_started_ms = Some(now_ms);
        }
        if self.first_play_present_ms.is_none() && presented && playing && frames >= 1 {
            self.first_play_present_ms = Some(now_ms);
            self.frames_at_present = frames;
            self.presented_frames = 1;
        } else if self.first_play_present_ms.is_some() && frames > self.frames_at_present {
            self.presented_frames = 1 + frames - self.frames_at_present;
        }
        if self.play_on_start
            && self.presented_frames >= self.exit_after_play_frames
            && self.milestones_complete()
        {
            self.finished = true;
        }
    }

    fn milestones_complete(&self) -> bool {
        self.window_shown_ms.is_some()
            && self.level_loaded_ms.is_some()
            && self.play_started_ms.is_some()
            && self.first_play_present_ms.is_some()
    }

    fn wants_play_request(&self) -> bool {
        self.play_on_start && self.level_loaded_ms.is_some() && !self.queued && !self.finished
    }

    fn stamp(
        &self,
        binary: String,
        binary_hash: String,
        project: String,
        gpu: String,
    ) -> Option<LaunchStamp> {
        Some(LaunchStamp {
            process_start_unix_ms: self.origin.process_start_unix_ms,
            window_shown_ms: self.window_shown_ms?,
            level_loaded_ms: self.level_loaded_ms?,
            play_started_ms: self.play_started_ms?,
            first_play_present_ms: self.first_play_present_ms?,
            binary,
            binary_hash,
            project,
            gpu,
            cold: self.cold,
        })
    }
}

/// Insert the measuring resource. A second call replaces the previous one.
pub fn install(world: &mut World, options: LaunchOptions) {
    world.insert_resource(LaunchTiming::new(options));
}

/// Record the window, or the headless ready point, if it is not recorded yet.
pub fn note_ready(world: &mut World) {
    let Some(mut timing) = world.get_resource_mut::<LaunchTiming>() else {
        return;
    };
    let now = timing.origin.now_ms();
    timing.note_window(now);
}

/// The editor should keep redrawing until the measuring run has finished.
#[must_use]
pub fn wants_frames(world: &World) -> bool {
    world
        .get_resource::<LaunchTiming>()
        .is_some_and(|timing| timing.play_on_start && !timing.finished)
}

/// The measuring run has presented enough play frames.
#[must_use]
pub fn finished(world: &World) -> bool {
    world
        .get_resource::<LaunchTiming>()
        .is_some_and(|timing| timing.finished)
}

/// Play-on-start must not save the level or the view state on the way out.
#[must_use]
pub fn suppresses_saves(world: &World) -> bool {
    world
        .get_resource::<LaunchTiming>()
        .is_some_and(|timing| timing.play_on_start && timing.finished)
}

/// Advance the measuring run.
///
/// `presented` is true after a window redraw, and true for every headless frame (the completed
/// play frame is the present). Returns whether the run is finished.
pub fn observe(world: &mut World, presented: bool) -> bool {
    let now = world
        .get_resource::<LaunchTiming>()
        .map(|timing| timing.origin.now_ms());
    let Some(now) = now else {
        return false;
    };
    observe_at(world, presented, now)
}

/// [`observe`] with a caller-supplied millisecond offset. Tests use fixed values.
pub fn observe_at(world: &mut World, presented: bool, now_ms: u64) -> bool {
    let Some(mut timing) = world.remove_resource::<LaunchTiming>() else {
        return false;
    };
    let level_open = world.get_resource::<OpenLevel>().is_some()
        && world
            .get_resource::<EditorProject>()
            .and_then(|project| project.root.as_ref())
            .is_some();
    let (playing, frames) = world
        .get_resource::<PieStatus>()
        .map(|status| (status.mode == Some(PlayMode::Playing), status.frames))
        .unwrap_or((false, 0));
    timing.observe(level_open, playing, frames, presented, now_ms);
    if timing.wants_play_request() {
        world
            .get_resource_or_insert_with::<PieRequests>(Default::default)
            .push(PieRequest::Play);
        timing.queued = true;
    }
    if timing.finished && !timing.wrote {
        timing.wrote = true;
        if let Some(path) = timing.stamp_path.clone() {
            write_stamp(world, &timing, &path);
        }
    }
    let done = timing.finished;
    world.insert_resource(timing);
    done
}

fn write_stamp(world: &World, timing: &LaunchTiming, path: &Path) {
    let binary = std::env::current_exe().unwrap_or_default();
    let binary_hash = blake3_file(&binary).unwrap_or_default();
    let project = timing
        .project
        .clone()
        .or_else(|| {
            world
                .get_resource::<EditorProject>()
                .and_then(|project| project.root.clone())
        })
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let gpu = gpu_name(world);
    let Some(stamp) = timing.stamp(binary.display().to_string(), binary_hash, project, gpu) else {
        tracing::warn!(target: "regia_editor", "launch timing finished before every milestone was set");
        return;
    };
    let json = stamp.to_json();
    if let Err(err) = crate::atomic_write::write_atomic(path, json.as_bytes()) {
        tracing::warn!(target: "regia_editor", "launch timing stamp {} was not written: {err}", path.display());
    }
}

fn gpu_name(world: &World) -> String {
    if let Some(headless) = world.get_resource::<crate::headless::HeadlessEditor>()
        && let Some(adapter) = &headless.adapter
    {
        return adapter.name.clone();
    }
    if let Some(device) = world.get_resource::<regia_render::RenderDevice>() {
        return device.adapter.get_info().name;
    }
    "unavailable".to_string()
}

fn blake3_file(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().to_hex().to_string())
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// `starttime` from `/proc/self/stat` (field 22). `comm` may contain spaces, so the count starts
/// after the last `)`.
#[must_use]
pub fn parse_stat_start_ticks(stat: &str) -> Option<u64> {
    let after = stat.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    fields.nth(19)?.parse().ok()
}

/// `btime` from `/proc/stat`, seconds since the Unix epoch.
#[must_use]
pub fn parse_btime(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix("btime ")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// Unix milliseconds of a process that started `start_ticks` after boot.
#[must_use]
pub fn process_start_unix_ms(btime_secs: u64, start_ticks: u64, ticks_per_sec: u64) -> Option<u64> {
    if ticks_per_sec == 0 {
        return None;
    }
    let boot_ms = btime_secs.checked_mul(1000)?;
    let offset_ms = start_ticks.checked_mul(1000)? / ticks_per_sec;
    boot_ms.checked_add(offset_ms)
}

/// FILETIME (100 ns since 1601-01-01) as Unix milliseconds.
#[must_use]
pub fn filetime_100ns_to_unix_ms(ticks: u64) -> Option<u64> {
    ticks
        .checked_sub(WINDOWS_EPOCH_DIFF_100NS)
        .map(|delta| delta / 10_000)
}

fn os_process_start_unix_ms() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux_process_start_unix_ms()
    }
    #[cfg(windows)]
    {
        windows_process_start_unix_ms()
    }
    #[cfg(target_os = "macos")]
    {
        macos_process_start_unix_ms()
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_process_start_unix_ms() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let ticks = parse_stat_start_ticks(&stat)?;
    let boot = std::fs::read_to_string("/proc/stat").ok()?;
    let btime = parse_btime(&boot)?;
    process_start_unix_ms(btime, ticks, LINUX_USER_HZ)
}

#[cfg(windows)]
fn windows_process_start_unix_ms() -> Option<u64> {
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    // SAFETY: declares `GetProcessTimes`. The call below writes only the four local FILETIME values.
    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessTimes(
            process: *mut core::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    let mut creation = FileTime { low: 0, high: 0 };
    let mut exit = FileTime { low: 0, high: 0 };
    let mut kernel = FileTime { low: 0, high: 0 };
    let mut user = FileTime { low: 0, high: 0 };
    // SAFETY: GetCurrentProcess returns a pseudo-handle that does not need closing. The four
    // FILETIME outputs are writable locals, and a zero return means the times were not written.
    #[allow(unsafe_code)]
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    let ticks = (u64::from(creation.high) << 32) | u64::from(creation.low);
    filetime_100ns_to_unix_ms(ticks)
}

#[cfg(target_os = "macos")]
fn macos_process_start_unix_ms() -> Option<u64> {
    // `proc_bsdinfo`: eight uint32 fields, then `comm[16]`, `name[32]`, five uint32 fields,
    // `nice`, then `pbi_start_tvsec` / `pbi_start_tvusec` at byte 120. `PROC_PIDTBSDINFO` is 3.
    const PROC_PIDTBSDINFO: i32 = 3;
    const START_OFFSET: usize = 120;
    // SAFETY: declares `proc_pidinfo`. The call below writes only into `buf`.
    #[allow(unsafe_code)]
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut core::ffi::c_void,
            buffersize: i32,
        ) -> i32;
    }
    let mut buf = [0_u8; 1024];
    let pid = i32::try_from(std::process::id()).ok()?;
    // SAFETY: the buffer is 1024 writable bytes and the call only writes into it. A short or
    // negative return means the start time was not filled.
    #[allow(unsafe_code)]
    let written = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDTBSDINFO,
            0,
            buf.as_mut_ptr().cast(),
            i32::try_from(buf.len()).unwrap_or(i32::MAX),
        )
    };
    if written < i32::try_from(START_OFFSET + 16).unwrap_or(i32::MAX) {
        return None;
    }
    let sec = u64::from_le_bytes(buf[START_OFFSET..START_OFFSET + 8].try_into().ok()?);
    let usec = u64::from_le_bytes(buf[START_OFFSET + 8..START_OFFSET + 16].try_into().ok()?);
    sec.checked_mul(1000)?.checked_add(usec / 1000)
}

/// How many files `evict_tree` advised the kernel to drop.
///
/// On Linux this is `posix_fadvise(POSIX_FADV_DONTNEED)` for every regular file under `path`
/// (or for `path` itself when it is a file). Shared libraries and the project tree are included
/// by the caller choosing `path`. A cargo target is not walked unless it is the path. Windows
/// and macOS return `cold_unavailable`: an unprivileged process cannot drop the page cache there.
///
/// # Errors
///
/// `cold_unavailable` off Linux. A directory that cannot be read, or a file that cannot be
/// advised, returns the OS error text.
pub fn evict_tree(path: &Path) -> Result<u64, String> {
    #[cfg(target_os = "linux")]
    {
        linux_evict_tree(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Err("cold_unavailable".to_string())
    }
}

/// Pages of `path` that are resident, via `mincore` on a read-only shared mapping that is not touched.
///
/// # Errors
///
/// `cold_unavailable` off Linux, or the OS error when the file cannot be mapped.
#[cfg(target_os = "linux")]
pub fn resident_pages(path: &Path) -> Result<usize, String> {
    linux_resident_pages(path)
}

#[cfg(target_os = "linux")]
fn linux_evict_tree(path: &Path) -> Result<u64, String> {
    let meta = std::fs::metadata(path).map_err(|err| err.to_string())?;
    if meta.is_file() {
        linux_evict_file(path)?;
        return Ok(1);
    }
    let mut count = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| err.to_string())?;
            let child = entry.path();
            let kind = entry.file_type().map_err(|err| err.to_string())?;
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(child);
            } else if kind.is_file() {
                linux_evict_file(&child)?;
                count += 1;
            }
        }
    }
    Ok(count)
}

#[cfg(target_os = "linux")]
fn linux_evict_file(path: &Path) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    file.sync_all()
        .map_err(|err| format!("{}: {err}", path.display()))?;
    // SAFETY: `fd` is a live descriptor of `path`. Offset 0 and length 0 advise the whole file.
    // `POSIX_FADV_DONTNEED` is 4. A non-zero return is reported and the descriptor is not reused.
    #[allow(unsafe_code)]
    let rc = unsafe { pages::posix_fadvise(file.as_raw_fd(), 0, 0, pages::POSIX_FADV_DONTNEED) };
    if rc != 0 {
        return Err(format!("{}: posix_fadvise returned {rc}", path.display()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn linux_resident_pages(path: &Path) -> Result<usize, String> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let len = usize::try_from(file.metadata().map_err(|err| err.to_string())?.len())
        .map_err(|_| format!("{}: file is larger than this process can map", path.display()))?;
    if len == 0 {
        return Ok(0);
    }
    let page = pages::page_size();
    // SAFETY: the mapping is read-only and shared, sized to the file, and `mincore` writes one
    // byte per page into `vec`. The address is not used after `munmap`. Mapping does not fault
    // the pages in; only a load would.
    #[allow(unsafe_code)]
    let resident = unsafe {
        let addr = pages::mmap(
            std::ptr::null_mut(),
            len,
            pages::PROT_READ,
            pages::MAP_SHARED,
            file.as_raw_fd(),
            0,
        );
        if addr == pages::MAP_FAILED {
            return Err(format!("{}: mmap failed", path.display()));
        }
        let pages = len.div_ceil(page);
        let mut vec = vec![0u8; pages];
        let rc = pages::mincore(addr, len, vec.as_mut_ptr());
        let _ = pages::munmap(addr, len);
        if rc != 0 {
            return Err(format!("{}: mincore failed", path.display()));
        }
        vec.iter().filter(|byte| (*byte & 1) == 1).count()
    };
    Ok(resident)
}

#[cfg(target_os = "linux")]
mod pages {
    use std::ffi::c_void;

    /// `posix_fadvise` advice that drops the page cache for the range.
    pub const POSIX_FADV_DONTNEED: i32 = 4;
    pub const PROT_READ: i32 = 1;
    pub const MAP_SHARED: i32 = 1;
    pub const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
    const SC_PAGESIZE: i32 = 30;

    // SAFETY: libc process-page calls. Each caller passes a live descriptor or a mapping it owns.
    #[allow(unsafe_code)]
    #[link(name = "c")]
    unsafe extern "C" {
        pub fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
        pub fn mincore(addr: *mut c_void, length: usize, vec: *mut u8) -> i32;
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> i32;
        fn sysconf(name: i32) -> i64;
    }

    pub fn page_size() -> usize {
        // SAFETY: `sysconf(_SC_PAGESIZE)` writes nothing and returns the host page size or -1.
        #[allow(unsafe_code)]
        let size = unsafe { sysconf(SC_PAGESIZE) };
        match usize::try_from(size) {
            Ok(page) if page > 0 => page,
            _ => 4096,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp_at(window: u64, level: u64, play: u64, present: u64) -> LaunchStamp {
        LaunchStamp {
            process_start_unix_ms: 1_700_000_000_000,
            window_shown_ms: window,
            level_loaded_ms: level,
            play_started_ms: play,
            first_play_present_ms: present,
            binary: "/bin/regia-editor".to_string(),
            binary_hash: "abc".to_string(),
            project: "/proj".to_string(),
            gpu: "adapter".to_string(),
            cold: false,
        }
    }

    #[test]
    fn ordered_intervals_round_trip_through_the_stamp_json() {
        let stamp = stamp_at(10, 20, 30, 40);
        assert!(stamp.intervals_in_order());
        let text = stamp.to_json();
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["format"], "launch-timing");
        assert_eq!(value["version"], 1);
        assert_eq!(value["process_start_unix_ms"], 1_700_000_000_000_u64);
        assert_eq!(value["window_shown_ms"], 10);
        assert_eq!(value["level_loaded_ms"], 20);
        assert_eq!(value["play_started_ms"], 30);
        assert_eq!(value["first_play_present_ms"], 40);
        assert_eq!(value["binary"], "/bin/regia-editor");
        assert_eq!(value["binary_hash"], "abc");
        assert_eq!(value["project"], "/proj");
        assert_eq!(value["gpu"], "adapter");
        assert_eq!(value["cold"], false);
        // Parsed maps sort their keys. The file order is the order of the names in the text.
        let mut at = 0usize;
        for name in [
            "format",
            "version",
            "process_start_unix_ms",
            "window_shown_ms",
            "level_loaded_ms",
            "play_started_ms",
            "first_play_present_ms",
            "binary",
            "binary_hash",
            "project",
            "gpu",
            "cold",
        ] {
            let found = text.find(&format!("\"{name}\"")).expect(name);
            assert!(found >= at, "{name}");
            at = found;
        }
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn a_present_before_play_is_not_in_order() {
        assert!(!stamp_at(10, 40, 30, 20).intervals_in_order());
    }

    #[test]
    fn stat_start_ticks_ignore_spaces_inside_comm() {
        let stat = "1 (a b) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 rest";
        assert_eq!(parse_stat_start_ticks(stat), Some(4242));
        assert_eq!(parse_stat_start_ticks("no paren"), None);
        assert_eq!(parse_btime("cpu 1 2 3\nbtime 1700000000\n"), Some(1_700_000_000));
        assert_eq!(
            process_start_unix_ms(1_700_000_000, 4242, 100),
            Some(1_700_000_000_000 + 42_420)
        );
        assert_eq!(process_start_unix_ms(1, 1, 0), None);
    }

    #[test]
    fn filetime_at_the_unix_epoch_is_zero() {
        assert_eq!(filetime_100ns_to_unix_ms(WINDOWS_EPOCH_DIFF_100NS), Some(0));
        assert_eq!(
            filetime_100ns_to_unix_ms(WINDOWS_EPOCH_DIFF_100NS + 10_000),
            Some(1)
        );
        assert_eq!(filetime_100ns_to_unix_ms(10), None);
    }

    #[test]
    fn play_on_start_queues_play_then_writes_an_ordered_stamp() {
        let dir = regia_test_utils::unique_temp_dir("launch-timing");
        let stamp_path = dir.join("stamp.json");
        let mut world = World::new();
        world.insert_resource(EditorProject {
            root: Some(dir.join("project")),
        });
        world.insert_resource(OpenLevel {
            id: regia_scene::level::LevelId::default(),
            path: Some(dir.join("project/assets/main.level.ron")),
        });
        install(
            &mut world,
            LaunchOptions {
                play_on_start: true,
                exit_after_play_frames: 1,
                stamp: Some(stamp_path.clone()),
                cold: false,
                project: Some(dir.join("project")),
            },
        );
        assert!(!observe_at(&mut world, true, 10));
        let queued = world.get_resource::<PieRequests>().expect("queue").queue.clone();
        assert_eq!(queued, vec![PieRequest::Play]);
        {
            let mut status = world.get_resource_or_insert_with::<PieStatus>(PieStatus::default);
            status.mode = Some(PlayMode::Playing);
            status.frames = 1;
        }
        assert!(observe_at(&mut world, true, 40));
        assert!(finished(&world));
        assert!(suppresses_saves(&world));
        let text = std::fs::read_to_string(&stamp_path).expect("stamp");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["window_shown_ms"], 10);
        assert_eq!(value["level_loaded_ms"], 10);
        assert_eq!(value["play_started_ms"], 40);
        assert_eq!(value["first_play_present_ms"], 40);
        assert!(value["binary_hash"].as_str().is_some_and(|hash| !hash.is_empty()));
        let stamp = stamp_at(10, 10, 40, 40);
        assert!(stamp.intervals_in_order());
    }

    #[test]
    fn flags_without_a_measuring_request_install_nothing() {
        assert!(options_from_flags(false, None, None, false, None).is_none());
        let options = options_from_flags(true, Some(0), Some("out.json"), true, Some("/p")).expect("options");
        assert_eq!(options.exit_after_play_frames, 1);
        assert!(options.cold);
        assert_eq!(options.stamp.as_deref(), Some(Path::new("out.json")));
    }

    #[test]
    fn three_play_frames_wait_until_the_count_is_reached() {
        let mut world = World::new();
        world.insert_resource(EditorProject {
            root: Some(PathBuf::from("/p")),
        });
        world.insert_resource(OpenLevel {
            id: regia_scene::level::LevelId::default(),
            path: Some(PathBuf::from("/p/assets/main.level.ron")),
        });
        install(
            &mut world,
            LaunchOptions {
                play_on_start: true,
                exit_after_play_frames: 3,
                stamp: None,
                cold: false,
                project: Some(PathBuf::from("/p")),
            },
        );
        observe_at(&mut world, false, 5);
        {
            let mut status = world.get_resource_or_insert_with::<PieStatus>(Default::default);
            status.mode = Some(PlayMode::Playing);
            status.frames = 1;
        }
        assert!(!observe_at(&mut world, true, 15));
        {
            let mut status = world.get_resource_mut::<PieStatus>().expect("status");
            status.frames = 3;
        }
        assert!(observe_at(&mut world, true, 35));
    }

    /// Longest mount of `path` in `/proc/self/mountinfo`, and whether that mount is tmpfs.
    /// A tmpfs file is the page itself, so `POSIX_FADV_DONTNEED` cannot make `mincore` report 0.
    #[cfg(target_os = "linux")]
    fn mount_is_tmpfs(path: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return false;
        };
        let Ok(canon) = path.canonicalize() else {
            return false;
        };
        let mut best = 0usize;
        let mut tmpfs = false;
        for line in text.lines() {
            let Some((pre, post)) = line.split_once(" - ") else {
                continue;
            };
            let Some(mount) = pre.split_whitespace().nth(4) else {
                continue;
            };
            if canon.starts_with(mount) && mount.len() >= best {
                best = mount.len();
                tmpfs = post.split_whitespace().next() == Some("tmpfs");
            }
        }
        tmpfs
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dontneed_drops_every_resident_page() {
        let temp = regia_test_utils::unique_temp_dir("launch-evict");
        // unique_temp_dir sits on the system temp filesystem. When that is tmpfs, the probe
        // file moves next to this test binary, which is on the build disk.
        let dir = if mount_is_tmpfs(&temp) {
            let _ = std::fs::remove_dir_all(&temp);
            let parent = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .unwrap_or_else(std::env::temp_dir);
            let dir = parent.join(format!("regia-launch-evict-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("dir");
            dir
        } else {
            temp
        };
        let _cleanup = CleanDir(dir.clone());
        let nested = dir.join("sub");
        std::fs::create_dir_all(&nested).expect("dir");
        let page = pages::page_size();
        let path = nested.join("blob");
        let bytes = vec![7u8; page * 4];
        std::fs::write(&path, &bytes).expect("write");
        {
            use std::io::Read;
            let mut file = std::fs::File::open(&path).expect("open");
            file.sync_all().expect("sync");
            let mut got = vec![0u8; bytes.len()];
            file.read_exact(&mut got).expect("read");
        }
        let before = resident_pages(&path).expect("resident before");
        assert!(before > 0, "reading the file should fault its pages in");
        let advised = evict_tree(&dir).expect("evict");
        assert!(advised >= 1);
        assert_eq!(resident_pages(&path).expect("resident after"), 0);
    }

    #[cfg(target_os = "linux")]
    struct CleanDir(PathBuf);

    #[cfg(target_os = "linux")]
    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
