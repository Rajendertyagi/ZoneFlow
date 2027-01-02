//! `--web-panel-host` child process implementation (Windows + `gui` feature only).
//!
//! Runs on the child process's **main thread** as the sole WebView2 STA and Win32
//! message-pump thread (`CoInitializeEx(None, COINIT_APARTMENTTHREADED)` ...
//! `CoUninitialize()`). Never initializes GPUI, tray, hotkeys, or the main worker,
//! and never contends on `zoneflow.log`.

use super::ipc_pipe::{write_all_pipe, BoundedPipeLineReader, OwnedHandle};
use crate::core::engine_core::Rect;
use crate::core::web_panel::{
    compute_panel_client_layout, decode_ipc_line, encode_ipc_line, is_missing_runtime_hresult,
    normalize_web_panel_url, AddressBarEditState, EnvironmentLifecycleState, HostCommand,
    HostEvent, WebPanelErrorKind, WebPanelState, WEB_PANEL_CHILD_BROWSER_EXIT_WAIT_MS,
    WEB_PANEL_HOST_CLASS,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString,
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Controller3,
    ICoreWebView2ControllerOptions3, ICoreWebView2Environment, ICoreWebView2Environment10,
    ICoreWebView2Environment5, ICoreWebView2EnvironmentOptions, ICoreWebView2EnvironmentOptions7,
    COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS, COREWEBVIEW2_COLOR,
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    COREWEBVIEW2_RELEASE_CHANNELS_STABLE, COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
};
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler, BrowserProcessExitedEventHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, HistoryChangedEventHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, ProcessFailedEventHandler, SourceChangedEventHandler,
};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    GetHandleInformation, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, HBRUSH, HFONT, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, EM_SETSEL, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_L, VK_MENU, VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindowVisible, KillTimer, MoveWindow,
    PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetTimer, SetWindowPos,
    SetWindowTextW, ShowWindow, TranslateMessage, BN_CLICKED, CW_USEDEFAULT, EN_CHANGE,
    EN_KILLFOCUS, EN_SETFOCUS, ES_AUTOHSCROLL, HMENU, HWND_MESSAGE, MSG, SIZE_MINIMIZED,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_DPICHANGED, WM_KEYDOWN, WM_MOVE,
    WM_MOVING, WM_NCDESTROY, WM_SETFONT, WM_SHOWWINDOW, WM_SIZE, WM_TIMER, WNDCLASSW, WS_BORDER,
    WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW, WS_TABSTOP,
};

const WM_APP_IPC_CMD: u32 = WM_APP + 1;
const WM_APP_IPC_EOF: u32 = WM_APP + 2;
const WM_APP_EDIT_SUBMIT: u32 = WM_APP + 3;
const WM_APP_EDIT_CANCEL: u32 = WM_APP + 4;

const TIMER_ID_SHUTDOWN_WAIT: usize = 1;
const CTRL_ID_EDIT: usize = 1001;
const CTRL_ID_GO_BTN: usize = 1002;
const EDIT_SUBCLASS_ID: usize = 42;

const IPC_MSG_CLASS: &str = "ZoneFlowWebPanelIpcMsg";
const DEFAULT_BG_COLOR: COREWEBVIEW2_COLOR = COREWEBVIEW2_COLOR {
    A: 255,
    R: 20,
    G: 20,
    B: 24,
};

#[derive(Clone, Debug)]
struct HostCliArgs {
    udf: PathBuf,
    ipc_in: Option<usize>,
    ipc_out: Option<usize>,
    test_hang_on_shutdown: bool,
}

fn default_udf_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("ZoneFlow").join("WebView2");
        }
    }
    std::env::temp_dir().join("ZoneFlow").join("WebView2")
}

fn parse_cli_args(args: &[String]) -> HostCliArgs {
    let mut udf = default_udf_dir();
    let mut ipc_in = None;
    let mut ipc_out = None;
    let mut test_hang_on_shutdown = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--udf" if i + 1 < args.len() => {
                udf = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--ipc-in" if i + 1 < args.len() => {
                ipc_in = args[i + 1].parse::<usize>().ok();
                i += 2;
            }
            "--ipc-out" if i + 1 < args.len() => {
                ipc_out = args[i + 1].parse::<usize>().ok();
                i += 2;
            }
            "--test-hang-on-shutdown" => {
                test_hang_on_shutdown = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    HostCliArgs {
        udf,
        ipc_in,
        ipc_out,
        test_hang_on_shutdown,
    }
}

/// Initialize dedicated child logging so `--web-panel-host` NEVER contends on `zoneflow.log`.
fn init_child_logging(udf: &Path) {
    let log_path = udf
        .parent()
        .map(|p| p.join("web-panel-host.log"))
        .unwrap_or_else(|| {
            std::env::var("LOCALAPPDATA")
                .map(|l| PathBuf::from(l).join("ZoneFlow").join("web-panel-host.log"))
                .unwrap_or_else(|_| std::env::temp_dir().join("web-panel-host.log"))
        });
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(move || -> Box<dyn std::io::Write> {
            if let Ok(f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                return Box::new(f);
            }
            Box::new(std::io::sink())
        })
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

#[repr(C)]
struct DllVersionInfo {
    cb_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
}

/// Initialize Common Controls and verify whether ComCtl32 v6 visual styles are active
/// under the executable's embedded manifest (`gpui.lib` / `screenlayout.manifest`).
fn init_and_check_comctl_v6() -> bool {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_STANDARD_CLASSES,
    };
    // SAFETY: `icc` is a valid initialized stack struct.
    unsafe {
        let _ = InitCommonControlsEx(&icc);
    }
    let module_name = to_wide("comctl32.dll");
    // SAFETY: `comctl32.dll` is loaded by `InitCommonControlsEx`; `DllGetVersion`
    // fills a local `DllVersionInfo` struct.
    unsafe {
        let Ok(hmod) = GetModuleHandleW(PCWSTR(module_name.as_ptr())) else {
            return false;
        };
        let Some(proc) = GetProcAddress(hmod, windows::core::s!("DllGetVersion")) else {
            return false;
        };
        let dll_get_version: extern "system" fn(*mut DllVersionInfo) -> i32 =
            std::mem::transmute(proc);
        let mut info = DllVersionInfo {
            cb_size: std::mem::size_of::<DllVersionInfo>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
        };
        if dll_get_version(&mut info) == 0 {
            info.dw_major_version >= 6
        } else {
            false
        }
    }
}

/// Diagnostic-only query of `GetAvailableCoreWebView2BrowserVersionString`
/// (frees the returned `PWSTR` with `CoTaskMemFree` via `take_pwstr`).
/// Never used as the deciding Evergreen Runtime check — stable-only
/// `CreateCoreWebView2EnvironmentWithOptions` with `COREWEBVIEW2_RELEASE_CHANNELS_STABLE`
/// is the sole authoritative check.
fn diagnostic_browser_version() -> Option<String> {
    let mut raw = PWSTR::null();
    // SAFETY: `raw` is a local out-pointer; `take_pwstr` calls `CoTaskMemFree`.
    let hr = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut raw) };
    if hr.is_ok() && !raw.is_null() {
        let s = take_pwstr(raw);
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsString::from(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn create_dpi_font(dpi: u32) -> HFONT {
    let eff = dpi.max(96) as i32;
    let height = -((14 * eff + 48) / 96);
    let face = to_wide("Segoe UI");
    // SAFETY: `face` is a NUL-terminated UTF-16 string.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            400, // FW_NORMAL
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::FONT_CHARSET(1), // DEFAULT_CHARSET
            windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0),
            windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0),
            windows::Win32::Graphics::Gdi::FONT_QUALITY(5), // CLEARTYPE_QUALITY
            0,
            PCWSTR(face.as_ptr()),
        )
    }
}

fn read_window_text(hwnd: HWND) -> String {
    // SAFETY: `hwnd` is a live child EDIT handle; `buf` is sized from `GetWindowTextLengthW`.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..(copied as usize).min(buf.len())])
    }
}

fn set_window_text(hwnd: HWND, text: &str) {
    let wide = to_wide(text);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
    }
}

#[derive(Default)]
struct EventTokens {
    accel_key: Option<i64>,
    nav_starting: Option<i64>,
    source_changed: Option<i64>,
    history_changed: Option<i64>,
    nav_completed: Option<i64>,
    new_window: Option<i64>,
    process_failed: Option<i64>,
}

