// SPDX-License-Identifier: MPL-2.0
//! The target registry: widgets register the screen rectangle of each control or panel an agent
//! call can act on, under a stable control id, every frame.
//!
//! While the presenter is on, [`crate::Presenter::begin_frame`] puts a collector in the egui
//! context's temporary data; [`register_rect`] and [`register_response`] add to it. While it is
//! off there is no collector and registering is one failed map lookup. Each frame's collection
//! becomes the snapshot the next frame's agent calls are resolved against, so a target is found
//! once it has been drawn once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use egui::accesskit::NodeId;
use egui::{Context, Id, LayerId, Rect};

/// What kind of screen area a target is; panels are outlined inside their edge, controls
/// outside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    /// A button, field, menu entry or other single control.
    Control,
    /// A panel, window or other large area.
    Panel,
}

/// One registered target: where it was drawn this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    /// The screen rectangle in points.
    pub rect: Rect,
    /// The egui layer it was drawn on (the highlight is painted on the same layer).
    pub layer: LayerId,
    /// Control or panel.
    pub kind: TargetKind,
    /// The accessibility node of the widget drawn there. An opener needs it: the presenter presses the widget
    /// with an accessibility click, so it opens as it does for a screen reader's user.
    pub widget: Option<NodeId>,
    /// Whether it is on screen; false for a widget scrolled out of its area.
    pub visible: bool,
}

/// Targets keyed by control id.
#[derive(Clone, Debug, Default)]
pub struct TargetRegistry {
    targets: HashMap<String, Target>,
}

impl TargetRegistry {
    /// Records `target` under `id`. A non-positive rectangle (a collapsed or clipped widget) is
    /// ignored. When the same id is drawn twice in a frame, the copy on the higher-ordered layer
    /// wins (a popup over its panel); on the same order a visible copy beats one scrolled out of
    /// view, and otherwise the later draw wins.
    pub fn insert(&mut self, id: &str, target: Target) {
        if !target.rect.is_positive() {
            return;
        }
        match self.targets.get_mut(id) {
            Some(existing) if target.layer.order < existing.layer.order => {}
            Some(existing)
                if target.layer.order == existing.layer.order && existing.visible && !target.visible => {}
            Some(existing) => *existing = target,
            None => {
                self.targets.insert(id.to_owned(), target);
            }
        }
    }

    /// The target registered under `id`, if any was drawn.
    pub fn get(&self, id: &str) -> Option<&Target> {
        self.targets.get(id)
    }

    /// How many targets are registered.
    pub fn len(&self) -> usize {
        self.targets.len()
    }

    /// Whether no target is registered.
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

/// The collector shared between the presenter and the widgets drawing this frame.
pub(crate) type Collector = Arc<Mutex<TargetRegistry>>;

/// The egui temporary-data key of the collector.
pub(crate) fn collector_id() -> Id {
    Id::new("regia_presenter.targets")
}

/// Registers `rect` on `layer` as the target `id` for this frame. Returns at once when the
/// presenter is off.
pub fn register_rect(ctx: &Context, id: &str, rect: Rect, layer: LayerId, kind: TargetKind) {
    let Some(collector) = ctx.data(|data| data.get_temp::<Collector>(collector_id())) else {
        return;
    };
    collector.lock().unwrap_or_else(PoisonError::into_inner).insert(
        id,
        Target {
            rect,
            layer,
            kind,
            widget: None,
            visible: true,
        },
    );
}

/// Whether the presenter is on and collects targets this frame, for a widget whose control id
/// takes work to build.
pub fn collecting(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp::<Collector>(collector_id()))
        .is_some()
}

/// Registers `target` as it is, for a host that finds its widgets by another way than their
/// responses (for example the accessibility tree). Returns at once when the presenter is off.
pub fn register_target(ctx: &Context, id: &str, target: Target) {
    let Some(collector) = ctx.data(|data| data.get_temp::<Collector>(collector_id())) else {
        return;
    };
    collector
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, target);
}

/// The share of a widget's height that must be inside its scroll area for it to count as visible.
const VISIBLE_SHARE: f32 = 0.6;

/// Whether `shown`, the part of a widget inside its clip area, is enough of `rect` to point at.
pub fn shows_enough(rect: Rect, shown: Rect) -> bool {
    shown.is_positive() && shown.height() >= rect.height() * VISIBLE_SHARE
}

/// Registers a widget's response as the control target `id` for this frame. A control the
/// presenter must press or scroll to is registered this way, with its widget. Returns at once
/// when the presenter is off.
pub fn register_response(id: &str, response: &egui::Response) {
    if !collecting(&response.ctx) {
        return;
    }
    let shown = response.interact_rect.intersect(response.rect);
    let visible = shows_enough(response.rect, shown);
    register_target(
        &response.ctx,
        id,
        Target {
            rect: if visible { shown } else { response.rect },
            layer: response.layer_id,
            kind: TargetKind::Control,
            widget: Some(response.id.accesskit_id()),
            visible,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Order, pos2};

    fn target(order: Order, x: f32) -> Target {
        Target {
            rect: Rect::from_min_max(pos2(x, 0.0), pos2(x + 10.0, 10.0)),
            layer: LayerId::new(order, Id::new("layer")),
            kind: TargetKind::Control,
            widget: None,
            visible: true,
        }
    }

    #[test]
    fn lookup_finds_registered_targets_and_misses_others() {
        let mut registry = TargetRegistry::default();
        registry.insert("file.save", target(Order::Middle, 0.0));
        assert_eq!(registry.get("file.save"), Some(&target(Order::Middle, 0.0)));
        assert!(registry.get("file.open").is_none());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn higher_layer_wins_and_empty_rects_are_ignored() {
        let mut registry = TargetRegistry::default();
        registry.insert("a", target(Order::Foreground, 0.0));
        registry.insert("a", target(Order::Middle, 50.0));
        assert_eq!(registry.get("a").map(|t| t.rect.min.x), Some(0.0));
        registry.insert("a", target(Order::Foreground, 70.0));
        assert_eq!(registry.get("a").map(|t| t.rect.min.x), Some(70.0));
        registry.insert(
            "b",
            Target {
                rect: Rect::NOTHING,
                ..target(Order::Middle, 0.0)
            },
        );
        assert!(registry.get("b").is_none());
    }

    #[test]
    fn registering_without_a_running_presenter_is_a_no_op() {
        let ctx = Context::default();
        register_rect(
            &ctx,
            "a",
            Rect::from_min_max(pos2(0.0, 0.0), pos2(5.0, 5.0)),
            LayerId::background(),
            TargetKind::Panel,
        );
        assert!(
            ctx.data(|data| data.get_temp::<Collector>(collector_id()))
                .is_none()
        );
    }
}
