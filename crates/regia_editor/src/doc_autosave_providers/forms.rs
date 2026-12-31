// SPDX-License-Identifier: MPL-2.0
//! Document autosave of five asset editors (`crate::doc_autosave`,
//! ADR-9770): the cloth panel (`cloth`), the Ragdoll editor (`ragdoll`), Vehicle Tuning (`vehicle`),
//! the Abilities inspector's asset editor (`abilities`) and the Localization panel's edit box (`loc`),
//! and the documents Vehicle Tuning opens beside the car (`trailer`, `aircraft`, `bike`, `hoverhull`;
//! KI-ED-054, ADR-10180).
//! Each snapshot is the bytes the editor's save writes; each restore opens the original file in the
//! editor and puts the recovered edit over it, unsaved.

use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::doc_autosave::{DocKey, DocProvider, DocSnapshot, OpenDoc, OpenFn, OpenProvider};
use crate::vehicle_tuning::assets::{TunedAsset, TuningDoc};

/// The project root the editors resolve their paths against.
fn root(world: &World) -> Option<PathBuf> {
    crate::mesh_source::project_root(world)
}

/// `rel` under `base` as the key's original (an absolute path when the project is open).
fn original(base: Option<PathBuf>, rel: &str) -> PathBuf {
    base.map_or_else(|| PathBuf::from(rel), |b| b.join(rel))
}

/// The key's original as a path relative to `base` with `/` separators.
fn relative(base: Option<&Path>, key: &DocKey, kind: &str) -> Result<String, String> {
    let original = key
        .original
        .as_deref()
        .ok_or_else(|| format!("a {kind} autosave needs its file"))?;
    Ok(base
        .and_then(|b| original.strip_prefix(b).ok())
        .unwrap_or(original)
        .to_string_lossy()
        .replace('\\', "/"))
}

fn text(bytes: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(bytes).map_err(|e| format!("not text: {e}"))
}

fn one(key: DocKey, text: Result<String, String>, kind: &str) -> Vec<DocSnapshot> {
    match text {
        Ok(text) => vec![DocSnapshot {
            key,
            bytes: text.into_bytes(),
        }],
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{kind} autosave: {err}");
            Vec::new()
        }
    }
}

// ------------------------------------------------------------------------------------------- cloth

/// The cloth panel's kind.
pub(crate) const CLOTH_KIND: &str = "cloth";

/// The cloth panel's registry entry: the open `.cloth.ron` / `.soft.ron` while it has unsaved edits.
pub(crate) const CLOTH: DocProvider = DocProvider {
    kind: CLOTH_KIND,
    dirty: cloth_dirty,
    snapshot: cloth_snapshot,
    restore: cloth_restore,
};

fn cloth_doc(world: &World) -> Option<&crate::cloth_panel::ClothDoc> {
    world
        .get_resource::<crate::cloth_panel::ClothPanel>()
        .and_then(crate::cloth_panel::ClothPanel::doc)
        .filter(|doc| doc.dirty())
}

fn cloth_dirty(world: &World) -> Vec<DocKey> {
    cloth_doc(world)
        .map(|doc| vec![DocKey::new(CLOTH_KIND, Some(&original(root(world), &doc.path)))])
        .unwrap_or_default()
}

fn cloth_snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some(doc) = cloth_doc(world) else {
        return Vec::new();
    };
    let key = DocKey::new(CLOTH_KIND, Some(&original(root(world), &doc.path)));
    one(key, doc.save_text().map_err(|e| e.message), CLOTH_KIND)
}

/// Opens the original file in the cloth panel, then puts the recovered source over it (unsaved).
fn cloth_restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let rel = relative(root(world).as_deref(), key, CLOTH_KIND)?;
    let source = crate::cloth_panel::parse_source(&rel, text(bytes)?).map_err(|e| e.message)?;
    crate::cloth_panel::open_file(world, &rel).map_err(|e| e.message)?;
    let mut panel = world.resource_mut::<crate::cloth_panel::ClothPanel>();
    if let Some(doc) = panel.doc_mut() {
        doc.source = source;
    }
    Ok(())
}

