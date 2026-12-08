//! Persistent CLI configuration stored under ~/.duckweed/config.json.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use harness_llm::{ApiFormat, ThinkingLevel};
use serde::{Deserialize, Serialize};

const CONFIG_VERSION: u32 = 1;

/// Web search backends configured by `/search`.
///
/// Keys live in the same 0600 file as the model key; `/search status` only
/// prints a masked form.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoredSearch {
    /// `auto` / `deepseek` / `brave` / `duckduckgo` / `fofa`, or unset for `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Override the API host (self-hosted gateway).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deepseek_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brave_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fofa_api_key: Option<String>,
}

impl StoredSearch {
    /// Whether nothing is configured, so the field can be omitted on disk.
    pub fn is_empty(&self) -> bool {
        self.provider.is_none()
            && self.base_url.is_none()
            && self.deepseek_api_key.is_none()
            && self.brave_api_key.is_none()
            && self.fofa_api_key.is_none()
    }
}

/// On-disk configuration written after the user picks a model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    pub api_format: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub thinking: Option<String>,
    /// Context window overrides keyed by exact model id.
    ///
    /// Endpoints rarely report the window, and getting it wrong makes
    /// compaction fire far too late (or too early), so users can pin it here.
    #[serde(default)]
    pub model_windows: BTreeMap<String, u64>,
    /// Web search configuration (`/search`); omitted when nothing is set.
    #[serde(default, skip_serializing_if = "StoredSearch::is_empty")]
    pub search: StoredSearch,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

impl StoredConfig {
    pub fn new(
        api_format: ApiFormat,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        thinking: ThinkingLevel,
    ) -> Self {
        Self {
            version: CONFIG_VERSION,
            api_format: api_format.as_str().to_string(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            thinking: Some(thinking.as_str().to_string()),
            model_windows: BTreeMap::new(),
            search: StoredSearch::default(),
        }
    }

    /// Keep the configured search settings when another field changes.
    pub fn with_search(mut self, search: StoredSearch) -> Self {
        self.search = search;
        self
    }

    /// Keep the configured per-model windows when the active model changes.
    #[cfg_attr(test, allow(dead_code))]
    pub fn with_model_windows(mut self, windows: BTreeMap<String, u64>) -> Self {
        self.model_windows = windows;
        self
    }

    pub fn thinking_level(&self) -> ThinkingLevel {
        self.thinking
            .as_deref()
            .and_then(ThinkingLevel::parse)
            .unwrap_or_default()
    }

    /// Warning for a stored `thinking` value Duckweed cannot parse.
    ///
    /// The value still falls back to 「关闭」, but silently turning thinking off
    /// after a typo is worse than saying so: the status bar would claim a level
    /// the request never used.
    pub fn thinking_warning(&self) -> Option<String> {
        let raw = self.thinking.as_deref()?;
        if ThinkingLevel::parse(raw).is_some() {
            return None;
        }
        let known: Vec<&str> = ThinkingLevel::ALL
            .iter()
            .map(|level| level.as_str())
            .collect();
        Some(format!(
            "配置里的 thinking 值「{raw}」无法识别，已按「关闭」处理（可选：{}）",
            known.join(" / ")
        ))
    }

    pub fn api_format(&self) -> Option<ApiFormat> {
        // OpenCode only exposes Chat reliably; migrate old Responses configs.
        if self.api_format == "openai-responses"
            && self.base_url.to_lowercase().contains("opencode.ai")
        {
            return Some(ApiFormat::OpenAiChat);
        }
        match self.api_format.as_str() {
            "openai-chat" => Some(ApiFormat::OpenAiChat),
            "openai-responses" => Some(ApiFormat::OpenAiResponses),
            "anthropic" => Some(ApiFormat::Anthropic),
            _ => None,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.api_format().is_some()
            && !self.base_url.trim().is_empty()
            && !self.api_key.trim().is_empty()
            && !self.model.trim().is_empty()
    }
}

/// Default config path: ~/.duckweed/config.json.
pub fn default_path() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".duckweed").join("config.json"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

/// Load the default config, returning None when it is missing or invalid.
pub fn load() -> Option<StoredConfig> {
    load_from(&default_path()?)
}

pub fn load_from(path: &Path) -> Option<StoredConfig> {
    let data = fs::read_to_string(path).ok()?;
    let config: StoredConfig = serde_json::from_str(&data).ok()?;
    if config.is_complete() {
        Some(config)
    } else {
        None
    }
}

/// Persist the config to ~/.duckweed/config.json (best effort at call sites).
#[cfg_attr(test, allow(dead_code))]
pub fn save(config: &StoredConfig) -> io::Result<PathBuf> {
    let path = default_path().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "cannot determine home directory")
    })?;
    save_to(&path, config)?;
    Ok(path)
}

