// SPDX-License-Identifier: MPL-2.0
//! Side-by-side aligned comparison of two pinned Inspector windows (INS-15, ADR-13690).
//!
//! When two pinned Inspector windows are open, toggling **Compare** on either window puts the pair
//! into aligned comparison mode:
//! - Both windows draw the union of the two entities' components in the same sorted order, with
//!   shared expand/collapse state.
//! - A component present on only one entity still gets a matching section and placeholder rows
//!   (`—`) on the other side, so every component after it starts at the same vertical position.
//! - Matching fields line up row-for-row across both windows: each side measures its natural row
//!   height and reserves the pair's maximum height, and vertical scroll offsets stay synchronized.
//! - Differing values stand out with theme-token highlight fills, left accent bars, and non-color
//!   markers (`≠`, `+`, `—`). **Differences only** hides identical rows and components.
//! - Live editing in either compared window still records one undo step on the editor's single
//!   global `UndoStack`. Compare state itself (active pair, collapse state, filter, scroll,
//!   measured heights) is view state: never on the undo stack, never saved with the layout.

use std::collections::{BTreeMap, BTreeSet};

use glam::{
    BVec2, BVec3, BVec4, DVec2, DVec3, DVec4, IVec2, IVec3, IVec4, Quat, UVec2, UVec3, UVec4, Vec2, Vec3,
    Vec3A, Vec4,
};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::attrs::EditorAttrs;
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{
    AppTypeRegistry, PartialReflect, ReflectComponent, ReflectPath, ReflectRef, TypeInfo, TypePath,
    TypeRegistry,
};
use regia_scene::entity_data::{EntityMetadata, MetadataValue};
use serde_json::{Value, json};

use super::impls::{InspectorEguiImpl, InspectorImpls};
use super::options::FieldOptions;
use super::pinned::{self, PinnedInspectors};
use super::reflect_ui::{Change, InspectorContext, InspectorUi};

/// Maximum recursion depth when flattening nested structs into aligned comparison rows.
const MAX_COMPARE_DEPTH: usize = 8;

/// Maximum aligned rows extracted from one component, keeping per-frame work bounded.
const MAX_ROWS_PER_COMPONENT: usize = 512;

/// Maximum cached row heights kept in [`InspectorCompare`].
const MAX_CACHED_ROW_HEIGHTS: usize = 2048;

/// Component tolerance for comparing unit quaternions (sign-invariant: `q == -q`).
const QUAT_EPS: f32 = 1e-5;

/// Euler degree tolerance when identifying differing rotation axes.
const EULER_EPS: f32 = 0.01;

/// Maximum characters kept in a formatted comparison display value.
const MAX_DISPLAY_CHARS: usize = 160;

/// Synthetic component key for the entity metadata section.
const METADATA_SECTION_ID: &str = "regia_scene::entity_data::EntityMetadata";

/// Which side(s) of a compared pair carry a component section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparePresence {
    /// Both entities have the component.
    Both,
    /// Only the left entity has the component.
    OnlyLeft,
    /// Only the right entity has the component.
    OnlyRight,
}

impl ComparePresence {
    /// Wire representation for agent responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::OnlyLeft => "only_left",
            Self::OnlyRight => "only_right",
        }
    }
}

/// Comparison verdict for one aligned row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDiffStatus {
    /// Both entities have the field and their values match.
    Same,
    /// Both entities have the field and their values differ.
    Different,
    /// Only the left entity has this field (or component).
    OnlyLeft,
    /// Only the right entity has this field (or component).
    OnlyRight,
}

impl RowDiffStatus {
    /// Wire representation for agent responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Different => "different",
            Self::OnlyLeft => "only_left",
            Self::OnlyRight => "only_right",
        }
    }

    /// Whether this row represents a difference between the two entities.
    #[must_use]
    pub const fn differs(self) -> bool {
        !matches!(self, Self::Same)
    }
}

/// One aligned field row inside a [`CompareSection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareRow {
    /// Reflect path inside the component (`""` for a whole-component leaf), or the metadata key.
    pub path: String,
    /// Human-readable label shown in the left column of both windows.
    pub label: String,
    /// Optional `@Category` group name, kept so category order matches the Inspector.
    pub category: Option<String>,
    /// Comparison verdict for this row.
    pub status: RowDiffStatus,
    /// Formatted value on the left entity (`None` when absent on left).
    pub left_display: Option<String>,
    /// Formatted value on the right entity (`None` when absent on right).
    pub right_display: Option<String>,
    /// Individual differing lanes (`x`, `y`, `z`, `rx`, `ry`, `rz`, `[0]`, ...) for vector,
    /// rotation, or color rows.
    pub differing_lanes: Vec<String>,
    /// Whether this row is read-only (`@ReadOnly` or `@Hidden` in raw view).
    pub read_only: bool,
    /// Whether this row is hidden (`@Hidden`, only emitted in raw view).
    pub hidden: bool,
}

/// One aligned component (or metadata) section inside a [`CompareReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareSection {
    /// Full component type path (or [`EntityMetadata`] type path for metadata).
    pub component: String,
    /// Short display name of the component.
    pub name: String,
    /// Which side(s) have this component.
    pub presence: ComparePresence,
    /// Whether any row in this section differs (or presence is asymmetric).
    pub has_differences: bool,
    /// Whether this section represents free-form entity metadata rather than a reflected component.
    pub is_metadata: bool,
    /// Whether this component is structural (only included in raw view).
    pub structural: bool,
    /// Aligned rows in deterministic display order.
    pub rows: Vec<CompareRow>,
}

/// Complete aligned comparison between two entities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareReport {
    /// Left entity.
    pub left: Entity,
    /// Right entity.
    pub right: Entity,
    /// Total differing rows across all sections (unfiltered).
    pub difference_count: usize,
    /// Total aligned rows across all sections (unfiltered).
    pub total_row_count: usize,
    /// Aligned component and metadata sections in deterministic order.
    pub sections: Vec<CompareSection>,
}

/// Active comparison state shared across pinned Inspector windows (INS-15, ADR-13690).
///
/// View state: not on the undo stack, not saved with the layout.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct InspectorCompare {
    /// The active compared pair `(left, right)`, both live open pinned Inspectors.
    pub pair: Option<(Entity, Entity)>,
    /// When `true`, hide identical rows and components that have no differences.
    pub diffs_only: bool,
    /// Component type paths collapsed while comparing (shared across both windows).
    pub collapsed_components: BTreeSet<String>,
    /// Shared vertical scroll offset (points) synchronized across both compared windows.
    pub scroll_y: f32,
    /// Most recent vertical scroll offset observed on `[left, right]` so programmatic sync does
    /// not fight user scrolling.
    last_seen_scroll: [f32; 2],
    /// Most recent natural row height (points) measured on `[left, right]` per row key.
    row_heights: BTreeMap<String, [f32; 2]>,
    /// Most recent natural header height (points) above the scroll area on `[left, right]`.
    header_heights: [f32; 2],
}

impl InspectorCompare {
    /// Which side (`0` = left, `1` = right) `entity` occupies in the active comparison.
    #[must_use]
    pub fn side_of(&self, entity: Entity) -> Option<usize> {
        let (left, right) = self.pair?;
        if entity == left {
            Some(0)
        } else if entity == right {
            Some(1)
        } else {
            None
        }
    }

    /// The partner entity of `entity` in the active comparison, if `entity` is being compared.
    #[must_use]
    pub fn partner_of(&self, entity: Entity) -> Option<Entity> {
        let (left, right) = self.pair?;
        if entity == left {
            Some(right)
        } else if entity == right {
            Some(left)
        } else {
            None
        }
    }

    /// Whether `entity` is one of the two compared pinned Inspectors.
    #[must_use]
    pub fn contains(&self, entity: Entity) -> bool {
        self.side_of(entity).is_some()
    }

    /// Clears the active pair and its transient layout measurements.
    pub fn clear(&mut self) {
        self.pair = None;
        self.scroll_y = 0.0;
        self.last_seen_scroll = [0.0, 0.0];
        self.row_heights.clear();
        self.header_heights = [0.0, 0.0];
    }

    /// Synchronized minimum height (points) for `row_key`: the larger of both sides' natural
    /// heights.
    #[must_use]
    pub fn synced_row_height(&self, row_key: &str) -> f32 {
        self.row_heights
            .get(row_key)
            .map_or(0.0, |[left, right]| left.max(*right))
    }

    /// Records the natural height (points) measured for `row_key` on `side` (`0` or `1`).
    /// Returns `true` when the synchronized maximum changed (the partner needs a repaint).
    fn record_row_height(&mut self, row_key: &str, side: usize, height: f32) -> bool {
        if !height.is_finite() || height <= 0.0 || side > 1 {
            return false;
        }
        let before = self.synced_row_height(row_key);
        if !self.row_heights.contains_key(row_key) && self.row_heights.len() >= MAX_CACHED_ROW_HEIGHTS {
            self.row_heights.clear();
        }
        let entry = self.row_heights.entry(row_key.to_owned()).or_insert([0.0, 0.0]);
        entry[side] = height;
        let after = entry[0].max(entry[1]);
        (after - before).abs() > 0.25
    }

    /// Synchronized minimum height (points) for the header block above the scroll area.
    #[must_use]
    fn synced_header_height(&self) -> f32 {
        self.header_heights[0].max(self.header_heights[1])
    }

    /// Records the natural header height on `side` (`0` or `1`); returns `true` when the
    /// synchronized height changed.
    fn record_header_height(&mut self, side: usize, height: f32) -> bool {
        if !height.is_finite() || height <= 0.0 || side > 1 {
            return false;
        }
        let before = self.synced_header_height();
        self.header_heights[side] = height;
        let after = self.synced_header_height();
        (after - before).abs() > 0.25
    }
}

