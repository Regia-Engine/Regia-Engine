// SPDX-License-Identifier: MPL-2.0
//! Carve ownership of water bodies on a terrain (ADR-16677, `docs/formats/terrain-watercarves.md`).
//!
//! A water body may lower, set or raise the ground under it. The carved heights are saved with the
//! terrain, so what lay below them has to be saved too, or removing the water after a reload could
//! not give the ground back. [`WaterCarves`] is that record: the carves of one terrain in the
//! order they were applied, bottom first, each naming its water by a stable id and holding, per
//! sample it reaches, the height below it and the height it wrote.
//!
//! The editor keeps and applies the records; this module holds the data and the
//! `<map>.terrain.watercarves` file (postcard, version first). The runtime never reads it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::deform::DirtyRect;
use crate::sampler::TerrainMap;

/// Version of the `<map>.terrain.watercarves` file this build writes and reads.
pub const WATER_CARVES_FORMAT_VERSION: u32 = 1;

/// Most carves one terrain may hold.
pub const MAX_WATER_CARVES: usize = 4096;

/// Most samples along either side of one carve's rectangle.
pub const MAX_WATER_CARVE_SIDE: u32 = 1024;

/// How a carve combines its target heights with the ground below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaterCarveBlend {
    /// Lowers samples toward the target and never raises one.
    Lower,
    /// Moves samples to the target, up or down.
    Set,
    /// Raises samples toward the target and never lowers one.
    Raise,
}

impl WaterCarveBlend {
    /// The blended height of one sample: `below` moved toward `target` by `weight` (0..=1).
    #[must_use]
    pub fn apply(self, below: f32, target: f32, weight: f32) -> f32 {
        match self {
            Self::Lower => below - weight * (below - target).max(0.0),
            Self::Set => below + weight * (target - below),
            Self::Raise => below + weight * (target - below).max(0.0),
        }
    }
}

/// One sample a carve reaches.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterCarveSample {
    /// Row-major sample index in the terrain.
    pub index: u32,
    /// The height below the carve, meters.
    pub base: f32,
    /// The height the carve wrote, meters.
    pub written: f32,
    /// The height the carve moves toward, meters.
    pub target: f32,
    /// How far it moves there, above 0 and at most 1.
    pub weight: f32,
}

impl WaterCarveSample {
    /// The carve moved this sample.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.base.to_bits() != self.written.to_bits()
    }
}

/// The carve of one water body.
#[derive(Clone, Debug, PartialEq)]
pub struct WaterCarve {
    /// The water's stable scene id; never 0.
    pub owner: u128,
    /// Digest of the shape and placement the carve was made from.
    pub source: [u8; 32],
    /// How the carve combines with the ground below.
    pub blend: WaterCarveBlend,
    /// The sample rectangle the shape covers.
    pub rect: DirtyRect,
    /// Every sample the carve reaches, by ascending index, all inside `rect`.
    pub samples: Vec<WaterCarveSample>,
}

impl WaterCarve {
    /// The sample at row-major `index`, when the carve reaches it.
    #[must_use]
    pub fn sample(&self, index: u32) -> Option<&WaterCarveSample> {
        self.position(index).map(|at| &self.samples[at])
    }

    /// Where sample `index` sits in [`Self::samples`].
    #[must_use]
    pub fn position(&self, index: u32) -> Option<usize> {
        self.samples.binary_search_by_key(&index, |s| s.index).ok()
    }

    /// How many samples the carve moved.
    #[must_use]
    pub fn changed(&self) -> usize {
        self.samples.iter().filter(|s| s.changed()).count()
    }
}

/// Why a carve file was refused. [`Self::code`] is the agent error code.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WaterCarveError {
    /// The file cannot be read or decoded, or holds values out of range.
    #[error("water carves file: {0}")]
    File(String),
    /// The file is of a version this build does not read.
    #[error("water carves file version {0} (this build reads {WATER_CARVES_FORMAT_VERSION})")]
    Version(u32),
}

impl WaterCarveError {
    /// The lowercase agent error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::File(_) => "water_carve_file_invalid",
            Self::Version(_) => "water_carve_file_version",
        }
    }
}

/// Every water carve on one terrain.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WaterCarves {
    /// The carves in the order they were applied, bottom first.
    pub carves: Vec<Arc<WaterCarve>>,
}

/// A run of samples with consecutive indices.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct WaterCarveRun {
    /// The first row-major sample index.
    start: u32,
    /// How many samples follow each other from there.
    len: u32,
}

