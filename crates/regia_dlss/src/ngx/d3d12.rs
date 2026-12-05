// SPDX-License-Identifier: MPL-2.0
//! NGX on wgpu's D3D12 backend (ADR-10168).
//!
//! The NGX D3D12 entry points (`NVSDK_NGX_D3D12_*` and the SDK header's `NGX_D3D12_*_DLSS_EXT`
//! helpers) take the `ID3D12Device`, a graphics command list and the `ID3D12Resource` of every
//! input. wgpu-hal 30 hands out the device, the queue and each texture's resource, but not the
//! command list a wgpu encoder records into. So NGX records on command lists of its own (a small
//! ring per feature, each with its allocator), which run on wgpu's own `ID3D12CommandQueue`
//! between two wgpu submissions: the queue runs them in submission order, so the frame's work
//! recorded before the evaluate (submitted first) is done before NGX reads its images, and the
//! work submitted after reads NGX's output. A fence of the ring tells when a list may be
//! recorded again and when the feature may be released.
//!
//! Resource states: the evaluate records wgpu transitions to the sampled state for the inputs
//! and the storage state for the output on the host's encoder (wgpu maps them to the D3D12
//! shader-resource and unordered-access states); NGX leaves them in those states.

use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError};

use wgpu::hal::api::Dx12;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_FENCE_FLAG_NONE, ID3D12CommandAllocator, ID3D12CommandList,
    ID3D12CommandQueue, ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList,
};
use windows::core::Interface;

use super::sys::*;
use super::{check, with_feature_info};
use crate::{DlssError, EvalInputs, NgxConfig, NgxFailure};

/// Command lists per feature: one evaluate per frame, so three frames may be in flight before a
/// record waits for the GPU.
const RING_SLOTS: usize = 3;

/// A D3D12 call failed.
fn d3d12_error(call: &str, error: &windows::core::Error) -> DlssError {
    DlssError::Wgpu(format!("D3D12 {call}: {error}"))
}

/// The address of `device`'s `ID3D12Device`, `None` on another backend.
pub(super) fn device_identity(device: &wgpu::Device) -> Option<usize> {
    // SAFETY: only the device's address is read, while `device` is alive.
    let hal = unsafe { device.as_hal::<Dx12>() }?;
    Some(hal.raw_device().as_raw() as usize)
}

/// `device`'s `ID3D12Device` (a new reference).
fn raw_device(device: &wgpu::Device) -> Result<ID3D12Device, DlssError> {
    // SAFETY: the interface is cloned (AddRef) while `device` is alive.
    let hal = unsafe { device.as_hal::<Dx12>() }.ok_or(DlssError::NotVulkan)?;
    Ok(hal.raw_device().clone())
}

/// `queue`'s `ID3D12CommandQueue` (a new reference).
fn raw_queue(queue: &wgpu::Queue) -> Result<ID3D12CommandQueue, DlssError> {
    // SAFETY: the interface is cloned (AddRef) while `queue` is alive.
    let hal = unsafe { queue.as_hal::<Dx12>() }.ok_or(DlssError::NotVulkan)?;
    Ok(hal.as_raw().clone())
}

/// NGX's D3D12 init on the device at `raw` and its capability parameters. The caller holds the
/// process's native lock.
pub(super) fn init(config: &NgxConfig, raw: usize) -> Result<*mut NVSDK_NGX_Parameter, DlssError> {
    let device = raw as *mut c_void;
    with_feature_info(
        config,
        NVSDK_NGX_Feature_NVSDK_NGX_Feature_SuperSampling,
        |info| {
            // SAFETY: `device` is a live `ID3D12Device` (the caller's wgpu device holds it); `info`'s
            // strings outlive the call.
            check("D3D12_Init_with_ProjectID", unsafe {
                NVSDK_NGX_D3D12_Init_with_ProjectID(
                    info.Identifier.v.ProjectDesc.ProjectId,
                    NVSDK_NGX_EngineType_NVSDK_NGX_ENGINE_TYPE_CUSTOM,
                    info.Identifier.v.ProjectDesc.EngineVersion,
                    info.ApplicationDataPath,
                    device.cast(),
                    info.FeatureInfo,
                    NVSDK_NGX_Version_NVSDK_NGX_Version_API,
                )
            })
        },
    )??;
    let mut params = ptr::null_mut();
    // SAFETY: NGX is initialised on this device; it allocates the parameter block.
    if let Err(error) = check("D3D12_GetCapabilityParameters", unsafe {
        NVSDK_NGX_D3D12_GetCapabilityParameters(&mut params)
    }) {
        // SAFETY: undo the init above on this device.
        unsafe { NVSDK_NGX_D3D12_Shutdown1(device.cast()) };
        return Err(error);
    }
    Ok(params)
}

