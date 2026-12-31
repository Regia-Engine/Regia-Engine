// SPDX-License-Identifier: MPL-2.0
//! `geometry.body_probe`: a standing capsule's band and support over a cooked world geometry file
//! (ADR-8323; book/agents/world-geometry-queries.md, section "Character mover").
//!
//! The call names a cooked `<map>.meshlayers` on the host and answers
//! `regia_world_geom::mover::body_probe` for one body. The last file loaded stays in the
//! [`BodyProbeCache`] resource. A series of probes over unchanged bytes decodes the file once
//! (ADR-10491). The cache names those bytes by a BLAKE3 of the file, not by its length and
//! modification time: a rewrite that keeps both (one timestamp tick) is a different file and
//! is decoded again. Once a read is more than two seconds after the file's modification
//! time, a later probe with the same file identity skips the read. The
//! `terrain.*` methods cover the running map's geometry.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use regia_app::prelude::*;
use regia_core::file_stamp::FileIdentity;
use regia_world_geom::mover::{CapsuleParams, body_probe};
use regia_world_geom::{SurfaceHit, SurfaceKind, WorldGeom};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Longest `cooked` path, bytes.
const MAX_PATH_BYTES: usize = 4096;

fn bad(code: &str, message: String, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn kind_name(kind: SurfaceKind) -> &'static str {
    match kind {
        SurfaceKind::Ground => "ground",
        SurfaceKind::Floor => "floor",
        SurfaceKind::Roof => "roof",
        SurfaceKind::Wall => "wall",
        SurfaceKind::Blocker => "blocker",
        SurfaceKind::Voxel => "voxel",
    }
}

fn hit_json(hit: &SurfaceHit) -> Value {
    json!({
        "y": hit.y,
        "kind": kind_name(hit.kind),
        "layer": hit.tri.map(|t| t.layer),
        "triangle": hit.tri.map(|t| t.triangle),
    })
}

fn number(params: &Value, key: &str) -> Result<f32, RpcError> {
    params
        .get(key)
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| {
            bad(
                "body_probe_bad_params",
                format!("`{key}` must be a finite number"),
                "pass radius, height, step_up and step_down in metres",
            )
        })
}

/// A file modified this close to the read that hashed it is read again. An edit in the same
/// timestamp tick (2 s on FAT, 1 s on some network file systems) keeps the length and the
/// modification time, so those two fields cannot name the bytes. The same margin is the one
/// git's racy-git note describes (`Documentation/technical/racy-git.txt`).
const RACY_MARGIN: Duration = Duration::from_secs(2);

/// One decoded cooked file, plus the stat and the BLAKE3 of the bytes that were decoded.
struct CachedFile {
    path: PathBuf,
    /// Length, modification time and, on Unix, the inode and change time.
    identity: FileIdentity,
    mtime: Option<SystemTime>,
    /// When those bytes were read. The stat is trusted only once this is more than
    /// `RACY_MARGIN` after `mtime`.
    read_at: SystemTime,
    hash: [u8; 32],
    geom: Arc<WorldGeom>,
}

/// The cooked geometry `geometry.body_probe` loaded last (KI-WD-024, ADR-10491).
#[derive(Resource, Default)]
pub(crate) struct BodyProbeCache {
    file: Option<CachedFile>,
    loads: u64,
}

impl BodyProbeCache {
    /// How many times a cooked file was decoded (a cache miss). A probe that hashes the same
    /// bytes again is not a miss.
    #[cfg(test)]
    #[must_use]
    fn loads(&self) -> u64 {
        self.loads
    }
}

fn unreadable(path: &str, e: &std::io::Error) -> RpcError {
    bad(
        "body_probe_unreadable",
        format!("cannot read `{path}`: {e}"),
        "pass the path of a cooked .meshlayers file",
    )
}

