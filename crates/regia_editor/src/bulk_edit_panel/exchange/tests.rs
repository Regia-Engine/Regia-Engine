// SPDX-License-Identifier: MPL-2.0
//! Export and import tests: row keys, the outcomes of single cells, asset rows, file encodings and
//! the panel's problem list.

use super::*;
use crate::canvas_keys::test_input::frame;
use regia_app::prelude::{Reflect, ReflectDefault};
use regia_scene::prelude::{EntityGuid, FeedOwned};

/// A component with a number, a flag and a text field.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Crate {
    mass: f32,
    sealed: bool,
    note: String,
}

/// A data asset type.
#[derive(Reflect, Default, Clone, PartialEq, Debug)]
#[reflect(Default)]
struct Recipe {
    count: u32,
    label: String,
}
impl regia_asset::data_asset::Asset for Recipe {}

fn world() -> World {
    let mut world = World::new();
    let registry = AppTypeRegistry::default();
    {
        let mut r = registry.write();
        r.register::<Crate>();
        r.register::<Recipe>();
        r.register_type_data::<Recipe, regia_asset::data_asset::ReflectAsset>();
        r.register::<u32>();
        r.register::<f32>();
        r.register::<bool>();
        r.register::<String>();
    }
    world.insert_resource(registry);
    world.insert_resource(UndoStack::new());
    world
}

fn crates(world: &mut World, n: usize) -> Vec<Entity> {
    (0..n)
        .map(|i| {
            world
                .spawn((
                    EntityGuid::new_random(),
                    Crate {
                        mass: i as f32,
                        sealed: false,
                        note: format!("n{i}"),
                    },
                ))
                .id()
        })
        .collect()
}

