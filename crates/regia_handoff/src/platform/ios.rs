// SPDX-License-Identifier: MPL-2.0
//! iOS companion handoff backend (ADR-16560):
//!
//! - `Documents/inbox/` resolution with `NSURLIsExcludedFromBackupKey = true`;
//! - Camera QR scanning via `AVCaptureSession` + `AVCaptureMetadataOutput` (`AVMetadataObjectTypeQRCode`)
//!   through `objc2` (no Swift or Objective-C source files), falling back to typed-code + Bonjour
//!   when the camera is unavailable, denied, restricted, or on the iOS Simulator;
//! - `UIApplication` background task (`beginBackgroundTaskWithName:expirationHandler:`) plus
//!   `UIApplicationDidEnterBackgroundNotification` / `UIApplicationWillEnterForegroundNotification`
//!   observers so the in-flight chunk finishes and commits before pausing;
//! - Inbound `.regiabundle` import via `UIApplicationDelegate` `application:openURL:options:`,
//!   `UISceneDelegate` `scene:openURLContexts:`, and cold-launch `Documents/Inbox/` drain;
//! - Bonjour browsing for `_regia-handoff._tcp` via `libSystem`'s `DNSServiceBrowse` /
//!   `DNSServiceResolve` / `DNSServiceGetAddrInfo`, which works on physical iOS devices without
//!   Apple's managed multicast entitlement.

#![allow(unsafe_code)] // iOS Objective-C and libSystem DNS-SD FFI (docs/04-conventions.md § 5, ADR-16560)

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, NSObject, NSObjectProtocol, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNumber, NSString};

use crate::addrs::{MAX_ADDRESSES, parse_ipv4};
use crate::error::{HandoffError, lock};
use crate::limit::Limit;
use crate::mdns::Announced;
use crate::platform::rules::{
    CallbackSlot, ImportQueue, MAX_SERVICES, SEARCH_STEP, ScanSlot, pick_newest, search_limit, wait_for_call,
};
use crate::platform::{
    CameraPermission, InboxInfo, ScanOutcome, ScannerAvailability, ShareSheetCallback, ShareSheetOutcome,
    background_coordinator, drain_staging_inbox, evaluate_scanner_availability, handle_inbound_file,
    handle_inbound_pairing_uri, import_staged_file, ios_inbox_dir, parse_dns_txt_record, url_kind,
};

// Link Foundation for `NSURLIsExcludedFromBackupKey`.
// SAFETY: Apple system framework present on every iOS 16+ device and Simulator runtime.
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {
    /// `NSURLIsExcludedFromBackupKey` exported by Foundation.
    static NSURLIsExcludedFromBackupKey: Option<&'static NSString>;
}

// Link UIKit for lifecycle notifications and UI classes.
// SAFETY: Apple system framework present on every iOS 16+ device and Simulator runtime.
#[link(name = "UIKit", kind = "framework")]
unsafe extern "C" {
    /// `UIApplicationDidFinishLaunchingNotification` exported by UIKit.
    static UIApplicationDidFinishLaunchingNotification: Option<&'static NSString>;
    /// `UIApplicationDidEnterBackgroundNotification` exported by UIKit.
    static UIApplicationDidEnterBackgroundNotification: Option<&'static NSString>;
    /// `UIApplicationWillEnterForegroundNotification` exported by UIKit.
    static UIApplicationWillEnterForegroundNotification: Option<&'static NSString>;
    /// `UIApplicationDidBecomeActiveNotification` exported by UIKit.
    static UIApplicationDidBecomeActiveNotification: Option<&'static NSString>;
}

// Link AVFoundation for `AVCaptureSession` and QR metadata constants.
// SAFETY: Apple system framework present on every iOS 16+ device and Simulator runtime.
#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    /// `AVMediaTypeVideo` exported by AVFoundation.
    static AVMediaTypeVideo: Option<&'static NSString>;
    /// `AVMetadataObjectTypeQRCode` exported by AVFoundation.
    static AVMetadataObjectTypeQRCode: Option<&'static NSString>;
}

// Link QuartzCore so `CALayer` / `AVCaptureVideoPreviewLayer` symbols resolve at link time.
// SAFETY: Apple system framework present on every iOS 16+ device and Simulator runtime.
#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[repr(C)]
#[derive(Copy, Clone)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