/// Drops the active comparison if either compared entity was despawned or its pinned Inspector
/// window was closed.
pub fn prune(world: &mut World) {
    let pair = world
        .get_resource::<InspectorCompare>()
        .and_then(|compare| compare.pair);
    let Some((left, right)) = pair else {
        return;
    };
    let both_live = left != right && world.get_entity(left).is_ok() && world.get_entity(right).is_ok();
    let both_open = world
        .get_resource::<PinnedInspectors>()
        .is_some_and(|pinned| pinned.windows.contains(&left) && pinned.windows.contains(&right));
    if (!both_live || !both_open)
        && let Some(mut compare) = world.get_resource_mut::<InspectorCompare>()
    {
        compare.clear();
    }
}

/// Starts comparing `left` and `right`, opening their pinned Inspector windows if closed.
/// Returns `false` if `left == right` or either entity does not exist.
pub fn start_compare(world: &mut World, left: Entity, right: Entity) -> bool {
    if left == right || world.get_entity(left).is_err() || world.get_entity(right).is_err() {
        return false;
    }
    pinned::open_pinned(world, left);
    pinned::open_pinned(world, right);
    let mut compare = world.get_resource_or_insert_with(InspectorCompare::default);
    if compare.pair != Some((left, right)) {
        compare.clear();
        compare.pair = Some((left, right));
    }
    true
}

/// Stops any active pinned Inspector comparison (leaving the pinned windows open).
pub fn stop_compare(world: &mut World) {
    if let Some(mut compare) = world.get_resource_mut::<InspectorCompare>() {
        compare.clear();
    }
}

/// Toggles comparison from pinned window `entity`:
/// - If `entity` is already part of the active comparison, turns comparison off.
/// - Otherwise pairs `entity` with the first other live open pinned Inspector (preserving open
///   order for left/right stability). Returns whether comparison is now active.
pub fn toggle_compare_for(world: &mut World, entity: Entity) -> bool {
    let windows = pinned::live_pinned(world);
    prune(world);
    if world
        .get_resource::<InspectorCompare>()
        .is_some_and(|compare| compare.contains(entity))
    {
        stop_compare(world);
        return false;
    }
    let Some(other) = windows.iter().copied().find(|candidate| *candidate != entity) else {
        return false;
    };
    let entity_pos = windows.iter().position(|w| *w == entity).unwrap_or(0);
    let other_pos = windows.iter().position(|w| *w == other).unwrap_or(1);
    let (left, right) = if entity_pos <= other_pos {
        (entity, other)
    } else {
        (other, entity)
    };
    start_compare(world, left, right)
}

/// Changes the comparison partner of `entity` to `partner` while keeping `entity` on its current
/// side when already comparing. Returns `false` if `entity == partner` or either entity is gone.
pub fn set_partner(world: &mut World, entity: Entity, partner: Entity) -> bool {
    if entity == partner || world.get_entity(entity).is_err() || world.get_entity(partner).is_err() {
        return false;
    }
    let side = world
        .get_resource::<InspectorCompare>()
        .and_then(|compare| compare.side_of(entity));
    let (left, right) = match side {
        Some(1) => (partner, entity),
        _ => (entity, partner),
    };
    start_compare(world, left, right)
}

/// Builds the complete aligned comparison report for `left` and `right`.
#[must_use]
pub fn build_report(world: &World, left: Entity, right: Entity, raw: bool) -> CompareReport {
    let _span = tracing::trace_span!(target: "regia_editor", "inspector_compare_report").entered();
    let Some(registry_arc) = world.get_resource::<AppTypeRegistry>() else {
        return CompareReport {
            left,
            right,
            difference_count: 0,
            total_row_count: 0,
            sections: Vec::new(),
        };
    };
    let registry = registry_arc.read();
    let left_comps = super::component_names(world, &registry, left);
    let right_comps = super::component_names(world, &registry, right);

    let mut union: BTreeMap<String, (String, bool, bool)> = BTreeMap::new();
    for (short, full) in left_comps {
        union
            .entry(full)
            .and_modify(|entry| entry.1 = true)
            .or_insert((short, true, false));
    }
    for (short, full) in right_comps {
        union
            .entry(full)
            .and_modify(|entry| entry.2 = true)
            .or_insert((short, false, true));
    }

    let mut ordered: Vec<(String, String, bool, bool)> = union
        .into_iter()
        .map(|(full, (short, has_l, has_r))| (short, full, has_l, has_r))
        .collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut sections = Vec::new();
    let mut difference_count = 0usize;
    let mut total_row_count = 0usize;
    let metadata_path = <EntityMetadata as TypePath>::type_path();

    for (short, full, has_l, has_r) in ordered {
        if full == metadata_path {
            continue;
        }
        let structural = super::is_structural(&full);
        if structural && !raw {
            continue;
        }
        let Some(registration) = registry.get_with_type_path(&full) else {
            continue;
        };
        let Some(reflect_comp) = registration.data::<ReflectComponent>() else {
            continue;
        };
        let left_val = if has_l {
            world
                .get_entity(left)
                .ok()
                .and_then(|e| reflect_comp.reflect(e))
                .map(|r| r.as_partial_reflect())
        } else {
            None
        };
        let right_val = if has_r {
            world
                .get_entity(right)
                .ok()
                .and_then(|e| reflect_comp.reflect(e))
                .map(|r| r.as_partial_reflect())
        } else {
            None
        };
        let presence = match (left_val.is_some(), right_val.is_some()) {
            (true, true) => ComparePresence::Both,
            (true, false) => ComparePresence::OnlyLeft,
            (false, true) => ComparePresence::OnlyRight,
            (false, false) => continue,
        };
        let mut rows = Vec::new();
        collect_component_rows(&registry, &full, &short, left_val, right_val, raw, &mut rows);
        let section_diffs = rows.iter().filter(|row| row.status.differs()).count();
        let has_differences = presence != ComparePresence::Both || section_diffs > 0;
        difference_count += if presence != ComparePresence::Both && section_diffs == 0 {
            1
        } else {
            section_diffs
        };
        total_row_count += rows.len();
        sections.push(CompareSection {
            component: full,
            name: short,
            presence,
            has_differences,
            is_metadata: false,
            structural,
            rows,
        });
    }

    if let Some(meta_section) = build_metadata_section(world, left, right) {
        difference_count += meta_section
            .rows
            .iter()
            .filter(|row| row.status.differs())
            .count();
        total_row_count += meta_section.rows.len();
        sections.push(meta_section);
    }

    CompareReport {
        left,
        right,
        difference_count,
        total_row_count,
        sections,
    }
}

/// Builds the aligned Metadata section when either entity has free-form [`EntityMetadata`] entries.
fn build_metadata_section(world: &World, left: Entity, right: Entity) -> Option<CompareSection> {
    let left_entries = super::metadata::entries(world, left);
    let right_entries = super::metadata::entries(world, right);
    if left_entries.is_empty() && right_entries.is_empty() {
        return None;
    }
    let left_map: BTreeMap<&str, &MetadataValue> = left_entries
        .iter()
        .map(|entry| (entry.key.as_str(), &entry.value))
        .collect();
    let right_map: BTreeMap<&str, &MetadataValue> = right_entries
        .iter()
        .map(|entry| (entry.key.as_str(), &entry.value))
        .collect();
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    keys.extend(left_map.keys().copied());
    keys.extend(right_map.keys().copied());

    let presence = match (!left_entries.is_empty(), !right_entries.is_empty()) {
        (true, true) => ComparePresence::Both,
        (true, false) => ComparePresence::OnlyLeft,
        (false, true) => ComparePresence::OnlyRight,
        (false, false) => return None,
    };

    let mut rows = Vec::with_capacity(keys.len());
    for key in keys {
        let l = left_map.get(key).copied();
        let r = right_map.get(key).copied();
        let status = match (l, r) {
            (Some(lv), Some(rv)) => {
                if lv == rv {
                    RowDiffStatus::Same
                } else {
                    RowDiffStatus::Different
                }
            }
            (Some(_), None) => RowDiffStatus::OnlyLeft,
            (None, Some(_)) => RowDiffStatus::OnlyRight,
            (None, None) => continue,
        };
        rows.push(CompareRow {
            path: key.to_owned(),
            label: key.to_owned(),
            category: None,
            status,
            left_display: l.map(format_metadata_value),
            right_display: r.map(format_metadata_value),
            differing_lanes: Vec::new(),
            read_only: true,
            hidden: false,
        });
    }
    let has_differences = presence != ComparePresence::Both || rows.iter().any(|row| row.status.differs());
    Some(CompareSection {
        component: METADATA_SECTION_ID.to_owned(),
        name: "Metadata".to_owned(),
        presence,
        has_differences,
        is_metadata: true,
        structural: false,
        rows,
    })
}

fn format_metadata_value(value: &MetadataValue) -> String {
    match value {
        MetadataValue::Bool(v) => v.to_string(),
        MetadataValue::Int(v) => v.to_string(),
        MetadataValue::Float(v) => format_f64(*v),
        MetadataValue::Text(v) => v.clone(),
        MetadataValue::Vec3(v) => format!(
            "({}, {}, {})",
            format_f32(v[0]),
            format_f32(v[1]),
            format_f32(v[2])
        ),
    }
}

/// Whether `value` is drawn as a single leaf row rather than flattened into nested child rows.
fn is_leaf_value(registry: &TypeRegistry, value: &dyn PartialReflect) -> bool {
    if let Some(info) = value.get_represented_type_info() {
        let id = info.type_id();
        if InspectorImpls::global().get(id).is_some()
            || registry.get_type_data::<InspectorEguiImpl>(id).is_some()
        {
            return true;
        }
    }
    if value.try_downcast_ref::<[f32; 3]>().is_some() || value.try_downcast_ref::<[f32; 4]>().is_some() {
        return true;
    }
    !matches!(
        value.reflect_ref(),
        ReflectRef::Struct(_) | ReflectRef::TupleStruct(_) | ReflectRef::Tuple(_)
    )
}

/// Shared context while walking reflected values into aligned comparison rows.
struct CollectCtx<'a> {
    registry: &'a TypeRegistry,
    raw: bool,
}