/// Whether `hit` is the file at `path` and its identity still describes the bytes that were hashed. A stat from inside the timestamp tick is not trusted: a second write
/// in that tick would keep both times.
fn stamp_trusted(hit: &CachedFile, path: &Path, identity: FileIdentity) -> bool {
    if hit.path != path || hit.identity != identity {
        return false;
    }
    let Some(mtime) = hit.mtime else {
        return false;
    };
    let Some(settled_at) = mtime.checked_add(RACY_MARGIN) else {
        return false;
    };
    hit.read_at > settled_at
}

/// The geometry of `path`: the cached map when the bytes are unchanged, otherwise a fresh load
/// that replaces the cache. A file that does not load leaves the cache as it was.
fn cached_geom(world: &mut World, path: &str) -> Result<Arc<WorldGeom>, RpcError> {
    let file = crate::req_path::allowed_path(world, "cooked", path)?;
    let meta = std::fs::metadata(&file).map_err(|e| unreadable(path, &e))?;
    let identity = FileIdentity::of_metadata(&meta);
    let len = meta.len();
    let mtime = meta.modified().ok();
    let mut cache = world.get_resource_or_insert_with(BodyProbeCache::default);
    if let Some(hit) = cache.file.as_ref()
        && stamp_trusted(hit, &file, identity)
    {
        return Ok(Arc::clone(&hit.geom));
    }
    // Taken before the read: an edit during the read lands at or after this time, so the next
    // stat disagrees with a stamp of the bytes read here.
    let read_at = SystemTime::now();
    let bytes = crate::req_path::read_file_capped(&file, crate::req_path::MAX_READ_BYTES)
        .map_err(|e| unreadable(path, &e))?;
    let hash = *blake3::hash(&bytes).as_bytes();
    let same_bytes = cache
        .file
        .as_ref()
        .and_then(|hit| (hit.path == file && hit.hash == hash).then(|| Arc::clone(&hit.geom)));
    if let Some(geom) = same_bytes {
        if bytes.len() as u64 == len {
            cache.file = Some(CachedFile {
                path: file.clone(),
                identity,
                mtime,
                read_at,
                hash,
                geom: Arc::clone(&geom),
            });
        }
        return Ok(geom);
    }
    cache.loads += 1;
    tracing::debug!(target: "regia_agent", path, loads = cache.loads, "geometry.body_probe loads a cooked file");
    let geom = WorldGeom::from_cooked(&bytes).map_err(|e| {
        bad(
            "body_probe_corrupt",
            format!("`{path}` is not a loadable cooked .meshlayers file: {e}"),
            "re-cook the map with this engine version",
        )
    })?;
    let geom = Arc::new(geom);
    cache.file = Some(CachedFile {
        path: file.clone(),
        identity,
        mtime: if bytes.len() as u64 == len { mtime } else { None },
        read_at,
        hash,
        geom: Arc::clone(&geom),
    });
    Ok(geom)
}

