//! Enables Windows Terminal's taskbar bell for approvals, once, on first run.
//!
//! Windows Terminal's default `bellStyle` is `audible`, so a BEL is a beep but
//! not a taskbar flash. DuckWeed writes `"bellStyle": ["audible", "taskbar"]`
//! into `profiles.defaults` when it starts inside Windows Terminal, which is
//! what makes the tab/taskbar react when an approval is waiting.
//!
//! The edit is deliberately narrow:
//! - the whole file must be valid JSONC; malformed files are never touched;
//! - only `profiles.defaults`, never a specific profile;
//! - only when `bellStyle` is absent, so an explicit user choice is preserved;
//! - the new member is appended at the end of the object, so comments stay
//!   attached to the fields they describe;
//! - the file is edited textually and never reserialized;
//! - the original is backed up to `settings.json.duckweed.bak`.
//!
//! `DUCKWEED_WT_SETTINGS=off` (also `0`/`false`/`no`) disables the patch.

#[cfg(any(windows, test))]
use std::fs;
#[cfg(any(windows, test))]
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

/// The value inserted when the user has not chosen a bell style.
#[cfg(any(windows, test))]
const BELL_STYLE: &str = r#""bellStyle": ["audible", "taskbar"]"#;

/// Add the taskbar bell to Windows Terminal's defaults.
///
/// Returns true when at least one settings file was changed. Failures are
/// silent: a broken or read-only settings file must not stop DuckWeed.
#[cfg(windows)]
pub(super) fn ensure_taskbar_bell() -> bool {
    if !patch_enabled(
        std::env::var_os("WT_SESSION").is_some(),
        std::env::var("DUCKWEED_WT_SETTINGS").ok().as_deref(),
    ) {
        return false;
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return false;
    };
    let local = PathBuf::from(local);
    let candidates = [
        local.join("Packages/Microsoft.WindowsTerminal_8wekyb3d8bbwe/LocalState/settings.json"),
        local.join(
            "Packages/Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe/LocalState/settings.json",
        ),
        local.join("Packages/Microsoft.WindowsTerminalDev_8wekyb3d8bbwe/LocalState/settings.json"),
        local.join("Microsoft/Windows Terminal/settings.json"),
        local.join("Microsoft/Windows Terminal Preview/settings.json"),
    ];

    let mut patched = false;
    for path in candidates {
        if patch_file(&path) {
            patched = true;
        }
    }
    patched
}

/// Whether an automatic settings edit is allowed.
///
/// Only a Windows Terminal session does this, and `DUCKWEED_WT_SETTINGS=off`
/// (also `0`/`false`/`no`) opts out.
#[cfg(any(windows, test))]
fn patch_enabled(wt_session: bool, opt_out: Option<&str>) -> bool {
    if !wt_session {
        return false;
    }
    let opted_out = opt_out
        .map(|value| {
            let value = value.trim().to_ascii_lowercase();
            matches!(value.as_str(), "off" | "0" | "false" | "no")
        })
        .unwrap_or(false);
    !opted_out
}

/// Patch one settings file, backing it up first.
///
/// Returns false for a missing file, a file that cannot be read or backed up,
/// a file that is already configured, a malformed file, or a failed atomic
/// replace. The original is left untouched in every failure case.
#[cfg(any(windows, test))]
fn patch_file(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Some(updated) = imp::patch_settings(&text) else {
        return false;
    };
    // Keep the first pre-DuckWeed file. Re-running after the setting is
    // present is a no-op, so the backup is never rewritten.
    let backup = path.with_file_name("settings.json.duckweed.bak");
    if !backup.is_file() && fs::copy(path, &backup).is_err() {
        // Never edit a settings file we could not back up first.
        return false;
    }
    write_atomically(path, &updated)
}

#[cfg(any(windows, test))]
fn write_atomically(path: &Path, contents: &str) -> bool {
    let temp = path.with_file_name("settings.json.duckweed.tmp");
    if fs::write(&temp, contents).is_err() {
        let _ = fs::remove_file(&temp);
        return false;
    }
    match fs::rename(&temp, path) {
        Ok(()) => true,
        Err(_) => {
            let _ = fs::remove_file(&temp);
            false
        }
    }
}

