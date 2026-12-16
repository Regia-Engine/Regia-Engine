// SPDX-License-Identifier: MPL-2.0
//! Dynamic OpenXR loader binding (feature `openxr-loader`, desktop only, ADR-10428).
//!
//! This build creates no graphics session or swapchain. `begin_session` returns
//! `xr_unsupported`. Calls that need that session return `xr_not_running`.
//! `xr_gpu_interop_unavailable` is a failed GPU device share (spec 58 § 2.11), not
//! the code for this gap (ADR-14234). `open` still asks the runtime for a
//! head-mounted system; none present is `xr_system_unavailable`. Tests of the
//! dormant backend need no headset and no loader.
#![allow(unsafe_code)]

use regia_platform::xr::{
    ControllerState, FrameSubmit, FrameTiming, Hand, Pose, PoseSample, SessionState, SimEvent, View,
    XrBackend, XrError, XrEvent,
};

use crate::input::{ActionType, XrActionManifest};
use crate::openxr_loader::{
    OpenXrBinding, OpenXrSessionState, REQUIRED_VULKAN_ENABLE2, openxr_action_bindings,
    select_instance_extensions, session_state_from_openxr, supported_tracking_spaces,
};

/// Engine version packed the way OpenXR packs `major.minor.patch` (0.7.0).
const ENGINE_VERSION: u32 = 0x0007_0000;

struct Live {
    // Drop order is last field first. Actions drop before their sets, and both drop before the
    // instance, which is what OpenXR requires of `xrDestroyAction` and `xrDestroyActionSet`.
    _entry: openxr::Entry,
    instance: openxr::Instance,
    // Stored so Drop destroys them only when the instance goes. Nothing reads them.
    _sets: Vec<openxr::ActionSet>,
    _actions: Vec<Held>,
    runtime: String,
    system: String,
    extensions: Vec<String>,
    spaces: Vec<&'static str>,
}

/// An OpenXR instance with no graphics session.
pub struct OpenXrBackend {
    live: Option<Live>,
    session: SessionState,
    focused: bool,
}

impl OpenXrBackend {
    /// A backend that has not loaded a runtime. Tests use it; `open` is the real entry.
    #[cfg(test)]
    pub(crate) fn dormant() -> Self {
        OpenXrBackend {
            live: None,
            session: SessionState::Idle,
            focused: false,
        }
    }
}

fn loader_library_missing(err: impl ToString) -> XrError {
    let detail = err.to_string();
    let reason = if detail.is_empty() {
        "failed loading OpenXR loader dynamic library".to_string()
    } else {
        detail
    };
    XrError::NoLoader { reason }
}

fn session_required(state: SessionState, call: &'static str) -> XrError {
    XrError::NotRunning { call, state }
}

fn map_sys(err: openxr::sys::Result) -> XrError {
    if err == openxr::sys::Result::ERROR_RUNTIME_UNAVAILABLE {
        // Spec 58 § 5.3. The loader ran and found no active runtime.
        XrError::NoRuntime
    } else if err == openxr::sys::Result::ERROR_INSTANCE_LOST {
        // Spec 58 § 5.3. The instance is gone.
        XrError::RuntimeLost
    } else if err == openxr::sys::Result::ERROR_FORM_FACTOR_UNAVAILABLE {
        XrError::SystemUnavailable
    } else if err == openxr::sys::Result::ERROR_EXTENSION_NOT_PRESENT {
        XrError::ExtensionMissing {
            name: REQUIRED_VULKAN_ENABLE2.to_string(),
        }
    } else {
        XrError::InstanceFailed {
            reason: err.to_string(),
        }
    }
}

