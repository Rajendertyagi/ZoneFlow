#![cfg(all(windows, feature = "gui"))]

use screenlayout::core::engine_core::Rect;
use screenlayout::core::web_panel::{
    HostEvent, WebPanelErrorKind, WebPanelState, WEB_PANEL_HOST_CLASS,
};
use screenlayout::platform::web_panel::{
    active_web_panel_child_pid, is_web_panel_host_window, WebPanelSupervisor,
};
use screenlayout::platform::win32::{enumerate_live_dock_candidates, enumerate_real_windows};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowTextLengthW, GetWindowTextW, IsWindow, PostMessageW, SendMessageW, BN_CLICKED,
    EN_SETFOCUS, WM_CLOSE, WM_COMMAND, WM_DPICHANGED, WM_KEYDOWN, WM_SETTEXT,
};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

#[derive(Debug)]
struct Diag {
    bounds_mode_raw_pixels: bool,
    should_detect_monitor_scale_changes: bool,
    default_bg_rgba: [u8; 4],
    address_bar_visible: bool,
    address_bar_height: i32,
    address_bar_text: String,
    webview_bounds: Rect,
    client_rect: Rect,
    dpi: u32,
    env_generation: u64,
    browser_pid: u32,
}

fn query_diag(sup: &WebPanelSupervisor, panel_id: &str) -> Diag {
    match sup
        .query_diagnostics(panel_id, Duration::from_secs(10))
        .expect("query_diagnostics")
    {
        HostEvent::PanelDiagnostics {
            bounds_mode_raw_pixels,
            should_detect_monitor_scale_changes,
            default_bg_rgba,
            address_bar_visible,
            address_bar_height,
            address_bar_text,
            webview_bounds,
            client_rect,
            dpi,
            env_generation,
            browser_pid,
            ..
        } => Diag {
            bounds_mode_raw_pixels,
            should_detect_monitor_scale_changes,
            default_bg_rgba,
            address_bar_visible,
            address_bar_height,
            address_bar_text,
            webview_bounds,
            client_rect,
            dpi,
            env_generation,
            browser_pid,
        },
        other => panic!("expected PanelDiagnostics, got {other:?}"),
    }
}

fn url_ends_with(url: &Option<String>, suffix: &str) -> bool {
    url.as_deref().is_some_and(|u| u.ends_with(suffix))
}

fn screenlayout_exe() -> PathBuf {
    if let Some(p) = option_env!("CARGO_BIN_EXE_screenlayout") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("debug")
        .join("screenlayout.exe");
    assert!(
        fallback.exists(),
        "screenlayout.exe not found at {}",
        fallback.display()
    );
    fallback
}

fn make_temp_udf(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "zoneflow_wp3a_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn cleanup_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_window_title(hwnd: isize) -> String {
    // SAFETY: `hwnd` is a live HWND; buffer sized from GetWindowTextLengthW.
    unsafe {
        let h = HWND(hwnd as *mut _);
        let len = GetWindowTextLengthW(h);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

fn is_hwnd_valid(hwnd: isize) -> bool {
    // SAFETY: Win32 IsWindow accepts any HWND value safely.
    unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() }
}

fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess + WaitForSingleObject(0) checks whether a PID is still running.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let res = WaitForSingleObject(h, 0);
        let _ = CloseHandle(h);
        res != WAIT_OBJECT_0
    }
}

fn wait_for_process_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_is_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    !process_is_alive(pid)
}

fn terminate_pid(pid: u32) -> bool {
    // SAFETY: Explicitly terminates the test WebView2 browser process to verify crash recovery.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let ok = TerminateProcess(h, 1).is_ok();
        let _ = WaitForSingleObject(h, 5_000);
        let _ = CloseHandle(h);
        ok
    }
}

