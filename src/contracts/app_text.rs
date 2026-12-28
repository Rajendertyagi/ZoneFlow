//! Pure app-label and identity-key string helpers.

fn is_version_token(tok: &str) -> bool {
    let mut seen_digit = false;
    let mut seen_dot = false;
    for c in tok.chars() {
        if c.is_ascii_digit() {
            seen_digit = true;
        } else if c == '.' {
            seen_dot = true;
        } else {
            return false;
        }
    }
    seen_digit && (seen_dot || tok.len() >= 3)
}

fn strip_parentheticals(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

pub fn clean_label(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.len() >= 4 && s[s.len() - 4..].eq_ignore_ascii_case(".exe") {
        s.truncate(s.len() - 4);
    }
    let s = strip_parentheticals(&s);
    s.split_whitespace()
        .filter(|tok| !is_version_token(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalize a full path for dedup identity: trim, `/` -> `\`, lowercase.
/// Mirrors `engine::normalize_path` so the same installation is recognized
/// regardless of separator case or style.
pub(crate) fn dedup_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Canonical, stable identity for an app. Verified paths use a `path:` prefix
/// built from the normalized full path; pathless entries use an `exe:` prefix
/// built from the trimmed, lowercased exe name. The distinct prefixes guarantee
/// a pathless entry can never collide with a path-bearing one.
pub fn identity_key(exe: &str, path: &str) -> String {
    if path.trim().is_empty() {
        format!("exe:{}", exe.trim().to_lowercase())
    } else {
        format!("path:{}", dedup_path_key(path))
    }
}
