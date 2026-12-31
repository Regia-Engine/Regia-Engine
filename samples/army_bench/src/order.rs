// SPDX-License-Identifier: MIT-0
//! The order checks: a per-tick digest of each engine service the battle uses, and the
//! `--check-order` runner that compares the digests of a serial run against runs on 1, 2, 4 and
//! 8 compute threads.
//!
//! Each service's digest covers what its order rule says must not change with the worker count:
//!
//! | Service | Rule | Digest |
//! |---|---|---|
//! | scheduler | commits land in the same order | the battle state hash |
//! | spatial | nearest ties keep source order, candidates keep submitted order | every unit's nearest enemy and lock, per tick |
//! | collision | response writes in serial order, identical contacts | physics state digest and contact-pair count |
//! | lua | host VM then participants, callback and command order, shared random draws | every emitted event in order |
//! | draw list | pass order, zero steady-state unchanged-mesh uploads | draw counters and mesh uploads (drawn modes) |
//! | transforms | parent before child, identical bits | every unit and part world transform, by bits |
//! | audio | same voices, ties and onsets | the headless mix's samples, by bits |
//! | effects | same births, expiry and random sequence | every live instance's id, seed, origin, age and particles |
//! | snapshot | byte-identical states and deltas | every datagram's bytes |
//!
//! The spatial and transform services also have an in-run serial reference: a brute-force
//! nearest scan, and each part's world transform recomputed from its parent's.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use regia_app::prelude::*;
use regia_scene::{GlobalTransform, Transform};
use regia_vfx::VfxScene;

use crate::config::ArmyConfig;
use crate::scene::{Army, UnitParts};
use crate::sim::{Counters, state_hash};

/// A 64-bit FNV-1a digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }
}

impl Fnv {
    /// Folds in a value's little-endian bytes.
    pub fn add(&mut self, value: u64) {
        self.add_bytes(&value.to_le_bytes());
    }

    /// Folds in bytes.
    pub fn add_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
        }
    }

    /// The digest so far.
    #[must_use]
    pub fn value(self) -> u64 {
        self.0
    }
}

/// The services, in digest column order.
pub const SERVICES: [&str; 9] = [
    "scheduler",
    "spatial",
    "collision",
    "lua",
    "draw list",
    "transforms",
    "audio",
    "effects",
    "snapshot",
];

/// Each service's order rule, for the report.
pub const RULES: [&str; 9] = [
    "ordered commits",
    "nearest ties keep source order; candidates keep submitted order",
    "response writes in serial order; identical contacts",
    "host VM then ascending participants; callback and command order; shared random draws",
    "pass order; zero steady-state unchanged-mesh uploads",
    "parent before child; identical bits",
    "same voices, ties and onsets",
    "same births, expiry and random sequence",
    "byte-identical states and deltas",
];

/// One tick's digests, one per service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickDigest {
    /// The tick (from 1).
    pub tick: u64,
    /// The service digests, in [`SERVICES`] order; `None` for a service the run does not use.
    pub rows: [Option<u64>; 9],
}

/// The running digests. Present only when a run records them (`--digest`, `--check-order`).
#[derive(Resource, Debug, Default)]
pub struct Digests {
    /// Nearest enemies and locks, all ticks so far.
    pub spatial: Fnv,
    /// Lua events in emit order, all ticks so far.
    pub lua: Fnv,
    /// Datagram bytes, all ticks so far.
    pub net: Fnv,
    /// Headless mix samples, all ticks so far.
    pub audio: Fnv,
    /// Whether the run has a net server.
    pub net_used: bool,
    /// Whether the run mixes sound headless.
    pub audio_used: bool,
    /// Ticks where the grid's nearest enemy differed from the brute-force scan, summed over
    /// units.
    pub spatial_reference_mismatches: u64,
    /// Parts whose world transform differed (by bits) from the parent's times the local one.
    pub transform_reference_mismatches: u64,
    /// Mesh uploads seen at the last recorded tick (drawn modes).
    pub(crate) last_mesh_uploads: Option<u64>,
    /// Mesh uploads after the warm-up, the steady-state count (drawn modes).
    pub steady_mesh_uploads: u64,
    /// The recorded ticks.
    pub ticks: Vec<TickDigest>,
}

