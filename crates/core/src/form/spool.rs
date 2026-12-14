//! Upload spool directory management and client filename sanitisation.

use std::path::PathBuf;
use std::sync::RwLock;

/// Prefix given to every temporary file the framework writes for an upload.
pub const SPOOL_FILE_PREFIX: &str = "webx-upload-";

/// Longest filename [`sanitize_file_name`] will produce, in bytes.
const MAX_FILE_NAME_LEN: usize = 200;

static SPOOL_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Point spooling at `path` for callers that build `FormFileBuilder` directly.
///
/// The host does not call this: `Form:TempDir` is carried per host in
/// `BodyLimits::spool_dir` and passed explicitly by multipart parsing. When
/// unset, direct `FormFileBuilder` use spools to `webx-uploads` inside the
/// system temporary directory.
pub fn set_spool_root(path: impl Into<PathBuf>) {
    let mut guard = SPOOL_ROOT
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(path.into());
}

/// The directory used for spooled uploads.
pub fn spool_root() -> PathBuf {
    let guard = SPOOL_ROOT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(root) = guard.as_ref() {
        return root.clone();
    }
    std::env::temp_dir().join("webx-uploads")
}

/// Reduce a client-supplied filename to a safe basename.
///
/// The result never contains a path separator, never contains control
/// characters, and is never `.`/`..`, so it can be joined onto a directory
/// without escaping it. Windows-reserved characters are replaced with `_`.
///
/// Returns `"file"` when nothing usable is left.
pub fn sanitize_file_name(raw: &str) -> String {
    // Keep only the last path component, whichever separator was used.
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");

    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() {
            continue;
        }
        match ch {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => cleaned.push('_'),
            _ => cleaned.push(ch),
        }
    }

    let candidate = normalize_candidate(&cleaned);
    let truncated = truncate_preserving_extension(&candidate, MAX_FILE_NAME_LEN);
    // Truncation can expose a trailing dot/space (or Unicode whitespace that
    // `trim_end_matches(['.', ' '])` does not cover) at the cut boundary.
    // Normalising again keeps the result stable under a second sanitisation.
    let normalized = normalize_candidate(&truncated);
    if normalized.len() <= MAX_FILE_NAME_LEN {
        return normalized;
    }
    // A cut can expose a Windows-reserved stem (`NUL` + spaces before the
    // preserved extension), so the second normalisation prepends `_`. That
    // must not exceed the documented byte bound: reserve one byte and
    // normalise again (the prefixed result starts with `_` and cannot grow
    // again).
    normalize_candidate(&truncate_preserving_extension(
        &normalized,
        MAX_FILE_NAME_LEN - 1,
    ))
}

/// Apply the basename rules that must hold before *and* after truncation.
fn normalize_candidate(value: &str) -> String {
    // Windows rejects trailing dots and spaces; "." and ".." are traversal.
    // Trim trailing Unicode whitespace and trailing dots/spaces together:
    // removing a trailing dot can expose a whitespace character, and
    // `String::trim` removing whitespace can expose a dot. Trimming only
    // whitespace then only dots is not idempotent (for example
    // `"_\u{a0}.\u{a0}."`).
    let trimmed = value
        .trim()
        .trim_end_matches(|ch: char| ch.is_whitespace() || ch == '.');
    if trimmed.is_empty() {
        return "file".to_string();
    }
    if is_windows_reserved(trimmed) {
        // `CON`, `NUL`, `COM1`, ... resolve to devices even inside a directory.
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn is_windows_reserved(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9'))
}

fn truncate_preserving_extension(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    // Preserve a short extension so `SaveAs` still picks a sensible type.
    match name.rfind('.') {
        Some(idx) if idx > 0 && name.len() - idx <= 16 => {
            let ext = &name[idx..];
            let stem = truncate_chars(&name[..idx], max.saturating_sub(ext.len()));
            format!("{stem}{ext}")
        }
        _ => truncate_chars(name, max),
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
