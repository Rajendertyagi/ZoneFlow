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