/// The `geometry.body_probe` handler.
#[doc(hidden)]
pub fn body_probe_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params.get("cooked").and_then(Value::as_str).ok_or_else(|| {
        bad(
            "body_probe_bad_params",
            "`cooked` must be the path of a cooked .meshlayers file".into(),
            "cook the map with `regia terrain passages import` and pass the output path",
        )
    })?;
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err(bad(
            "body_probe_bad_params",
            format!("`cooked` must be 1 to {MAX_PATH_BYTES} bytes"),
            "pass the path of a cooked .meshlayers file",
        ));
    }
    // Every element must be a number: a skipped non-number could leave three and be accepted.
    let feet: Vec<f32> = match params.get("feet") {
        Some(Value::Array(values)) => values
            .iter()
            .map(|v| v.as_f64().map_or(f32::NAN, |v| v as f32))
            .collect(),
        _ => Vec::new(),
    };
    let feet: [f32; 3] = match feet.as_slice() {
        [x, y, z] if [*x, *y, *z].iter().all(|v| v.is_finite()) => [*x, *y, *z],
        _ => {
            return Err(bad(
                "body_probe_bad_point",
                "`feet` must be three finite numbers [x, y, z]".into(),
                "pass the body's feet position in world metres",
            ));
        }
    };
    let capsule = CapsuleParams {
        radius_m: number(params, "radius")?,
        height_m: number(params, "height")?,
        step_up_m: number(params, "step_up")?,
        step_down_m: number(params, "step_down")?,
        substep_m: 0.2,
    };
    if capsule.radius_m <= 0.0
        || capsule.height_m <= 0.0
        || capsule.step_up_m < 0.0
        || capsule.step_down_m < 0.0
    {
        return Err(bad(
            "body_probe_bad_params",
            "radius and height must be above 0, step_up and step_down at least 0".into(),
            "pass the body's capsule sizes in metres",
        ));
    }
    let geom = cached_geom(world, path)?;
    let state = geom.new_state();
    let probe = body_probe(&geom, &state, &capsule, feet);
    Ok(json!({
        "support": {
            "floor": hit_json(&probe.support.floor),
            "ceiling": probe.support.ceiling.as_ref().map(hit_json),
        },
        "band": { "lo": probe.band.lo, "hi": probe.band.hi },
        "covered": probe.covered,
        "fits": probe.fits,
        "query_bits_version": regia_world_geom::QUERY_BITS_VERSION,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_testing as testing;
    use regia_world_geom::cook::{CookInputs, GroundInput, cook};

    fn code(e: &RpcError) -> Option<&str> {
        e.data.as_ref().and_then(|d| d["code"].as_str())
    }

    #[test]
    fn bad_params_have_stable_codes() {
        let e = body_probe_method(&mut World::new(), &json!({})).expect_err("no path");
        assert_eq!(code(&e), Some("body_probe_bad_params"));
        let e = body_probe_method(
            &mut World::new(),
            &json!({ "cooked": "x", "feet": [0.0, "a", 1.0] }),
        )
        .expect_err("bad feet");
        assert_eq!(code(&e), Some("body_probe_bad_point"));
        // A non-number among four elements is refused, not skipped down to three.
        let e = body_probe_method(
            &mut World::new(),
            &json!({ "cooked": "x", "feet": [0.0, "a", 1.0, 2.0] }),
        )
        .expect_err("bad feet");
        assert_eq!(code(&e), Some("body_probe_bad_point"));
        let e = body_probe_method(&mut World::new(), &json!({ "cooked": "x", "feet": "0 0 0" }))
            .expect_err("bad feet");
        assert_eq!(code(&e), Some("body_probe_bad_point"));
        let e = body_probe_method(&mut World::new(), &json!({
            "cooked": "x", "feet": [0, 0, 0], "radius": -1, "height": 1.8, "step_up": 0.5, "step_down": 0.5
        }))
        .expect_err("bad radius");
        assert_eq!(code(&e), Some("body_probe_bad_params"));
        let e = body_probe_method(
            &mut World::new(),
            &json!({
                "cooked": std::env::temp_dir().join("regia-none/none.meshlayers"), "feet": [0, 0, 0],
                "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
            }),
        )
        .expect_err("missing file");
        assert_eq!(code(&e), Some("body_probe_unreadable"));
    }

    /// End to end through the dispatcher's handler: a flat ground cooked to a temp file answers the
    /// ground under the feet, open sky, and a fitting body; a garbage file is `body_probe_corrupt`.
    #[test]
    fn a_cooked_file_answers_the_probe() {
        let ground = GroundInput {
            lattice_n: 65,
            width_m: 1280.0,
            offset_m: 0.0,
            step_m: 0.03125,
            counts: vec![0; 65 * 65],
        };
        let out = cook(&CookInputs {
            document: b"(version:1, layers:[])",
            ground: &ground,
            terrain: None,
            read_file: &|_| Err("no source".into()),
        })
        .expect("cook");
        let dir = regia_test_utils::unique_temp_dir("geometry_probe");
        let path = dir.join("flat.meshlayers");
        std::fs::write(&path, out.file.encode().expect("encode")).expect("write");
        let reply = body_probe_method(
            &mut World::new(),
            &json!({
                "cooked": path.to_string_lossy(), "feet": [1.0, 0.0, 2.0],
                "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
            }),
        )
        .expect("probe");
        assert_eq!(reply["support"]["floor"]["kind"], "ground");
        assert_eq!(reply["support"]["floor"]["y"], 0.0);
        assert!(reply["support"]["ceiling"].is_null());
        assert_eq!(reply["fits"], true);
        assert_eq!(reply["covered"], false);
        assert_eq!(reply["band"]["hi"].as_f64(), Some(f64::from(1.85f32)));
        assert_eq!(reply["query_bits_version"], regia_world_geom::QUERY_BITS_VERSION);
        // The same call through the dispatcher (the method table, not the handler).
        let mut world = regia_app::prelude::World::new();
        let params = json!({
            "cooked": path.to_string_lossy(), "feet": [1.0, 0.0, 2.0],
            "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
        });
        match crate::call_local(&mut world, "geometry.body_probe", params, None) {
            crate::LocalReply::Done(Ok(dispatched)) => assert_eq!(dispatched, reply),
            crate::LocalReply::Done(Err(e)) => panic!("dispatch failed: {e:?}"),
            crate::LocalReply::Pending(_) => panic!("body_probe is not deferred"),
        }
        let junk = dir.join("junk.meshlayers");
        std::fs::write(&junk, b"not a cooked file").expect("write");
        let e = body_probe_method(
            &mut World::new(),
            &json!({
                "cooked": junk.to_string_lossy(), "feet": [0, 0, 0],
                "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
            }),
        )
        .expect_err("junk");
        assert_eq!(code(&e), Some("body_probe_corrupt"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// KI-WD-024 (ADR-10491): a series of probes over one cooked file loads it once (`loads` 1
    /// after three calls); a rewritten file loads again and answers from its new geometry.
    #[test]
    fn repeated_probes_load_the_cooked_file_once() {
        let flat = |count: u16| {
            let ground = GroundInput {
                lattice_n: 65,
                width_m: 1280.0,
                offset_m: 0.0,
                step_m: 0.03125,
                counts: vec![count; 65 * 65],
            };
            cook(&CookInputs {
                document: b"(version:1, layers:[])",
                ground: &ground,
                terrain: None,
                read_file: &|_| Err("no source".into()),
            })
            .expect("cook")
            .file
            .encode()
            .expect("encode")
        };
        let dir = regia_test_utils::unique_temp_dir("geometry_probe_cache");
        let path = dir.join("flat.meshlayers");
        std::fs::write(&path, flat(0)).expect("write");
        let params = json!({
            "cooked": path.to_string_lossy(), "feet": [1.0, 0.0, 2.0],
            "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
        });
        let mut world = World::new();
        let first = body_probe_method(&mut world, &params).expect("probe");
        for _ in 0..2 {
            assert_eq!(body_probe_method(&mut world, &params).expect("probe"), first);
        }
        assert_eq!(
            world.resource::<BodyProbeCache>().loads(),
            1,
            "one load for three probes"
        );
        // A rewritten file (another ground height, so another length or time) loads again.
        let raised = flat(32);
        std::fs::write(&path, &raised).expect("rewrite");
        let after = body_probe_method(&mut world, &params).expect("probe");
        let fresh = body_probe_method(&mut World::new(), &params).expect("probe");
        assert_eq!(after, fresh, "the cache answers what a fresh load answers");
        assert_ne!(after["support"]["floor"]["y"], first["support"]["floor"]["y"]);
        assert_eq!(world.resource::<BodyProbeCache>().loads(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A rewrite that keeps the file's length and modification time (one timestamp tick, or a
    /// restored time) must answer the new geometry. The length-and-time key cannot see it.
    #[test]
    fn a_same_length_rewrite_at_once_answers_the_new_geometry() {
        let flat = |count: u16| {
            let ground = GroundInput {
                lattice_n: 65,
                width_m: 1280.0,
                offset_m: 0.0,
                step_m: 0.03125,
                counts: vec![count; 65 * 65],
            };
            cook(&CookInputs {
                document: b"(version:1, layers:[])",
                ground: &ground,
                terrain: None,
                read_file: &|_| Err("no source".into()),
            })
            .expect("cook")
            .file
            .encode()
            .expect("encode")
        };
        let low = flat(0);
        let high = flat(32);
        assert_eq!(
            low.len(),
            high.len(),
            "the two cooks differ in height counts, which are fixed-width, so the files are the same length"
        );
        assert_ne!(low, high, "the cooks are different bytes");
        let dir = regia_test_utils::unique_temp_dir("geometry_probe_same_len");
        let path = dir.join("flat.meshlayers");
        std::fs::write(&path, &low).expect("write");
        let stamped = std::fs::metadata(&path).expect("stat");
        let len = stamped.len();
        let mtime = stamped.modified().expect("modification time");
        let params = json!({
            "cooked": path.to_string_lossy(), "feet": [1.0, 0.0, 2.0],
            "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
        });
        let mut world = World::new();
        let first = body_probe_method(&mut world, &params).expect("probe");
        assert_eq!(world.resource::<BodyProbeCache>().loads(), 1);
        std::fs::write(&path, &high).expect("rewrite");
        {
            let file = std::fs::OpenOptions::new().write(true).open(&path).expect("open");
            file.set_modified(mtime).expect("restore modification time");
        }
        let again = std::fs::metadata(&path).expect("stat after rewrite");
        assert_eq!(again.len(), len, "the rewrite kept the length");
        assert_eq!(
            again.modified().expect("modification time"),
            mtime,
            "the rewrite kept the modification time"
        );
        assert_eq!(
            std::fs::read(&path).expect("read"),
            high,
            "the new bytes are on disk"
        );
        let after = body_probe_method(&mut world, &params).expect("probe");
        let fresh = body_probe_method(&mut World::new(), &params).expect("probe");
        assert_eq!(after, fresh, "the cache answers what a fresh load answers");
        assert_ne!(
            after["support"]["floor"]["y"], first["support"]["floor"]["y"],
            "len {len} mtime {mtime:?}: a same-length rewrite that kept the modification time still answered the previous floor"
        );
        assert_eq!(world.resource::<BodyProbeCache>().loads(), 2);
        assert_eq!(body_probe_method(&mut world, &params).expect("probe"), after);
        assert_eq!(
            world.resource::<BodyProbeCache>().loads(),
            2,
            "the rewritten file is decoded once"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cooked_path_outside_the_project_is_refused() {
        let root = regia_test_utils::unique_temp_dir("body-probe-outside");
        let error = body_probe_method(
            &mut testing::project_world(&root),
            &json!({
                "cooked": testing::outside_file(), "feet": [0, 0, 0],
                "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
            }),
        )
        .expect_err("outside");
        assert_eq!(testing::reason(&error), "path_outside_project", "{error:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_cooked_path_that_is_a_fifo_is_unreadable() {
        let root = regia_test_utils::unique_temp_dir("body-probe-fifo");
        testing::fifo(&root.join("a.meshlayers"));
        let project = root.clone();
        let error = testing::answers(move || {
            body_probe_method(
                &mut testing::project_world(&project),
                &json!({
                    "cooked": project.join("a.meshlayers"), "feet": [0, 0, 0],
                    "radius": 0.35, "height": 1.85, "step_up": 0.55, "step_down": 0.55
                }),
            )
            .err()
        })
        .expect("refused");
        assert_eq!(code(&error), Some("body_probe_unreadable"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
