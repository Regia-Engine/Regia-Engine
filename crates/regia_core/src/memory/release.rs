// SPDX-License-Identifier: MPL-2.0
//! Hands the C allocator's free pages back to the system ([`release_free_memory`], ADR-14509).
//!
//! glibc keeps freed memory in its arenas, so a process that frees many small blocks keeps their
//! pages resident. `malloc_trim(0)` consolidates the free lists and releases every whole free
//! page in every arena (`madvise(MADV_DONTNEED)` inside free chunks, a shrink at the top), never a
//! live block. The bytes released are measured as the drop in resident set size across the call,
//! read from `/proc/self/statm` (resident pages, field 2) times the page size.

/// Asks the C allocator to return its free pages to the system and reports the bytes released.
///
/// `Some(bytes)` where the release can be measured: Linux with glibc, where the result is the
/// drop in resident set size across the trim (0 when nothing was free, or when other threads
/// touched as many new pages meanwhile). `None` elsewhere: other C allocators and platforms have
/// no trim this function can call and measure, and it does nothing there.
///
/// Costs a walk of every malloc arena; call it after a level unload or another large free, not
/// per frame.
#[must_use]
pub fn release_free_memory() -> Option<usize> {
    let _span = tracing::debug_span!("release_free_memory").entered();
    imp::release()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)] // documented MT-Safe libc calls with integer arguments only; see each SAFETY note
mod imp {
    use std::io::Read;

    pub(super) fn release() -> Option<usize> {
        let before = resident_bytes()?;
        // SAFETY: malloc_trim is MT-Safe and takes a padding size, with no pointer or ownership
        // preconditions. It releases only free pages from glibc's arenas, never live blocks.
        unsafe { libc::malloc_trim(0) };
        let after = resident_bytes()?;
        Some(before.saturating_sub(after))
    }

    /// The resident set size in bytes. Reads into a stack buffer so the measurement itself does
    /// not allocate between the two reads.
    fn resident_bytes() -> Option<usize> {
        let mut buf = [0u8; 128];
        let mut file = std::fs::File::open("/proc/self/statm").ok()?;
        let mut len = 0;
        while len < buf.len() {
            match file.read(&mut buf[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        let text = std::str::from_utf8(&buf[..len]).ok()?;
        let pages: usize = text.split_ascii_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf is MT-Safe and takes an integer name; no pointers.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        pages.checked_mul(page)
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod imp {
    pub(super) fn release() -> Option<usize> {
        None
    }
}
