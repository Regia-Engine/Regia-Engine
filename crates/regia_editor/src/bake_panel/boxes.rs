// SPDX-License-Identifier: MPL-2.0
//! The Bake panel's list of boxes, and the description file that keeps it.
//!
//! Each box is one detail brick of the bake. The list belongs to the open level: it is read from the
//! level's description (`<project>/bake/<level>.editor.bake.ron`, the file `regia bake-gi` reads)
//! when the level opens, and written there by **Save boxes**, **Dry run** and **Bake**. Boxes that
//! were changed and not saved stay in memory while another level is open. A description the panel
//! cannot read, or whose boxes it would refuse, is reported and never replaced.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use regia_core::math::Mat4;
use regia_ecs::prelude::World;
use regia_scene::level::LevelId;

use crate::mesh_source::ResolvedMesh;

use super::{BakeError, BakePanelState, BakeVolume, FIT_MARGIN, MAX_BAKE_PROBES, bake_paths, baked_meshes};

/// Where the list of boxes is kept, and what is known about that file.
#[derive(Debug, Default)]
pub struct BoxFile {
    /// The description the list belongs to; `None` before a project is open.
    desc: Option<PathBuf>,
    /// The level the list belongs to, when it has an id.
    level: Option<LevelId>,
    /// The file's modification time and length when it was last read.
    stamp: Option<(SystemTime, u64)>,
    /// The boxes the file holds.
    saved: Option<Vec<BakeVolume>>,
    /// Why the file's boxes cannot be used.
    error: Option<String>,
    /// Unsaved lists of the other levels of this session, with the selected box.
    parked: BTreeMap<PathBuf, (Vec<BakeVolume>, usize)>,
}

impl BoxFile {
    /// Why the level's description cannot be used, or `None`.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Reads the file again.
    pub(super) fn read(&mut self) {
        self.stamp = self.desc.as_deref().and_then(stamp);
        (self.saved, self.error) = match self.desc.as_deref().map(read_boxes) {
            None => (None, None),
            Some(Ok(boxes)) => (boxes, None),
            Some(Err(why)) => (None, Some(why)),
        };
    }

    /// Refuses to replace a description the panel could not read.
    ///
    /// # Errors
    ///
    /// `bake_volumes_unreadable`, with the path and the reason.
    pub(super) fn check_replaceable(&self) -> Result<(), BakeError> {
        match (&self.error, &self.desc) {
            (Some(why), Some(path)) => Err(BakeError::new(
                "bake_volumes_unreadable",
                format!(
                    "the boxes in {} cannot be used and the file is kept: {why}. Repair, rename or delete it",
                    path.display()
                ),
            )),
            _ => Ok(()),
        }
    }
}

/// The modification time and length of `path`.
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The boxes of a description; `Ok(None)` when there is no file.
fn read_boxes(path: &Path) -> Result<Option<Vec<BakeVolume>>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let (desc, _) =
        regia_pt::bake_desc::GiBakeDescription::parse_versioned(&text).map_err(|e| e.to_string())?;
    let boxes: Vec<BakeVolume> = desc
        .layout
        .bricks
        .iter()
        .map(|b| BakeVolume::from_bounds(b.min, b.max, b.spacing))
        .collect();
    validate_boxes(&boxes).map_err(|e| e.message)?;
    Ok(Some(boxes))
}

/// Whether two lists describe the same bricks.
fn same_boxes(a: &[BakeVolume], b: &[BakeVolume]) -> bool {
    let bits = |v: &BakeVolume| {
        (
            v.min().map(f32::to_bits),
            v.max().map(f32::to_bits),
            v.spacing.to_bits(),
        )
    };
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| bits(a) == bits(b))
}

/// The probes of every box together.
#[must_use]
pub fn total_probes(boxes: &[BakeVolume]) -> u64 {
    boxes.iter().fold(0u64, |n, v| n.saturating_add(v.probe_count()))
}

