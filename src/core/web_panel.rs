//! Pure Web Panel contracts, URL policy, versioned IPC framing, and lifecycle state machines (Layer 1).
//!
//! Zero Win32, zero `unsafe`, zero WebView2 dependencies. Compiles cleanly under
//! `--no-default-features` and serves as the shared contract between the parent
//! process and the `--web-panel-host` child mode.

use crate::core::engine_core::Rect;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Fixed Win32 window class registered by `--web-panel-host` for every Web panel host HWND.
pub const WEB_PANEL_HOST_CLASS: &str = "ZoneFlowWebPanelHost";

/// Current version of the newline-delimited JSON IPC protocol between parent and child.
pub const WEB_PANEL_IPC_VERSION: u32 = 1;

/// Strict upper bound (bytes, including trailing `\n`) for a single IPC JSON frame.
pub const WEB_PANEL_IPC_MAX_FRAME_BYTES: usize = 64 * 1024;

/// Parent-side bounded graceful shutdown timeout for `--web-panel-host` (ms).
pub const WEB_PANEL_SHUTDOWN_TIMEOUT_MS: u64 = 3_000;

/// Child-side bounded wait for `BrowserProcessExited` after closing controllers (ms).
pub const WEB_PANEL_CHILD_BROWSER_EXIT_WAIT_MS: u64 = 2_400;

/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)` (`0x80070002`), returned by
/// `CreateCoreWebView2EnvironmentWithOptions` when the Evergreen WebView2 Runtime
/// is not installed for the requested release channel.
pub const HRESULT_ERROR_FILE_NOT_FOUND: i32 = 0x8007_0002u32 as i32;

/// Returns `true` when `hr` indicates the Evergreen WebView2 Runtime is missing.
pub const fn is_missing_runtime_hresult(hr: i32) -> bool {
    hr == HRESULT_ERROR_FILE_NOT_FOUND
}

/// Pure exclusion predicate for `--web-panel-host` windows.
///
/// Matches either by the fixed host window class (`ZoneFlowWebPanelHost`) or by
/// the active supervised child PID, so Web panel HWNDs are never claimed by
/// `auto_snap_window`, `last_zones`, `enumerate_live_dock_candidates`, or
/// `DesktopApp` / `AppAnchorConfig` `exe_path` matchers.
pub fn is_web_panel_host_window_pure(
    pid: u32,
    class_name: &str,
    web_panel_child_pid: Option<u32>,
) -> bool {
    if class_name.eq_ignore_ascii_case(WEB_PANEL_HOST_CLASS) {
        return true;
    }
    web_panel_child_pid.is_some_and(|cpid| cpid != 0 && pid == cpid)
}

/* =========================== URL validation ============================ */

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UrlValidationError {
    Empty,
    UnsupportedScheme(String),
    InvalidSyntax(String),
}

impl fmt::Display for UrlValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Address cannot be empty."),
            Self::UnsupportedScheme(s) => write!(
                f,
                "Unsupported URL scheme '{s}': only http:// and https:// addresses are allowed."
            ),
            Self::InvalidSyntax(msg) => write!(f, "Invalid address: {msg}"),
        }
    }
}

impl std::error::Error for UrlValidationError {}

/// Validate and normalize a Web panel startup or address-bar URL.
///
/// Policy:
/// - Accepts **only** `http://` and `https://` URLs.
/// - Normalizes bare domains (e.g. `example.com`, `example.com/path`, `localhost:8080/test`)
///   by prefixing `https://`.
/// - Rejects empty input, whitespace/control characters, missing hosts, and unsupported
///   schemes (`file://`, `javascript:`, `edge://`, `about:`, `data:`, `mailto:`, etc.).
pub fn normalize_web_panel_url(raw: &str) -> Result<String, UrlValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UrlValidationError::Empty);
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(UrlValidationError::InvalidSyntax(
            "URL must not contain spaces or control characters.".to_string(),
        ));
    }

    let normalized = if let Some(idx) = trimmed.find("://") {
        let scheme = &trimmed[..idx];
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(UrlValidationError::UnsupportedScheme(
                scheme.to_ascii_lowercase(),
            ));
        }
        format!("{}{}", scheme.to_ascii_lowercase(), &trimmed[idx..])
    } else {
        // Detect scheme-without-slashes forms such as `javascript:alert(1)`,
        // `data:text/html,...`, `about:blank`, `mailto:x@y`, `file:foo`, `edge:settings`.
        // Distinguish from `host:port` (e.g. `localhost:8080/path` or `example.com:443`)
        // where the first segment after `:` is a numeric port.
        if let Some(colon) = trimmed.find(':') {
            let before = &trimmed[..colon];
            let after = &trimmed[colon + 1..];
            let before_is_scheme_syntax = !before.is_empty()
                && before.as_bytes()[0].is_ascii_alphabetic()
                && before
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
            let port_part = after.split(['/', '?', '#']).next().unwrap_or("");
            let is_numeric_port = !port_part.is_empty()
                && port_part.bytes().all(|b| b.is_ascii_digit())
                && port_part.parse::<u16>().is_ok();
            let before_has_dot = before.contains('.');
            if before_is_scheme_syntax && !before_has_dot && !is_numeric_port {
                return Err(UrlValidationError::UnsupportedScheme(
                    before.to_ascii_lowercase(),
                ));
            }
        }
        format!("https://{trimmed}")
    };

    // Validate authority/host portion after `http://` or `https://`.
    let rest = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))
        .unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with('.') || authority.starts_with(':') {
        return Err(UrlValidationError::InvalidSyntax(
            "URL must include a valid host name.".to_string(),
        ));
    }
    // Strip optional userinfo if present, then check host[:port].
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port_opt) = if let Some(stripped) = host_port.strip_prefix('[') {
        let Some(end) = stripped.find(']') else {
            return Err(UrlValidationError::InvalidSyntax(
                "Unterminated IPv6 address literal.".to_string(),
            ));
        };
        let host = &stripped[..end];
        let tail = &stripped[end + 1..];
        let port_opt = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err(UrlValidationError::InvalidSyntax(
                "Unexpected characters after IPv6 host.".to_string(),
            ));
        };
        (host, port_opt)
    } else if let Some((h, p)) = host_port.split_once(':') {
        (h, Some(p))
    } else {
        (host_port, None)
    };

    if host.is_empty() || host.contains("..") {
        return Err(UrlValidationError::InvalidSyntax(
            "URL must include a valid host name.".to_string(),
        ));
    }
    if let Some(port) = port_opt {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return Err(UrlValidationError::InvalidSyntax(format!(
                "Invalid port '{port}'."
            )));
        }
    }

    Ok(normalized)
}