/// Local loopback HTTP fixture server (zero external/live sites).
struct LocalFixtureServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalFixtureServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture server");
        let port = listener.local_addr().expect("local_addr").port();
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on fixture listener");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                        let has_cookie = req.lines().any(|l| {
                            l.to_ascii_lowercase().starts_with("cookie:")
                                && l.contains("zf_persist=hello_wp3a")
                        });

                        let response = match path {
                            "/page1" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Set-Cookie: zf_persist=hello_wp3a; Path=/; Max-Age=3600\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Fixture Page 1</title></head>",
                                "<body><h1>Page 1</h1><a id='go2' href='/page2'>Page 2</a></body></html>"
                            )
                            .to_string(),
                            "/page2" => {
                                let dest = if has_cookie {
                                    "/cookie_ok"
                                } else {
                                    "/cookie_missing"
                                };
                                format!(
                                    "HTTP/1.1 302 Found\r\nLocation: {dest}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                )
                            }
                            "/cookie_ok" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Cookie OK</title></head><body>OK</body></html>"
                            )
                            .to_string(),
                            "/cookie_missing" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Cookie Missing</title></head><body>MISSING</body></html>"
                            )
                            .to_string(),
                            "/redirect" => concat!(
                                "HTTP/1.1 302 Found\r\n",
                                "Location: /redirect_dest\r\n",
                                "Connection: close\r\n\r\n"
                            )
                            .to_string(),
                            "/redirect_dest" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Redirected</title></head><body>Redirected</body></html>"
                            )
                            .to_string(),
                            "/pushstate" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>PushState</title></head>",
                                "<body><script>setTimeout(function(){ history.pushState({}, '', '/pushed_url'); }, 80);</script></body></html>"
                            )
                            .to_string(),
                            "/popup" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Popup</title></head>",
                                "<body><script>setTimeout(function(){ window.open('/popup_target', '_blank'); }, 80);</script></body></html>"
                            )
                            .to_string(),
                            "/popup_target" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Popup Target</title></head><body>Popup Landed</body></html>"
                            )
                            .to_string(),
                            "/page_b" => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><head><title>Panel Beta</title></head><body>Beta</body></html>"
                            )
                            .to_string(),
                            _ => concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                "Connection: close\r\n\r\n",
                                "<!doctype html><html><body>Fallback</body></html>"
                            )
                            .to_string(),
                        };
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

impl Drop for LocalFixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn find_unused_local_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local_addr").port();
    drop(listener);
    port
}

