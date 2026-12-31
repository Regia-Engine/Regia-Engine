// SPDX-License-Identifier: MPL-2.0
//! The presenter mounted in the editor shell (ADR-16767).
//!
//! [`begin_frame`] and [`show`] bracket the shell's drawing. The first frame mounts the presenter
//! in the editor's agent world. A headless editor with a render device mounts one that draws
//! offscreen ([`crate::recording`]); without a device nothing is drawn, and it answers
//! `presenter_not_mounted` instead of holding calls no one could see.

use std::sync::{Arc, Mutex, PoisonError};

use regia_ecs::prelude::{Resource, World, bevy_ecs};
use regia_presenter::Presenter;
use regia_presenter::agent::agent_presenter;

use crate::command_palette::CommandKeymap;

/// The editor window's presenter.
#[derive(Resource)]
pub struct ShellPresenter {
    presenter: Presenter,
    /// The user's shortcuts as of this frame, for the key display: the resolver has no world.
    keymap: Arc<Mutex<CommandKeymap>>,
    /// The egui frame [`begin_frame`] last ran in. egui may run the UI twice in one frame; the
    /// second pass adds to the same targets.
    begun: Option<u64>,
}

impl ShellPresenter {
    /// The presenter.
    #[must_use]
    pub fn presenter(&self) -> &Presenter {
        &self.presenter
    }
}

/// Mounts `presenter` as the editor window's, resolving calls through [`super::resolve_with`]. The shell
/// mounts its own on its first frame; a host that paces it by another clock
/// ([`Presenter::with_clock`]) mounts one before that.
pub fn mount(world: &mut World, presenter: Presenter) {
    let keymap = Arc::new(Mutex::new(CommandKeymap::default()));
    let read = Arc::clone(&keymap);
    let resolver = move |method: &str, params: &serde_json::Value| {
        let keymap = read.lock().unwrap_or_else(PoisonError::into_inner);
        super::resolve_with(method, params, &keymap)
    };
    world.insert_resource(agent_presenter(&presenter, Some(Arc::new(resolver))));
    world.insert_resource(crate::clean_capture::CleanCapture(presenter.clean_flag()));
    world.insert_resource(ShellPresenter {
        presenter,
        keymap,
        begun: None,
    });
}

/// Before the shell draws: mounts the presenter on the first frame, takes the controls the last
/// frame drew and starts collecting this frame's.
pub fn begin_frame(ctx: &egui::Context, world: &mut World) {
    if !world.contains_resource::<ShellPresenter>() {
        mount(world, Presenter::new());
    }
    if let (Some(state), Some(keymap)) = (
        world.get_resource::<ShellPresenter>(),
        world.get_resource::<CommandKeymap>(),
    ) {
        let mut seen = state.keymap.lock().unwrap_or_else(PoisonError::into_inner);
        if *seen != *keymap {
            seen.clone_from(keymap);
        }
    }
    let Some(mut state) = world.get_resource_mut::<ShellPresenter>() else {
        return;
    };
    let frame = ctx.cumulative_frame_nr();
    if state.begun != Some(frame) {
        state.begun = Some(frame);
        state.presenter.begin_frame(ctx);
    }
}

/// After the shell has drawn: the agent pointer, the outlined control and the caption card. Draws
/// nothing while the presenter is off.
pub fn show(ctx: &egui::Context, world: &World) {
    if let Some(state) = world.get_resource::<ShellPresenter>() {
        state.presenter.show(ctx);
    }
}

/// Whether the presenter is on and needs egui to build the accessibility tree, which is where
/// controls that are not registered actions are found by name.
#[must_use]
pub fn wants_accessibility_tree(world: &World) -> bool {
    world
        .get_resource::<ShellPresenter>()
        .is_some_and(|state| state.presenter.is_active())
}