struct PanelHostEntry {
    generation: u64,
    hwnd: HWND,
    edit_hwnd: HWND,
    go_button_hwnd: HWND,
    font: HFONT,
    dpi: u32,
    env_generation: u64,
    initial_url: String,
    address_bar: AddressBarEditState,
    last_webview_bounds: Rect,
    navigation_tracker: NavigationTracker,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    tokens: EventTokens,
    controller_creating: bool,
    closing: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NavigationTracker {
    #[default]
    Idle,
    /// An identified navigation is currently in flight (`Navigating`).
    InProgress(u64),
    /// The latest identified navigation has already settled (`Ready` / `Failed`).
    /// Retaining the ID continues rejecting late/stale completions, while late unreadable
    /// completions (`None`) are ignored instead of overwriting the settled panel state.
    Settled(u64),
    /// Most recent navigation failed to report a `NavigationId`;
    /// prior IDs are invalidated and `Failed` has already been emitted so the panel cannot stall.
    Unidentified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavigationCompletionAction {
    /// Matching `NavigationId` (or idle): apply normal `Ready` / `Failed` completion.
    Apply,
    /// Superseded, already-settled, or already-failed navigation: ignore without touching panel state.
    Ignore,
    /// In-flight navigation completed without a readable `NavigationId`: invalidate tracking and
    /// transition out of `Navigating` to `Failed` so the panel cannot stall.
    FailUnidentified,
}

/// Pure helper for `NavigationStarting` -> `NavigationCompleted` overlap tracking.
///
/// WebView2 navigation events can overlap when a new navigation supersedes an in-flight one.
/// Only the latest `NavigationId` may settle panel state (`Ready` / `Failed`).
/// Failed `NavigationId` reads are handled fail-closed without stalling in `Navigating`:
/// - `record_navigation_starting` returns `false` on `None`, invalidating prior IDs so the caller
///   emits `Failed` instead of `Navigating`.
/// - `navigation_completion_action` returns `FailUnidentified` only when an `InProgress`
///   navigation completes without a readable `NavigationId`, so the caller transitions out of
///   `Navigating` to `Failed` without letting late unreadable completions overwrite a `Settled` panel.
fn record_navigation_starting(tracker: &mut NavigationTracker, nav_id: Option<u64>) -> bool {
    match nav_id {
        Some(id) => {
            *tracker = NavigationTracker::InProgress(id);
            true
        }
        None => {
            *tracker = NavigationTracker::Unidentified;
            false
        }
    }
}

fn record_navigation_completed(tracker: &mut NavigationTracker, nav_id: Option<u64>) {
    if let Some(id) = nav_id {
        *tracker = NavigationTracker::Settled(id);
    }
}

fn navigation_completion_action(
    tracker: NavigationTracker,
    nav_id: Option<u64>,
) -> NavigationCompletionAction {
    match (tracker, nav_id) {
        (NavigationTracker::InProgress(current), Some(id)) if current == id => {
            NavigationCompletionAction::Apply
        }
        (NavigationTracker::Idle, Some(_)) => NavigationCompletionAction::Apply,
        (NavigationTracker::InProgress(_), None) => NavigationCompletionAction::FailUnidentified,
        (NavigationTracker::InProgress(_), Some(_))
        | (NavigationTracker::Settled(_), _)
        | (NavigationTracker::Idle, None)
        | (NavigationTracker::Unidentified, _) => NavigationCompletionAction::Ignore,
    }
}

struct DetachedController {
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    tokens: EventTokens,
}

impl DetachedController {
    /// Remove all registered COM event handlers and close the controller.
    /// MUST be called **outside** any `STA_STATE.borrow_mut()` scope because
    /// out-of-process COM calls can synchronously pump `SendMessage` back into
    /// `panel_host_wnd_proc`.
    fn close_outside_sta(mut self) {
        if let Some(ref wv) = self.webview {
            // SAFETY: Removing previously registered event tokens on the owning STA thread.
            unsafe {
                if let Some(tok) = self.tokens.nav_starting.take() {
                    let _ = wv.remove_NavigationStarting(tok);
                }
                if let Some(tok) = self.tokens.source_changed.take() {
                    let _ = wv.remove_SourceChanged(tok);
                }
                if let Some(tok) = self.tokens.history_changed.take() {
                    let _ = wv.remove_HistoryChanged(tok);
                }
                if let Some(tok) = self.tokens.nav_completed.take() {
                    let _ = wv.remove_NavigationCompleted(tok);
                }
                if let Some(tok) = self.tokens.new_window.take() {
                    let _ = wv.remove_NewWindowRequested(tok);
                }
                if let Some(tok) = self.tokens.process_failed.take() {
                    let _ = wv.remove_ProcessFailed(tok);
                }
            }
        }
        if let Some(ref ctrl) = self.controller {
            // SAFETY: Removing accelerator handler and closing controller on STA thread before HWND destroy.
            unsafe {
                if let Some(tok) = self.tokens.accel_key.take() {
                    let _ = ctrl.remove_AcceleratorKeyPressed(tok);
                }
                let _ = ctrl.Close();
            }
        }
        self.webview = None;
        self.controller = None;
    }
}

struct DetachedEnvironment {
    env: ICoreWebView2Environment,
    token: Option<i64>,
}

impl DetachedEnvironment {
    /// Remove `BrowserProcessExited` token and drop the environment outside `STA_STATE`.
    fn release_outside_sta(self) {
        if let Some(tok) = self.token {
            if let Ok(env5) = self.env.cast::<ICoreWebView2Environment5>() {
                // SAFETY: Removing previously registered event token on STA thread outside RefCell borrow.
                unsafe {
                    let _ = env5.remove_BrowserProcessExited(tok);
                }
            }
        }
        drop(self.env);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnvAcquisition {
    ReuseLive,
    StartNew,
    WaitForPending,
}

fn apply_bounds_outside_sta(ctrl_bounds: Option<(ICoreWebView2Controller, RECT)>) {
    if let Some((ctrl, bounds)) = ctrl_bounds {
        // SAFETY: Out-of-process COM `SetBounds` called on STA thread outside `STA_STATE` borrow.
        unsafe {
            let _ = ctrl.SetBounds(bounds);
        }
    }
}

impl PanelHostEntry {
    /// Pure Rust extraction of COM pointers and event tokens; never calls COM.
    fn take_controller_for_close(&mut self) -> DetachedController {
        self.navigation_tracker = NavigationTracker::Idle;
        DetachedController {
            controller: self.controller.take(),
            webview: self.webview.take(),
            tokens: std::mem::take(&mut self.tokens),
        }
    }

    /// Update Win32 child control layout and return `(controller, bounds)` so the caller
    /// can invoke `ICoreWebView2Controller::SetBounds` **after** releasing `STA_STATE`.
    fn compute_and_apply_win32_layout(&mut self) -> Option<(ICoreWebView2Controller, RECT)> {
        let mut cr = RECT::default();
        // SAFETY: `self.hwnd` is a valid host HWND.
        if unsafe { GetClientRect(self.hwnd, &mut cr) }.is_err() {
            return None;
        }
        let cw = cr.right - cr.left;
        let ch = cr.bottom - cr.top;
        if cw <= 0 || ch <= 0 {
            return None;
        }
        let layout = compute_panel_client_layout(cw, ch, self.dpi, self.address_bar.visible);
        // SAFETY: Updating Win32 child controls on the owning STA thread (zero COM calls).
        unsafe {
            if self.address_bar.visible {
                let _ = MoveWindow(
                    self.edit_hwnd,
                    layout.edit_rect.x,
                    layout.edit_rect.y,
                    layout.edit_rect.w,
                    layout.edit_rect.h,
                    true,
                );
                let _ = MoveWindow(
                    self.go_button_hwnd,
                    layout.go_button_rect.x,
                    layout.go_button_rect.y,
                    layout.go_button_rect.w,
                    layout.go_button_rect.h,
                    true,
                );
                let _ = ShowWindow(self.edit_hwnd, SW_SHOW);
                let _ = ShowWindow(self.go_button_hwnd, SW_SHOW);
            } else {
                let _ = ShowWindow(self.edit_hwnd, SW_HIDE);
                let _ = ShowWindow(self.go_button_hwnd, SW_HIDE);
            }
        }
        self.last_webview_bounds = layout.webview_bounds;
        self.controller.clone().map(|ctrl| {
            let bounds = RECT {
                left: layout.webview_bounds.x,
                top: layout.webview_bounds.y,
                right: layout.webview_bounds.x + layout.webview_bounds.w,
                bottom: layout.webview_bounds.y + layout.webview_bounds.h,
            };
            (ctrl, bounds)
        })
    }

    fn set_edit_text_programmatic(&mut self, text: &str) {
        SUPPRESS_EDIT_CHANGE.with(|c| c.set(true));
        set_window_text(self.edit_hwnd, text);
        SUPPRESS_EDIT_CHANGE.with(|c| c.set(false));
    }

    fn update_font_for_dpi(&mut self, new_dpi: u32) {
        self.dpi = new_dpi.max(96);
        let new_font = create_dpi_font(self.dpi);
        if !new_font.0.is_null() {
            // SAFETY: Assigning font to live child controls and deleting prior font object.
            unsafe {
                let _ = SendMessageW(
                    self.edit_hwnd,
                    WM_SETFONT,
                    Some(WPARAM(new_font.0 as usize)),
                    Some(LPARAM(1)),
                );
                let _ = SendMessageW(
                    self.go_button_hwnd,
                    WM_SETFONT,
                    Some(WPARAM(new_font.0 as usize)),
                    Some(LPARAM(1)),
                );
                if !self.font.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(self.font.0));
                }
            }
            self.font = new_font;
        }
    }
}

impl Drop for PanelHostEntry {
    fn drop(&mut self) {
        // Callers move `PanelHostEntry` out of `STA_STATE` before dropping so any fallback
        // COM cleanup here never executes while `STA_STATE` is borrowed.
        if self.controller.is_some() || self.webview.is_some() {
            self.take_controller_for_close().close_outside_sta();
        }
        if !self.font.0.is_null() {
            // SAFETY: Owned HFONT deleted once on Drop.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
            self.font = HFONT::default();
        }
    }
}

struct HostStaState {
    udf: PathBuf,
    test_hang_on_shutdown: bool,
    msg_hwnd: HWND,
    cmd_queue: Arc<Mutex<VecDeque<HostCommand>>>,
    evt_tx: mpsc::Sender<HostEvent>,
    env: Option<ICoreWebView2Environment>,
    env_creating: bool,
    browser_exited_token: Option<i64>,
    env_lifecycle: EnvironmentLifecycleState,
    pending_panels_for_env: Vec<String>,
    panels: BTreeMap<String, PanelHostEntry>,
    hwnd_to_panel: BTreeMap<isize, String>,
    shutting_down: bool,
    shutdown_waited: bool,
    bg_brush: HBRUSH,
}

impl HostStaState {
    fn emit(&self, event: HostEvent) {
        let _ = self.evt_tx.send(event);
    }

    /// Pure Rust extraction of a dead environment ready for release; caller must invoke
    /// `DetachedEnvironment::release_outside_sta` after dropping the `STA_STATE` borrow.
    fn take_dead_environment_if_ready(&mut self) -> Option<DetachedEnvironment> {
        if !self.env_lifecycle.can_release_dead_environment() {
            return None;
        }
        let env = self.env.take();
        let token = self.browser_exited_token.take();
        self.env_lifecycle.on_environment_dropped();
        env.map(|env| DetachedEnvironment { env, token })
    }

    fn acquire_environment_for_panel_policy(
        has_env: bool,
        env_creating: &mut bool,
        env_lifecycle: &EnvironmentLifecycleState,
        pending_panels_for_env: &mut Vec<String>,
        panel_id: &str,
    ) -> EnvAcquisition {
        if has_env && !env_lifecycle.browser_exited && !env_lifecycle.browser_failure_seen {
            return EnvAcquisition::ReuseLive;
        }
        if !pending_panels_for_env.iter().any(|id| id == panel_id) {
            pending_panels_for_env.push(panel_id.to_string());
        }
        if !has_env && !*env_creating {
            *env_creating = true;
            EnvAcquisition::StartNew
        } else {
            EnvAcquisition::WaitForPending
        }
    }

    /// Shared environment acquisition policy for both `create_panel_on_sta` and
    /// `reload_panel_on_sta`:
    /// - Reuses `self.env` ONLY when `self.env.is_some() && !browser_exited && !browser_failure_seen`.
    /// - Otherwise queues `panel_id` in `pending_panels_for_env` and starts a new environment
    ///   ONLY when `self.env.is_none() && !self.env_creating`.
    fn acquire_environment_for_panel(
        &mut self,
        panel_id: &str,
    ) -> (EnvAcquisition, Option<DetachedEnvironment>) {
        let dead_env = self.take_dead_environment_if_ready();
        let acq = Self::acquire_environment_for_panel_policy(
            self.env.is_some(),
            &mut self.env_creating,
            &self.env_lifecycle,
            &mut self.pending_panels_for_env,
            panel_id,
        );
        (acq, dead_env)
    }
}

fn finish_shutdown_and_quit() {
    let extracted = with_sta(|st| {
        if st.msg_hwnd.0.is_null() {
            return None;
        }
        let msg_hwnd = st.msg_hwnd;
        let detached_env = st.env.take().map(|env| DetachedEnvironment {
            env,
            token: st.browser_exited_token.take(),
        });
        st.env_lifecycle.on_environment_dropped();
        st.emit(HostEvent::HostShutdownComplete {
            waited_for_browser_exit: st.shutdown_waited,
            browser_exited: st.env_lifecycle.browser_exited,
        });
        Some((msg_hwnd, detached_env))
    })
    .flatten();

    let Some((msg_hwnd, detached_env)) = extracted else {
        return;
    };
    // SAFETY: Canceling shutdown timer, releasing COM environment, and posting WM_QUIT
    // outside `STA_STATE` borrow.
    unsafe {
        let _ = KillTimer(Some(msg_hwnd), TIMER_ID_SHUTDOWN_WAIT);
    }
    if let Some(env) = detached_env {
        env.release_outside_sta();
    }
    unsafe {
        PostQuitMessage(0);
    }
}

thread_local! {
    static STA_STATE: RefCell<Option<HostStaState>> = const { RefCell::new(None) };
    static SUPPRESS_EDIT_CHANGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn with_sta<R>(f: impl FnOnce(&mut HostStaState) -> R) -> Option<R> {
    STA_STATE.with(|cell| {
        let mut opt = cell.borrow_mut();
        opt.as_mut().map(f)
    })
}

/// Entry point for `screenlayout.exe --web-panel-host`.
///
/// Called from `src/bin/screenlayout.rs` **before** `acquire_single_instance()`.
pub fn run_host_process(args: &[String]) -> i32 {
    let cli = parse_cli_args(args);
    init_child_logging(&cli.udf);

    // Validate inherited parent IPC pipe handles BEFORE initializing COM, Common Controls,
    // or creating any windows so a stray `--web-panel-host` invocation exits immediately.
    let Some(in_handle) = cli.ipc_in.and_then(OwnedHandle::from_inherited_raw) else {
        tracing::error!("missing --ipc-in pipe handle; exiting without creating windows");
        return 3;
    };
    let Some(out_handle) = cli.ipc_out.and_then(OwnedHandle::from_inherited_raw) else {
        tracing::error!("missing --ipc-out pipe handle; exiting without creating windows");
        return 3;
    };
    let mut in_flags = 0u32;
    let mut out_flags = 0u32;
    // SAFETY: `GetHandleInformation` checks whether each inherited handle is valid in this process.
    let handles_valid = unsafe {
        GetHandleInformation(in_handle.raw(), &mut in_flags).is_ok()
            && GetHandleInformation(out_handle.raw(), &mut out_flags).is_ok()
    };
    if !handles_valid {
        tracing::error!(
            "invalid inherited --ipc-in/--ipc-out handle; exiting without creating windows"
        );
        return 3;
    }

    let dpi_status = crate::platform::win32::ensure_per_monitor_v2_awareness();
    tracing::info!(
        pid = std::process::id(),
        udf = %cli.udf.display(),
        dpi = ?dpi_status,
        "starting --web-panel-host"
    );

    let comctl_v6 = init_and_check_comctl_v6();
    let runtime_version = diagnostic_browser_version();
    tracing::info!(
        comctl_v6,
        runtime_version = ?runtime_version,
        "initialized child host diagnostics"
    );

    // Initialize COM as STA on the child's MAIN thread before any WebView2 calls.
    // SAFETY: Balanced with `CoUninitialize()` before process exit on this exact thread.
    let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if com_hr.is_err() {
        tracing::error!(error = ?com_hr, "CoInitializeEx(COINIT_APARTMENTTHREADED) failed");
        return 2;
    }

    let exit_code = run_sta_loop(cli, in_handle, out_handle, runtime_version, comctl_v6);

    // SAFETY: All WebView2 controllers, environments, and HWNDs have been dropped above.
    unsafe {
        CoUninitialize();
    }
    tracing::info!(exit_code, "--web-panel-host exiting cleanly");
    exit_code
}

fn run_sta_loop(
    cli: HostCliArgs,
    in_handle: OwnedHandle,
    out_handle: OwnedHandle,
    runtime_version: Option<String>,
    comctl_v6: bool,
) -> i32 {
    // Register IPC message-only class and `ZoneFlowWebPanelHost` window class.
    // SAFETY: Standard Win32 class registration on the main STA thread.
    let (hinstance, bg_brush) = unsafe {
        let hmod = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let hinst = HINSTANCE(hmod.0);
        let brush = CreateSolidBrush(COLORREF(0x0018_1414)); // RGB(20, 20, 24)

        let ipc_cls = to_wide(IPC_MSG_CLASS);
        let ipc_wc = WNDCLASSW {
            lpfnWndProc: Some(ipc_msg_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(ipc_cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&ipc_wc);

        let host_cls = to_wide(WEB_PANEL_HOST_CLASS);
        let host_wc = WNDCLASSW {
            lpfnWndProc: Some(panel_host_wnd_proc),
            hInstance: hinst,
            hbrBackground: brush,
            lpszClassName: PCWSTR(host_cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&host_wc);
        (hinst, brush)
    };

    // Create message-only window so the pipe reader thread can wake the STA pump via `PostMessageW`.
    let ipc_cls = to_wide(IPC_MSG_CLASS);
    let msg_hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(ipc_cls.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        )
    };
    let Ok(msg_hwnd) = msg_hwnd else {
        tracing::error!("failed to create message-only IPC window");
        unsafe {
            let _ = DeleteObject(HGDIOBJ(bg_brush.0));
        }
        return 4;
    };

    // Spawn dedicated non-blocking IPC writer thread (child -> parent events).
    let (evt_tx, evt_rx) = mpsc::channel::<HostEvent>();
    let writer_thread = match std::thread::Builder::new()
        .name("web-panel-child-writer".into())
        .spawn(move || {
            let out_handle = out_handle;
            while let Ok(ev) = evt_rx.recv() {
                match encode_ipc_line(&ev) {
                    Ok(bytes) => {
                        if let Err(e) = write_all_pipe(out_handle.raw(), &bytes) {
                            tracing::debug!(error = %e, "child IPC writer pipe closed");
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "dropping oversized child IPC event");
                    }
                }
            }
            drop(out_handle);
        }) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn web-panel-child-writer thread");
            unsafe {
                let _ = DestroyWindow(msg_hwnd);
                let _ = DeleteObject(HGDIOBJ(bg_brush.0));
            }
            return 5;
        }
    };

    let cmd_queue = Arc::new(Mutex::new(VecDeque::<HostCommand>::new()));

    // Install thread-local STA state before starting the reader thread or emitting HostReady.
    STA_STATE.with(|cell| {
        *cell.borrow_mut() = Some(HostStaState {
            udf: cli.udf.clone(),
            test_hang_on_shutdown: cli.test_hang_on_shutdown,
            msg_hwnd,
            cmd_queue: cmd_queue.clone(),
            evt_tx: evt_tx.clone(),
            env: None,
            env_creating: false,
            browser_exited_token: None,
            env_lifecycle: EnvironmentLifecycleState::default(),
            pending_panels_for_env: Vec::new(),
            panels: BTreeMap::new(),
            hwnd_to_panel: BTreeMap::new(),
            shutting_down: false,
            shutdown_waited: false,
            bg_brush,
        });
    });

    // Spawn dedicated non-blocking IPC reader thread (parent -> child commands).
    let reader_queue = cmd_queue.clone();
    let msg_hwnd_raw = msg_hwnd.0 as isize;
    let _reader_thread = match std::thread::Builder::new()
        .name("web-panel-child-reader".into())
        .spawn(move || {
            let mut reader = BoundedPipeLineReader::new(in_handle);
            loop {
                match reader.read_line() {
                    Ok(Some(line)) => match decode_ipc_line::<HostCommand>(&line) {
                        Ok(cmd) => {
                            if let Ok(mut q) = reader_queue.lock() {
                                q.push_back(cmd);
                            }
                            // SAFETY: `PostMessageW` is thread-safe and wakes the STA GetMessageW loop.
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(msg_hwnd_raw as *mut _)),
                                    WM_APP_IPC_CMD,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "ignoring malformed parent IPC command");
                        }
                    },
                    Err(e @ crate::core::web_panel::IpcFrameError::FrameTooLarge { .. }) => {
                        // Oversized frame was drained to `\n`/EOF by `BoundedPipeLineReader`;
                        // log and keep reading instead of treating it as parent disconnect.
                        tracing::warn!(error = %e, "dropping oversized parent IPC command frame");
                    }
                    Ok(None) | Err(_) => {
                        // Pipe EOF / broken pipe = graceful child-quit signal.
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(msg_hwnd_raw as *mut _)),
                                WM_APP_IPC_EOF,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                        break;
                    }
                }
            }
        }) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn web-panel-child-reader thread");
            let old_state = STA_STATE.with(|cell| cell.borrow_mut().take());
            drop(old_state);
            drop(evt_tx);
            let _ = writer_thread.join();
            unsafe {
                let _ = DestroyWindow(msg_hwnd);
                let _ = DeleteObject(HGDIOBJ(bg_brush.0));
            }
            return 6;
        }
    };

    // Emit HostReady to parent.
    let _ = evt_tx.send(HostEvent::HostReady {
        pid: std::process::id(),
        runtime_version,
        comctl_v6,
    });

    // Standard Win32 STA message pump on the child's main thread.
    let mut msg = MSG::default();
    // SAFETY: Standard GetMessageW / TranslateMessage / DispatchMessageW loop on main STA thread.
    // Check `.0 > 0` per Microsoft's GetMessageW docs so `-1` (error) exits instead of spinning.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Move STA state out of the RefCell BEFORE dropping it so any Drop cleanup never
    // runs while `STA_STATE` is borrowed.
    let old_state = STA_STATE.with(|cell| cell.borrow_mut().take());
    let brush_to_delete = old_state.as_ref().map(|s| s.bg_brush);
    drop(old_state);
    unsafe {
        let _ = DestroyWindow(msg_hwnd);
        if let Some(b) = brush_to_delete {
            let _ = DeleteObject(HGDIOBJ(b.0));
        }
    }
    drop(evt_tx);
    let _ = writer_thread.join();
    0
}

