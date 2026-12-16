// SPDX-License-Identifier: MPL-2.0
//! The editor's DSP canvas model. Nodes and wires refer back to their authored mixer,
//! DSP or patch entries so the canvas can dispatch edits through the owning model.

use std::collections::{BTreeMap, BTreeSet};

use regia_audio::bus_meter::BusMeterReading;
use regia_audio::dsp_graph::{AudioGraphDef, DspGraphLayout, DspGraphView, DspTarget, LayoutPos};
use regia_audio::{AudioPatchDef, BusEffect, BusLayout, PatchLayerKind, SendTap};
use serde::Serialize;

use crate::audio_mixer_panel::chain::tap_name;

/// A complete projection of one canvas tab.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct CanvasGraph {
    pub(crate) nodes: Vec<CanvasNode>,
    pub(crate) wires: Vec<CanvasWire>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CanvasNode {
    pub(crate) key: String,
    pub(crate) at: Option<LayoutPos>,
    #[serde(flatten)]
    pub(crate) data: NodeData,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum NodeData {
    Bus {
        name: String,
        volume_db: f32,
        muted: bool,
        effects: Vec<EffectSlot>,
        meter: Meter,
    },
    SendBus {
        name: String,
        effects: Vec<EffectSlot>,
    },
    Effect {
        bus: String,
        send_bus: bool,
        #[serde(flatten)]
        effect: EffectSlot,
    },
    MixerOutput,
    Modulator {
        name: String,
        source: Option<&'static str>,
    },
    PatchTarget {
        patch: String,
        parameter: String,
    },
    PatchParameter {
        index: usize,
        name: String,
        min: f32,
        max: f32,
        smoothing_secs: f32,
    },
    PatchLayer {
        index: usize,
        name: String,
        layer_kind: Option<PatchLayerKind>,
        problem: Option<String>,
        volume_db: f32,
    },
    PatchOutput {
        bus: String,
    },
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct EffectSlot {
    pub(crate) slot: usize,
    pub(crate) effect_kind: &'static str,
    pub(crate) bypassed: bool,
}

impl EffectSlot {
    fn of(slot: usize, effect: &BusEffect) -> Self {
        Self {
            slot,
            effect_kind: effect.kind(),
            bypassed: effect.is_bypassed(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Meter {
    pub(crate) peak_db: f32,
    pub(crate) rms_db: f32,
    pub(crate) short_term_lufs: f32,
}

impl From<BusMeterReading> for Meter {
    fn from(reading: BusMeterReading) -> Self {
        let reading = reading.floored();
        Self {
            peak_db: reading.peak_db,
            rms_db: reading.rms_db,
            short_term_lufs: reading.short_term_lufs,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CanvasWire {
    pub(crate) from: String,
    pub(crate) to: String,
    #[serde(flatten)]
    pub(crate) data: WireData,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum WireData {
    Signal,
    Send {
        bus: String,
        volume_db: f32,
        #[serde(serialize_with = "serialize_tap")]
        tap: SendTap,
    },
    Modulation {
        index: usize,
        target: String,
        amount: f32,
        enabled: bool,
        curve: Option<Vec<(f32, f32)>>,
    },
    PatchCurve {
        curve_kind: CurveKind,
        index: usize,
        points: Vec<(f32, f32)>,
    },
    PatchCrossfade,
    PatchTrigger,
    PatchOutput,
}

fn serialize_tap<S: serde::Serializer>(tap: &SendTap, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(tap_name(*tap))
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CurveKind {
    Volume,
    Pitch,
    Filter,
}

impl CanvasGraph {
    fn push_node(&mut self, key: String, data: NodeData) {
        self.nodes.push(CanvasNode { key, at: None, data });
    }

    fn wire(&mut self, from: &str, to: &str, data: WireData) {
        self.wires.push(CanvasWire {
            from: from.to_owned(),
            to: to.to_owned(),
            data,
        });
    }

    fn chain_output(
        &mut self,
        bus: &str,
        send_bus: bool,
        effects: &[BusEffect],
        from: &str,
        free: bool,
    ) -> String {
        let mut output = from.to_owned();
        if free {
            for (slot, effect) in effects.iter().enumerate() {
                let key = format!("effect:{from}:{slot}");
                self.push_node(
                    key.clone(),
                    NodeData::Effect {
                        bus: bus.to_owned(),
                        send_bus,
                        effect: EffectSlot::of(slot, effect),
                    },
                );
                self.wire(&output, &key, WireData::Signal);
                output = key;
            }
        }
        output
    }
}

fn chain_slots(effects: &[BusEffect], free: bool) -> Vec<EffectSlot> {
    if free {
        Vec::new()
    } else {
        effects
            .iter()
            .enumerate()
            .map(|(i, fx)| EffectSlot::of(i, fx))
            .collect()
    }
}

const MIXER_OUTPUT: &str = "mixer:output";
const PATCH_OUTPUT: &str = "patch:output";

/// Projects the current mixer and the optional DSP document. The caller supplies meter readings
/// from the same world as the Audio Mixer dock.
pub(crate) fn mixer_graph(
    layout: &BusLayout,
    def: Option<&AudioGraphDef>,
    meter: impl Fn(&str) -> BusMeterReading,
) -> CanvasGraph {
    let _span = tracing::debug_span!("editor.dsp_mixer_canvas_model").entered();
    let mut graph = CanvasGraph::default();
    let free = def.is_some_and(|def| def.layout.view == DspGraphView::Free);
    let sends: BTreeSet<&str> = layout.send_buses.iter().map(|b| b.name.as_str()).collect();
    for bus in &layout.buses {
        let key = format!("bus:{}", bus.name);
        graph.push_node(
            key.clone(),
            NodeData::Bus {
                name: bus.name.clone(),
                volume_db: bus.volume_db,
                muted: bus.mute,
                effects: chain_slots(&bus.effects, free),
                meter: meter(&bus.name).into(),
            },
        );
        let to = bus.parent.as_ref().map(|parent| format!("bus:{parent}"));
        let output = graph.chain_output(&bus.name, false, &bus.effects, &key, free);
        graph.wire(&output, to.as_deref().unwrap_or(MIXER_OUTPUT), WireData::Signal);
        for send in &bus.sends {
            if sends.contains(send.bus.as_str()) {
                graph.wire(
                    &output,
                    &format!("send:{}", send.bus),
                    WireData::Send {
                        bus: bus.name.clone(),
                        volume_db: send.volume_db,
                        tap: send.tap,
                    },
                );
            }
        }
    }
    for bus in &layout.send_buses {
        let key = format!("send:{}", bus.name);
        graph.push_node(
            key.clone(),
            NodeData::SendBus {
                name: bus.name.clone(),
                effects: chain_slots(&bus.effects, free),
            },
        );
        let output = graph.chain_output(&bus.name, true, &bus.effects, &key, free);
        graph.wire(&output, MIXER_OUTPUT, WireData::Signal);
    }
    graph.push_node(MIXER_OUTPUT.to_owned(), NodeData::MixerOutput);
    if let Some(def) = def {
        add_modulations(&mut graph, def);
        for node in &mut graph.nodes {
            node.at = finite_position(def.layout.nodes.get(&node.key));
        }
    }
    graph
}

fn finite_position(at: Option<&LayoutPos>) -> Option<LayoutPos> {
    at.copied().filter(|at| at.x.is_finite() && at.y.is_finite())
}

fn add_modulations(graph: &mut CanvasGraph, def: &AudioGraphDef) {
    let mut modulators = BTreeSet::new();
    for m in &def.modulators {
        if modulators.insert(m.name.as_str()) {
            graph.push_node(
                format!("mod:{}", m.name),
                NodeData::Modulator {
                    name: m.name.clone(),
                    source: m.source().as_ref().map(|source| source.kind()),
                },
            );
        }
    }
    let mut keys: BTreeSet<String> = graph.nodes.iter().map(|node| node.key.clone()).collect();
    for (index, m) in def.modulations.iter().enumerate() {
        if !modulators.contains(m.from.as_str()) {
            continue;
        }
        let to = match &m.target {
            DspTarget::BusVolume { bus }
            | DspTarget::BusFilterCutoff { bus }
            | DspTarget::SendLevel { bus, .. } => format!("bus:{bus}"),
            DspTarget::PatchParameter { patch, parameter } => {
                // A length prefix keeps (patch, parameter) pairs distinct even with colons in names.
                let key = format!("patch_target:{}:{patch}{parameter}", patch.len());
                if keys.insert(key.clone()) {
                    graph.push_node(
                        key.clone(),
                        NodeData::PatchTarget {
                            patch: patch.clone(),
                            parameter: parameter.clone(),
                        },
                    );
                }
                key
            }
        };
        if keys.contains(&to) {
            graph.wire(
                &format!("mod:{}", m.from),
                &to,
                WireData::Modulation {
                    index,
                    target: m.target.label(),
                    amount: m.amount,
                    enabled: m.enabled,
                    curve: m.curve.clone(),
                },
            );
        }
    }
}

/// Builds the asset canvas from the stored patch body.
pub(crate) fn patch_graph(def: &AudioPatchDef) -> CanvasGraph {
    let _span = tracing::debug_span!("editor.dsp_patch_canvas_model").entered();
    let mut graph = CanvasGraph::default();
    let mut parameters = BTreeMap::new();
    for (index, p) in def.parameters.iter().enumerate() {
        let key = format!("param:{index}");
        parameters.entry(p.name.as_str()).or_insert_with(|| key.clone());
        graph.push_node(
            key,
            NodeData::PatchParameter {
                index,
                name: p.name.clone(),
                min: p.min,
                max: p.max,
                smoothing_secs: p.smoothing_secs,
            },
        );
    }
    for (index, layer) in def.layers.iter().enumerate() {
        let key = format!("layer:{index}");
        let (layer_kind, problem) = match layer.kind() {
            Ok(kind) => (Some(kind), None),
            Err(error) => (None, Some(error.to_string())),
        };
        graph.push_node(
            key.clone(),
            NodeData::PatchLayer {
                index,
                name: layer.name.clone(),
                layer_kind,
                problem,
                volume_db: layer.volume_db,
            },
        );
        for (curve_kind, curves) in [
            (CurveKind::Volume, &layer.volume_curves),
            (CurveKind::Pitch, &layer.pitch_curves),
            (CurveKind::Filter, &layer.filter_curves),
        ] {
            for (index, curve) in curves.iter().enumerate() {
                if let Some(from) = parameters.get(curve.parameter.as_str()) {
                    graph.wire(
                        from,
                        &key,
                        WireData::PatchCurve {
                            curve_kind,
                            index,
                            points: curve.points.clone(),
                        },
                    );
                }
            }
        }
        if !layer.keys.is_empty()
            && let Some(from) = layer.parameter.as_deref().and_then(|name| parameters.get(name))
        {
            graph.wire(from, &key, WireData::PatchCrossfade);
        }
        if let Some(from) = layer
            .one_shot
            .as_ref()
            .and_then(|shot| shot.trigger.parameter())
            .and_then(|name| parameters.get(name))
        {
            graph.wire(from, &key, WireData::PatchTrigger);
        }
        graph.wire(&key, PATCH_OUTPUT, WireData::PatchOutput);
    }
    graph.push_node(
        PATCH_OUTPUT.to_owned(),
        NodeData::PatchOutput {
            bus: def.bus.clone().unwrap_or_else(|| "Sfx".to_owned()),
        },
    );
    graph
}

/// Applies the current document's saved positions to a patch projection.
pub(crate) fn place_patch_layers(graph: &mut CanvasGraph, layout: &DspGraphLayout, path: &str) {
    let suffix = ".audiopatch.ron";
    let asset = path.strip_prefix("assets/").unwrap_or(path);
    let Some(asset) = asset.get(..asset.len().saturating_sub(suffix.len())) else {
        return;
    };
    let positions = layout.patches.get(asset);
    for node in &mut graph.nodes {
        if let NodeData::PatchLayer { name, .. } = &node.data {
            node.at = finite_position(positions.and_then(|positions| positions.get(name)));
        }
    }
}
