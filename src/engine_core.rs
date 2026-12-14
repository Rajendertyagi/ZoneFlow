//! Pure, Win32-independent geometry for the tiling engine.
//!
//! This module holds the *only* platform-independent parts of the engine:
//! zone math, shared-boundary detection, snap guides, percent/pixel conversion
//! and the DWM border-compensation arithmetic. It has no dependency on the
//! `windows` crate and can be compiled and unit-tested on any platform.
//!
//! The remaining engine functions (window enumeration, movement, input, hotkey
//! polling) are Win32-specific and stay in `engine.rs`, which calls into these
//! helpers where useful. Do not move Win32 calls into this module.
//!
//! Several helpers are library-style APIs intended for the UI/API layer, so
//! they are not all called from the binary yet. Allow dead_code here rather
//! than dropping tested logic.

#![allow(dead_code)]

use crate::config::{Profile, Zone};

/// Default snap guides from the design spec (§2d): 25 / 50 / 75 percent.
pub const DEFAULT_SNAP_POINTS: [f32; 3] = [25.0, 50.0, 75.0];

/// An axis-aligned rectangle in screen pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Convert a percentage (0..100) along an axis of `len` pixels into pixels.
pub fn percent_to_pixel(pct: f32, len: i32) -> i32 {
    (pct / 100.0 * len as f32).round() as i32
}

/// Convert a pixel offset along an axis of `len` pixels back into a percentage.
/// Returns 0.0 for a zero-length axis instead of dividing by zero.
pub fn pixel_to_percent(px: i32, len: i32) -> f32 {
    if len == 0 {
        0.0
    } else {
        px as f32 / len as f32 * 100.0
    }
}

/// Convert a zone's percent rectangle into absolute pixels, applying the
/// zone's own per-zone gap (`zone.gap`).
pub fn zone_pixels(zone: &Zone, area: Rect) -> Rect {
    let gap = zone.gap;
    let half = (gap as f32 / 2.0).round() as i32;
    let raw_x = area.x + percent_to_pixel(zone.x, area.w);
    let raw_y = area.y + percent_to_pixel(zone.y, area.h);
    let raw_r = area.x + percent_to_pixel(zone.x + zone.w, area.w);
    let raw_b = area.y + percent_to_pixel(zone.y + zone.h, area.h);

    let x = raw_x + if zone.x > 0.0 { half } else { gap };
    let y = raw_y + if zone.y > 0.0 { half } else { gap };
    let r = raw_r - if zone.x + zone.w < 100.0 { half } else { gap };
    let b = raw_b - if zone.y + zone.h < 100.0 { half } else { gap };
    Rect {
        x,
        y,
        w: (r - x).max(100),
        h: (b - y).max(100),
    }
}

/// Compute pixel rectangles for every zone in a profile, preserving zone ids.
/// Each zone uses its own `gap`.
pub fn compute_zones(profile: &Profile, area: Rect) -> Vec<(i32, Rect)> {
    profile
        .zones
        .iter()
        .map(|z| (z.id, zone_pixels(z, area)))
        .collect()
}

/// Whether `rect` currently matches a snapped placement: a single zone
/// (size within 2px AND centre inside that zone), or a multi-zone span
/// union (rect equals the bounding box of the zones whose centres fall
/// inside it, within 2px — F6 span snaps cover several zones, so no
/// single-zone match exists for them). Pure (no Win32) so the snapped
/// check is unit-testable. Moved here from `native_loop` so the engine's
/// Win+Down unsnap (`restore_active`, N9) and the native drag-start
/// validation (N1) share one implementation.
pub fn window_matches_zone(rect: Rect, zones: &[(i32, Rect)]) -> bool {
    if rect.w <= 0 || rect.h <= 0 {
        return false;
    }
    let cx = rect.x + rect.w / 2;
    let cy = rect.y + rect.h / 2;
    if zones.iter().any(|(_, z)| {
        (rect.w - z.w).abs() <= 2
            && (rect.h - z.h).abs() <= 2
            && cx >= z.x
            && cx < z.x + z.w
            && cy >= z.y
            && cy < z.y + z.h
    }) {
        return true;
    }
    // Span-union fallback: bbox of zones centred inside `rect`.
    let mut bbox: Option<(i32, i32, i32, i32)> = None;
    for (_, z) in zones {
        let (zcx, zcy) = (z.x + z.w / 2, z.y + z.h / 2);
        if zcx >= rect.x && zcx < rect.x + rect.w && zcy >= rect.y && zcy < rect.y + rect.h {
            let (zr, zb) = (z.x + z.w, z.y + z.h);
            bbox = Some(match bbox {
                None => (z.x, z.y, zr, zb),
                Some((l, t, r, b)) => (l.min(z.x), t.min(z.y), r.max(zr), b.max(zb)),
            });
        }
    }
    match bbox {
        Some((l, t, r, b)) => {
            (rect.x - l).abs() <= 2
                && (rect.y - t).abs() <= 2
                && (rect.w - (r - l)).abs() <= 2
                && (rect.h - (b - t)).abs() <= 2
        }
        None => false,
    }
}

/// Look up a computed zone rectangle by id.
pub fn zone_by_id(zones: &[(i32, Rect)], id: i32) -> Option<Rect> {
    zones.iter().find(|(zid, _)| *zid == id).map(|(_, r)| *r)
}

/// Return the id of the computed zone containing the point `(x, y)`, if any.
pub fn zone_at(zones: &[(i32, Rect)], x: i32, y: i32) -> Option<i32> {
    zones
        .iter()
        .find(|(_, z)| x >= z.x && x < z.x + z.w && y >= z.y && y < z.y + z.h)
        .map(|(id, _)| *id)
}