/// Extracts aligned rows for one component from `left` and/or `right`.
fn collect_component_rows(
    registry: &TypeRegistry,
    _component: &str,
    short: &str,
    left: Option<&dyn PartialReflect>,
    right: Option<&dyn PartialReflect>,
    raw: bool,
    out: &mut Vec<CompareRow>,
) {
    let Some(sample) = left.or(right) else {
        return;
    };
    // A single-field tuple struct (such as `Name`) or leaf component draws as one aligned row.
    if is_leaf_value(registry, sample)
        || matches!(sample.reflect_ref(), ReflectRef::TupleStruct(t) if t.field_len() == 1)
    {
        let (status, differing_lanes) = compare_values(registry, left, right);
        out.push(CompareRow {
            path: String::new(),
            label: short.to_owned(),
            category: None,
            status,
            left_display: left.map(|v| format_value(registry, v)),
            right_display: right.map(|v| format_value(registry, v)),
            differing_lanes,
            read_only: false,
            hidden: false,
        });
        return;
    }
    let ctx = CollectCtx { registry, raw };
    collect_nested_rows(&ctx, left, right, "", None, 0, out);
}

fn collect_nested_rows(
    ctx: &CollectCtx<'_>,
    left: Option<&dyn PartialReflect>,
    right: Option<&dyn PartialReflect>,
    prefix: &str,
    inherited_category: Option<&str>,
    depth: usize,
    out: &mut Vec<CompareRow>,
) {
    if out.len() >= MAX_ROWS_PER_COMPONENT {
        return;
    }
    let Some(sample) = left.or(right) else {
        return;
    };
    if depth >= MAX_COMPARE_DEPTH || is_leaf_value(ctx.registry, sample) {
        let (status, differing_lanes) = compare_values(ctx.registry, left, right);
        let label = prefix.rsplit('.').next().unwrap_or(prefix).to_owned();
        out.push(CompareRow {
            path: prefix.to_owned(),
            label,
            category: inherited_category.map(str::to_owned),
            status,
            left_display: left.map(|v| format_value(ctx.registry, v)),
            right_display: right.map(|v| format_value(ctx.registry, v)),
            differing_lanes,
            read_only: false,
            hidden: false,
        });
        return;
    }

    match sample.reflect_ref() {
        ReflectRef::Struct(sample_struct) => {
            let Some(TypeInfo::Struct(info)) = sample.get_represented_type_info() else {
                // Dynamic struct without static StructInfo: iterate fields in order.
                for index in 0..sample_struct.field_len() {
                    if out.len() >= MAX_ROWS_PER_COMPONENT {
                        return;
                    }
                    let Some(name) = sample_struct.name_at(index) else {
                        continue;
                    };
                    let path = join_path(prefix, name);
                    let lf = left.and_then(|v| match v.reflect_ref() {
                        ReflectRef::Struct(s) => s.field(name),
                        _ => None,
                    });
                    let rf = right.and_then(|v| match v.reflect_ref() {
                        ReflectRef::Struct(s) => s.field(name),
                        _ => None,
                    });
                    emit_field_row(
                        ctx,
                        FieldMeta {
                            path: &path,
                            display_label: name,
                            category: inherited_category,
                            attrs: &EditorAttrs::default(),
                        },
                        (lf, rf),
                        depth,
                        out,
                    );
                }
                return;
            };
            let attrs: Vec<EditorAttrs> = info
                .iter()
                .map(|field| EditorAttrs::from_custom(field.custom_attributes()))
                .collect();
            let categories: Vec<Option<&'static str>> = attrs.iter().map(|a| a.category).collect();
            for (category, indices) in super::categories::group_fields(&categories) {
                let effective_cat = category.or(inherited_category);
                for index in indices {
                    if out.len() >= MAX_ROWS_PER_COMPONENT {
                        return;
                    }
                    let (Some(field_info), Some(field_attrs)) = (info.field_at(index), attrs.get(index))
                    else {
                        continue;
                    };
                    if field_attrs.button.is_some() {
                        continue;
                    }
                    if field_attrs.hidden && !ctx.raw {
                        continue;
                    }
                    let name = field_info.name();
                    let path = join_path(prefix, name);
                    let lf = left.and_then(|v| match v.reflect_ref() {
                        ReflectRef::Struct(s) => s.field(name),
                        _ => None,
                    });
                    let rf = right.and_then(|v| match v.reflect_ref() {
                        ReflectRef::Struct(s) => s.field(name),
                        _ => None,
                    });
                    let display_label = field_attrs.display_name.unwrap_or(name);
                    emit_field_row(
                        ctx,
                        FieldMeta {
                            path: &path,
                            display_label,
                            category: effective_cat,
                            attrs: field_attrs,
                        },
                        (lf, rf),
                        depth,
                        out,
                    );
                }
            }
        }
        ReflectRef::TupleStruct(sample_tuple) => {
            for index in 0..sample_tuple.field_len() {
                if out.len() >= MAX_ROWS_PER_COMPONENT {
                    return;
                }
                let seg = index.to_string();
                let path = join_path(prefix, &seg);
                let lf = left.and_then(|v| match v.reflect_ref() {
                    ReflectRef::TupleStruct(t) => t.field(index),
                    _ => None,
                });
                let rf = right.and_then(|v| match v.reflect_ref() {
                    ReflectRef::TupleStruct(t) => t.field(index),
                    _ => None,
                });
                emit_field_row(
                    ctx,
                    FieldMeta {
                        path: &path,
                        display_label: &seg,
                        category: inherited_category,
                        attrs: &EditorAttrs::default(),
                    },
                    (lf, rf),
                    depth,
                    out,
                );
            }
        }
        ReflectRef::Tuple(sample_tuple) => {
            for index in 0..sample_tuple.field_len() {
                if out.len() >= MAX_ROWS_PER_COMPONENT {
                    return;
                }
                let seg = index.to_string();
                let path = join_path(prefix, &seg);
                let lf = left.and_then(|v| match v.reflect_ref() {
                    ReflectRef::Tuple(t) => t.field(index),
                    _ => None,
                });
                let rf = right.and_then(|v| match v.reflect_ref() {
                    ReflectRef::Tuple(t) => t.field(index),
                    _ => None,
                });
                emit_field_row(
                    ctx,
                    FieldMeta {
                        path: &path,
                        display_label: &seg,
                        category: inherited_category,
                        attrs: &EditorAttrs::default(),
                    },
                    (lf, rf),
                    depth,
                    out,
                );
            }
        }
        _ => {
            let (status, differing_lanes) = compare_values(ctx.registry, left, right);
            let label = prefix.rsplit('.').next().unwrap_or(prefix).to_owned();
            out.push(CompareRow {
                path: prefix.to_owned(),
                label,
                category: inherited_category.map(str::to_owned),
                status,
                left_display: left.map(|v| format_value(ctx.registry, v)),
                right_display: right.map(|v| format_value(ctx.registry, v)),
                differing_lanes,
                read_only: false,
                hidden: false,
            });
        }
    }
}

struct FieldMeta<'a> {
    path: &'a str,
    display_label: &'a str,
    category: Option<&'a str>,
    attrs: &'a EditorAttrs,
}

fn emit_field_row(
    ctx: &CollectCtx<'_>,
    meta: FieldMeta<'_>,
    values: (Option<&dyn PartialReflect>, Option<&dyn PartialReflect>),
    depth: usize,
    out: &mut Vec<CompareRow>,
) {
    let (left, right) = values;
    let Some(sample) = left.or(right) else {
        return;
    };
    let should_descend = depth + 1 < MAX_COMPARE_DEPTH
        && !is_leaf_value(ctx.registry, sample)
        && !meta.attrs.toggle
        && !matches!(sample.reflect_ref(), ReflectRef::TupleStruct(t) if t.field_len() == 1);
    if should_descend {
        collect_nested_rows(ctx, left, right, meta.path, meta.category, depth + 1, out);
        return;
    }
    let (status, differing_lanes) = compare_values(ctx.registry, left, right);
    let label = if depth == 0 {
        meta.display_label.to_owned()
    } else if let Some((parent, _)) = meta.path.rsplit_once('.') {
        format!("{parent}.{}", meta.display_label)
    } else {
        meta.display_label.to_owned()
    };
    out.push(CompareRow {
        path: meta.path.to_owned(),
        label,
        category: meta.category.map(str::to_owned),
        status,
        left_display: left.map(|v| format_value(ctx.registry, v)),
        right_display: right.map(|v| format_value(ctx.registry, v)),
        differing_lanes,
        read_only: meta.attrs.read_only || meta.attrs.hidden,
        hidden: meta.attrs.hidden,
    });
}

fn join_path(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_owned()
    } else {
        format!("{prefix}.{segment}")
    }
}

/// Compares two optional reflected values, returning the diff status and any differing sub-lanes.
fn compare_values(
    registry: &TypeRegistry,
    left: Option<&dyn PartialReflect>,
    right: Option<&dyn PartialReflect>,
) -> (RowDiffStatus, Vec<String>) {
    match (left, right) {
        (Some(l), Some(r)) => {
            let (equal, lanes) = values_equal(registry, l, r, 0);
            if equal {
                (RowDiffStatus::Same, Vec::new())
            } else {
                (RowDiffStatus::Different, lanes)
            }
        }
        (Some(_), None) => (RowDiffStatus::OnlyLeft, Vec::new()),
        (None, Some(_)) => (RowDiffStatus::OnlyRight, Vec::new()),
        (None, None) => (RowDiffStatus::Same, Vec::new()),
    }
}