/// Checks a list: at least one box, every box valid, and a total the editor will bake.
///
/// # Errors
///
/// `bake_volume_invalid`; a bad box is named by its index in the list (`volume 1`, from 0).
pub fn validate_boxes(boxes: &[BakeVolume]) -> Result<(), BakeError> {
    if boxes.is_empty() {
        return Err(BakeError::new(
            "bake_volume_invalid",
            "a bake needs at least one volume",
        ));
    }
    for (index, volume) in boxes.iter().enumerate() {
        volume
            .validate()
            .map_err(|e| BakeError::new(&e.code, format!("volume {index}: {}", e.message)))?;
    }
    let probes = total_probes(boxes);
    if probes > MAX_BAKE_PROBES {
        return Err(BakeError::new(
            "bake_volume_invalid",
            format!("the volumes hold {probes} probes together; the editor bakes at most {MAX_BAKE_PROBES}"),
        ));
    }
    Ok(())
}

/// Most probes in the boxes placed over a level: what `regia bake-gi` allows `layout.auto_bricks`
/// when the description names no limit.
const LEVEL_PROBES: usize = 262_144;

/// One box around each group of the level's static meshes, placed by the code behind
/// `layout.auto_bricks` of `regia bake-gi`: every mesh's bounds grow by `margin` metres and touching
/// ones merge. `spacing` coarsens when the boxes would hold more than 262144 probes.
///
/// # Errors
///
/// `bake_level_empty` for a level without static mesh files, `bake_level_not_loaded` when one of
/// them has no bounds (its group would be left out), and `bake_volume_invalid` for a bad spacing or
/// margin or a level that needs more boxes than the limit holds.
pub fn boxes_over_level(world: &World, spacing: f32, margin: f32) -> Result<Vec<BakeVolume>, BakeError> {
    let refuse = |why: String| BakeError::new("bake_volume_invalid", why);
    if !(margin >= 0.0 && margin.is_finite()) {
        return Err(refuse("margin must be zero or positive".into()));
    }
    let mut bounds = Vec::new();
    for (entity, mesh) in baked_meshes(world) {
        let model = world
            .get::<ResolvedMesh>(entity)
            .and_then(|resolved| resolved.model.as_ref())
            .ok_or_else(|| {
                BakeError::new(
                    "bake_level_not_loaded",
                    format!(
                        "{} is not loaded ({}); its size is not known",
                        mesh.id, mesh.source
                    ),
                )
            })?;
        // A model of collision hulls alone gives the bake nothing to light.
        if model.parts.is_empty() {
            continue;
        }
        bounds.push(regia_pt::bake_meshes::transform_bounds(
            &Mat4::from_cols_array(&mesh.transform),
            model.aabb_min.to_array(),
            model.aabb_max.to_array(),
        ));
    }
    if bounds.is_empty() {
        return Err(BakeError::new(
            "bake_level_empty",
            "the level has no static mesh to place boxes around",
        ));
    }
    let placed =
        regia_pt::auto_bricks::auto_bricks(&bounds, spacing, margin, LEVEL_PROBES, &[]).map_err(refuse)?;
    let boxes: Vec<BakeVolume> = placed
        .clusters
        .iter()
        .map(|group| BakeVolume::from_bounds(group.min, group.max, placed.spacing))
        .collect();
    validate_boxes(&boxes)?;
    Ok(boxes)
}

impl BakePanelState {
    /// Replaces the list with [`boxes_over_level`] at the selected box's spacing and selects the
    /// first box.
    ///
    /// # Errors
    ///
    /// As [`boxes_over_level`]; the list is kept.
    pub fn fit_level(&mut self, world: &World) -> Result<(), BakeError> {
        self.volumes = boxes_over_level(world, self.volume().spacing, FIT_MARGIN)?;
        self.selected = 0;
        Ok(())
    }

    /// The selected box.
    #[must_use]
    pub fn volume(&self) -> BakeVolume {
        self.volumes.get(self.selected).copied().unwrap_or_default()
    }

    /// The selected box, to edit. The list never stays empty and the selection never points past it.
    pub fn volume_mut(&mut self) -> &mut BakeVolume {
        if self.volumes.is_empty() {
            self.volumes.push(BakeVolume::default());
        }
        self.selected = self.selected.min(self.volumes.len() - 1);
        &mut self.volumes[self.selected]
    }

