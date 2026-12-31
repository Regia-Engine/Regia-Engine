// SPDX-License-Identifier: MPL-2.0
//! Scrolling a panel's list to a position for agents (ADR-16904): `editor.scroll_view`.
//!
//! Selecting an item scrolls it into view, which changes the selection the person is working with.
//! Here a panel only moves its view. A panel records where its scroll area is after it draws it, and
//! asks for a waiting position before it draws the next one, so a request is applied by the panel
//! itself, in the frame after the call.

use std::collections::BTreeMap;

use regia_agent::protocol::{NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::{Resource, World, bevy_ecs};
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// The error code of a view no panel has drawn.
pub const SCROLL_VIEW_NOT_DRAWN: &str = "scroll_view_not_drawn";

/// A list an agent can scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScrollView {
    /// The Outliner's rows.
    Outliner,
    /// The Content Browser's rows or tiles.
    Content,
    /// The sequence timeline: tracks down, time across.
    SequenceTimeline,
}

impl ScrollView {
    /// Every view.
    pub const ALL: [Self; 3] = [Self::Outliner, Self::Content, Self::SequenceTimeline];

    /// The name agents use.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Outliner => "outliner",
            Self::Content => "content",
            Self::SequenceTimeline => "sequence_timeline",
        }
    }
}

/// The position asked for on each axis, in points from the start; `None` leaves the axis.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScrollRequest {
    /// Points from the left.
    pub x: Option<f32>,
    /// Points from the top.
    pub y: Option<f32>,
}

/// One drawn view.
#[derive(Debug, Clone, Copy, Default)]
struct Drawn {
    offset: egui::Vec2,
    max: egui::Vec2,
    request: ScrollRequest,
}

/// Where each drawn view is, by view and panel instance.
#[derive(Resource, Debug, Default)]
pub struct ViewScrolls {
    views: BTreeMap<(ScrollView, u8), Drawn>,
}

/// Takes the position waiting for `view` in the panel instance being drawn. The panel applies it to
/// the scroll area it is about to show.
pub fn take_request(world: &mut World, view: ScrollView) -> ScrollRequest {
    let instance = crate::panel_instances::drawing_instance(world);
    // Read first: a panel asks on every frame, and a write would mark the resource changed.
    if world
        .get_resource::<ViewScrolls>()
        .and_then(|scrolls| scrolls.views.get(&(view, instance)))
        .is_none_or(|drawn| drawn.request == ScrollRequest::default())
    {
        return ScrollRequest::default();
    }
    world
        .resource_mut::<ViewScrolls>()
        .views
        .get_mut(&(view, instance))
        .map(|drawn| std::mem::take(&mut drawn.request))
        .unwrap_or_default()
}

/// Records where `view` is now, and how far it can go, for the panel instance being drawn.
pub fn record(world: &mut World, view: ScrollView, offset: egui::Vec2, max: egui::Vec2) {
    let instance = crate::panel_instances::drawing_instance(world);
    let mut scrolls = world.get_resource_or_insert_with(ViewScrolls::default);
    let drawn = scrolls.views.entry((view, instance)).or_default();
    drawn.offset = offset;
    drawn.max = max.max(egui::Vec2::ZERO);
}

/// [`record`] for a view that is one scroll area.
pub fn record_area<R>(world: &mut World, view: ScrollView, output: &egui::scroll_area::ScrollAreaOutput<R>) {
    let max = output.content_size - output.inner_rect.size();
    record(world, view, output.state.offset, max);
}