fn advertised_names(set: &openxr::ExtensionSet) -> Vec<&'static str> {
    let fields = [
        (REQUIRED_VULKAN_ENABLE2, set.khr_vulkan_enable2),
        ("XR_KHR_composition_layer_depth", set.khr_composition_layer_depth),
        ("XR_FB_foveation", set.fb_foveation),
        ("XR_EXT_hand_tracking", set.ext_hand_tracking),
        ("XR_FB_display_refresh_rate", set.fb_display_refresh_rate),
        ("XR_KHR_visibility_mask", set.khr_visibility_mask),
        ("XR_EXT_debug_utils", set.ext_debug_utils),
        ("XR_EXT_local_floor", set.ext_local_floor),
        ("XR_KHR_generic_controller", set.khr_generic_controller),
        (
            "XR_KHR_composition_layer_color_scale_bias",
            set.khr_composition_layer_color_scale_bias,
        ),
        // `khr_android_create_instance` exists only on Android. This module is desktop-only, so
        // that extension cannot be enabled here (ADR-10428).
    ];
    fields
        .into_iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| name)
        .collect()
}

fn enable_extension(set: &mut openxr::ExtensionSet, name: &str) {
    match name {
        "XR_KHR_vulkan_enable2" => set.khr_vulkan_enable2 = true,
        "XR_KHR_composition_layer_depth" => set.khr_composition_layer_depth = true,
        "XR_FB_foveation" => set.fb_foveation = true,
        "XR_EXT_hand_tracking" => set.ext_hand_tracking = true,
        "XR_FB_display_refresh_rate" => set.fb_display_refresh_rate = true,
        "XR_KHR_visibility_mask" => set.khr_visibility_mask = true,
        "XR_EXT_debug_utils" => set.ext_debug_utils = true,
        "XR_EXT_local_floor" => set.ext_local_floor = true,
        "XR_KHR_generic_controller" => set.khr_generic_controller = true,
        _ => {}
    }
}

fn map_openxr_state(state: openxr::SessionState) -> OpenXrSessionState {
    if state == openxr::SessionState::IDLE {
        OpenXrSessionState::Idle
    } else if state == openxr::SessionState::READY {
        OpenXrSessionState::Ready
    } else if state == openxr::SessionState::SYNCHRONIZED {
        OpenXrSessionState::Synchronized
    } else if state == openxr::SessionState::VISIBLE {
        OpenXrSessionState::Visible
    } else if state == openxr::SessionState::FOCUSED {
        OpenXrSessionState::Focused
    } else if state == openxr::SessionState::STOPPING {
        OpenXrSessionState::Stopping
    } else if state == openxr::SessionState::LOSS_PENDING {
        OpenXrSessionState::LossPending
    } else if state == openxr::SessionState::EXITING {
        OpenXrSessionState::Exiting
    } else {
        OpenXrSessionState::Unknown
    }
}

enum HeldKind {
    Bool(openxr::Action<bool>),
    Float(openxr::Action<f32>),
    Vec2(openxr::Action<openxr::Vector2f>),
    Pose(openxr::Action<openxr::Posef>),
    Haptic(openxr::Action<openxr::Haptic>),
}

struct Held {
    set: String,
    action: String,
    kind: HeldKind,
}

/// One polled OpenXR event, with no borrow of the event buffer.
enum Noted {
    Empty,
    Failed,
    Ignore,
    State(SessionState),
    Loss,
    Mask,
}

fn sub_paths(subs: &[String], left: openxr::Path, right: openxr::Path) -> Vec<openxr::Path> {
    subs.iter()
        .filter_map(|sub| match sub.as_str() {
            "left" => Some(left),
            "right" => Some(right),
            _ => None,
        })
        .collect()
}