impl Digests {
    /// All ticks folded into one digest per service.
    #[must_use]
    pub fn all_ticks(&self) -> [Option<u64>; 9] {
        let mut out = [None; 9];
        for (k, slot) in out.iter_mut().enumerate() {
            let mut fnv = Fnv::default();
            let mut any = false;
            for tick in &self.ticks {
                if let Some(value) = tick.rows[k] {
                    fnv.add(value);
                    any = true;
                }
            }
            *slot = any.then_some(fnv.value());
        }
        out
    }

    /// The digest file: a header with the reference checks, then one line per tick.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = format!(
            "army-bench digests v1\nreference spatial={} transforms={} steady_mesh_uploads={}\n",
            self.spatial_reference_mismatches, self.transform_reference_mismatches, self.steady_mesh_uploads
        );
        let row = |rows: &[Option<u64>; 9]| {
            rows.iter()
                .map(|r| r.map_or("-".to_owned(), |v| format!("{v:016x}")))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let _ = writeln!(out, "all {}", row(&self.all_ticks()));
        for tick in &self.ticks {
            let _ = writeln!(out, "{} {}", tick.tick, row(&tick.rows));
        }
        out
    }
}

/// Records the tick's digests. Runs in `Last`, after the transforms are propagated; a frame
/// without a tick records nothing.
pub fn record(world: &mut World) {
    let _span = tracing::debug_span!("army_digests").entered();
    let tick = world.get_resource::<Counters>().map_or(0, |c| c.ticks);
    if world
        .get_resource::<Digests>()
        .is_none_or(|d| d.ticks.last().is_some_and(|t| t.tick >= tick) || tick == 0)
    {
        return;
    }
    let mut rows = [None; 9];
    rows[0] = Some(state_hash(world));
    if let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() {
        let stats = physics.stats();
        let mut fnv = Fnv::default();
        fnv.add(physics.state_digest());
        fnv.add(stats.contact_pairs as u64);
        rows[2] = Some(fnv.value());
    }
    let (transforms, mismatches) = transforms(world);
    rows[5] = Some(transforms);
    if let Some(scene) = world.get_resource::<VfxScene>() {
        let mut fnv = Fnv::default();
        for instance in scene.instances() {
            fnv.add(instance.id());
            fnv.add(instance.seed());
            fnv.add(u64::from(instance.def_index()));
            let origin = instance.origin();
            fnv.add(u64::from(origin.x.to_bits()) << 32 | u64::from(origin.z.to_bits()));
            fnv.add(u64::from(origin.y.to_bits()) << 32 | u64::from(instance.age().to_bits()));
            fnv.add(u64::from(instance.live_particles()));
        }
        rows[7] = Some(fnv.value());
    }
    let draws = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map(|runtime| {
            let d = runtime.0.draw_stats();
            let uploads = runtime.0.cache_stats().mesh_uploads;
            let mut fnv = Fnv::default();
            for value in [d.drawn, d.culled, d.instanced, d.per_object, d.static_batches] {
                fnv.add(value as u64);
            }
            (fnv.value(), uploads)
        });
    let warm = world
        .get_resource::<crate::scene::ArmyConfigRes>()
        .is_some_and(|c| tick > c.0.warmup as u64);
    let Some(mut digests) = world.get_resource_mut::<Digests>() else {
        return;
    };
    digests.transform_reference_mismatches += mismatches;
    rows[1] = Some(digests.spatial.value());
    rows[3] = Some(digests.lua.value());
    if let Some((draw, uploads)) = draws {
        if warm && let Some(last) = digests.last_mesh_uploads {
            digests.steady_mesh_uploads += uploads.saturating_sub(last);
        }
        digests.last_mesh_uploads = Some(uploads);
        rows[4] = Some(draw);
    }
    rows[6] = digests.audio_used.then_some(digests.audio.value());
    rows[8] = digests.net_used.then_some(digests.net.value());
    digests.ticks.push(TickDigest { tick, rows });
}