/// One carve in the file. The four height lists run over the samples of `runs` in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct WaterCarveRecord {
    owner: u128,
    source: [u8; 32],
    blend: WaterCarveBlend,
    /// `[col_start, row_start, col_end, row_end]`, ends exclusive.
    rect: [u32; 4],
    runs: Vec<WaterCarveRun>,
    base: Vec<f32>,
    written: Vec<f32>,
    target: Vec<f32>,
    weight: Vec<f32>,
}

/// The `<map>.terrain.watercarves` file, version 1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct WaterCarvesFile {
    /// [`WATER_CARVES_FORMAT_VERSION`]; first, so a reader refuses a newer file before the body.
    version: u32,
    /// Terrain columns.
    width: u32,
    /// Terrain rows.
    height: u32,
    /// The carves, bottom first.
    carves: Vec<WaterCarveRecord>,
}

fn bad(why: impl Into<String>) -> WaterCarveError {
    WaterCarveError::File(why.into())
}

impl WaterCarves {
    /// The file bytes for these carves on `map`.
    ///
    /// # Errors
    ///
    /// The carves do not fit `map` or break a rule [`Self::from_bytes`] checks: a file that could
    /// not be read back is never written.
    pub fn to_bytes(&self, map: &TerrainMap) -> Result<Vec<u8>, WaterCarveError> {
        self.check(map.width(), map.height())?;
        let carves = self.carves.iter().map(|carve| {
            let mut runs: Vec<WaterCarveRun> = Vec::new();
            for sample in &carve.samples {
                match runs.last_mut() {
                    Some(run) if run.start + run.len == sample.index => run.len += 1,
                    _ => runs.push(WaterCarveRun {
                        start: sample.index,
                        len: 1,
                    }),
                }
            }
            let list = |value: fn(&WaterCarveSample) -> f32| carve.samples.iter().map(value).collect();
            WaterCarveRecord {
                owner: carve.owner,
                source: carve.source,
                blend: carve.blend,
                rect: [
                    carve.rect.col_start,
                    carve.rect.row_start,
                    carve.rect.col_end,
                    carve.rect.row_end,
                ],
                runs,
                base: list(|s| s.base),
                written: list(|s| s.written),
                target: list(|s| s.target),
                weight: list(|s| s.weight),
            }
        });
        let file = WaterCarvesFile {
            version: WATER_CARVES_FORMAT_VERSION,
            width: map.width(),
            height: map.height(),
            carves: carves.collect(),
        };
        postcard::to_allocvec(&file).map_err(|e| bad(e.to_string()))
    }

    /// Reads file bytes against the terrain `map` they were saved with.
    ///
    /// # Errors
    ///
    /// [`WaterCarveError::Version`] for another version, [`WaterCarveError::File`] when the bytes
    /// do not decode, name another grid, or hold a carve that is out of range.
    pub fn from_bytes(bytes: &[u8], map: &TerrainMap) -> Result<Self, WaterCarveError> {
        let word = |bytes| postcard::take_from_bytes::<u32>(bytes).map_err(|e| bad(e.to_string()));
        let (version, rest) = word(bytes)?;
        if version != WATER_CARVES_FORMAT_VERSION {
            return Err(WaterCarveError::Version(version));
        }
        // The grid comes before any list, so a file of another terrain is refused cheaply.
        let (width, rest) = word(rest)?;
        let (height, _) = word(rest)?;
        if [width, height] != [map.width(), map.height()] {
            return Err(bad(format!(
                "the carves are for {width} x {height} samples and the terrain has {} x {}",
                map.width(),
                map.height()
            )));
        }
        let (file, rest) =
            postcard::take_from_bytes::<WaterCarvesFile>(bytes).map_err(|e| bad(e.to_string()))?;
        if !rest.is_empty() {
            return Err(bad(format!("{} bytes follow the carves", rest.len())));
        }
        let mut out = Self::default();
        for record in file.carves {
            out.carves.push(Arc::new(record.into_carve()?));
        }
        out.check(width, height)?;
        Ok(out)
    }

