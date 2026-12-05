// SPDX-License-Identifier: MPL-2.0
//! OpenXR policy that does not need a runtime: session-state mapping (spec 58 § 2.2),
//! the desktop extension list (spec 58 § 2.9), the action-binding table (spec 58 § 2.7)
//! and the reference-space fallback (spec 58 § 2.5). Android is out of scope (ADR-10428).

use regia_platform::xr::{SessionState, XrError};

use crate::input::{ActionType, XrActionManifest};
use crate::space::{TrackingSpace, resolve_tracking_space};
use crate::state::{XrAppState, app_state_for};

/// An OpenXR session state, by the numeric values in the OpenXR specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenXrSessionState {
    /// Not a state the specification's session table names.
    Unknown = 0,
    /// `IDLE`.
    Idle = 1,
    /// `READY`.
    Ready = 2,
    /// `SYNCHRONIZED`.
    Synchronized = 3,
    /// `VISIBLE`.
    Visible = 4,
    /// `FOCUSED`.
    Focused = 5,
    /// `STOPPING`.
    Stopping = 6,
    /// `LOSS_PENDING`.
    LossPending = 7,
    /// `EXITING`.
    Exiting = 8,
}

impl OpenXrSessionState {
    /// The state for a raw OpenXR value. Anything outside 0..=8 is [`Self::Unknown`].
    pub fn from_raw(raw: i32) -> Self {
        match raw {
            0 => OpenXrSessionState::Unknown,
            1 => OpenXrSessionState::Idle,
            2 => OpenXrSessionState::Ready,
            3 => OpenXrSessionState::Synchronized,
            4 => OpenXrSessionState::Visible,
            5 => OpenXrSessionState::Focused,
            6 => OpenXrSessionState::Stopping,
            7 => OpenXrSessionState::LossPending,
            8 => OpenXrSessionState::Exiting,
            _ => OpenXrSessionState::Unknown,
        }
    }
}

/// Regia's [`SessionState`] for an OpenXR session state.
///
/// `UNKNOWN` has no row in spec 58 § 2.2, so it stays [`SessionState::Idle`] and the app
/// mapping treats it as no session. `VISIBLE` stays `Visible` (frames, input inactive).
pub fn session_state_from_openxr(state: OpenXrSessionState) -> SessionState {
    match state {
        OpenXrSessionState::Unknown | OpenXrSessionState::Idle => SessionState::Idle,
        OpenXrSessionState::Ready => SessionState::Ready,
        OpenXrSessionState::Synchronized => SessionState::Synchronized,
        OpenXrSessionState::Visible => SessionState::Visible,
        OpenXrSessionState::Focused => SessionState::Focused,
        OpenXrSessionState::Stopping => SessionState::Stopping,
        OpenXrSessionState::LossPending => SessionState::LossPending,
        OpenXrSessionState::Exiting => SessionState::Exiting,
    }
}

/// Regia's app state for one OpenXR session state (spec 58 § 2.2).
///
/// `UNKNOWN` is [`XrAppState::NoSession`]. The other rows go through [`app_state_for`]
/// with an instance and a session, so `SYNCHRONIZED` and `VISIBLE` are `Running` and
/// `FOCUSED` stays `Focused`.
pub fn app_state_from_openxr_session(state: OpenXrSessionState) -> XrAppState {
    match state {
        OpenXrSessionState::Unknown => XrAppState::NoSession,
        other => app_state_for(true, true, session_state_from_openxr(other)),
    }
}

/// The extension a desktop instance must enable (spec 58 § 2.9).
pub const REQUIRED_VULKAN_ENABLE2: &str = "XR_KHR_vulkan_enable2";

const OPTIONAL_EXTENSIONS: &[&str] = &[
    "XR_KHR_composition_layer_depth",
    "XR_FB_foveation",
    "XR_EXT_hand_tracking",
    "XR_FB_display_refresh_rate",
    "XR_KHR_visibility_mask",
    "XR_EXT_debug_utils",
    "XR_EXT_local_floor",
    "XR_KHR_generic_controller",
];

/// Desktop instance extensions to enable (spec 58 § 2.9).
///
/// `XR_KHR_vulkan_enable2` is required. Optional names are enabled only when `advertised`
/// lists them. `XR_EXT_debug_utils` is included only when `include_debug` is set.
/// Color scale/bias, the Android instance extension and vendor interaction-profile
/// extensions are never requested. `Err` is the missing required extension's name.
pub fn select_instance_extensions(
    advertised: &[&str],
    include_debug: bool,
) -> Result<Vec<&'static str>, &'static str> {
    if !advertised.contains(&REQUIRED_VULKAN_ENABLE2) {
        return Err(REQUIRED_VULKAN_ENABLE2);
    }
    let mut selected = vec![REQUIRED_VULKAN_ENABLE2];
    for name in OPTIONAL_EXTENSIONS {
        if *name == "XR_EXT_debug_utils" && !include_debug {
            continue;
        }
        if advertised.contains(name) {
            selected.push(*name);
        }
    }
    Ok(selected)
}