/// Bounding-box union of two rectangles (F6 multi-zone spanning): the
/// smallest axis-aligned rect containing both. Gaps between disjoint zones
/// are included in the union (accepted per plan §8).
pub fn zones_span_union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.w).max(b.x + b.w);
    let bottom = (a.y + a.h).max(b.y + b.h);
    Rect {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

/// Index of the zone one step away from `from_idx` along `(dx, dy)`.
///
/// `zones` are percent rectangles (see [`Zone`]). The current zone's centre is
/// shifted by one zone-width / zone-height along the requested axis to form a
/// target point; among the zones whose centre lies strictly in that direction,
/// the one nearest the target wins. This makes Ctrl+Alt+Up/Down move a row and
/// Ctrl+Alt+Left/Right move a column (§2c) instead of cycling linearly.
///
/// Returns `None` at the edge of the layout or when the direction is `(0, 0)`.
pub fn nearest_zone_in_direction(
    zones: &[Zone],
    from_idx: usize,
    dx: i32,
    dy: i32,
) -> Option<usize> {
    let cur = zones.get(from_idx)?;
    let cur_cx = cur.x + cur.w / 2.0;
    let cur_cy = cur.y + cur.h / 2.0;
    let target_cx = cur_cx + dx as f32 * cur.w;
    let target_cy = cur_cy + dy as f32 * cur.h;

    let mut best: Option<(usize, f32)> = None;
    for (i, z) in zones.iter().enumerate() {
        if i == from_idx {
            continue;
        }
        let zcx = z.x + z.w / 2.0;
        let zcy = z.y + z.h / 2.0;
        // The candidate must lie strictly in the requested direction on the
        // movement axis; otherwise we could wrap to the opposite edge.
        let along = if dx != 0 {
            (zcx - cur_cx) * dx as f32
        } else {
            (zcy - cur_cy) * dy as f32
        };
        if along <= f32::EPSILON {
            continue;
        }
        let dcx = zcx - target_cx;
        let dcy = zcy - target_cy;
        let score = dcx * dcx + dcy * dcy;
        let replace = match best {
            None => true,
            Some((_, best_score)) => score < best_score,
        };
        if replace {
            best = Some((i, score));
        }
    }
    best.map(|(i, _)| i)
}

/// Snap `value` (a percentage) to the nearest point in `points` within
/// `tolerance`. Values outside every tolerance window are returned unchanged.
pub fn snap_percent(value: f32, points: &[f32], tolerance: f32) -> f32 {
    points
        .iter()
        .copied()
        .filter_map(|p| {
            let distance = (value - p).abs();
            (distance <= tolerance).then_some((distance, p))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, p)| p)
        .unwrap_or(value)
}

/// Snap to the default 25 / 50 / 75 guides.
pub fn snap_to_default_points(value: f32, tolerance: f32) -> f32 {
    snap_percent(value, &DEFAULT_SNAP_POINTS, tolerance)
}

/// A shared edge between adjacent zones, in percent coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SharedBoundary {
    /// Vertical divider at `at` percent x, spanning y from `start` to `end`.
    Vertical { at: f32, start: f32, end: f32 },
    /// Horizontal divider at `at` percent y, spanning x from `start` to `end`.
    Horizontal { at: f32, start: f32, end: f32 },
}

impl SharedBoundary {
    /// Position of the divider along its own axis, in percent.
    pub fn position(&self) -> f32 {
        match self {
            Self::Vertical { at, .. } | Self::Horizontal { at, .. } => *at,
        }
    }

    /// Span of the divider along the perpendicular axis, in percent.
    pub fn span(&self) -> (f32, f32) {
        match self {
            Self::Vertical { start, end, .. } | Self::Horizontal { start, end, .. } => {
                (*start, *end)
            }
        }
    }
}

fn same_boundary(a: &SharedBoundary, b: &SharedBoundary, tolerance: f32) -> bool {
    match (a, b) {
        (
            SharedBoundary::Vertical {
                at: a1,
                start: s1,
                end: e1,
            },
            SharedBoundary::Vertical {
                at: a2,
                start: s2,
                end: e2,
            },
        )
        | (
            SharedBoundary::Horizontal {
                at: a1,
                start: s1,
                end: e1,
            },
            SharedBoundary::Horizontal {
                at: a2,
                start: s2,
                end: e2,
            },
        ) => {
            (a1 - a2).abs() <= tolerance
                && (s1 - s2).abs() <= tolerance
                && (e1 - e2).abs() <= tolerance
        }
        _ => false,
    }
}

/// Find every shared edge between zones (design spec §2b).
///
/// A vertical boundary exists at `x` when at least one zone's right edge
/// (`x + w`) and at least one other zone's left edge (`x`) are within
/// `tolerance` of `x`; its span covers the y-range of all touching zones.
/// Horizontal boundaries are the analogous case for top/bottom edges.
pub fn find_shared_boundaries(zones: &[Zone], tolerance: f32) -> Vec<SharedBoundary> {
    let mut found: Vec<SharedBoundary> = Vec::new();

    for z in zones {
        // Vertical candidates: this zone's left and right edges.
        for at in [z.x, z.x + z.w] {
            let before: Vec<&Zone> = zones
                .iter()
                .filter(|o| ((o.x + o.w) - at).abs() <= tolerance)
                .collect();
            let after: Vec<&Zone> = zones
                .iter()
                .filter(|o| (o.x - at).abs() <= tolerance)
                .collect();
            if before.is_empty() || after.is_empty() {
                continue;
            }
            let start = before
                .iter()
                .chain(after.iter())
                .map(|o| o.y)
                .fold(f32::INFINITY, f32::min);
            let end = before
                .iter()
                .chain(after.iter())
                .map(|o| o.y + o.h)
                .fold(f32::NEG_INFINITY, f32::max);
            let boundary = SharedBoundary::Vertical { at, start, end };
            if !found.iter().any(|e| same_boundary(e, &boundary, tolerance)) {
                found.push(boundary);
            }
        }

        // Horizontal candidates: this zone's top and bottom edges.
        for at in [z.y, z.y + z.h] {
            let above: Vec<&Zone> = zones
                .iter()
                .filter(|o| ((o.y + o.h) - at).abs() <= tolerance)
                .collect();
            let below: Vec<&Zone> = zones
                .iter()
                .filter(|o| (o.y - at).abs() <= tolerance)
                .collect();
            if above.is_empty() || below.is_empty() {
                continue;
            }
            let start = above
                .iter()
                .chain(below.iter())
                .map(|o| o.x)
                .fold(f32::INFINITY, f32::min);
            let end = above
                .iter()
                .chain(below.iter())
                .map(|o| o.x + o.w)
                .fold(f32::NEG_INFINITY, f32::max);
            let boundary = SharedBoundary::Horizontal { at, start, end };
            if !found.iter().any(|e| same_boundary(e, &boundary, tolerance)) {
                found.push(boundary);
            }
        }
    }

    found
}

/// CamelCase alias matching the name used in the design spec (`design-v3.html` §2b).
#[allow(non_snake_case)]
pub fn findSharedBoundaries(zones: &[Zone], tolerance: f32) -> Vec<SharedBoundary> {
    find_shared_boundaries(zones, tolerance)
}

/// Compute the invisible DWM border widths from a Win32 window rect and the
/// DWM extended-frame-bounds rect. Each component is clamped to be non-negative.
///
/// Returns `(left, top, right, bottom)` in pixels.
pub fn border_offsets(win: Rect, dwm: Rect) -> (i32, i32, i32, i32) {
    (
        (dwm.x - win.x).max(0),
        (dwm.y - win.y).max(0),
        ((win.x + win.w) - (dwm.x + dwm.w)).max(0),
        ((win.y + win.h) - (dwm.y + dwm.h)).max(0),
    )
}

/// Expand a target zone rect by the invisible borders so that the *visible*
/// frame lands exactly on the zone. This is the arithmetic `move_window` uses.
pub fn compensate_rect(zone: Rect, borders: (i32, i32, i32, i32)) -> Rect {
    let (left, top, right, bottom) = borders;
    Rect {
        x: zone.x - left,
        y: zone.y - top,
        w: zone.w + left + right,
        h: zone.h + top + bottom,
    }
}

/// Per-edge correction that moves a landed visible frame onto the zone:
/// `(dx, dy, dw, dh)` = zone − visible for each component. Adding the
/// result to the outer target rect delta-corrects the next placement.
/// Pure arithmetic — safe for any rects, including the minimized-window
/// sentinel frame (160×28 at −32000,−32000) and negative coordinates.
pub fn mover_delta(zone: Rect, visible: Rect) -> (i32, i32, i32, i32) {
    (
        zone.x - visible.x,
        zone.y - visible.y,
        zone.w - visible.w,
        zone.h - visible.h,
    )
}