// ----------------------------------------------------------------------------------------- ragdoll

/// The Ragdoll editor's kind.
pub(crate) const RAGDOLL_KIND: &str = "ragdoll";

/// The Ragdoll editor's registry entry: the open profile while it has unsaved edits (a new profile
/// not saved yet too: it has its path).
pub(crate) const RAGDOLL: DocProvider = DocProvider {
    kind: RAGDOLL_KIND,
    dirty: ragdoll_dirty,
    snapshot: ragdoll_snapshot,
    restore: ragdoll_restore,
};

fn ragdoll_open(world: &World) -> Option<(&str, &regia_framework::ragdoll::RagdollProfile)> {
    let panel = world.get_resource::<crate::ragdoll_panel::RagdollPanel>()?;
    if !panel.dirty {
        return None;
    }
    Some((panel.path.as_deref()?, panel.profile.as_ref()?))
}

fn ragdoll_dirty(world: &World) -> Vec<DocKey> {
    ragdoll_open(world)
        .map(|(path, _)| vec![DocKey::new(RAGDOLL_KIND, Some(&original(root(world), path)))])
        .unwrap_or_default()
}

fn ragdoll_snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some((path, profile)) = ragdoll_open(world) else {
        return Vec::new();
    };
    let key = DocKey::new(RAGDOLL_KIND, Some(&original(root(world), path)));
    one(key, profile.to_ron().map_err(|e| e.to_string()), RAGDOLL_KIND)
}

/// Opens the original profile (or starts a new one at its path when it was never saved), then puts
/// the recovered profile over it (dirty).
fn ragdoll_restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let project = root(world);
    let rel = relative(project.as_deref(), key, RAGDOLL_KIND)?;
    let profile =
        regia_framework::ragdoll::RagdollProfile::from_ron(text(bytes)?).map_err(|e| e.to_string())?;
    let mut panel = world.get_resource_or_insert_with(crate::ragdoll_panel::RagdollPanel::default);
    let exists = project.as_deref().is_some_and(|p| p.join(&rel).is_file());
    if exists {
        panel.open(project.as_deref(), &rel).map_err(|e| e.message)?;
    } else {
        panel.new_profile(&rel).map_err(|e| e.message)?;
    }
    panel.profile = Some(profile);
    panel.dirty = true;
    panel.generation += 1;
    Ok(())
}

// ----------------------------------------------------------------------------------------- vehicle

/// Vehicle Tuning's kind.
pub(crate) const VEHICLE_KIND: &str = "vehicle";

/// Vehicle Tuning's registry entry: the open `.vehicle.ron` while it has unsaved edits.
pub(crate) const VEHICLE: DocProvider = DocProvider {
    kind: VEHICLE_KIND,
    dirty: vehicle_dirty,
    snapshot: vehicle_snapshot,
    restore: vehicle_restore,
};

fn vehicle_open(world: &World) -> Option<&crate::vehicle_tuning::VehicleTuning> {
    world
        .get_resource::<crate::vehicle_tuning::VehicleTuning>()
        .filter(|t| t.is_dirty() && t.path.is_some())
}

fn vehicle_dirty(world: &World) -> Vec<DocKey> {
    vehicle_open(world)
        .and_then(|t| t.path.as_deref())
        .map(|path| vec![DocKey::new(VEHICLE_KIND, Some(&original(root(world), path)))])
        .unwrap_or_default()
}

fn vehicle_snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some(tuning) = vehicle_open(world) else {
        return Vec::new();
    };
    let (Some(path), Some(asset)) = (tuning.path.as_deref(), tuning.asset.as_ref()) else {
        return Vec::new();
    };
    let key = DocKey::new(VEHICLE_KIND, Some(&original(root(world), path)));
    let text = crate::vehicle_tuning::save_text(tuning.source.as_deref(), tuning.opened.as_ref(), asset)
        .map(|(text, _)| text)
        .map_err(|e| e.message);
    one(key, text, VEHICLE_KIND)
}