// SAFETY: `CgPoint` matches 64-bit iOS `CGPoint` (`{CGPoint=dd}`) in layout and ABI.
unsafe impl objc2::Encode for CgPoint {
    const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

// SAFETY: `CgSize` matches 64-bit iOS `CGSize` (`{CGSize=dd}`) in layout and ABI.
unsafe impl objc2::Encode for CgSize {
    const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

// SAFETY: `CgRect` matches 64-bit iOS `CGRect` (`{CGRect={CGPoint=dd}{CGSize=dd}}`) in layout and ABI.
unsafe impl objc2::Encode for CgRect {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGRect", &[CgPoint::ENCODING, CgSize::ENCODING]);
}

// libdispatch main queue helper (same ABI as `regia_platform/src/platform/ios.rs`).
// SAFETY: `_dispatch_main_q` and `dispatch_async_f` are exported by libSystem on every iOS target.
unsafe extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// Dispatch a Rust closure onto UIKit's main queue.
fn on_main_queue<F>(work: F)
where
    F: FnOnce() + Send + 'static,
{
    extern "C" fn trampoline(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` came from `Box::into_raw` of a `Box<Box<dyn FnOnce() + Send>>` below and
        // is executed exactly once by `dispatch_async_f`.
        let boxed: Box<Box<dyn FnOnce() + Send>> = unsafe { Box::from_raw(ctx.cast()) };
        boxed();
    }
    let outer: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(work));
    let ptr = Box::into_raw(outer).cast::<c_void>();
    // SAFETY: `_dispatch_main_q` is the process main queue; `trampoline` frees `ptr` once.
    unsafe { dispatch_async_f((&raw const _dispatch_main_q).cast(), ptr, trampoline) };
}

// ---------------------------------------------------------------------------------------------
// Documents/inbox and NSURLIsExcludedFromBackupKey
// ---------------------------------------------------------------------------------------------

/// Resolve the app container's `Documents/` directory via `NSFileManager` with `$HOME/Documents`
/// fallback.
fn documents_dir() -> Result<PathBuf, HandoffError> {
    if let Some(cls) = AnyClass::get(c"NSFileManager") {
        // SAFETY: `+[NSFileManager defaultManager]` and `-URLsForDirectory:inDomains:` with
        // `NSDocumentDirectory = 9` and `NSUserDomainMask = 1` are standard Foundation APIs.
        let path: Option<PathBuf> = unsafe {
            let mgr: Option<Retained<AnyObject>> = msg_send![cls, defaultManager];
            if let Some(mgr) = mgr {
                let urls: Option<Retained<AnyObject>> =
                    msg_send![&mgr, URLsForDirectory: 9usize, inDomains: 1usize];
                if let Some(urls) = urls {
                    let first: Option<Retained<AnyObject>> = msg_send![&urls, firstObject];
                    if let Some(url) = first {
                        let ns_path: Option<Retained<NSString>> = msg_send![&url, path];
                        ns_path.map(|s| PathBuf::from(s.to_string()))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(dir) = path {
            return Ok(dir);
        }
    }
    let home = std::env::var_os("HOME").ok_or_else(|| {
        HandoffError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME not set on iOS",
        ))
    })?;
    Ok(PathBuf::from(home).join("Documents"))
}

/// Create `<Container>/Documents/inbox/` if missing and exclude it from iCloud Backup.
pub fn default_inbox_dir() -> Result<InboxInfo, HandoffError> {
    let docs = documents_dir()?;
    let inbox = ios_inbox_dir(&docs);
    std::fs::create_dir_all(&inbox)?;
    let excluded = exclude_from_backup(&inbox).unwrap_or(false);
    Ok(InboxInfo {
        path: inbox,
        excluded_from_backup: excluded,
    })
}

/// Set `NSURLIsExcludedFromBackupKey = true` on `path` and verify the stored resource value.
pub fn exclude_from_backup(path: &Path) -> Result<bool, HandoffError> {
    let Some(url_cls) = AnyClass::get(c"NSURL") else {
        return Ok(false);
    };
    // SAFETY: `NSURLIsExcludedFromBackupKey` is an exported Foundation `NSString *const`.
    let key = unsafe { NSURLIsExcludedFromBackupKey };
    let Some(key) = key else {
        return Ok(false);
    };
    let Some(path_str) = path.to_str() else {
        return Err(HandoffError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "non-UTF-8 inbox path",
        )));
    };
    let ns_path = NSString::from_str(path_str);
    let yes = NSNumber::new_bool(true);
    let mut err: *mut AnyObject = std::ptr::null_mut();
    // SAFETY: `+[NSURL fileURLWithPath:]` and `-[NSURL setResourceValue:forKey:error:]` take
    // valid Foundation objects and an optional `NSError **` out-pointer.
    let ok = unsafe {
        let url: Option<Retained<AnyObject>> = msg_send![url_cls, fileURLWithPath: &*ns_path];
        let Some(url) = url else {
            return Ok(false);
        };
        let set_ok: Bool = msg_send![
            &url,
            setResourceValue: &*yes,
            forKey: key,
            error: &raw mut err
        ];
        if !set_ok.as_bool() {
            return Ok(false);
        }
        let mut out_val: *mut AnyObject = std::ptr::null_mut();
        let mut get_err: *mut AnyObject = std::ptr::null_mut();
        let get_ok: Bool = msg_send![
            &url,
            getResourceValue: &raw mut out_val,
            forKey: key,
            error: &raw mut get_err
        ];
        if get_ok.as_bool() && !out_val.is_null() {
            let flag: Bool = msg_send![out_val, boolValue];
            flag.as_bool()
        } else {
            true
        }
    };
    Ok(ok)
}

// ---------------------------------------------------------------------------------------------
// Camera permission and QR scanner (AVCaptureSession + AVCaptureMetadataOutput)
// ---------------------------------------------------------------------------------------------

/// Read `AVCaptureDevice.authorizationStatusForMediaType(AVMediaTypeVideo)`.
#[must_use]
pub fn camera_permission() -> CameraPermission {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else {
        return CameraPermission::Unavailable;
    };
    // SAFETY: `AVMediaTypeVideo` is an exported AVFoundation `NSString *const`.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return CameraPermission::Unavailable;
    };
    // SAFETY: `+[AVCaptureDevice authorizationStatusForMediaType:]` returns `AVAuthorizationStatus`
    // (`NSInteger`: 0=NotDetermined, 1=Restricted, 2=Denied, 3=Authorized).
    let status: isize = unsafe { msg_send![cls, authorizationStatusForMediaType: media_type] };
    match status {
        0 => CameraPermission::NotDetermined,
        1 => CameraPermission::Restricted,
        2 => CameraPermission::Denied,
        3 => CameraPermission::Authorized,
        _ => CameraPermission::Unavailable,
    }
}

/// True when a hardware video camera exists (returns `false` on the iOS Simulator).
fn has_video_camera() -> bool {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else {
        return false;
    };
    // SAFETY: `AVMediaTypeVideo` is an exported AVFoundation constant.
    let Some(media_type) = (unsafe { AVMediaTypeVideo }) else {
        return false;
    };
    // SAFETY: `+[AVCaptureDevice defaultDeviceWithMediaType:]` returns `AVCaptureDevice *` or nil.
    let device: Option<Retained<AnyObject>> =
        unsafe { msg_send![cls, defaultDeviceWithMediaType: media_type] };
    device.is_some()
}

/// Query scanner hardware support, availability, and camera permission state on iOS.
#[must_use]
pub fn scanner_availability() -> ScannerAvailability {
    ensure_open_url_hooks();
    let hardware = has_video_camera();
    let perm = if hardware {
        camera_permission()
    } else {
        CameraPermission::Unavailable
    };
    evaluate_scanner_availability(hardware, perm)
}

type ScanCallback = Box<dyn FnOnce(ScanOutcome) + Send + 'static>;

/// The capture session and the modal of the running scan. Both own the scan's delegate.
struct ScanView {
    session: Retained<AnyObject>,
    controller: Retained<AnyObject>,
}

// SAFETY: The view is made, used and dropped on the main thread. It only rests in `ACTIVE_SCAN`.
unsafe impl Send for ScanView {}

static ACTIVE_SCAN: ScanSlot<ScanCallback, ScanView> = ScanSlot::new();

/// Ends scan `ticket` once: camera off, modal closed, callback called. Main thread only when the
/// scan has a view.
fn finish_scan(ticket: u64, outcome: ScanOutcome) {
    let Some((callback, view)) = ACTIVE_SCAN.finish(ticket) else {
        return;
    };
    if let Some(view) = view {
        // SAFETY: Both are live objects of this scan, and only main-thread callbacks end a scan
        // that has a view.
        unsafe {
            let _: () = msg_send![&view.session, stopRunning];
            let _: () = msg_send![
                &view.controller,
                dismissViewControllerAnimated: Bool::YES,
                completion: std::ptr::null::<c_void>()
            ];
        }
        // The caller may be a method of the delegate, which goes away with these two.
        on_main_queue(move || drop(view));
    }
    callback(outcome);
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements; `QrScannerDelegate` is invoked only on
    // the main queue by `AVCaptureMetadataOutput`, `UIButton` and `UIPresentationController`.
    // The ivar is the ticket of its scan.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RegiaQrScannerDelegate"]
    #[ivars = u64]
    struct QrScannerDelegate;

    // SAFETY: `NSObjectProtocol` has no requirements beyond being an `NSObject` subclass.
    unsafe impl NSObjectProtocol for QrScannerDelegate {}

    impl QrScannerDelegate {
        // SAFETY: Matches `AVCaptureMetadataOutputObjectsDelegate`'s
        // `captureOutput:didOutputMetadataObjects:fromConnection:` selector (`v@:@@@`).
        #[unsafe(method(captureOutput:didOutputMetadataObjects:fromConnection:))]
        fn did_output_metadata(
            &self,
            _output: &AnyObject,
            objects: &AnyObject,
            _connection: &AnyObject,
        ) {
            // SAFETY: `objects` is an `NSArray<AVMetadataObject *>`; reading `firstObject` and
            // `stringValue` via `respondsToSelector:` is safe on the main queue.
            let decoded: Option<String> = unsafe {
                let first: Option<Retained<AnyObject>> = msg_send![objects, firstObject];
                if let Some(first) = first {
                    let responds: Bool = msg_send![&first, respondsToSelector: sel!(stringValue)];
                    if responds.as_bool() {
                        let value: Option<Retained<NSString>> = msg_send![&first, stringValue];
                        value.map(|s| s.to_string()).filter(|s| !s.is_empty())
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(uri) = decoded {
                finish_scan(*self.ivars(), ScanOutcome::ScannedUri(uri));
            }
        }

        // SAFETY: Target-action method for the Cancel `UIButton` (`v@:@`) on the main thread.
        #[unsafe(method(regiaCancelScan:))]
        fn cancel_scan(&self, _sender: &AnyObject) {
            finish_scan(*self.ivars(), ScanOutcome::Cancelled);
        }

        // SAFETY: Matches `-[UIAdaptivePresentationControllerDelegate
        // presentationControllerDidDismiss:]` (`v@:@`), which UIKit calls on the main thread after
        // the player swiped the modal away.
        #[unsafe(method(presentationControllerDidDismiss:))]
        fn did_dismiss(&self, _controller: &AnyObject) {
            finish_scan(*self.ivars(), ScanOutcome::Cancelled);
        }
    }
);

impl QrScannerDelegate {
    fn new(mtm: MainThreadMarker, ticket: u64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ticket);
        // SAFETY: `NSObject`'s designated initializer on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

/// Present the live camera QR scanner, or deliver [`ScanOutcome::FallbackTypedCode`] when the
/// camera is unavailable, denied, restricted, or on the iOS Simulator. While a scan is running a
/// second one gets [`ScanOutcome::Unavailable`] with reason `busy`.
pub fn present_qr_scanner(on_result: ScanCallback) -> Result<(), HandoffError> {
    let avail = scanner_availability();
    if avail.should_use_typed_fallback() {
        on_result(ScanOutcome::FallbackTypedCode);
        return Ok(());
    }
    let ask = avail.camera_permission == CameraPermission::NotDetermined;
    on_main_queue(move || begin_scan(on_result, ask));
    Ok(())
}

/// Claims the scanner and presents it, after the camera permission prompt when `ask` is set. Main
/// thread only.
fn begin_scan(on_result: ScanCallback, ask: bool) {
    // The game may have closed the modal itself, which UIKit reports to nobody.
    let lost = ACTIVE_SCAN.lost_view(|view| {
        // SAFETY: Read of a live view controller on the main thread.
        let presenter: Option<Retained<AnyObject>> =
            unsafe { msg_send![&view.controller, presentingViewController] };
        presenter.is_none()
    });
    if let Some(ticket) = lost {
        finish_scan(ticket, ScanOutcome::Cancelled);
    }
    let ticket = match ACTIVE_SCAN.claim(on_result) {
        Ok(ticket) => ticket,
        Err(on_result) => {
            return on_result(ScanOutcome::Unavailable {
                reason: "busy".to_string(),
            });
        }
    };
    if !ask {
        return present_scanner_main(ticket);
    }
    // SAFETY: `AVMediaTypeVideo` is an exported AVFoundation constant.
    let (Some(cls), Some(media_type)) = (AnyClass::get(c"AVCaptureDevice"), unsafe { AVMediaTypeVideo })
    else {
        return finish_scan(ticket, ScanOutcome::FallbackTypedCode);
    };
    let block = RcBlock::new(move |granted: Bool| {
        on_main_queue(move || {
            if granted.as_bool() {
                present_scanner_main(ticket);
            } else {
                finish_scan(ticket, ScanOutcome::FallbackTypedCode);
            }
        });
    });
    // SAFETY: `+[AVCaptureDevice requestAccessForMediaType:completionHandler:]` copies `block`
    // and calls it once on an arbitrary queue with a `BOOL`.
    unsafe {
        let _: () = msg_send![
            cls,
            requestAccessForMediaType: media_type,
            completionHandler: &*block
        ];
    }
}

/// Find the topmost presented `UIViewController` on the active key window.
///
/// # Safety
/// Must be called on UIKit's main thread.
unsafe fn topmost_view_controller() -> Option<Retained<AnyObject>> {
    let app_cls = AnyClass::get(c"UIApplication")?;
    // SAFETY: Caller guarantees main thread; standard UIApplication / UIWindowScene traversal.
    unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![app_cls, sharedApplication];
        let app = app?;
        let mut root: Option<Retained<AnyObject>> = None;
        let scenes: Option<Retained<AnyObject>> = msg_send![&app, connectedScenes];
        if let Some(scenes) = scenes {
            let all: Option<Retained<AnyObject>> = msg_send![&scenes, allObjects];
            if let Some(all) = all {
                let count: usize = msg_send![&all, count];
                for i in 0..count {
                    let scene: Option<Retained<AnyObject>> = msg_send![&all, objectAtIndex: i];
                    let Some(scene) = scene else {
                        continue;
                    };
                    let responds: Bool = msg_send![&scene, respondsToSelector: sel!(windows)];
                    if !responds.as_bool() {
                        continue;
                    }
                    let windows: Option<Retained<AnyObject>> = msg_send![&scene, windows];
                    let Some(windows) = windows else {
                        continue;
                    };
                    let wcount: usize = msg_send![&windows, count];
                    for w in 0..wcount {
                        let win: Option<Retained<AnyObject>> = msg_send![&windows, objectAtIndex: w];
                        let Some(win) = win else {
                            continue;
                        };
                        let is_key: Bool = msg_send![&win, isKeyWindow];
                        let vc: Option<Retained<AnyObject>> = msg_send![&win, rootViewController];
                        if is_key.as_bool() && vc.is_some() {
                            root = vc;
                            break;
                        }
                        if root.is_none() && vc.is_some() {
                            root = vc;
                        }
                    }
                    if root.is_some() {
                        break;
                    }
                }
            }
        }
        let mut top = root?;
        loop {
            let next: Option<Retained<AnyObject>> = msg_send![&top, presentedViewController];
            match next {
                Some(child) => top = child,
                None => return Some(top),
            }
        }
    }
}

/// The session of a scan on its way to the thread that starts it.
struct Capture(Retained<AnyObject>);

// SAFETY: `AVCaptureSession` may be started, stopped and released on any thread.
unsafe impl Send for Capture {}

impl Capture {
    fn start(&self) {
        // SAFETY: `self.0` is a live, configured `AVCaptureSession`.
        unsafe {
            let _: () = msg_send![&self.0, startRunning];
        }
    }

    fn stop(&self) {
        // SAFETY: As in `start`.
        unsafe {
            let _: () = msg_send![&self.0, stopRunning];
        }
    }
}

/// Present the QR scanner modal of scan `ticket` on the main thread and start its camera.
fn present_scanner_main(ticket: u64) {
    let built = MainThreadMarker::new().and_then(|mtm| build_scanner(mtm, ticket));
    let Some((presenter, view)) = built else {
        return finish_scan(ticket, ScanOutcome::FallbackTypedCode);
    };
    let controller = view.controller.clone();
    let capture = Capture(view.session.clone());
    if !ACTIVE_SCAN.show(ticket, view) {
        return;
    }
    // SAFETY: `build_scanner` found a live presenter on this, the main thread.
    unsafe {
        let _: () = msg_send![
            &presenter,
            presentViewController: &*controller,
            animated: Bool::YES,
            completion: std::ptr::null::<c_void>()
        ];
    }
    // Start capture on a background thread so UIKit does not hitch.
    let starter = std::thread::Builder::new()
        .name("regia-qr-start".to_string())
        .spawn(move || {
            let capture = &capture;
            ACTIVE_SCAN.run_while_current(ticket, || capture.start(), || capture.stop());
        });
    if starter.is_err() {
        finish_scan(ticket, ScanOutcome::FallbackTypedCode);
    }
}

/// Build the `AVCaptureSession` and the modal of scan `ticket`, and find who presents it.
fn build_scanner(mtm: MainThreadMarker, ticket: u64) -> Option<(Retained<AnyObject>, ScanView)> {
    let (
        Some(dev_cls),
        Some(input_cls),
        Some(session_cls),
        Some(output_cls),
        Some(preview_cls),
        Some(vc_cls),
        Some(arr_cls),
        Some(btn_cls),
        Some(color_cls),
    ) = (
        AnyClass::get(c"AVCaptureDevice"),
        AnyClass::get(c"AVCaptureDeviceInput"),
        AnyClass::get(c"AVCaptureSession"),
        AnyClass::get(c"AVCaptureMetadataOutput"),
        AnyClass::get(c"AVCaptureVideoPreviewLayer"),
        AnyClass::get(c"UIViewController"),
        AnyClass::get(c"NSArray"),
        AnyClass::get(c"UIButton"),
        AnyClass::get(c"UIColor"),
    )
    else {
        return None;
    };
    // SAFETY: `AVMediaTypeVideo` and `AVMetadataObjectTypeQRCode` are exported AVFoundation constants.
    let (Some(media_type), Some(qr_type)) = (unsafe { (AVMediaTypeVideo, AVMetadataObjectTypeQRCode) })
    else {
        return None;
    };

    // SAFETY: Executed on UIKit's main thread (`mtm` verified above); every ObjC class and
    // selector matches Apple's AVFoundation and UIKit public APIs.
    unsafe {
        let presenter = topmost_view_controller()?;
        let device: Option<Retained<AnyObject>> = msg_send![dev_cls, defaultDeviceWithMediaType: media_type];
        let device = device?;
        let mut err: *mut AnyObject = std::ptr::null_mut();
        let input: Option<Retained<AnyObject>> =
            msg_send![input_cls, deviceInputWithDevice: &*device, error: &raw mut err];
        let input = input?;
        let session: Retained<AnyObject> = msg_send![session_cls, new];
        let can_in: Bool = msg_send![&session, canAddInput: &*input];
        if !can_in.as_bool() {
            return None;
        }
        let _: () = msg_send![&session, addInput: &*input];

        let output: Retained<AnyObject> = msg_send![output_cls, new];
        let can_out: Bool = msg_send![&session, canAddOutput: &*output];
        if !can_out.as_bool() {
            return None;
        }
        let _: () = msg_send![&session, addOutput: &*output];

        let delegate = QrScannerDelegate::new(mtm, ticket);
        let main_q: *const c_void = (&raw const _dispatch_main_q).cast();
        let _: () = msg_send![&output, setMetadataObjectsDelegate: &*delegate, queue: main_q];
        let types: Retained<AnyObject> = msg_send![arr_cls, arrayWithObject: qr_type];
        let _: () = msg_send![&output, setMetadataObjectTypes: &*types];

        let vc: Retained<AnyObject> = msg_send![vc_cls, new];
        let view: Option<Retained<AnyObject>> = msg_send![&vc, view];
        if let Some(view) = view {
            let black: Option<Retained<AnyObject>> = msg_send![color_cls, blackColor];
            if let Some(black) = black {
                let _: () = msg_send![&view, setBackgroundColor: &*black];
            }
            let preview: Option<Retained<AnyObject>> = msg_send![preview_cls, layerWithSession: &*session];
            if let Some(preview) = preview {
                let bounds: CgRect = msg_send![&view, bounds];
                let _: () = msg_send![&preview, setFrame: bounds];
                let view_layer: Option<Retained<AnyObject>> = msg_send![&view, layer];
                if let Some(view_layer) = view_layer {
                    let _: () = msg_send![&view_layer, addSublayer: &*preview];
                }
            }
            // Add a Cancel button so the user can dismiss back to typed-code entry.
            let button: Option<Retained<AnyObject>> = msg_send![btn_cls, buttonWithType: 1isize];
            if let Some(button) = button {
                let title = NSString::from_str("Cancel");
                let _: () = msg_send![&button, setTitle: &*title, forState: 0usize];
                let frame = CgRect {
                    origin: CgPoint { x: 20.0, y: 56.0 },
                    size: CgSize {
                        width: 96.0,
                        height: 44.0,
                    },
                };
                let _: () = msg_send![&button, setFrame: frame];
                let _: () = msg_send![
                    &button,
                    addTarget: &*delegate,
                    action: sel!(regiaCancelScan:),
                    forControlEvents: 64usize
                ];
                let _: () = msg_send![&view, addSubview: &*button];
            }
        }
        // UIKit tells this delegate when the player swipes the modal away.
        let sheet: Option<Retained<AnyObject>> = msg_send![&vc, presentationController];
        if let Some(sheet) = sheet {
            let _: () = msg_send![&sheet, setDelegate: &*delegate];
        }
        // The output, the button and the modal do not own their delegate or target. The session
        // and the view controller do through this, so it lives exactly as long as they do.
        for owner in [&session, &vc] {
            objc2::ffi::objc_setAssociatedObject(
                Retained::as_ptr(owner).cast_mut(),
                (&raw const SCAN_DELEGATE_KEY).cast(),
                Retained::as_ptr(&delegate).cast_mut().cast(),
                objc2::ffi::OBJC_ASSOCIATION_RETAIN_NONATOMIC,
            );
        }
        Some((
            presenter,
            ScanView {
                session,
                controller: vc,
            },
        ))
    }
}

/// Its address is the key of the delegate association.
static SCAN_DELEGATE_KEY: u8 = 0;

/// Present `UIActivityViewController` for a `.regiabundle` file (UTType `org.regiaengine.bundle`).
///
/// On iPad, anchors `popoverPresentationController` to the presenter view's center so UIKit does
/// not raise an invalid-popover exception. Calls `on_result` once when the share sheet completes
/// or is dismissed.
pub fn present_bundle_share_sheet(
    bundle_path: &Path,
    on_result: ShareSheetCallback,
) -> Result<(), HandoffError> {
    let path_str = bundle_path
        .to_str()
        .ok_or_else(|| {
            HandoffError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "non-UTF-8 bundle path",
            ))
        })?
        .to_owned();
    on_main_queue(move || present_share_sheet_main(path_str, on_result));
    Ok(())
}

fn present_share_sheet_main(path_str: String, on_result: ShareSheetCallback) {
    let (Some(url_cls), Some(arr_cls), Some(act_cls)) = (
        AnyClass::get(c"NSURL"),
        AnyClass::get(c"NSArray"),
        AnyClass::get(c"UIActivityViewController"),
    ) else {
        on_result(ShareSheetOutcome::Unavailable {
            reason: "uikit_unavailable".to_string(),
        });
        return;
    };

    // SAFETY: Dispatched onto UIKit's main queue by `on_main_queue`; every ObjC class and
    // selector matches Apple's UIKit public API for `UIActivityViewController`.
    unsafe {
        let Some(presenter) = topmost_view_controller() else {
            on_result(ShareSheetOutcome::Failed {
                reason: "no_presenter_view_controller".to_string(),
            });
            return;
        };
        let ns_path = NSString::from_str(&path_str);
        let url: Option<Retained<AnyObject>> = msg_send![url_cls, fileURLWithPath: &*ns_path];
        let Some(url) = url else {
            on_result(ShareSheetOutcome::Failed {
                reason: "invalid_file_url".to_string(),
            });
            return;
        };
        let items: Retained<AnyObject> = msg_send![arr_cls, arrayWithObject: &*url];
        let alloc: Allocated<AnyObject> = msg_send![act_cls, alloc];
        let nil: *mut AnyObject = std::ptr::null_mut();
        let vc: Option<Retained<AnyObject>> =
            msg_send![alloc, initWithActivityItems: &*items, applicationActivities: nil];
        let Some(vc) = vc else {
            on_result(ShareSheetOutcome::Failed {
                reason: "share_sheet_init_failed".to_string(),
            });
            return;
        };

        // Configure iPad popover anchor so `UIActivityViewController` presents cleanly on iPad.
        let popover: Option<Retained<AnyObject>> = msg_send![&vc, popoverPresentationController];
        if let Some(popover) = popover {
            let view: Option<Retained<AnyObject>> = msg_send![&presenter, view];
            if let Some(view) = view {
                let bounds: CgRect = msg_send![&view, bounds];
                let anchor = CgRect {
                    origin: CgPoint {
                        x: bounds.size.width * 0.5,
                        y: bounds.size.height * 0.5,
                    },
                    size: CgSize {
                        width: 1.0,
                        height: 1.0,
                    },
                };
                let _: () = msg_send![&popover, setSourceView: &*view];
                let _: () = msg_send![&popover, setSourceRect: anchor];
            }
        }

        let cb_slot = Mutex::new(Some(on_result));
        let completion = RcBlock::new(
            move |activity_type: *mut AnyObject,
                  completed: Bool,
                  _returned_items: *mut AnyObject,
                  activity_error: *mut AnyObject| {
                let Some(cb) = lock(&cb_slot).take() else {
                    return;
                };
                if !activity_error.is_null() {
                    // SAFETY: UIKit passes a valid `NSError *` when `activity_error` is non-null.
                    let desc: Option<Retained<NSString>> =
                        unsafe { msg_send![activity_error, localizedDescription] };
                    let reason = desc
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "share_sheet_error".to_string());
                    cb(ShareSheetOutcome::Failed { reason });
                    return;
                }
                if completed.as_bool() {
                    let act = if activity_type.is_null() {
                        None
                    } else {
                        // SAFETY: UIKit passes a valid `UIActivityType` (`NSString *`) when non-null.
                        let s: Option<Retained<NSString>> = unsafe { msg_send![activity_type, description] };
                        s.map(|v| v.to_string())
                    };
                    cb(ShareSheetOutcome::Completed { activity_type: act });
                } else {
                    cb(ShareSheetOutcome::Cancelled);
                }
            },
        );
        let _: () = msg_send![&vc, setCompletionWithItemsHandler: &*completion];
        let _: () = msg_send![
            &presenter,
            presentViewController: &*vc,
            animated: Bool::YES,
            completion: std::ptr::null::<c_void>()
        ];
    }
}