/// A single keyboard injection instruction, decoupled from Win32 so it can be
/// unit-tested. `send_text`/`send_keys` in `engine.rs` turn these into SendInput.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    /// Inject a UTF-16 code unit via KEYEVENTF_UNICODE (text, layout-independent).
    Unicode(u16),
    /// Tap a virtual-key code (special keys like ENTER/F5).
    Vk(u16),
    /// Press modifier VK, tap key VK, release modifier (e.g. Ctrl+T).
    Chord(u16, u16),
}

/// Map arbitrary text to Unicode key events (one per UTF-16 code unit).
/// Unlike the old ASCII-as-VK approach this preserves case, punctuation and
/// non-ASCII characters and is independent of the keyboard layout.
pub fn text_to_events(text: &str) -> Vec<KeyEvent> {
    text.encode_utf16().map(KeyEvent::Unicode).collect()
}

/// Map an AHK-style token string to key events.
/// Recognised tokens: ^t, ^l, {ENTER}, {F5}, and generic ^X (X an ASCII letter/digit).
/// Unrecognised tokens are ignored (preserving the old parser's behavior).
pub fn keys_to_events(keys: &str) -> Vec<KeyEvent> {
    const VK_CONTROL: u16 = 0x11;
    const VK_RETURN: u16 = 0x0D;
    const VK_F5: u16 = 0x74;
    keys.split_whitespace()
        .filter_map(|token| match token {
            "^t" => Some(KeyEvent::Chord(VK_CONTROL, b'T' as u16)),
            "^l" => Some(KeyEvent::Chord(VK_CONTROL, b'L' as u16)),
            "{ENTER}" => Some(KeyEvent::Vk(VK_RETURN)),
            "{F5}" => Some(KeyEvent::Vk(VK_F5)),
            _ if token.starts_with('^') && token.chars().count() == 2 => token
                .chars()
                .nth(1)
                .and_then(|c| {
                    // Only letters/digits are valid generic chord keys. Punctuation
                    // would map to an unrelated VK (e.g. '!' -> VK_PRIOR).
                    if c.is_ascii_alphanumeric() {
                        Some(c.to_ascii_uppercase() as u16)
                    } else {
                        None
                    }
                })
                .map(|vk| KeyEvent::Chord(VK_CONTROL, vk)),
            _ => None,
        })
        .collect()
}

/// Choose the executable to launch: the stored full path when present,
/// otherwise the exe name (resolved via PATH). AHK parity (§2c).
///
/// Only called for zones WITHOUT a launcher script. When `launcher_path` is set,
/// the script is always executed and this function is never consulted — the EXE
/// is used solely for strict window matching. See `engine::execute_launcher_zone`.
pub fn launch_target(zone: &Zone) -> &str {
    if zone.path.trim().is_empty() {
        &zone.exe
    } else {
        &zone.path
    }
}

/// What a zone actually launches. The launcher script ALWAYS wins: there is no
/// code path that substitutes `Zone.exe`/`Zone.path` when `launcher_path` is
/// set. Kept pure so the core guarantee is pinned down by a test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchSpec<'a> {
    /// Execute this `.bat`/`.cmd` via `cmd.exe /c` in a Job Object.
    Script(&'a str),
    /// Legacy behavior: launch the configured EXE (path or exe name).
    Exe(&'a str),
}

/// Choose the launch target with the launcher-first precedence.
pub fn launch_spec(zone: &Zone) -> LaunchSpec<'_> {
    let launcher = zone.launcher_path.trim();
    if !launcher.is_empty() {
        LaunchSpec::Script(launcher)
    } else {
        LaunchSpec::Exe(launch_target(zone))
    }
}

/* ===================== BAT/CMD launcher (pure helpers) ===================== */

/// CMD metacharacters that must never appear in a launcher path. We reject them
/// instead of trying to escape them: quoting a path containing these would let
/// the script name alter the command line's meaning.
pub const CMD_METACHARACTERS: [char; 7] = ['%', '!', '&', '|', '^', '<', '>'];

/// Why a launcher script path was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptPathError {
    Empty,
    BadExtension,
    Metacharacter(char),
    /// A double quote (breaks `cmd.exe /c "<script>"` quoting) or a control
    /// character (can inject/terminate the command line).
    UnsafeCharacter(char),
}

impl ScriptPathError {
    /// Human-readable reason, safe to show in an outcome message.
    pub fn message(self) -> String {
        match self {
            Self::Empty => "path is empty".to_string(),
            Self::BadExtension => "path must end in .bat or .cmd".to_string(),
            Self::Metacharacter(c) => format!("path contains CMD metacharacter '{c}'"),
            // Never embed a raw control character in a UI message.
            Self::UnsafeCharacter('"') => "path contains a double quote".to_string(),
            Self::UnsafeCharacter(c) => {
                format!("path contains control character U+{:04X}", c as u32)
            }
        }
    }
}

/// Whether a character is unsafe in a quoted `cmd.exe /c "<script>"` argument.
/// The original CMD metacharacter list is kept intact; `"` would close the
/// quote early and control characters can terminate or inject a command line.
fn is_unsafe_path_char(c: char) -> bool {
    CMD_METACHARACTERS.contains(&c) || c == '"' || c.is_control()
}

/// Validate a launcher script path without touching the filesystem:
/// non-empty, `.bat`/`.cmd` extension, and no CMD metacharacters, quotes or
/// control characters.
pub fn validate_script_path(path: &str) -> Result<(), ScriptPathError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(ScriptPathError::Empty);
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.ends_with(".bat") && !lower.ends_with(".cmd") {
        return Err(ScriptPathError::BadExtension);
    }
    if let Some(c) = trimmed.chars().find(|&c| is_unsafe_path_char(c)) {
        if CMD_METACHARACTERS.contains(&c) {
            return Err(ScriptPathError::Metacharacter(c));
        }
        return Err(ScriptPathError::UnsafeCharacter(c));
    }
    Ok(())
}

/// Whether a resolved `ComSpec` value names the command interpreter. Only the
/// basename is compared (case-insensitively); existence is checked by the Win32
/// layer. An arbitrary env var value is never trusted blindly.
pub fn is_cmd_executable(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or("");
    name.eq_ignore_ascii_case("cmd.exe")
}

/// Whether a window class is the console window class. Console windows are
/// never eligible for arrangement — the visible cmd.exe console is a new
/// top-level window and must be excluded from job attribution.
pub fn is_console_class(class: &str) -> bool {
    class.eq_ignore_ascii_case("ConsoleWindowClass")
}

/// Whether a process image path is `conhost.exe` (the console host). Its window
/// is excluded alongside the console class and the spawned cmd.exe PID.
pub fn is_conhost_path(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or("");
    name.eq_ignore_ascii_case("conhost.exe")
}

/// A top-level window candidate for launcher attribution. `hwnd` is the raw
/// Win32 handle value kept as an opaque integer so this type stays testable
/// without Win32. `pid`, `class`, `process_path` and `title` are the facts used
/// to decide whether the window belongs to the script's process tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    pub process_path: String,
    pub title: String,
    /// Outer window rectangle in screen pixels (F3), populated via
    /// `GetWindowRect` at enumeration time. Additive: existing consumers
    /// that ignore it are unaffected.
    pub rect: Rect,
}