/// Spaces this build will claim without enumerating them.
///
/// `Local` is always claimed. `LocalFloor` is claimed when `XR_EXT_local_floor` is enabled
/// or the instance's API version is at least 1.1. `Stage` is not claimed until a later
/// binding can enumerate reference spaces (the loader crate this build uses has no
/// enumeration call, and creating a space needs a session).
pub fn supported_tracking_spaces(local_floor_enabled: bool, api_at_least_1_1: bool) -> Vec<TrackingSpace> {
    let mut spaces = vec![TrackingSpace::Local];
    if local_floor_enabled || api_at_least_1_1 {
        spaces.push(TrackingSpace::LocalFloor);
    }
    spaces
}

/// The reference space to create for `requested`, using [`resolve_tracking_space`].
pub fn select_reference_space(requested: TrackingSpace, supported: &[TrackingSpace]) -> TrackingSpace {
    resolve_tracking_space(requested, supported)
}

/// One suggested binding, expanded to a full input path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenXrBinding {
    /// Action-set name.
    pub set: String,
    /// Action name.
    pub action: String,
    /// Sub-action path (`left` or `right`).
    pub sub: String,
    /// Full input or output path.
    pub path: String,
    /// The action's value type.
    pub ty: ActionType,
}

/// Suggested bindings for one interaction profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenXrProfileBindings {
    /// Absolute interaction-profile path.
    pub profile_path: String,
    /// The bindings.
    pub bindings: Vec<OpenXrBinding>,
}

fn invalid_profile(reason: impl Into<String>) -> XrError {
    XrError::InvalidValue {
        key: "profile".into(),
        reason: reason.into(),
    }
}

/// The absolute interaction-profile path for a manifest profile string.
///
/// An absolute `/interaction_profiles/...` path is kept. `simple_controller` and
/// `generic_two_hand_controller` expand to the standard paths. Any other short name is
/// [`XrError::InvalidValue`] (`xr_invalid_value`).
pub fn interaction_profile_path(profile: &str) -> Result<String, XrError> {
    if let Some(rest) = profile.strip_prefix('/') {
        if rest.starts_with("interaction_profiles/") && rest.len() > "interaction_profiles/".len() {
            return Ok(profile.to_string());
        }
        return Err(invalid_profile(
            "an absolute profile path starts with /interaction_profiles/",
        ));
    }
    match profile {
        "simple_controller" => Ok("/interaction_profiles/khr/simple_controller".to_string()),
        "generic_two_hand_controller" => Ok("/interaction_profiles/khr/generic_controller".to_string()),
        _ => Err(invalid_profile(format!("unknown interaction profile {profile}"))),
    }
}

/// The binding table for `manifest` (spec 58 § 2.7). No runtime is opened.
///
/// The manifest is validated first. Each binding's relative path is expanded the way
/// [`crate::input::BindingDecl::full_path`] expands it. Action names that occur in more
/// than one set are refused.
pub fn openxr_action_bindings(manifest: &XrActionManifest) -> Result<Vec<OpenXrProfileBindings>, XrError> {
    manifest.validate()?;
    let mut out = Vec::with_capacity(manifest.bindings.len());
    for profile in &manifest.bindings {
        let profile_path = interaction_profile_path(&profile.profile)?;
        let mut bindings = Vec::with_capacity(profile.map.len());
        for decl in &profile.map {
            let mut found: Option<(&str, &crate::input::ActionDecl)> = None;
            for set in &manifest.sets {
                if let Some(action) = set.actions.iter().find(|action| action.name == decl.action()) {
                    if found.is_some() {
                        return Err(XrError::InvalidValue {
                            key: decl.action().to_string(),
                            reason: "action name is in more than one set".to_string(),
                        });
                    }
                    found = Some((set.name.as_str(), action));
                }
            }
            let Some((set_name, action)) = found else {
                return Err(XrError::ActionUnknown {
                    name: decl.action().to_string(),
                });
            };
            bindings.push(OpenXrBinding {
                set: set_name.to_string(),
                action: action.name.clone(),
                sub: decl.sub().to_string(),
                path: decl.full_path(),
                ty: action.ty,
            });
        }
        out.push(OpenXrProfileBindings {
            profile_path,
            bindings,
        });
    }
    Ok(out)
}