// ---------------------------------------------------------------------------------------------
// UIApplication background task and lifecycle observers
// ---------------------------------------------------------------------------------------------

/// `UIBackgroundTaskInvalid` is `0` on iOS.
const BG_TASK_INVALID: usize = 0;

static BG_TASK_ID: AtomicUsize = AtomicUsize::new(BG_TASK_INVALID);

/// Install `UIApplicationDidEnterBackgroundNotification`,
/// `UIApplicationWillEnterForegroundNotification`, and `UIApplicationDidBecomeActiveNotification`
/// observers once per process.
pub fn install_lifecycle_observers() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let center = NSNotificationCenter::defaultCenter();
        let launch_block = RcBlock::new(|_n: NonNull<NSNotification>| {
            ensure_open_url_hooks();
            drain_system_inbox();
        });
        let bg_block = RcBlock::new(|_n: NonNull<NSNotification>| {
            background_coordinator().notify_background();
        });
        let fg_block = RcBlock::new(|_n: NonNull<NSNotification>| {
            ensure_open_url_hooks();
            drain_system_inbox();
            background_coordinator().notify_foreground();
        });
        // SAFETY: UIKit notification constants are `NSString *const` statics; `addObserverForName`
        // copies the blocks and the returned observer tokens live for the process.
        unsafe {
            if let Some(name) = UIApplicationDidFinishLaunchingNotification {
                let token =
                    center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &launch_block);
                std::mem::forget(token);
            }
            if let Some(name) = UIApplicationDidEnterBackgroundNotification {
                let token =
                    center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &bg_block);
                std::mem::forget(token);
            }
            if let Some(name) = UIApplicationWillEnterForegroundNotification {
                let token =
                    center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &fg_block);
                std::mem::forget(token);
            }
            if let Some(name) = UIApplicationDidBecomeActiveNotification {
                let token =
                    center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &fg_block);
                std::mem::forget(token);
            }
        }
    });
}