/// HWNDs (in enumeration/Z-order) whose window belongs to `zone` (F3):
/// the window centre lies inside the zone, OR more than half of the
/// window's area intersects the zone. The intersection ratio is only
/// computed when the window area is positive (zero-area guard, §12);
/// the centre test still applies to zero-area windows. Enumeration
/// order is preserved so cycling follows Z-order.
pub fn zone_stack_order(windows: &[(isize, Rect)], zone: Rect) -> Vec<isize> {
    windows
        .iter()
        .filter(|(_, r)| {
            let cx = r.x + r.w / 2;
            let cy = r.y + r.h / 2;
            if cx >= zone.x && cx < zone.x + zone.w && cy >= zone.y && cy < zone.y + zone.h {
                return true;
            }
            let area = r.w as i64 * r.h as i64;
            if area <= 0 {
                return false;
            }
            let ix = (r.x + r.w).min(zone.x + zone.w) - r.x.max(zone.x);
            let iy = (r.y + r.h).min(zone.y + zone.h) - r.y.max(zone.y);
            if ix <= 0 || iy <= 0 {
                return false;
            }
            let intersection = ix as i64 * iy as i64;
            // Strictly more than half: 2 * intersection > area.
            2 * intersection > area
        })
        .map(|(hwnd, _)| *hwnd)
        .collect()
}

/// Filter enumerated windows down to the authoritative job process tree.
///
/// `job_pids` is the set returned by `QueryInformationJobObject(
/// JobObjectBasicProcessIdList)` — the complete process tree, not a name/title/
/// parent-PID guess. The spawned `cmd_pid`, `conhost.exe` and console-class
/// windows are excluded because they are the launcher's own UI, not the app.
///
/// This is pure so the attribution rule can be tested with an injected
/// PID→windows map without spawning a real process.
pub fn filter_job_windows(
    windows: &[CandidateWindow],
    job_pids: &[u32],
    cmd_pid: u32,
) -> Vec<CandidateWindow> {
    windows
        .iter()
        .filter(|w| {
            job_pids.contains(&w.pid)
                && w.pid != cmd_pid
                && !is_console_class(&w.class)
                && !is_conhost_path(&w.process_path)
        })
        .cloned()
        .collect()
}

/// Outcome of job-window attribution. Kept pure so the "one / many / none"
/// decision is testable without Win32.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttributionDecision {
    /// Exactly one app window — arrange it.
    Single(CandidateWindow),
    /// More than one app window — report details, never guess.
    Ambiguous(Vec<CandidateWindow>),
    /// No app window — fall back to an explicit EXE override or report failure.
    None,
}

/// Decide from the filtered window set. Deduplicates by HWND so a window seen
/// twice in one enumeration cannot create a false ambiguity.
pub fn decide_attribution(windows: Vec<CandidateWindow>) -> AttributionDecision {
    let mut unique: Vec<CandidateWindow> = Vec::new();
    for w in windows {
        if !unique.iter().any(|u| u.hwnd == w.hwnd) {
            unique.push(w);
        }
    }
    match unique.len() {
        0 => AttributionDecision::None,
        1 => AttributionDecision::Single(unique.into_iter().next().expect("len == 1")),
        _ => AttributionDecision::Ambiguous(unique),
    }
}

