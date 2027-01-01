//! Per-Monitor V2 DPI awareness verification and safe-failure gating (Layer 2).
//!
//! Prefers the embedded application manifest (`assets/screenlayout.manifest` via
//! `build.rs`). Only when a process/test harness is not already Per-Monitor V2
//! does [`ensure_per_monitor_v2_awareness`] attempt a single fallback
//! `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`.
//!
//! All Win32 DPI API calls live strictly inside this module (zero direct Win32
//! DPI calls in `src/bin/screenlayout.rs` or test binaries; zero `GetDpiForMonitor`
//! calls on per-monitor-aware threads).

use std::sync::Once;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HWND};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetAwarenessFromDpiAwarenessContext, GetDpiForWindow,
    GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_PER_MONITOR_AWARE,
};

/// Effective Per-Monitor V2 DPI awareness verification status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DpiAwarenessStatus {
    /// Verified Per-Monitor V2 via `GetThreadDpiAwarenessContext` +
    /// `AreDpiAwarenessContextsEqual(..., DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`.
    PerMonitorV2,
    /// Effective Per-Monitor V2 context could not be confirmed on one or more
    /// participating threads; mixed-DPI relative/multi-monitor writes are blocked.
    #[default]
    Unverified,
}

impl DpiAwarenessStatus {
    #[inline]
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::PerMonitorV2)
    }

    /// Combine two independent thread verifications: verified only if BOTH are
    /// verified Per-Monitor V2.
    #[inline]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::PerMonitorV2, Self::PerMonitorV2) => Self::PerMonitorV2,
            _ => Self::Unverified,
        }
    }

    #[inline]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::PerMonitorV2 => 1,
            Self::Unverified => 2,
        }
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::PerMonitorV2,
            _ => Self::Unverified,
        }
    }
}

/// Inspect the calling thread's effective DPI awareness context without
/// mutating process state.
///
/// Must be called on both `zoneflow-native` and `zoneflow-worker` threads (in
/// addition to startup) so any per-thread or host-enforced virtualization is
/// detected reliably.
pub fn verify_thread_per_monitor_v2_awareness() -> DpiAwarenessStatus {
    // SAFETY: `GetThreadDpiAwarenessContext`, `AreDpiAwarenessContextsEqual`,
    // and `GetAwarenessFromDpiAwarenessContext` take no pointers and inspect
    // only the calling thread's DPI awareness context handle.
    unsafe {
        let ctx = GetThreadDpiAwarenessContext();
        let exact_pmv2 =
            AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool();
        let awareness = GetAwarenessFromDpiAwarenessContext(ctx);
        if exact_pmv2 && awareness == DPI_AWARENESS_PER_MONITOR_AWARE {
            DpiAwarenessStatus::PerMonitorV2
        } else {
            DpiAwarenessStatus::Unverified
        }
    }
}

/// Verify Per-Monitor V2 DPI awareness for the current process/thread,
/// preferring the embedded application manifest.
///
/// If the calling thread is already Per-Monitor V2 (from the embedded manifest),
/// returns `DpiAwarenessStatus::PerMonitorV2` immediately without calling
/// `SetProcessDpiAwarenessContext`. Otherwise (for example, unmanifested
/// `cargo test` runners), attempts `SetProcessDpiAwarenessContext` once,
/// handles `ERROR_ACCESS_DENIED` gracefully, and re-verifies the effective
/// thread context.
pub fn ensure_per_monitor_v2_awareness() -> DpiAwarenessStatus {
    if verify_thread_per_monitor_v2_awareness().is_verified() {
        return DpiAwarenessStatus::PerMonitorV2;
    }

    static FALLBACK_ONCE: Once = Once::new();
    FALLBACK_ONCE.call_once(|| {
        // SAFETY: `SetProcessDpiAwarenessContext` takes a predefined pseudo-handle
        // constant by value and sets the process default DPI awareness once.
        if let Err(e) =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
        {
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                tracing::debug!(
                    error = %e,
                    "SetProcessDpiAwarenessContext returned ERROR_ACCESS_DENIED (already set by manifest or host)"
                );
            } else {
                tracing::warn!(
                    error = %e,
                    "SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) failed"
                );
            }
        }
    });

    let status = verify_thread_per_monitor_v2_awareness();
    if !status.is_verified() {
        tracing::warn!(
            "effective Per-Monitor V2 DPI awareness could not be verified; mixed-DPI relative/multi-monitor writes will be gated"
        );
    }
    status
}

/// Query the DPI for a top-level window via `GetDpiForWindow`.
///
/// Returns `None` when `hwnd == 0` or `GetDpiForWindow` returns `0` (invalid
/// or destroyed window per Microsoft Learn). All Win32 DPI API calls stay
/// isolated inside this Layer-2 module (zero direct Win32 DPI calls in
/// binaries or tests; zero `GetDpiForMonitor` calls).
pub fn window_dpi(hwnd: isize) -> Option<u32> {
    if hwnd == 0 {
        return None;
    }
    // SAFETY: `GetDpiForWindow` takes a window handle by value and returns 0
    // if the handle is invalid without dereferencing caller memory.
    let dpi = unsafe { GetDpiForWindow(HWND(hwnd as *mut _)) };
    (dpi > 0).then_some(dpi)
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_per_monitor_v2_awareness, verify_thread_per_monitor_v2_awareness, window_dpi,
        DpiAwarenessStatus,
    };

    #[test]
    fn dpi_status_combine_requires_all_threads_verified() {
        assert_eq!(
            DpiAwarenessStatus::PerMonitorV2.combine(DpiAwarenessStatus::PerMonitorV2),
            DpiAwarenessStatus::PerMonitorV2
        );
        assert_eq!(
            DpiAwarenessStatus::PerMonitorV2.combine(DpiAwarenessStatus::Unverified),
            DpiAwarenessStatus::Unverified
        );
        assert_eq!(
            DpiAwarenessStatus::Unverified.combine(DpiAwarenessStatus::PerMonitorV2),
            DpiAwarenessStatus::Unverified
        );
        assert_eq!(
            DpiAwarenessStatus::Unverified.combine(DpiAwarenessStatus::Unverified),
            DpiAwarenessStatus::Unverified
        );
    }

    #[test]
    fn ensure_and_verify_per_monitor_v2_awareness_succeeds_across_threads() {
        let startup = ensure_per_monitor_v2_awareness();
        let worker_status = std::thread::spawn(verify_thread_per_monitor_v2_awareness)
            .join()
            .expect("worker thread join");
        let native_status = std::thread::spawn(verify_thread_per_monitor_v2_awareness)
            .join()
            .expect("native thread join");
        let combined = startup.combine(worker_status).combine(native_status);
        // Under a normal Windows 11 test runner, fallback SetProcessDpiAwarenessContext
        // succeeds and all spawned threads inherit Per-Monitor V2. If a locked-down
        // host policy prevents PMv2, every thread consistently reports Unverified.
        assert_eq!(combined, startup);
        assert_eq!(worker_status, native_status);
    }

    #[test]
    fn window_dpi_returns_none_for_null_hwnd() {
        assert_eq!(window_dpi(0), None);
    }
}
