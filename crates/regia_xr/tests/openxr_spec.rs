// SPDX-License-Identifier: MPL-2.0
//! Pure OpenXR policy: session-state mapping (spec 58 § 2.2) and the binding
//! table (spec 58 § 2.7). Neither test opens a runtime.

use regia_platform::xr::SessionState;
use regia_xr::openxr_loader::{
    OpenXrProfileBindings, OpenXrSessionState, app_state_from_openxr_session, interaction_profile_path,
    openxr_action_bindings, select_instance_extensions, select_reference_space, session_state_from_openxr,
    supported_tracking_spaces,
};
use regia_xr::{ActionType, TrackingSpace, XrActionManifest, XrAppState};

fn binding_path<'a>(profile: &'a OpenXrProfileBindings, action: &str, sub: &str) -> Option<&'a str> {
    profile
        .bindings
        .iter()
        .find(|binding| binding.action == action && binding.sub == sub)
        .map(|binding| binding.path.as_str())
}

#[test]
fn openxr_state_mapping_matches_spec_58() {
    let rows = [
        (
            0,
            OpenXrSessionState::Unknown,
            XrAppState::NoSession,
            SessionState::Idle,
        ),
        (1, OpenXrSessionState::Idle, XrAppState::Idle, SessionState::Idle),
        (
            2,
            OpenXrSessionState::Ready,
            XrAppState::Starting,
            SessionState::Ready,
        ),
        (
            3,
            OpenXrSessionState::Synchronized,
            XrAppState::Running,
            SessionState::Synchronized,
        ),
        (
            4,
            OpenXrSessionState::Visible,
            XrAppState::Running,
            SessionState::Visible,
        ),
        (
            5,
            OpenXrSessionState::Focused,
            XrAppState::Focused,
            SessionState::Focused,
        ),
        (
            6,
            OpenXrSessionState::Stopping,
            XrAppState::Stopping,
            SessionState::Stopping,
        ),
        (
            7,
            OpenXrSessionState::LossPending,
            XrAppState::LossPending,
            SessionState::LossPending,
        ),
        (
            8,
            OpenXrSessionState::Exiting,
            XrAppState::Exiting,
            SessionState::Exiting,
        ),
    ];
    for (raw, state, app, session) in rows {
        assert_eq!(OpenXrSessionState::from_raw(raw), state, "raw {raw}");
        assert_eq!(session_state_from_openxr(state), session, "{state:?}");
        assert_eq!(app_state_from_openxr_session(state), app, "{state:?}");
    }
    assert_eq!(OpenXrSessionState::from_raw(99), OpenXrSessionState::Unknown);
    assert_eq!(
        app_state_from_openxr_session(OpenXrSessionState::from_raw(-1)),
        XrAppState::NoSession
    );
    let visible = session_state_from_openxr(OpenXrSessionState::Visible);
    assert_eq!(visible, SessionState::Visible);
    assert!(visible.frames_flow());
    assert!(visible.shows_frames());
    assert!(!visible.input_live());
    let focused = session_state_from_openxr(OpenXrSessionState::Focused);
    assert!(focused.input_live());
    assert!(focused.shows_frames());
    let synced = session_state_from_openxr(OpenXrSessionState::Synchronized);
    assert!(synced.frames_flow());
    assert!(!synced.shows_frames());
    assert!(!synced.input_live());
    let running = SessionState::Running;
    assert!(running.frames_flow() && running.input_live());
}

