//! Enables Windows Terminal's taskbar bell for approvals, once, on first run.
//!
//! Windows Terminal's default `bellStyle` is `audible`, so a BEL is a beep but
//! not a taskbar flash. DuckWeed writes `"bellStyle": ["audible", "taskbar"]`
//! into `profiles.defaults` when it starts inside Windows Terminal, which is
//! what makes the tab/taskbar react when an approval is waiting.
//!
//! The edit is deliberately narrow:
//! - only `profiles.defaults`, never a specific profile;
//! - only when `bellStyle` is absent, so an explicit user choice is preserved;
//! - the file is JSONC (comments and trailing commas), so the patch is applied
//!   textually and never reserialized;
//! - the original is backed up to `settings.json.duckweed.bak`.
//!
//! `DUCKWEED_WT_SETTINGS=off` (also `0`/`false`/`no`) disables the patch.

#[cfg(windows)]
use std::fs;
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
    if disabled() || std::env::var_os("WT_SESSION").is_none() {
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
        if !path.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(updated) = imp::patch_settings(&text) else {
            continue;
        };
        // Keep the first pre-DuckWeed file. Re-running after the setting is
        // present is a no-op, so the backup is never rewritten.
        let backup = path.with_file_name("settings.json.duckweed.bak");
        if !backup.exists() && fs::copy(&path, &backup).is_err() {
            // Never edit a settings file we could not back up first.
            continue;
        }
        if !write_atomically(&path, &updated) {
            continue;
        }
        patched = true;
    }
    patched
}

#[cfg(windows)]
fn write_atomically(path: &std::path::Path, contents: &str) -> bool {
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

#[cfg(windows)]
fn disabled() -> bool {
    std::env::var("DUCKWEED_WT_SETTINGS")
        .ok()
        .map(|value| {
            let value = value.trim().to_ascii_lowercase();
            matches!(value.as_str(), "off" | "0" | "false" | "no")
        })
        .unwrap_or(false)
}

/// JSONC-aware textual patch, kept platform-independent so it is unit-tested.
#[cfg(any(windows, test))]
mod imp {
    /// Insert `bellStyle` into `profiles.defaults`, or add the `defaults`
    /// object when the profile block does not have one yet.
    pub(super) fn patch_settings(text: &str) -> Option<String> {
        let (root_open, root_close) = object_span(text, 0)?;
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
                    let name = &text[i + 1..key_end - 1];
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

    /// Insert one member at the start of an object without reserializing it.
    fn insert_entry(text: &str, open: usize, close: usize, entry: &str) -> Option<String> {
        let bytes = text.as_bytes();
        let content = skip_ws_comments(bytes, open + 1, close);
        let line_start = text[..open].rfind('\n').map_or(0, |index| index + 1);
        let indent: String = text[line_start..open]
            .chars()
            .take_while(|ch| *ch == ' ' || *ch == '\t')
            .collect();
        let inner = format!("{indent}    ");

        let mut out = String::with_capacity(text.len() + entry.len() + 16);
        if content >= close {
            // An empty object (or whitespace only). Comments would be removed
            // by a rewrite, so leave those files alone.
            if text[open + 1..close].contains("//") || text[open + 1..close].contains("/*") {
                return None;
            }
            out.push_str(&text[..=open]);
            out.push('\n');
            out.push_str(&inner);
            out.push_str(entry);
            out.push('\n');
            out.push_str(&indent);
            out.push_str(&text[close..]);
        } else {
            out.push_str(&text[..content]);
            out.push_str(entry);
            out.push_str(",\n");
            out.push_str(&inner);
            out.push_str(&text[content..]);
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
                b'\\' => i += 2,
                b'"' => return Some(i + 1),
                _ => i += 1,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::imp::patch_settings;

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
        assert!(patched.contains(r#""bellStyle": ["audible", "taskbar"],"#));
        assert!(patched.contains("// Windows Terminal settings"));
        assert!(patched.contains(r#""fontSize": 12"#));
        // The new member must stay inside defaults.
        let defaults = patched.find("\"defaults\"").expect("defaults");
        let bell = patched.find("\"bellStyle\"").expect("bellStyle");
        let list = patched.find("\"list\"").expect("list");
        assert!(defaults < bell && bell < list, "{patched}");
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
}
