// SPDX-License-Identifier: MPL-2.0
//! Material instances (`.matinst.ron`, v3): a parent plus parameter, texture and static
//! switch overrides (`specs/13` § 7 "a material may derive from a parent material and override
//! parameters only"). Parameter and texture overrides never change the generated code, so every
//! instance of a graph with the same switch values shares its pipelines; a switch override
//! selects another permutation (compiled once, shared by every instance that picks it).
//!
//! `parent` may name a graph or another `.matinst.ron`. [`resolve_chain`] walks that chain.
//! v2 added `switches` (optional). The `1 → 2` and `2 → 3` steps only move the version.

use std::collections::{BTreeMap, BTreeSet};

use regia_core::version::{self, VersionStep};
use regia_render::surface_graph::GRAPH_PARAM_SLOTS;
use serde::{Deserialize, Serialize};

use crate::format::{FormatError, MaterialGraph, ParamValue, ValueType};

/// Current `.matinst.ron` version.
pub const MATINST_FORMAT_VERSION: u32 = 3;

/// Most instances [`resolve_chain`] will visit, counting the instance it starts from.
pub const MATINST_CHAIN_MAX_LEVELS: u32 = 8;

/// An instance does not fit its parent graph, or its parent chain cannot be walked.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum InstanceError {
    /// The parent declares no such parameter.
    #[error("parameter `{0}` is not declared by the parent graph")]
    UnknownParam(String),
    /// The override's type differs from the declaration.
    #[error("parameter `{name}` is {expected:?} in the parent graph, the override is {found:?}")]
    TypeMismatch {
        /// Parameter name.
        name: String,
        /// Declared type.
        expected: ValueType,
        /// Override type.
        found: ValueType,
    },
    /// A component is NaN or infinite.
    #[error("parameter `{0}` override is not finite")]
    NotFinite(String),
    /// The parent declares no such texture.
    #[error("texture `{0}` is not declared by the parent graph")]
    UnknownTexture(String),
    /// The parent declares no such static switch.
    #[error("switch `{0}` is not declared by the parent graph")]
    UnknownSwitch(String),
    /// The parent chain visits one `.matinst.ron` path twice.
    #[error("material instance chain cycles at `{path}`")]
    Cycle {
        /// The path that was already visited.
        path: String,
    },
    /// The chain is longer than [`MATINST_CHAIN_MAX_LEVELS`].
    #[error("material instance chain is deeper than 8 levels")]
    ChainDepth,
    /// A parent instance could not be loaded.
    #[error("material instance parent `{path}`: {message}")]
    Parent {
        /// Parent path passed to the loader.
        path: String,
        /// The loader's error.
        message: String,
    },
}

impl InstanceError {
    /// Agent-protocol code: lowercase ascii, digits and `_`.
    ///
    /// `unknown_param`, `type_mismatch`, `not_finite`, `unknown_texture`, `unknown_switch`,
    /// `instance_cycle`, `instance_chain_depth`, `instance_parent`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownParam(_) => "unknown_param",
            Self::TypeMismatch { .. } => "type_mismatch",
            Self::NotFinite(_) => "not_finite",
            Self::UnknownTexture(_) => "unknown_texture",
            Self::UnknownSwitch(_) => "unknown_switch",
            Self::Cycle { .. } => "instance_cycle",
            Self::ChainDepth => "instance_chain_depth",
            Self::Parent { .. } => "instance_parent",
        }
    }
}

/// True when `parent` names another material instance.
///
/// The check is the case-sensitive suffix `.matinst.ron`. A graph path, a library name and any
/// other suffix stop a chain.
#[must_use]
pub fn parent_names_instance(parent: &str) -> bool {
    parent.ends_with(".matinst.ron")
}

/// A material instance: overrides on top of a parent graph or another instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialInstance {
    /// Format version ([`MATINST_FORMAT_VERSION`]).
    pub format_version: u32,
    /// Parent graph (a `.matgraph.ron` path, or a library name) or another `.matinst.ron`.
    pub parent: String,
    /// Parameter overrides by name; the type must match the parent's declaration.
    #[serde(default)]
    pub params: BTreeMap<String, ParamValue>,
    /// Texture overrides: texture name → image path.
    #[serde(default)]
    pub textures: BTreeMap<String, String>,
    /// Static switch overrides (v2): switch name → value. Selects the compiled permutation.
    #[serde(default)]
    pub switches: BTreeMap<String, bool>,
}