#[test]
fn wp3a_host_lifecycle_dpi_address_bar_navigation_and_exclusions() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = LocalFixtureServer::start();
    let udf = make_temp_udf("lifecycle");
    let sup =
        WebPanelSupervisor::with_options(Some(screenlayout_exe()), Some(udf.clone()), Vec::new());

    let child_pid = sup
        .ensure_started(Duration::from_secs(15))
        .expect("host should start and emit HostReady");
    assert_eq!(active_web_panel_child_pid(), Some(child_pid));

    let (ready_pid, runtime_ver, comctl_v6) = sup.host_ready_info().expect("host_ready_info");
    assert_eq!(ready_pid, child_pid);
    eprintln!(
        "[WP-3A] HostReady pid={ready_pid} runtime_version={runtime_ver:?} comctl_v6={comctl_v6}"
    );
    assert!(
        runtime_ver.is_some(),
        "Evergreen WebView2 Runtime must be installed on this machine"
    );

    // 1. Open Panel A with address bar default-off.
    let page1 = fixture.url("/page1");
    let gen_a1 = sup
        .open_panel(
            "panel-a",
            "Panel Alpha",
            &page1,
            false,
            Some(Rect {
                x: 80,
                y: 80,
                w: 720,
                h: 520,
            }),
        )
        .expect("open_panel A");

    let id_a = sup
        .wait_for_verified_identity("panel-a", Duration::from_secs(15))
        .expect("5-field WindowIdentity must verify for Panel A");
    assert_eq!(id_a.class_name, WEB_PANEL_HOST_CLASS);
    assert_eq!(id_a.pid, child_pid);
    assert!(id_a.process_creation_time > 0);
    assert!(
        id_a.exe_path_normalized
            .to_ascii_lowercase()
            .ends_with("screenlayout.exe"),
        "expected screenlayout.exe, got {}",
        id_a.exe_path_normalized
    );
    assert_eq!(get_window_title(id_a.hwnd), "Panel Alpha");
    assert!(is_web_panel_host_window(id_a.pid, &id_a.class_name));

    // Wait for initial Ready navigation to /page1.
    let rec_a = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(20), |r| {
            r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/page1")
        })
        .expect("Panel A should reach Ready at /page1");
    assert_eq!(rec_a.generation, gen_a1);

    // Verify both enumerate_live_dock_candidates and enumerate_real_windows exclude ZoneFlowWebPanelHost.
    let candidates = enumerate_live_dock_candidates(100);
    assert!(
        candidates.iter().all(|c| c.identity.hwnd != id_a.hwnd),
        "enumerate_live_dock_candidates must exclude ZoneFlowWebPanelHost"
    );
    let real_windows = enumerate_real_windows(100);
    assert!(
        real_windows.iter().all(|w| w.hwnd != id_a.hwnd),
        "enumerate_real_windows must exclude ZoneFlowWebPanelHost"
    );

    // 2. Verify BoundsMode, ShouldDetectMonitorScaleChanges, DefaultBackgroundColor, hidden address bar.
    let diag_off = query_diag(&sup, "panel-a");
    assert!(diag_off.bounds_mode_raw_pixels);
    assert!(diag_off.should_detect_monitor_scale_changes);
    assert_eq!(diag_off.default_bg_rgba, [20, 20, 24, 255]);
    assert!(!diag_off.address_bar_visible);
    assert_eq!(diag_off.address_bar_height, 0);
    assert_eq!(diag_off.webview_bounds, diag_off.client_rect);
    assert!(diag_off.browser_pid > 0);
    assert_eq!(diag_off.env_generation, 1);

    // 3. Live SetAddressBarVisible(true) on the SAME HWND.
    sup.set_address_bar_visible("panel-a", true)
        .expect("enable address bar");
    thread::sleep(Duration::from_millis(120));
    let diag_on = query_diag(&sup, "panel-a");
    assert!(diag_on.address_bar_visible);
    assert!(diag_on.address_bar_height > 0);
    assert_eq!(diag_on.webview_bounds.y, diag_on.address_bar_height);
    assert_eq!(
        diag_on.webview_bounds.h,
        diag_on.client_rect.h - diag_on.address_bar_height
    );
    assert_eq!(
        sup.verified_identity("panel-a").unwrap().hwnd,
        id_a.hwnd,
        "toggling address bar must keep the same host HWND"
    );

    // 4. Active-typing protection + Escape restore + Enter navigation via subclassed EDIT.
    let (edit_hwnd, go_btn_hwnd) = sup.panel_controls("panel-a").expect("panel_controls");
    // Simulate user focusing the EDIT and typing a draft URL.
    // SAFETY: Valid child controls of Panel A's live host HWND.
    unsafe {
        let _ = SendMessageW(
            HWND(id_a.hwnd as *mut _),
            WM_COMMAND,
            Some(WPARAM(((EN_SETFOCUS as usize) << 16) | 1001)),
            Some(LPARAM(edit_hwnd)),
        );
        let draft_w = to_wide("http://typing-in-progress.local");
        let _ = SendMessageW(
            HWND(edit_hwnd as *mut _),
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(draft_w.as_ptr() as isize)),
        );
    }
    // Background navigation while user is typing must NOT clobber the draft text.
    let redirect_url = fixture.url("/redirect");
    sup.navigate_panel("panel-a", &redirect_url)
        .expect("navigate to /redirect");
    let _ = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(15), |r| {
            r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/redirect_dest")
        })
        .expect("redirect should land on /redirect_dest");
    let diag_typing = query_diag(&sup, "panel-a");
    assert_eq!(
        diag_typing.address_bar_text, "http://typing-in-progress.local",
        "background URL update must not overwrite user's active typing"
    );

    // Pressing Escape cancels editing and restores current_url.
    // SAFETY: Valid child EDIT HWND.
    unsafe {
        let _ = SendMessageW(
            HWND(edit_hwnd as *mut _),
            WM_KEYDOWN,
            Some(WPARAM(VK_ESCAPE.0 as usize)),
            Some(LPARAM(0)),
        );
    }
    thread::sleep(Duration::from_millis(120));
    let diag_escaped = query_diag(&sup, "panel-a");
    assert!(
        diag_escaped.address_bar_text.ends_with("/redirect_dest"),
        "Escape must restore current_url, got {}",
        diag_escaped.address_bar_text
    );

    // Submit via Go button with an invalid scheme -> must emit InvalidAddress error and not crash.
    // SAFETY: Valid child controls.
    unsafe {
        let bad_w = to_wide("file:///C:/Windows/win.ini");
        let _ = SendMessageW(
            HWND(edit_hwnd as *mut _),
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(bad_w.as_ptr() as isize)),
        );
        let _ = SendMessageW(
            HWND(id_a.hwnd as *mut _),
            WM_COMMAND,
            Some(WPARAM(((BN_CLICKED as usize) << 16) | 1002)),
            Some(LPARAM(go_btn_hwnd)),
        );
    }
    let rec_bad = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(10), |r| {
            r.error_kind == Some(WebPanelErrorKind::InvalidAddress)
        })
        .expect("file:// submission must report InvalidAddress");
    assert_eq!(rec_bad.error_kind, Some(WebPanelErrorKind::InvalidAddress));

    // Submit valid URL via VK_RETURN on subclassed EDIT -> navigates to /pushstate -> /pushed_url.
    let push_url = fixture.url("/pushstate");
    // SAFETY: Valid child EDIT HWND.
    unsafe {
        let w = to_wide(&push_url);
        let _ = SendMessageW(
            HWND(edit_hwnd as *mut _),
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(w.as_ptr() as isize)),
        );
        let _ = SendMessageW(
            HWND(edit_hwnd as *mut _),
            WM_KEYDOWN,
            Some(WPARAM(VK_RETURN.0 as usize)),
            Some(LPARAM(0)),
        );
    }
    let _ = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(15), |r| {
            url_ends_with(&r.current_url, "/pushed_url")
        })
        .expect("history.pushState must update current_url via SourceChanged/HistoryChanged");

    // 5. NewWindowRequested: /popup calls window.open('/popup_target', '_blank') -> in-place nav.
    sup.navigate_panel("panel-a", &fixture.url("/popup"))
        .expect("navigate to /popup");
    let _ = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(15), |r| {
            r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/popup_target")
        })
        .expect("window.open popup must navigate in-place to /popup_target");

    // 6. Real load error (unreachable closed local port) -> Failed(LoadError).
    let dead_port = find_unused_local_port();
    sup.navigate_panel(
        "panel-a",
        &format!("http://127.0.0.1:{dead_port}/unreachable"),
    )
    .expect("navigate to dead local port");
    let rec_err = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(20), |r| {
            r.state == WebPanelState::Failed && r.error_kind == Some(WebPanelErrorKind::LoadError)
        })
        .expect("unreachable local port must surface LoadError");
    assert_eq!(rec_err.state, WebPanelState::Failed);

    // 7. Synthetic WM_DPICHANGED (144 DPI = 150%) rescales address bar and updates physical bounds.
    let suggested = RECT {
        left: 100,
        top: 100,
        right: 980,
        bottom: 760,
    };
    let dpi_wparam: usize = (144usize << 16) | 144usize;
    // SAFETY: `suggested` stays alive across synchronous SendMessageW(WM_DPICHANGED).
    unsafe {
        let _ = SendMessageW(
            HWND(id_a.hwnd as *mut _),
            WM_DPICHANGED,
            Some(WPARAM(dpi_wparam)),
            Some(LPARAM(&suggested as *const RECT as isize)),
        );
    }
    thread::sleep(Duration::from_millis(120));
    let diag_dpi = query_diag(&sup, "panel-a");
    assert_eq!(diag_dpi.dpi, 144);
    let expected_bar_h = screenlayout::core::web_panel::compute_panel_client_layout(
        diag_dpi.client_rect.w,
        diag_dpi.client_rect.h,
        144,
        true,
    )
    .bar_height;
    assert_eq!(diag_dpi.address_bar_height, expected_bar_h);
    assert_eq!(diag_dpi.webview_bounds.y, expected_bar_h);
    assert_eq!(
        diag_dpi.webview_bounds.h,
        diag_dpi.client_rect.h - diag_dpi.address_bar_height
    );
    assert!(diag_dpi.bounds_mode_raw_pixels);
    assert!(diag_dpi.should_detect_monitor_scale_changes);

    // 8. Second panel shares the same environment/UDF; WM_CLOSE on Panel A keeps Panel B alive.
    let page_b = fixture.url("/page_b");
    sup.open_panel(
        "panel-b",
        "Panel Beta",
        &page_b,
        false,
        Some(Rect {
            x: 160,
            y: 120,
            w: 600,
            h: 420,
        }),
    )
    .expect("open_panel B");
    let id_b = sup
        .wait_for_verified_identity("panel-b", Duration::from_secs(15))
        .expect("Panel B WindowIdentity");
    let _ = sup
        .wait_for_panel_record("panel-b", Duration::from_secs(20), |r| {
            r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/page_b")
        })
        .expect("Panel B Ready");
    let diag_b = query_diag(&sup, "panel-b");
    assert_eq!(
        diag_b.env_generation, diag_off.env_generation,
        "Panel A and Panel B must share one CoreWebView2Environment"
    );

    // Send native WM_CLOSE to Panel A only.
    // SAFETY: Posting WM_CLOSE to Panel A's HWND.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(id_a.hwnd as *mut _)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
    }
    let _ = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(10), |r| {
            r.state == WebPanelState::Stopped
        })
        .expect("WM_CLOSE must emit PanelClosed (Stopped) for Panel A");
    thread::sleep(Duration::from_millis(120));
    assert!(!is_hwnd_valid(id_a.hwnd), "Panel A HWND must be destroyed");
    assert!(is_hwnd_valid(id_b.hwnd), "Panel B HWND must stay alive");
    let diag_b_after = query_diag(&sup, "panel-b");
    assert_eq!(diag_b_after.env_generation, diag_b.env_generation);

    // Reopen Panel A cleanly with the same panel_id -> new generation + new HWND.
    let gen_a2 = sup
        .open_panel("panel-a", "Panel Alpha Reopened", &page1, false, None)
        .expect("reopen Panel A");
    assert!(gen_a2 > gen_a1);
    let _ = sup
        .wait_for_panel_record("panel-a", Duration::from_secs(20), |r| {
            r.generation == gen_a2 && r.state == WebPanelState::Ready
        })
        .expect("reopened Panel A must reach Ready");

    // 9. Clean ordered shutdown waiting for BrowserProcessExited.
    let out = sup.shutdown(Duration::from_secs(3));
    eprintln!("[WP-3A] Clean shutdown outcome: {out:?}");
    assert!(out.graceful_ipc_ack, "clean shutdown must complete via IPC");
    assert!(
        out.child_exited_before_job_close,
        "child process must exit cleanly before Job Object close"
    );
    assert!(!out.timed_out, "clean shutdown must not hit the 3s timeout");
    assert_eq!(active_web_panel_child_pid(), None);

    cleanup_dir(&udf);
}