/* =========================== Runtime states ============================ */

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebPanelState {
    Stopped,
    Starting,
    Ready,
    Navigating,
    Failed,
    Closing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebPanelErrorKind {
    MissingRuntime,
    InvalidAddress,
    LoadError,
    RendererCrashed,
    RendererUnresponsive,
    BrowserProcessExited,
    HostError,
}

/* =========================== IPC protocol ============================== */

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcEnvelope<T> {
    pub version: u32,
    pub payload: T,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HostCommand {
    CreatePanel {
        panel_id: String,
        generation: u64,
        title: String,
        url: String,
        show_address_bar: bool,
        initial_rect: Option<Rect>,
    },
    Navigate {
        panel_id: String,
        generation: u64,
        url: String,
    },
    Reload {
        panel_id: String,
        generation: u64,
    },
    SetTitle {
        panel_id: String,
        generation: u64,
        title: String,
    },
    SetAddressBarVisible {
        panel_id: String,
        generation: u64,
        visible: bool,
    },
    ClosePanel {
        panel_id: String,
        generation: u64,
    },
    QueryDiagnostics {
        panel_id: String,
        generation: u64,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HostEvent {
    HostReady {
        pid: u32,
        runtime_version: Option<String>,
        comctl_v6: bool,
    },
    PanelWindowCreated {
        panel_id: String,
        generation: u64,
        hwnd: isize,
        edit_hwnd: isize,
        go_button_hwnd: isize,
    },
    PanelStateChanged {
        panel_id: String,
        generation: u64,
        state: WebPanelState,
        current_url: Option<String>,
        error_kind: Option<WebPanelErrorKind>,
        error: Option<String>,
    },
    PanelUrlChanged {
        panel_id: String,
        generation: u64,
        current_url: String,
    },
    PanelClosed {
        panel_id: String,
        generation: u64,
    },
    PanelDiagnostics {
        panel_id: String,
        generation: u64,
        bounds_mode_raw_pixels: bool,
        should_detect_monitor_scale_changes: bool,
        default_bg_rgba: [u8; 4],
        address_bar_visible: bool,
        address_bar_height: i32,
        address_bar_text: String,
        address_bar_focused: bool,
        webview_bounds: Rect,
        client_rect: Rect,
        dpi: u32,
        env_generation: u64,
        browser_exited: bool,
        browser_pid: u32,
    },
    HostShutdownComplete {
        waited_for_browser_exit: bool,
        browser_exited: bool,
    },
    HostError {
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpcFrameError {
    FrameTooLarge { len: usize, max: usize },
    UnsupportedVersion { got: u32, expected: u32 },
    InvalidJson(String),
}

impl fmt::Display for IpcFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { len, max } => {
                write!(f, "IPC frame size {len} exceeds maximum {max} bytes")
            }
            Self::UnsupportedVersion { got, expected } => {
                write!(f, "IPC version mismatch: got {got}, expected {expected}")
            }
            Self::InvalidJson(e) => write!(f, "Invalid IPC JSON frame: {e}"),
        }
    }
}

impl std::error::Error for IpcFrameError {}

/// Serialize `payload` into a versioned, newline-delimited JSON frame bounded by
/// [`WEB_PANEL_IPC_MAX_FRAME_BYTES`].
pub fn encode_ipc_line<T: Serialize>(payload: &T) -> Result<Vec<u8>, IpcFrameError> {
    let env = IpcEnvelope {
        version: WEB_PANEL_IPC_VERSION,
        payload,
    };
    let mut bytes =
        serde_json::to_vec(&env).map_err(|e| IpcFrameError::InvalidJson(e.to_string()))?;
    bytes.push(b'\n');
    if bytes.len() > WEB_PANEL_IPC_MAX_FRAME_BYTES {
        return Err(IpcFrameError::FrameTooLarge {
            len: bytes.len(),
            max: WEB_PANEL_IPC_MAX_FRAME_BYTES,
        });
    }
    Ok(bytes)
}

/// Deserialize a single newline-delimited JSON frame, enforcing the strict 64 KiB cap
/// and protocol version match.
pub fn decode_ipc_line<T: DeserializeOwned>(line: &[u8]) -> Result<T, IpcFrameError> {
    if line.len() > WEB_PANEL_IPC_MAX_FRAME_BYTES {
        return Err(IpcFrameError::FrameTooLarge {
            len: line.len(),
            max: WEB_PANEL_IPC_MAX_FRAME_BYTES,
        });
    }
    let trimmed = std::str::from_utf8(line)
        .map_err(|e| IpcFrameError::InvalidJson(e.to_string()))?
        .trim_end_matches(['\r', '\n']);
    let env: IpcEnvelope<T> =
        serde_json::from_str(trimmed).map_err(|e| IpcFrameError::InvalidJson(e.to_string()))?;
    if env.version != WEB_PANEL_IPC_VERSION {
        return Err(IpcFrameError::UnsupportedVersion {
            got: env.version,
            expected: WEB_PANEL_IPC_VERSION,
        });
    }
    Ok(env.payload)
}

/* ==================== DPI-scaled native address bar ==================== */

/// Pure client-area layout for one `ZoneFlowWebPanelHost` window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelClientLayout {
    pub bar_height: i32,
    pub edit_rect: Rect,
    pub go_button_rect: Rect,
    pub webview_bounds: Rect,
}

/// Compute physical-pixel layout for the optional native address bar (`EDIT` + `Go` `BUTTON`)
/// and WebView2 controller bounds for a given client size and window DPI.
pub fn compute_panel_client_layout(
    client_w: i32,
    client_h: i32,
    dpi: u32,
    show_address_bar: bool,
) -> PanelClientLayout {
    let w = client_w.max(0);
    let h = client_h.max(0);
    if !show_address_bar {
        return PanelClientLayout {
            bar_height: 0,
            edit_rect: Rect::default(),
            go_button_rect: Rect::default(),
            webview_bounds: Rect { x: 0, y: 0, w, h },
        };
    }
    let eff_dpi = dpi.max(96) as i32;
    let scale = |px: i32| ((px * eff_dpi) + 48) / 96;
    let bar_height = scale(34).max(26).min(h);
    let pad = scale(4).max(2);
    let btn_w = scale(52).max(40).min((w - pad * 3).max(0));
    let ctrl_h = (bar_height - pad * 2).max(18);
    let edit_w = (w - btn_w - pad * 3).max(0);
    let edit_rect = Rect {
        x: pad,
        y: pad,
        w: edit_w,
        h: ctrl_h,
    };
    let go_button_rect = Rect {
        x: pad + edit_w + pad,
        y: pad,
        w: btn_w,
        h: ctrl_h,
    };
    let webview_bounds = Rect {
        x: 0,
        y: bar_height,
        w,
        h: (h - bar_height).max(0),
    };
    PanelClientLayout {
        bar_height,
        edit_rect,
        go_button_rect,
        webview_bounds,
    }
}

/// Pure active-typing protection model for the native `EDIT` address field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressBarEditState {
    pub visible: bool,
    pub editing: bool,
    pub current_url: String,
    pub display_text: String,
}

impl AddressBarEditState {
    pub fn new(initial_url: impl Into<String>, visible: bool) -> Self {
        let u = initial_url.into();
        Self {
            visible,
            editing: false,
            display_text: u.clone(),
            current_url: u,
        }
    }

    /// Background `SourceChanged` / `HistoryChanged` / `NavigationCompleted` update.
    ///
    /// Always updates `current_url`, but NEVER overwrites `display_text` while the user
    /// is actively editing. Returns `true` when the native `EDIT` text should be updated.
    pub fn on_background_url_change(&mut self, new_url: &str) -> bool {
        self.current_url = new_url.to_string();
        if self.editing {
            return false;
        }
        if self.display_text != new_url {
            self.display_text = new_url.to_string();
            return true;
        }
        false
    }

    /// User began typing or modified text in the `EDIT` control.
    pub fn on_user_text_changed(&mut self, text: &str) {
        self.editing = true;
        self.display_text = text.to_string();
    }

    /// User pressed Escape: cancel editing and restore `current_url`.
    pub fn on_escape(&mut self) -> String {
        self.editing = false;
        self.display_text = self.current_url.clone();
        self.display_text.clone()
    }

    /// User pressed Enter or clicked Go: validate & normalize `display_text`.
    pub fn on_submit(&mut self) -> Result<String, UrlValidationError> {
        let normalized = normalize_web_panel_url(&self.display_text)?;
        self.editing = false;
        self.display_text = normalized.clone();
        Ok(normalized)
    }
}

/* ============= Symmetric environment / browser-exit machine ============ */

/// Pure state machine for the child host's shared `CoreWebView2Environment`.
///
/// Tracks a monotonic `env_generation` and a latched `browser_exited: bool` so
/// `ProcessFailed(BROWSER_PROCESS_EXITED)` and `BrowserProcessExited` can arrive
/// in **either** order without hanging or double-tearing down a newly created
/// environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvironmentLifecycleState {
    pub env_generation: u64,
    pub has_live_env: bool,
    pub browser_exited: bool,
    pub browser_failure_seen: bool,
    pub active_controllers: usize,
}