/// `editor.scroll_view { view, instance?, x?, y? }`.
fn scroll_view(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("view")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type("view", "outliner, content or sequence_timeline"))?;
    let view = ScrollView::ALL
        .into_iter()
        .find(|view| view.name() == name)
        .ok_or_else(|| {
            RpcError::invalid_params(format!(
                "no view named {name:?}; the views are outliner, content and sequence_timeline"
            ))
        })?;
    let instance = match params.get("instance") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| RpcError::wrong_type("instance", "a panel instance number, 0 to 255"))?,
    };
    let axis = |key: &str| match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(key, "a number of points")),
    };
    let (x, y) = (axis("x")?, axis("y")?);
    let not_drawn = || {
        RpcError::new(
            NOT_FOUND,
            SCROLL_VIEW_NOT_DRAWN,
            format!("the {name} view of instance {instance} has not been drawn"),
            "open the panel and bring its tab to the front, then call again",
        )
    };
    let mut scrolls = world.get_resource_mut::<ViewScrolls>().ok_or_else(not_drawn)?;
    let drawn = scrolls.views.get_mut(&(view, instance)).ok_or_else(not_drawn)?;
    if let Some(x) = x {
        drawn.request.x = Some(x.clamp(0.0, drawn.max.x));
    }
    if let Some(y) = y {
        drawn.request.y = Some(y.clamp(0.0, drawn.max.y));
    }
    Ok(json!({
        "view": name,
        "instance": instance,
        "x": drawn.request.x.unwrap_or(drawn.offset.x),
        "y": drawn.request.y.unwrap_or(drawn.offset.y),
        "max_x": drawn.max.x,
        "max_y": drawn.max.y,
        "queued": drawn.request != ScrollRequest::default(),
    }))
}

/// The agent methods of this module (`book/agents/agent-resources.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.scroll_view",
            tool: "scroll_view",
            description: "Scroll a panel's list to a position without changing the selection, or read where it is \
                (leave x and y out). Views: outliner, content (Content Browser) and sequence_timeline (tracks \
                down, time across). The panel moves in its next frame; a position past the end stops at the end.",
            params: &[
                ParamSchema {
                    name: "view",
                    kind: "string",
                    required: true,
                    description: "outliner, content or sequence_timeline.",
                },
                ParamSchema {
                    name: "instance",
                    kind: "number",
                    required: false,
                    description: "The panel instance when the panel is open more than once (default 0).",
                },
                ParamSchema {
                    name: "x",
                    kind: "number",
                    required: false,
                    description: "Points from the left; absent leaves the axis as it is.",
                },
                ParamSchema {
                    name: "y",
                    kind: "number",
                    required: false,
                    description: "Points from the top; absent leaves the axis as it is.",
                },
            ],
            result: "{ view, instance, x, y, max_x, max_y, queued }",
            mutating: false,
            permission: Permission::Read,
        },
        scroll_view as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        scroll_view(world, &params)
    }

    #[test]
    fn a_request_waits_for_the_panel_and_is_taken_once() {
        let mut world = World::new();
        let refused = call(&mut world, json!({ "view": "outliner" })).expect_err("not drawn");
        assert_eq!(refused.data.expect("data")["code"], SCROLL_VIEW_NOT_DRAWN);

        record(
            &mut world,
            ScrollView::Outliner,
            egui::vec2(0.0, 10.0),
            egui::vec2(0.0, 400.0),
        );
        let read = call(&mut world, json!({ "view": "outliner" })).expect("read");
        assert_eq!((&read["y"], &read["queued"]), (&json!(10.0), &json!(false)));

        let asked = call(&mut world, json!({ "view": "outliner", "y": 9000 })).expect("asked");
        assert_eq!(
            (&asked["y"], &asked["queued"]),
            (&json!(400.0), &json!(true)),
            "stops at the end"
        );
        // Another view and another instance have their own.
        assert_eq!(
            take_request(&mut world, ScrollView::Content),
            ScrollRequest::default()
        );
        let wanted = ScrollRequest {
            x: None,
            y: Some(400.0),
        };
        assert_eq!(take_request(&mut world, ScrollView::Outliner), wanted);
        assert_eq!(
            take_request(&mut world, ScrollView::Outliner),
            ScrollRequest::default()
        );
    }

    #[test]
    fn bad_parameters_are_refused() {
        let mut world = World::new();
        for params in [
            json!({}),
            json!({ "view": "nowhere" }),
            json!({ "view": "outliner", "y": "down" }),
            json!({ "view": "outliner", "instance": 900 }),
        ] {
            let err = call(&mut world, params.clone()).expect_err("refused");
            assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS, "{params}");
        }
    }
}