/* ==================== STA command & lifecycle handlers ================== */

fn drain_ipc_commands() {
    let cmds: Vec<HostCommand> = with_sta(|st| {
        let mut out = Vec::new();
        if let Ok(mut q) = st.cmd_queue.lock() {
            while let Some(c) = q.pop_front() {
                out.push(c);
            }
        }
        out
    })
    .unwrap_or_default();

    for cmd in cmds {
        handle_host_command(cmd);
    }
}

fn handle_host_command(cmd: HostCommand) {
    match cmd {
        HostCommand::CreatePanel {
            panel_id,
            generation,
            title,
            url,
            show_address_bar,
            initial_rect,
        } => {
            create_panel_on_sta(
                panel_id,
                generation,
                title,
                url,
                show_address_bar,
                initial_rect,
            );
        }
        HostCommand::Navigate {
            panel_id,
            generation,
            url,
        } => {
            navigate_panel_on_sta(&panel_id, generation, &url);
        }
        HostCommand::Reload {
            panel_id,
            generation,
        } => {
            reload_panel_on_sta(&panel_id, generation);
        }
        HostCommand::SetTitle {
            panel_id,
            generation,
            title,
        } => {
            with_sta(|st| {
                if let Some(p) = st.panels.get(&panel_id) {
                    if p.generation == generation {
                        set_window_text(p.hwnd, &title);
                    }
                }
            });
        }
        HostCommand::SetAddressBarVisible {
            panel_id,
            generation,
            visible,
        } => {
            let ctrl_bounds = with_sta(|st| {
                st.panels
                    .get_mut(&panel_id)
                    .filter(|p| p.generation == generation)
                    .and_then(|p| {
                        p.address_bar.visible = visible;
                        p.compute_and_apply_win32_layout()
                    })
            })
            .flatten();
            apply_bounds_outside_sta(ctrl_bounds);
        }
        HostCommand::ClosePanel {
            panel_id,
            generation,
        } => {
            let hwnd = with_sta(|st| {
                st.panels
                    .get(&panel_id)
                    .filter(|p| p.generation == generation)
                    .map(|p| p.hwnd)
            })
            .flatten();
            if let Some(h) = hwnd {
                // SAFETY: Sending WM_CLOSE drives the exact same single-panel close path.
                unsafe {
                    let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        HostCommand::QueryDiagnostics {
            panel_id,
            generation,
        } => {
            query_panel_diagnostics_on_sta(&panel_id, generation);
        }
        HostCommand::Shutdown => {
            begin_ordered_shutdown();
        }
    }
}

fn create_panel_on_sta(
    panel_id: String,
    generation: u64,
    title: String,
    url: String,
    show_address_bar: bool,
    initial_rect: Option<Rect>,
) {
    // If an older generation of this panel is still open, close it first.
    let existing_hwnd = with_sta(|st| st.panels.get(&panel_id).map(|p| p.hwnd)).flatten();
    if let Some(old_hwnd) = existing_hwnd {
        close_single_panel_by_hwnd(old_hwnd, false);
    }

    let normalized_url = match normalize_web_panel_url(&url) {
        Ok(u) => u,
        Err(e) => {
            with_sta(|st| {
                st.emit(HostEvent::PanelStateChanged {
                    panel_id: panel_id.clone(),
                    generation,
                    state: WebPanelState::Failed,
                    current_url: None,
                    error_kind: Some(WebPanelErrorKind::InvalidAddress),
                    error: Some(e.to_string()),
                });
            });
            return;
        }
    };

    let (x, y, w, h) = match initial_rect {
        Some(r) if r.w > 100 && r.h > 100 => (r.x, r.y, r.w, r.h),
        _ => (CW_USEDEFAULT, CW_USEDEFAULT, 960, 700),
    };

    let cls = to_wide(WEB_PANEL_HOST_CLASS);
    let title_w = to_wide(&title);
    let edit_cls = to_wide("EDIT");
    let btn_cls = to_wide("BUTTON");
    let go_w = to_wide("Go");

    // SAFETY: Creating top-level `ZoneFlowWebPanelHost` window and its child EDIT + Go BUTTON
    // on the main STA thread.
    let created = unsafe {
        let hinst = HINSTANCE(GetModuleHandleW(PCWSTR::null()).unwrap_or_default().0);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst),
            None,
        );
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                tracing::error!(panel_id = %panel_id, error = %e, "CreateWindowExW failed for Web panel host window");
                with_sta(|st| {
                    st.emit(HostEvent::PanelStateChanged {
                        panel_id: panel_id.clone(),
                        generation,
                        state: WebPanelState::Failed,
                        current_url: None,
                        error_kind: Some(WebPanelErrorKind::HostError),
                        error: Some(format!("Failed to create Web panel host window: {e}")),
                    });
                });
                return;
            }
        };
        let edit_hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(edit_cls.as_ptr()),
            PCWSTR::null(),
            WS_CHILD | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            0,
            0,
            100,
            24,
            Some(hwnd),
            Some(HMENU(CTRL_ID_EDIT as *mut _)),
            Some(hinst),
            None,
        ) {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) => {
                let _ = DestroyWindow(hwnd);
                with_sta(|st| {
                    st.emit(HostEvent::PanelStateChanged {
                        panel_id: panel_id.clone(),
                        generation,
                        state: WebPanelState::Failed,
                        current_url: None,
                        error_kind: Some(WebPanelErrorKind::HostError),
                        error: Some(
                            "Failed to create address-bar EDIT control: null HWND".to_string(),
                        ),
                    });
                });
                return;
            }
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                with_sta(|st| {
                    st.emit(HostEvent::PanelStateChanged {
                        panel_id: panel_id.clone(),
                        generation,
                        state: WebPanelState::Failed,
                        current_url: None,
                        error_kind: Some(WebPanelErrorKind::HostError),
                        error: Some(format!("Failed to create address-bar EDIT control: {e}")),
                    });
                });
                return;
            }
        };
        let go_button_hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(btn_cls.as_ptr()),
            PCWSTR(go_w.as_ptr()),
            WS_CHILD | WS_TABSTOP,
            0,
            0,
            52,
            24,
            Some(hwnd),
            Some(HMENU(CTRL_ID_GO_BTN as *mut _)),
            Some(hinst),
            None,
        ) {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) => {
                let _ = DestroyWindow(hwnd);
                with_sta(|st| {
                    st.emit(HostEvent::PanelStateChanged {
                        panel_id: panel_id.clone(),
                        generation,
                        state: WebPanelState::Failed,
                        current_url: None,
                        error_kind: Some(WebPanelErrorKind::HostError),
                        error: Some(
                            "Failed to create address-bar Go button: null HWND".to_string(),
                        ),
                    });
                });
                return;
            }
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                with_sta(|st| {
                    st.emit(HostEvent::PanelStateChanged {
                        panel_id: panel_id.clone(),
                        generation,
                        state: WebPanelState::Failed,
                        current_url: None,
                        error_kind: Some(WebPanelErrorKind::HostError),
                        error: Some(format!("Failed to create address-bar Go button: {e}")),
                    });
                });
                return;
            }
        };

        if !SetWindowSubclass(
            edit_hwnd,
            Some(edit_subclass_proc),
            EDIT_SUBCLASS_ID,
            hwnd.0 as usize,
        )
        .as_bool()
        {
            let _ = DestroyWindow(hwnd);
            with_sta(|st| {
                st.emit(HostEvent::PanelStateChanged {
                    panel_id: panel_id.clone(),
                    generation,
                    state: WebPanelState::Failed,
                    current_url: None,
                    error_kind: Some(WebPanelErrorKind::HostError),
                    error: Some("Failed to install address-bar EDIT keyboard subclass".to_string()),
                });
            });
            return;
        }

        let dpi = GetDpiForWindow(hwnd).max(96);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        (hwnd, edit_hwnd, go_button_hwnd, dpi)
    };

    let (hwnd, edit_hwnd, go_button_hwnd, dpi) = created;
    let mut entry = PanelHostEntry {
        generation,
        hwnd,
        edit_hwnd,
        go_button_hwnd,
        font: HFONT::default(),
        dpi,
        env_generation: 0,
        initial_url: normalized_url.clone(),
        address_bar: AddressBarEditState::new(&normalized_url, show_address_bar),
        last_webview_bounds: Rect::default(),
        navigation_tracker: NavigationTracker::Idle,
        controller: None,
        webview: None,
        tokens: EventTokens::default(),
        controller_creating: false,
        closing: false,
    };
    entry.update_font_for_dpi(dpi);
    entry.set_edit_text_programmatic(&normalized_url);
    let _ = entry.compute_and_apply_win32_layout();

    let acquired = with_sta(|st| {
        st.hwnd_to_panel.insert(hwnd.0 as isize, panel_id.clone());
        st.panels.insert(panel_id.clone(), entry);
        st.emit(HostEvent::PanelWindowCreated {
            panel_id: panel_id.clone(),
            generation,
            hwnd: hwnd.0 as isize,
            edit_hwnd: edit_hwnd.0 as isize,
            go_button_hwnd: go_button_hwnd.0 as isize,
        });
        st.emit(HostEvent::PanelStateChanged {
            panel_id: panel_id.clone(),
            generation,
            state: WebPanelState::Starting,
            current_url: None,
            error_kind: None,
            error: None,
        });

        st.acquire_environment_for_panel(&panel_id)
    });

    if let Some((acq, dead_env)) = acquired {
        if let Some(env) = dead_env {
            env.release_outside_sta();
        }
        match acq {
            EnvAcquisition::ReuseLive => start_controller_creation(&panel_id),
            EnvAcquisition::StartNew => start_shared_environment_creation(),
            EnvAcquisition::WaitForPending => {}
        }
    }
}