#[test]
fn wp3a_cookie_persistence_across_clean_restart() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = LocalFixtureServer::start();
    let udf = make_temp_udf("cookies");

    // Session 1: visit /page1 (sets zf_persist=hello_wp3a cookie), then clean shutdown.
    {
        let sup1 = WebPanelSupervisor::with_options(
            Some(screenlayout_exe()),
            Some(udf.clone()),
            Vec::new(),
        );
        sup1.ensure_started(Duration::from_secs(15))
            .expect("session 1 host start");
        sup1.open_panel(
            "cookie-p",
            "Cookie Test",
            &fixture.url("/page1"),
            false,
            None,
        )
        .expect("open cookie panel");
        let _ = sup1
            .wait_for_panel_record("cookie-p", Duration::from_secs(20), |r| {
                r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/page1")
            })
            .expect("session 1 /page1 Ready");
        let out = sup1.shutdown(Duration::from_secs(3));
        assert!(out.graceful_ipc_ack && out.child_exited_before_job_close);
    }

    // Session 2: same UDF, visit /page2 -> redirects to /cookie_ok iff cookie persisted.
    {
        let sup2 = WebPanelSupervisor::with_options(
            Some(screenlayout_exe()),
            Some(udf.clone()),
            Vec::new(),
        );
        sup2.ensure_started(Duration::from_secs(15))
            .expect("session 2 host start");
        sup2.open_panel(
            "cookie-p",
            "Cookie Test",
            &fixture.url("/page2"),
            false,
            None,
        )
        .expect("open cookie panel session 2");
        let rec = sup2
            .wait_for_panel_record("cookie-p", Duration::from_secs(20), |r| {
                r.state == WebPanelState::Ready
                    && (url_ends_with(&r.current_url, "/cookie_ok")
                        || url_ends_with(&r.current_url, "/cookie_missing"))
            })
            .unwrap_or_else(|| {
                panic!(
                    "session 2 /page2 redirect should settle; record={:?} events={:?}",
                    sup2.panel_record("cookie-p"),
                    sup2.recent_events()
                )
            });
        assert!(
            url_ends_with(&rec.current_url, "/cookie_ok"),
            "cookie must persist across clean restart, got {:?}",
            rec.current_url
        );
        let out = sup2.shutdown(Duration::from_secs(3));
        assert!(out.child_exited_before_job_close);
    }

    cleanup_dir(&udf);
}

