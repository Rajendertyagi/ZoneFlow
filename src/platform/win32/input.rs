//! Synthetic keyboard input helpers (macros and browser tab shortcuts).

use crate::core::engine_core::{keys_to_events, text_to_events, KeyEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, KEYEVENTF_UNICODE};

pub(super) fn send_keys(keys: &str) {
    // Pure token mapping lives in engine_core (unit-tested); this function only
    // turns the resulting KeyEvents into SendInput calls.
    for event in keys_to_events(keys) {
        inject_event(event);
    }
}

pub(super) fn send_text(text: &str) {
    // Unicode injection: preserves case, punctuation and non-ASCII, and is
    // independent of the keyboard layout. Replaces the broken ASCII-as-VK path.
    for event in text_to_events(text) {
        inject_event(event);
    }
}

pub(super) fn inject_event(event: KeyEvent) {
    match event {
        KeyEvent::Unicode(unit) => send_unicode(unit),
        KeyEvent::Vk(vk) => tap(vk),
        KeyEvent::Chord(mod_vk, key_vk) => chord(mod_vk, key_vk),
    }
}

/// Inject one UTF-16 code unit via KEYEVENTF_UNICODE (down + up).
pub(super) fn send_unicode(unit: u16) {
    // SAFETY: `input` is a local, correctly initialized keyboard INPUT with
    // wVk = 0 and wScan = the code unit; KEYEVENTF_UNICODE makes Windows read
    // wScan. The one-element slice is contiguous and lives for the call.
    unsafe {
        let size = std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32;
        let mut input = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        input.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(0);
        input.Anonymous.ki.wScan = unit;
        input.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE;
        if windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size) == 0 {
            tracing::warn!("SendInput failed to inject Unicode key-down");
        }
        input.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
        if windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size) == 0 {
            tracing::warn!("SendInput failed to inject Unicode key-up");
        }
    }
}

pub(super) fn tap(vk: u16) {
    // SAFETY: `input` is a local, correctly initialized `INPUT` with type
    // `INPUT_KEYBOARD` and a valid `wVk`. `&[input]` is a contiguous one-element
    // slice that lives for the call, and `size` is `size_of::<INPUT>()`, matching
    // what `SendInput` expects for `cbsize`.
    unsafe {
        let mut input = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        input.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(vk);
        let size = std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32;
        let sent = windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size);
        if sent == 0 {
            tracing::warn!("SendInput failed to inject key-down event");
        }
        input.Anonymous.ki.dwFlags = windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
        let sent = windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size);
        if sent == 0 {
            tracing::warn!("SendInput failed to inject key-up event");
        }
    }
}

pub(super) fn chord(mod_vk: u16, key_vk: u16) {
    // SAFETY: all four `INPUT` structs are local, correctly initialized keyboard
    // events; the slice `&[down, keydown, keyup, modup]` is contiguous and lives
    // for the call, and `size` is `size_of::<INPUT>()`. `SendInput` is called once
    // with a consistent array/size pair.
    unsafe {
        let size = std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32;
        let mut down = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        down.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(mod_vk);
        let mut keydown = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        keydown.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(key_vk);
        let mut keyup = keydown;
        keyup.Anonymous.ki.dwFlags = windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
        let mut modup = down;
        modup.Anonymous.ki.dwFlags = windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
        let sent = windows::Win32::UI::Input::KeyboardAndMouse::SendInput(
            &[down, keydown, keyup, modup],
            size,
        );
        if sent == 0 {
            tracing::warn!("SendInput failed to inject chord events");
        }
    }
}