/// Vehicle Tuning's retained vehicles (P-322 part b): a `.vehicle.ron` opened before the one the
/// panel shows, while it has unsaved edits (restored through [`VEHICLE`]).
pub(crate) const VEHICLE_RETAINED: crate::doc_autosave::RetainedProvider =
    crate::doc_autosave::RetainedProvider {
        kind: VEHICLE_KIND,
        dirty: vehicle_retained_dirty,
        snapshot: vehicle_retained_snapshot,
    };

fn vehicle_retained_dirty(world: &World) -> Vec<DocKey> {
    let project = root(world);
    crate::vehicle_tuning::retained_dirty_vehicles(world)
        .into_iter()
        .map(|doc| DocKey::new(VEHICLE_KIND, Some(&original(project.clone(), doc.path))))
        .collect()
}

fn vehicle_retained_snapshot(world: &World) -> Vec<DocSnapshot> {
    let project = root(world);
    crate::vehicle_tuning::retained_dirty_vehicles(world)
        .into_iter()
        .flat_map(|doc| {
            let key = DocKey::new(VEHICLE_KIND, Some(&original(project.clone(), doc.path)));
            let text = crate::vehicle_tuning::save_text(doc.source, doc.opened, doc.asset)
                .map(|(text, _)| text)
                .map_err(|e| e.message);
            one(key, text, VEHICLE_KIND)
        })
        .collect()
}

/// Opens the original file (a new one at its path when it was never saved), then puts the recovered
/// asset over it (unsaved).
fn vehicle_restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let project = root(world);
    let rel = relative(project.as_deref(), key, VEHICLE_KIND)?;
    let asset =
        regia::physics::vehicle_asset::VehicleAsset::from_ron(text(bytes)?).map_err(|e| e.to_string())?;
    let mut tuning = world.get_resource_or_insert_with(crate::vehicle_tuning::VehicleTuning::default);
    let exists = project.as_deref().is_some_and(|p| p.join(&rel).is_file());
    tuning
        .open(project.as_deref(), &rel, !exists)
        .map_err(|e| e.message)?;
    tuning.asset = Some(asset);
    Ok(())
}

// ------------------------------------------------- trailer, aircraft, bike, hover hull (KI-ED-054)

/// A file kind Vehicle Tuning edits beside the car, with the document that holds it (ADR-10180).
trait OtherKind: TunedAsset {
    /// The panel's document of this kind.
    fn doc(tuning: &crate::vehicle_tuning::VehicleTuning) -> &TuningDoc<Self>;
    /// The panel's document of this kind, to change.
    fn doc_mut(tuning: &mut crate::vehicle_tuning::VehicleTuning) -> &mut TuningDoc<Self>;
    /// The panel's asset kind (for its Save).
    const ASSET: crate::vehicle_tuning::AssetKind;
}

impl OtherKind for regia::physics::vehicle_trailer_asset::TrailerAsset {
    const ASSET: crate::vehicle_tuning::AssetKind = crate::vehicle_tuning::AssetKind::Trailer;
    fn doc(tuning: &crate::vehicle_tuning::VehicleTuning) -> &TuningDoc<Self> {
        &tuning.others.trailer
    }
    fn doc_mut(tuning: &mut crate::vehicle_tuning::VehicleTuning) -> &mut TuningDoc<Self> {
        &mut tuning.others.trailer
    }
}

impl OtherKind for regia::physics::aero::asset::AircraftAsset {
    const ASSET: crate::vehicle_tuning::AssetKind = crate::vehicle_tuning::AssetKind::Aircraft;
    fn doc(tuning: &crate::vehicle_tuning::VehicleTuning) -> &TuningDoc<Self> {
        &tuning.others.aircraft
    }
    fn doc_mut(tuning: &mut crate::vehicle_tuning::VehicleTuning) -> &mut TuningDoc<Self> {
        &mut tuning.others.aircraft
    }
}