/// Begin a `UIApplication` background task so an in-flight chunk can finish and commit before
/// iOS suspends the process.
pub fn begin_background_task() {
    if BG_TASK_ID.load(Ordering::Acquire) != BG_TASK_INVALID {
        return;
    }
    let Some(app_cls) = AnyClass::get(c"UIApplication") else {
        return;
    };
    let name = NSString::from_str("org.regiaengine.handoff.chunk");
    let expire = RcBlock::new(|| {
        tracing::warn!(
            target: "regia_handoff",
            "iOS background task expiring; ending task cleanly (verified chunks are preserved)"
        );
        end_background_task();
    });
    // SAFETY: `+[UIApplication sharedApplication]` and
    // `-[UIApplication beginBackgroundTaskWithName:expirationHandler:]` are thread-safe UIKit APIs.
    let task_id: usize = unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![app_cls, sharedApplication];
        match app {
            Some(app) => msg_send![
                &app,
                beginBackgroundTaskWithName: &*name,
                expirationHandler: &*expire
            ],
            None => BG_TASK_INVALID,
        }
    };
    if task_id != BG_TASK_INVALID {
        let prev = BG_TASK_ID.swap(task_id, Ordering::AcqRel);
        if prev != BG_TASK_INVALID {
            end_specific_background_task(prev);
        }
    }
}