/// JSONC-aware textual patch, kept platform-independent so it is unit-tested.
#[cfg(any(windows, test))]
mod imp {
    /// A JSONC nesting limit; real settings files are far below this.
    const MAX_DEPTH: usize = 128;

    /// Insert `bellStyle` into `profiles.defaults`, or add the `defaults`
    /// object when the profile block does not have one yet.
    ///
    /// Returns `None` for anything that is not a well-formed JSONC object with
    /// a `profiles` object, or when `defaults.bellStyle` is already present.
    pub(super) fn patch_settings(text: &str) -> Option<String> {
        if !valid_jsonc(text) {
            return None;
        }
        let root_start = root_start(text);
        let (root_open, root_close) = object_span(text, root_start)?;
        let profiles = value_start_of_key(text, root_open + 1, root_close, "profiles")?;
        let (profiles_open, profiles_close) = object_span(text, profiles)?;

        if let Some(defaults) =
            value_start_of_key(text, profiles_open + 1, profiles_close, "defaults")
        {
            let (defaults_open, defaults_close) = object_span(text, defaults)?;
            if value_start_of_key(text, defaults_open + 1, defaults_close, "bellStyle").is_some() {
                return None;
            }
            insert_entry(text, defaults_open, defaults_close, super::BELL_STYLE)
        } else {
            insert_entry(
                text,
                profiles_open,
                profiles_close,
                r#""defaults": { "bellStyle": ["audible", "taskbar"] }"#,
            )
        }
    }