/// Releases `params` and shuts NGX down on the device at `raw` (once, by the last owner, with the
/// native lock held and the GPU idle).
pub(super) fn shutdown(params: *mut NVSDK_NGX_Parameter, raw: usize) {
    // SAFETY: `params` came from GetCapabilityParameters on this device, which is still alive (the
    // shared state holds its wgpu device); both are released once.
    unsafe {
        if let Err(error) = check(
            "D3D12_DestroyParameters",
            NVSDK_NGX_D3D12_DestroyParameters(params),
        ) {
            tracing::warn!(target: "regia_dlss", %error, "NGX parameter release failed");
        }
        if let Err(error) = check(
            "D3D12_Shutdown1",
            NVSDK_NGX_D3D12_Shutdown1((raw as *mut c_void).cast()),
        ) {
            tracing::warn!(target: "regia_dlss", %error, "NGX shutdown failed");
        }
    }
}

/// Releases a feature (its lists have finished).
pub(super) fn release_feature(handle: *mut NVSDK_NGX_Handle) -> Result<(), DlssError> {
    // SAFETY: the feature was created on this device and is released once, by its last owner.
    check("D3D12_ReleaseFeature", unsafe {
        NVSDK_NGX_D3D12_ReleaseFeature(handle)
    })
}

/// Creates the DLSS feature on a list of a new ring, runs it on `queue` and waits for it.
pub(super) fn create_feature(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    params: *mut NVSDK_NGX_Parameter,
    create: &mut NVSDK_NGX_DLSS_Create_Params,
) -> Result<(*mut NVSDK_NGX_Handle, Arc<Ring>), DlssError> {
    let ring = Arc::new(Ring::new(&raw_device(device)?)?);
    let mut feature = ptr::null_mut();
    let work = ring.record(Vec::new(), |list| {
        // SAFETY: `list` is open on this device; `params` is live and the caller holds its lock.
        check("D3D12_CREATE_DLSS_EXT", unsafe {
            NGX_D3D12_CREATE_DLSS_EXT(list, 1, 1, &mut feature, params, create)
        })
    })?;
    work.execute(queue)?;
    ring.wait_all();
    if feature.is_null() {
        return Err(DlssError::Ngx {
            call: "D3D12_CREATE_DLSS_EXT",
            failure: NgxFailure::FeatureNotFound,
        });
    }
    Ok((feature, ring))
}

/// The `ID3D12Resource` of `view`'s texture (borrowed: the caller keeps the texture alive).
fn resource(view: &wgpu::TextureView) -> Result<*mut ID3D12Resource, DlssError> {
    // SAFETY: the hal guard is held only to read the resource's address while `view` is alive.
    let raw = unsafe {
        view.texture()
            .as_hal::<Dx12>()
            .map(|hal| hal.raw_resource().as_raw())
    }
    .ok_or(DlssError::NotVulkan)?;
    Ok(raw.cast())
}