#[test]
fn wp3a_symmetric_process_failed_and_browser_exited_recovery() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = LocalFixtureServer::start();
    let udf = make_temp_udf("crash_recovery");
    let sup =
        WebPanelSupervisor::with_options(Some(screenlayout_exe()), Some(udf.clone()), Vec::new());

    sup.ensure_started(Duration::from_secs(15))
        .expect("start host");
    sup.open_panel(
        "crash-p",
        "Crash Recovery",
        &fixture.url("/page1"),
        false,
        None,
    )
    .expect("open crash-p");
    let _ = sup
        .wait_for_panel_record("crash-p", Duration::from_secs(20), |r| {
            r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/page1")
        })
        .expect("crash-p initial Ready");

    let diag1 = query_diag(&sup, "crash-p");
    assert!(diag1.browser_pid > 0);
    let old_env_gen = diag1.env_generation;
    let old_browser_pid = diag1.browser_pid;

    // Force-kill the WebView2 browser process to trigger ProcessFailed + BrowserProcessExited.
    assert!(
        terminate_pid(old_browser_pid),
        "failed to terminate WebView2 browser process pid={old_browser_pid}"
    );

    let failed_rec = sup
        .wait_for_panel_record("crash-p", Duration::from_secs(15), |r| {
            r.state == WebPanelState::Failed
        })
        .expect("panel must enter Failed state after browser process crash");
    assert_eq!(failed_rec.state, WebPanelState::Failed);

    // Reload triggers symmetric recovery with a fresh environment generation.
    sup.reload_panel("crash-p")
        .expect("reload_panel after crash");
    let recovered = sup
        .wait_for_panel_record("crash-p", Duration::from_secs(25), |r| {
            r.state == WebPanelState::Ready && url_ends_with(&r.current_url, "/page1")
        })
        .expect("panel must recover to Ready after Reload");
    assert_eq!(recovered.state, WebPanelState::Ready);

    let diag2 = query_diag(&sup, "crash-p");
    assert!(
        diag2.env_generation > old_env_gen,
        "recovery must recreate environment (old={}, new={})",
        old_env_gen,
        diag2.env_generation
    );
    assert!(diag2.browser_pid > 0 && diag2.browser_pid != old_browser_pid);

    let out = sup.shutdown(Duration::from_secs(3));
    assert!(out.child_exited_before_job_close);
    cleanup_dir(&udf);
}