/// End any active `UIApplication` background task.
pub fn end_background_task() {
    let task_id = BG_TASK_ID.swap(BG_TASK_INVALID, Ordering::AcqRel);
    if task_id != BG_TASK_INVALID {
        end_specific_background_task(task_id);
    }
}

fn end_specific_background_task(task_id: usize) {
    let Some(app_cls) = AnyClass::get(c"UIApplication") else {
        return;
    };
    // SAFETY: `-[UIApplication endBackgroundTask:]` is thread-safe and `task_id` came from
    // `beginBackgroundTaskWithName:expirationHandler:`.
    unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![app_cls, sharedApplication];
        if let Some(app) = app {
            let _: () = msg_send![&app, endBackgroundTask: task_id];
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Inbound openURL / scene:openURLContexts: hooks and Documents/Inbox drain
// ---------------------------------------------------------------------------------------------

/// Process one incoming `NSURL *`: queue `.regiabundle` files for the import worker or record
/// `regia-companion:` pairing URIs. Returns `true` when the URL belonged to Regia handoff.
///
/// # Safety
/// `url` must be a valid `NSURL *` pointer (or null).
unsafe fn dispatch_incoming_nsurl(url: *mut AnyObject) -> bool {
    if url.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `url` is a valid `NSURL *`.
    unsafe {
        let abs: Option<Retained<NSString>> = msg_send![url, absoluteString];
        if let Some(abs_str) = abs.map(|s| s.to_string()) {
            tracing::info!(target: "regia_handoff", kind = url_kind(&abs_str), "iOS openURL received");
            if abs_str.starts_with(crate::URI_PREFIX) {
                let _ = handle_inbound_pairing_uri(&abs_str);
                return true;
            }
        }
        let is_file: Bool = msg_send![url, isFileURL];
        if !is_file.as_bool() {
            return false;
        }
        let ns_path: Option<Retained<NSString>> = msg_send![url, path];
        let (Some(path), Some(url)) = (ns_path, Retained::retain(url)) else {
            return false;
        };
        let scoped: Bool = msg_send![&url, startAccessingSecurityScopedResource];
        let opened = OpenedFile {
            url,
            scoped: scoped.as_bool(),
            path: PathBuf::from(path.to_string()),
        };
        if !IMPORTS.run(move || opened.import()) {
            tracing::error!(target: "regia_handoff", "no thread for an inbound import");
        }
        true
    }
}

static IMPORTS: ImportQueue = ImportQueue::new();

/// A file UIKit handed over. The app may read it until this value is dropped.
struct OpenedFile {
    url: Retained<AnyObject>,
    scoped: bool,
    path: PathBuf,
}

// SAFETY: `url` is an immutable `NSURL`, which any thread may use and release.
unsafe impl Send for OpenedFile {}

impl OpenedFile {
    fn import(&self) {
        // UIKit puts its own copy of a shared file into Documents/Inbox/.
        let staged = documents_dir().is_ok_and(|docs| self.path.starts_with(docs.join("Inbox")));
        let ev = if staged {
            import_staged_file(&self.path)
        } else {
            Some(handle_inbound_file(&self.path))
        };
        tracing::info!(target: "regia_handoff", ?ev, "iOS openURL file import result");
    }
}

impl Drop for OpenedFile {
    fn drop(&mut self) {
        if self.scoped {
            // SAFETY: Balances the successful `startAccessingSecurityScopedResource` on this URL.
            unsafe {
                let _: () = msg_send![&self.url, stopAccessingSecurityScopedResource];
            }
        }
    }
}

/// Objective-C callback for `-[UIApplicationDelegate application:openURL:options:]`.
///
/// # Safety
/// Registered via `class_addMethod` with encoding `"B@:@@@"` on the active `UIApplicationDelegate`
/// class and invoked by UIKit on the main thread with valid `UIApplication *`, `NSURL *`, and
/// `NSDictionary *` pointers.
unsafe extern "C-unwind" fn app_open_url(
    _this: *mut AnyObject,
    _cmd: Sel,
    _app: *mut AnyObject,
    url: *mut AnyObject,
    _options: *mut AnyObject,
) -> Bool {
    // SAFETY: UIKit passes a valid `NSURL *` as `url`.
    let handled = unsafe { dispatch_incoming_nsurl(url) };
    Bool::new(handled)
}

/// Objective-C callback for `-[UISceneDelegate scene:openURLContexts:]`.
///
/// # Safety
/// Registered via `class_addMethod` with encoding `"v@:@@"` on any connected `UISceneDelegate`
/// class and invoked by UIKit on the main thread with a valid `UIScene *` and `NSSet<UIOpenURLContext *> *`.
unsafe extern "C-unwind" fn scene_open_url_contexts(
    _this: *mut AnyObject,
    _cmd: Sel,
    _scene: *mut AnyObject,
    contexts: *mut AnyObject,
) {
    if contexts.is_null() {
        return;
    }
    // SAFETY: `contexts` is an `NSSet<UIOpenURLContext *> *` passed by UIKit on the main thread.
    unsafe {
        let all: Option<Retained<AnyObject>> = msg_send![contexts, allObjects];
        let Some(all) = all else {
            return;
        };
        let count: usize = msg_send![&all, count];
        for i in 0..count {
            let ctx: Option<Retained<AnyObject>> = msg_send![&all, objectAtIndex: i];
            if let Some(ctx) = ctx {
                let url: *mut AnyObject = msg_send![&ctx, URL];
                let _ = dispatch_incoming_nsurl(url);
            }
        }
    }
}

static OPEN_URL_APP_HOOKED: AtomicBool = AtomicBool::new(false);

/// Retry hooking `UIApplicationDelegate` / `UISceneDelegate` until `UIApplication.sharedApplication`
/// and its delegate actually exist (plugins initialize before `UIApplicationMain` runs).
pub fn ensure_open_url_hooks() {
    if !OPEN_URL_APP_HOOKED.load(Ordering::Acquire) {
        install_open_url_hooks();
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements; `HandoffAppDelegate` adds no ivars and
    // is used only on UIKit's main thread as `UIApplication.sharedApplication.delegate` when winit
    // left the delegate unset (`UIApplicationMain(..., None, None)`).
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RegiaHandoffAppDelegate"]
    struct HandoffAppDelegate;

    // SAFETY: `NSObjectProtocol` has no requirements beyond being an `NSObject` subclass.
    unsafe impl NSObjectProtocol for HandoffAppDelegate {}

    impl HandoffAppDelegate {
        // SAFETY: Matches `-[UIApplicationDelegate application:openURL:options:]` (`B@:@@@`),
        // invoked by UIKit on the main thread with a valid `NSURL *`.
        #[unsafe(method(application:openURL:options:))]
        fn open_url_options(
            &self,
            _app: &AnyObject,
            url: &AnyObject,
            _options: &AnyObject,
        ) -> Bool {
            // SAFETY: `url` is a live `NSURL` reference passed by UIKit.
            let handled = unsafe { dispatch_incoming_nsurl((url as *const AnyObject).cast_mut()) };
            Bool::new(handled)
        }

        // SAFETY: Matches `-[UIApplicationDelegate application:openURL:sourceApplication:annotation:]`.
        #[unsafe(method(application:openURL:sourceApplication:annotation:))]
        fn open_url_legacy(
            &self,
            _app: &AnyObject,
            url: &AnyObject,
            _source_app: *mut AnyObject,
            _annotation: *mut AnyObject,
        ) -> Bool {
            // SAFETY: `url` is a live `NSURL` reference passed by UIKit.
            let handled = unsafe { dispatch_incoming_nsurl((url as *const AnyObject).cast_mut()) };
            Bool::new(handled)
        }

        // SAFETY: Matches `-[UISceneDelegate scene:openURLContexts:]` (`v@:@@`).
        #[unsafe(method(scene:openURLContexts:))]
        fn open_url_contexts(&self, _scene: &AnyObject, contexts: &AnyObject) {
            // SAFETY: `contexts` is a live `NSSet<UIOpenURLContext *>` passed by UIKit.
            unsafe {
                let all: Option<Retained<AnyObject>> = msg_send![contexts, allObjects];
                let Some(all) = all else {
                    return;
                };
                let count: usize = msg_send![&all, count];
                for i in 0..count {
                    let ctx: Option<Retained<AnyObject>> = msg_send![&all, objectAtIndex: i];
                    if let Some(ctx) = ctx {
                        let url: *mut AnyObject = msg_send![&ctx, URL];
                        let _ = dispatch_incoming_nsurl(url);
                    }
                }
            }
        }
    }
);

impl HandoffAppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: `NSObject`'s designated initializer on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

/// Install `application:openURL:options:` on `UIApplication.sharedApplication.delegate` (creating
/// `HandoffAppDelegate` when no delegate is installed, or attaching to an existing delegate's
/// class) and `scene:openURLContexts:` on any connected `UISceneDelegate`.
pub fn install_open_url_hooks() {
    install_lifecycle_observers();
    on_main_queue(|| {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some(app_cls) = AnyClass::get(c"UIApplication") else {
            return;
        };
        // SAFETY: Runs on UIKit's main queue (`mtm` verified). Installs `HandoffAppDelegate` when
        // no delegate exists, or attaches `application:openURL:options:` / `scene:openURLContexts:`
        // on existing delegates and refreshes UIKit's cached selector flags.
        unsafe {
            let app: Option<Retained<AnyObject>> = msg_send![app_cls, sharedApplication];
            let Some(app) = app else {
                return;
            };
            let delegate: Option<Retained<AnyObject>> = msg_send![&app, delegate];
            if !OPEN_URL_APP_HOOKED.swap(true, Ordering::AcqRel) {
                if let Some(delegate) = delegate {
                    let cls: *const AnyClass = delegate.class();
                    let imp: Imp = std::mem::transmute::<
                        unsafe extern "C-unwind" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                            *mut AnyObject,
                            *mut AnyObject,
                        ) -> Bool,
                        Imp,
                    >(app_open_url);
                    let _ = objc2::ffi::class_replaceMethod(
                        cls.cast_mut(),
                        sel!(application:openURL:options:),
                        imp,
                        c"B@:@@@".as_ptr(),
                    );
                    let nil: *mut AnyObject = std::ptr::null_mut();
                    let _: () = msg_send![&app, setDelegate: nil];
                    let _: () = msg_send![&app, setDelegate: &*delegate];
                    tracing::info!(
                        target: "regia_handoff",
                        "attached application:openURL:options: hook to existing UIApplicationDelegate"
                    );
                } else {
                    let new_delegate = HandoffAppDelegate::new(mtm);
                    let _: () = msg_send![&app, setDelegate: &*new_delegate];
                    // UIApplication holds a weak reference to its delegate; keep it alive for the
                    // lifetime of the process.
                    std::mem::forget(new_delegate);
                    tracing::info!(
                        target: "regia_handoff",
                        "installed RegiaHandoffAppDelegate as UIApplicationDelegate"
                    );
                }
            }
            // Also hook any connected UISceneDelegate for UIScene-based apps.
            let scenes: Option<Retained<AnyObject>> = msg_send![&app, connectedScenes];
            if let Some(scenes) = scenes {
                let all: Option<Retained<AnyObject>> = msg_send![&scenes, allObjects];
                if let Some(all) = all {
                    let count: usize = msg_send![&all, count];
                    let scene_imp: Imp = std::mem::transmute::<
                        unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
                        Imp,
                    >(scene_open_url_contexts);
                    for i in 0..count {
                        let scene: Option<Retained<AnyObject>> = msg_send![&all, objectAtIndex: i];
                        let Some(scene) = scene else {
                            continue;
                        };
                        let sdel: Option<Retained<AnyObject>> = msg_send![&scene, delegate];
                        if let Some(sdel) = sdel {
                            let scls: *const AnyClass = sdel.class();
                            let added = objc2::ffi::class_addMethod(
                                scls.cast_mut(),
                                sel!(scene:openURLContexts:),
                                scene_imp,
                                c"v@:@@".as_ptr(),
                            )
                            .as_bool();
                            if added {
                                let nil: *mut AnyObject = std::ptr::null_mut();
                                let _: () = msg_send![&scene, setDelegate: nil];
                                let _: () = msg_send![&scene, setDelegate: &*sdel];
                            }
                        }
                    }
                }
            }
        }
    });
}

/// Drain any `.regiabundle` files that iOS already copied into `<Container>/Documents/Inbox/` on
/// cold launch before the app finished initializing.
///
/// The imports run on a worker thread. Their events come through `poll_inbound_events` and the
/// installed callback.
pub fn drain_system_inbox() {
    let queued = IMPORTS.run(|| {
        if let Ok(docs) = documents_dir() {
            let _ = drain_staging_inbox(&docs.join("Inbox"));
        }
    });
    if !queued {
        tracing::error!(target: "regia_handoff", "no thread for the inbox drain");
    }
}

// ---------------------------------------------------------------------------------------------
// Bonjour DNS-SD browse via libSystem (`DNSServiceBrowse` / `Resolve` / `GetAddrInfo`)
// ---------------------------------------------------------------------------------------------

type DnsServiceRef = *mut c_void;
type DnsServiceFlags = u32;
type DnsServiceErrorType = i32;
type DnsServiceProtocol = u32;

const K_DNS_SERVICE_FLAGS_MORE_COMING: DnsServiceFlags = 0x1;
const K_DNS_SERVICE_FLAGS_ADD: DnsServiceFlags = 0x2;
const K_DNS_SERVICE_PROTOCOL_IPV4: DnsServiceProtocol = 0x1;

type DnsServiceBrowseReply = unsafe extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
);

type DnsServiceResolveReply = unsafe extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
);