/// NGX's D3D12 evaluate block for `inputs`: the same values as the Vulkan block, with each image
/// as its `ID3D12Resource`.
pub(super) fn eval_params(inputs: &EvalInputs<'_>) -> Result<NVSDK_NGX_D3D12_DLSS_Eval_Params, DlssError> {
    let optional = |view: Option<&wgpu::TextureView>| {
        view.map(resource)
            .transpose()
            .map(|r| r.unwrap_or(ptr::null_mut()))
    };
    // SAFETY: a plain C struct of pointers, numbers and C enums, for which all-zero is valid (null
    // optional resources, zero subrect bases); every field NGX needs is set below.
    let mut eval: NVSDK_NGX_D3D12_DLSS_Eval_Params = unsafe { std::mem::zeroed() };
    eval.Feature.pInColor = resource(inputs.color)?;
    eval.Feature.pInOutput = resource(inputs.output)?;
    eval.Feature.InSharpness = 0.0;
    eval.pInDepth = resource(inputs.depth)?;
    eval.pInMotionVectors = resource(inputs.motion)?;
    eval.InJitterOffsetX = inputs.jitter[0];
    eval.InJitterOffsetY = inputs.jitter[1];
    eval.InRenderSubrectDimensions = NVSDK_NGX_Dimensions {
        Width: inputs.render_size[0],
        Height: inputs.render_size[1],
    };
    eval.InReset = i32::from(inputs.reset);
    eval.InMVScaleX = inputs.motion_scale[0];
    eval.InMVScaleY = inputs.motion_scale[1];
    eval.pInTransparencyMask = optional(inputs.transparency)?;
    eval.pInExposureTexture = optional(inputs.exposure)?;
    eval.pInBiasCurrentColorMask = optional(inputs.reactive)?;
    eval.InPreExposure = 1.0;
    eval.InExposureScale = 1.0;
    eval.InToneMapperType = NVSDK_NGX_ToneMapperType_NVSDK_NGX_TONEMAPPER_STRING;
    eval.InFrameTimeDeltaInMsec = inputs.frame_time_ms;
    Ok(eval)
}

/// One command list of the ring.
struct Slot {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The fence value its last execution signals; 0 when it has not run since its last record.
    value: u64,
    /// Bumped on every record, so work of an older record cannot run the list again.
    generation: u64,
    /// The textures whose resources the last record names, held until that record has run.
    keep: Vec<wgpu::Texture>,
}

struct RingState {
    slots: Vec<Slot>,
    next: usize,
    last_value: u64,
}

/// A feature's command lists and the fence that tracks them.
pub(crate) struct Ring {
    fence: ID3D12Fence,
    state: Mutex<RingState>,
}

// SAFETY: D3D12 devices, queues, fences and allocators are free-threaded; a command list and its
// allocator are only used under `state`'s lock (record, execute) or by the sole owner (drop).
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

