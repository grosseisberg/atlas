//! Returning freed memory to the system (ADR-059).
//!
//! Loading the store parses tens of megabytes on several threads. The C
//! library keeps what they free for later use, which for a window that then
//! sits idle is several times what it needs.

/// Gives memory freed by all threads back to the system. Takes some tens of
/// milliseconds after a catalog load, so call it off the main thread.
/// Does nothing where the C library is not glibc.
pub fn release() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: glibc's `malloc_trim` may be called from any thread at any
        // time; it only touches memory the allocator already holds as free.
        crate::timing::timed_sync("memory release", || unsafe { malloc_trim(0) });
    }
}