pub fn save_to(path: &Path, config: &StoredConfig) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let data = serde_json::to_string_pretty(config)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(path, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_opencode_responses_config_to_chat() {
        let config = StoredConfig {
            version: CONFIG_VERSION,
            api_format: "openai-responses".to_string(),
            base_url: "https://opencode.ai/inference/go/openai/v1".to_string(),
            api_key: "key".to_string(),
            model: "model".to_string(),
            thinking: None,
            model_windows: BTreeMap::new(),
            search: StoredSearch::default(),
        };
        assert_eq!(config.api_format(), Some(ApiFormat::OpenAiChat));
    }

    fn temp_path(label: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("duckweed-config-{label}-{}", std::process::id()))
            .join("config.json")
    }

    #[test]
    fn roundtrips_config() {
        let path = temp_path("roundtrip");
        let config = StoredConfig::new(
            ApiFormat::Anthropic,
            "https://api.anthropic.com",
            "key-123",
            "claude-test",
            ThinkingLevel::Medium,
        );
        save_to(&path, &config).expect("save");
        let loaded = load_from(&path).expect("load");
        assert_eq!(loaded.api_format(), Some(ApiFormat::Anthropic));
        assert_eq!(loaded.base_url, "https://api.anthropic.com");
        assert_eq!(loaded.api_key, "key-123");
        assert_eq!(loaded.model, "claude-test");
        assert_eq!(loaded.thinking_level(), ThinkingLevel::Medium);
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn roundtrips_per_model_context_windows() {
        let path = temp_path("windows");
        let mut config = StoredConfig::new(
            ApiFormat::OpenAiChat,
            "https://example.com/v1",
            "key",
            "model",
            ThinkingLevel::Off,
        );
        config.model_windows.insert("model".into(), 131_072);
        config.model_windows.insert("other".into(), 32_768);
        save_to(&path, &config).expect("save");
        let loaded = load_from(&path).expect("load");
        assert_eq!(loaded.model_windows.get("model"), Some(&131_072));
        assert_eq!(loaded.model_windows.get("other"), Some(&32_768));
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn roundtrips_search_settings_and_keeps_them_on_resave() {
        let path = temp_path("search");
        let mut config = StoredConfig::new(
            ApiFormat::OpenAiChat,
            "https://example.com/v1",
            "key",
            "model",
            ThinkingLevel::Off,
        );
        config.search = StoredSearch {
            provider: Some("brave".into()),
            base_url: Some("https://gateway.example".into()),
            deepseek_api_key: Some("sk-deep".into()),
            brave_api_key: None,
            fofa_api_key: Some("fofa-key".into()),
        };
        save_to(&path, &config).expect("save");
        let loaded = load_from(&path).expect("load");
        assert_eq!(loaded.search.provider.as_deref(), Some("brave"));
        assert_eq!(
            loaded.search.base_url.as_deref(),
            Some("https://gateway.example")
        );
        assert_eq!(loaded.search.deepseek_api_key.as_deref(), Some("sk-deep"));
        assert_eq!(loaded.search.fofa_api_key.as_deref(), Some("fofa-key"));

        // Saving another field must not drop the search block.
        let resaved = StoredConfig::new(
            ApiFormat::OpenAiChat,
            "https://example.com/v1",
            "key",
            "model",
            ThinkingLevel::High,
        )
        .with_search(loaded.search.clone());
        save_to(&path, &resaved).expect("resave");
        let again = load_from(&path).expect("reload");
        assert_eq!(again.search.provider.as_deref(), Some("brave"));
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn an_empty_search_block_is_omitted_from_the_file() {
        let path = temp_path("search-empty");
        let config = StoredConfig::new(
            ApiFormat::OpenAiChat,
            "https://example.com/v1",
            "key",
            "model",
            ThinkingLevel::Off,
        );
        save_to(&path, &config).expect("save");
        let raw = fs::read_to_string(&path).expect("read");
        assert!(
            !raw.contains("search"),
            "empty block must not be written: {raw}"
        );
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn an_old_config_without_search_still_loads() {
        let path = temp_path("search-legacy");
        let raw = r#"{
            "version": 1,
            "api_format": "openai-chat",
            "base_url": "https://example.com/v1",
            "api_key": "key",
            "model": "model"
        }"#;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("dir");
        }
        fs::write(&path, raw).expect("write");
        let loaded = load_from(&path).expect("load");
        assert!(loaded.search.is_empty());
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn reads_the_new_high_effort_levels() {
        for (raw, expected) in [("xhigh", ThinkingLevel::Xhigh), ("max", ThinkingLevel::Max)] {
            let mut config = StoredConfig::new(
                ApiFormat::OpenAiChat,
                "https://api.openai.com/v1",
                "key",
                "model",
                ThinkingLevel::Off,
            );
            config.thinking = Some(raw.to_string());
            assert_eq!(config.thinking_level(), expected);
            assert_eq!(config.thinking_warning(), None);
        }
    }

    #[test]
    fn an_unknown_level_falls_back_to_off_and_warns() {
        let mut config = StoredConfig::new(
            ApiFormat::OpenAiChat,
            "https://api.openai.com/v1",
            "key",
            "model",
            ThinkingLevel::Off,
        );
        config.thinking = Some("ultra".to_string());
        assert_eq!(config.thinking_level(), ThinkingLevel::Off);
        let warning = config.thinking_warning().expect("warning");
        assert!(warning.contains("ultra"), "{warning}");
        assert!(
            warning.contains("xhigh"),
            "must list the valid values: {warning}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sets_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path("permissions");
        let config = StoredConfig::new(
            ApiFormat::OpenAiChat,
            "https://api.openai.com/v1",
            "key",
            "model",
            ThinkingLevel::Off,
        );
        save_to(&path, &config).expect("save");
        let file_mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        let dir_mode = fs::metadata(path.parent().expect("parent"))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn rejects_incomplete_config() {
        let path = temp_path("incomplete");
        let config = StoredConfig {
            version: 1,
            api_format: "openai-chat".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key: "".into(),
            model: "gpt".into(),
            thinking: None,
            model_windows: BTreeMap::new(),
            search: StoredSearch::default(),
        };
        save_to(&path, &config).expect("save");
        assert!(load_from(&path).is_none());
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }
}