impl OtherKind for regia::physics::vehicle_bike::asset::BikeAsset {
    const ASSET: crate::vehicle_tuning::AssetKind = crate::vehicle_tuning::AssetKind::Bike;
    fn doc(tuning: &crate::vehicle_tuning::VehicleTuning) -> &TuningDoc<Self> {
        &tuning.others.bike
    }
    fn doc_mut(tuning: &mut crate::vehicle_tuning::VehicleTuning) -> &mut TuningDoc<Self> {
        &mut tuning.others.bike
    }
}

impl OtherKind for regia::framework::det_hover::HoverHullAsset {
    const ASSET: crate::vehicle_tuning::AssetKind = crate::vehicle_tuning::AssetKind::HoverHull;
    fn doc(tuning: &crate::vehicle_tuning::VehicleTuning) -> &TuningDoc<Self> {
        &tuning.others.hoverhull
    }
    fn doc_mut(tuning: &mut crate::vehicle_tuning::VehicleTuning) -> &mut TuningDoc<Self> {
        &mut tuning.others.hoverhull
    }
}

/// The `A` document while it has unsaved edits and a file.
fn other_open<A: OtherKind>(world: &World) -> Option<&TuningDoc<A>> {
    world
        .get_resource::<crate::vehicle_tuning::VehicleTuning>()
        .map(A::doc)
        .filter(|doc| doc.is_dirty() && doc.path.is_some())
}

fn other_dirty<A: OtherKind>(world: &World) -> Vec<DocKey> {
    other_open::<A>(world)
        .and_then(|doc| doc.path.as_deref())
        .map(|path| vec![DocKey::new(A::KIND, Some(&original(root(world), path)))])
        .unwrap_or_default()
}

fn other_snapshot<A: OtherKind>(world: &World) -> Vec<DocSnapshot> {
    let Some(doc) = other_open::<A>(world) else {
        return Vec::new();
    };
    let (Some(path), Some(asset)) = (doc.path.as_deref(), doc.asset.as_ref()) else {
        return Vec::new();
    };
    let key = DocKey::new(A::KIND, Some(&original(root(world), path)));
    let text = crate::vehicle_tuning::assets::save_text(doc.source.as_deref(), doc.opened.as_ref(), asset)
        .map(|(text, _)| text)
        .map_err(|e| e.message);
    one(key, text, A::KIND)
}

/// Opens the original file in its document (a new one at its path when it was never saved), then
/// puts the recovered asset over it (unsaved). The car and the other documents are left as they are.
fn other_restore<A: OtherKind>(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let project = root(world);
    let rel = relative(project.as_deref(), key, A::KIND)?;
    let asset = A::from_ron(text(bytes)?).map_err(|e| e.message)?;
    let exists = project.as_deref().is_some_and(|p| p.join(&rel).is_file());
    let mut tuning = world.get_resource_or_insert_with(crate::vehicle_tuning::VehicleTuning::default);
    let doc = A::doc_mut(&mut tuning);
    doc.open(project.as_deref(), &rel, !exists)
        .map_err(|e| e.message)?;
    doc.asset = Some(asset);
    Ok(())
}

/// The Save all hook of one of the documents beside the car: the panel's Save of that document.
fn other_save<A: OtherKind>(world: &mut World, _key: &DocKey) -> Result<(), String> {
    if other_dirty::<A>(world).is_empty() {
        return Ok(());
    }
    crate::vehicle_tuning::with_panel(world, |tuning, project| tuning.save_in(A::ASSET, project, None))
        .map(|_| ())
        .map_err(|e| format!("{} ({})", e.message, e.code))
}

/// Vehicle Tuning's trailer kind.
pub(crate) const TRAILER_KIND: &str =
    <regia::physics::vehicle_trailer_asset::TrailerAsset as TunedAsset>::KIND;