/// Deep equality check for two reflected values, handling quaternion sign-invariance (`q == -q`),
/// per-lane vector/color diffs, NaN floats, and RON fallback for types without `reflect_partial_eq`.
fn values_equal(
    registry: &TypeRegistry,
    left: &dyn PartialReflect,
    right: &dyn PartialReflect,
    depth: usize,
) -> (bool, Vec<String>) {
    if let (Some(a), Some(b)) = (left.try_downcast_ref::<Quat>(), right.try_downcast_ref::<Quat>()) {
        if a.abs_diff_eq(*b, QUAT_EPS) || a.abs_diff_eq(-*b, QUAT_EPS) {
            return (true, Vec::new());
        }
        let ea = super::quat_to_euler_deg(a);
        let eb = super::quat_to_euler_deg(b);
        let mut lanes = Vec::new();
        for (i, lane) in ["rx", "ry", "rz"].iter().enumerate() {
            if (ea[i] - eb[i]).abs() > EULER_EPS {
                lanes.push((*lane).to_owned());
            }
        }
        return (false, lanes);
    }
    if let (Some(a), Some(b)) = (left.try_downcast_ref::<f32>(), right.try_downcast_ref::<f32>()) {
        return (a == b || (a.is_nan() && b.is_nan()), Vec::new());
    }
    if let (Some(a), Some(b)) = (left.try_downcast_ref::<f64>(), right.try_downcast_ref::<f64>()) {
        return (a == b || (a.is_nan() && b.is_nan()), Vec::new());
    }
    if let (Some(a), Some(b)) = (f64_lanes(left), f64_lanes(right)) {
        if a.len() != b.len() {
            return (false, Vec::new());
        }
        let mut lanes = Vec::new();
        for ((name, av), (_, bv)) in a.iter().zip(b.iter()) {
            if av != bv && !(av.is_nan() && bv.is_nan()) {
                lanes.push((*name).to_owned());
            }
        }
        return (lanes.is_empty(), lanes);
    }
    if let (Some(a), Some(b)) = (bool_lanes(left), bool_lanes(right)) {
        if a.len() != b.len() {
            return (false, Vec::new());
        }
        let mut lanes = Vec::new();
        for ((name, av), (_, bv)) in a.iter().zip(b.iter()) {
            if av != bv {
                lanes.push((*name).to_owned());
            }
        }
        return (lanes.is_empty(), lanes);
    }
    if let (Some(a), Some(b)) = (
        left.try_downcast_ref::<[f32; 3]>(),
        right.try_downcast_ref::<[f32; 3]>(),
    ) {
        let lanes: Vec<String> = a
            .iter()
            .zip(b.iter())
            .enumerate()
            .filter(|(_, (av, bv))| av != bv)
            .map(|(i, _)| format!("[{i}]"))
            .collect();
        return (lanes.is_empty(), lanes);
    }
    if let (Some(a), Some(b)) = (
        left.try_downcast_ref::<[f32; 4]>(),
        right.try_downcast_ref::<[f32; 4]>(),
    ) {
        let lanes: Vec<String> = a
            .iter()
            .zip(b.iter())
            .enumerate()
            .filter(|(_, (av, bv))| av != bv)
            .map(|(i, _)| format!("[{i}]"))
            .collect();
        return (lanes.is_empty(), lanes);
    }
    if depth < MAX_COMPARE_DEPTH {
        match (left.reflect_ref(), right.reflect_ref()) {
            (ReflectRef::Struct(a), ReflectRef::Struct(b)) => {
                if a.field_len() != b.field_len() {
                    return (false, Vec::new());
                }
                for index in 0..a.field_len() {
                    let Some(name) = a.name_at(index) else {
                        continue;
                    };
                    let (Some(av), Some(bv)) = (a.field_at(index), b.field(name)) else {
                        return (false, Vec::new());
                    };
                    if !values_equal(registry, av, bv, depth + 1).0 {
                        return (false, Vec::new());
                    }
                }
                return (true, Vec::new());
            }
            (ReflectRef::TupleStruct(a), ReflectRef::TupleStruct(b)) => {
                if a.field_len() != b.field_len() {
                    return (false, Vec::new());
                }
                for index in 0..a.field_len() {
                    let (Some(av), Some(bv)) = (a.field(index), b.field(index)) else {
                        return (false, Vec::new());
                    };
                    if !values_equal(registry, av, bv, depth + 1).0 {
                        return (false, Vec::new());
                    }
                }
                return (true, Vec::new());
            }
            (ReflectRef::Enum(a), ReflectRef::Enum(b)) => {
                if a.variant_name() != b.variant_name() || a.field_len() != b.field_len() {
                    return (false, Vec::new());
                }
                for index in 0..a.field_len() {
                    let (Some(av), Some(bv)) = (a.field_at(index), b.field_at(index)) else {
                        return (false, Vec::new());
                    };
                    if !values_equal(registry, av, bv, depth + 1).0 {
                        return (false, Vec::new());
                    }
                }
                return (true, Vec::new());
            }
            (ReflectRef::List(a), ReflectRef::List(b)) => {
                if a.len() != b.len() {
                    return (false, Vec::new());
                }
                for index in 0..a.len() {
                    let (Some(av), Some(bv)) = (a.get(index), b.get(index)) else {
                        return (false, Vec::new());
                    };
                    if !values_equal(registry, av, bv, depth + 1).0 {
                        return (false, Vec::new());
                    }
                }
                return (true, Vec::new());
            }
            (ReflectRef::Array(a), ReflectRef::Array(b)) => {
                if a.len() != b.len() {
                    return (false, Vec::new());
                }
                for index in 0..a.len() {
                    let (Some(av), Some(bv)) = (a.get(index), b.get(index)) else {
                        return (false, Vec::new());
                    };
                    if !values_equal(registry, av, bv, depth + 1).0 {
                        return (false, Vec::new());
                    }
                }
                return (true, Vec::new());
            }
            _ => {}
        }
    }
    if let Some(eq) = left.reflect_partial_eq(right) {
        return (eq, Vec::new());
    }
    // Fallback for reflected types without PartialEq: compare compact RON representations.
    match (
        super::clipboard::to_ron(left, registry),
        super::clipboard::to_ron(right, registry),
    ) {
        (Some(a), Some(b)) => (a == b, Vec::new()),
        _ => (false, Vec::new()),
    }
}

fn f64_lanes(value: &dyn PartialReflect) -> Option<Vec<(&'static str, f64)>> {
    if let Some(v) = value.try_downcast_ref::<Vec2>() {
        return Some(vec![("x", f64::from(v.x)), ("y", f64::from(v.y))]);
    }
    if let Some(v) = value.try_downcast_ref::<Vec3>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
        ]);
    }
    if let Some(v) = value.try_downcast_ref::<Vec3A>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
        ]);
    }
    if let Some(v) = value.try_downcast_ref::<Vec4>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
            ("w", f64::from(v.w)),
        ]);
    }
    if let Some(v) = value.try_downcast_ref::<DVec2>() {
        return Some(vec![("x", v.x), ("y", v.y)]);
    }
    if let Some(v) = value.try_downcast_ref::<DVec3>() {
        return Some(vec![("x", v.x), ("y", v.y), ("z", v.z)]);
    }
    if let Some(v) = value.try_downcast_ref::<DVec4>() {
        return Some(vec![("x", v.x), ("y", v.y), ("z", v.z), ("w", v.w)]);
    }
    if let Some(v) = value.try_downcast_ref::<IVec2>() {
        return Some(vec![("x", f64::from(v.x)), ("y", f64::from(v.y))]);
    }
    if let Some(v) = value.try_downcast_ref::<IVec3>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
        ]);
    }
    if let Some(v) = value.try_downcast_ref::<IVec4>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
            ("w", f64::from(v.w)),
        ]);
    }
    if let Some(v) = value.try_downcast_ref::<UVec2>() {
        return Some(vec![("x", f64::from(v.x)), ("y", f64::from(v.y))]);
    }
    if let Some(v) = value.try_downcast_ref::<UVec3>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
        ]);
    }
    if let Some(v) = value.try_downcast_ref::<UVec4>() {
        return Some(vec![
            ("x", f64::from(v.x)),
            ("y", f64::from(v.y)),
            ("z", f64::from(v.z)),
            ("w", f64::from(v.w)),
        ]);
    }
    None
}

fn bool_lanes(value: &dyn PartialReflect) -> Option<Vec<(&'static str, bool)>> {
    if let Some(v) = value.try_downcast_ref::<BVec2>() {
        return Some(vec![("x", v.x), ("y", v.y)]);
    }
    if let Some(v) = value.try_downcast_ref::<BVec3>() {
        return Some(vec![("x", v.x), ("y", v.y), ("z", v.z)]);
    }
    if let Some(v) = value.try_downcast_ref::<BVec4>() {
        return Some(vec![("x", v.x), ("y", v.y), ("z", v.z), ("w", v.w)]);
    }
    None
}

fn format_f32(v: f32) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