    fn check(&self, width: u32, height: u32) -> Result<(), WaterCarveError> {
        if self.carves.len() > MAX_WATER_CARVES {
            return Err(bad(format!(
                "{} carves, more than {MAX_WATER_CARVES}",
                self.carves.len()
            )));
        }
        let mut owners = BTreeSet::new();
        for carve in &self.carves {
            if carve.owner == 0 || !owners.insert(carve.owner) {
                return Err(bad(format!(
                    "carve owner {:032x} is empty or repeated",
                    carve.owner
                )));
            }
            let rect = carve.rect;
            if rect.is_empty()
                || rect.col_end > width
                || rect.row_end > height
                || rect.col_end - rect.col_start > MAX_WATER_CARVE_SIDE
                || rect.row_end - rect.row_start > MAX_WATER_CARVE_SIDE
            {
                return Err(bad(format!("carve rectangle {rect:?} is out of range")));
            }
            let mut last = None;
            for sample in &carve.samples {
                let (col, row) = (sample.index % width, sample.index / width);
                if last.is_some_and(|last| sample.index <= last)
                    || !(rect.col_start..rect.col_end).contains(&col)
                    || !(rect.row_start..rect.row_end).contains(&row)
                {
                    return Err(bad(format!("sample {} is out of place", sample.index)));
                }
                last = Some(sample.index);
                let finite = [sample.base, sample.written, sample.target]
                    .iter()
                    .all(|v| v.is_finite());
                if !finite || !(sample.weight > 0.0 && sample.weight <= 1.0) {
                    return Err(bad(format!("sample {} holds a value out of range", sample.index)));
                }
            }
        }
        Ok(())
    }
}

impl WaterCarveRecord {
    fn into_carve(self) -> Result<WaterCarve, WaterCarveError> {
        let count = self.base.len();
        // Run lengths are compared with the stored heights before a run is walked, so a few bytes
        // cannot name millions of samples.
        let named: u64 = self.runs.iter().map(|run| u64::from(run.len)).sum();
        if named != count as u64
            || [self.written.len(), self.target.len(), self.weight.len()] != [count; 3]
            || self
                .runs
                .iter()
                .any(|run| run.len == 0 || run.start.checked_add(run.len).is_none())
        {
            return Err(bad("the sample runs and heights of a carve do not match"));
        }
        let indices = self.runs.iter().flat_map(|run| run.start..run.start + run.len);
        let samples = indices
            .enumerate()
            .map(|(at, index)| WaterCarveSample {
                index,
                base: self.base[at],
                written: self.written[at],
                target: self.target[at],
                weight: self.weight[at],
            })
            .collect();
        let [col_start, row_start, col_end, row_end] = self.rect;
        Ok(WaterCarve {
            owner: self.owner,
            source: self.source,
            blend: self.blend,
            rect: DirtyRect {
                col_start,
                col_end,
                row_start,
                row_end,
            },
            samples,
        })
    }
}

/// `<map>.terrain.watercarves` beside `map`, named by the same rule as its holes file.
#[must_use]
pub fn water_carves_path(map: &Path) -> PathBuf {
    let holes = crate::holes_ron_path(map);
    let name = holes
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = name.strip_suffix(".holes.ron").unwrap_or(&name);
    holes.with_file_name(format!("{stem}.terrain.watercarves"))
}

/// Reads the carve file at `path` against `map`; `Ok(None)` when there is none.
///
/// # Errors
///
/// The file cannot be read, or [`WaterCarves::from_bytes`] refuses it.
pub fn load_water_carves(path: &Path, map: &TerrainMap) -> Result<Option<WaterCarves>, WaterCarveError> {
    match std::fs::read(path) {
        Ok(bytes) => WaterCarves::from_bytes(&bytes, map).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(bad(err.to_string())),
    }
}

/// Field-name fingerprint of the on-disk structs (`cargo xtask check-formats`).
#[must_use]
pub fn water_carves_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<WaterCarvesFile>(),
        regia_core::schema::serde_field_names::<WaterCarveRecord>(),
        regia_core::schema::serde_field_names::<WaterCarveRun>(),
    ])
}

