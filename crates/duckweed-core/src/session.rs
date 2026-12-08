//! Conversation session persistence, grouped by working directory.

use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// One tool execution as shown in the transcript.
///
/// `messages` keeps these in addition to the protocol messages so `/resume`
/// can rebuild the collapsed tool lines, including their full output.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoredToolInfo {
    pub name: String,
    #[serde(default)]
    pub arguments: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
}

/// One reasoning artifact kept for replay after `/resume`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoredReasoning {
    pub text: String,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    /// `ApiFormat::as_str` of the wire format that produced the block.
    pub format: String,
    #[serde(default)]
    pub redacted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredMessage {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<StoredToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Set for `role == "tool"` entries written by the current format; older
    /// sessions only carry the rendered text in `content`.
    #[serde(default)]
    pub tool: Option<StoredToolInfo>,
    /// Reasoning blocks of an assistant turn, replayed verbatim by the next
    /// request (thinking models and tool loops need them).
    #[serde(default)]
    pub reasoning: Vec<StoredReasoning>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct StoredUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionData {
    pub version: u32,
    pub id: String,
    pub cwd: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub format: String,
    pub model: String,
    pub thinking: String,
    pub messages: Vec<StoredMessage>,
    pub api_messages: Vec<StoredMessage>,
    pub usage: StoredUsage,
    /// Context window learned for the model that produced this session.
    #[serde(default)]
    pub context_window: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub path: PathBuf,
    pub updated_at: u64,
    pub message_count: usize,
    pub preview: String,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}", nanos / 1_000_000, nanos % 1_000_000)
}

fn base_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("DUCKWEED_SESSION_DIR") {
        if !dir.trim().is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))?;
    Some(home.join(".duckweed").join("sessions"))
}

fn dir_key(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let mut safe = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            safe.push(ch);
        } else {
            safe.push('-');
        }
    }
    let safe: String = safe.trim_matches('-').chars().take(60).collect();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    raw.hash(&mut hasher);
    format!("{safe}-{:08x}", hasher.finish() as u32)
}

pub fn session_dir(cwd: &Path) -> Option<PathBuf> {
    base_dir().map(|base| base.join(dir_key(cwd)))
}

pub fn save(data: &SessionData) -> std::io::Result<PathBuf> {
    let dir = session_dir(Path::new(&data.cwd))
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no home directory"))?;
    save_to_dir(&dir, data)?;
    Ok(dir.join(format!("{}-{}.json.gz", data.created_at, data.id)))
}

pub fn save_to_dir(dir: &Path, data: &SessionData) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("{}-{}.json.gz", data.created_at, data.id));
    let json = serde_json::to_vec(data)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json)?;
    let compressed = encoder.finish()?;

    // Write next to the target and rename over it: a crash or a full disk
    // leaves the previous archive in place instead of a truncated one.
    let temporary = dir.join(format!(".{}-{}.json.gz.tmp", data.created_at, data.id));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&compressed)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if write_result.is_err() {
        // Keep whatever was already saved and report the failure upwards.
        let _ = fs::remove_file(&temporary);
    }
    write_result?;
    Ok(())
}

pub fn list(cwd: &Path) -> Vec<SessionSummary> {
    session_dir(cwd)
        .map(|dir| list_dir(&dir))
        .unwrap_or_default()
}

pub fn list_dir(dir: &Path) -> Vec<SessionSummary> {
    let mut sessions = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("gz") {
            continue;
        }
        if let Ok(data) = load(&path) {
            let preview = data
                .messages
                .iter()
                .rev()
                .find(|message| message.role == "user" || message.role == "assistant")
                .map(|message| preview_text(&message.content))
                .unwrap_or_default();
            sessions.push(SessionSummary {
                path,
                updated_at: data.updated_at,
                message_count: data.messages.len(),
                preview,
            });
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    sessions
}

pub fn load(path: &Path) -> Result<SessionData, String> {
    let compressed = fs::read(path).map_err(|error| error.to_string())?;
    let mut decoder = GzDecoder::new(compressed.as_slice());
    let mut json = Vec::new();
    decoder
        .read_to_end(&mut json)
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&json).map_err(|error| error.to_string())
}