/// Vehicle Tuning's aircraft kind.
pub(crate) const AIRCRAFT_KIND: &str = <regia::physics::aero::asset::AircraftAsset as TunedAsset>::KIND;
/// Vehicle Tuning's bike kind.
pub(crate) const BIKE_KIND: &str = <regia::physics::vehicle_bike::asset::BikeAsset as TunedAsset>::KIND;
/// Vehicle Tuning's hover-hull kind.
pub(crate) const HOVERHULL_KIND: &str = <regia::framework::det_hover::HoverHullAsset as TunedAsset>::KIND;

/// Vehicle Tuning's open `.trailer.ron` while it has unsaved edits.
pub(crate) const TRAILER: DocProvider = DocProvider {
    kind: TRAILER_KIND,
    dirty: other_dirty::<regia::physics::vehicle_trailer_asset::TrailerAsset>,
    snapshot: other_snapshot::<regia::physics::vehicle_trailer_asset::TrailerAsset>,
    restore: other_restore::<regia::physics::vehicle_trailer_asset::TrailerAsset>,
};

/// Vehicle Tuning's open `.aircraft.ron` while it has unsaved edits.
pub(crate) const AIRCRAFT: DocProvider = DocProvider {
    kind: AIRCRAFT_KIND,
    dirty: other_dirty::<regia::physics::aero::asset::AircraftAsset>,
    snapshot: other_snapshot::<regia::physics::aero::asset::AircraftAsset>,
    restore: other_restore::<regia::physics::aero::asset::AircraftAsset>,
};

/// Vehicle Tuning's open `.bike.ron` while it has unsaved edits.
pub(crate) const BIKE: DocProvider = DocProvider {
    kind: BIKE_KIND,
    dirty: other_dirty::<regia::physics::vehicle_bike::asset::BikeAsset>,
    snapshot: other_snapshot::<regia::physics::vehicle_bike::asset::BikeAsset>,
    restore: other_restore::<regia::physics::vehicle_bike::asset::BikeAsset>,
};

/// Vehicle Tuning's open `.hoverhull.ron` while it has unsaved edits.
pub(crate) const HOVERHULL: DocProvider = DocProvider {
    kind: HOVERHULL_KIND,
    dirty: other_dirty::<regia::framework::det_hover::HoverHullAsset>,
    snapshot: other_snapshot::<regia::framework::det_hover::HoverHullAsset>,
    restore: other_restore::<regia::framework::det_hover::HoverHullAsset>,
};

/// The Save all hooks of the four documents beside the car (ADR-10180), each with its kind.
pub(crate) const OTHER_SAVES: [(&str, crate::doc_autosave::SaveFn); 4] = [
    (
        TRAILER_KIND,
        other_save::<regia::physics::vehicle_trailer_asset::TrailerAsset>,
    ),
    (
        AIRCRAFT_KIND,
        other_save::<regia::physics::aero::asset::AircraftAsset>,
    ),
    (
        BIKE_KIND,
        other_save::<regia::physics::vehicle_bike::asset::BikeAsset>,
    ),
    (
        HOVERHULL_KIND,
        other_save::<regia::framework::det_hover::HoverHullAsset>,
    ),
];

// --------------------------------------------------------------------------------------- abilities

/// The Abilities asset editor's kind.
pub(crate) const ABILITIES_KIND: &str = "abilities";

/// The Abilities inspector's asset editor's registry entry: the open `.attrs.ron`, `.effect.ron` or
/// `.ability.ron` while its text differs from the file.
pub(crate) const ABILITIES: DocProvider = DocProvider {
    kind: ABILITIES_KIND,
    dirty: abilities_dirty,
    snapshot: abilities_snapshot,
    restore: abilities_restore,
};

fn abilities_doc(world: &World) -> Option<&crate::abilities_panel::AssetDoc> {
    world
        .get_resource::<crate::abilities_panel::AbilitiesPanel>()
        .and_then(|p| p.asset.as_ref())
        .filter(|doc| doc.text != doc.saved)
}