impl Ring {
    fn new(device: &ID3D12Device) -> Result<Self, DlssError> {
        // SAFETY: plain object creation on a live device.
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| d3d12_error("CreateFence", &e))?;
        let mut slots = Vec::with_capacity(RING_SLOTS);
        for _ in 0..RING_SLOTS {
            // SAFETY: plain object creation on a live device.
            let allocator: ID3D12CommandAllocator =
                unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
                    .map_err(|e| d3d12_error("CreateCommandAllocator", &e))?;
            // SAFETY: as above; the list is created open on `allocator` and closed at once, so every
            // record starts with a reset.
            let list: ID3D12GraphicsCommandList =
                unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None) }
                    .map_err(|e| d3d12_error("CreateCommandList", &e))?;
            // SAFETY: the list was just created open.
            unsafe { list.Close() }.map_err(|e| d3d12_error("Close", &e))?;
            slots.push(Slot {
                allocator,
                list,
                value: 0,
                generation: 0,
                keep: Vec::new(),
            });
        }
        Ok(Self {
            fence,
            state: Mutex::new(RingState {
                slots,
                next: 0,
                last_value: 0,
            }),
        })
    }

    /// Blocks until the fence reaches `value` (0: nothing to wait for). A removed device reports
    /// the largest value, so this never hangs on a lost device.
    fn wait(&self, value: u64) {
        // SAFETY: reads and waits on a live fence; a null event makes the call block until the
        // value is reached (documented for `ID3D12Fence::SetEventOnCompletion`).
        unsafe {
            if value == 0 || self.fence.GetCompletedValue() >= value {
                return;
            }
            if let Err(error) = self.fence.SetEventOnCompletion(value, HANDLE::default()) {
                tracing::warn!(target: "regia_dlss", %error, "waiting for NGX's D3D12 list failed");
            }
        }
    }

    /// Blocks until every list that ran has finished.
    pub(crate) fn wait_all(&self) {
        let last = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_value;
        self.wait(last);
    }

    /// Records `body` on the next list (after waiting for its previous run) and returns the work
    /// that runs it. `keep` lives until that run has finished.
    pub(crate) fn record(
        self: &Arc<Self>,
        keep: Vec<wgpu::Texture>,
        body: impl FnOnce(*mut ID3D12GraphicsCommandList_) -> Result<(), DlssError>,
    ) -> Result<QueueWork, DlssError> {
        let mut state = self.state.lock().map_err(|_| DlssError::Poisoned)?;
        let index = state.next;
        state.next = (index + 1) % RING_SLOTS;
        let slot = &mut state.slots[index];
        self.wait(slot.value);
        slot.value = 0;
        slot.generation += 1;
        slot.keep = keep;
        // SAFETY: the list's previous run has finished (waited above) and nothing else records it
        // (the lock); a closed list is reset on its own allocator.
        unsafe {
            slot.allocator
                .Reset()
                .map_err(|e| d3d12_error("CommandAllocator::Reset", &e))?;
            slot.list
                .Reset(&slot.allocator, None)
                .map_err(|e| d3d12_error("GraphicsCommandList::Reset", &e))?;
        }
        let recorded = body(slot.list.as_raw().cast());
        // SAFETY: the list is open (reset above); it is closed whether or not NGX succeeded.
        let closed = unsafe { slot.list.Close() }.map_err(|e| d3d12_error("GraphicsCommandList::Close", &e));
        recorded?;
        closed?;
        Ok(QueueWork {
            ring: Arc::clone(self),
            slot: index,
            generation: slot.generation,
        })
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.wait_all();
    }
}

/// The bindgen name of the command-list type NGX's helpers take (an opaque C struct).
pub(crate) type ID3D12GraphicsCommandList_ = super::sys::ID3D12GraphicsCommandList;

/// NGX's D3D12 commands of one evaluate (or a feature creation), recorded and waiting to run on
/// the render queue. Dropping it unrun runs nothing.
pub(crate) struct QueueWork {
    ring: Arc<Ring>,
    slot: usize,
    generation: u64,
}

impl QueueWork {
    /// Runs the list on `queue`'s `ID3D12CommandQueue` and signals the ring's fence after it.
    /// Everything submitted to `queue` before runs first, everything submitted after runs later.
    pub(crate) fn execute(self, queue: &wgpu::Queue) -> Result<(), DlssError> {
        let raw = raw_queue(queue)?;
        let mut state = self.ring.state.lock().map_err(|_| DlssError::Poisoned)?;
        let value = state.last_value + 1;
        let slot = &mut state.slots[self.slot];
        if slot.generation != self.generation || slot.value != 0 {
            return Err(DlssError::Ngx {
                call: "d3d12_execute",
                failure: NgxFailure::InvalidParameter,
            });
        }
        let list: ID3D12CommandList = slot.list.clone().into();
        // SAFETY: the list is closed and was recorded on this queue's device; the fence belongs to the
        // same device. The textures it names are held in the slot until the fence passes `value`.
        unsafe {
            raw.ExecuteCommandLists(&[Some(list)]);
            raw.Signal(&self.ring.fence, value)
                .map_err(|e| d3d12_error("CommandQueue::Signal", &e))?;
        }
        slot.value = value;
        state.last_value = value;
        Ok(())
    }
}