#[test]
fn wp3a_hung_child_shutdown_timeout_and_job_object_termination() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let udf = make_temp_udf("hung_shutdown");
    let sup = WebPanelSupervisor::with_options(
        Some(screenlayout_exe()),
        Some(udf.clone()),
        vec!["--test-hang-on-shutdown".to_string()],
    );

    let child_pid = sup
        .ensure_started(Duration::from_secs(15))
        .expect("start hung-test child");
    assert!(process_is_alive(child_pid));

    let started = Instant::now();
    let out = sup.shutdown(Duration::from_secs(3));
    let elapsed = started.elapsed();
    eprintln!("[WP-3A] Hung-child shutdown elapsed={elapsed:?} outcome={out:?}");

    assert!(out.timed_out, "hung child must trigger the 3s timeout");
    assert!(
        elapsed >= Duration::from_millis(2_800) && elapsed < Duration::from_secs(6),
        "shutdown must bound around 3s, got {elapsed:?}"
    );
    assert!(
        wait_for_process_exit(child_pid, Duration::from_secs(2)),
        "closing Job Object after timeout must terminate hung child"
    );

    cleanup_dir(&udf);
}

#[test]
fn wp3a_job_object_crash_cleanup_and_browser_child_audit() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = LocalFixtureServer::start();
    let udf = make_temp_udf("job_crash");
    let sup =
        WebPanelSupervisor::with_options(Some(screenlayout_exe()), Some(udf.clone()), Vec::new());

    let child_pid = sup
        .ensure_started(Duration::from_secs(15))
        .expect("start host for crash test");
    sup.open_panel("job-p", "Job Audit", &fixture.url("/page1"), false, None)
        .expect("open job-p");
    let _ = sup
        .wait_for_panel_record("job-p", Duration::from_secs(20), |r| {
            r.state == WebPanelState::Ready
        })
        .expect("job-p Ready");
    let diag = query_diag(&sup, "job-p");
    let browser_pid = diag.browser_pid;
    assert!(browser_pid > 0);

    // Simulate parent crash by closing the Job Object handle without graceful IPC shutdown.
    let killed_pid = sup.close_job_object_without_graceful_shutdown();
    assert_eq!(killed_pid, Some(child_pid));

    let child_gone = wait_for_process_exit(child_pid, Duration::from_secs(3));
    assert!(
        child_gone,
        "--web-panel-host (pid={child_pid}) must terminate when Job Object closes"
    );

    // Hard WP-3A pass condition: WebView2 browser child process must also terminate with the Job Object.
    let browser_gone = wait_for_process_exit(browser_pid, Duration::from_secs(5));
    eprintln!(
        "[WP-3A] Job Object crash-cleanup audit: host_pid={child_pid} terminated={child_gone}, webview2_browser_pid={browser_pid} terminated={browser_gone}"
    );
    if !browser_gone {
        // Clean up any surviving browser process before failing the test.
        let _ = terminate_pid(browser_pid);
    }
    assert!(
        browser_gone,
        "WebView2 browser process (pid={browser_pid}) must terminate when Job Object closes"
    );

    // Also verify `--web-panel-host` exits immediately without creating windows if launched
    // without valid parent IPC handles.
    let stray = std::process::Command::new(screenlayout_exe())
        .args(["--web-panel-host", "--udf"])
        .arg(&udf)
        .output()
        .expect("spawn stray --web-panel-host without IPC handles");
    assert_eq!(
        stray.status.code(),
        Some(3),
        "stray --web-panel-host without IPC handles must exit with code 3"
    );

    cleanup_dir(&udf);
}