fn format_f64(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

fn truncate_display(text: String) -> String {
    if text.chars().count() <= MAX_DISPLAY_CHARS {
        return text;
    }
    let mut out: String = text.chars().take(MAX_DISPLAY_CHARS.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// Concise human-readable summary of a reflected value for agent reports and tooltips.
fn format_value(registry: &TypeRegistry, value: &dyn PartialReflect) -> String {
    if let Some(v) = value.try_downcast_ref::<f32>() {
        return format_f32(*v);
    }
    if let Some(v) = value.try_downcast_ref::<f64>() {
        return format_f64(*v);
    }
    if let Some(v) = value.try_downcast_ref::<bool>() {
        return v.to_string();
    }
    if let Some(v) = value.try_downcast_ref::<String>() {
        return truncate_display(v.clone());
    }
    if let Some(v) = value.try_downcast_ref::<Vec2>() {
        return format!("({}, {})", format_f32(v.x), format_f32(v.y));
    }
    if let Some(v) = value.try_downcast_ref::<Vec3>() {
        return format!("({}, {}, {})", format_f32(v.x), format_f32(v.y), format_f32(v.z));
    }
    if let Some(v) = value.try_downcast_ref::<Vec4>() {
        return format!(
            "({}, {}, {}, {})",
            format_f32(v.x),
            format_f32(v.y),
            format_f32(v.z),
            format_f32(v.w)
        );
    }
    if let Some(q) = value.try_downcast_ref::<Quat>() {
        let e = super::quat_to_euler_deg(q);
        return format!("({:.1}°, {:.1}°, {:.1}°)", e[0], e[1], e[2]);
    }
    if let Some(c) = value.try_downcast_ref::<[f32; 3]>() {
        return format!(
            "({}, {}, {})",
            format_f32(c[0]),
            format_f32(c[1]),
            format_f32(c[2])
        );
    }
    if let Some(c) = value.try_downcast_ref::<[f32; 4]>() {
        return format!(
            "({}, {}, {}, {})",
            format_f32(c[0]),
            format_f32(c[1]),
            format_f32(c[2]),
            format_f32(c[3])
        );
    }
    if let Some(ron) = super::clipboard::to_ron(value, registry) {
        return truncate_display(ron);
    }
    truncate_display(format!("{value:?}"))
}

/// Draws the interior of a pinned Inspector window (both inside-editor floating windows and
/// separate OS windows): the toolbar (OS window toggle, **Compare**, partner picker and
/// **Differences only** while comparing) followed by either the aligned comparison body or the
/// standard entity Inspector.
pub(crate) fn pinned_window_body(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    os_mode: bool,
    is_os_window: bool,
) {
    let _span = tracing::trace_span!(target: "regia_editor", "pinned_inspector_window_body").entered();
    prune(world);
    let open_windows = world
        .get_resource::<PinnedInspectors>()
        .map(|pinned| pinned.windows.clone())
        .unwrap_or_default();
    let compare_side = world
        .get_resource::<InspectorCompare>()
        .and_then(|compare| compare.side_of(entity));
    let partner = world
        .get_resource::<InspectorCompare>()
        .and_then(|compare| compare.partner_of(entity));
    let mut diffs_only = world
        .get_resource::<InspectorCompare>()
        .is_some_and(|compare| compare.diffs_only);

    let report = match (compare_side, partner) {
        (Some(0), Some(right)) => {
            let raw = world
                .get_resource::<super::clipboard::InspectorRawView>()
                .is_some_and(|r| r.0);
            Some(build_report(world, entity, right, raw))
        }
        (Some(1), Some(left)) => {
            let raw = world
                .get_resource::<super::clipboard::InspectorRawView>()
                .is_some_and(|r| r.0);
            Some(build_report(world, left, entity, raw))
        }
        _ => None,
    };

    let synced_header_h = if compare_side.is_some() {
        world
            .get_resource::<InspectorCompare>()
            .map_or(0.0, InspectorCompare::synced_header_height)
    } else {
        0.0
    };

    let header_out = ui.vertical(|ui| {
        if compare_side.is_some() {
            ui.spacing_mut().item_spacing.y = 0.0;
        }
        let header_inner = ui.vertical(|ui| {
            // Toolbar row: OS window toggle + Compare toggle + partner picker + Differences only.
            ui.horizontal_wrapped(|ui| {
                if os_mode {
                    let (label, to_os) = if is_os_window {
                        (
                            tr!(
                                "ed-inspector-move-into-the-editor-window",
                                "Move into the editor window"
                            ),
                            false,
                        )
                    } else {
                        (
                            tr!("ed-inspector-move-to-own-window", "Move to own window"),
                            true,
                        )
                    };
                    if crate::agent_parity::action_button_text(
                        ui,
                        &crate::agent_parity::INSPECTOR_PINNED_OS_WINDOW,
                        label,
                    )
                    .clicked()
                    {
                        pinned::set_os_window(world, entity, to_os);
                    }
                }
                let is_comparing = compare_side.is_some();
                let can_compare = open_windows.len() >= 2 || is_comparing;
                let mut active = is_comparing;
                let spoken = if let Some(other) = partner {
                    let other_name = super::entity_label(world, other);
                    tr!(
                        "ed-inspector-compare-stop-with",
                        "Stop comparing with { $name }",
                        name = other_name
                    )
                } else if can_compare {
                    tr!(
                        "ed-inspector-compare-start",
                        "Compare pinned Inspectors with aligned rows"
                    )
                } else {
                    tr!(
                        "ed-inspector-compare-need-two",
                        "Open a second pinned Inspector to compare"
                    )
                };
                let resp = ui
                    .add_enabled_ui(can_compare, |ui| {
                        crate::agent_parity::action_toggle(
                            ui,
                            &crate::agent_parity::INSPECTOR_PINNED_COMPARE,
                            &mut active,
                        )
                    })
                    .inner;
                let resp = crate::a11y_audit::name(resp, egui::WidgetType::Button, &spoken);
                let resp = resp.on_hover_text(spoken);
                if can_compare && resp.changed() {
                    toggle_compare_for(world, entity);
                }
                if is_comparing && open_windows.len() > 2 {
                    let current_partner = partner
                        .map(|other| super::entity_label(world, other))
                        .unwrap_or_default();
                    let combo_spoken = tr!("ed-inspector-compare-with-picker", "Compare with");
                    let combo = egui::ComboBox::from_id_salt(("pinned_compare_partner", entity.to_bits()))
                        .selected_text(current_partner)
                        .show_ui(ui, |ui| {
                            for candidate in &open_windows {
                                if *candidate == entity {
                                    continue;
                                }
                                let label = super::entity_label(world, *candidate);
                                if crate::agent_parity::action_selectable(
                                    ui,
                                    &crate::agent_parity::INSPECTOR_PINNED_COMPARE,
                                    &label,
                                    partner == Some(*candidate),
                                )
                                .clicked()
                                {
                                    set_partner(world, entity, *candidate);
                                }
                            }
                        });
                    crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, &combo_spoken);
                }
                if is_comparing {
                    let diff_label = tr!("ed-inspector-differences-only", "Differences only");
                    let diff_resp = crate::agent_parity::action_selectable(
                        ui,
                        &crate::agent_parity::INSPECTOR_PINNED_COMPARE,
                        &diff_label,
                        diffs_only,
                    );
                    let diff_tip = tr!(
                        "ed-inspector-differences-only-tip",
                        "Show only rows whose values differ between the two pinned Inspectors"
                    );
                    if crate::a11y_audit::name(diff_resp, egui::WidgetType::Button, &diff_tip)
                        .on_hover_text(diff_tip)
                        .clicked()
                    {
                        diffs_only = !diffs_only;
                        world
                            .get_resource_or_insert_with(InspectorCompare::default)
                            .diffs_only = diffs_only;
                    }
                }
            });

            if let (Some(other), Some(rep)) = (partner, report.as_ref()) {
                let tokens = crate::theme::ui_tokens(ui.ctx());
                let name = super::entity_label(world, entity);
                let other_name = super::entity_label(world, other);
                ui.label(tr!("ed-inspector-entity", "Entity: { $name }", name = name));
                let summary_text = if rep.difference_count == 0 {
                    tr!(
                        "ed-inspector-compare-no-differences",
                        "Comparing with { $other } · No differences",
                        other = other_name
                    )
                } else {
                    tr!(
                        "ed-inspector-compare-differences-count",
                        "{ $count ->\n    [one] Comparing with { $other } · 1 difference\n   *[other] Comparing with { $other } · { $count } differences\n}",
                        other = other_name,
                        count = rep.difference_count
                    )
                };
                let summary_color = if rep.difference_count == 0 {
                    tokens.accents.ok
                } else {
                    tokens.accents.unsaved
                };
                ui.colored_label(summary_color, summary_text);
                if let Some(owned) = world.get::<regia_scene::prelude::FeedOwned>(entity) {
                    ui.label(tr!(
                        "ed-inspector-feed-owned-by-the-dcc",
                        "FEED: owned by the DCC feed item { $key }. Bake it to edit it here.",
                        key = format!("{:?}", owned.key)
                    ));
                }
            }
        });
        let natural_h = header_inner.response.rect.height();
        if compare_side.is_some() {
            let pad = (synced_header_h - natural_h).max(0.0);
            if pad > 0.0 {
                ui.allocate_space(egui::vec2(0.0, pad));
            }
        }
        natural_h
    });

    if let Some(side) = compare_side {
        let changed = world
            .get_resource_or_insert_with(InspectorCompare::default)
            .record_header_height(side, header_out.inner);
        if changed {
            ui.ctx().request_repaint();
        }
    }

    ui.separator();

    if let (Some(side), Some(rep)) = (compare_side, report.as_ref()) {
        draw_compare_scroll(ui, world, entity, side, diffs_only, rep);
        return;
    }

    let auto_shrink = if is_os_window {
        [false, false]
    } else {
        [false, true]
    };
    egui::ScrollArea::vertical()
        .id_salt(("pinned_inspector_scroll", entity.to_bits()))
        .auto_shrink(auto_shrink)
        .show(ui, |ui| {
            super::draw_entity(ui, world, entity, true);
        });
}

/// Draws the synchronized vertical scroll area and aligned sections for one side of a compared pair.
fn draw_compare_scroll(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    side: usize,
    diffs_only: bool,
    report: &CompareReport,
) {
    let (target_scroll_y, last_seen) = world
        .get_resource::<InspectorCompare>()
        .map_or((0.0, 0.0), |c| (c.scroll_y, c.last_seen_scroll[side]));
    let apply_sync = (target_scroll_y - last_seen).abs() > 0.5;
    let mut area = egui::ScrollArea::vertical()
        .id_salt(("pinned_inspector_compare_scroll", entity.to_bits()))
        .auto_shrink([false, false]);
    if apply_sync {
        area = area.vertical_scroll_offset(target_scroll_y);
    }

    let mut height_changed = false;
    let scroll_out = area.show(ui, |ui| {
        if world.get::<regia_scene::prelude::FeedOwned>(entity).is_some() {
            ui.disable();
        }
        let mut shown_sections = 0usize;
        for section in &report.sections {
            if diffs_only && !section.has_differences {
                continue;
            }
            let visible_rows: Vec<&CompareRow> = section
                .rows
                .iter()
                .filter(|row| !diffs_only || row.status.differs())
                .collect();
            if diffs_only && visible_rows.is_empty() && section.presence == ComparePresence::Both {
                continue;
            }
            shown_sections += 1;
            height_changed |= draw_compare_section(ui, world, entity, side, section, &visible_rows);
        }
        if shown_sections == 0 {
            ui.weak(tr!(
                "ed-inspector-compare-all-equal",
                "All compared properties match."
            ));
        }
    });

    let actual_y = scroll_out.state.offset.y;
    let mut scroll_sync_needed = false;
    if let Some(mut compare) = world.get_resource_mut::<InspectorCompare>() {
        if !apply_sync && (actual_y - compare.last_seen_scroll[side]).abs() > 0.5 {
            compare.scroll_y = actual_y;
            scroll_sync_needed = true;
        }
        compare.last_seen_scroll[side] = actual_y;
    }
    if height_changed || scroll_sync_needed {
        ui.ctx().request_repaint();
    }
}

/// Draws one aligned component (or metadata) section on `side` (`0` = left, `1` = right).
/// Returns `true` if any measured row height changed its synchronized maximum.
fn draw_compare_section(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    side: usize,
    section: &CompareSection,
    rows: &[&CompareRow],
) -> bool {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let collapsed = world
        .get_resource::<InspectorCompare>()
        .is_some_and(|c| c.collapsed_components.contains(&section.component));
    let present_on_side = matches!(
        (side, section.presence),
        (_, ComparePresence::Both) | (0, ComparePresence::OnlyLeft) | (1, ComparePresence::OnlyRight)
    );

    let mut header_title = section.name.clone();
    if section.structural {
        header_title = tr!(
            "ed-inspector-structural-read-only",
            "{ $short } (structural, read-only)",
            short = section.name
        );
    } else if !present_on_side {
        header_title = tr!(
            "ed-inspector-compare-section-missing",
            "{ $name } (missing)",
            name = section.name
        );
    } else if section.presence != ComparePresence::Both {
        header_title = tr!(
            "ed-inspector-compare-section-only-here",
            "{ $name } (only here)",
            name = section.name
        );
    }
    let header_rich = if !present_on_side {
        egui::RichText::new(header_title).weak()
    } else if section.has_differences {
        egui::RichText::new(header_title).color(tokens.accents.unsaved)
    } else {
        egui::RichText::new(header_title)
    };

    let mut height_changed = false;
    let header = egui::CollapsingHeader::new(header_rich)
        .id_salt(("compare_section", entity.to_bits(), &section.component))
        .open(Some(!collapsed));
    let shown = header.show(ui, |ui| {
        if section.is_metadata {
            for row in rows {
                height_changed |= draw_metadata_compare_row(ui, world, side, section, row);
            }
        } else if present_on_side {
            height_changed |= draw_component_compare_rows(ui, world, entity, side, section, rows);
        } else {
            for row in rows {
                height_changed |= draw_placeholder_compare_row(ui, world, side, section, row);
            }
        }
    });
    if shown.header_response.clicked() {
        let mut compare = world.get_resource_or_insert_with(InspectorCompare::default);
        if collapsed {
            compare.collapsed_components.remove(&section.component);
        } else {
            compare.collapsed_components.insert(section.component.clone());
        }
        ui.ctx().request_repaint();
    }
    height_changed
}

/// Draws the aligned rows of a component present on `entity`, keeping widgets live and editable
/// through the editor's single undo stack.
fn draw_component_compare_rows(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    side: usize,
    section: &CompareSection,
    rows: &[&CompareRow],
) -> bool {
    let assets = world
        .get_resource::<super::AssetCatalog>()
        .map(|catalog| std::sync::Arc::clone(&catalog.entries))
        .unwrap_or_default();
    let registry_arc = world.resource::<AppTypeRegistry>().clone();
    let registry = registry_arc.read();
    let Some(reflect_comp) = registry
        .get_with_type_path(&section.component)
        .and_then(|r| r.data::<ReflectComponent>().cloned())
    else {
        drop(registry);
        let mut changed = false;
        for row in rows {
            changed |= draw_placeholder_compare_row(ui, world, side, section, row);
        }
        return changed;
    };
    let Some(mut cloned) = world
        .get_entity(entity)
        .ok()
        .and_then(|e| reflect_comp.reflect(e))
        .and_then(|v| super::reflect_ui::clone_concrete(&registry, v))
    else {
        drop(registry);
        let mut changed = false;
        for row in rows {
            changed |= draw_placeholder_compare_row(ui, world, side, section, row);
        }
        return changed;
    };

    let mut context = InspectorContext::new(&section.component)
        .with_inspector_preferences(world)
        .with_assets(assets)
        .with_thumbnails(world.remove_resource::<crate::thumb_cache::ThumbCache>())
        .with_linked(super::linked_vectors(world))
        .with_pickers(super::picker_links::links(
            world,
            Some(entity),
            &section.component,
        ));
    context.project_root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());

    let mut height_changed = false;
    let base_id = egui::Id::new(("compare_component", entity.to_bits(), &section.component));

    for row in rows {
        let row_key = row_height_key(&section.component, &row.path);
        let synced_min_h = world
            .get_resource::<InspectorCompare>()
            .map_or(0.0, |c| c.synced_row_height(&row_key));
        let options = field_options_for_path(&section.component, cloned.as_ref(), &row.path);
        let read_only = section.structural || row.read_only;
        let natural_h = paint_aligned_row(ui, side, row, synced_min_h, |ui| {
            let widget_id = base_id.with(row.path.as_str());
            if row.path.is_empty() {
                if read_only {
                    ui.add_enabled_ui(false, |ui| {
                        InspectorUi::new(&registry, &mut context).ui_for_reflect_with_options(
                            cloned.as_mut(),
                            ui,
                            widget_id,
                            &options,
                        );
                    });
                } else {
                    InspectorUi::new(&registry, &mut context).ui_for_reflect_with_options(
                        cloned.as_mut(),
                        ui,
                        widget_id,
                        &options,
                    );
                }
            } else if let Ok(field) = row.path.as_str().reflect_element_mut(cloned.as_mut()) {
                if read_only {
                    ui.add_enabled_ui(false, |ui| {
                        InspectorUi::new(&registry, &mut context)
                            .ui_at_path(field, &row.path, ui, widget_id, &options);
                    });
                } else {
                    InspectorUi::new(&registry, &mut context)
                        .ui_at_path(field, &row.path, ui, widget_id, &options);
                }
            } else {
                ui.weak(tr!("ed-inspector-compare-missing", "—"));
            }
        });
        height_changed |= world
            .get_resource_or_insert_with(InspectorCompare::default)
            .record_row_height(&row_key, side, natural_h);
    }

    drop(registry);

    if let Some(thumbs) = context.take_thumbnails() {
        world.insert_resource(thumbs);
    }
    let discard = ui.ctx().will_discard();
    let picker_requests = context.pickers.take_requests();
    if !discard {
        super::picker_links::run_requests(world, entity, &section.component, picker_requests);
        super::store_link_toggles(world, context.take_link_toggles());
    }
    context.prepare_curve_undo(world);
    let changes: Vec<Change> = context.take_changes();
    if !changes.is_empty() {
        super::apply_changes(world, entity, &section.component, cloned.as_ref(), &changes);
    }
    height_changed
}

/// Draws a placeholder row for a component absent on `side`.
fn draw_placeholder_compare_row(
    ui: &mut egui::Ui,
    world: &mut World,
    side: usize,
    section: &CompareSection,
    row: &CompareRow,
) -> bool {
    let row_key = row_height_key(&section.component, &row.path);
    let synced_min_h = world
        .get_resource::<InspectorCompare>()
        .map_or(0.0, |c| c.synced_row_height(&row_key));
    let natural_h = paint_aligned_row(ui, side, row, synced_min_h, |ui| {
        ui.weak(tr!("ed-inspector-compare-missing", "—"));
    });
    world
        .get_resource_or_insert_with(InspectorCompare::default)
        .record_row_height(&row_key, side, natural_h)
}

/// Draws one aligned free-form metadata row on `side`.
fn draw_metadata_compare_row(
    ui: &mut egui::Ui,
    world: &mut World,
    side: usize,
    section: &CompareSection,
    row: &CompareRow,
) -> bool {
    let row_key = row_height_key(&section.component, &row.path);
    let synced_min_h = world
        .get_resource::<InspectorCompare>()
        .map_or(0.0, |c| c.synced_row_height(&row_key));
    let value_text = if side == 0 {
        row.left_display.as_deref()
    } else {
        row.right_display.as_deref()
    };
    let natural_h = paint_aligned_row(ui, side, row, synced_min_h, |ui| {
        if let Some(text) = value_text {
            ui.label(text);
        } else {
            ui.weak(tr!("ed-inspector-compare-missing", "—"));
        }
    });
    world
        .get_resource_or_insert_with(InspectorCompare::default)
        .record_row_height(&row_key, side, natural_h)
}

fn row_height_key(component: &str, path: &str) -> String {
    format!("{component}::{path}")
}

/// Whether `label` sits above the value. The row cannot hold the name, the diff
/// marker and one value lane side by side.
fn compare_label_above(ui: &egui::Ui, label: &str) -> bool {
    let spacing = ui.spacing();
    let font = egui::TextStyle::Body.resolve(ui.style());
    let text = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, egui::Color32::PLACEHOLDER)
        .size()
        .x;
    let marker = spacing.interact_size.y.min(24.0);
    let lane = spacing.interact_size.x.max(48.0);
    let need = 6.0 + marker + spacing.item_spacing.x + text + spacing.item_spacing.x + lane;
    ui.available_width() < need
}

