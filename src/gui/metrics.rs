//! Shared layout and canvas metrics.
//!
//! Colors and radii come from the theme (`ActiveTheme`, `CanvasTokens`);
//! only spacing/typography/size constants live here, so the same values are
//! used across views and survive DPI/resize changes as logical pixels.

// --- window & panes ---
pub const WINDOW_DEFAULT_W: f32 = 1280.0;
pub const WINDOW_DEFAULT_H: f32 = 800.0;
pub const WINDOW_MIN_W: f32 = 960.0;
pub const WINDOW_MIN_H: f32 = 600.0;

pub const SIDEBAR_W: f32 = 260.0;
pub const SIDEBAR_MIN_W: f32 = 200.0;
pub const SIDEBAR_MAX_W: f32 = 420.0;
pub const INSPECTOR_W: f32 = 320.0;
pub const INSPECTOR_MIN_W: f32 = 260.0;
pub const INSPECTOR_MAX_W: f32 = 520.0;
/// Below this window width the inspector auto-collapses (Task F8):
/// sidebar + centre must stay usable at the 960px minimum window.
pub const INSPECTOR_BREAKPOINT_W: f32 = 1008.0;
/// Minimum viable centre-canvas width when restoring persisted panel
/// widths on a narrow window (Task F8 clamp floor).
pub const CENTRE_MIN_W: f32 = 380.0;

pub const RATIO_INPUT_W: f32 = 56.0;
pub const HOTKEY_NAME_W: f32 = 160.0;
pub const SETTINGS_FIELD_W: f32 = 200.0;
pub const FORM_MAX_W: f32 = 720.0;
pub const FORM_LABEL_W: f32 = 180.0;
pub const FORM_NUMBER_W: f32 = 220.0;

// --- wizard ---
pub const WIZARD_MAX_W: f32 = 680.0;
pub const WIZARD_PREVIEW_W: f32 = 320.0;
pub const WIZARD_PREVIEW_H: f32 = 180.0;

// --- profile thumbnails ---
pub const PROFILE_THUMB_W: f32 = 40.0;
pub const PROFILE_THUMB_H: f32 = 26.0;

// --- Home profile card previews (monitor-proportioned, ~148x86) ---
pub const PROFILE_CARD_PREVIEW_W: f32 = 148.0;
pub const PROFILE_CARD_PREVIEW_H: f32 = 86.0;
/// Per-side visual inset for card-preview zone cells (logical px): the
/// gap between neighbouring cells reads as half on each side.
pub const PROFILE_CARD_PREVIEW_CELL_INSET: f32 = 1.5;
/// Minimum cell height for a centred zone number in the card preview.
pub const PROFILE_CARD_PREVIEW_LABEL_MIN_H: f32 = 14.0;
/// Dense-layout threshold for preview zone numbers: profiles with more
/// zones than this hide cell numbers entirely (digits would overlap).
pub const PROFILE_PREVIEW_MAX_NUMBERED_ZONES: usize = 8;

/// Active Workspace large preview width clamp (viewport-derived, 16:9).
pub const PROFILE_ACTIVE_PREVIEW_MIN_W: f32 = 260.0;
pub const PROFILE_ACTIVE_PREVIEW_MAX_W: f32 = 480.0;
/// Per-side visual inset for Active Workspace preview zone cells.
pub const PROFILE_ACTIVE_PREVIEW_CELL_INSET: f32 = 2.0;
/// Height cap for the Active Workspace assigned-apps scroll list.
pub const HOME_ACTIVE_APPS_MAX_H: f32 = 240.0;

// --- canvas typography & geometry (logical px) ---
pub const HAIRLINE: f32 = 1.0;
pub const ACCENT_BAR_H: f32 = 3.0;
pub const HANDLE_THICKNESS: f32 = 3.0;
pub const GRIP_LONG: f32 = 18.0;
pub const GRIP_SHORT: f32 = 6.0;
pub const TEXT_PAD: f32 = 4.0;
pub const BADGE_OFFSET_TOP: f32 = 4.0;
pub const BADGE_OFFSET_RIGHT: f32 = 4.0;
pub const LABEL_OFFSET_TOP: f32 = 6.0;
pub const INFO_OFFSET_BOTTOM: f32 = 16.0;
pub const SRC_OFFSET_TOP: f32 = 22.0;
pub const LABEL_INSET: f32 = 24.0;
pub const MIN_LABEL_W: f32 = 10.0;

pub const EMPTY_STATE_FONT: f32 = 13.0;
pub const LABEL_FONT: f32 = 12.0;
pub const BADGE_FONT: f32 = 11.0;
pub const INFO_FONT: f32 = 10.0;

pub const READOUT_H: f32 = 18.0;
pub const READOUT_GAP: f32 = 20.0;
pub const READOUT_PAD_X: f32 = 4.0;

pub const MENU_MIN_W: f32 = 180.0;
/// Apply-results panel height cap (Task 4.8): long outcome lists scroll
/// inside the panel instead of squeezing the canvas stage.
pub const APPLY_PANEL_MAX_H: f32 = 160.0;
pub const ZONE_LABEL_MIN_W: f32 = 40.0;
/// Smallest zone width that still gets the number badge (Task 4.8):
/// below the label thresholds the badge is the only zone text.
pub const ZONE_BADGE_MIN_W: f32 = 16.0;
pub const ZONE_LABEL_MIN_H: f32 = 24.0;
pub const ZONE_INFO_MIN_H: f32 = 44.0;

/// Fallback tint when the settings list is empty.
pub const DEFAULT_ZONE_TINT: &str = "#888888";