    /// Adds a box of the selected box's size beside it (toward +X) and selects it.
    pub fn add_box(&mut self) {
        let mut volume = *self.volume_mut();
        volume.center[0] += volume.size[0];
        self.volumes.push(volume);
        self.selected = self.volumes.len() - 1;
    }

    /// Removes the selected box; the last box stays.
    pub fn remove_box(&mut self) {
        if self.volumes.len() > 1 && self.selected < self.volumes.len() {
            self.volumes.remove(self.selected);
            self.selected = self.selected.min(self.volumes.len() - 1);
        }
    }

    /// Whether the level's description holds exactly these boxes.
    #[must_use]
    pub fn boxes_saved(&self) -> bool {
        self.file
            .saved
            .as_deref()
            .is_some_and(|saved| same_boxes(saved, &self.volumes))
    }

    /// Whether the list differs from what opening the level again would show.
    #[must_use]
    pub fn boxes_edited(&self) -> bool {
        match self.file.saved.as_deref() {
            Some(saved) => !same_boxes(saved, &self.volumes),
            None => !same_boxes(&[BakeVolume::default()], &self.volumes),
        }
    }

    /// Makes the list the open level's: reads its description when another level (or project) was
    /// opened or the file changed on disk. Unsaved boxes are kept, the ones of a level that is no
    /// longer open for when it is opened again. A level saved under a new name keeps its boxes.
    pub fn follow_level(&mut self, world: &World) {
        let desc = bake_paths(world, None).ok().map(|p| p.desc);
        let level = world
            .get_resource::<crate::level_io::OpenLevel>()
            .map(|l| l.id)
            .filter(|id| *id != LevelId::default());
        let same_level = level.is_some() && level == self.file.level;
        self.file.level = level;
        let edited = self.boxes_edited();
        if desc == self.file.desc {
            if self.file.desc.as_deref().and_then(stamp) != self.file.stamp {
                self.file.read();
                if !edited && let Some(saved) = &self.file.saved {
                    self.volumes.clone_from(saved);
                    self.selected = self.selected.min(self.volumes.len() - 1);
                }
            }
            return;
        }
        let old = std::mem::replace(&mut self.file.desc, desc);
        // A list made before a project was open, or of the level now saved under this name.
        let keep = old.is_none() || same_level;
        if let Some(old) = old
            && edited
        {
            self.file
                .parked
                .insert(old, (self.volumes.clone(), self.selected));
        }
        self.file.read();
        let parked = self
            .file
            .desc
            .as_ref()
            .and_then(|path| self.file.parked.remove(path));
        if let Some((boxes, selected)) = parked {
            (self.volumes, self.selected) = (boxes, selected);
        } else if let Some(saved) = &self.file.saved {
            (self.volumes, self.selected) = (saved.clone(), 0);
        } else if !keep {
            (self.volumes, self.selected) = (vec![BakeVolume::default()], 0);
        }
    }

    /// Writes the level's description with these boxes, without baking.
    ///
    /// # Errors
    ///
    /// A running bake, no open project, an invalid box or setting, a description the panel could
    /// not read (`bake_volumes_unreadable`) or one that cannot be written.
    pub fn save_boxes(&mut self, world: &World) -> Result<(), BakeError> {
        if self.running() {
            return Err(BakeError::new(
                "bake_busy",
                "a bake is running; cancel it before saving the boxes",
            ));
        }
        self.follow_level(world);
        validate_boxes(&self.volumes)?;
        self.settings.validate()?;
        self.write_description(world)?;
        Ok(())
    }
}

/// The open level's boxes: the panel's list, read from the level's description when the panel was
/// not opened yet.
#[must_use]
pub fn level_boxes(world: &mut World) -> Vec<BakeVolume> {
    let mut state = world.remove_resource::<BakePanelState>().unwrap_or_default();
    state.follow_level(world);
    let boxes = state.volumes.clone();
    world.insert_resource(state);
    boxes
}

/// Keeps an existing panel state's list on the open level (once per shell frame, so the viewport
/// never draws another level's boxes).
pub fn frame_effects(world: &mut World) {
    if let Some(mut state) = world.remove_resource::<BakePanelState>() {
        state.follow_level(world);
        world.insert_resource(state);
    }
}