#[test]
fn wp3a_close_reopen_while_starting_and_post_crash_reload_recovers() {
    let _guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = LocalFixtureServer::start();
    let udf = make_temp_udf("close_reopen_starting");
    let sup =
        WebPanelSupervisor::with_options(Some(screenlayout_exe()), Some(udf.clone()), Vec::new());

    let _child_pid = sup
        .ensure_started(Duration::from_secs(15))
        .expect("start host");

    // Open a panel and IMMEDIATELY close + reopen it while controller creation is still in flight.
    let gen1 = sup
        .open_panel("race-p", "Race Gen 1", &fixture.url("/page1"), false, None)
        .expect("open race-p gen 1");
    sup.close_panel("race-p").expect("close race-p gen 1");
    let gen2 = sup
        .open_panel("race-p", "Race Gen 2", &fixture.url("/page2"), false, None)
        .expect("reopen race-p gen 2");
    assert!(gen2 > gen1);

    let ready = sup
        .wait_for_panel_record("race-p", Duration::from_secs(20), |r| {
            r.generation == gen2 && r.state == WebPanelState::Ready
        })
        .expect("race-p gen 2 must reach Ready");
    assert_eq!(ready.generation, gen2);

    let diag1 = query_diag(&sup, "race-p");
    assert!(diag1.browser_pid > 0);
    let env_gen_before = diag1.env_generation;

    // Kill WebView2 browser process: if gen 1 had leaked `active_controllers`, the dead
    // environment would wedge and Reload could never recreate a fresh environment.
    assert!(terminate_pid(diag1.browser_pid));
    let failed = sup
        .wait_for_panel_record("race-p", Duration::from_secs(15), |r| {
            r.state == WebPanelState::Failed
                && r.error_kind == Some(WebPanelErrorKind::BrowserProcessExited)
        })
        .expect("race-p must transition to Failed(BrowserProcessExited)");
    assert_eq!(failed.generation, gen2);

    // Reload must release the dead environment cleanly and recover on a newer env_generation.
    sup.reload_panel("race-p").expect("reload race-p");
    let recovered = sup
        .wait_for_panel_record("race-p", Duration::from_secs(20), |r| {
            r.generation == gen2 && r.state == WebPanelState::Ready
        })
        .expect("race-p must recover to Ready after browser crash");
    assert_eq!(recovered.generation, gen2);

    let diag2 = query_diag(&sup, "race-p");
    assert!(
        diag2.env_generation > env_gen_before,
        "env_generation must advance after crash recovery (no active_controllers leak): before={env_gen_before}, after={}",
        diag2.env_generation
    );

    let out = sup.shutdown(Duration::from_secs(5));
    assert!(!out.timed_out);
    cleanup_dir(&udf);
}