fn fail_environment_creation(kind: WebPanelErrorKind, msg: String, reset_live_env: bool) {
    tracing::error!(error = %msg, "environment creation failed");
    with_sta(|st| {
        st.env_creating = false;
        if reset_live_env {
            st.env_lifecycle.has_live_env = false;
        }
        let pending = std::mem::take(&mut st.pending_panels_for_env);
        for panel_id in pending {
            if let Some(p) = st.panels.get(&panel_id) {
                st.emit(HostEvent::PanelStateChanged {
                    panel_id: panel_id.clone(),
                    generation: p.generation,
                    state: WebPanelState::Failed,
                    current_url: None,
                    error_kind: Some(kind),
                    error: Some(msg.clone()),
                });
            }
        }
    });
}

fn start_shared_environment_creation() {
    let Some(udf) = with_sta(|st| st.udf.clone()) else {
        return;
    };
    let _ = std::fs::create_dir_all(&udf);
    let udf_wide = to_wide(&udf.to_string_lossy());

    let opts = CoreWebView2EnvironmentOptions::default();
    let opts_iface: ICoreWebView2EnvironmentOptions = opts.into();
    // Explicitly restrict channel search to Evergreen STABLE only per plan §2 & §3.
    // Fail fast if the Stable-only restriction cannot be applied rather than silently
    // falling back to Insider channels.
    let opts7 = match opts_iface.cast::<ICoreWebView2EnvironmentOptions7>() {
        Ok(o) => o,
        Err(e) => {
            fail_environment_creation(
                WebPanelErrorKind::HostError,
                format!("ICoreWebView2EnvironmentOptions7 unavailable; cannot enforce Evergreen Stable channel: {e}"),
                false,
            );
            return;
        }
    };
    // SAFETY: Setting `ReleaseChannels = COREWEBVIEW2_RELEASE_CHANNELS_STABLE` on STA thread.
    if let Err(e) = unsafe { opts7.SetReleaseChannels(COREWEBVIEW2_RELEASE_CHANNELS_STABLE) } {
        fail_environment_creation(
            WebPanelErrorKind::HostError,
            format!("Failed to enforce Evergreen Stable WebView2 channel: {e}"),
            false,
        );
        return;
    }

    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        |result: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            on_environment_created(result, env);
            Ok(())
        },
    ));

    // SAFETY: Async call on the main STA thread; never blocks waiting for callback.
    let hr = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            PCWSTR(udf_wide.as_ptr()),
            &opts_iface,
            &handler,
        )
    };
    if let Err(e) = hr {
        on_environment_created(Err(e), None);
    }
}

fn on_environment_created(
    result: windows::core::Result<()>,
    env: Option<ICoreWebView2Environment>,
) {
    let failed_err = match (result, env) {
        (Ok(()), Some(env)) => {
            let env_gen = with_sta(|st| {
                st.env_creating = false;
                if st.shutting_down {
                    return None;
                }
                Some(st.env_lifecycle.on_environment_created())
            })
            .flatten();

            let Some(env_gen) = env_gen else {
                drop(env);
                return;
            };

            // `ICoreWebView2Environment5::add_BrowserProcessExited` is REQUIRED for crash
            // recovery and bounded shutdown wait; fail environment init safely if it cannot
            // be registered (run OUTSIDE `STA_STATE`).
            let env5 = match env.cast::<ICoreWebView2Environment5>() {
                Ok(e) => e,
                Err(e) => {
                    drop(env);
                    fail_environment_creation(
                        WebPanelErrorKind::HostError,
                        format!("ICoreWebView2Environment5 unavailable; cannot subscribe to BrowserProcessExited: {e}"),
                        true,
                    );
                    return;
                }
            };
            let handler =
                BrowserProcessExitedEventHandler::create(Box::new(move |_sender, _args| {
                    on_browser_process_exited(env_gen);
                    Ok(())
                }));
            let mut token = 0i64;
            // SAFETY: Registering BrowserProcessExited on STA thread outside RefCell borrow.
            if let Err(e) = unsafe { env5.add_BrowserProcessExited(&handler, &mut token) } {
                drop(env5);
                drop(env);
                fail_environment_creation(
                    WebPanelErrorKind::HostError,
                    format!("Failed to register BrowserProcessExited handler: {e}"),
                    true,
                );
                return;
            }
            let browser_exited_token = Some(token);

            let commit = with_sta(|st| {
                if st.shutting_down {
                    return Err(DetachedEnvironment {
                        env: env.clone(),
                        token: browser_exited_token,
                    });
                }
                st.browser_exited_token = browser_exited_token;
                st.env = Some(env);
                Ok(std::mem::take(&mut st.pending_panels_for_env))
            });

            match commit {
                Some(Ok(pending)) => {
                    for pid in pending {
                        start_controller_creation(&pid);
                    }
                }
                Some(Err(detached)) => {
                    detached.release_outside_sta();
                }
                None => {}
            }
            return;
        }
        (Err(e), _) => e,
        (Ok(()), None) => windows::core::Error::from(windows::Win32::Foundation::E_FAIL),
    };

    let hr = failed_err.code().0;
    let (kind, msg) = if is_missing_runtime_hresult(hr) {
        (
            WebPanelErrorKind::MissingRuntime,
            "Evergreen Microsoft Edge WebView2 Runtime is not installed (0x80070002). Install it from https://developer.microsoft.com/microsoft-edge/webview2/.".to_string(),
        )
    } else {
        (
            WebPanelErrorKind::HostError,
            format!("WebView2 environment creation failed: {failed_err}"),
        )
    };
    tracing::error!(hresult = format_args!("{hr:#010x}"), error = %msg, "environment creation failed");
    fail_environment_creation(kind, msg, false);
}

fn clear_controller_creating(panel_id: &str, generation: u64) {
    with_sta(|st| {
        if let Some(p) = st.panels.get_mut(panel_id) {
            if p.generation == generation {
                p.controller_creating = false;
            }
        }
    });
}

fn start_controller_creation(panel_id: &str) {
    let setup = with_sta(|st| {
        let env = st.env.clone()?;
        let env_gen = st.env_lifecycle.env_generation;
        let p = st.panels.get_mut(panel_id)?;
        if p.closing || p.controller.is_some() || p.controller_creating {
            return None;
        }
        p.controller_creating = true;
        Some((env, env_gen, p.hwnd, p.generation))
    })
    .flatten();

    let Some((env, env_gen, hwnd, generation)) = setup else {
        return;
    };

    let env10: ICoreWebView2Environment10 = match env.cast() {
        Ok(e) => e,
        Err(e) => {
            clear_controller_creating(panel_id, generation);
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::HostError,
                format!("ICoreWebView2Environment10 unavailable: {e}"),
            );
            return;
        }
    };

    // Create controller options with opaque dark loading background (A = 255).
    // SAFETY: Creating controller options on STA thread.
    let ctrl_opts = match unsafe { env10.CreateCoreWebView2ControllerOptions() } {
        Ok(o) => o,
        Err(e) => {
            clear_controller_creating(panel_id, generation);
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::HostError,
                format!("CreateCoreWebView2ControllerOptions failed: {e}"),
            );
            return;
        }
    };
    let opts3: ICoreWebView2ControllerOptions3 = match ctrl_opts.cast() {
        Ok(o) => o,
        Err(e) => {
            clear_controller_creating(panel_id, generation);
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::HostError,
                format!("ICoreWebView2ControllerOptions3 unavailable: {e}"),
            );
            return;
        }
    };
    // SAFETY: Setting opaque dark background color (`A = 255`) on STA thread.
    if let Err(e) = unsafe { opts3.SetDefaultBackgroundColor(DEFAULT_BG_COLOR) } {
        clear_controller_creating(panel_id, generation);
        emit_panel_error(
            panel_id,
            generation,
            WebPanelErrorKind::HostError,
            format!("SetDefaultBackgroundColor failed: {e}"),
        );
        return;
    }

    let pid_owned = panel_id.to_string();
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result: windows::core::Result<()>, controller: Option<ICoreWebView2Controller>| {
            on_controller_created(&pid_owned, generation, env_gen, result, controller);
            Ok(())
        },
    ));

    // SAFETY: Async controller creation on main STA thread.
    if let Err(e) =
        unsafe { env10.CreateCoreWebView2ControllerWithOptions(hwnd, &ctrl_opts, &handler) }
    {
        clear_controller_creating(panel_id, generation);
        emit_panel_error(
            panel_id,
            generation,
            WebPanelErrorKind::HostError,
            format!("CreateCoreWebView2ControllerWithOptions failed: {e}"),
        );
    }
}

