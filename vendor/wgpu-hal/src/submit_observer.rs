//! Optional observation of queue submissions.
//!
//! wgpu-core sends every submission of every backend through the dynamic queue, so a callback here
//! also sees the ones made directly on a `wgpu::Queue`.

/// Called on the submitting thread before each queue submission.
pub type Observer = fn();

#[cfg(any(dx12, gles_with_std, metal, vulkan))]
static OBSERVER: std::sync::OnceLock<Observer> = std::sync::OnceLock::new();

/// Installs the process's observer. The first one stays.
#[cfg(any(dx12, gles_with_std, metal, vulkan))]
pub fn install(observer: Observer) {
    let _ = OBSERVER.set(observer);
}

pub(crate) fn notify() {
    #[cfg(any(dx12, gles_with_std, metal, vulkan))]
    if let Some(observer) = OBSERVER.get() {
        observer();
    }
}