fn open(world: &mut World, rows: &[Entity]) {
    open_entities(world, rows, Some("Crate"), None).expect("open");
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

/// The problems as `(line, column, outcome, code, cells)`.
fn problems(report: &ImportReport) -> Vec<(usize, &str, &str, &str, usize)> {
    report
        .problems
        .iter()
        .map(|p| {
            (
                p.line,
                p.column.as_deref().unwrap_or("-"),
                p.outcome.as_str(),
                p.code,
                p.cells,
            )
        })
        .collect()
}

/// Every report accounts for each cell once.
fn assert_adds_up(report: &ImportReport) {
    assert_eq!(
        report.applied + report.unchanged + report.skipped + report.failed,
        report.cells,
        "{report:?}"
    );
    assert_eq!(report.changes.len(), report.applied);
    let covered: usize = report.problems.iter().map(|p| p.cells).sum();
    assert_eq!(covered, report.skipped + report.failed, "{report:?}");
}

/// Whether a drawn widget reads `text` (a button's name or a label's text).
fn named(update: &egui::accesskit::TreeUpdate, text: &str) -> bool {
    update
        .nodes
        .iter()
        .any(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
}

#[test]
fn rows_are_keyed_by_guid_and_a_shared_guid_falls_back_to_the_id() {
    let mut world = world();
    let rows = crates(&mut world, 3);
    let shared = *world.get::<EntityGuid>(rows[1]).expect("guid");
    world.entity_mut(rows[2]).insert(shared);
    open(&mut world, &rows);
    let text = export_tsv(&mut world, None).expect("export");
    let keys: Vec<&str> = text
        .lines()
        .skip(1)
        .filter_map(|line| line.split('\t').next())
        .collect();
    let guid = world.get::<EntityGuid>(rows[0]).expect("guid").0;
    assert_eq!(
        keys,
        [
            format!("guid:{guid}"),
            format!("id:{}", rows[1].to_bits()),
            format!("id:{}", rows[2].to_bits()),
        ]
    );
    let report = import_tsv(&mut world, &text).expect("import");
    assert_eq!((report.cells, report.unchanged), (9, 9), "{report:?}");
}

#[test]
fn each_kind_of_refused_cell_has_its_own_code() {
    let mut world = world();
    let rows = crates(&mut world, 4);
    open(&mut world, &rows);
    world.entity_mut(rows[1]).remove::<Crate>();
    world.entity_mut(rows[2]).insert(FeedOwned {
        key: "item".to_owned(),
    });
    let component = world
        .resource::<BulkEdit>()
        .grid
        .as_ref()
        .expect("grid")
        .component
        .clone();
    let id = |row: usize| format!("id:{}", rows[row].to_bits());
    let text = format!(
        "row:{component}\tnote\tcolour\tmass\n\
         {}\t\tred\t5\n\
         {}\tx\t\t\n\
         {}\tn2\t\t9\n\
         {}\tagain\t\t7\n\
         \n\
         {}\tkept\n\
         \tlost\t\t1\n\
         {}\tkept\t\t3\t\textra\n",
        id(0),
        id(1),
        id(2),
        id(0),
        id(3),
        id(3),
    );
    let before = depth(&world);
    let report = import_tsv(&mut world, &text).expect("import");
    assert_adds_up(&report);
    assert_eq!(
        problems(&report),
        [
            (1, "colour", "skipped", "bulk_edit_unknown_column", 7),
            (3, "note", "skipped", "bulk_edit_no_component", 1),
            (4, "mass", "failed", "bulk_edit_feed_owned", 1),
            (5, "-", "failed", "bulk_edit_duplicate_row", 2),
            (7, "mass", "skipped", "bulk_edit_blank_cell", 1),
            (8, "-", "failed", "bulk_edit_unknown_row", 2),
            (9, "-", "skipped", "bulk_edit_unknown_column", 1),
            (9, "-", "failed", "bulk_edit_duplicate_row", 2),
        ]
    );
    // A blank cell empties a string field; the row's other cell is written too.
    let first = world.get::<Crate>(rows[0]).expect("crate");
    assert_eq!((first.mass, first.note.as_str()), (5.0, ""));
    assert_eq!(world.get::<Crate>(rows[2]).expect("crate").mass, 2.0);
    assert_eq!(world.get::<Crate>(rows[3]).expect("crate").note, "kept");
    assert_eq!(depth(&world), before + 1);
}

#[test]
fn rows_hidden_by_the_filter_are_not_exported_but_can_be_imported() {
    let mut world = world();
    let rows = crates(&mut world, 3);
    open(&mut world, &rows);
    let all = export_tsv(&mut world, Some(&["note".to_owned()])).expect("export");
    let set_filter = |world: &mut World, text: &str| {
        let mut panel = world.resource_mut::<BulkEdit>();
        panel.grid.as_mut().expect("grid").filter = text.to_owned();
    };
    set_filter(&mut world, "n1");
    let some = export_tsv(&mut world, None).expect("export");
    assert_eq!(some.lines().count(), 2, "{some}");
    let report = import_tsv(&mut world, &all.replace("n2", "moved")).expect("import");
    assert_eq!((report.applied, report.unchanged), (1, 2), "{report:?}");
    assert_eq!(world.get::<Crate>(rows[2]).expect("crate").note, "moved");
}

#[test]
fn asset_rows_round_trip_and_import_as_one_undo_step() {
    let root = regia_test_utils::unique_temp_dir("bulk_edit_exchange");
    let folder = root.join("assets/recipes");
    std::fs::create_dir_all(&folder).expect("dir");
    let kind = std::any::type_name::<Recipe>();
    for (name, count) in [("a", 1), ("b", 2)] {
        let text = format!(
            "DataAsset(format_version: 1, type: \"{kind}\", value: (count: {count}, label: \"{name}\"))\n"
        );
        std::fs::write(folder.join(format!("{name}.data.ron")), text).expect("write");
    }
    let mut world = world();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    edit_assets_in_grid(&mut world, &root, "assets/recipes/a.data.ron");
    let text = export_tsv(&mut world, None).expect("export");
    assert!(
        text.contains("assets/recipes/b.data.ron\tb.data.ron\t2\tb\n"),
        "{text}"
    );
    let same = import_tsv(&mut world, &text).expect("import");
    assert_eq!((same.cells, same.unchanged), (4, 4), "{same:?}");
    assert_eq!(depth(&world), 0);

    let edited = text
        .replace("\t1\ta\n", "\t-4\tfirst\n")
        .replace("\t2\tb\n", "\t20\tsecond\n");
    let report = import_tsv(&mut world, &edited).expect("import");
    assert_adds_up(&report);
    assert_eq!((report.applied, report.failed), (3, 1), "{report:?}");
    assert_eq!(
        problems(&report),
        [(2, "count", "failed", "bulk_edit_bad_value", 1)]
    );
    assert_eq!((depth(&world), report.undo_depth), (1, 1));
    let now = export_tsv(&mut world, None).expect("export");
    assert!(
        now.contains("\t1\tfirst\n") && now.contains("\t20\tsecond\n"),
        "{now}"
    );
    assert!(crate::command::undo_world(&mut world));
    assert_eq!(export_tsv(&mut world, None).expect("export"), text);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn files_in_the_encodings_of_spreadsheets_are_read() {
    let text = "row:X\tnote\r\nid:1\tgrün\r\n";
    let units: Vec<u16> = text.encode_utf16().collect();
    let little: Vec<u8> = [0xff, 0xfe]
        .into_iter()
        .chain(units.iter().flat_map(|u| u.to_le_bytes()))
        .collect();
    let big: Vec<u8> = [0xfe, 0xff]
        .into_iter()
        .chain(units.iter().flat_map(|u| u.to_be_bytes()))
        .collect();
    for bytes in [text.as_bytes(), &little, &big] {
        assert_eq!(decode_text(bytes).expect("text"), text);
    }
    // Latin-1, and UTF-16 cut in the middle of a unit.
    for bytes in [&b"gr\xfcn"[..], &little[..little.len() - 1]] {
        assert_eq!(
            decode_text(bytes).expect_err("refused").code,
            "bulk_edit_bad_encoding"
        );
    }
}

#[test]
fn the_panel_imports_a_file_and_lists_what_it_did_not_write() {
    let root = regia_test_utils::unique_temp_dir("bulk_edit_exchange_file");
    let file = root.join("grid.tsv");
    let mut world = world();
    let rows = crates(&mut world, 2);
    open(&mut world, &rows);
    let mut panel = world.remove_resource::<BulkEdit>().expect("panel");
    let mut grid = panel.grid.take().expect("grid");
    assert_eq!(export_file(&world, &mut grid, &file).expect("export"), 2);
    let text = std::fs::read_to_string(&file).expect("read");
    std::fs::write(&file, text.replace("0.0\tfalse", "heavy\ttrue")).expect("write");
    let result = import_file(&mut world, &mut grid, &file);
    show_import(&mut panel, result);
    assert_eq!(
        panel.status,
        "Imported 6 cells: 1 applied, 4 unchanged, 0 skipped, 1 failed"
    );
    assert!(world.get::<Crate>(rows[0]).expect("crate").sealed);
    panel.grid = Some(grid);
    world.insert_resource(panel);

    let ctx = egui::Context::default();
    let draw = |world: &mut World| {
        frame(&ctx, [1400.0, 900.0], vec![], |ui| {
            egui::CentralPanel::default().show(ui, |ui| bulk_edit_panel(ui, world));
        })
    };
    draw(&mut world);
    let update = draw(&mut world);
    for name in ["Export…", "Import…", "Not imported: 1", "Dismiss"] {
        assert!(named(&update, name), "{name} is drawn");
    }
    show_import(
        &mut world.resource_mut::<BulkEdit>(),
        Err(err("bulk_edit_file", "cannot read it")),
    );
    let update = draw(&mut world);
    assert!(!named(&update, "Dismiss"), "a new import replaces the list");
    let _ = std::fs::remove_dir_all(&root);
}