fn preview_text(content: &str) -> String {
    let line = content.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(40).collect();
    if line.chars().count() > 40 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SessionData {
        SessionData {
            version: VERSION,
            id: "test-session".into(),
            cwd: "/tmp/duckweed-test".into(),
            created_at: 1,
            updated_at: 2,
            format: "openai-chat".into(),
            model: "model-x".into(),
            thinking: "medium".into(),
            messages: vec![StoredMessage {
                role: "user".into(),
                content: "hello".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            }],
            context_window: None,
            api_messages: vec![StoredMessage {
                role: "user".into(),
                content: "hello".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            }],
            usage: StoredUsage {
                input_tokens: Some(3),
                output_tokens: Some(4),
            },
        }
    }

    #[test]
    fn roundtrips_compressed_session() {
        let dir = std::env::temp_dir().join(format!("duckweed-session-{}", std::process::id()));
        save_to_dir(&dir, &sample()).expect("save");
        let list = list_dir(&dir);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].message_count, 1);
        assert!(list[0].preview.contains("hello"));
        let data = load(&list[0].path).expect("load");
        assert_eq!(data.model, "model-x");
        assert_eq!(data.usage.output_tokens, Some(4));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_replaces_the_previous_archive_atomically() {
        let dir = std::env::temp_dir().join(format!("duckweed-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = sample();
        save_to_dir(&dir, &first).expect("first save");
        let path = dir.join(format!("{}-{}.json.gz", first.created_at, first.id));
        assert!(path.is_file());
        let before = fs::read(&path).expect("read");

        // A second save of the same archive lands completely or not at all.
        let mut second = sample();
        second.model = "model-2".into();
        save_to_dir(&dir, &second).expect("second save");
        let loaded = load(&path).expect("load");
        assert_eq!(loaded.model, "model-2");
        assert_ne!(before, fs::read(&path).expect("read"));
        assert!(
            !dir.join(format!(".{}-{}.json.gz.tmp", first.created_at, first.id))
                .exists(),
            "the temporary file must be renamed away, not left behind"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_the_learned_context_window() {
        let dir = std::env::temp_dir().join(format!("duckweed-window-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut data = sample();
        data.context_window = Some(131_072);
        save_to_dir(&dir, &data).expect("save");
        let path = dir.join(format!("{}-{}.json.gz", data.created_at, data.id));
        let loaded = load(&path).expect("load");
        assert_eq!(loaded.context_window, Some(131_072));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_keeps_the_previous_archive() {
        let dir = std::env::temp_dir().join(format!("duckweed-save-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let data = sample();
        save_to_dir(&dir, &data).expect("first save");
        let path = dir.join(format!("{}-{}.json.gz", data.created_at, data.id));
        let before = fs::read(&path).expect("read");

        // A directory in the temporary file's place makes the replace fail.
        fs::create_dir_all(dir.join(format!(".{}-{}.json.gz.tmp", data.created_at, data.id)))
            .expect("blocker");
        assert!(
            save_to_dir(&dir, &data).is_err(),
            "the failure is reported upwards"
        );
        assert_eq!(
            fs::read(&path).expect("read"),
            before,
            "the previous archive must survive a failed write"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_tool_details_for_resume() {
        let dir =
            std::env::temp_dir().join(format!("duckweed-session-toolinfo-{}", std::process::id()));
        let mut data = sample();
        data.messages.push(StoredMessage {
            role: "tool".into(),
            content: String::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool: Some(StoredToolInfo {
                name: "bash".into(),
                arguments: "{\"command\":\"ls\"}".into(),
                output: Some("exit_code=0\nstdout:\nhi".into()),
                elapsed_ms: Some(1_200),
            }),
            reasoning: Vec::new(),
        });
        save_to_dir(&dir, &data).expect("save");
        let loaded = load(&list_dir(&dir)[0].path).expect("load");
        let tool = loaded
            .messages
            .iter()
            .find_map(|message| message.tool.as_ref())
            .expect("tool details");
        assert_eq!(tool.name, "bash");
        assert_eq!(tool.arguments, "{\"command\":\"ls\"}");
        assert!(tool.output.as_deref().unwrap_or("").contains("stdout"));
        assert_eq!(tool.elapsed_ms, Some(1_200));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_tool_activity_role() {
        let dir =
            std::env::temp_dir().join(format!("duckweed-session-tool-{}", std::process::id()));
        let mut data = sample();
        data.messages.push(StoredMessage {
            role: "tool".into(),
            content: "🔧 调用工具 bash {\"command\":\"ls\"}".into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool: None,
            reasoning: Vec::new(),
        });
        save_to_dir(&dir, &data).expect("save");
        let loaded = load(&list_dir(&dir)[0].path).expect("load");
        let tool = loaded
            .messages
            .iter()
            .find(|message| message.role == "tool")
            .expect("tool message");
        assert!(tool.content.contains("🔧 调用工具 bash"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_reasoning_blocks_for_resume() {
        let dir =
            std::env::temp_dir().join(format!("duckweed-session-reasoning-{}", std::process::id()));
        let mut data = sample();
        data.api_messages.push(StoredMessage {
            role: "assistant".into(),
            content: "done".into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool: None,
            reasoning: vec![StoredReasoning {
                text: "think first".into(),
                signature: Some("sig-1".into()),
                id: Some("rs_1".into()),
                format: "anthropic".into(),
                redacted: false,
            }],
        });
        save_to_dir(&dir, &data).expect("save");
        let loaded = load(&list_dir(&dir)[0].path).expect("load");
        let block = loaded
            .api_messages
            .iter()
            .find_map(|message| message.reasoning.first())
            .expect("reasoning block");
        assert_eq!(block.text, "think first");
        assert_eq!(block.signature.as_deref(), Some("sig-1"));
        assert_eq!(block.id.as_deref(), Some("rs_1"));
        assert_eq!(block.format, "anthropic");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compressed_file_has_gzip_magic() {
        let dir =
            std::env::temp_dir().join(format!("duckweed-session-magic-{}", std::process::id()));
        save_to_dir(&dir, &sample()).expect("save");
        let path = &list_dir(&dir)[0].path;
        let bytes = fs::read(path).expect("read");
        assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
        let _ = fs::remove_dir_all(&dir);
    }
}