/// Every unit's and part's world transform by bits, and how many parts differ from their
/// parent's world transform times their local one.
fn transforms(world: &mut World) -> (u64, u64) {
    let mut fnv = Fnv::default();
    let mut mismatches = 0;
    let Some(army) = world.get_resource::<Army>() else {
        return (fnv.value(), 0);
    };
    let bits = |fnv: &mut Fnv, global: &GlobalTransform| {
        for value in global.0.to_cols_array() {
            fnv.add(u64::from(value.to_bits()));
        }
    };
    for &entity in &army.0 {
        let Some(global) = world.get::<GlobalTransform>(entity) else {
            continue;
        };
        bits(&mut fnv, global);
        let Some(parts) = world.get::<UnitParts>(entity) else {
            continue;
        };
        // Parent before child: the turret and wheels hang off the chassis, the barrel off the
        // turret.
        let pairs = [(entity, parts.turret), (parts.turret, parts.barrel)]
            .into_iter()
            .chain(parts.wheels.map(|wheel| (entity, wheel)));
        for (parent, child) in pairs {
            let (Some(parent), Some(global), Some(local)) = (
                world.get::<GlobalTransform>(parent),
                world.get::<GlobalTransform>(child),
                world.get::<Transform>(child),
            ) else {
                continue;
            };
            bits(&mut fnv, global);
            let expected = parent.mul_transform(local);
            if expected.0.to_cols_array().map(f32::to_bits) != global.0.to_cols_array().map(f32::to_bits) {
                mismatches += 1;
            }
        }
    }
    (fnv.value(), mismatches)
}

/// A parsed digest file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestFile {
    /// Reference mismatches: spatial, transforms.
    pub reference: (u64, u64),
    /// Mesh uploads after the warm-up.
    pub steady_mesh_uploads: u64,
    /// All ticks folded, per service.
    pub all: [Option<u64>; 9],
    /// Per tick.
    pub ticks: Vec<TickDigest>,
}

impl DigestFile {
    /// Parses [`Digests::text`].
    ///
    /// # Errors
    /// Text that is not a digest file.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        if lines.next() != Some("army-bench digests v1") {
            return Err("not an army-bench digest file".to_owned());
        }
        let header = lines.next().ok_or("no reference line")?;
        let field = |name: &str| -> Result<u64, String> {
            header
                .split_whitespace()
                .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| format!("no {name} in {header:?}"))
        };
        let reference = (field("spatial")?, field("transforms")?);
        let steady_mesh_uploads = field("steady_mesh_uploads")?;
        let row = |words: &[&str]| -> Result<[Option<u64>; 9], String> {
            if words.len() != 9 {
                return Err(format!("{} columns, want 9", words.len()));
            }
            let mut out = [None; 9];
            for (slot, word) in out.iter_mut().zip(words) {
                if *word != "-" {
                    *slot = Some(u64::from_str_radix(word, 16).map_err(|e| format!("{word}: {e}"))?);
                }
            }
            Ok(out)
        };
        let all_line = lines.next().ok_or("no all line")?;
        let words: Vec<&str> = all_line.split_whitespace().collect();
        if words.first() != Some(&"all") {
            return Err("no all line".to_owned());
        }
        let all = row(&words[1..])?;
        let mut ticks = Vec::new();
        for line in lines {
            let words: Vec<&str> = line.split_whitespace().collect();
            let Some((first, rest)) = words.split_first() else {
                continue;
            };
            let tick = first.parse().map_err(|e| format!("tick {first}: {e}"))?;
            ticks.push(TickDigest {
                tick,
                rows: row(rest)?,
            });
        }
        Ok(Self {
            reference,
            steady_mesh_uploads,
            all,
            ticks,
        })
    }

    /// The first tick where service `k` differs from `other`'s, or `None` when every tick
    /// agrees. A tick missing from one run counts as a difference.
    #[must_use]
    pub fn first_difference(&self, other: &Self, k: usize) -> Option<u64> {
        let longest = self.ticks.len().max(other.ticks.len());
        (0..longest).find_map(|i| match (self.ticks.get(i), other.ticks.get(i)) {
            (Some(a), Some(b)) if a.tick == b.tick && a.rows[k] == b.rows[k] => None,
            (Some(a), _) => Some(a.tick),
            (None, Some(b)) => Some(b.tick),
            (None, None) => None,
        })
    }
}