impl EnvironmentLifecycleState {
    pub fn on_environment_created(&mut self) -> u64 {
        self.env_generation = self.env_generation.saturating_add(1);
        self.has_live_env = true;
        self.browser_exited = false;
        self.browser_failure_seen = false;
        self.active_controllers = 0;
        self.env_generation
    }

    pub fn on_controller_created(&mut self, env_gen: u64) -> bool {
        if !self.has_live_env || env_gen != self.env_generation || self.browser_exited {
            return false;
        }
        self.active_controllers = self.active_controllers.saturating_add(1);
        true
    }

    pub fn on_controller_closed(&mut self, env_gen: u64) {
        if self.has_live_env && env_gen == self.env_generation {
            self.active_controllers = self.active_controllers.saturating_sub(1);
        }
    }

    /// Record `ProcessFailed(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED)`.
    /// Returns `true` if this event matches the current live environment and callers
    /// should close/discard all dead controllers on this environment.
    pub fn on_process_failed_browser_exited(&mut self, env_gen: u64) -> bool {
        if !self.has_live_env || env_gen != self.env_generation {
            return false;
        }
        let first_notice = !self.browser_failure_seen;
        self.browser_failure_seen = true;
        first_notice
    }

    /// Record `ICoreWebView2Environment5::BrowserProcessExited`.
    /// Returns `true` if this event matches the current live environment.
    pub fn on_browser_process_exited(&mut self, env_gen: u64) -> bool {
        if !self.has_live_env || env_gen != self.env_generation {
            return false;
        }
        self.browser_exited = true;
        true
    }