    fn root_start(text: &str) -> usize {
        if text.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        }
    }

    /// Parse the whole document as JSONC with comments and trailing commas.
    fn valid_jsonc(text: &str) -> bool {
        let bytes = text.as_bytes();
        if unclosed_block_comment(bytes) {
            return false;
        }
        let Some(end) = parse_value(text, root_start(text), 0) else {
            return false;
        };
        skip_ws_comments(bytes, end, bytes.len()) == bytes.len()
    }

    /// A `/*` without its closing `*/` is not a comment the terminal parser
    /// would accept; treat the whole file as malformed instead of editing it.
    fn unclosed_block_comment(bytes: &[u8]) -> bool {
        let len = bytes.len();
        let mut i = 0;
        let mut in_string = false;
        while i < len {
            if in_string {
                match bytes[i] {
                    b'\\' => i += 2,
                    b'"' => {
                        in_string = false;
                        i += 1;
                    }
                    _ => i += 1,
                }
                continue;
            }
            match bytes[i] {
                b'"' => {
                    in_string = true;
                    i += 1;
                }
                b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                    i += 2;
                    while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                        i += 1;
                    }
                    if i + 1 >= len {
                        return true;
                    }
                    i += 2;
                }
                b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                    i += 2;
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        false
    }

    fn parse_value(text: &str, start: usize, depth: usize) -> Option<usize> {
        if depth > MAX_DEPTH {
            return None;
        }
        let bytes = text.as_bytes();
        let len = bytes.len();
        let i = skip_ws_comments(bytes, start, len);
        if i >= len {
            return None;
        }
        match bytes[i] {
            b'{' => parse_object(text, i, depth),
            b'[' => parse_array(text, i, depth),
            b'"' => string_end(bytes, i, len),
            b't' => parse_literal(text, i, "true"),
            b'f' => parse_literal(text, i, "false"),
            b'n' => parse_literal(text, i, "null"),
            b'-' | b'0'..=b'9' => parse_number(bytes, i),
            _ => None,
        }
    }

    fn parse_object(text: &str, open: usize, depth: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = skip_ws_comments(bytes, open + 1, len);
        if i < len && bytes[i] == b'}' {
            return Some(i + 1);
        }
        loop {
            i = skip_ws_comments(bytes, i, len);
            if i >= len || bytes[i] != b'"' {
                return None;
            }
            i = string_end(bytes, i, len)?;
            i = skip_ws_comments(bytes, i, len);
            if i >= len || bytes[i] != b':' {
                return None;
            }
            i = parse_value(text, i + 1, depth + 1)?;
            i = skip_ws_comments(bytes, i, len);
            if i >= len {
                return None;
            }
            match bytes[i] {
                b',' => {
                    i = skip_ws_comments(bytes, i + 1, len);
                    if i < len && bytes[i] == b'}' {
                        return Some(i + 1);
                    }
                }
                b'}' => return Some(i + 1),
                _ => return None,
            }
        }
    }

    fn parse_array(text: &str, open: usize, depth: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = skip_ws_comments(bytes, open + 1, len);
        if i < len && bytes[i] == b']' {
            return Some(i + 1);
        }
        loop {
            i = parse_value(text, i, depth + 1)?;
            i = skip_ws_comments(bytes, i, len);
            if i >= len {
                return None;
            }
            match bytes[i] {
                b',' => {
                    i = skip_ws_comments(bytes, i + 1, len);
                    if i < len && bytes[i] == b']' {
                        return Some(i + 1);
                    }
                }
                b']' => return Some(i + 1),
                _ => return None,
            }
        }
    }

    fn parse_literal(text: &str, start: usize, literal: &str) -> Option<usize> {
        text[start..]
            .starts_with(literal)
            .then_some(start + literal.len())
    }

    fn parse_number(bytes: &[u8], mut i: usize) -> Option<usize> {
        if bytes.get(i) == Some(&b'-') {
            i += 1;
        }
        match bytes.get(i).copied()? {
            b'0' => i += 1,
            b'1'..=b'9' => {
                i += 1;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
            }
            _ => return None,
        }
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            i += 1;
            if matches!(bytes.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        Some(i)
    }

    /// Byte position just after the colon of `key` at the top level of the
    /// object whose contents are `start..end`.
    fn value_start_of_key(text: &str, start: usize, end: usize, key: &str) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut i = skip_ws_comments(bytes, start, end);
        let mut depth = 0isize;
        let mut expects_key = true;
        while i < end {
            i = skip_ws_comments(bytes, i, end);
            if i >= end {
                return None;
            }
            match bytes[i] {
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                    expects_key = false;
                }
                b'}' | b']' => {
                    depth -= 1;
                    i += 1;
                    expects_key = false;
                }
                b',' if depth == 0 => {
                    i += 1;
                    expects_key = true;
                }
                b'"' if depth == 0 && expects_key => {
                    let key_end = string_end(bytes, i, end)?;
                    let name = decode_key(text, i, key_end)?;
                    let after = skip_ws_comments(bytes, key_end, end);
                    if after < end && bytes[after] == b':' {
                        if name == key {
                            return Some(after + 1);
                        }
                        i = after + 1;
                    } else {
                        i = key_end;
                    }
                    expects_key = false;
                }
                b'"' => {
                    i = string_end(bytes, i, end)?;
                    expects_key = false;
                }
                _ => {
                    i += 1;
                    expects_key = false;
                }
            }
        }
        None
    }

    /// Span of the `{ ... }` object whose value starts at `value_start`.
    fn object_span(text: &str, value_start: usize) -> Option<(usize, usize)> {
        let bytes = text.as_bytes();
        let mut i = skip_ws_comments(bytes, value_start, bytes.len());
        if i >= bytes.len() || bytes[i] != b'{' {
            return None;
        }
        let open = i;
        let mut depth = 0isize;
        while i < bytes.len() {
            i = skip_ws_comments(bytes, i, bytes.len());
            if i >= bytes.len() {
                return None;
            }
            match bytes[i] {
                b'"' => i = string_end(bytes, i, bytes.len())?,
                b'{' => {
                    depth += 1;
                    i += 1;
                }
                b'}' => {
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        return Some((open, i - 1));
                    }
                }
                _ => i += 1,
            }
        }
        None
    }

    /// Whether the object has members, the end of its last value, and whether
    /// that value is followed by a trailing comma.
    fn object_members(text: &str, open: usize, close: usize) -> Option<(bool, usize, bool)> {
        let bytes = text.as_bytes();
        let mut i = skip_ws_comments(bytes, open + 1, close);
        if i >= close {
            return Some((false, 0, false));
        }
        loop {
            i = skip_ws_comments(bytes, i, close);
            if i >= close || bytes[i] != b'"' {
                return None;
            }
            i = string_end(bytes, i, close)?;
            i = skip_ws_comments(bytes, i, close);
            if i >= close || bytes[i] != b':' {
                return None;
            }
            let end = parse_value(text, i + 1, 0)?;
            if end > close {
                return None;
            }
            i = skip_ws_comments(bytes, end, close);
            if i >= close {
                return Some((true, end, false));
            }
            if bytes[i] != b',' {
                return None;
            }
            let next = skip_ws_comments(bytes, i + 1, close);
            if next >= close {
                return Some((true, end, true));
            }
            i = next;
        }
    }

    /// Append one member to an object, preserving comments and formatting.
    fn insert_entry(text: &str, open: usize, close: usize, entry: &str) -> Option<String> {
        let (has_members, last_value_end, trailing_comma) = object_members(text, open, close)?;
        let line_start = text[..open].rfind('\n').map_or(0, |index| index + 1);
        let indent: String = text[line_start..open]
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .collect();
        let indent_unit = if indent.contains('\t') { "\t" } else { "    " };
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let inner = format!("{indent}{indent_unit}");

        let mut out = String::with_capacity(text.len() + entry.len() + 16);
        match (has_members, trailing_comma) {
            (false, _) | (true, true) => {
                // Empty/comments-only object or a trailing comma already
                // separates the members: add the new member before the brace.
                out.push_str(&text[..close]);
                out.push_str(newline);
                out.push_str(&inner);
                out.push_str(entry);
                out.push_str(newline);
                out.push_str(&indent);
                out.push_str(&text[close..]);
            }
            (true, false) => {
                let position = last_value_end;
                let tail = &text[position..close];
                let has_comment = tail.contains("//") || tail.contains("/*");
                out.push_str(&text[..position]);
                out.push(',');
                if has_comment {
                    // Keep a comment on the last member's line attached to that
                    // member, and append the new member after the comment.
                    out.push_str(&text[position..close]);
                    out.push_str(newline);
                    out.push_str(&inner);
                    out.push_str(entry);
                    out.push_str(newline);
                    out.push_str(&indent);
                    out.push_str(&text[close..]);
                } else {
                    out.push_str(newline);
                    out.push_str(&inner);
                    out.push_str(entry);
                    out.push_str(&text[position..]);
                }
            }
        }
        Some(out)
    }

    fn skip_ws_comments(bytes: &[u8], mut i: usize, end: usize) -> usize {
        loop {
            while i < end && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            if i + 1 < end && bytes[i] == b'/' {
                match bytes[i + 1] {
                    b'/' => {
                        i += 2;
                        while i < end && bytes[i] != b'\n' {
                            i += 1;
                        }
                    }
                    b'*' => {
                        i += 2;
                        while i + 1 < end && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                            i += 1;
                        }
                        i = (i + 2).min(end);
                    }
                    _ => return i,
                }
                continue;
            }
            return i;
        }
    }

    fn string_end(bytes: &[u8], mut i: usize, end: usize) -> Option<usize> {
        i += 1;
        while i < end {
            match bytes[i] {
                b'\\' => {
                    i += 1;
                    match bytes.get(i)? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 1,
                        b'u' => {
                            let hex = bytes.get(i + 1..i + 5)?;
                            if !hex.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            i += 5;
                        }
                        _ => return None,
                    }
                }
                b'"' => return Some(i + 1),
                0x00..=0x1f => return None,
                _ => i += 1,
            }
        }
        None
    }

    /// Decode a JSON string used as an object key, so an escaped spelling of
    /// `bellStyle` (or `profiles`) cannot slip past the check.
    fn decode_key(text: &str, start: usize, end: usize) -> Option<String> {
        let raw = text.get(start + 1..end.checked_sub(1)?)?;
        if !raw.contains('\\') {
            return Some(raw.to_string());
        }
        let bytes = raw.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'\\' {
                let ch = raw[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
            i += 1;
            match *bytes.get(i)? {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{8}'),
                b'f' => out.push('\u{c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex = raw.get(i + 1..i + 5)?;
                    let value = u16::from_str_radix(hex, 16).ok()?;
                    out.push(char::from_u32(value as u32)?);
                    i += 4;
                }
                _ => return None,
            }
            i += 1;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::imp::patch_settings;
    use super::{patch_enabled, patch_file};

    use std::fs;
    use std::path::PathBuf;

    const SETTINGS: &str = "{\n    \"profiles\": {\n        \"defaults\": {\n            \"fontSize\": 12\n        }\n    }\n}\n";

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("duckweed-wt-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn adds_taskbar_to_the_existing_defaults_object() {
        let text = r#"{
    // Windows Terminal settings
    "profiles":
    {
        "defaults": {
            "fontSize": 12
        },
        "list": []
    }
}"#;
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains(r#""bellStyle": ["audible", "taskbar"]"#));
        assert!(patched.contains("// Windows Terminal settings"));
        assert!(patched.contains(r#""fontSize": 12"#));
        let defaults = patched.find("\"defaults\"").expect("defaults");
        let font = patched.find("\"fontSize\"").expect("fontSize");
        let bell = patched.find("\"bellStyle\"").expect("bellStyle");
        let list = patched.find("\"list\"").expect("list");
        assert!(
            defaults < font && font < bell && bell < list,
            "the new member goes after the existing field:\n{patched}"
        );
    }

    #[test]
    fn keeps_an_explicit_bell_style() {
        let text = r#"{
    "profiles": {
        "defaults": {
            "bellStyle": "none"
        }
    }
}"#;
        assert!(patch_settings(text).is_none());
    }

    #[test]
    fn adds_defaults_when_the_profiles_block_has_none() {
        let text = r#"{
    "profiles": {
        "list": []
    }
}"#;
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains(r#""defaults": { "bellStyle": ["audible", "taskbar"] }"#));
        assert!(patched.contains(r#""list": []"#));
    }

    #[test]
    fn leaves_files_without_a_profiles_block_alone() {
        assert!(patch_settings(r#"{"defaultProfile": "x"}"#).is_none());
        assert!(patch_settings("not json").is_none());
        assert!(patch_settings(r#"{"profiles": [}"#).is_none());
    }

    #[test]
    fn rejects_malformed_jsonc_anywhere() {
        assert!(patch_settings(r#"{"profiles":{"defaults":{}},"broken":[}"#).is_none());
        assert!(patch_settings(r#"{"profiles":{"defaults":{}}} trailing"#).is_none());
        assert!(patch_settings(r#"{"profiles":{"defaults":{}},"list":[,]}"#).is_none());
        assert!(patch_settings(r#"{"profiles":{"defaults":{}},"x":01}"#).is_none());
    }

    #[test]
    fn handles_an_empty_defaults_object() {
        let text = r#"{
    "profiles": {
        "defaults": {},
        "list": []
    }
}"#;
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains("\"bellStyle\": [\"audible\", \"taskbar\"]\n"));
        assert!(patched.contains("\"list\": []"));
    }

    #[test]
    fn comments_only_defaults_keep_their_comments() {
        let text = r#"{
    "profiles": {
        "defaults": {
            // no defaults yet
        },
        "list": []
    }
}"#;
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains("// no defaults yet"));
        assert!(patched.contains(r#""bellStyle": ["audible", "taskbar"]"#));
    }

    #[test]
    fn rejects_invalid_escapes_and_unclosed_block_comments() {
        assert!(patch_settings(r#"{"profiles":{"defaults":{"x":"\q"}}}"#).is_none());
        assert!(patch_settings(r#"{"profiles":{"defaults":{"x":1}}}/*"#).is_none());
        assert!(patch_settings("{\"profiles\":{\"defaults\":{\"x\":\"\u{1}\"}}}").is_none());
    }

    #[test]
    fn escaped_bell_style_key_blocks_the_patch() {
        let text = r#"{"profiles":{"defaults":{"bell\u0053tyle":"none"}}}"#;
        assert!(patch_settings(text).is_none());
    }

    #[test]
    fn escaped_profiles_key_is_still_found() {
        let text = r#"{"profil\u0065s":{"defaults":{}}}"#;
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains(r#""bellStyle": ["audible", "taskbar"]"#));
    }

    #[test]
    fn a_comment_after_the_last_field_stays_with_that_field() {
        let text = r#"{
    "profiles": {
        "defaults": {
            "fontSize": 12 // font setting
        }
    }
}"#;
        let patched = patch_settings(text).expect("patched");
        let font = patched.find("\"fontSize\"").expect("fontSize");
        let comment = patched.find("// font setting").expect("comment");
        let bell = patched.find("\"bellStyle\"").expect("bellStyle");
        assert!(
            font < comment && comment < bell,
            "the comment must stay on the fontSize line:\n{patched}"
        );
    }

    #[test]
    fn rejects_malformed_unicode_escapes() {
        assert!(patch_settings(r#"{"profiles":{"defaults":{"x":"\u12G4"}}}"#).is_none());
        assert!(patch_settings(r#"{"profiles":{"defaults":{"x":"\u12"}}}"#).is_none());
    }

    #[test]
    fn preserves_crlf_line_endings() {
        let text = "{\r\n    \"profiles\": {\r\n        \"defaults\": {\r\n            \"fontSize\": 12\r\n        }\r\n    }\r\n}\r\n";
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains("\r\n"));
        assert_eq!(
            patched.matches('\n').count(),
            patched.matches("\r\n").count(),
            "no bare LF may be introduced: {patched:?}"
        );
    }

    #[test]
    fn uses_tabs_for_tab_indented_files() {
        let text =
            "{\n\t\"profiles\": {\n\t\t\"defaults\": {\n\t\t\t\"fontSize\": 12\n\t\t}\n\t}\n}\n";
        let patched = patch_settings(text).expect("patched");
        assert!(
            patched.contains("\n\t\t\t\"bellStyle\""),
            "the new member must be tab-indented: {patched:?}"
        );
    }

    #[test]
    fn wt_session_and_opt_out_gate_the_patch() {
        assert!(patch_enabled(true, None));
        assert!(patch_enabled(true, Some("auto")));
        assert!(!patch_enabled(false, None));
        for value in ["off", "0", "false", "no", " OFF "] {
            assert!(!patch_enabled(true, Some(value)), "{value}");
        }
    }

    #[test]
    fn patch_file_writes_a_backup_and_is_idempotent() {
        let dir = temp_dir("patch");
        let path = dir.join("settings.json");
        fs::write(&path, SETTINGS).expect("write");
        assert!(patch_file(&path));
        let patched = fs::read_to_string(&path).expect("read patched");
        assert!(patched.contains(r#""bellStyle": ["audible", "taskbar"]"#));
        let backup = dir.join("settings.json.duckweed.bak");
        assert_eq!(fs::read_to_string(&backup).expect("backup"), SETTINGS);
        assert!(!patch_file(&path), "the second run is a no-op");
        assert_eq!(fs::read_to_string(&path).expect("read again"), patched);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_file_leaves_an_explicit_bell_style_alone() {
        let dir = temp_dir("explicit");
        let path = dir.join("settings.json");
        let text = "{\n    \"profiles\": {\n        \"defaults\": {\n            \"bellStyle\": \"none\"\n        }\n    }\n}\n";
        fs::write(&path, text).expect("write");
        assert!(!patch_file(&path));
        assert_eq!(fs::read_to_string(&path).expect("read"), text);
        assert!(!dir.join("settings.json.duckweed.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_file_skips_a_broken_file() {
        let dir = temp_dir("broken");
        let path = dir.join("settings.json");
        fs::write(&path, "{\"profiles\": {").expect("write");
        assert!(!patch_file(&path));
        assert!(!dir.join("settings.json.duckweed.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_file_stops_when_the_backup_cannot_be_written() {
        let dir = temp_dir("backup-fail");
        let path = dir.join("settings.json");
        fs::write(&path, SETTINGS).expect("write");
        // A directory at the backup path makes fs::copy fail.
        fs::create_dir(dir.join("settings.json.duckweed.bak")).expect("backup dir");
        assert!(!patch_file(&path));
        assert_eq!(fs::read_to_string(&path).expect("read"), SETTINGS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_file_stops_when_the_atomic_replace_cannot_start() {
        let dir = temp_dir("temp-fail");
        let path = dir.join("settings.json");
        fs::write(&path, SETTINGS).expect("write");
        // A directory at the temp path makes fs::write fail before rename.
        fs::create_dir(dir.join("settings.json.duckweed.tmp")).expect("temp dir");
        assert!(!patch_file(&path));
        assert_eq!(fs::read_to_string(&path).expect("read"), SETTINGS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_file_missing_path_is_ignored() {
        let dir = temp_dir("missing");
        assert!(!patch_file(&dir.join("settings.json")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn accepts_comments_and_trailing_commas_in_the_whole_file() {
        let text = r#"{
    // top
    "profiles": {
        "defaults": {
            "fontSize": 12,
        },
        "list": [
            {"name": "PowerShell"},
        ],
    },
}"#;
        let patched = patch_settings(text).expect("patched");
        assert!(patched.contains(r#""bellStyle": ["audible", "taskbar"]"#));
    }
}