fn install_actions(
    instance: &openxr::Instance,
    manifest: &XrActionManifest,
) -> Result<(Vec<openxr::ActionSet>, Vec<Held>), XrError> {
    let table = openxr_action_bindings(manifest)?;
    let left = match instance.string_to_path("/user/hand/left") {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(error = %err, "xr: hand paths were not created");
            return Ok((Vec::new(), Vec::new()));
        }
    };
    let right = match instance.string_to_path("/user/hand/right") {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(error = %err, "xr: hand paths were not created");
            return Ok((Vec::new(), Vec::new()));
        }
    };
    let mut sets = Vec::new();
    for set in &manifest.sets {
        match instance.create_action_set(&set.name, &set.name, set.priority) {
            Ok(created) => sets.push((set.name.clone(), created)),
            Err(err) => tracing::warn!(error = %err, set = %set.name, "xr: action set was not created"),
        }
    }
    let mut held = Vec::new();
    for (set_name, action_set) in &sets {
        let Some(decl) = manifest.sets.iter().find(|set| set.name == *set_name) else {
            continue;
        };
        for action in &decl.actions {
            let subs = sub_paths(&action.subs, left, right);
            let label = if action.label.is_empty() {
                action.name.as_str()
            } else {
                action.label.as_str()
            };
            let kind = match action.ty {
                ActionType::Bool => action_set
                    .create_action::<bool>(&action.name, label, &subs)
                    .map(HeldKind::Bool),
                ActionType::Float => action_set
                    .create_action::<f32>(&action.name, label, &subs)
                    .map(HeldKind::Float),
                ActionType::Vec2 => action_set
                    .create_action::<openxr::Vector2f>(&action.name, label, &subs)
                    .map(HeldKind::Vec2),
                ActionType::Pose => action_set
                    .create_action::<openxr::Posef>(&action.name, label, &subs)
                    .map(HeldKind::Pose),
                ActionType::Haptic => action_set
                    .create_action::<openxr::Haptic>(&action.name, label, &subs)
                    .map(HeldKind::Haptic),
            };
            match kind {
                Ok(kind) => held.push(Held {
                    set: set_name.clone(),
                    action: action.name.clone(),
                    kind,
                }),
                Err(err) => tracing::warn!(error = %err, action = %action.name, "xr: action was not created"),
            }
        }
    }
    for profile in &table {
        let profile_path = match instance.string_to_path(&profile.profile_path) {
            Ok(path) => path,
            Err(err) => {
                tracing::warn!(error = %err, profile = %profile.profile_path, "xr: profile path was refused");
                continue;
            }
        };
        let mut bindings = Vec::new();
        for binding in &profile.bindings {
            push_binding(instance, &held, binding, &mut bindings);
        }
        if let Err(err) = instance.suggest_interaction_profile_bindings(profile_path, &bindings) {
            tracing::warn!(
                error = %err,
                profile = %profile.profile_path,
                "xr: interaction profile suggestion was not accepted"
            );
        }
    }
    Ok((sets.into_iter().map(|(_, set)| set).collect(), held))
}

fn push_binding<'a>(
    instance: &openxr::Instance,
    held: &'a [Held],
    binding: &OpenXrBinding,
    out: &mut Vec<openxr::Binding<'a>>,
) {
    let Some(action) = held
        .iter()
        .find(|item| item.set == binding.set && item.action == binding.action)
    else {
        return;
    };
    let path = match instance.string_to_path(&binding.path) {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(error = %err, path = %binding.path, "xr: binding path was refused");
            return;
        }
    };
    let suggested = match &action.kind {
        HeldKind::Bool(action) => openxr::Binding::new(action, path),
        HeldKind::Float(action) => openxr::Binding::new(action, path),
        HeldKind::Vec2(action) => openxr::Binding::new(action, path),
        HeldKind::Pose(action) => openxr::Binding::new(action, path),
        HeldKind::Haptic(action) => openxr::Binding::new(action, path),
    };
    out.push(suggested);
}