/// Older versions the reader still accepts: none, version 1 is the first.
#[must_use]
pub fn water_carves_migration_sources() -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(n: u32) -> TerrainMap {
        TerrainMap::from_heights(n, n, vec![1.0; (n * n) as usize], n as f32, 10.0, 0.0).expect("map")
    }

    fn carve(owner: u128, indices: &[u32]) -> WaterCarve {
        WaterCarve {
            owner,
            source: [owner as u8; 32],
            blend: WaterCarveBlend::Lower,
            rect: DirtyRect {
                col_start: 1,
                col_end: 6,
                row_start: 1,
                row_end: 5,
            },
            samples: indices
                .iter()
                .map(|index| WaterCarveSample {
                    index: *index,
                    base: 1.0,
                    written: 0.5,
                    target: 0.0,
                    weight: 0.5,
                })
                .collect(),
        }
    }

    fn stack(carves: Vec<WaterCarve>) -> WaterCarves {
        WaterCarves {
            carves: carves.into_iter().map(Arc::new).collect(),
        }
    }

    /// The bytes of a file the writer itself would refuse.
    fn raw(edit: impl FnOnce(&mut WaterCarvesFile)) -> Vec<u8> {
        let bytes = stack(vec![carve(7, &[9, 10, 11, 17])])
            .to_bytes(&map(8))
            .expect("bytes");
        let mut file: WaterCarvesFile = postcard::from_bytes(&bytes).expect("decodes");
        edit(&mut file);
        postcard::to_allocvec(&file).expect("encodes")
    }

    #[test]
    fn kib_editor_terrain_authoring_carves_round_trip_in_order() {
        let map = map(8);
        let carves = stack(vec![carve(9, &[9, 10, 12, 20]), carve(2, &[]), carve(5, &[10])]);
        let bytes = carves.to_bytes(&map).expect("bytes");
        assert_eq!(WaterCarves::from_bytes(&bytes, &map), Ok(carves));
        let empty = WaterCarves::default();
        let bytes = empty.to_bytes(&map).expect("bytes");
        assert_eq!(WaterCarves::from_bytes(&bytes, &map), Ok(empty));
    }

    #[test]
    fn kib_editor_terrain_authoring_bad_carve_files_are_refused() {
        let map = map(8);
        type Edit = fn(&mut WaterCarvesFile);
        let cases: [(&str, Edit); 14] = [
            ("another grid", |f| f.width = 9),
            ("no owner", |f| f.carves[0].owner = 0),
            ("owner twice", |f| f.carves.push(f.carves[0].clone())),
            ("rectangle past the map", |f| f.carves[0].rect[2] = 9),
            ("empty rectangle", |f| f.carves[0].rect[2] = 1),
            ("sample outside the rectangle", |f| f.carves[0].runs[0].start = 7),
            ("runs that overlap", |f| f.carves[0].runs[1].start = 11),
            ("a run longer than its heights", |f| {
                f.carves[0].runs[0].len = u32::MAX
            }),
            ("an empty run", |f| {
                f.carves[0].runs.push(WaterCarveRun { start: 20, len: 0 })
            }),
            ("a missing height", |f| {
                f.carves[0].written.pop();
            }),
            ("a height that is not a number", |f| {
                f.carves[0].base[0] = f32::NAN
            }),
            ("an endless target", |f| f.carves[0].target[0] = f32::INFINITY),
            ("no weight", |f| f.carves[0].weight[0] = 0.0),
            ("too much weight", |f| f.carves[0].weight[0] = 1.5),
        ];
        assert!(WaterCarves::from_bytes(&raw(|_| ()), &map).is_ok(), "the control");
        for (what, edit) in cases {
            let err = WaterCarves::from_bytes(&raw(edit), &map).expect_err(what);
            assert_eq!(err.code(), "water_carve_file_invalid", "{what}: {err}");
        }
        let mut long = raw(|_| ());
        long.push(0);
        let err = WaterCarves::from_bytes(&long, &map).expect_err("trailing bytes");
        assert_eq!(err.code(), "water_carve_file_invalid");
        let err = WaterCarves::from_bytes(&raw(|f| f.version = 2), &map).expect_err("newer");
        assert_eq!(err, WaterCarveError::Version(2));
        for cut in 0..long.len() - 1 {
            assert!(
                WaterCarves::from_bytes(&long[..cut], &map).is_err(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn kib_editor_terrain_authoring_the_writer_refuses_what_the_reader_would() {
        let map = map(8);
        let twice = stack(vec![carve(3, &[9]), carve(3, &[10])]);
        assert!(twice.to_bytes(&map).is_err());
        assert!(stack(vec![carve(3, &[10, 9])]).to_bytes(&map).is_err());
    }

    #[test]
    fn kib_editor_terrain_authoring_the_carve_file_sits_beside_the_map() {
        assert_eq!(
            water_carves_path(Path::new("maps/arena.level.ron")),
            Path::new("maps/arena.terrain.watercarves")
        );
        let missing = load_water_carves(Path::new("no/such/file.terrain.watercarves"), &map(8));
        assert_eq!(missing, Ok(None));
    }
}