    /// Whether the dead environment is ready to be released (handler removed + dropped)
    /// so a subsequent Reload/Reopen can create a fresh shared environment.
    pub fn can_release_dead_environment(&self) -> bool {
        self.has_live_env && self.browser_exited && self.active_controllers == 0
    }

    /// Mark the dead environment dropped.
    pub fn on_environment_dropped(&mut self) {
        self.has_live_env = false;
        self.active_controllers = 0;
    }

    /// On ordered shutdown, wait for `BrowserProcessExited` **only** when a live
    /// environment exists and `!browser_exited` (so zero-panel or post-crash exits
    /// complete immediately without waiting).
    pub fn should_wait_for_browser_exit_on_shutdown(&self) -> bool {
        self.has_live_env && !self.browser_exited
    }
}

/* ============= Parent-side runtime panel state & generation ============ */

/// Parent-side runtime record for one Web panel.
///
/// Strictly separates `configured_url` (persisted startup URL) from `current_url`
/// (live browsing URL) and rejects stale `(panel_id, generation)` callbacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPanelRuntimeRecord {
    pub panel_id: String,
    pub generation: u64,
    pub title: String,
    pub configured_url: String,
    pub current_url: Option<String>,
    pub show_address_bar: bool,
    pub state: WebPanelState,
    pub error_kind: Option<WebPanelErrorKind>,
    pub last_error: Option<String>,
    pub hwnd: Option<isize>,
}