fn create_instance(
    entry: &openxr::Entry,
    extensions: &openxr::ExtensionSet,
) -> Result<(openxr::Instance, bool), XrError> {
    let info = |api_version| openxr::ApplicationInfo {
        application_name: "Regia",
        application_version: 1,
        engine_name: "Regia Engine",
        engine_version: ENGINE_VERSION,
        api_version,
    };
    let newer = info(openxr::Version::new(1, 1, 0));
    match entry.create_instance(&newer, extensions, &[], &()) {
        Ok(instance) => Ok((instance, true)),
        Err(err) if err == openxr::sys::Result::ERROR_API_VERSION_UNSUPPORTED => {
            let current = info(openxr::Version::new(1, 0, 0));
            entry
                .create_instance(&current, extensions, &[], &())
                .map(|instance| (instance, false))
                .map_err(map_sys)
        }
        Err(err) => Err(map_sys(err)),
    }
}

/// Load the dynamic OpenXR loader and open an instance.
///
/// A missing loader library returns [`XrError::NoLoader`] (`xr_no_loader`) with the
/// loader's own message. `ERROR_RUNTIME_UNAVAILABLE` returns [`XrError::NoRuntime`]
/// (`xr_no_runtime`). `ERROR_INSTANCE_LOST` returns [`XrError::RuntimeLost`]
/// (`xr_runtime_lost`). No graphics session is created.
pub fn open(manifest: &XrActionManifest) -> Result<OpenXrBackend, XrError> {
    openxr_action_bindings(manifest)?;
    // SAFETY: `Entry::load` dlopens the platform loader (`libopenxr_loader.so.1` on Linux,
    // `openxr_loader.dll` on Windows) and requires that library, if found, to export the OpenXR
    // core entry points. A missing library returns `Err` and is mapped to `xr_no_loader`
    // (spec 58 § 2.3 step 1). This build never links the loader statically.
    let entry = unsafe { openxr::Entry::load(&()) }.map_err(loader_library_missing)?;
    let advertised = entry.enumerate_extensions().map_err(map_sys)?;
    let names = advertised_names(&advertised);
    let selected = select_instance_extensions(&names, cfg!(debug_assertions)).map_err(|missing| {
        XrError::ExtensionMissing {
            name: missing.to_string(),
        }
    })?;
    let mut extensions = openxr::ExtensionSet::default();
    for name in &selected {
        enable_extension(&mut extensions, name);
    }
    let (instance, api_at_least_1_1) = create_instance(&entry, &extensions)?;
    let props = instance.properties().map_err(map_sys)?;
    let runtime = format!("{} {}", props.runtime_name, props.runtime_version);
    let system = instance
        .system(openxr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .map_err(map_sys)?;
    let system_props = instance.system_properties(system).map_err(map_sys)?;
    let views = instance
        .enumerate_view_configuration_views(system, openxr::ViewConfigurationType::PRIMARY_STEREO)
        .map_err(map_sys)?;
    if views.len() != 2 {
        let count = u32::try_from(views.len()).unwrap_or(u32::MAX);
        return Err(XrError::ViewConfigUnsupported { views: count });
    }
    let (sets, actions) = install_actions(&instance, manifest)?;
    let local_floor = selected.contains(&"XR_EXT_local_floor");
    let spaces = supported_tracking_spaces(local_floor, api_at_least_1_1)
        .into_iter()
        .map(|space| space.name())
        .collect();
    Ok(OpenXrBackend {
        live: Some(Live {
            _entry: entry,
            instance,
            _sets: sets,
            _actions: actions,
            runtime,
            system: system_props.system_name,
            extensions: selected.into_iter().map(str::to_string).collect(),
            spaces,
        }),
        session: SessionState::Idle,
        focused: false,
    })
}

impl XrBackend for OpenXrBackend {
    fn name(&self) -> &'static str {
        "openxr"
    }

    fn state(&self) -> SessionState {
        self.session
    }

    fn reports_session(&self) -> bool {
        false
    }

    fn runtime_label(&self) -> Option<String> {
        self.live.as_ref().map(|live| live.runtime.clone())
    }

    fn system_label(&self) -> Option<String> {
        self.live.as_ref().map(|live| live.system.clone())
    }

    fn enabled_extensions(&self) -> Vec<String> {
        self.live
            .as_ref()
            .map(|live| live.extensions.clone())
            .unwrap_or_default()
    }

    fn supported_space_names(&self) -> Vec<&'static str> {
        self.live
            .as_ref()
            .map(|live| live.spaces.clone())
            .unwrap_or_default()
    }

    fn poll_events(&mut self) -> Vec<XrEvent> {
        let _span = tracing::trace_span!("xr_openxr_poll").entered();
        if self.live.is_none() {
            return Vec::new();
        }
        let mut storage = openxr::EventDataBuffer::new();
        let mut out = Vec::new();
        loop {
            // Copy the decision out before writing `self.session`. `Event` borrows `storage`,
            // and `live` borrows `self`, so neither can be held across that write.
            let noted = {
                let Some(live) = self.live.as_ref() else {
                    break;
                };
                match live.instance.poll_event(&mut storage) {
                    Ok(None) => Noted::Empty,
                    Ok(Some(openxr::Event::SessionStateChanged(changed))) => {
                        Noted::State(session_state_from_openxr(map_openxr_state(changed.state())))
                    }
                    Ok(Some(openxr::Event::InstanceLossPending(_))) => Noted::Loss,
                    Ok(Some(openxr::Event::VisibilityMaskChangedKHR(_))) => Noted::Mask,
                    Ok(Some(_)) => Noted::Ignore,
                    Err(err) => {
                        tracing::warn!(error = %err, "xr: event poll failed");
                        Noted::Failed
                    }
                }
            };
            match noted {
                Noted::Empty | Noted::Failed => break,
                Noted::Ignore => {}
                Noted::State(mapped) => {
                    let was = self.focused;
                    self.session = mapped;
                    self.focused = mapped == SessionState::Focused;
                    out.push(XrEvent::StateChanged { state: mapped });
                    if self.focused != was {
                        out.push(XrEvent::FocusChanged {
                            focused: self.focused,
                        });
                    }
                }
                Noted::Loss => {
                    self.session = SessionState::LossPending;
                    out.push(XrEvent::StateChanged {
                        state: SessionState::LossPending,
                    });
                }
                Noted::Mask => out.push(XrEvent::VisibilityMaskChanged),
            }
        }
        out
    }

    fn begin_session(&mut self) -> Result<(), XrError> {
        // This build creates no graphics session or swapchain.
        Err(XrError::Unsupported("graphics_session"))
    }

    fn request_exit(&mut self) -> Result<(), XrError> {
        Err(session_required(self.session, "request_exit"))
    }

    fn end_session(&mut self) -> Result<(), XrError> {
        Err(session_required(self.session, "end_session"))
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, XrError> {
        Err(session_required(self.session, "wait_frame"))
    }

    fn begin_frame(&mut self) -> Result<(), XrError> {
        Err(session_required(self.session, "begin_frame"))
    }

    fn locate_views(&mut self, _display_time_ns: i64) -> Result<[View; 2], XrError> {
        Err(session_required(self.session, "locate_views"))
    }

    fn head_sample(&self) -> PoseSample {
        PoseSample::at_rest(Pose::IDENTITY, 0)
    }

    fn sync_actions(&mut self) -> Result<(), XrError> {
        Err(session_required(self.session, "sync_actions"))
    }

    fn controller(&self, hand: Hand) -> ControllerState {
        ControllerState::inactive(hand)
    }

    fn apply_haptic(&mut self, _hand: Hand, _amplitude: f32, _duration_ns: i64) -> Result<(), XrError> {
        Err(session_required(self.session, "apply_haptic"))
    }

    fn end_frame(&mut self, _submit: &FrameSubmit) -> Result<(), XrError> {
        Err(session_required(self.session, "end_frame"))
    }

    fn simulate(&mut self, _event: SimEvent) -> Result<(), XrError> {
        Err(XrError::SimulatorOnly { call: "simulate" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dormant_openxr_backend_reports_no_session_and_refuses_graphics() {
        let mut backend = OpenXrBackend::dormant();
        assert_eq!(backend.name(), "openxr");
        assert!(!backend.reports_session());
        assert!(backend.poll_events().is_empty());
        assert_eq!(backend.state(), SessionState::Idle);
        assert_eq!(backend.runtime_label(), None);
        assert!(backend.enabled_extensions().is_empty());
        assert_eq!(
            backend.begin_session().expect_err("no session").code(),
            "xr_unsupported"
        );
        let message = backend.begin_session().expect_err("no session").to_string();
        assert!(!message.contains("v08-"));
        assert_eq!(
            backend
                .simulate(SimEvent::RuntimeReady)
                .expect_err("scripted")
                .code(),
            "xr_simulator_only"
        );
    }

    /// Spec 58 § 5.3. `ERROR_RUNTIME_UNAVAILABLE` is `xr_no_runtime`.
    /// Fails while `map_sys` returns `xr_runtime_missing` (ADR-10451).
    #[test]
    fn runtime_unavailable_is_xr_no_runtime() {
        let err = map_sys(openxr::sys::Result::ERROR_RUNTIME_UNAVAILABLE);
        assert_eq!(
            err.code(),
            "xr_no_runtime",
            "spec 58 § 5.3, got {} ({err})",
            err.code()
        );
    }

    /// Spec 58 § 5.3. `ERROR_INSTANCE_LOST` is `xr_runtime_lost`.
    /// Fails while `map_sys` returns `xr_runtime_missing` (ADR-10451).
    #[test]
    fn instance_lost_is_xr_runtime_lost() {
        let err = map_sys(openxr::sys::Result::ERROR_INSTANCE_LOST);
        assert_eq!(
            err.code(),
            "xr_runtime_lost",
            "spec 58 § 5.3, got {} ({err})",
            err.code()
        );
    }

    /// Dormant backend: no loader call. Creating a session builds a swapchain
    /// or returns a documented code other than `xr_gpu_interop_unavailable`.
    /// That code is the stand-in for a graphics session this build does not create.
    #[test]
    fn session_create_builds_a_swapchain_or_returns_a_documented_code() {
        let mut backend = OpenXrBackend::dormant();
        assert!(
            !backend.reports_session(),
            "a dormant backend has no graphics session"
        );
        match backend.begin_session() {
            Ok(()) => {
                assert!(
                    backend.reports_session(),
                    "a created session reports itself and owns a swapchain"
                );
            }
            Err(err) => {
                let code = err.code();
                assert_ne!(
                    code, "xr_gpu_interop_unavailable",
                    "session create must not use xr_gpu_interop_unavailable for the missing graphics session ({err})"
                );
                assert!(
                    documented_session_code(code),
                    "session create returned undocumented code {code} ({err})"
                );
                assert!(
                    !backend.reports_session(),
                    "a refused session create does not report a session"
                );
                // These eight need the graphics session this build does not create.
                // `apply_haptic` must stay `xr_not_running`: `xr_unsupported` is a
                // device with no haptics, which the input layer reports as success.
                let submit = dormant_submit();
                expect_not_running(backend.request_exit(), "request_exit");
                expect_not_running(backend.end_session(), "end_session");
                expect_not_running(backend.wait_frame(), "wait_frame");
                expect_not_running(backend.begin_frame(), "begin_frame");
                expect_not_running(backend.locate_views(0), "locate_views");
                expect_not_running(backend.sync_actions(), "sync_actions");
                expect_not_running(backend.apply_haptic(Hand::Left, 1.0, 1_000_000), "apply_haptic");
                expect_not_running(backend.end_frame(&submit), "end_frame");
            }
        }
    }

    /// `open` asks the runtime for a head-mounted system. A missing one is
    /// `xr_system_unavailable`. These texts must not say that call skips the headset.
    #[test]
    fn loader_docs_do_not_say_open_skips_the_headset_system() {
        let source = include_str!("openxr_backend.rs");
        let module_docs = source
            .split("#![allow(unsafe_code)]")
            .next()
            .expect("module header");
        let begin = source.split("fn begin_session").nth(1).expect("begin_session");
        let begin = begin.split("fn request_exit").next().expect("begin_session body");
        let module_flat = flatten_ws(module_docs);
        let begin_flat = flatten_ws(begin);
        let banned = format!("{} {}", "headset is not", "required");
        assert!(
            !module_flat.to_ascii_lowercase().contains(&banned),
            "module docs must not waive the head-mounted system; none present is xr_system_unavailable"
        );
        assert!(
            module_flat.contains("xr_system_unavailable"),
            "module docs name xr_system_unavailable when no head-mounted system is present"
        );
        assert!(
            begin_flat
                .to_ascii_lowercase()
                .contains("this build creates no graphics session or swapchain"),
            "begin_session says this build creates no graphics session or swapchain"
        );
        assert!(
            !begin_flat.to_ascii_lowercase().contains(&banned),
            "begin_session must not waive the head-mounted system"
        );

        let spec = include_str!("../../../docs/specs/58-openxr.md");
        let spec_para = spec
            .split("**As built (loader feature")
            .nth(1)
            .expect("loader as-built paragraph");
        let spec_para = spec_para.split("\n\n").next().expect("paragraph end");
        let spec_flat = flatten_ws(spec_para);
        let banned_spec = format!("{} {}", "does not require", "a headset");
        assert!(
            !spec_flat
                .to_ascii_lowercase()
                .contains(&banned_spec.to_ascii_lowercase()),
            "spec 58's loader paragraph must not waive the head-mounted system"
        );
        assert!(
            spec_flat.contains("xr_system_unavailable"),
            "spec 58's loader paragraph names xr_system_unavailable"
        );
        assert!(
            spec_flat.to_ascii_lowercase().contains("head-mounted"),
            "spec 58's loader paragraph names the head-mounted system"
        );

        let notes_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/releases/v0.1.28-v09-bd-xr-01.md");
        let notes = std::fs::read_to_string(&notes_path).unwrap_or_else(|err| {
            panic!("the v0.1.28-v09-bd-xr-01 release fragment must be present at {notes_path:?}: {err}")
        });
        let intro = notes.split("## New").next().expect("release intro");
        let intro_flat = flatten_ws(intro);
        let banned_notes = format!("{} {}", "No headset is", "required");
        assert!(
            !intro_flat.contains(&banned_notes),
            "the v09-bd-xr-01 release note must not waive the head-mounted system"
        );
        assert!(
            intro_flat.contains("xr_system_unavailable"),
            "the v09-bd-xr-01 release note names xr_system_unavailable"
        );
    }

    /// Through `input::haptic`, a dormant loader backend's haptic is `xr_not_running`, not
    /// the "device has no haptics" success: `input` maps only `XrError::Unsupported` to that.
    #[test]
    fn a_dormant_loader_haptic_is_an_error_through_the_input_layer() {
        let mut backend = OpenXrBackend::dormant();
        let manifest = XrActionManifest::default();
        expect_not_running(
            crate::input::haptic(&mut backend, &manifest, "haptic", "left", 0.5, 1_000_000, None),
            "apply_haptic",
        );
    }

    /// The agent page's loader bullets, the `config/xr.ron` `backend` row and spec 58's
    /// v0.5 paragraph agree with `open`: the instance needs a head-mounted system, and
    /// the binding is built behind `openxr-loader`.
    #[test]
    fn loader_docs_name_the_head_mounted_system_and_no_longer_say_not_built() {
        let page = include_str!("../../../book/agents/xr.md");
        let section = page
            .split("## Loader binding (ADR-10428)")
            .nth(1)
            .expect("the loader binding section");
        let section = section.split("\n## ").next().expect("the next heading");
        let bullet = |needle: &str| {
            section
                .lines()
                .find(|line| line.starts_with("- ") && line.contains(needle))
                .unwrap_or_else(|| panic!("no loader bullet mentions {needle}"))
        };
        let instance = bullet("an instance is opened");
        assert!(
            instance.contains("a head-mounted system is present"),
            "the bullet that opens an instance must name the head-mounted system: {instance}"
        );
        let missing = bullet("`xr_system_unavailable`");
        assert!(
            missing.contains("head-mounted system") && missing.contains("retried"),
            "the missing-system bullet must name the head-mounted system and the retry: {missing}"
        );

        let config_doc = include_str!("../../../docs/formats/xr-config-ron.md");
        let backend_row = config_doc
            .lines()
            .find(|line| line.starts_with("| `backend`"))
            .expect("the backend row of config/xr.ron");
        let row = flatten_ws(backend_row).to_ascii_lowercase();
        assert!(
            !row.contains("binding is not built"),
            "the backend row must not say the binding is not built: {backend_row}"
        );
        assert!(
            row.contains("openxr-loader") && row.contains("head-mounted system"),
            "the backend row names the loader feature and the head-mounted system: {backend_row}"
        );

        let spec = include_str!("../../../docs/specs/58-openxr.md");
        let v05 = spec
            .split("**As built for v0.5")
            .nth(1)
            .expect("the v0.5 as-built paragraph");
        let v05 = v05.split("\n\n").next().expect("the paragraph end");
        assert!(
            v05.contains("openxr-loader"),
            "the v0.5 as-built paragraph points at the loader binding built later"
        );
    }

    /// Codes spec 58 § 5.3 and the built `XrError::code` list already name.
    /// `xr_gpu_interop_unavailable` is omitted: it is a failed device share, not this gap.
    fn documented_session_code(code: &str) -> bool {
        matches!(
            code,
            "xr_no_loader"
                | "xr_no_runtime"
                | "xr_extension_missing"
                | "xr_instance_failed"
                | "xr_system_unavailable"
                | "xr_view_config_unsupported"
                | "xr_session_exists"
                | "xr_no_swapchain_format"
                | "xr_not_running"
                | "xr_unsupported"
                | "xr_runtime_lost"
                | "xr_runtime_missing"
                | "xr_simulator_only"
        )
    }

    fn flatten_ws(text: &str) -> String {
        // Drop `//!` / `//` so a sentence wrapped across comment lines stays one phrase.
        text.lines()
            .map(|line| {
                let trimmed = line.trim();
                trimmed
                    .strip_prefix("//!")
                    .or_else(|| trimmed.strip_prefix("///"))
                    .or_else(|| trimmed.strip_prefix("//"))
                    .unwrap_or(trimmed)
            })
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn expect_not_running(result: Result<impl std::fmt::Debug, XrError>, call: &'static str) {
        let err = match result {
            Ok(value) => panic!("{call} succeeded ({value:?}); expected xr_not_running"),
            Err(err) => err,
        };
        assert_eq!(err.code(), "xr_not_running", "{call}: {err}");
        assert!(
            matches!(
                err,
                XrError::NotRunning {
                    call: got,
                    state: SessionState::Idle
                } if got == call
            ),
            "{call} returned {err:?}"
        );
    }

    fn dormant_submit() -> FrameSubmit {
        let views = regia_platform::xr::stereo_views(
            &Pose::IDENTITY,
            regia_platform::xr::DEFAULT_IPD_M,
            regia_platform::xr::Fov::symmetric(0.9, 0.9),
        )
        .expect("a symmetric fov and the default ipd are valid views");
        FrameSubmit {
            display_time_ns: 0,
            views,
            rendered: false,
            layers: regia_platform::xr::LayerList::default(),
        }
    }
}