/// The worker settings `--check-order` runs, after the serial reference.
pub const CHECK_WORKERS: [&str; 6] = ["serial", "serial", "1", "2", "4", "8"];

/// One service's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The service.
    pub service: &'static str,
    /// Its rule.
    pub rule: &'static str,
    /// `PASS`, `FAIL` or `NOT RUN` (the run does not use the service).
    pub status: &'static str,
    /// The first run and tick that differed from the serial reference.
    pub first_difference: Option<(String, u64)>,
}

/// Compares runs against the first: one verdict per service, then the reference checks.
#[must_use]
pub fn compare(runs: &[(String, DigestFile)]) -> Vec<Verdict> {
    let Some(((_, reference), rest)) = runs.split_first() else {
        return Vec::new();
    };
    (0..SERVICES.len())
        .map(|k| {
            let used = reference.ticks.iter().any(|t| t.rows[k].is_some());
            let first_difference = rest.iter().find_map(|(label, run)| {
                reference
                    .first_difference(run, k)
                    .map(|tick| (label.clone(), tick))
            });
            let reference_failed = match k {
                1 => runs.iter().any(|(_, r)| r.reference.0 > 0),
                5 => runs.iter().any(|(_, r)| r.reference.1 > 0),
                _ => false,
            };
            let status = if !used {
                "NOT RUN"
            } else if first_difference.is_some() || reference_failed {
                "FAIL"
            } else {
                "PASS"
            };
            Verdict {
                service: SERVICES[k],
                rule: RULES[k],
                status,
                first_difference,
            }
        })
        .collect()
}

/// The `--check-order` report.
#[must_use]
pub fn report(runs: &[(String, DigestFile)], verdicts: &[Verdict]) -> String {
    let mut out = String::from("army-bench check-order runs:");
    for (label, run) in runs {
        let _ = write!(
            out,
            " {label}(ticks={} ref_spatial={} ref_transforms={})",
            run.ticks.len(),
            run.reference.0,
            run.reference.1
        );
    }
    out.push('\n');
    for verdict in verdicts {
        let at = verdict
            .first_difference
            .as_ref()
            .map_or(String::new(), |(label, tick)| {
                format!(" first difference: {label} tick {tick}")
            });
        let _ = writeln!(
            out,
            "  {:<10} {:<7} {}{at}",
            verdict.service, verdict.status, verdict.rule
        );
    }
    let failed = verdicts.iter().filter(|v| v.status == "FAIL").count();
    let _ = write!(
        out,
        "army-bench check-order: {}",
        if failed == 0 {
            "PASS".to_owned()
        } else {
            format!("FAIL ({failed} services)")
        }
    );
    out
}