/// The asset editor's paths are under `assets/`.
fn assets_dir(world: &World) -> Option<PathBuf> {
    root(world).map(|r| r.join("assets"))
}

fn abilities_dirty(world: &World) -> Vec<DocKey> {
    abilities_doc(world)
        .map(|doc| {
            vec![DocKey::new(
                ABILITIES_KIND,
                Some(&original(assets_dir(world), &doc.path)),
            )]
        })
        .unwrap_or_default()
}

fn abilities_snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some(doc) = abilities_doc(world) else {
        return Vec::new();
    };
    let key = DocKey::new(ABILITIES_KIND, Some(&original(assets_dir(world), &doc.path)));
    one(key, Ok(doc.text.clone()), ABILITIES_KIND)
}

/// Opens the original asset in the asset editor, then puts the recovered text over it (unsaved,
/// validated).
fn abilities_restore(world: &mut World, key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let project = root(world);
    let rel = relative(assets_dir(world).as_deref(), key, ABILITIES_KIND)?;
    let recovered = text(bytes)?.to_owned();
    let mut panel = world
        .remove_resource::<crate::abilities_panel::AbilitiesPanel>()
        .unwrap_or_default();
    let result = panel
        .open_asset(world, project.as_deref(), &rel)
        .and_then(|()| panel.set_asset_text(world, project.as_deref(), &recovered))
        .map_err(|e| e.message);
    world.insert_resource(panel);
    result
}

// --------------------------------------------------------------------------------------------- loc

/// The Localization panel's kind.
pub(crate) const LOC_KIND: &str = "loc";

/// The Localization panel's registry entry. The panel writes each translation when it is applied, so
/// its one unsaved edit is the edit box: the selected cell's text typed but not applied yet.
pub(crate) const LOC: DocProvider = DocProvider {
    kind: LOC_KIND,
    dirty: loc_dirty,
    snapshot: loc_snapshot,
    restore: loc_restore,
};

/// The selected cell and the edit box's text, when the text differs from what the panel shows for
/// the cell (its text, else the source text: what selecting it puts in the box).
fn loc_edit(world: &World) -> Option<(&str, &str, &str)> {
    let panel = world.get_resource::<crate::loc_panel::LocPanel>()?;
    let (key, locale) = panel.selected.as_ref()?;
    let table = panel.table()?;
    let row = table.rows.iter().find(|r| &r.key == key);
    let shown = row
        .and_then(|r| r.cells.get(locale))
        .and_then(|c| c.text.as_deref())
        .or_else(|| {
            row.and_then(|r| r.cells.get(&table.source))
                .and_then(|c| c.text.as_deref())
        })
        .unwrap_or_default();
    (panel.edit_text != shown).then_some((key.as_str(), locale.as_str(), panel.edit_text.as_str()))
}

fn loc_key(key: &str, locale: &str) -> DocKey {
    let mut doc = DocKey::new(LOC_KIND, None);
    doc.label = format!("{key} ({locale})");
    doc
}

fn loc_dirty(world: &World) -> Vec<DocKey> {
    loc_edit(world)
        .map(|(key, locale, _)| vec![loc_key(key, locale)])
        .unwrap_or_default()
}

/// The edit box while it differs from its cell: the panel has no other open document, because it
/// writes each translation when it is applied.
fn loc_open(world: &World) -> Vec<OpenDoc> {
    loc_dirty(world)
        .into_iter()
        .map(|key| OpenDoc { key, session: None })
        .collect()
}

fn loc_snapshot(world: &World) -> Vec<DocSnapshot> {
    let Some((key, locale, text)) = loc_edit(world) else {
        return Vec::new();
    };
    let bytes = serde_json::to_vec_pretty(&json!({ "key": key, "locale": locale, "text": text }))
        .map_err(|e| e.to_string());
    match bytes {
        Ok(bytes) => vec![DocSnapshot {
            key: loc_key(key, locale),
            bytes,
        }],
        Err(err) => {
            tracing::warn!(target: "regia_editor", "loc autosave: {err}");
            Vec::new()
        }
    }
}