type DnsServiceGetAddrInfoReply = unsafe extern "C" fn(
    sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    hostname: *const c_char,
    address: *const libc::sockaddr,
    ttl: u32,
    context: *mut c_void,
);

// SAFETY: Standard `<dns_sd.h>` functions exported by Apple's `libSystem` on every iOS target.
unsafe extern "C" {
    fn DNSServiceBrowse(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        regtype: *const c_char,
        domain: *const c_char,
        callback: DnsServiceBrowseReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    fn DNSServiceResolve(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        callback: DnsServiceResolveReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    fn DNSServiceGetAddrInfo(
        sd_ref: *mut DnsServiceRef,
        flags: DnsServiceFlags,
        interface_index: u32,
        protocol: DnsServiceProtocol,
        hostname: *const c_char,
        callback: DnsServiceGetAddrInfoReply,
        context: *mut c_void,
    ) -> DnsServiceErrorType;

    fn DNSServiceRefSockFD(sd_ref: DnsServiceRef) -> c_int;
    fn DNSServiceProcessResult(sd_ref: DnsServiceRef) -> DnsServiceErrorType;
    fn DNSServiceRefDeallocate(sd_ref: DnsServiceRef);
}

struct BrowseEntry {
    name: String,
    regtype: String,
    domain: String,
    interface_index: u32,
}

struct BrowseState {
    entries: Vec<BrowseEntry>,
    more_coming: bool,
    first_seen: Option<Instant>,
}

/// Callback for `DNSServiceBrowse`.
///
/// # Safety
/// Invoked by `DNSServiceProcessResult` with a `context` pointing to a live `CallbackSlot<BrowseState>` and
/// NUL-terminated C strings.
unsafe extern "C" fn on_browse(
    _sd_ref: DnsServiceRef,
    flags: DnsServiceFlags,
    interface_index: u32,
    error_code: DnsServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
) {
    if error_code != 0 || context.is_null() {
        return;
    }
    // SAFETY: `context` points to a live `CallbackSlot<BrowseState>` on the caller's stack, which is
    // only ever borrowed shared.
    let slot = unsafe { &*context.cast::<CallbackSlot<BrowseState>>() };
    slot.update(|state| state.more_coming = (flags & K_DNS_SERVICE_FLAGS_MORE_COMING) != 0);
    if (flags & K_DNS_SERVICE_FLAGS_ADD) == 0 {
        return;
    }
    if service_name.is_null() || regtype.is_null() || reply_domain.is_null() {
        return;
    }
    // SAFETY: Pointers are checked non-null and guaranteed valid for the callback by libSystem.
    unsafe {
        if let (Ok(name), Ok(rt), Ok(dom)) = (
            CStr::from_ptr(service_name).to_str(),
            CStr::from_ptr(regtype).to_str(),
            CStr::from_ptr(reply_domain).to_str(),
        ) {
            slot.update(|state| {
                state.first_seen.get_or_insert_with(Instant::now);
                if state.entries.len() < MAX_SERVICES
                    && !state.entries.iter().any(|e| {
                        e.name == name
                            && e.regtype == rt
                            && e.domain == dom
                            && e.interface_index == interface_index
                    })
                {
                    state.entries.push(BrowseEntry {
                        name: name.to_string(),
                        regtype: rt.to_string(),
                        domain: dom.to_string(),
                        interface_index,
                    });
                }
            });
        }
    }
}

struct ResolveResult {
    hosttarget: String,
    port: u16,
    txt: Vec<u8>,
}

/// Callback for `DNSServiceResolve`.
///
/// # Safety
/// Invoked by `DNSServiceProcessResult` with a `context` pointing to a live
/// `CallbackSlot<Option<ResolveResult>>`, a
/// NUL-terminated `hosttarget`, and `txt_len` readable bytes at `txt_record`.
unsafe extern "C" fn on_resolve(
    _sd_ref: DnsServiceRef,
    _flags: DnsServiceFlags,
    _interface_index: u32,
    error_code: DnsServiceErrorType,
    _fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
) {
    if error_code != 0 || context.is_null() || hosttarget.is_null() {
        return;
    }
    // SAFETY: `hosttarget` and `txt_record[..txt_len]` are valid for the duration of the callback,
    // and the slot behind `context` is only ever borrowed shared.
    unsafe {
        let slot = &*context.cast::<CallbackSlot<Option<ResolveResult>>>();
        if let Ok(host) = CStr::from_ptr(hosttarget).to_str() {
            let txt = if !txt_record.is_null() && txt_len > 0 {
                std::slice::from_raw_parts(txt_record, usize::from(txt_len)).to_vec()
            } else {
                Vec::new()
            };
            slot.update(|found| {
                *found = Some(ResolveResult {
                    hosttarget: host.to_string(),
                    port: u16::from_be(port),
                    txt,
                });
            });
        }
    }
}

/// Callback for `DNSServiceGetAddrInfo`.
///
/// # Safety
/// Invoked by `DNSServiceProcessResult` with a `context` pointing to a live
/// `CallbackSlot<Vec<String>>` and a valid
/// `sockaddr` pointer when non-null.
unsafe extern "C" fn on_addr_info(
    _sd_ref: DnsServiceRef,
    _flags: DnsServiceFlags,
    _interface_index: u32,
    error_code: DnsServiceErrorType,
    _hostname: *const c_char,
    address: *const libc::sockaddr,
    _ttl: u32,
    context: *mut c_void,
) {
    if error_code != 0 || context.is_null() || address.is_null() {
        return;
    }
    // SAFETY: `address` points to a valid `sockaddr`; when `sa_family == AF_INET`, it is a
    // `sockaddr_in` whose `sin_addr.s_addr` is an IPv4 address in network byte order. The slot
    // behind `context` is only ever borrowed shared.
    unsafe {
        if i32::from((*address).sa_family) != libc::AF_INET {
            return;
        }
        let sin = &*address.cast::<libc::sockaddr_in>();
        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        let text = ip.to_string();
        if parse_ipv4(&text).is_ok() {
            let slot = &*context.cast::<CallbackSlot<Vec<String>>>();
            slot.update(|out| {
                if out.len() < MAX_ADDRESSES && !out.contains(&text) {
                    out.push(text);
                }
            });
        }
    }
}

/// Poll a `DNSServiceRef` up to `timeout` or the end of `limit`, calling `DNSServiceProcessResult` when readable.
///
/// # Safety
/// `sd_ref` must be a live `DNSServiceRef` returned by a `DNSService*` function.
unsafe fn process_until(
    sd_ref: DnsServiceRef,
    limit: &Limit<'_>,
    timeout: Duration,
    done: impl Fn() -> bool,
) {
    // SAFETY: Caller guarantees `sd_ref` is live.
    let fd = unsafe { DNSServiceRefSockFD(sd_ref) };
    if fd < 0 {
        return;
    }
    let deadline = Instant::now() + timeout;
    while !done() {
        let wait = limit.at_most(
            deadline
                .saturating_duration_since(Instant::now())
                .min(SEARCH_STEP),
        );
        if wait.is_zero() {
            break;
        }
        let wait_ms = i32::try_from(wait.as_millis()).unwrap_or(1).max(1);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack `pollfd` for 1 descriptor.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, wait_ms) };
        if rc <= 0 {
            continue;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            // SAFETY: Caller guarantees `sd_ref` is live and its socket is readable.
            if unsafe { DNSServiceProcessResult(sd_ref) } != 0 {
                break;
            }
        }
    }
}