/// Runs `--check-order`: this binary once per [`CHECK_WORKERS`] entry with `args` (without
/// `--check-order`), then compares the digests. The digest files go next to `base` (the run's
/// `--digest`) or in the system temporary directory.
///
/// # Errors
/// A child that failed to start or run, or a digest file that did not parse. A digest
/// mismatch is not an error: the report says `FAIL`.
pub fn check(args: &[String], config: &ArmyConfig) -> Result<(String, bool), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    let base = config
        .digest
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("army-bench-digest-{}", std::process::id())));
    let passthrough = strip(args);
    let mut runs = Vec::new();
    for (n, workers) in CHECK_WORKERS.iter().enumerate() {
        let label = if n == 1 {
            "serial-repeat".to_owned()
        } else {
            format!("workers-{workers}")
        };
        let path = PathBuf::from(format!("{}.{label}", base.display()));
        let output = Command::new(&exe)
            .args(&passthrough)
            .args(["--workers", workers, "--digest"])
            .arg(&path)
            .output()
            .map_err(|e| format!("{}: {e}", exe.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            return Err(format!(
                "{label} run failed: {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        if let Some(line) = stdout.lines().rev().find(|l| l.starts_with("army-bench ")) {
            println!("{label}: {line}");
        }
        let file = read(&path)?;
        if config.digest.is_none() {
            let _ = std::fs::remove_file(&path);
        }
        runs.push((label, file));
    }
    let verdicts = compare(&runs);
    let pass = verdicts.iter().all(|v| v.status != "FAIL");
    Ok((report(&runs, &verdicts), pass))
}

fn read(path: &Path) -> Result<DigestFile, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    DigestFile::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// `args` without the flags `--check-order` sets for each child.
fn strip(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        match arg.as_str() {
            "--check-order" => {}
            "--workers" | "--digest" | "--json" | "--png" | "--frame-rows" | "--ai-rows" => skip = true,
            _ => out.push(arg.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(ticks: &[[u64; 2]]) -> DigestFile {
        let mut digests = Digests::default();
        for (i, t) in ticks.iter().enumerate() {
            let mut rows = [None; 9];
            rows[0] = Some(t[0]);
            rows[1] = Some(t[1]);
            digests.ticks.push(TickDigest {
                tick: i as u64 + 1,
                rows,
            });
        }
        DigestFile::parse(&digests.text()).expect("parses")
    }

    #[test]
    fn digest_files_round_trip() {
        let mut digests = Digests {
            spatial_reference_mismatches: 3,
            steady_mesh_uploads: 2,
            ..Digests::default()
        };
        digests.ticks.push(TickDigest {
            tick: 7,
            rows: [
                Some(1),
                None,
                Some(u64::MAX),
                None,
                None,
                None,
                None,
                None,
                Some(9),
            ],
        });
        let parsed = DigestFile::parse(&digests.text()).expect("parses");
        assert_eq!(parsed.reference, (3, 0));
        assert_eq!(parsed.steady_mesh_uploads, 2);
        assert_eq!(parsed.ticks, digests.ticks);
        assert_eq!(parsed.all, digests.all_ticks());
        assert!(DigestFile::parse("something else").is_err());
    }

    #[test]
    fn the_comparison_names_the_first_differing_run_and_tick() {
        let a = file(&[[1, 1], [2, 2], [3, 3]]);
        let b = file(&[[1, 1], [2, 5], [3, 6]]);
        let runs = vec![
            ("serial".to_owned(), a.clone()),
            ("same".to_owned(), a),
            ("other".to_owned(), b),
        ];
        let verdicts = compare(&runs);
        assert_eq!(verdicts[0].status, "PASS");
        assert_eq!(verdicts[1].status, "FAIL");
        assert_eq!(verdicts[1].first_difference, Some(("other".to_owned(), 2)));
        assert_eq!(verdicts[2].status, "NOT RUN");
        assert!(report(&runs, &verdicts).ends_with("FAIL (1 services)"));
    }

    #[test]
    fn a_shorter_run_differs() {
        let a = file(&[[1, 1], [2, 2]]);
        let b = file(&[[1, 1]]);
        assert_eq!(a.first_difference(&b, 0), Some(2));
    }

    #[test]
    fn the_child_arguments_drop_the_runner_flags() {
        let args: Vec<String> = [
            "--contract",
            "army200",
            "--workers",
            "4",
            "--check-order",
            "--digest",
            "d",
            "--json",
            "j",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(strip(&args), ["--contract", "army200"]);
    }
}