impl MaterialInstance {
    /// An instance of `parent` with no overrides.
    #[must_use]
    pub fn new(parent: impl Into<String>) -> Self {
        Self {
            format_version: MATINST_FORMAT_VERSION,
            parent: parent.into(),
            params: BTreeMap::new(),
            textures: BTreeMap::new(),
            switches: BTreeMap::new(),
        }
    }

    /// Sets one parameter override (checked against the parent in [`Self::validate`]).
    pub fn set(&mut self, name: impl Into<String>, value: ParamValue) -> &mut Self {
        self.params.insert(name.into(), value);
        self
    }

    /// Checks every override against `graph`.
    ///
    /// # Errors
    ///
    /// The first [`InstanceError`] found.
    pub fn validate(&self, graph: &MaterialGraph) -> Result<(), InstanceError> {
        for (name, value) in &self.params {
            let declared = crate::compile::declared(graph, name)
                .ok_or_else(|| InstanceError::UnknownParam(name.clone()))?;
            if declared.value_type() != value.value_type() {
                return Err(InstanceError::TypeMismatch {
                    name: name.clone(),
                    expected: declared.value_type(),
                    found: value.value_type(),
                });
            }
            if !value.is_finite() {
                return Err(InstanceError::NotFinite(name.clone()));
            }
        }
        for name in self.textures.keys() {
            if !graph.textures.iter().any(|t| &t.name == name) {
                return Err(InstanceError::UnknownTexture(name.clone()));
            }
        }
        for name in self.switches.keys() {
            if !graph.switches.iter().any(|s| &s.name == name) {
                return Err(InstanceError::UnknownSwitch(name.clone()));
            }
        }
        Ok(())
    }

    /// The uniform parameter block: the parent's defaults, then the overrides; slot 0 holds
    /// `time` (seconds).
    ///
    /// This applies only this instance's overrides. A parent that is another instance is merged
    /// by [`resolve_chain`] first.
    ///
    /// # Errors
    ///
    /// As [`Self::validate`].
    pub fn param_block(
        &self,
        graph: &MaterialGraph,
        time: f32,
    ) -> Result<[[f32; 4]; GRAPH_PARAM_SLOTS], InstanceError> {
        self.validate(graph)?;
        let mut block = crate::compile::default_params(graph, time);
        for (i, p) in graph.params.iter().take(crate::compile::MAX_PARAMS).enumerate() {
            if let Some(value) = self.params.get(&p.name) {
                block[i + 1] = value.to_vec4();
            }
        }
        Ok(block)
    }

    /// Parses a `.matinst.ron` document (newer versions rejected, older ones migrated).
    ///
    /// # Errors
    ///
    /// [`FormatError`].
    pub fn from_ron(text: &str) -> Result<Self, FormatError> {
        let found = version::peek_ron_version(text).map_err(FormatError::Ron)?;
        if found > MATINST_FORMAT_VERSION {
            return Err(FormatError::NewerVersion {
                found,
                expected: MATINST_FORMAT_VERSION,
            });
        }
        let mut instance: Self = ron::from_str(text).map_err(|e| FormatError::Ron(e.to_string()))?;
        if instance.format_version < MATINST_FORMAT_VERSION {
            instance.format_version = version::migrate(
                &mut instance,
                found,
                builtin_instance_migrations(),
                MATINST_FORMAT_VERSION,
            )
            .map_err(|e| FormatError::Migration(e.to_string()))?;
        }
        Ok(instance)
    }

    /// Serialises to pretty RON.
    ///
    /// # Errors
    ///
    /// [`FormatError::Ron`].
    pub fn to_ron(&self) -> Result<String, FormatError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| FormatError::Ron(e.to_string()))
    }
}