/// Pure parent-side registry of active/known Web panel runtime records.
#[derive(Clone, Debug, Default)]
pub struct WebPanelRuntimeRegistry {
    next_generation: u64,
    panels: BTreeMap<String, WebPanelRuntimeRecord>,
}

impl WebPanelRuntimeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or reopen `panel_id` with a fresh monotonic generation.
    pub fn begin_open(
        &mut self,
        panel_id: impl Into<String>,
        title: impl Into<String>,
        configured_url: impl Into<String>,
        show_address_bar: bool,
    ) -> u64 {
        let panel_id = panel_id.into();
        self.next_generation = self.next_generation.saturating_add(1);
        let gen = self.next_generation;
        self.panels.insert(
            panel_id.clone(),
            WebPanelRuntimeRecord {
                panel_id,
                generation: gen,
                title: title.into(),
                configured_url: configured_url.into(),
                current_url: None,
                show_address_bar,
                state: WebPanelState::Starting,
                error_kind: None,
                last_error: None,
                hwnd: None,
            },
        );
        gen
    }

    pub fn get(&self, panel_id: &str) -> Option<&WebPanelRuntimeRecord> {
        self.panels.get(panel_id)
    }

    pub fn all_hwnds(&self) -> Vec<isize> {
        self.panels.values().filter_map(|p| p.hwnd).collect()
    }

    /// Apply a child IPC event, ignoring any event whose `(panel_id, generation)` is
    /// stale or unknown. Returns `true` if the event was accepted.
    pub fn apply_event(&mut self, event: &HostEvent) -> bool {
        match event {
            HostEvent::PanelWindowCreated {
                panel_id,
                generation,
                hwnd,
                ..
            } => {
                let Some(rec) = self.panels.get_mut(panel_id) else {
                    return false;
                };
                if rec.generation != *generation {
                    return false;
                }
                rec.hwnd = Some(*hwnd);
                true
            }
            HostEvent::PanelStateChanged {
                panel_id,
                generation,
                state,
                current_url,
                error_kind,
                error,
            } => {
                let Some(rec) = self.panels.get_mut(panel_id) else {
                    return false;
                };
                if rec.generation != *generation {
                    return false;
                }
                rec.state = *state;
                if let Some(u) = current_url {
                    // Never mutate `configured_url`!
                    rec.current_url = Some(u.clone());
                }
                rec.error_kind = *error_kind;
                rec.last_error = error.clone();
                if *state == WebPanelState::Stopped {
                    rec.hwnd = None;
                }
                true
            }
            HostEvent::PanelUrlChanged {
                panel_id,
                generation,
                current_url,
            } => {
                let Some(rec) = self.panels.get_mut(panel_id) else {
                    return false;
                };
                if rec.generation != *generation {
                    return false;
                }
                // Never mutate `configured_url`!
                rec.current_url = Some(current_url.clone());
                true
            }
            HostEvent::PanelClosed {
                panel_id,
                generation,
            } => {
                let Some(rec) = self.panels.get_mut(panel_id) else {
                    return false;
                };
                if rec.generation != *generation {
                    return false;
                }
                rec.hwnd = None;
                rec.state = WebPanelState::Stopped;
                true
            }
            _ => false,
        }
    }

    /// Clear all live HWNDs and mark active panels `Failed` after an unexpected child exit.
    pub fn mark_child_crashed(&mut self, reason: &str) {
        for rec in self.panels.values_mut() {
            if rec.state != WebPanelState::Stopped {
                rec.hwnd = None;
                rec.state = WebPanelState::Failed;
                rec.error_kind = Some(WebPanelErrorKind::BrowserProcessExited);
                rec.last_error = Some(reason.to_string());
            }
        }
    }

    /// Clear all live HWNDs on clean child shutdown.
    pub fn mark_all_stopped(&mut self) {
        for rec in self.panels.values_mut() {
            rec.hwnd = None;
            rec.state = WebPanelState::Stopped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_accepts_http_https_and_normalizes_bare_domains() {
        assert_eq!(
            normalize_web_panel_url("https://example.com/a?b=1#c").unwrap(),
            "https://example.com/a?b=1#c"
        );
        assert_eq!(
            normalize_web_panel_url("HTTP://127.0.0.1:8080/fixture").unwrap(),
            "http://127.0.0.1:8080/fixture"
        );
        assert_eq!(
            normalize_web_panel_url("example.com").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_web_panel_url("example.com/docs/page").unwrap(),
            "https://example.com/docs/page"
        );
        assert_eq!(
            normalize_web_panel_url("localhost:8080/test").unwrap(),
            "https://localhost:8080/test"
        );
    }

    #[test]
    fn url_validation_rejects_empty_and_unsupported_schemes() {
        assert_eq!(
            normalize_web_panel_url("   "),
            Err(UrlValidationError::Empty)
        );
        assert!(matches!(
            normalize_web_panel_url("file:///C:/Windows/win.ini"),
            Err(UrlValidationError::UnsupportedScheme(s)) if s == "file"
        ));
        assert!(matches!(
            normalize_web_panel_url("javascript:alert(1)"),
            Err(UrlValidationError::UnsupportedScheme(s)) if s == "javascript"
        ));
        assert!(matches!(
            normalize_web_panel_url("edge://settings"),
            Err(UrlValidationError::UnsupportedScheme(s)) if s == "edge"
        ));
        assert!(matches!(
            normalize_web_panel_url("about:blank"),
            Err(UrlValidationError::UnsupportedScheme(s)) if s == "about"
        ));
        assert!(matches!(
            normalize_web_panel_url("data:text/html,<h1>x</h1>"),
            Err(UrlValidationError::UnsupportedScheme(s)) if s == "data"
        ));
        assert!(matches!(
            normalize_web_panel_url("ftp://example.com/file"),
            Err(UrlValidationError::UnsupportedScheme(s)) if s == "ftp"
        ));
        assert!(matches!(
            normalize_web_panel_url("https://example.com/has space"),
            Err(UrlValidationError::InvalidSyntax(_))
        ));
    }

    #[test]
    fn ipc_framing_enforces_version_and_64kib_cap() {
        let cmd = HostCommand::Navigate {
            panel_id: "p1".into(),
            generation: 2,
            url: "http://127.0.0.1:9999/test".into(),
        };
        let frame = encode_ipc_line(&cmd).expect("encode valid frame");
        assert!(frame.ends_with(b"\n"));
        let decoded: HostCommand = decode_ipc_line(&frame).expect("decode valid frame");
        assert_eq!(decoded, cmd);

        // Oversized frame rejected on both encode and decode.
        let huge = HostCommand::SetTitle {
            panel_id: "p1".into(),
            generation: 1,
            title: "A".repeat(WEB_PANEL_IPC_MAX_FRAME_BYTES),
        };
        assert!(matches!(
            encode_ipc_line(&huge),
            Err(IpcFrameError::FrameTooLarge { .. })
        ));
        let oversized_raw = vec![b' '; WEB_PANEL_IPC_MAX_FRAME_BYTES + 1];
        assert!(matches!(
            decode_ipc_line::<HostCommand>(&oversized_raw),
            Err(IpcFrameError::FrameTooLarge { .. })
        ));

        // Version mismatch rejected.
        let bad_ver = br#"{"version":99,"payload":{"cmd":"shutdown"}}"#;
        assert!(matches!(
            decode_ipc_line::<HostCommand>(bad_ver),
            Err(IpcFrameError::UnsupportedVersion {
                got: 99,
                expected: WEB_PANEL_IPC_VERSION
            })
        ));
    }

    #[test]
    fn stale_generation_rejection_and_startup_vs_current_url_separation() {
        let mut reg = WebPanelRuntimeRegistry::new();
        let gen1 = reg.begin_open("panel-a", "Docs", "http://127.0.0.1:8080/start", false);
        assert!(reg.apply_event(&HostEvent::PanelWindowCreated {
            panel_id: "panel-a".into(),
            generation: gen1,
            hwnd: 0x1001,
            edit_hwnd: 0x1002,
            go_button_hwnd: 0x1003,
        }));
        assert!(reg.apply_event(&HostEvent::PanelUrlChanged {
            panel_id: "panel-a".into(),
            generation: gen1,
            current_url: "http://127.0.0.1:8080/navigated".into(),
        }));
        let rec = reg.get("panel-a").unwrap();
        assert_eq!(rec.configured_url, "http://127.0.0.1:8080/start");
        assert_eq!(
            rec.current_url.as_deref(),
            Some("http://127.0.0.1:8080/navigated")
        );

        // Close and reopen with gen2.
        assert!(reg.apply_event(&HostEvent::PanelClosed {
            panel_id: "panel-a".into(),
            generation: gen1,
        }));
        assert_eq!(reg.get("panel-a").unwrap().state, WebPanelState::Stopped);
        assert_eq!(reg.get("panel-a").unwrap().hwnd, None);

        let gen2 = reg.begin_open("panel-a", "Docs", "http://127.0.0.1:8080/start", true);
        assert!(gen2 > gen1);
        // Late callback from gen1 must be rejected!
        assert!(!reg.apply_event(&HostEvent::PanelStateChanged {
            panel_id: "panel-a".into(),
            generation: gen1,
            state: WebPanelState::Failed,
            current_url: Some("http://127.0.0.1:8080/stale".into()),
            error_kind: Some(WebPanelErrorKind::LoadError),
            error: Some("stale error".into()),
        }));
        let rec2 = reg.get("panel-a").unwrap();
        assert_eq!(rec2.state, WebPanelState::Starting);
        assert_eq!(rec2.last_error, None);
    }

    #[test]
    fn address_bar_active_typing_protection_and_escape_restore() {
        let mut ab = AddressBarEditState::new("http://127.0.0.1:8080/page1", true);
        // Background change updates display when not editing.
        assert!(ab.on_background_url_change("http://127.0.0.1:8080/page2"));
        assert_eq!(ab.display_text, "http://127.0.0.1:8080/page2");

        // User starts typing: background change must NOT overwrite display_text.
        ab.on_user_text_changed("example.org/wip");
        assert!(!ab.on_background_url_change("http://127.0.0.1:8080/page3"));
        assert_eq!(ab.current_url, "http://127.0.0.1:8080/page3");
        assert_eq!(ab.display_text, "example.org/wip");

        // Escape cancels editing and restores latest current_url.
        let restored = ab.on_escape();
        assert_eq!(restored, "http://127.0.0.1:8080/page3");
        assert!(!ab.editing);
    }

    #[test]
    fn environment_lifecycle_handles_process_failed_and_browser_exited_in_either_order() {
        // Order A: ProcessFailed arrives before BrowserProcessExited.
        let mut a = EnvironmentLifecycleState::default();
        assert!(!a.should_wait_for_browser_exit_on_shutdown());
        let g = a.on_environment_created();
        assert!(a.on_controller_created(g));
        assert!(a.should_wait_for_browser_exit_on_shutdown());
        assert!(a.on_process_failed_browser_exited(g));
        a.on_controller_closed(g);
        assert!(!a.can_release_dead_environment());
        assert!(a.on_browser_process_exited(g));
        assert!(a.can_release_dead_environment());
        assert!(!a.should_wait_for_browser_exit_on_shutdown());
        a.on_environment_dropped();
        assert!(!a.has_live_env);

        // Order B: BrowserProcessExited arrives before ProcessFailed.
        let mut b = EnvironmentLifecycleState::default();
        let g2 = b.on_environment_created();
        assert!(b.on_controller_created(g2));
        assert!(b.on_browser_process_exited(g2));
        assert!(!b.should_wait_for_browser_exit_on_shutdown());
        assert!(!b.can_release_dead_environment());
        assert!(b.on_process_failed_browser_exited(g2));
        b.on_controller_closed(g2);
        assert!(b.can_release_dead_environment());
        b.on_environment_dropped();
        assert!(!b.has_live_env);
    }

    #[test]
    fn exclusion_predicate_matches_class_or_child_pid() {
        assert!(is_web_panel_host_window_pure(
            1234,
            WEB_PANEL_HOST_CLASS,
            None
        ));
        assert!(is_web_panel_host_window_pure(
            5555,
            "OtherClass",
            Some(5555)
        ));
        assert!(!is_web_panel_host_window_pure(5555, "Notepad", Some(9999)));
        assert!(!is_web_panel_host_window_pure(0, "Notepad", Some(0)));
    }

    #[test]
    fn panel_client_layout_switches_between_full_area_and_address_bar() {
        let hidden = compute_panel_client_layout(800, 600, 96, false);
        assert_eq!(hidden.bar_height, 0);
        assert_eq!(
            hidden.webview_bounds,
            Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 600
            }
        );

        let shown_96 = compute_panel_client_layout(800, 600, 96, true);
        assert!(shown_96.bar_height >= 26);
        assert_eq!(shown_96.webview_bounds.y, shown_96.bar_height);
        assert_eq!(shown_96.webview_bounds.h, 600 - shown_96.bar_height);

        let shown_144 = compute_panel_client_layout(1200, 900, 144, true);
        assert!(shown_144.bar_height > shown_96.bar_height);
        assert_eq!(shown_144.webview_bounds.y, shown_144.bar_height);
        assert_eq!(shown_144.webview_bounds.h, 900 - shown_144.bar_height);
    }
}