/// Draws `text` in `color` and returns its response.
///
/// egui does not paint a label whose rect misses the clip. The name is still
/// added to the pass, under the same clip, so a pinned compare records the row
/// when a stacked value or a label on its own line puts it below the fold.
fn record_compare_text(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    let response = ui.add(egui::Label::new(egui::RichText::new(text).color(color)).truncate());
    if !ui.is_rect_visible(response.rect) {
        let font = egui::TextStyle::Body.resolve(ui.style());
        ui.painter().text(
            response.rect.left_top(),
            egui::Align2::LEFT_TOP,
            text,
            font,
            color,
        );
    }
    response
}

/// Paints one aligned comparison row with a synchronized minimum height, theme-token difference
/// highlight, left accent bar, and non-color diff indicator (`≠`, `+`, `—`). Returns the row's
/// natural height (points) before padding.
fn paint_aligned_row(
    ui: &mut egui::Ui,
    side: usize,
    row: &CompareRow,
    synced_min_h: f32,
    draw_value: impl FnOnce(&mut egui::Ui),
) -> f32 {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let present_on_side = !matches!(
        (side, row.status),
        (0, RowDiffStatus::OnlyRight) | (1, RowDiffStatus::OnlyLeft)
    );
    let (bg_fill, bar_fill, marker, marker_color, marker_tip) = match (row.status, present_on_side) {
        (RowDiffStatus::Same, _) => (None, None, None, tokens.accents.ok, None),
        (RowDiffStatus::Different, _) => (
            Some(tokens.accents.unsaved.gamma_multiply(0.14)),
            Some(tokens.accents.unsaved),
            Some("≠"),
            tokens.accents.unsaved,
            Some(tr!(
                "ed-inspector-compare-status-different",
                "Value differs between the two pinned Inspectors"
            )),
        ),
        (RowDiffStatus::OnlyLeft | RowDiffStatus::OnlyRight, true) => (
            Some(tokens.accents.log_info.gamma_multiply(0.14)),
            Some(tokens.accents.log_info),
            Some("+"),
            tokens.accents.log_info,
            Some(tr!(
                "ed-inspector-compare-status-only-here",
                "Present only on this entity"
            )),
        ),
        (RowDiffStatus::OnlyLeft | RowDiffStatus::OnlyRight, false) => (
            Some(tokens.accents.alert.gamma_multiply(0.08)),
            Some(tokens.accents.alert.gamma_multiply(0.6)),
            Some("·"),
            tokens.accents.alert,
            Some(tr!(
                "ed-inspector-compare-status-absent",
                "Not present on this entity"
            )),
        ),
    };

    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let bar_idx = ui.painter().add(egui::Shape::Noop);
    let min_h = synced_min_h.max(ui.spacing().interact_size.y);
    let avail_w = ui.available_width().max(ui.spacing().interact_size.x * 6.0);
    let label_above = compare_label_above(ui, &row.label);
    let label_color = if !present_on_side {
        ui.visuals().weak_text_color()
    } else if row.status == RowDiffStatus::Different {
        tokens.accents.unsaved
    } else {
        ui.visuals().text_color()
    };

    let row_out = ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let paint_name = |ui: &mut egui::Ui| {
            if let Some(glyph) = marker {
                let marker_resp = record_compare_text(ui, glyph, marker_color);
                if let Some(tip) = marker_tip.clone() {
                    marker_resp.on_hover_text(tip);
                }
            }
            let label_resp = record_compare_text(ui, &row.label, label_color);
            if row.status == RowDiffStatus::Different {
                let other_val = if side == 0 {
                    row.right_display.as_deref().unwrap_or("—")
                } else {
                    row.left_display.as_deref().unwrap_or("—")
                };
                label_resp.on_hover_text(tr!(
                    "ed-inspector-compare-other-value",
                    "Other Inspector: { $value }",
                    value = other_val
                ));
            }
        };
        let inner = if label_above {
            // The name is a line of its own, then the value uses the full width.
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    paint_name(ui);
                });
                ui.vertical(|ui| {
                    ui.set_min_height(ui.spacing().interact_size.y);
                    draw_value(ui);
                });
            })
            .response
        } else {
            let label_w = (avail_w * 0.42).clamp(
                ui.spacing().interact_size.x * 3.5,
                ui.spacing().interact_size.x * 9.0,
            );
            ui.horizontal_top(|ui| {
                ui.add_space(6.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(label_w, ui.spacing().interact_size.y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| paint_name(ui),
                );
                ui.vertical(|ui| {
                    ui.set_min_height(ui.spacing().interact_size.y);
                    draw_value(ui);
                });
            })
            .response
        };
        let natural_h = inner.rect.height().max(ui.spacing().interact_size.y);
        let pad = (min_h - natural_h).max(0.0);
        if pad > 0.0 {
            ui.allocate_space(egui::vec2(0.0, pad));
        }
        natural_h
    });

    let row_rect = egui::Rect::from_min_max(
        row_out.response.rect.min,
        egui::pos2(
            row_out.response.rect.left() + avail_w,
            row_out.response.rect.bottom(),
        ),
    );
    if let Some(fill) = bg_fill {
        ui.painter()
            .set(bg_idx, egui::Shape::rect_filled(row_rect, 2.0, fill));
    }
    if let Some(bar_color) = bar_fill {
        let bar_rect =
            egui::Rect::from_min_max(row_rect.min, egui::pos2(row_rect.left() + 3.0, row_rect.bottom()));
        ui.painter()
            .set(bar_idx, egui::Shape::rect_filled(bar_rect, 1.0, bar_color));
    }
    row_out.inner
}