/// Selects the cell again and puts the recovered text in the edit box (Apply writes it).
fn loc_restore(world: &mut World, _key: &DocKey, bytes: &[u8]) -> Result<(), String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| format!("not a loc autosave: {e}"))?;
    let field = |name: &str| {
        value[name]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("the loc autosave has no `{name}`"))
    };
    let (key, locale, text) = (field("key")?, field("locale")?, field("text")?);
    let mut panel = world.get_resource_or_insert_with(crate::loc_panel::LocPanel::default);
    panel.selected = Some((key, locale));
    panel.edit_text = text;
    panel.reload = true;
    // The edit counts as unsaved only against the cell's own text, so the table is read now rather
    // than when the panel is next drawn.
    crate::loc_panel::with_panel(world, |_, _| Ok(())).map_err(|e| format!("{} ({})", e.message, e.code))
}

// ------------------------------------------------------------------------------- save hooks (P-147)

/// The cloth panel's Save all hook (ADR-8147): its Save.
pub(crate) fn cloth_save(world: &mut World, _key: &DocKey) -> Result<(), String> {
    crate::cloth_panel::save_file(world)
        .map(|_| ())
        .map_err(|e| format!("{} ({})", e.message, e.code))
}

/// The Ragdoll editor's Save all hook (ADR-8147): its Save of the open profile.
pub(crate) fn ragdoll_save(world: &mut World, _key: &DocKey) -> Result<(), String> {
    if ragdoll_open(world).is_none() {
        return Ok(());
    }
    let project = root(world);
    let mut panel = world
        .remove_resource::<crate::ragdoll_panel::RagdollPanel>()
        .unwrap_or_default();
    let saved = panel.save(project.as_deref());
    panel.error = saved.as_ref().err().cloned();
    world.insert_resource(panel);
    saved
        .map(|_| ())
        .map_err(|e| format!("{} ({})", e.message, e.code))
}

/// The vehicle tuning panel's Save all hook (ADR-8147): its Save to the open file, or the file of a
/// vehicle kept behind the open one ([`VEHICLE_RETAINED`]), whichever the key names.
pub(crate) fn vehicle_save(world: &mut World, key: &DocKey) -> Result<(), String> {
    if !vehicle_dirty(world)
        .iter()
        .any(|open| open.original == key.original)
    {
        let project = root(world);
        let retained = crate::vehicle_tuning::retained_dirty_vehicles(world)
            .into_iter()
            .find(|doc| Some(original(project.clone(), doc.path)) == key.original)
            .map(|doc| doc.path.to_owned());
        return match retained {
            Some(path) => crate::vehicle_tuning::save_retained_vehicle(world, &path)
                .map_err(|e| format!("{} ({})", e.message, e.code)),
            None => Ok(()),
        };
    }
    crate::vehicle_tuning::with_panel(world, |tuning, project| tuning.save(project, None))
        .map(|_| ())
        .map_err(|e| format!("{} ({})", e.message, e.code))
}

/// The Abilities asset editor's Save all hook (ADR-8147): its Save (refused while the asset has
/// errors, as its Save).
pub(crate) fn abilities_save(world: &mut World, _key: &DocKey) -> Result<(), String> {
    if abilities_doc(world).is_none() {
        return Ok(());
    }
    let project = root(world);
    let mut panel = world
        .remove_resource::<crate::abilities_panel::AbilitiesPanel>()
        .unwrap_or_default();
    let saved = panel.save_asset(project.as_deref());
    world.insert_resource(panel);
    saved
        .map(|_| ())
        .map_err(|e| format!("{} ({})", e.message, e.code))
}