/// Copies keys from `src` that `dst` does not already hold.
fn fill_missing<V: Clone>(dst: &mut BTreeMap<String, V>, src: &BTreeMap<String, V>) {
    for (key, value) in src {
        dst.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

/// Merges `start` with its parent instances. A key set on the child wins.
///
/// `start_path` is the path of `start` (the instance already in hand), compared as written.
/// This function does not canonicalize it. When `start_path` names an instance, it is already
/// visited: the loader is not called for it, and a parent that names it again is
/// [`InstanceError::Cycle`] (`instance_cycle`).
///
/// `load` reads one `.matinst.ron` by the parent path and returns that file as stored (it does
/// not walk further). The walk stops at the first parent that does not end with `.matinst.ron`:
/// that string is a graph path or a library name, and it becomes the result's `parent`. The
/// result's `format_version` is [`MATINST_FORMAT_VERSION`]. `params`, `textures` and `switches`
/// hold every key from the chain.
///
/// At most [`MATINST_CHAIN_MAX_LEVELS`] instances are visited, counting `start`. A path seen
/// twice returns [`InstanceError::Cycle`] (`instance_cycle`), including when that repeat is what
/// would have been the next level past the cap. The cycle check runs before the depth check, so
/// an eight-file ring back to `start_path` is a cycle and not depth. A new parent past the cap
/// returns [`InstanceError::ChainDepth`] (`instance_chain_depth`) and is not loaded. A loader
/// error returns [`InstanceError::Parent`] (`instance_parent`).
///
/// # Errors
///
/// [`InstanceError::Cycle`], [`InstanceError::ChainDepth`] or [`InstanceError::Parent`].
#[must_use = "the merged instance is the resolved chain"]
pub fn resolve_chain(
    start: &MaterialInstance,
    start_path: &str,
    load: &mut dyn FnMut(&str) -> Result<MaterialInstance, InstanceError>,
) -> Result<MaterialInstance, InstanceError> {
    let mut merged = start.clone();
    let mut next_parent = start.parent.clone();
    let mut seen = BTreeSet::new();
    // `start` counts toward the cap, but this walk does not load it. Record its path
    // before the depth check, or an eight-file ring back to the start is `ChainDepth`.
    if parent_names_instance(start_path) {
        seen.insert(start_path.to_string());
    }
    let mut level = 1u32;
    loop {
        if !parent_names_instance(&next_parent) {
            break;
        }
        if seen.contains(&next_parent) {
            return Err(InstanceError::Cycle { path: next_parent });
        }
        if level >= MATINST_CHAIN_MAX_LEVELS {
            return Err(InstanceError::ChainDepth);
        }
        seen.insert(next_parent.clone());
        let loaded = load(&next_parent).map_err(|err| InstanceError::Parent {
            path: next_parent,
            message: err.to_string(),
        })?;
        fill_missing(&mut merged.params, &loaded.params);
        fill_missing(&mut merged.textures, &loaded.textures);
        fill_missing(&mut merged.switches, &loaded.switches);
        next_parent = loaded.parent;
        level += 1;
    }
    merged.parent = next_parent;
    merged.format_version = MATINST_FORMAT_VERSION;
    Ok(merged)
}

/// v1 → v2: `switches` is optional (no overrides), so the step only moves the version.
fn v1_to_v2(_instance: &mut MaterialInstance) -> Result<(), String> {
    Ok(())
}

/// v2 → v3: stored fields are unchanged, so the step only moves the version.
fn v2_to_v3(_instance: &mut MaterialInstance) -> Result<(), String> {
    Ok(())
}

/// The built-in migrator chain for `.matinst.ron`.
#[must_use]
pub fn builtin_instance_migrations() -> &'static [VersionStep<MaterialInstance>] {
    &[
        VersionStep {
            from: 1,
            to: 2,
            migrate: v1_to_v2,
        },
        VersionStep {
            from: 2,
            to: 3,
            migrate: v2_to_v3,
        },
    ]
}

/// The `from` versions of [`builtin_instance_migrations`].
#[must_use]
pub fn matinst_migration_sources() -> Vec<u32> {
    builtin_instance_migrations().iter().map(|s| s.from).collect()
}

/// The serde fingerprint of `.matinst.ron` (hashed by `cargo xtask check-formats`).
#[must_use]
pub fn matinst_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<MaterialInstance>(),
        serde_variant_names::<ParamValue>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{ColorSpace, ParamDecl, TextureDecl};

    fn parent() -> MaterialGraph {
        let mut graph = MaterialGraph::new("parent");
        graph
            .params
            .push(ParamDecl::new("tint", ParamValue::Color([0.5, 0.5, 0.5])));
        graph
            .params
            .push(ParamDecl::new("roughness", ParamValue::Float(0.7)));
        graph.textures.push(TextureDecl {
            name: "albedo".into(),
            path: "a.png".into(),
            color_space: ColorSpace::Srgb,
        });
        graph
    }

    /// Instances 1 (the start) through `depth`. Each parents the next. The last parents `graph`.
    fn instance_chain(depth: u32, graph: &str) -> (MaterialInstance, BTreeMap<String, MaterialInstance>) {
        let mut files = BTreeMap::new();
        let mut parent_path = graph.to_string();
        for level in (2..=depth).rev() {
            let name = format!("level{level}.matinst.ron");
            files.insert(name.clone(), MaterialInstance::new(parent_path));
            parent_path = name;
        }
        let start = if depth == 1 {
            MaterialInstance::new(graph)
        } else {
            MaterialInstance::new(parent_path)
        };
        (start, files)
    }

    #[test]
    fn overrides_replace_defaults_in_slot_order() {
        let mut instance = MaterialInstance::new("parent.matgraph.ron");
        instance.set("roughness", ParamValue::Float(0.2));
        let block = instance.param_block(&parent(), 1.5).expect("block");
        assert_eq!(block[0][0], 1.5);
        assert_eq!(block[1], [0.5, 0.5, 0.5, 0.0]);
        assert_eq!(block[2], [0.2, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn a_vec3_may_override_a_colour_but_types_must_match() {
        let graph = parent();
        let mut ok = MaterialInstance::new("p");
        ok.set("tint", ParamValue::Vec3([1.0, 0.0, 0.0]));
        assert!(ok.validate(&graph).is_ok());
        let mut bad = MaterialInstance::new("p");
        bad.set("roughness", ParamValue::Vec2([1.0, 0.0]));
        assert!(matches!(
            bad.validate(&graph),
            Err(InstanceError::TypeMismatch { .. })
        ));
        let mut unknown = MaterialInstance::new("p");
        unknown.set("gloss", ParamValue::Float(1.0));
        assert_eq!(
            unknown.validate(&graph),
            Err(InstanceError::UnknownParam("gloss".into()))
        );
        let mut tex = MaterialInstance::new("p");
        tex.textures.insert("normal".into(), "n.png".into());
        assert_eq!(
            tex.validate(&graph),
            Err(InstanceError::UnknownTexture("normal".into()))
        );
        let mut nan = MaterialInstance::new("p");
        nan.set("roughness", ParamValue::Float(f32::NAN));
        assert_eq!(
            nan.validate(&graph),
            Err(InstanceError::NotFinite("roughness".into()))
        );
    }

    #[test]
    fn instances_round_trip_and_reject_newer_versions() {
        let mut instance = MaterialInstance::new("rock.matgraph.ron");
        instance.set("tint", ParamValue::Color([0.08, 0.052, 0.034]));
        instance.textures.insert("albedo".into(), "rock_b.png".into());
        let text = instance.to_ron().expect("write");
        assert_eq!(MaterialInstance::from_ron(&text).expect("read"), instance);
        assert!(matches!(
            MaterialInstance::from_ron("(format_version: 4, parent: \"x\")"),
            Err(FormatError::NewerVersion {
                found: 4,
                expected: 3
            })
        ));
        assert!(matinst_schema_fingerprint().contains("switches"));
        assert_eq!(matinst_migration_sources(), vec![1, 2]);
        let v1 = MaterialInstance::from_ron("(format_version: 1, parent: \"x\")").expect("v1 reads");
        assert_eq!(v1.format_version, 3);
        assert!(v1.switches.is_empty());
        let v2 = MaterialInstance::from_ron(
            "(format_version: 2, parent: \"materials/scatter_rock.matgraph.ron\", params: { \"roughness\": Float(0.95) })",
        )
        .expect("v2 reads");
        assert_eq!(v2.format_version, 3);
        assert_eq!(v2.params.get("roughness"), Some(&ParamValue::Float(0.95)));
        let resaved = v2.to_ron().expect("resave");
        assert!(resaved.contains("format_version: 3"));
        assert_eq!(MaterialInstance::from_ron(&resaved).expect("resave reads"), v2);
    }

    #[test]
    fn switch_overrides_must_name_a_declared_switch() {
        let mut graph = parent();
        graph.switches.push(crate::format::SwitchDecl {
            name: "wear".into(),
            default: true,
            tiers: Default::default(),
        });
        let mut instance = MaterialInstance::new("p");
        instance.switches.insert("wear".into(), false);
        assert!(instance.validate(&graph).is_ok());
        instance.switches.insert("rust".into(), true);
        assert_eq!(
            instance.validate(&graph),
            Err(InstanceError::UnknownSwitch("rust".into()))
        );
    }

    #[test]
    fn chain_child_wins_over_parent_over_graph_defaults() {
        let mut graph = parent();
        graph.params.push(ParamDecl::new("metal", ParamValue::Float(0.0)));
        graph.switches.push(crate::format::SwitchDecl {
            name: "wear".into(),
            default: true,
            tiers: std::collections::BTreeMap::new(),
        });

        let mut grand = MaterialInstance::new("rock.matgraph.ron");
        grand.set("tint", ParamValue::Color([0.0, 0.0, 1.0]));
        grand.set("metal", ParamValue::Float(0.4));
        grand.textures.insert("albedo".into(), "grand.png".into());
        grand.switches.insert("wear".into(), false);
        grand.format_version = 2;

        let mut mid = MaterialInstance::new("grand.matinst.ron");
        mid.set("tint", ParamValue::Color([1.0, 0.0, 0.0]));
        mid.textures.insert("albedo".into(), "parent.png".into());

        let mut child = MaterialInstance::new("mid.matinst.ron");
        child.set("roughness", ParamValue::Float(0.2));
        child.switches.insert("wear".into(), true);

        let mut loads = Vec::new();
        let resolved = resolve_chain(&child, "child.matinst.ron", &mut |path| {
            loads.push(path.to_string());
            match path {
                "mid.matinst.ron" => Ok(mid.clone()),
                "grand.matinst.ron" => Ok(grand.clone()),
                other => Err(InstanceError::UnknownParam(other.to_string())),
            }
        })
        .expect("chain");
        assert_eq!(loads, ["mid.matinst.ron", "grand.matinst.ron"]);
        assert_eq!(resolved.format_version, MATINST_FORMAT_VERSION);
        assert_eq!(resolved.parent, "rock.matgraph.ron");
        assert_eq!(
            resolved.params.get("tint"),
            Some(&ParamValue::Color([1.0, 0.0, 0.0]))
        );
        assert_eq!(resolved.params.get("roughness"), Some(&ParamValue::Float(0.2)));
        assert_eq!(resolved.params.get("metal"), Some(&ParamValue::Float(0.4)));
        assert_eq!(
            resolved.textures.get("albedo").map(String::as_str),
            Some("parent.png")
        );
        assert_eq!(resolved.switches.get("wear"), Some(&true));

        let block = resolved.param_block(&graph, 0.0).expect("block");
        assert_eq!(block[1], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(block[2], [0.2, 0.0, 0.0, 0.0]);
        assert_eq!(block[3], [0.4, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn chain_stops_at_a_graph_and_ignores_a_different_suffix() {
        let start = MaterialInstance::new("rock.matgraph.ron");
        let mut loads = 0u32;
        let resolved = resolve_chain(&start, "start.matinst.ron", &mut |_| {
            loads += 1;
            Err(InstanceError::ChainDepth)
        })
        .expect("graph parent");
        assert_eq!(loads, 0);
        assert_eq!(resolved.parent, "rock.matgraph.ron");

        let library = MaterialInstance::new("Rock");
        let resolved = resolve_chain(&library, "start.matinst.ron", &mut |_| {
            loads += 1;
            Err(InstanceError::ChainDepth)
        })
        .expect("library name");
        assert_eq!(loads, 0);
        assert_eq!(resolved.parent, "Rock");

        let odd = MaterialInstance::new("wet.MATINST.RON");
        let resolved = resolve_chain(&odd, "start.matinst.ron", &mut |_| {
            loads += 1;
            Err(InstanceError::ChainDepth)
        })
        .expect("suffix is case-sensitive");
        assert_eq!(loads, 0);
        assert!(!parent_names_instance("wet.MATINST.RON"));
        assert!(parent_names_instance("wet.matinst.ron"));
        assert_eq!(resolved.parent, "wet.MATINST.RON");
    }

    #[test]
    fn chain_of_eight_resolves_and_a_ninth_is_instance_chain_depth() {
        let (start, files) = instance_chain(8, "rock.matgraph.ron");
        let mut loads = Vec::new();
        let resolved = resolve_chain(&start, "level1.matinst.ron", &mut |path| {
            loads.push(path.to_string());
            files
                .get(path)
                .cloned()
                .ok_or_else(|| InstanceError::UnknownParam(path.to_string()))
        })
        .expect("eight");
        assert_eq!(loads.len(), 7);
        assert_eq!(resolved.parent, "rock.matgraph.ron");
        assert_eq!(resolved.format_version, 3);

        let (deep, deep_files) = instance_chain(9, "rock.matgraph.ron");
        let mut deep_loads = Vec::new();
        let err = resolve_chain(&deep, "level1.matinst.ron", &mut |path| {
            deep_loads.push(path.to_string());
            deep_files
                .get(path)
                .cloned()
                .ok_or_else(|| InstanceError::UnknownParam(path.to_string()))
        })
        .expect_err("nine");
        assert_eq!(err, InstanceError::ChainDepth);
        assert_eq!(err.code(), "instance_chain_depth");
        assert!(err.to_string().contains(&MATINST_CHAIN_MAX_LEVELS.to_string()));
        assert_eq!(deep_loads.len(), 7);
        assert!(!deep_loads.iter().any(|p| p == "level9.matinst.ron"));
    }

    #[test]
    fn chain_cycle_is_instance_cycle() {
        let start = MaterialInstance::new("self.matinst.ron");
        let mut loads = 0u32;
        let err = resolve_chain(&start, "self.matinst.ron", &mut |_| {
            loads += 1;
            Ok(start.clone())
        })
        .expect_err("self");
        assert_eq!(loads, 0, "the start path is already visited");
        assert_eq!(
            err,
            InstanceError::Cycle {
                path: "self.matinst.ron".into()
            }
        );
        assert_eq!(err.code(), "instance_cycle");

        // A different file whose parent document points at itself still loads that parent once.
        let draft = MaterialInstance::new("self.matinst.ron");
        let mut parent_loads = 0u32;
        let err = resolve_chain(&draft, "draft.matinst.ron", &mut |path| {
            parent_loads += 1;
            assert_eq!(path, "self.matinst.ron");
            Ok(start.clone())
        })
        .expect_err("parent file points at itself");
        assert_eq!(parent_loads, 1);
        assert_eq!(
            err,
            InstanceError::Cycle {
                path: "self.matinst.ron".into()
            }
        );
        assert_eq!(err.code(), "instance_cycle");

        let mut a = MaterialInstance::new("b.matinst.ron");
        a.set("roughness", ParamValue::Float(0.2));
        let mut b = MaterialInstance::new("a.matinst.ron");
        b.set("tint", ParamValue::Color([1.0, 0.0, 0.0]));
        let err = resolve_chain(&a, "a.matinst.ron", &mut |path| match path {
            "b.matinst.ron" => Ok(b.clone()),
            "a.matinst.ron" => Ok(a.clone()),
            other => Err(InstanceError::UnknownParam(other.to_string())),
        })
        .expect_err("two files");
        assert_eq!(err.code(), "instance_cycle");
        assert!(matches!(err, InstanceError::Cycle { .. }));

        let (start, mut files) = instance_chain(8, "rock.matgraph.ron");
        files.get_mut("level8.matinst.ron").expect("level 8").parent = "level2.matinst.ron".into();
        let err = resolve_chain(&start, "level1.matinst.ron", &mut |path| {
            files
                .get(path)
                .cloned()
                .ok_or_else(|| InstanceError::UnknownParam(path.to_string()))
        })
        .expect_err("cycle at the cap");
        assert_eq!(
            err,
            InstanceError::Cycle {
                path: "level2.matinst.ron".into()
            }
        );
        assert_eq!(err.code(), "instance_cycle");
    }

    /// Eight files, each parenting the next, and the last parenting the first.
    /// The start is already on the walk. Coming back to it is `instance_cycle`
    /// on that path, and the walk must not load it again. A new ninth file stays
    /// `instance_chain_depth` (see the depth test above).
    #[test]
    fn an_eight_instance_ring_back_to_the_start_is_instance_cycle() {
        let mut files = BTreeMap::new();
        for level in 1..=8 {
            let next = if level == 8 { 1 } else { level + 1 };
            files.insert(
                format!("level{level}.matinst.ron"),
                MaterialInstance::new(format!("level{next}.matinst.ron")),
            );
        }
        let start = files.get("level1.matinst.ron").expect("level 1").clone();
        let mut loads = Vec::new();
        let err = resolve_chain(&start, "level1.matinst.ron", &mut |path| {
            loads.push(path.to_string());
            files
                .get(path)
                .cloned()
                .ok_or_else(|| InstanceError::UnknownParam(path.to_string()))
        })
        .expect_err("ring");
        assert_eq!(err.code(), "instance_cycle", "loads={loads:?} err={err}");
        assert_eq!(
            err,
            InstanceError::Cycle {
                path: "level1.matinst.ron".into()
            }
        );
        assert!(
            !loads.iter().any(|p| p == "level1.matinst.ron"),
            "the start is already on the walk and must not be loaded again: {loads:?}"
        );
    }

    /// The same ring one file shorter. The start path is visited before the walk, so the
    /// cycle is reported without loading `level1` and without using the eighth slot.
    #[test]
    fn a_seven_instance_ring_back_to_the_start_is_instance_cycle() {
        let mut files = BTreeMap::new();
        for level in 1..=7 {
            let next = if level == 7 { 1 } else { level + 1 };
            files.insert(
                format!("level{level}.matinst.ron"),
                MaterialInstance::new(format!("level{next}.matinst.ron")),
            );
        }
        let start = files.get("level1.matinst.ron").expect("level 1").clone();
        let mut loads = Vec::new();
        let err = resolve_chain(&start, "level1.matinst.ron", &mut |path| {
            loads.push(path.to_string());
            files
                .get(path)
                .cloned()
                .ok_or_else(|| InstanceError::UnknownParam(path.to_string()))
        })
        .expect_err("ring of seven");
        assert_eq!(err.code(), "instance_cycle");
        assert_eq!(
            err,
            InstanceError::Cycle {
                path: "level1.matinst.ron".into()
            }
        );
        assert_eq!(
            loads,
            (2..=7)
                .map(|level| format!("level{level}.matinst.ron"))
                .collect::<Vec<_>>()
        );
    }

    /// Locks the eight-file ring's load list. The pin above checks the code, the path and
    /// that `level1` is not loaded. This checks the other seven files are loaded, in order,
    /// and that no ninth path is invented.
    #[test]
    fn an_eight_instance_ring_loads_level2_through_level8() {
        let mut files = BTreeMap::new();
        for level in 1..=8 {
            let next = if level == 8 { 1 } else { level + 1 };
            files.insert(
                format!("level{level}.matinst.ron"),
                MaterialInstance::new(format!("level{next}.matinst.ron")),
            );
        }
        let start = files.get("level1.matinst.ron").expect("level 1").clone();
        let mut loads = Vec::new();
        let err = resolve_chain(&start, "level1.matinst.ron", &mut |path| {
            loads.push(path.to_string());
            files
                .get(path)
                .cloned()
                .ok_or_else(|| InstanceError::UnknownParam(path.to_string()))
        })
        .expect_err("ring");
        assert_eq!(
            loads,
            (2..=8)
                .map(|level| format!("level{level}.matinst.ron"))
                .collect::<Vec<_>>()
        );
        assert_eq!(err.code(), "instance_cycle");
    }

    #[test]
    fn chain_missing_parent_is_instance_parent() {
        let start = MaterialInstance::new("gone.matinst.ron");
        let err = resolve_chain(&start, "start.matinst.ron", &mut |_| {
            Err(InstanceError::ChainDepth)
        })
        .expect_err("missing");
        assert_eq!(err.code(), "instance_parent");
        assert!(matches!(
            err,
            InstanceError::Parent { ref path, .. } if path == "gone.matinst.ron"
        ));
    }

    #[test]
    fn every_instance_error_has_a_protocol_code() {
        let samples = [
            InstanceError::UnknownParam("a".into()),
            InstanceError::TypeMismatch {
                name: "a".into(),
                expected: ValueType::Float,
                found: ValueType::Vec2,
            },
            InstanceError::NotFinite("a".into()),
            InstanceError::UnknownTexture("a".into()),
            InstanceError::UnknownSwitch("a".into()),
            InstanceError::Cycle {
                path: "a.matinst.ron".into(),
            },
            InstanceError::ChainDepth,
            InstanceError::Parent {
                path: "a.matinst.ron".into(),
                message: "missing".into(),
            },
        ];
        for err in samples {
            let code = err.code();
            assert!(!code.is_empty());
            assert!(
                code.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            );
        }
    }
}