fn on_controller_created(
    panel_id: &str,
    generation: u64,
    env_gen: u64,
    result: windows::core::Result<()>,
    controller: Option<ICoreWebView2Controller>,
) {
    let controller = match (result, controller) {
        (Ok(()), Some(c)) => c,
        (Err(e), _) => {
            clear_controller_creating(panel_id, generation);
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::HostError,
                format!("WebView2 controller creation failed: {e}"),
            );
            return;
        }
        (Ok(()), None) => {
            clear_controller_creating(panel_id, generation);
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::HostError,
                "WebView2 controller creation returned null".to_string(),
            );
            return;
        }
    };

    // Early read-only check before calling CoreWebView2() or registering handlers.
    // Do NOT increment `active_controllers` here — commit it ONLY at the single point where
    // `p.controller = Some(...)` is stored below so close/reopen-while-starting never leaks.
    let still_valid =
        with_sta(|st| st.can_commit_controller(panel_id, generation, env_gen)).unwrap_or(false);

    if !still_valid {
        clear_controller_creating(panel_id, generation);
        // SAFETY: Late/duplicate controller callback — close immediately outside STA borrow.
        unsafe {
            let _ = controller.Close();
        }
        return;
    }

    // Configure automatic DPI detection as the sole path (no manual `SetRasterizationScale`).
    // Require `ICoreWebView2Controller3` + raw-pixel bounds + monitor scale detection to succeed.
    let dpi_config_result: Result<(), String> = controller
        .cast::<ICoreWebView2Controller3>()
        .map_err(|e| format!("ICoreWebView2Controller3 cast failed: {e}"))
        .and_then(|ctrl3| {
            // SAFETY: Setting raw-pixel bounds mode + automatic monitor scale detection on STA thread.
            unsafe {
                ctrl3
                    .SetBoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS)
                    .map_err(|e| format!("SetBoundsMode(USE_RAW_PIXELS) failed: {e}"))?;
                ctrl3
                    .SetShouldDetectMonitorScaleChanges(true)
                    .map_err(|e| format!("SetShouldDetectMonitorScaleChanges(true) failed: {e}"))?;
            }
            Ok(())
        });
    if let Err(err) = dpi_config_result {
        clear_controller_creating(panel_id, generation);
        // SAFETY: Closing controller outside `STA_STATE` after required DPI configuration failed.
        unsafe {
            let _ = controller.Close();
        }
        emit_panel_error(
            panel_id,
            generation,
            WebPanelErrorKind::HostError,
            format!("Failed to configure WebView2 DPI settings: {err}"),
        );
        return;
    }

    let webview = match unsafe { controller.CoreWebView2() } {
        Ok(wv) => wv,
        Err(e) => {
            clear_controller_creating(panel_id, generation);
            unsafe {
                let _ = controller.Close();
            }
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::HostError,
                format!("CoreWebView2() failed: {e}"),
            );
            return;
        }
    };

    let mut tokens = EventTokens::default();

    // 1. `AcceleratorKeyPressed`: Ctrl+L focuses & selects the address field ONLY when visible.
    {
        let pid_clone = panel_id.to_string();
        let handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_ctrl, args| {
            let Some(args) = args else {
                return Ok(());
            };
            unsafe {
                let mut kind = Default::default();
                let mut vk = 0u32;
                if args.KeyEventKind(&mut kind).is_ok()
                    && args.VirtualKey(&mut vk).is_ok()
                    && (kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                        || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN)
                    && vk == VK_L.0 as u32
                {
                    let ctrl_down = GetKeyState(VK_CONTROL.0 as i32) < 0;
                    let alt_down = GetKeyState(VK_MENU.0 as i32) < 0;
                    let shift_down = GetKeyState(VK_SHIFT.0 as i32) < 0;
                    if ctrl_down && !alt_down && !shift_down {
                        let edit_hwnd = with_sta(|st| {
                            st.panels
                                .get(&pid_clone)
                                .filter(|p| p.generation == generation && p.address_bar.visible)
                                .map(|p| p.edit_hwnd)
                        })
                        .flatten();
                        if let Some(eh) = edit_hwnd {
                            let _ = args.SetHandled(true);
                            let _ = SetFocus(Some(eh));
                            let _ = SendMessageW(eh, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                        }
                    }
                }
            }
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { controller.add_AcceleratorKeyPressed(&handler, &mut tok) } {
            Ok(()) => tokens.accel_key = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register AcceleratorKeyPressed handler: {e}"),
                );
                return;
            }
        }
    }

    // 2. `NavigationStarting`: capture `NavigationId`, transition to Navigating, clear transient error.
    {
        let pid_clone = panel_id.to_string();
        let handler = NavigationStartingEventHandler::create(Box::new(move |_wv, args| {
            let mut nav_id_raw = 0u64;
            let nav_id = args.as_ref().and_then(|a| {
                unsafe { a.NavigationId(&mut nav_id_raw) }
                    .ok()
                    .map(|()| nav_id_raw)
            });
            if nav_id.is_none() {
                tracing::warn!(
                    panel_id = %pid_clone,
                    "NavigationStarting failed to read NavigationId; failing navigation instead of entering Navigating"
                );
            }
            with_sta(|st| {
                if let Some(p) = st.panels.get_mut(&pid_clone) {
                    if p.generation == generation && !p.closing {
                        if record_navigation_starting(&mut p.navigation_tracker, nav_id) {
                            st.emit(HostEvent::PanelStateChanged {
                                panel_id: pid_clone.clone(),
                                generation,
                                state: WebPanelState::Navigating,
                                current_url: None,
                                error_kind: None,
                                error: None,
                            });
                        } else {
                            st.emit(HostEvent::PanelStateChanged {
                                panel_id: pid_clone.clone(),
                                generation,
                                state: WebPanelState::Failed,
                                current_url: None,
                                error_kind: Some(WebPanelErrorKind::HostError),
                                error: Some(
                                    "NavigationStarting failed to read NavigationId".to_string(),
                                ),
                            });
                        }
                    }
                }
            });
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { webview.add_NavigationStarting(&handler, &mut tok) } {
            Ok(()) => tokens.nav_starting = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register NavigationStarting handler: {e}"),
                );
                return;
            }
        }
    }

    // 3. `SourceChanged`: update `current_url` + EDIT (when not actively editing).
    {
        let pid_clone = panel_id.to_string();
        let handler = SourceChangedEventHandler::create(Box::new(move |wv, _args| {
            if let Some(wv) = wv {
                sync_url_from_webview(&pid_clone, generation, &wv);
            }
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { webview.add_SourceChanged(&handler, &mut tok) } {
            Ok(()) => tokens.source_changed = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register SourceChanged handler: {e}"),
                );
                return;
            }
        }
    }

    // 4. `HistoryChanged`: re-read `Source` on same-URL / history-driven transitions.
    {
        let pid_clone = panel_id.to_string();
        let handler = HistoryChangedEventHandler::create(Box::new(move |wv, _args| {
            if let Some(wv) = wv {
                sync_url_from_webview(&pid_clone, generation, &wv);
            }
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { webview.add_HistoryChanged(&handler, &mut tok) } {
            Ok(()) => tokens.history_changed = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register HistoryChanged handler: {e}"),
                );
                return;
            }
        }
    }

    // 5. `NavigationCompleted`: ignore superseded `NavigationId`s, then finalize Ready vs Failed.
    {
        let pid_clone = panel_id.to_string();
        let handler = NavigationCompletedEventHandler::create(Box::new(move |wv, args| {
            let source = wv.as_ref().and_then(read_webview_source);
            let mut nav_id_raw = 0u64;
            let nav_id = args.as_ref().and_then(|a| {
                unsafe { a.NavigationId(&mut nav_id_raw) }
                    .ok()
                    .map(|()| nav_id_raw)
            });
            let action = with_sta(|st| {
                let Some(p) = st.panels.get_mut(&pid_clone) else {
                    return NavigationCompletionAction::Ignore;
                };
                if p.generation != generation || p.closing {
                    return NavigationCompletionAction::Ignore;
                }
                let action = navigation_completion_action(p.navigation_tracker, nav_id);
                if action == NavigationCompletionAction::FailUnidentified {
                    tracing::warn!(
                        panel_id = %pid_clone,
                        "NavigationCompleted failed to read NavigationId while navigating; reporting Failed"
                    );
                    p.navigation_tracker = NavigationTracker::Unidentified;
                    st.emit(HostEvent::PanelStateChanged {
                        panel_id: pid_clone.clone(),
                        generation,
                        state: WebPanelState::Failed,
                        current_url: source.clone(),
                        error_kind: Some(WebPanelErrorKind::HostError),
                        error: Some("NavigationCompleted failed to read NavigationId".to_string()),
                    });
                }
                action
            })
            .unwrap_or(NavigationCompletionAction::Ignore);
            if action != NavigationCompletionAction::Apply {
                return Ok(());
            }
            let Some(args) = args else {
                return Ok(());
            };
            let mut is_success = windows::core::BOOL(0);
            let mut web_err = Default::default();
            unsafe {
                let _ = args.IsSuccess(&mut is_success);
                let _ = args.WebErrorStatus(&mut web_err);
            }
            if let Some(ref src) = source {
                update_panel_url_state(&pid_clone, generation, src);
            }
            with_sta(|st| {
                if let Some(p) = st.panels.get_mut(&pid_clone) {
                    if p.generation != generation || p.closing {
                        return;
                    }
                    if navigation_completion_action(p.navigation_tracker, nav_id)
                        != NavigationCompletionAction::Apply
                    {
                        return;
                    }
                    record_navigation_completed(&mut p.navigation_tracker, nav_id);
                    if is_success.as_bool()
                        || web_err == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                    {
                        st.emit(HostEvent::PanelStateChanged {
                            panel_id: pid_clone.clone(),
                            generation,
                            state: WebPanelState::Ready,
                            current_url: source.clone(),
                            error_kind: None,
                            error: None,
                        });
                    } else {
                        st.emit(HostEvent::PanelStateChanged {
                            panel_id: pid_clone.clone(),
                            generation,
                            state: WebPanelState::Failed,
                            current_url: source.clone(),
                            error_kind: Some(WebPanelErrorKind::LoadError),
                            error: Some(format!(
                                "Page failed to load (WebErrorStatus={})",
                                web_err.0
                            )),
                        });
                    }
                }
            });
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { webview.add_NavigationCompleted(&handler, &mut tok) } {
            Ok(()) => tokens.nav_completed = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register NavigationCompleted handler: {e}"),
                );
                return;
            }
        }
    }

    // 6. `NewWindowRequested`: always `SetHandled(true)` and navigate valid http/https in-place.
    {
        let pid_clone = panel_id.to_string();
        let handler = NewWindowRequestedEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let uri = unsafe {
                let _ = args.SetHandled(true);
                let mut raw = PWSTR::null();
                if args.Uri(&mut raw).is_ok() && !raw.is_null() {
                    take_pwstr(raw)
                } else {
                    String::new()
                }
            };
            match normalize_web_panel_url(&uri) {
                Ok(valid_url) => {
                    if let Some(wv) = wv {
                        let w = to_wide(&valid_url);
                        unsafe {
                            let _ = wv.Navigate(PCWSTR(w.as_ptr()));
                        }
                    }
                }
                Err(e) => {
                    emit_panel_error(
                        &pid_clone,
                        generation,
                        WebPanelErrorKind::InvalidAddress,
                        format!("Blocked popup with unsupported address: {e}"),
                    );
                }
            }
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { webview.add_NewWindowRequested(&handler, &mut tok) } {
            Ok(()) => tokens.new_window = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register NewWindowRequested handler: {e}"),
                );
                return;
            }
        }
    }

    // 7. `ProcessFailed`: symmetric browser-exit recovery + per-panel renderer recovery.
    {
        let pid_clone = panel_id.to_string();
        let handler = ProcessFailedEventHandler::create(Box::new(move |_wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let mut kind = Default::default();
            if unsafe { args.ProcessFailedKind(&mut kind) }.is_err() {
                return Ok(());
            }
            if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                on_process_failed_browser_exited(env_gen);
            } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                emit_panel_error(
                    &pid_clone,
                    generation,
                    WebPanelErrorKind::RendererCrashed,
                    "Web panel renderer process exited unexpectedly. Reload to recover."
                        .to_string(),
                );
            } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE {
                emit_panel_error(
                    &pid_clone,
                    generation,
                    WebPanelErrorKind::RendererUnresponsive,
                    "Web panel page became unresponsive. Reload to recover.".to_string(),
                );
            } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED {
                tracing::warn!(panel_id = %pid_clone, "subframe render process exited; WebView2 auto-recovers");
            } else {
                tracing::info!(panel_id = %pid_clone, kind = kind.0, "non-fatal WebView2 auxiliary process exited");
            }
            Ok(())
        }));
        let mut tok = 0i64;
        match unsafe { webview.add_ProcessFailed(&handler, &mut tok) } {
            Ok(()) => tokens.process_failed = Some(tok),
            Err(e) => {
                clear_controller_creating(panel_id, generation);
                DetachedController {
                    controller: Some(controller),
                    webview: Some(webview),
                    tokens,
                }
                .close_outside_sta();
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::HostError,
                    format!("Failed to register ProcessFailed handler: {e}"),
                );
                return;
            }
        }
    }

    // Single commit point: validate shutdown/env/panel state BEFORE incrementing
    // `active_controllers` so close/reopen-while-starting never leaks `active_controllers`.
    enum ControllerCommit {
        Committed {
            hwnd: HWND,
            ctrl_bounds: Option<(ICoreWebView2Controller, RECT)>,
            nav_url: String,
        },
        Discard(DetachedController),
    }

    let commit = with_sta(|st| {
        if let Some(p) = st.panels.get_mut(panel_id) {
            if p.generation == generation {
                p.controller_creating = false;
            }
        }
        if !st.can_commit_controller(panel_id, generation, env_gen)
            || !st.env_lifecycle.on_controller_created(env_gen)
        {
            return ControllerCommit::Discard(DetachedController {
                controller: Some(controller.clone()),
                webview: Some(webview.clone()),
                tokens,
            });
        }
        let p = st
            .panels
            .get_mut(panel_id)
            .expect("panel checked present above");
        p.env_generation = env_gen;
        p.controller = Some(controller.clone());
        p.webview = Some(webview.clone());
        p.tokens = tokens;
        let ctrl_bounds = p.compute_and_apply_win32_layout();
        ControllerCommit::Committed {
            hwnd: p.hwnd,
            ctrl_bounds,
            nav_url: p.initial_url.clone(),
        }
    });

    match commit {
        Some(ControllerCommit::Committed {
            hwnd,
            ctrl_bounds,
            nav_url,
        }) => {
            // Respect current Win32 window visibility/minimized state rather than forcing
            // `SetIsVisible(true)` when the window was minimized during async creation.
            // SAFETY: All Win32/out-of-process COM calls run outside `STA_STATE` borrow.
            let should_be_visible =
                unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
            unsafe {
                let _ = controller.SetIsVisible(should_be_visible);
            }
            apply_bounds_outside_sta(ctrl_bounds);
            let w = to_wide(&nav_url);
            if let Err(e) = unsafe { webview.Navigate(PCWSTR(w.as_ptr())) } {
                emit_panel_error(
                    panel_id,
                    generation,
                    WebPanelErrorKind::InvalidAddress,
                    format!("Navigate failed: {e}"),
                );
            }
        }
        Some(ControllerCommit::Discard(detached)) => {
            detached.close_outside_sta();
        }
        None => {
            // STA state torn down; close controller outside borrow.
            unsafe {
                let _ = controller.Close();
            }
        }
    }
}