/// Reads the [`FieldOptions`] for `path` inside component `value`.
fn field_options_for_path(component: &str, value: &dyn PartialReflect, path: &str) -> FieldOptions {
    if path.is_empty() {
        return FieldOptions::for_field(component, "", EditorAttrs::default());
    }
    let (parent, name) = path.rsplit_once('.').unwrap_or(("", path));
    let parent_value = if parent.is_empty() {
        Some(value)
    } else {
        parent.reflect_element(value).ok()
    };
    let attrs = parent_value
        .and_then(|parent| match parent.get_represented_type_info() {
            Some(TypeInfo::Struct(info)) => info
                .field(name)
                .map(|field| EditorAttrs::from_custom(field.custom_attributes())),
            _ => None,
        })
        .unwrap_or_default();
    FieldOptions::for_field(component, name, attrs)
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn reason(mut err: RpcError, code: &str) -> RpcError {
    match err.data.as_mut() {
        Some(Value::Object(data)) => {
            data.insert("reason".into(), Value::String(code.to_owned()));
        }
        _ => err.data = Some(json!({ "reason": code })),
    }
    err
}

fn optional_bool_param(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(reason(
            RpcError::invalid_params(format!("`{name}` must be a boolean")),
            "bad_param",
        )),
    }
}

fn optional_entity_param(world: &World, params: &Value, name: &str) -> Result<Option<Entity>, RpcError> {
    let Some(value) = params.get(name).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(bits) = value.as_u64() else {
        return Err(reason(
            RpcError::invalid_params(format!("`{name}` must be an entity id")),
            "bad_entity",
        ));
    };
    let entity = crate::command::resolve_entity(world, bits).ok_or_else(|| {
        reason(
            RpcError::not_found(
                format!("entity {bits} does not exist"),
                "use scene.query_entities",
            ),
            "entity_gone",
        )
    })?;
    Ok(Some(entity))
}

/// The agent surface for pinned Inspector comparison: `editor.inspector_compare`
/// (`book/agents/inspector.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.inspector_compare",
            tool: "inspector_compare",
            description: "Compares two pinned Inspector windows with aligned component and field \
                rows and highlighted differences, or reads the active comparison state. Passing \
                `left` and `right` opens their pinned Inspector windows when closed and aligns \
                them side by side; `on: true` without entities pairs the first two open pinned \
                Inspectors; `on: false` turns comparison off; `diffs_only: true` hides matching \
                rows. View state: not undoable.",
            params: &[
                ParamSchema {
                    name: "on",
                    kind: "boolean",
                    required: false,
                    description: "Turn comparison on (true) or off (false); absent keeps current \
                        state unless `left` or `right` is given.",
                },
                ParamSchema {
                    name: "left",
                    kind: "integer",
                    required: false,
                    description: "Entity id for the left pinned Inspector.",
                },
                ParamSchema {
                    name: "right",
                    kind: "integer",
                    required: false,
                    description: "Entity id for the right pinned Inspector.",
                },
                ParamSchema {
                    name: "diffs_only",
                    kind: "boolean",
                    required: false,
                    description: "Show only rows and sections whose values differ.",
                },
            ],
            result: "{ comparing, left, right, diffs_only, difference_count, row_count, sections: [{ component, name, presence, has_differences, collapsed, rows: [{ path, label, status, differs, left, right, differing_lanes }] }] }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_inspector_compare as Handler,
    )]
}

/// `editor.inspector_compare`.
fn editor_inspector_compare(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _live = pinned::live_pinned(world);
    prune(world);

    let on = optional_bool_param(params, "on")?;
    let diffs_only_arg = optional_bool_param(params, "diffs_only")?;
    let left_arg = optional_entity_param(world, params, "left")?;
    let right_arg = optional_entity_param(world, params, "right")?;

    if let (Some(l), Some(r)) = (left_arg, right_arg)
        && l == r
    {
        return Err(reason(
            RpcError::invalid_params("`left` and `right` must be different entities"),
            "same_entity",
        ));
    }

    if let Some(diffs_only) = diffs_only_arg {
        world
            .get_resource_or_insert_with(InspectorCompare::default)
            .diffs_only = diffs_only;
    }

    match on {
        Some(false) => {
            stop_compare(world);
        }
        Some(true) => {
            let (left, right) = resolve_pair(world, left_arg, right_arg)?;
            start_compare(world, left, right);
        }
        None if left_arg.is_some() || right_arg.is_some() => {
            let (left, right) = resolve_pair(world, left_arg, right_arg)?;
            start_compare(world, left, right);
        }
        None => {}
    }

    Ok(compare_state_json(world))
}

/// Resolves `(left, right)` from optional agent params and currently open pinned windows.
fn resolve_pair(
    world: &mut World,
    left_arg: Option<Entity>,
    right_arg: Option<Entity>,
) -> Result<(Entity, Entity), RpcError> {
    let windows = pinned::live_pinned(world);
    let current = world.get_resource::<InspectorCompare>().and_then(|c| c.pair);
    match (left_arg, right_arg) {
        (Some(l), Some(r)) => {
            if l == r {
                return Err(reason(
                    RpcError::invalid_params("`left` and `right` must be different entities"),
                    "same_entity",
                ));
            }
            Ok((l, r))
        }
        (Some(l), None) => {
            let partner = current
                .and_then(|(_, r)| (r != l).then_some(r))
                .or_else(|| windows.iter().copied().find(|e| *e != l));
            let Some(r) = partner else {
                return Err(reason(
                    RpcError::invalid_params(
                        "need two distinct pinned Inspector windows (pass `right` or open another pinned Inspector)",
                    ),
                    "need_two_pinned",
                ));
            };
            Ok((l, r))
        }
        (None, Some(r)) => {
            let partner = current
                .and_then(|(l, _)| (l != r).then_some(l))
                .or_else(|| windows.iter().copied().find(|e| *e != r));
            let Some(l) = partner else {
                return Err(reason(
                    RpcError::invalid_params(
                        "need two distinct pinned Inspector windows (pass `left` or open another pinned Inspector)",
                    ),
                    "need_two_pinned",
                ));
            };
            Ok((l, r))
        }
        (None, None) => {
            if let Some((l, r)) = current {
                return Ok((l, r));
            }
            if windows.len() < 2 {
                return Err(reason(
                    RpcError::invalid_params(
                        "open at least two pinned Inspector windows or pass `left` and `right`",
                    ),
                    "need_two_pinned",
                ));
            }
            Ok((windows[0], windows[1]))
        }
    }
}