#[test]
fn openxr_action_bindings_from_spec() {
    let table = openxr_action_bindings(&XrActionManifest::default()).expect("default manifest");
    assert_eq!(table.len(), 2);
    let simple = table
        .iter()
        .find(|p| p.profile_path == "/interaction_profiles/khr/simple_controller")
        .expect("simple profile");
    let generic = table
        .iter()
        .find(|p| p.profile_path == "/interaction_profiles/khr/generic_controller")
        .expect("generic profile");
    assert_eq!(
        binding_path(simple, "select", "left"),
        Some("/user/hand/left/input/select/click")
    );
    assert_eq!(
        binding_path(simple, "haptic", "right"),
        Some("/user/hand/right/output/haptic")
    );
    assert_eq!(
        binding_path(simple, "menu", "left"),
        Some("/user/hand/left/input/menu/click")
    );
    assert_eq!(
        binding_path(generic, "move", "left"),
        Some("/user/hand/left/input/thumbstick")
    );
    assert_eq!(
        binding_path(generic, "turn", "right"),
        Some("/user/hand/right/input/thumbstick")
    );
    assert_eq!(
        binding_path(generic, "select", "left"),
        Some("/user/hand/left/input/trigger/value")
    );
    assert_eq!(
        binding_path(generic, "grab", "right"),
        Some("/user/hand/right/input/squeeze/value")
    );
    assert_eq!(
        binding_path(generic, "primary", "right"),
        Some("/user/hand/right/input/a/click")
    );
    assert_eq!(
        binding_path(generic, "secondary", "right"),
        Some("/user/hand/right/input/b/click")
    );
    assert_eq!(
        binding_path(generic, "grip_pose", "left"),
        Some("/user/hand/left/input/grip/pose")
    );
    assert_eq!(
        binding_path(generic, "aim_pose", "right"),
        Some("/user/hand/right/input/aim/pose")
    );
    let select = generic
        .bindings
        .iter()
        .find(|b| b.action == "select" && b.sub == "left")
        .expect("select");
    assert_eq!(select.set, "gameplay");
    assert_eq!(select.ty, ActionType::Float);
    let pose = generic
        .bindings
        .iter()
        .find(|b| b.action == "grip_pose")
        .expect("grip");
    assert_eq!(pose.ty, ActionType::Pose);
    let haptic = generic
        .bindings
        .iter()
        .find(|b| b.action == "haptic")
        .expect("haptic");
    assert_eq!(haptic.ty, ActionType::Haptic);

    assert_eq!(
        interaction_profile_path("simple_controller").expect("simple"),
        "/interaction_profiles/khr/simple_controller"
    );
    assert_eq!(
        interaction_profile_path("generic_two_hand_controller").expect("generic"),
        "/interaction_profiles/khr/generic_controller"
    );
    assert_eq!(
        interaction_profile_path("/interaction_profiles/khr/simple_controller").expect("absolute"),
        "/interaction_profiles/khr/simple_controller"
    );
    assert_eq!(
        interaction_profile_path("not_a_profile")
            .expect_err("unknown profile")
            .code(),
        "xr_invalid_value"
    );

    let mut manifest = XrActionManifest::default();
    manifest.bindings[1].profile = "simple_controller".into();
    let rewritten = openxr_action_bindings(&manifest).expect("short name");
    assert!(
        rewritten
            .iter()
            .any(|p| p.profile_path == "/interaction_profiles/khr/simple_controller")
    );
    manifest.bindings[1].profile = "no_such_profile".into();
    assert_eq!(
        openxr_action_bindings(&manifest)
            .expect_err("unknown profile")
            .code(),
        "xr_invalid_value"
    );
}

#[test]
fn openxr_extension_policy_requests_vulkan_and_skips_unused() {
    let advertised = [
        "XR_KHR_vulkan_enable2",
        "XR_KHR_composition_layer_depth",
        "XR_FB_foveation",
        "XR_EXT_hand_tracking",
        "XR_FB_display_refresh_rate",
        "XR_KHR_visibility_mask",
        "XR_EXT_debug_utils",
        "XR_EXT_local_floor",
        "XR_KHR_generic_controller",
        "XR_KHR_composition_layer_color_scale_bias",
        "XR_KHR_android_create_instance",
        "XR_VENDOR_interaction_profile",
    ];
    let dev = select_instance_extensions(&advertised, true).expect("dev");
    assert_eq!(dev[0], "XR_KHR_vulkan_enable2");
    assert!(dev.contains(&"XR_KHR_composition_layer_depth"));
    assert!(dev.contains(&"XR_EXT_debug_utils"));
    assert!(dev.contains(&"XR_EXT_local_floor"));
    assert!(dev.contains(&"XR_KHR_generic_controller"));
    assert!(!dev.contains(&"XR_KHR_composition_layer_color_scale_bias"));
    assert!(!dev.contains(&"XR_KHR_android_create_instance"));
    assert!(!dev.contains(&"XR_VENDOR_interaction_profile"));
    let ship = select_instance_extensions(&advertised, false).expect("ship");
    assert!(!ship.contains(&"XR_EXT_debug_utils"));
    assert!(ship.contains(&"XR_KHR_vulkan_enable2"));
    assert_eq!(
        select_instance_extensions(&["XR_EXT_hand_tracking"], false).expect_err("vulkan required"),
        "XR_KHR_vulkan_enable2"
    );
}

#[test]
fn openxr_reference_spaces_follow_the_fallback_order() {
    let local_only = supported_tracking_spaces(false, false);
    assert_eq!(local_only, vec![TrackingSpace::Local]);
    assert!(!local_only.contains(&TrackingSpace::Stage));
    let with_floor = supported_tracking_spaces(true, false);
    assert_eq!(with_floor, vec![TrackingSpace::Local, TrackingSpace::LocalFloor]);
    assert_eq!(
        supported_tracking_spaces(false, true),
        vec![TrackingSpace::Local, TrackingSpace::LocalFloor]
    );
    assert_eq!(
        select_reference_space(TrackingSpace::Stage, &local_only),
        TrackingSpace::Local
    );
    assert_eq!(
        select_reference_space(TrackingSpace::Stage, &with_floor),
        TrackingSpace::LocalFloor
    );
    assert_eq!(
        select_reference_space(TrackingSpace::LocalFloor, &[TrackingSpace::Local]),
        TrackingSpace::Local
    );
}