/// Browse `_regia-handoff._tcp` through Apple's system Bonjour (`mDNSResponder`), optionally
/// filtering by TXT `game` and `path`. Resolves all live candidates and prefers the newest
/// unexpired announcement so stale cached records do not mask a fresh server.
pub(crate) fn browse_bonjour(
    want_game: Option<&str>,
    want_path: Option<&str>,
    cancel: &AtomicBool,
) -> Option<Announced> {
    let limit = search_limit(cancel);
    let slot = CallbackSlot::new(BrowseState {
        entries: Vec::new(),
        more_coming: false,
        first_seen: None,
    });
    let mut browse_ref: DnsServiceRef = std::ptr::null_mut();
    // SAFETY: `browse_ref` and `slot` live until `DNSServiceRefDeallocate` returns.
    let err = unsafe {
        DNSServiceBrowse(
            &raw mut browse_ref,
            0,
            0,
            c"_regia-handoff._tcp".as_ptr(),
            c"local.".as_ptr(),
            on_browse,
            slot.context(),
        )
    };
    if err != 0 || browse_ref.is_null() {
        return None;
    }
    // SAFETY: `browse_ref` is live and `slot` is valid on the stack until deallocation.
    unsafe {
        process_until(browse_ref, &limit, Duration::from_millis(1800), || {
            slot.read(|state| {
                !state.entries.is_empty()
                    && !state.more_coming
                    && state
                        .first_seen
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
            })
        });
        DNSServiceRefDeallocate(browse_ref);
    }
    let state = slot.into_inner();

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    pick_newest(
        &state.entries,
        &limit,
        |entry| resolve_entry(entry, &limit, want_game, want_path).filter(|hit| hit.expiry_unix > now_unix),
        |hit| hit_is_reachable(hit, &limit),
    )
}