/// Formats the current [`InspectorCompare`] state and report as the `editor.inspector_compare` JSON
/// response.
fn compare_state_json(world: &World) -> Value {
    let compare = world
        .get_resource::<InspectorCompare>()
        .cloned()
        .unwrap_or_default();
    let Some((left, right)) = compare.pair else {
        return json!({
            "comparing": false,
            "left": Value::Null,
            "right": Value::Null,
            "diffs_only": compare.diffs_only,
            "difference_count": 0,
            "row_count": 0,
            "sections": [],
        });
    };
    let raw = world
        .get_resource::<super::clipboard::InspectorRawView>()
        .is_some_and(|r| r.0);
    let report = build_report(world, left, right, raw);
    let mut visible_rows_total = 0usize;
    let mut sections_json = Vec::new();
    for section in &report.sections {
        if compare.diffs_only && !section.has_differences {
            continue;
        }
        let rows_json: Vec<Value> = section
            .rows
            .iter()
            .filter(|row| !compare.diffs_only || row.status.differs())
            .map(|row| {
                json!({
                    "path": row.path,
                    "label": row.label,
                    "status": row.status.as_str(),
                    "differs": row.status.differs(),
                    "left": row.left_display,
                    "right": row.right_display,
                    "differing_lanes": row.differing_lanes,
                })
            })
            .collect();
        visible_rows_total += rows_json.len();
        sections_json.push(json!({
            "component": section.component,
            "name": section.name,
            "presence": section.presence.as_str(),
            "has_differences": section.has_differences,
            "collapsed": compare.collapsed_components.contains(&section.component),
            "rows": rows_json,
        }));
    }
    json!({
        "comparing": true,
        "left": left.to_bits(),
        "right": right.to_bits(),
        "diffs_only": compare.diffs_only,
        "difference_count": report.difference_count,
        "row_count": visible_rows_total,
        "sections": sections_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_render::{MeshSource, PointLight};
    use regia_scene::entity_data::{MetadataEntry, MetadataValue};
    use regia_scene::prelude::{Name, Transform};

    fn test_world() -> World {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<PointLight>()
            .register_type::<MeshSource>()
            .register_type::<EntityMetadata>();
        std::mem::take(app.world_mut())
    }

    #[test]
    fn diff_detects_matching_differing_and_quaternion_sign_equivalence() {
        let mut world = test_world();
        let q = Quat::from_rotation_y(0.75);
        let a = world
            .spawn((
                Name::new("A"),
                Transform {
                    translation: Vec3::new(1.0, 2.0, 3.0),
                    rotation: q,
                    scale: Vec3::ONE,
                },
            ))
            .id();
        let b = world
            .spawn((
                Name::new("A"),
                Transform {
                    translation: Vec3::new(4.0, 2.0, 3.0),
                    rotation: -q,
                    scale: Vec3::ONE,
                },
            ))
            .id();

        let report = build_report(&world, a, b, false);
        let transform = report
            .sections
            .iter()
            .find(|s| s.name == "Transform")
            .expect("Transform section");
        let translation = transform
            .rows
            .iter()
            .find(|r| r.path == "translation")
            .expect("translation");
        assert_eq!(translation.status, RowDiffStatus::Different);
        assert_eq!(translation.differing_lanes, ["x"]);

        let rotation = transform
            .rows
            .iter()
            .find(|r| r.path == "rotation")
            .expect("rotation");
        assert_eq!(
            rotation.status,
            RowDiffStatus::Same,
            "q and -q represent the same rotation"
        );

        let scale = transform.rows.iter().find(|r| r.path == "scale").expect("scale");
        assert_eq!(scale.status, RowDiffStatus::Same);
    }

    #[test]
    fn build_report_aligns_asymmetric_components_and_metadata() {
        let mut world = test_world();
        let a = world
            .spawn((
                Name::new("Left"),
                Transform::default(),
                PointLight {
                    intensity: 400.0,
                    ..PointLight::default()
                },
                EntityMetadata {
                    entries: vec![
                        MetadataEntry {
                            key: "shared".into(),
                            value: MetadataValue::Int(1),
                        },
                        MetadataEntry {
                            key: "left_only".into(),
                            value: MetadataValue::Bool(true),
                        },
                    ],
                },
            ))
            .id();
        let b = world
            .spawn((
                Name::new("Right"),
                Transform::default(),
                MeshSource {
                    mesh: "builtin:cube".into(),
                    ..MeshSource::default()
                },
                EntityMetadata {
                    entries: vec![
                        MetadataEntry {
                            key: "shared".into(),
                            value: MetadataValue::Int(2),
                        },
                        MetadataEntry {
                            key: "right_only".into(),
                            value: MetadataValue::Text("hi".into()),
                        },
                    ],
                },
            ))
            .id();

        let report = build_report(&world, a, b, false);
        let names: Vec<&str> = report.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.last().copied(), Some("Metadata"));
        let expected: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| {
                matches!(
                    *name,
                    "MeshSource" | "Name" | "PointLight" | "Transform" | "Metadata"
                )
            })
            .collect();
        assert_eq!(
            expected,
            ["MeshSource", "Name", "PointLight", "Transform", "Metadata"]
        );

        let mesh = report
            .sections
            .iter()
            .find(|s| s.name == "MeshSource")
            .expect("MeshSource section");
        assert_eq!(mesh.presence, ComparePresence::OnlyRight);
        assert!(mesh.rows.iter().all(|r| r.status == RowDiffStatus::OnlyRight));

        let light = report
            .sections
            .iter()
            .find(|s| s.name == "PointLight")
            .expect("PointLight section");
        assert_eq!(light.presence, ComparePresence::OnlyLeft);
        assert!(light.rows.iter().all(|r| r.status == RowDiffStatus::OnlyLeft));

        let meta = report
            .sections
            .iter()
            .find(|s| s.is_metadata)
            .expect("Metadata section");
        assert!(meta.is_metadata);
        let keys: Vec<(&str, RowDiffStatus)> =
            meta.rows.iter().map(|r| (r.path.as_str(), r.status)).collect();
        assert_eq!(
            keys,
            [
                ("left_only", RowDiffStatus::OnlyLeft),
                ("right_only", RowDiffStatus::OnlyRight),
                ("shared", RowDiffStatus::Different),
            ]
        );
    }

    #[test]
    fn compare_state_pairs_switches_partner_and_prunes_closed_or_despawned_entities() {
        let mut world = test_world();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let c = world.spawn_empty().id();

        pinned::open_pinned(&mut world, a);
        assert!(
            !toggle_compare_for(&mut world, a),
            "cannot compare with only one pinned window"
        );
        pinned::open_pinned(&mut world, b);
        pinned::open_pinned(&mut world, c);

        assert!(toggle_compare_for(&mut world, b));
        assert_eq!(
            world.resource::<InspectorCompare>().pair,
            Some((a, b)),
            "preserves open order"
        );

        assert!(set_partner(&mut world, b, c));
        assert_eq!(
            world.resource::<InspectorCompare>().pair,
            Some((c, b)),
            "keeps b on right while switching partner to c"
        );

        world.resource_mut::<PinnedInspectors>().close(c);
        prune(&mut world);
        assert_eq!(
            world.resource::<InspectorCompare>().pair,
            None,
            "closing a compared window clears compare"
        );

        assert!(start_compare(&mut world, a, b));
        world.despawn(b);
        prune(&mut world);
        assert_eq!(
            world.resource::<InspectorCompare>().pair,
            None,
            "despawning a compared entity clears compare"
        );
    }

    #[test]
    fn compare_agent_handles_all_error_codes_and_diffs_only() {
        let mut world = test_world();
        let a = world
            .spawn((
                Name::new("Same"),
                Transform::default(),
                PointLight {
                    intensity: 100.0,
                    radius: 8.0,
                    ..PointLight::default()
                },
            ))
            .id();
        let b = world
            .spawn((
                Name::new("Same"),
                Transform::default(),
                PointLight {
                    intensity: 250.0,
                    radius: 8.0,
                    ..PointLight::default()
                },
            ))
            .id();

        let err = editor_inspector_compare(&mut world, &json!({ "on": true })).expect_err("need two");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("need_two_pinned")
        );

        let err = editor_inspector_compare(&mut world, &json!({ "left": "bad" })).expect_err("bad entity");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("bad_entity")
        );

        let err = editor_inspector_compare(&mut world, &json!({ "left": a.to_bits(), "right": a.to_bits() }))
            .expect_err("same");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("same_entity")
        );

        let err = editor_inspector_compare(&mut world, &json!({ "diffs_only": 123 })).expect_err("bad param");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("bad_param")
        );

        let reply = editor_inspector_compare(
            &mut world,
            &json!({ "left": a.to_bits(), "right": b.to_bits(), "diffs_only": true }),
        )
        .expect("compare diffs_only");
        assert_eq!(reply["comparing"], true);
        assert_eq!(reply["diffs_only"], true);
        assert_eq!(reply["difference_count"], 1);
        assert_eq!(reply["row_count"], 1);
        let sections = reply["sections"].as_array().expect("sections");
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0]["name"], "PointLight");
        assert_eq!(sections[0]["rows"][0]["path"], "intensity");
    }
}