fn read_webview_source(wv: &ICoreWebView2) -> Option<String> {
    let mut raw = PWSTR::null();
    // SAFETY: `take_pwstr` converts and frees with `CoTaskMemFree`.
    if unsafe { wv.Source(&mut raw) }.is_ok() && !raw.is_null() {
        let s = take_pwstr(raw);
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

fn update_panel_url_state(panel_id: &str, generation: u64, url: &str) {
    with_sta(|st| {
        if let Some(p) = st.panels.get_mut(panel_id) {
            if p.generation == generation && !p.closing {
                let should_update_edit = p.address_bar.on_background_url_change(url);
                if should_update_edit {
                    p.set_edit_text_programmatic(url);
                }
            }
        }
    });
}

fn sync_url_from_webview(panel_id: &str, generation: u64, wv: &ICoreWebView2) {
    let Some(url) = read_webview_source(wv) else {
        return;
    };
    with_sta(|st| {
        if let Some(p) = st.panels.get_mut(panel_id) {
            if p.generation == generation && !p.closing {
                let changed = p.address_bar.current_url != url;
                let should_update_edit = p.address_bar.on_background_url_change(&url);
                if should_update_edit {
                    p.set_edit_text_programmatic(&url);
                }
                if changed {
                    st.emit(HostEvent::PanelUrlChanged {
                        panel_id: panel_id.to_string(),
                        generation,
                        current_url: url,
                    });
                }
            }
        }
    });
}

fn emit_panel_error(panel_id: &str, generation: u64, kind: WebPanelErrorKind, message: String) {
    with_sta(|st| {
        st.emit(HostEvent::PanelStateChanged {
            panel_id: panel_id.to_string(),
            generation,
            state: WebPanelState::Failed,
            current_url: None,
            error_kind: Some(kind),
            error: Some(message),
        });
    });
}

fn navigate_panel_on_sta(panel_id: &str, generation: u64, raw_url: &str) {
    let normalized = match normalize_web_panel_url(raw_url) {
        Ok(u) => u,
        Err(e) => {
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::InvalidAddress,
                e.to_string(),
            );
            return;
        }
    };
    let wv = with_sta(|st| {
        let p = st.panels.get_mut(panel_id)?;
        if p.generation != generation || p.closing {
            return None;
        }
        p.initial_url = normalized.clone();
        if !p.address_bar.editing {
            p.set_edit_text_programmatic(&normalized);
        }
        p.webview.clone()
    })
    .flatten();

    if let Some(wv) = wv {
        let w = to_wide(&normalized);
        if let Err(e) = unsafe { wv.Navigate(PCWSTR(w.as_ptr())) } {
            emit_panel_error(
                panel_id,
                generation,
                WebPanelErrorKind::InvalidAddress,
                format!("Navigate failed: {e}"),
            );
        }
    }
}

fn reload_panel_on_sta(panel_id: &str, generation: u64) {
    enum ReloadPlan {
        Ignore,
        ReloadLive(ICoreWebView2),
        Acquire(EnvAcquisition, Option<DetachedEnvironment>),
    }

    let plan = with_sta(|st| {
        let Some(p) = st.panels.get(panel_id) else {
            return ReloadPlan::Ignore;
        };
        if p.generation != generation || p.closing || p.controller_creating {
            return ReloadPlan::Ignore;
        }
        if let Some(ref wv) = p.webview {
            return ReloadPlan::ReloadLive(wv.clone());
        }
        let (acq, dead_env) = st.acquire_environment_for_panel(panel_id);
        ReloadPlan::Acquire(acq, dead_env)
    })
    .unwrap_or(ReloadPlan::Ignore);

    match plan {
        ReloadPlan::Ignore => {}
        ReloadPlan::ReloadLive(wv) => {
            if unsafe { wv.Reload() }.is_err() {
                // Fall back to controller/environment recreation if Reload() fails after renderer crash.
                let fallback = with_sta(|st| {
                    let detached_ctrl = st.panels.get_mut(panel_id).map(|p| {
                        let eg = p.env_generation;
                        let had_ctrl = p.controller.is_some();
                        let detached = p.take_controller_for_close();
                        (eg, had_ctrl, detached)
                    });
                    let detached = detached_ctrl.map(|(eg, had_ctrl, d)| {
                        if had_ctrl {
                            st.env_lifecycle.on_controller_closed(eg);
                        }
                        d
                    });
                    let (acq, dead_env) = st.acquire_environment_for_panel(panel_id);
                    (detached, acq, dead_env)
                });
                if let Some((detached, acq, dead_env)) = fallback {
                    if let Some(d) = detached {
                        d.close_outside_sta();
                    }
                    if let Some(env) = dead_env {
                        env.release_outside_sta();
                    }
                    match acq {
                        EnvAcquisition::ReuseLive => start_controller_creation(panel_id),
                        EnvAcquisition::StartNew => start_shared_environment_creation(),
                        EnvAcquisition::WaitForPending => {}
                    }
                }
            }
        }
        ReloadPlan::Acquire(acq, dead_env) => {
            if let Some(env) = dead_env {
                env.release_outside_sta();
            }
            match acq {
                EnvAcquisition::ReuseLive => start_controller_creation(panel_id),
                EnvAcquisition::StartNew => start_shared_environment_creation(),
                EnvAcquisition::WaitForPending => {}
            }
        }
    }
}

fn on_process_failed_browser_exited(env_gen: u64) {
    let extracted = with_sta(|st| {
        if !st.env_lifecycle.on_process_failed_browser_exited(env_gen) {
            return None;
        }
        let panel_ids: Vec<String> = st
            .panels
            .iter()
            .filter(|(_, p)| p.env_generation == env_gen && !p.closing)
            .map(|(k, _)| k.clone())
            .collect();
        let mut detached_ctrls = Vec::new();
        for pid in panel_ids {
            if let Some(p) = st.panels.get_mut(&pid) {
                let gen = p.generation;
                if p.controller.is_some() {
                    detached_ctrls.push(p.take_controller_for_close());
                    st.env_lifecycle.on_controller_closed(env_gen);
                }
                st.emit(HostEvent::PanelStateChanged {
                    panel_id: pid,
                    generation: gen,
                    state: WebPanelState::Failed,
                    current_url: None,
                    error_kind: Some(WebPanelErrorKind::BrowserProcessExited),
                    error: Some(
                        "WebView2 browser process exited unexpectedly. Reload to recover."
                            .to_string(),
                    ),
                });
            }
        }
        let dead_env = st.take_dead_environment_if_ready();
        let should_start_env =
            st.env.is_none() && !st.env_creating && !st.pending_panels_for_env.is_empty();
        if should_start_env {
            st.env_creating = true;
        }
        Some((detached_ctrls, dead_env, should_start_env))
    })
    .flatten();

    if let Some((detached_ctrls, dead_env, should_start_env)) = extracted {
        for d in detached_ctrls {
            d.close_outside_sta();
        }
        if let Some(env) = dead_env {
            env.release_outside_sta();
        }
        if should_start_env {
            start_shared_environment_creation();
        }
    }
}

fn on_browser_process_exited(env_gen: u64) {
    let extracted = with_sta(|st| {
        if !st.env_lifecycle.on_browser_process_exited(env_gen) {
            return None;
        }
        if st.shutting_down {
            return Some((Vec::new(), None, false, true));
        }
        // Symmetric recovery: if `BrowserProcessExited` arrived BEFORE `ProcessFailed`,
        // discard dead controllers now so we never deadlock regardless of event order.
        let panel_ids: Vec<String> = st
            .panels
            .iter()
            .filter(|(_, p)| p.env_generation == env_gen && !p.closing)
            .map(|(k, _)| k.clone())
            .collect();
        let mut detached_ctrls = Vec::new();
        for pid in panel_ids {
            if let Some(p) = st.panels.get_mut(&pid) {
                let gen = p.generation;
                if p.controller.is_some() {
                    detached_ctrls.push(p.take_controller_for_close());
                    st.env_lifecycle.on_controller_closed(env_gen);
                }
                st.emit(HostEvent::PanelStateChanged {
                    panel_id: pid,
                    generation: gen,
                    state: WebPanelState::Failed,
                    current_url: None,
                    error_kind: Some(WebPanelErrorKind::BrowserProcessExited),
                    error: Some(
                        "WebView2 browser process exited unexpectedly. Reload to recover."
                            .to_string(),
                    ),
                });
            }
        }
        let dead_env = st.take_dead_environment_if_ready();
        let should_start_env =
            st.env.is_none() && !st.env_creating && !st.pending_panels_for_env.is_empty();
        if should_start_env {
            st.env_creating = true;
        }
        Some((detached_ctrls, dead_env, should_start_env, false))
    })
    .flatten();

    if let Some((detached_ctrls, dead_env, should_start_env, finish_shutdown)) = extracted {
        for d in detached_ctrls {
            d.close_outside_sta();
        }
        if let Some(env) = dead_env {
            env.release_outside_sta();
        }
        if finish_shutdown {
            finish_shutdown_and_quit();
        } else if should_start_env {
            start_shared_environment_creation();
        }
    }
}

fn close_single_panel_by_hwnd(hwnd: HWND, emit_closed: bool) {
    let removed = with_sta(|st| {
        let panel_id = st.hwnd_to_panel.remove(&(hwnd.0 as isize))?;
        let mut entry = st.panels.remove(&panel_id)?;
        entry.closing = true;
        let eg = entry.env_generation;
        let had_ctrl = entry.controller.is_some();
        let detached_ctrl = entry.take_controller_for_close();
        if had_ctrl {
            st.env_lifecycle.on_controller_closed(eg);
        }
        let gen = entry.generation;
        if emit_closed {
            st.emit(HostEvent::PanelClosed {
                panel_id,
                generation: gen,
            });
        }
        let dead_env = st.take_dead_environment_if_ready();
        let should_start_env =
            st.env.is_none() && !st.env_creating && !st.pending_panels_for_env.is_empty();
        if should_start_env {
            st.env_creating = true;
        }
        Some((entry, detached_ctrl, dead_env, should_start_env))
    })
    .flatten();

    if let Some((entry, detached_ctrl, dead_env, should_start_env)) = removed {
        detached_ctrl.close_outside_sta();
        let h = entry.hwnd;
        drop(entry);
        // SAFETY: Destroying only this panel's HWND after its controller is closed.
        unsafe {
            let _ = DestroyWindow(h);
        }
        if let Some(env) = dead_env {
            env.release_outside_sta();
        }
        if should_start_env {
            start_shared_environment_creation();
        }
    }
}

fn begin_ordered_shutdown() {
    let extracted = with_sta(|st| {
        if st.shutting_down {
            return None;
        }
        st.shutting_down = true;
        if st.test_hang_on_shutdown {
            return None;
        }
        let mut entries = Vec::new();
        let mut detached_ctrls = Vec::new();
        let mut hwnds = Vec::new();
        let panel_ids: Vec<String> = st.panels.keys().cloned().collect();
        for pid in panel_ids {
            if let Some(mut entry) = st.panels.remove(&pid) {
                st.hwnd_to_panel.remove(&(entry.hwnd.0 as isize));
                entry.closing = true;
                let eg = entry.env_generation;
                let had_ctrl = entry.controller.is_some();
                detached_ctrls.push(entry.take_controller_for_close());
                if had_ctrl {
                    st.env_lifecycle.on_controller_closed(eg);
                }
                hwnds.push(entry.hwnd);
                entries.push(entry);
            }
        }
        let should_wait = st.env_lifecycle.should_wait_for_browser_exit_on_shutdown();
        st.shutdown_waited = should_wait;
        Some((entries, detached_ctrls, hwnds, should_wait, st.msg_hwnd))
    })
    .flatten();

    let Some((entries, detached_ctrls, hwnds_to_destroy, should_wait, msg_hwnd)) = extracted else {
        // Either shutdown is already in progress, or `--test-hang-on-shutdown` is active so the
        // parent hits its 3 s IPC timeout and terminates us via Job Object close.
        return;
    };

    for d in detached_ctrls {
        d.close_outside_sta();
    }
    drop(entries);

    for h in hwnds_to_destroy {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }

    if should_wait {
        // Keep `ICoreWebView2Environment` alive while pumping STA messages for
        // `BrowserProcessExited` up to `WEB_PANEL_CHILD_BROWSER_EXIT_WAIT_MS` (2.4 s).
        // If `SetTimer` fails (returns 0), finish shutdown immediately rather than hanging.
        let timer_id = unsafe {
            SetTimer(
                Some(msg_hwnd),
                TIMER_ID_SHUTDOWN_WAIT,
                WEB_PANEL_CHILD_BROWSER_EXIT_WAIT_MS as u32,
                None,
            )
        };
        if timer_id == 0 {
            tracing::warn!(
                "SetTimer(TIMER_ID_SHUTDOWN_WAIT) failed; finishing shutdown immediately"
            );
            finish_shutdown_and_quit();
        }
    } else {
        finish_shutdown_and_quit();
    }
}

fn query_panel_diagnostics_on_sta(panel_id: &str, generation: u64) {
    struct DiagSnapshot {
        hwnd: HWND,
        edit_hwnd: HWND,
        dpi: u32,
        address_bar_visible: bool,
        webview_bounds: Rect,
        env_generation: u64,
        browser_exited: bool,
        controller: Option<ICoreWebView2Controller>,
        webview: Option<ICoreWebView2>,
    }

    let snap = with_sta(|st| {
        let p = st.panels.get(panel_id)?;
        if p.generation != generation {
            return None;
        }
        Some(DiagSnapshot {
            hwnd: p.hwnd,
            edit_hwnd: p.edit_hwnd,
            dpi: p.dpi,
            address_bar_visible: p.address_bar.visible,
            webview_bounds: p.last_webview_bounds,
            env_generation: st.env_lifecycle.env_generation,
            browser_exited: st.env_lifecycle.browser_exited,
            controller: p.controller.clone(),
            webview: p.webview.clone(),
        })
    })
    .flatten();

    let Some(snap) = snap else {
        return;
    };

    // Execute all out-of-process COM and Win32 queries OUTSIDE `STA_STATE` borrow.
    let mut bounds_mode_raw_pixels = false;
    let mut should_detect_monitor_scale_changes = false;
    let mut default_bg_rgba = [0u8; 4];
    let mut browser_pid = 0u32;
    if let Some(ref ctrl) = snap.controller {
        if let Ok(ctrl2) = ctrl.cast::<ICoreWebView2Controller2>() {
            let mut color = COREWEBVIEW2_COLOR::default();
            // SAFETY: Out-of-process COM query on STA thread outside `STA_STATE` borrow.
            if unsafe { ctrl2.DefaultBackgroundColor(&mut color) }.is_ok() {
                default_bg_rgba = [color.R, color.G, color.B, color.A];
            }
        }
        if let Ok(ctrl3) = ctrl.cast::<ICoreWebView2Controller3>() {
            let mut bm = Default::default();
            let mut detect = windows::core::BOOL(0);
            unsafe {
                if ctrl3.BoundsMode(&mut bm).is_ok() {
                    bounds_mode_raw_pixels = bm == COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS;
                }
                if ctrl3.ShouldDetectMonitorScaleChanges(&mut detect).is_ok() {
                    should_detect_monitor_scale_changes = detect.as_bool();
                }
            }
        }
    }
    if let Some(ref wv) = snap.webview {
        unsafe {
            let _ = wv.BrowserProcessId(&mut browser_pid);
        }
    }
    let mut cr = RECT::default();
    let client_rect = if unsafe { GetClientRect(snap.hwnd, &mut cr) }.is_ok() {
        Rect {
            x: cr.left,
            y: cr.top,
            w: cr.right - cr.left,
            h: cr.bottom - cr.top,
        }
    } else {
        Rect::default()
    };
    let layout = compute_panel_client_layout(
        client_rect.w,
        client_rect.h,
        snap.dpi,
        snap.address_bar_visible,
    );
    let address_bar_text = read_window_text(snap.edit_hwnd);
    let address_bar_focused = unsafe { GetFocus() == snap.edit_hwnd };

    with_sta(|st| {
        st.emit(HostEvent::PanelDiagnostics {
            panel_id: panel_id.to_string(),
            generation,
            bounds_mode_raw_pixels,
            should_detect_monitor_scale_changes,
            default_bg_rgba,
            address_bar_visible: snap.address_bar_visible,
            address_bar_height: layout.bar_height,
            address_bar_text,
            address_bar_focused,
            webview_bounds: snap.webview_bounds,
            client_rect,
            dpi: snap.dpi,
            env_generation: snap.env_generation,
            browser_exited: snap.browser_exited,
            browser_pid,
        });
    });
}

fn submit_address_bar(hwnd: HWND) {
    let info = with_sta(|st| {
        let panel_id = st.hwnd_to_panel.get(&(hwnd.0 as isize))?.clone();
        let p = st.panels.get_mut(&panel_id)?;
        let raw = read_window_text(p.edit_hwnd);
        p.address_bar.display_text = raw;
        let gen = p.generation;
        let res = p.address_bar.on_submit();
        let ctrl = p.controller.clone();
        let wv = p.webview.clone();
        Some((panel_id, gen, res, ctrl, wv))
    })
    .flatten();

    let Some((panel_id, gen, res, ctrl, wv)) = info else {
        return;
    };

    match res {
        Ok(valid_url) => {
            with_sta(|st| {
                if let Some(p) = st.panels.get_mut(&panel_id) {
                    p.set_edit_text_programmatic(&valid_url);
                }
            });
            if let Some(wv) = wv {
                let w = to_wide(&valid_url);
                if let Err(e) = unsafe { wv.Navigate(PCWSTR(w.as_ptr())) } {
                    emit_panel_error(
                        &panel_id,
                        gen,
                        WebPanelErrorKind::InvalidAddress,
                        format!("Navigate failed: {e}"),
                    );
                }
            }
            if let Some(ctrl) = ctrl {
                unsafe {
                    let _ = ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                }
            }
        }
        Err(e) => {
            emit_panel_error(
                &panel_id,
                gen,
                WebPanelErrorKind::InvalidAddress,
                e.to_string(),
            );
        }
    }
}

fn cancel_address_bar(hwnd: HWND) {
    let ctrl = with_sta(|st| {
        let panel_id = st.hwnd_to_panel.get(&(hwnd.0 as isize))?.clone();
        let p = st.panels.get_mut(&panel_id)?;
        let restored = p.address_bar.on_escape();
        p.set_edit_text_programmatic(&restored);
        p.controller.clone()
    })
    .flatten();

    if let Some(ctrl) = ctrl {
        unsafe {
            let _ = ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

/* ==================== Win32 WndProcs & EDIT subclass ==================== */

unsafe extern "system" fn ipc_msg_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_IPC_CMD => {
            drain_ipc_commands();
            LRESULT(0)
        }
        WM_APP_IPC_EOF => {
            begin_ordered_shutdown();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ID_SHUTDOWN_WAIT => {
            finish_shutdown_and_quit();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id_subclass: usize,
    ref_data: usize,
) -> LRESULT {
    match msg {
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 {
                let parent = HWND(ref_data as *mut _);
                let _ = PostMessageW(Some(parent), WM_APP_EDIT_SUBMIT, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 {
                let parent = HWND(ref_data as *mut _);
                let _ = PostMessageW(Some(parent), WM_APP_EDIT_CANCEL, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
        }
        WM_CHAR => {
            let ch = wparam.0 as u32;
            // Suppress Win32 beep on Enter / Escape in single-line EDIT control.
            if ch == 0x0D || ch == 0x0A || ch == 0x1B {
                return LRESULT(0);
            }
        }
        WM_NCDESTROY => {
            let _ = RemoveWindowSubclass(hwnd, Some(edit_subclass_proc), id_subclass);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn panel_host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SIZE => {
            let size_type = wparam.0 as u32;
            let cw = (lparam.0 & 0xFFFF) as i16 as i32;
            let ch = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let action = with_sta(|st| {
                let panel_id = st.hwnd_to_panel.get(&(hwnd.0 as isize))?.clone();
                let p = st.panels.get_mut(&panel_id)?;
                if size_type == SIZE_MINIMIZED {
                    return Some((p.controller.clone().map(|c| (c, false)), None));
                }
                if cw > 0 && ch > 0 {
                    let vis = p.controller.clone().map(|c| (c, true));
                    let bounds = p.compute_and_apply_win32_layout();
                    return Some((vis, bounds));
                }
                None
            })
            .flatten();
            if let Some((vis, bounds)) = action {
                if let Some((ctrl, is_vis)) = vis {
                    let _ = ctrl.SetIsVisible(is_vis);
                }
                apply_bounds_outside_sta(bounds);
            }
            return LRESULT(0);
        }
        WM_SHOWWINDOW => {
            let visible = wparam.0 != 0;
            let ctrl = with_sta(|st| {
                let panel_id = st.hwnd_to_panel.get(&(hwnd.0 as isize))?;
                st.panels.get(panel_id)?.controller.clone()
            })
            .flatten();
            if let Some(ctrl) = ctrl {
                let _ = ctrl.SetIsVisible(visible);
            }
        }
        WM_MOVE | WM_MOVING => {
            let ctrl = with_sta(|st| {
                let panel_id = st.hwnd_to_panel.get(&(hwnd.0 as isize))?;
                st.panels.get(panel_id)?.controller.clone()
            })
            .flatten();
            if let Some(ctrl) = ctrl {
                let _ = ctrl.NotifyParentWindowPositionChanged();
            }
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let r = *suggested;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let ctrl_bounds = with_sta(|st| {
                let panel_id = st.hwnd_to_panel.get(&(hwnd.0 as isize))?.clone();
                let p = st.panels.get_mut(&panel_id)?;
                p.update_font_for_dpi(new_dpi);
                p.compute_and_apply_win32_layout()
            })
            .flatten();
            apply_bounds_outside_sta(ctrl_bounds);
            return LRESULT(0);
        }
        WM_COMMAND => {
            let ctrl_id = wparam.0 & 0xFFFF;
            let notify = ((wparam.0 >> 16) & 0xFFFF) as u32;
            if ctrl_id == CTRL_ID_GO_BTN && notify == BN_CLICKED {
                submit_address_bar(hwnd);
                return LRESULT(0);
            }
            if ctrl_id == CTRL_ID_EDIT {
                match notify {
                    EN_SETFOCUS => {
                        with_sta(|st| {
                            if let Some(pid) = st.hwnd_to_panel.get(&(hwnd.0 as isize)).cloned() {
                                if let Some(p) = st.panels.get_mut(&pid) {
                                    p.address_bar.editing = true;
                                }
                            }
                        });
                    }
                    EN_CHANGE => {
                        if SUPPRESS_EDIT_CHANGE.with(|c| c.get()) {
                            return LRESULT(0);
                        }
                        with_sta(|st| {
                            if let Some(pid) = st.hwnd_to_panel.get(&(hwnd.0 as isize)).cloned() {
                                if let Some(p) = st.panels.get_mut(&pid) {
                                    let txt = read_window_text(p.edit_hwnd);
                                    p.address_bar.on_user_text_changed(&txt);
                                }
                            }
                        });
                    }
                    EN_KILLFOCUS => {
                        with_sta(|st| {
                            if let Some(pid) = st.hwnd_to_panel.get(&(hwnd.0 as isize)).cloned() {
                                if let Some(p) = st.panels.get_mut(&pid) {
                                    p.address_bar.editing = false;
                                }
                            }
                        });
                    }
                    _ => {}
                }
            }
        }
        WM_APP_EDIT_SUBMIT => {
            submit_address_bar(hwnd);
            return LRESULT(0);
        }
        WM_APP_EDIT_CANCEL => {
            cancel_address_bar(hwnd);
            return LRESULT(0);
        }
        WM_CLOSE => {
            // Per-panel close: destroy ONLY this panel's controller & HWND; keep host & other panels alive.
            close_single_panel_by_hwnd(hwnd, true);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

impl HostStaState {
    /// Pure policy gate shared by `can_commit_controller` and unit tests.
    fn can_commit_controller_policy(
        shutting_down: bool,
        env_lifecycle: &EnvironmentLifecycleState,
        env_gen: u64,
        panel_matches: bool,
        has_existing_controller: bool,
    ) -> bool {
        !shutting_down
            && env_lifecycle.env_generation == env_gen
            && !env_lifecycle.browser_exited
            && !env_lifecycle.browser_failure_seen
            && panel_matches
            && !has_existing_controller
    }

    /// Single validation gate shared by early check and commit point in `on_controller_created`
    /// so `active_controllers` is never incremented for a closed/reopened panel, dying env,
    /// or duplicate in-flight controller callback.
    fn can_commit_controller(&self, panel_id: &str, generation: u64, env_gen: u64) -> bool {
        let (panel_matches, has_existing_controller) = self
            .panels
            .get(panel_id)
            .map(|p| {
                (
                    p.generation == generation && !p.closing,
                    p.controller.is_some(),
                )
            })
            .unwrap_or((false, false));
        Self::can_commit_controller_policy(
            self.shutting_down,
            &self.env_lifecycle,
            env_gen,
            panel_matches,
            has_existing_controller,
        )
    }

    #[cfg(test)]
    fn try_commit_controller_for_test(
        &mut self,
        panel_id: &str,
        generation: u64,
        env_gen: u64,
    ) -> bool {
        if !self.can_commit_controller(panel_id, generation, env_gen) {
            return false;
        }
        self.env_lifecycle.on_controller_created(env_gen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_sta_state() -> HostStaState {
        let (evt_tx, _evt_rx) = mpsc::channel();
        HostStaState {
            udf: PathBuf::from(r"C:\Temp\zoneflow-test-udf"),
            test_hang_on_shutdown: false,
            msg_hwnd: HWND::default(),
            cmd_queue: Arc::new(Mutex::new(VecDeque::new())),
            evt_tx,
            env: None,
            env_creating: false,
            browser_exited_token: None,
            env_lifecycle: EnvironmentLifecycleState::default(),
            pending_panels_for_env: Vec::new(),
            panels: BTreeMap::new(),
            hwnd_to_panel: BTreeMap::new(),
            shutting_down: false,
            shutdown_waited: false,
            bg_brush: HBRUSH::default(),
        }
    }

    fn make_test_panel_entry(generation: u64, env_gen: u64) -> PanelHostEntry {
        PanelHostEntry {
            generation,
            hwnd: HWND::default(),
            edit_hwnd: HWND::default(),
            go_button_hwnd: HWND::default(),
            font: HFONT::default(),
            dpi: 96,
            env_generation: env_gen,
            initial_url: "https://example.com/".to_string(),
            address_bar: AddressBarEditState::new("https://example.com/", false),
            last_webview_bounds: Rect::default(),
            navigation_tracker: NavigationTracker::Idle,
            controller: None,
            webview: None,
            tokens: EventTokens::default(),
            controller_creating: false,
            closing: false,
        }
    }

    #[test]
    fn close_reopen_while_starting_does_not_leak_active_controllers_and_post_crash_reload_recovers()
    {
        let mut st = make_test_sta_state();
        let env_gen = st.env_lifecycle.on_environment_created();
        assert_eq!(env_gen, 1);

        // Panel "p1" starts at generation 1, then is immediately reopened at generation 2
        // BEFORE generation 1's async controller callback returns.
        st.panels
            .insert("p1".into(), make_test_panel_entry(2, env_gen));

        // Late callback for stale generation 1 must be rejected WITHOUT incrementing active_controllers.
        assert!(!st.try_commit_controller_for_test("p1", 1, env_gen));
        assert_eq!(st.env_lifecycle.active_controllers, 0);

        // Also verify a panel marked `closing = true` is rejected without incrementing.
        st.panels.insert("p_closing".into(), {
            let mut e = make_test_panel_entry(1, env_gen);
            e.closing = true;
            e
        });
        assert!(!st.try_commit_controller_for_test("p_closing", 1, env_gen));
        assert_eq!(st.env_lifecycle.active_controllers, 0);

        // Generation 2's controller commits cleanly -> active_controllers == 1.
        assert!(st.try_commit_controller_for_test("p1", 2, env_gen));
        assert_eq!(st.env_lifecycle.active_controllers, 1);

        // Simulate browser crash: ProcessFailed + controller closed + BrowserProcessExited.
        assert!(st.env_lifecycle.on_process_failed_browser_exited(env_gen));
        st.env_lifecycle.on_controller_closed(env_gen);
        assert_eq!(st.env_lifecycle.active_controllers, 0);
        assert!(st.env_lifecycle.on_browser_process_exited(env_gen));
        assert!(
            st.env_lifecycle.can_release_dead_environment(),
            "dead environment must be releasable (no leaked active_controllers)"
        );

        // Reload on p1 releases the dead environment and starts a fresh environment.
        let (acq, _dead_env) = st.acquire_environment_for_panel("p1");
        assert_eq!(acq, EnvAcquisition::StartNew);
        assert!(st.env_creating);
        assert_eq!(st.pending_panels_for_env, vec!["p1".to_string()]);
        assert!(!st.env_lifecycle.has_live_env);
    }

    #[test]
    fn create_panel_between_process_failed_and_browser_exited_queues_without_leaking_env_or_token()
    {
        let mut st = make_test_sta_state();
        let env_gen = st.env_lifecycle.on_environment_created();
        st.browser_exited_token = Some(777);
        st.panels
            .insert("p1".into(), make_test_panel_entry(1, env_gen));
        assert!(st.try_commit_controller_for_test("p1", 1, env_gen));

        // 1. ProcessFailed(BROWSER_PROCESS_EXITED) arrives FIRST; controller closes,
        //    but BrowserProcessExited has NOT fired yet so environment cannot be dropped yet.
        assert!(st.env_lifecycle.on_process_failed_browser_exited(env_gen));
        st.env_lifecycle.on_controller_closed(env_gen);
        assert!(!st.env_lifecycle.can_release_dead_environment());
        assert!(st.env_lifecycle.browser_failure_seen);
        assert!(!st.env_lifecycle.browser_exited);

        // 2. A new CreatePanel("p2") arrives while the old environment is still held (`has_env = true`)
        //    waiting for BrowserProcessExited. The shared acquisition policy must NOT reuse the dying
        //    environment and must NOT start a second environment while the old one is unreleased;
        //    it must queue "p2" cleanly and leave `browser_exited_token` intact.
        st.panels.insert("p2".into(), make_test_panel_entry(1, 0));
        assert!(!st.can_commit_controller("p2", 1, env_gen));
        assert!(st.take_dead_environment_if_ready().is_none());
        let acq_mid_crash = HostStaState::acquire_environment_for_panel_policy(
            true, // old `st.env` is still Some(...) until BrowserProcessExited releases it
            &mut st.env_creating,
            &st.env_lifecycle,
            &mut st.pending_panels_for_env,
            "p2",
        );
        assert_eq!(acq_mid_crash, EnvAcquisition::WaitForPending);
        assert!(!st.env_creating);
        assert_eq!(st.pending_panels_for_env, vec!["p2".to_string()]);
        assert_eq!(st.browser_exited_token, Some(777));

        // 3. BrowserProcessExited finally arrives -> dead environment is now releasable,
        //    token is cleared cleanly, and p2 is ready to open on the recreated environment.
        assert!(st.env_lifecycle.on_browser_process_exited(env_gen));
        assert!(st.env_lifecycle.can_release_dead_environment());
        let _ = st.take_dead_environment_if_ready();
        assert_eq!(st.browser_exited_token, None);
        assert!(!st.env_lifecycle.has_live_env);

        let (acq, _) = st.acquire_environment_for_panel("p2");
        assert_eq!(acq, EnvAcquisition::StartNew);
        assert!(st.env_creating);
        assert_eq!(st.pending_panels_for_env, vec!["p2".to_string()]);
    }

    #[test]
    fn duplicate_controller_commit_is_rejected_without_leaking_active_controllers() {
        let mut st = make_test_sta_state();
        let env_gen = st.env_lifecycle.on_environment_created();
        st.panels
            .insert("p1".into(), make_test_panel_entry(1, env_gen));

        // First controller commits cleanly.
        assert!(HostStaState::can_commit_controller_policy(
            st.shutting_down,
            &st.env_lifecycle,
            env_gen,
            true,
            false,
        ));
        assert!(st.env_lifecycle.on_controller_created(env_gen));
        assert_eq!(st.env_lifecycle.active_controllers, 1);

        // A second in-flight callback for the same panel once `p.controller.is_some()`
        // must be rejected so active_controllers is not leaked and COM is not overwritten.
        assert!(!HostStaState::can_commit_controller_policy(
            st.shutting_down,
            &st.env_lifecycle,
            env_gen,
            true,
            true,
        ));
        assert_eq!(st.env_lifecycle.active_controllers, 1);
    }

    #[test]
    fn overlapping_navigation_id_ignores_superseded_completions() {
        let mut tracker = NavigationTracker::Idle;

        // Nav 1 starts.
        assert!(record_navigation_starting(&mut tracker, Some(101)));
        assert_eq!(
            navigation_completion_action(tracker, Some(101)),
            NavigationCompletionAction::Apply
        );

        // Nav 2 starts before Nav 1 completes (overlapping navigation).
        assert!(record_navigation_starting(&mut tracker, Some(102)));
        assert_eq!(
            navigation_completion_action(tracker, Some(101)),
            NavigationCompletionAction::Ignore,
            "superseded NavigationId 101 must be ignored"
        );
        assert_eq!(
            navigation_completion_action(tracker, Some(102)),
            NavigationCompletionAction::Apply,
            "latest NavigationId 102 must apply"
        );

        // Nav 2 settles; a still-late completion for 101 remains ignored.
        record_navigation_completed(&mut tracker, Some(102));
        assert_eq!(tracker, NavigationTracker::Settled(102));
        assert_eq!(
            navigation_completion_action(tracker, Some(101)),
            NavigationCompletionAction::Ignore
        );
    }

    #[test]
    fn navigation_id_read_failures_are_fail_closed_without_stalling() {
        let mut tracker = NavigationTracker::Idle;

        // When idle, a completion with unreadable NavigationId is ignored fail-closed.
        assert_eq!(
            navigation_completion_action(tracker, None),
            NavigationCompletionAction::Ignore
        );

        // When an in-progress navigation completes with an unreadable NavigationId, report Failed
        // instead of leaving the panel stuck in Navigating.
        assert!(record_navigation_starting(&mut tracker, Some(201)));
        assert_eq!(tracker, NavigationTracker::InProgress(201));
        assert_eq!(
            navigation_completion_action(tracker, None),
            NavigationCompletionAction::FailUnidentified
        );

        // Failed NavigationId read on NavigationStarting returns false (caller emits Failed
        // instead of Navigating) and invalidates prior IDs.
        assert!(!record_navigation_starting(&mut tracker, None));
        assert_eq!(tracker, NavigationTracker::Unidentified);
        assert_eq!(
            navigation_completion_action(tracker, Some(201)),
            NavigationCompletionAction::Ignore,
            "prior NavigationId 201 must not apply after an unidentified newer navigation started"
        );
        assert_eq!(
            navigation_completion_action(tracker, None),
            NavigationCompletionAction::Ignore
        );

        // A subsequent identified navigation recovers cleanly.
        assert!(record_navigation_starting(&mut tracker, Some(202)));
        assert_eq!(
            navigation_completion_action(tracker, Some(201)),
            NavigationCompletionAction::Ignore
        );
        assert_eq!(
            navigation_completion_action(tracker, Some(202)),
            NavigationCompletionAction::Apply
        );
    }

    #[test]
    fn late_unreadable_or_stale_completion_after_settled_navigation_is_ignored() {
        let mut tracker = NavigationTracker::Idle;

        // Nav 301 starts, then Nav 302 supersedes it and settles successfully.
        assert!(record_navigation_starting(&mut tracker, Some(301)));
        assert!(record_navigation_starting(&mut tracker, Some(302)));
        assert_eq!(
            navigation_completion_action(tracker, Some(302)),
            NavigationCompletionAction::Apply
        );
        record_navigation_completed(&mut tracker, Some(302));
        assert_eq!(tracker, NavigationTracker::Settled(302));

        // Late unreadable completion after success must be ignored (never overwrite Ready with Failed).
        assert_eq!(
            navigation_completion_action(tracker, None),
            NavigationCompletionAction::Ignore
        );
        // Late stale or duplicate completions remain ignored.
        assert_eq!(
            navigation_completion_action(tracker, Some(301)),
            NavigationCompletionAction::Ignore
        );
        assert_eq!(
            navigation_completion_action(tracker, Some(302)),
            NavigationCompletionAction::Ignore
        );

        // A new navigation transitions back to InProgress and settles normally.
        assert!(record_navigation_starting(&mut tracker, Some(303)));
        assert_eq!(tracker, NavigationTracker::InProgress(303));
        assert_eq!(
            navigation_completion_action(tracker, Some(303)),
            NavigationCompletionAction::Apply
        );
    }
}