/// The Localization panel's Save all hook (ADR-8147): the edit box's text is applied to its cell
/// (written to the string table, one undo step), then the panel reads the files again.
pub(crate) fn loc_save(world: &mut World, _key: &DocKey) -> Result<(), String> {
    let Some((key, locale, text)) =
        loc_edit(world).map(|(k, l, t)| (k.to_owned(), l.to_owned(), t.to_owned()))
    else {
        return Ok(());
    };
    crate::loc_panel::set_translation(world, &key, &locale, &text)
        .map_err(|e| format!("{} ({})", e.message, e.code))?;
    world
        .get_resource_or_insert_with(crate::loc_panel::LocPanel::default)
        .reload = true;
    crate::loc_panel::with_panel(world, |_, _| Ok(())).map_err(|e| format!("{} ({})", e.message, e.code))
}

// ----------------------------------------------------------------------------------- open documents

/// The form documents that are open, clean ones too (`editor.documents`).
pub(crate) const OPENS: [OpenProvider; 9] = [
    form(CLOTH_KIND, cloth_open),
    form(RAGDOLL_KIND, ragdoll_docs),
    form(VEHICLE_KIND, vehicle_docs),
    form(
        TRAILER_KIND,
        other_docs::<regia::physics::vehicle_trailer_asset::TrailerAsset>,
    ),
    form(
        AIRCRAFT_KIND,
        other_docs::<regia::physics::aero::asset::AircraftAsset>,
    ),
    form(
        BIKE_KIND,
        other_docs::<regia::physics::vehicle_bike::asset::BikeAsset>,
    ),
    form(
        HOVERHULL_KIND,
        other_docs::<regia::framework::det_hover::HoverHullAsset>,
    ),
    form(ABILITIES_KIND, abilities_open),
    form(LOC_KIND, loc_open),
];

const fn form(kind: &'static str, open: OpenFn) -> OpenProvider {
    OpenProvider {
        kind,
        open,
        file_text: None,
    }
}

/// The document of `kind` at `path` under `base`, when there is one.
fn open_at(kind: &str, base: Option<PathBuf>, path: Option<&str>) -> Vec<OpenDoc> {
    path.map(|path| OpenDoc {
        key: DocKey::new(kind, Some(&original(base, path))),
        session: None,
    })
    .into_iter()
    .collect()
}

fn cloth_open(world: &World) -> Vec<OpenDoc> {
    let doc = world
        .get_resource::<crate::cloth_panel::ClothPanel>()
        .and_then(crate::cloth_panel::ClothPanel::doc);
    open_at(CLOTH_KIND, root(world), doc.map(|doc| doc.path.as_str()))
}

fn ragdoll_docs(world: &World) -> Vec<OpenDoc> {
    let path = world
        .get_resource::<crate::ragdoll_panel::RagdollPanel>()
        .filter(|panel| panel.profile.is_some())
        .and_then(|panel| panel.path.as_deref());
    open_at(RAGDOLL_KIND, root(world), path)
}

fn vehicle_docs(world: &World) -> Vec<OpenDoc> {
    let path = world
        .get_resource::<crate::vehicle_tuning::VehicleTuning>()
        .filter(|tuning| tuning.asset.is_some())
        .and_then(|tuning| tuning.path.as_deref());
    open_at(VEHICLE_KIND, root(world), path)
}

fn other_docs<A: OtherKind>(world: &World) -> Vec<OpenDoc> {
    let path = world
        .get_resource::<crate::vehicle_tuning::VehicleTuning>()
        .map(A::doc)
        .filter(|doc| doc.asset.is_some())
        .and_then(|doc| doc.path.as_deref());
    open_at(A::KIND, root(world), path)
}

fn abilities_open(world: &World) -> Vec<OpenDoc> {
    let path = world
        .get_resource::<crate::abilities_panel::AbilitiesPanel>()
        .and_then(|panel| panel.asset.as_ref())
        .map(|doc| doc.path.as_str());
    open_at(ABILITIES_KIND, assets_dir(world), path)
}

#[cfg(test)]
mod tests;