fn hit_is_reachable(hit: &Announced, limit: &Limit<'_>) -> bool {
    hit.addresses.iter().any(|addr| {
        let wait = limit.at_most(Duration::from_millis(300));
        !wait.is_zero()
            && addr
                .parse::<Ipv4Addr>()
                .is_ok_and(|ip| TcpStream::connect_timeout(&SocketAddr::from((ip, hit.port)), wait).is_ok())
    })
}

fn resolve_entry(
    entry: &BrowseEntry,
    limit: &Limit<'_>,
    want_game: Option<&str>,
    want_path: Option<&str>,
) -> Option<Announced> {
    let c_name = CString::new(entry.name.as_str()).ok()?;
    let c_type = CString::new(entry.regtype.as_str()).ok()?;
    let c_dom = CString::new(entry.domain.as_str()).ok()?;
    let resolved = CallbackSlot::new(None::<ResolveResult>);
    let mut res_ref: DnsServiceRef = std::ptr::null_mut();
    // SAFETY: C strings and `resolved` remain valid until `DNSServiceRefDeallocate`.
    let err = unsafe {
        DNSServiceResolve(
            &raw mut res_ref,
            0,
            entry.interface_index,
            c_name.as_ptr(),
            c_type.as_ptr(),
            c_dom.as_ptr(),
            on_resolve,
            resolved.context(),
        )
    };
    if err != 0 || res_ref.is_null() {
        return None;
    }
    // SAFETY: `res_ref` is live and `resolved` stays on stack until deallocation.
    unsafe {
        process_until(res_ref, limit, Duration::from_millis(1200), || {
            resolved.read(Option::is_some)
        });
        DNSServiceRefDeallocate(res_ref);
    }
    let res = resolved.into_inner()?;
    if res.port == 0 {
        return None;
    }
    let txt = parse_dns_txt_record(&res.txt);
    let game_id = txt.get("game")?.clone();
    let manifest_path = txt.get("path")?.clone();
    let expiry_unix: u64 = txt.get("exp")?.parse().ok()?;
    if let Some(want) = want_game
        && game_id != want
    {
        return None;
    }
    if let Some(want) = want_path
        && manifest_path != want
    {
        return None;
    }

    let addresses = resolve_ipv4(&res.hosttarget, entry.interface_index, limit);
    if addresses.is_empty() {
        return None;
    }
    Some(Announced {
        game_id,
        manifest_path,
        expiry_unix,
        addresses,
        port: res.port,
    })
}

fn resolve_ipv4(hosttarget: &str, interface_index: u32, limit: &Limit<'_>) -> Vec<String> {
    let Ok(c_host) = CString::new(hosttarget) else {
        return Vec::new();
    };
    let found = CallbackSlot::new(Vec::<String>::new());
    // Query across all interfaces (`0` = kDNSServiceInterfaceIndexAny) first so a service seen on
    // an IPv6-only peer interface (such as AWDL) still resolves its LAN/loopback IPv4 address.
    let indices: &[u32] = if interface_index == 0 {
        &[0]
    } else {
        &[0, interface_index]
    };
    for &if_idx in indices {
        let mut addr_ref: DnsServiceRef = std::ptr::null_mut();
        // SAFETY: `c_host` and `found` remain valid until `DNSServiceRefDeallocate`.
        let err = unsafe {
            DNSServiceGetAddrInfo(
                &raw mut addr_ref,
                0,
                if_idx,
                K_DNS_SERVICE_PROTOCOL_IPV4,
                c_host.as_ptr(),
                on_addr_info,
                found.context(),
            )
        };
        if err == 0 && !addr_ref.is_null() {
            // SAFETY: `addr_ref` is live and `found` stays on stack until deallocation.
            unsafe {
                process_until(addr_ref, limit, Duration::from_millis(1200), || {
                    found.read(|out| !out.is_empty())
                });
                DNSServiceRefDeallocate(addr_ref);
            }
        }
        if found.read(|out| !out.is_empty()) {
            break;
        }
    }
    let mut out = found.into_inner();
    if out.is_empty() {
        let host = hosttarget.trim_end_matches('.').to_owned();
        let addrs: Vec<SocketAddr> = wait_for_call(limit, Duration::from_millis(1200), move || {
            std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 0u16))
                .map(Iterator::collect)
                .unwrap_or_default()
        })
        .unwrap_or_default();
        for sa in addrs {
            if let SocketAddr::V4(v4) = sa {
                let text = v4.ip().to_string();
                if out.len() < MAX_ADDRESSES
                    && parse_ipv4(&text).is_ok()
                    && !out.iter().any(|existing| existing == &text)
                {
                    out.push(text);
                }
            }
        }
    }
    out
}