/// Human-readable details for an ambiguous attribution, included in the
/// outcome message so the user can see which windows were found.
pub fn describe_windows(windows: &[CandidateWindow]) -> String {
    windows
        .iter()
        .map(|w| {
            format!(
                "{} (pid {}, class {}, path {})",
                if w.title.is_empty() {
                    "<untitled>"
                } else {
                    &w.title
                },
                w.pid,
                w.class,
                if w.process_path.is_empty() {
                    "<unknown>"
                } else {
                    &w.process_path
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Return groups of zone ids in `profile` with ambiguous duplicate assignments.
///
/// Zones are first grouped by case-insensitive exe name (the window matcher's
/// primary identity). Within an exe group, two zones with distinct non-empty
/// full paths are *not* duplicates — exact path matching resolves them to
/// different windows. A group is ambiguous only when at least one zone has no
/// path (it can fall back to the first exe-name match and collide with any
/// other zone in the group) or when multiple zones share the same path.
///
/// Used to warn about ambiguous assignments; changes no runtime behavior.
pub fn duplicate_app_assignments(profile: &Profile) -> Vec<(String, Vec<i32>)> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut by_exe: BTreeMap<String, Vec<&Zone>> = BTreeMap::new();
    for z in &profile.zones {
        if z.exe.trim().is_empty() {
            continue;
        }
        by_exe
            .entry(z.exe.trim().to_lowercase())
            .or_default()
            .push(z);
    }
    let mut out = Vec::new();
    for (exe, zones) in by_exe {
        if zones.len() < 2 {
            continue;
        }
        let mut paths = BTreeSet::new();
        let mut has_exe_only = false;
        for z in &zones {
            if z.path.trim().is_empty() {
                has_exe_only = true;
            } else {
                paths.insert(z.path.trim().replace('/', "\\").to_lowercase());
            }
        }
        // Distinct full paths with no exe-only zone resolve to different
        // windows — not a duplicate. Otherwise the whole exe group is ambiguous.
        if !has_exe_only && paths.len() > 1 {
            continue;
        }
        out.push((exe, zones.iter().map(|z| z.id).collect()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(id: i32, x: f32, y: f32, w: f32, h: f32) -> Zone {
        Zone::new(id, "", "", x, y, w, h)
    }

    fn zone_gap(id: i32, x: f32, y: f32, w: f32, h: f32, gap: i32) -> Zone {
        let mut z = zone(id, x, y, w, h);
        z.gap = gap;
        z
    }

    #[test]
    fn zone_pixels_applies_gap_symmetrically() {
        let area = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let left = zone_pixels(&zone_gap(1, 0.0, 0.0, 50.0, 100.0, 10), area);
        let right = zone_pixels(&zone_gap(2, 50.0, 0.0, 50.0, 100.0, 10), area);
        assert_eq!(
            left,
            Rect {
                x: 10,
                y: 10,
                w: 485,
                h: 780
            }
        );
        assert_eq!(
            right,
            Rect {
                x: 505,
                y: 10,
                w: 485,
                h: 780
            }
        );
        // The gap between the two zones is exactly 10 px (495 -> 505).
        assert_eq!(left.x + left.w + 10, right.x);
    }

    #[test]
    fn zone_pixels_mixed_per_zone_gaps_interior_space_is_sum_of_halves() {
        // Adjacent zones with different gaps: interior space = half of each
        // zone's gap. Left gap 8 (half 4 on its right/interior edge), right
        // gap 0 (half 0 on its left/interior edge) => 4px at 3840w.
        let area = Rect {
            x: 0,
            y: 0,
            w: 3840,
            h: 2160,
        };
        let left = zone_pixels(&zone_gap(1, 0.0, 0.0, 50.0, 100.0, 8), area);
        let right = zone_pixels(&zone_gap(2, 50.0, 0.0, 50.0, 100.0, 0), area);
        assert_eq!(right.x - (left.x + left.w), 4, "interior space = 4 + 0");
        // Outer edges: left zone full gap 8 at x=0 edge; right zone gap 0
        // at the right work-area edge.
        assert_eq!(left.x, 8);
        assert_eq!(right.x + right.w, 3840);
        // compute_zones uses each zone's own gap too.
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![
                zone_gap(1, 0.0, 0.0, 50.0, 100.0, 8),
                zone_gap(2, 50.0, 0.0, 50.0, 100.0, 0),
            ],
        };
        let computed = compute_zones(&profile, area);
        assert_eq!(computed[0].1, left);
        assert_eq!(computed[1].1, right);
    }

    #[test]
    fn zone_pixels_clamps_to_minimum_size() {
        let area = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let tiny = zone_pixels(&zone(1, 0.0, 0.0, 1.0, 1.0), area);
        assert_eq!(tiny.w, 100);
        assert_eq!(tiny.h, 100);
    }

    #[test]
    fn zone_pixels_respects_area_offset() {
        let area = Rect {
            x: 100,
            y: 50,
            w: 1000,
            h: 800,
        };
        let r = zone_pixels(&zone(1, 0.0, 0.0, 100.0, 100.0), area);
        assert_eq!(
            r,
            Rect {
                x: 100,
                y: 50,
                w: 1000,
                h: 800
            }
        );
    }

    #[test]
    fn compute_zones_preserves_ids_and_order() {
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![
                zone(7, 0.0, 0.0, 50.0, 100.0),
                zone(3, 50.0, 0.0, 50.0, 100.0),
            ],
        };
        let area = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let computed = compute_zones(&profile, area);
        assert_eq!(computed.len(), 2);
        assert_eq!(computed[0].0, 7);
        assert_eq!(computed[1].0, 3);
        assert_eq!(computed[0].1, zone_pixels(&profile.zones[0], area));
        assert_eq!(zone_by_id(&computed, 3), Some(computed[1].1));
        assert_eq!(zone_by_id(&computed, 99), None);
    }

    #[test]
    fn zone_at_finds_containing_zone() {
        let zones = vec![
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            ),
            (
                2,
                Rect {
                    x: 100,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            ),
        ];
        assert_eq!(zone_at(&zones, 50, 50), Some(1));
        assert_eq!(zone_at(&zones, 150, 50), Some(2));
        // The shared edge belongs to the right-hand zone (half-open intervals).
        assert_eq!(zone_at(&zones, 100, 50), Some(2));
        assert_eq!(zone_at(&zones, 500, 500), None);
    }

    #[test]
    fn zones_span_union_is_bounding_box() {
        let a = Rect {
            x: 0,
            y: 10,
            w: 100,
            h: 50,
        };
        let b = Rect {
            x: 100,
            y: 0,
            w: 80,
            h: 120,
        };
        // Adjacent zones: union spans both, order-independent.
        let expected = Rect {
            x: 0,
            y: 0,
            w: 180,
            h: 120,
        };
        assert_eq!(zones_span_union(a, b), expected);
        assert_eq!(zones_span_union(b, a), expected);
        // Disjoint zones: the gap is included in the bounding box.
        let c = Rect {
            x: 300,
            y: 200,
            w: 50,
            h: 50,
        };
        assert_eq!(
            zones_span_union(a, c),
            Rect {
                x: 0,
                y: 10,
                w: 350,
                h: 240
            }
        );
        // Nested and identical rects collapse to the outer rect.
        let inner = Rect {
            x: 10,
            y: 20,
            w: 10,
            h: 10,
        };
        assert_eq!(zones_span_union(a, inner), a);
        assert_eq!(zones_span_union(a, a), a);
        // Negative origins (secondary monitor) work.
        let neg = Rect {
            x: -200,
            y: -50,
            w: 100,
            h: 100,
        };
        assert_eq!(
            zones_span_union(neg, a),
            Rect {
                x: -200,
                y: -50,
                w: 300,
                h: 110
            }
        );
    }

    #[test]
    fn find_shared_boundaries_detects_vertical_divider() {
        let zones = vec![
            zone(1, 0.0, 0.0, 50.0, 100.0),
            zone(2, 50.0, 0.0, 50.0, 100.0),
        ];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        assert_eq!(boundaries.len(), 1);
        assert_eq!(
            boundaries[0],
            SharedBoundary::Vertical {
                at: 50.0,
                start: 0.0,
                end: 100.0
            }
        );
    }

    #[test]
    fn find_shared_boundaries_detects_grid_dividers() {
        let zones = vec![
            zone(1, 0.0, 0.0, 50.0, 50.0),
            zone(2, 50.0, 0.0, 50.0, 50.0),
            zone(3, 0.0, 50.0, 50.0, 50.0),
            zone(4, 50.0, 50.0, 50.0, 50.0),
        ];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        assert_eq!(boundaries.len(), 2);
        assert!(boundaries.contains(&SharedBoundary::Vertical {
            at: 50.0,
            start: 0.0,
            end: 100.0
        }));
        assert!(boundaries.contains(&SharedBoundary::Horizontal {
            at: 50.0,
            start: 0.0,
            end: 100.0
        }));
    }

    #[test]
    fn find_shared_boundaries_tolerates_small_gaps() {
        let zones = vec![
            zone(1, 0.0, 0.0, 49.5, 100.0),
            zone(2, 50.0, 0.0, 50.0, 100.0),
        ];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        assert_eq!(boundaries.len(), 1);
        assert_eq!(boundaries[0].position(), 49.5);
        assert_eq!(boundaries[0].span(), (0.0, 100.0));
    }

    #[test]
    fn snapping_uses_25_50_75_guides() {
        assert_eq!(snap_to_default_points(24.2, 1.5), 25.0);
        assert_eq!(snap_to_default_points(51.0, 1.5), 50.0);
        assert_eq!(snap_to_default_points(74.0, 1.5), 75.0);
        assert_eq!(snap_to_default_points(40.0, 1.5), 40.0);
        assert_eq!(snap_to_default_points(50.0, 0.0), 50.0);
    }

    #[test]
    fn percent_and_pixel_conversion_round_trip() {
        assert_eq!(percent_to_pixel(25.0, 1920), 480);
        assert_eq!(percent_to_pixel(33.333, 1000), 333);
        assert_eq!(pixel_to_percent(480, 1920), 25.0);
        assert_eq!(pixel_to_percent(0, 0), 0.0);
    }

    #[test]
    fn dwm_border_offsets_and_compensation() {
        let win = Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        };
        let dwm = Rect {
            x: 104,
            y: 103,
            w: 792,
            h: 594,
        };
        let borders = border_offsets(win, dwm);
        assert_eq!(borders, (4, 3, 4, 3));
        let target = compensate_rect(
            Rect {
                x: 200,
                y: 150,
                w: 400,
                h: 300,
            },
            borders,
        );
        assert_eq!(
            target,
            Rect {
                x: 196,
                y: 147,
                w: 408,
                h: 306
            }
        );
    }

    #[test]
    fn dwm_border_offsets_clamp_negative_values() {
        let win = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let dwm = Rect {
            x: -5,
            y: -5,
            w: 110,
            h: 110,
        };
        assert_eq!(border_offsets(win, dwm), (0, 0, 0, 0));
    }

    #[test]
    fn mover_delta_table() {
        let zone = Rect {
            x: 100,
            y: 100,
            w: 400,
            h: 300,
        };
        // Exact frame needs no correction.
        assert_eq!(mover_delta(zone, zone), (0, 0, 0, 0));
        // Per-edge drift.
        assert_eq!(
            mover_delta(
                zone,
                Rect {
                    x: 90,
                    y: 110,
                    w: 380,
                    h: 320,
                },
            ),
            (10, -10, 20, -20)
        );
        // Minimized sentinel visible frame (160x28 at -32000,-32000):
        // delta computed without panic.
        assert_eq!(
            mover_delta(
                Rect {
                    x: 300,
                    y: 250,
                    w: 500,
                    h: 400,
                },
                Rect {
                    x: -32000,
                    y: -32000,
                    w: 160,
                    h: 28,
                },
            ),
            (32300, 32250, 340, 372)
        );
        // Negative coordinates.
        assert_eq!(
            mover_delta(
                Rect {
                    x: -500,
                    y: -400,
                    w: 300,
                    h: 200,
                },
                Rect {
                    x: -480,
                    y: -420,
                    w: 280,
                    h: 220,
                },
            ),
            (-20, 20, 20, -20)
        );
    }

    #[test]
    fn nearest_zone_in_direction_moves_across_a_2x2_grid() {
        let zones = vec![
            zone(1, 0.0, 0.0, 50.0, 50.0),   // top-left
            zone(2, 50.0, 0.0, 50.0, 50.0),  // top-right
            zone(3, 0.0, 50.0, 50.0, 50.0),  // bottom-left
            zone(4, 50.0, 50.0, 50.0, 50.0), // bottom-right
        ];
        assert_eq!(nearest_zone_in_direction(&zones, 0, 1, 0), Some(1)); // right
        assert_eq!(nearest_zone_in_direction(&zones, 1, -1, 0), Some(0)); // left
        assert_eq!(nearest_zone_in_direction(&zones, 0, 0, 1), Some(2)); // down
        assert_eq!(nearest_zone_in_direction(&zones, 2, 0, -1), Some(0)); // up
    }

    #[test]
    fn nearest_zone_in_direction_respects_edges_and_zero_direction() {
        let zones = vec![
            zone(1, 0.0, 0.0, 50.0, 100.0),
            zone(2, 50.0, 0.0, 50.0, 100.0),
        ];
        // No zone to the left of the first one, nor above/below either one.
        assert_eq!(nearest_zone_in_direction(&zones, 0, -1, 0), None);
        assert_eq!(nearest_zone_in_direction(&zones, 1, 1, 0), None);
        assert_eq!(nearest_zone_in_direction(&zones, 0, 0, -1), None);
        assert_eq!(nearest_zone_in_direction(&zones, 0, 0, 0), None);
    }

    #[test]
    fn nearest_zone_in_direction_picks_closest_of_several() {
        // Left half plus two right-hand quarters: moving right from the left
        // zone should land on the nearer (upper) quarter.
        let zones = vec![
            zone(1, 0.0, 0.0, 50.0, 100.0),
            zone(2, 50.0, 0.0, 50.0, 50.0),
            zone(3, 50.0, 50.0, 50.0, 50.0),
        ];
        assert_eq!(nearest_zone_in_direction(&zones, 0, 1, 0), Some(1));
    }

    // --- WS-A regression tests ---

    #[test]
    fn text_to_events_uses_unicode_not_ascii_as_vk() {
        // Lowercase 'a' (0x61) must be a Unicode code unit, never VK 0x61
        // (which is VK_NUMPAD1). This is the core of bug B1.
        assert_eq!(text_to_events("a"), vec![KeyEvent::Unicode(0x61)]);
        // Uppercase and punctuation are preserved as their code units.
        assert_eq!(
            text_to_events("A!"),
            vec![KeyEvent::Unicode(0x41), KeyEvent::Unicode(0x21)]
        );
    }

    #[test]
    fn text_to_events_preserves_non_ascii() {
        // Non-ASCII was silently dropped by the old `if c.is_ascii()` filter.
        let events = text_to_events("é中");
        assert_eq!(
            events,
            vec![KeyEvent::Unicode(0x00E9), KeyEvent::Unicode(0x4E2D)]
        );
    }

    #[test]
    fn keys_to_events_maps_lowercase_chord_to_uppercase_vk() {
        // `^a` must produce Ctrl+VK_A (0x41), not Ctrl+0x61. Bug B1 chord half.
        assert_eq!(keys_to_events("^a"), vec![KeyEvent::Chord(0x11, 0x41)]);
        assert_eq!(keys_to_events("^t"), vec![KeyEvent::Chord(0x11, 0x54)]);
        assert_eq!(keys_to_events("{ENTER}"), vec![KeyEvent::Vk(0x0D)]);
        assert_eq!(keys_to_events("{F5}"), vec![KeyEvent::Vk(0x74)]);
    }

    #[test]
    fn keys_to_events_ignores_unrecognised_tokens() {
        assert!(keys_to_events("not a token").is_empty());
        assert!(keys_to_events("^é").is_empty()); // non-ASCII chord ignored
    }

    #[test]
    fn keys_to_events_rejects_punctuation_chords() {
        // Doc says generic ^X is a letter/digit; punctuation must not become a
        // bogus VK ('!' = 0x21 is VK_PRIOR, '-' = 0x2D is VK_INSERT).
        assert!(keys_to_events("^!").is_empty());
        assert!(keys_to_events("^-").is_empty());
        // Digits remain valid.
        assert_eq!(
            keys_to_events("^1"),
            vec![KeyEvent::Chord(0x11, b'1' as u16)]
        );
    }

    #[test]
    fn launch_target_prefers_full_path_then_falls_back_to_exe() {
        let mut z = Zone::new(1, "", "app.exe", 0.0, 0.0, 50.0, 100.0);
        assert_eq!(launch_target(&z), "app.exe");
        z.path = r"C:\Program Files\Vendor\app.exe".into();
        assert_eq!(launch_target(&z), r"C:\Program Files\Vendor\app.exe");
        z.path = "   ".into(); // whitespace-only treated as empty
        assert_eq!(launch_target(&z), "app.exe");
    }

    // --- BAT/CMD launcher pure helpers ---

    #[test]
    fn launch_spec_always_prefers_the_script_over_the_exe() {
        let mut z = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
        z.path = r"C:\App\app.exe".into();
        // No launcher: legacy EXE behavior (full path wins).
        assert_eq!(launch_spec(&z), LaunchSpec::Exe(r"C:\App\app.exe"));

        // With a launcher: the script is the launch target even though both
        // exe and path are set. The EXE can never be substituted for it.
        z.launcher_path = r"C:\Scripts\run.bat".into();
        assert_eq!(launch_spec(&z), LaunchSpec::Script(r"C:\Scripts\run.bat"));

        // Whitespace-only launcher is treated as absent (legacy behavior).
        z.launcher_path = "   ".into();
        assert_eq!(launch_spec(&z), LaunchSpec::Exe(r"C:\App\app.exe"));
    }

    fn candidate(hwnd: isize, pid: u32, class: &str, path: &str) -> CandidateWindow {
        CandidateWindow {
            hwnd,
            pid,
            class: class.into(),
            process_path: path.into(),
            title: format!("window-{hwnd}"),
            rect: Rect::default(),
        }
    }

    #[test]
    fn validate_script_path_accepts_bat_and_cmd_case_insensitively() {
        assert!(validate_script_path(r"C:\Scripts\run.bat").is_ok());
        assert!(validate_script_path(r"C:\Scripts\RUN.CMD").is_ok());
        assert!(validate_script_path("  C:\\Scripts\\run.cmd  ").is_ok());
    }

    #[test]
    fn validate_script_path_rejects_empty_bad_extension_and_metacharacters() {
        assert_eq!(validate_script_path("   "), Err(ScriptPathError::Empty));
        assert_eq!(
            validate_script_path(r"C:\Scripts\run.exe"),
            Err(ScriptPathError::BadExtension)
        );
        for c in CMD_METACHARACTERS {
            let path = format!(r"C:\Scripts\run{c}me.bat");
            assert_eq!(
                validate_script_path(&path),
                Err(ScriptPathError::Metacharacter(c)),
                "metacharacter {c} must be rejected"
            );
        }
        // Every rejection carries a clear, non-empty message.
        assert!(!ScriptPathError::BadExtension.message().is_empty());
        assert!(ScriptPathError::Metacharacter('&').message().contains('&'));
    }

    #[test]
    fn validate_script_path_rejects_quotes_and_control_characters() {
        // A double quote would close the `cmd.exe /c "<script>"` quoting.
        let quoted = "C:\\Scripts\\run\"me.bat";
        assert_eq!(
            validate_script_path(quoted),
            Err(ScriptPathError::UnsafeCharacter('"'))
        );
        assert_eq!(
            ScriptPathError::UnsafeCharacter('"').message(),
            "path contains a double quote"
        );

        // Control characters can terminate or inject a command line. Test a
        // newline and a NUL; the message must not embed the raw control char.
        for c in ['\n', '\r', '\0', '\u{1b}'] {
            let path = format!("C:\\Scripts\\run{c}me.bat");
            assert_eq!(
                validate_script_path(&path),
                Err(ScriptPathError::UnsafeCharacter(c)),
                "control character U+{:04X} must be rejected",
                c as u32
            );
            let message = ScriptPathError::UnsafeCharacter(c).message();
            assert!(message.contains("control character"));
            assert!(
                !message.contains(c),
                "message must not embed a raw control char"
            );
        }
    }

    #[test]
    fn is_cmd_executable_checks_basename_only() {
        assert!(is_cmd_executable(r"C:\Windows\System32\cmd.exe"));
        assert!(is_cmd_executable(r"C:\Windows\System32\CMD.EXE"));
        assert!(is_cmd_executable("/usr/bin/cmd.exe"));
        assert!(!is_cmd_executable(r"C:\Windows\System32\cmd.exe.bak"));
        assert!(!is_cmd_executable(r"C:\Tools\notcmd.exe"));
        assert!(!is_cmd_executable(""));
    }

    #[test]
    fn console_and_conhost_are_recognized_case_insensitively() {
        assert!(is_console_class("ConsoleWindowClass"));
        assert!(is_console_class("consolewindowclass"));
        assert!(!is_console_class("Chrome_WidgetWin_1"));
        assert!(is_conhost_path(r"C:\Windows\System32\conhost.exe"));
        assert!(is_conhost_path(r"C:\Windows\System32\CONHOST.EXE"));
        assert!(!is_conhost_path(r"C:\Windows\System32\cmd.exe"));
    }

    #[test]
    fn filter_job_windows_keeps_only_job_pids_and_excludes_console() {
        let cmd_pid = 100;
        let windows = vec![
            candidate(1, 100, "ConsoleWindowClass", r"C:\Windows\System32\cmd.exe"), // cmd console
            candidate(
                2,
                101,
                "ConsoleWindowClass",
                r"C:\Windows\System32\conhost.exe",
            ), // conhost
            candidate(
                3,
                200,
                "Chrome_WidgetWin_1",
                r"C:\Program Files\App\app.exe",
            ), // app
            candidate(4, 999, "Chrome_WidgetWin_1", r"C:\Other\unrelated.exe"),      // unrelated
            candidate(
                5,
                201,
                "ConsoleWindowClass",
                r"C:\Program Files\App\app.exe",
            ), // app's console class
        ];
        let job_pids = [100, 101, 200, 201];
        let filtered = filter_job_windows(&windows, &job_pids, cmd_pid);
        // Only the real app window (hwnd 3) survives: cmd PID, conhost class,
        // unrelated PID and console-class windows are all excluded.
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].hwnd, 3);
        assert_eq!(filtered[0].pid, 200);
    }

    #[test]
    fn filter_job_windows_excludes_conhost_by_path_even_without_console_class() {
        let windows = vec![
            candidate(1, 101, "SomeOtherClass", r"C:\Windows\System32\conhost.exe"),
            candidate(2, 200, "AppClass", r"C:\App\app.exe"),
        ];
        let filtered = filter_job_windows(&windows, &[101, 200], 100);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].hwnd, 2);
    }

    #[test]
    fn filter_job_windows_keeps_iconic_candidate_with_minimized_rect() {
        // A script-launched window that starts minimized reaches attribution
        // via the allow-iconic enumeration with its minimized `GetWindowRect`
        // (sentinel position, small rect). Attribution decides on PID/class/
        // path only, never on the rect, so the candidate must survive
        // filtering and attribute as the single window.
        let mut iconic = candidate(7, 200, "AppClass", r"C:\App\app.exe");
        iconic.rect = Rect {
            x: -32000,
            y: -32000,
            w: 160,
            h: 28,
        };
        let windows = vec![
            iconic.clone(),
            candidate(8, 999, "AppClass", r"C:\Other\unrelated.exe"),
        ];
        let filtered = filter_job_windows(&windows, &[200], 100);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].hwnd, 7);
        assert_eq!(filtered[0].pid, 200);
        assert_eq!(filtered[0].rect, iconic.rect);
        assert_eq!(
            decide_attribution(filtered),
            AttributionDecision::Single(iconic)
        );
    }

    #[test]
    fn decide_attribution_handles_one_many_none_and_dedups() {
        let a = candidate(1, 200, "AppClass", r"C:\App\a.exe");
        let b = candidate(2, 201, "AppClass", r"C:\App\b.exe");
        assert_eq!(decide_attribution(vec![]), AttributionDecision::None);
        assert_eq!(
            decide_attribution(vec![a.clone()]),
            AttributionDecision::Single(a.clone())
        );
        // A duplicate HWND must not create a false ambiguity.
        assert_eq!(
            decide_attribution(vec![a.clone(), a.clone()]),
            AttributionDecision::Single(a.clone())
        );
        assert_eq!(
            decide_attribution(vec![a.clone(), b.clone()]),
            AttributionDecision::Ambiguous(vec![a, b])
        );
    }

    #[test]
    fn describe_windows_includes_pid_class_path_and_title() {
        let w = candidate(7, 200, "AppClass", r"C:\App\app.exe");
        let text = describe_windows(&[w]);
        assert!(text.contains("window-7"));
        assert!(text.contains("pid 200"));
        assert!(text.contains("AppClass"));
        assert!(text.contains(r"C:\App\app.exe"));
        let untitled = CandidateWindow {
            title: String::new(),
            ..candidate(8, 201, "C", "")
        };
        let text = describe_windows(&[untitled]);
        assert!(text.contains("<untitled>"));
        assert!(text.contains("<unknown>"));
    }

    // --- F3: zone stack membership/order (pure) ---

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn zone_stack_order_centre_inside_and_order_preserved() {
        let zone = rect(0, 0, 100, 100);
        let windows = vec![
            (30, rect(10, 10, 20, 20)),   // centre inside
            (10, rect(200, 200, 20, 20)), // outside entirely
            (20, rect(40, 40, 20, 20)),   // centre inside
        ];
        // Enumeration order preserved (not sorted by hwnd).
        assert_eq!(zone_stack_order(&windows, zone), vec![30, 20]);
        assert!(zone_stack_order(&[], zone).is_empty());
    }

    #[test]
    fn zone_stack_order_majority_overlap_and_strict_threshold() {
        let zone = rect(0, 0, 100, 100);
        // Mostly inside the zone (90% of its area): member.
        let windows = vec![(1, rect(10, 0, 100, 100))];
        assert_eq!(zone_stack_order(&windows, zone), vec![1]);
        // Exactly half inside (centre on the zone edge, excluded by the
        // half-open centre test) is NOT > 50%: excluded.
        let half = vec![(2, rect(50, 0, 100, 100))]; // 50x100 of 100x100 = 50%
        assert!(zone_stack_order(&half, zone).is_empty());
        // Less than half inside.
        let less = vec![(3, rect(80, 0, 100, 100))]; // 20%
        assert!(zone_stack_order(&less, zone).is_empty());
        // Large overlap but centre outside the zone: the overlapping
        // fraction is necessarily <= 50% (45% here), so excluded.
        let wide = vec![(4, rect(10, 0, 200, 100))];
        assert!(zone_stack_order(&wide, zone).is_empty());
    }

    #[test]
    fn zone_stack_order_zero_area_guard() {
        let zone = rect(0, 0, 100, 100);
        // Zero-area window whose point (centre) is inside: included by centre.
        let inside = vec![(1, rect(50, 50, 0, 0))];
        assert_eq!(zone_stack_order(&inside, zone), vec![1]);
        // Zero-area outside: no ratio computed, excluded (no div-by-zero).
        let outside = vec![(2, rect(500, 500, 0, 0))];
        assert!(zone_stack_order(&outside, zone).is_empty());
        // Zero-width but tall window straddling: area 0 -> centre only.
        let straddle = vec![(3, rect(50, -50, 0, 200))]; // centre (50,50) inside
        assert_eq!(zone_stack_order(&straddle, zone), vec![3]);
    }

    #[test]
    fn duplicate_app_assignments_groups_same_exe_and_path() {
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![
                Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0),
                Zone::new(2, "", "CHROME.EXE", 50.0, 0.0, 50.0, 100.0), // case-insensitive dup
                Zone::new(3, "", "code.exe", 0.0, 0.0, 50.0, 100.0),
            ],
        };
        let dups = duplicate_app_assignments(&profile);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].0, "chrome.exe");
        assert_eq!(dups[0].1, vec![1, 2]);
    }

    #[test]
    fn duplicate_app_assignments_empty_for_distinct_apps() {
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![
                Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0),
                Zone::new(2, "", "code.exe", 50.0, 0.0, 50.0, 100.0),
            ],
        };
        assert!(duplicate_app_assignments(&profile).is_empty());
    }

    #[test]
    fn duplicate_app_assignments_detects_mixed_path_and_exe_zones() {
        // One zone stores a full path, the other only the exe name: both refer
        // to the same app and must be grouped (the old path-keyed helper missed this).
        let mut with_path = Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
        with_path.path = r"C:\Program Files\Google\Chrome\chrome.exe".into();
        let exe_only = Zone::new(2, "", "chrome.exe", 50.0, 0.0, 50.0, 100.0);
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![with_path, exe_only],
        };
        let dups = duplicate_app_assignments(&profile);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].0, "chrome.exe");
        assert_eq!(dups[0].1, vec![1, 2]);
    }

    #[test]
    fn duplicate_app_assignments_ignores_distinct_installations() {
        // Two genuinely different installations sharing an exe name resolve to
        // different windows via exact path matching — no warning should fire.
        let mut a = Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
        a.path = r"C:\Program Files\Google\Chrome\chrome.exe".into();
        let mut b = Zone::new(2, "", "chrome.exe", 50.0, 0.0, 50.0, 100.0);
        b.path = r"D:\Portable\Chrome\chrome.exe".into();
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![a, b],
        };
        assert!(duplicate_app_assignments(&profile).is_empty());
    }

    #[test]
    fn duplicate_app_assignments_groups_identical_paths() {
        // Same path expressed with different case and separators is still a
        // duplicate (both zones resolve to the same window).
        let mut a = Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
        a.path = r"C:\Chrome\chrome.exe".into();
        let mut b = Zone::new(2, "", "chrome.exe", 50.0, 0.0, 50.0, 100.0);
        b.path = "c:/chrome/chrome.exe".into();
        let profile = Profile {
            name: "test".into(),
            hotkey: String::new(),
            zones: vec![a, b],
        };
        let dups = duplicate_app_assignments(&profile);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].1, vec![1, 2]);
    }

    #[test]
    fn window_matches_zone_size_and_centre_matrix() {
        let zones: Vec<(i32, Rect)> = vec![
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    w: 960,
                    h: 1040,
                },
            ),
            (
                2,
                Rect {
                    x: 960,
                    y: 0,
                    w: 960,
                    h: 1040,
                },
            ),
        ];
        // Exact zone size, centre inside the zone.
        assert!(window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1040
            },
            &zones
        ));
        // Within 2px on both axes still matches.
        assert!(window_matches_zone(
            Rect {
                x: 1,
                y: 2,
                w: 958,
                h: 1042
            },
            &zones
        ));
        assert!(window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 962,
                h: 1038
            },
            &zones
        ));
        // 3px off on either axis does not match.
        assert!(!window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 957,
                h: 1040
            },
            &zones
        ));
        assert!(!window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1043
            },
            &zones
        ));
        // Zone-sized but centre outside every zone (e.g. dragged off to
        // a second monitor): not snapped.
        assert!(!window_matches_zone(
            Rect {
                x: 2000,
                y: 0,
                w: 960,
                h: 1040
            },
            &zones
        ));
        // Centre inside the second zone with that zone's size matches.
        assert!(window_matches_zone(
            Rect {
                x: 968,
                y: 8,
                w: 960,
                h: 1040
            },
            &zones
        ));
        // Span-union snap: rect equals the bbox of both zones (F6).
        assert!(window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040
            },
            &zones
        ));
        // Near-miss union (20px narrower / shifted) does not match.
        assert!(!window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 1900,
                h: 1040
            },
            &zones
        ));
        assert!(!window_matches_zone(
            Rect {
                x: 10,
                y: 0,
                w: 1920,
                h: 1040
            },
            &zones
        ));
        // Degenerate rects and empty zone lists never match.
        assert!(!window_matches_zone(Rect::default(), &zones));
        assert!(!window_matches_zone(
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1040
            },
            &[]
        ));
    }
}
