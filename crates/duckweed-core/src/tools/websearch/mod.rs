//! `web_search` tool: query a search provider and return readable results.
//!
//! Three providers are supported, in the order they are preferred when the
//! caller does not choose one:
//!
//! - **DeepSeek** (`POST https://api.deepseek.com/v1/tools/search`): needs
//!   `DEEPSEEK_API_KEY`;
//! - **Brave** (`GET https://api.search.brave.com/res/v1/web/search`): needs
//!   `BRAVE_SEARCH_API_KEY` (or `BRAVE_API_KEY`);
//! - **DuckDuckGo** (public HTML endpoint): no key, may be rate limited.
//!
//! Selection: the `provider` tool argument wins; otherwise
//! `DUCKWEED_SEARCH_PROVIDER` (`auto` by default) decides, where `auto` picks
//! the first provider whose key is configured and falls back to DuckDuckGo.
//! `DUCKWEED_SEARCH_BASE_URL` overrides the API host (self-hosted gateways).
//!
//! A keyed provider that fails (network error, 401, 429) falls back to
//! DuckDuckGo so a search still returns something; the transcript records why.

mod brave;
mod deepseek;
mod duckduckgo;

use serde_json::Value;

/// One search hit, already flattened for display.
pub(super) struct SearchResult {
    pub(super) title: String,
    pub(super) url: String,
    pub(super) snippet: String,
}

/// A search backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    DuckDuckGo,
    Brave,
    DeepSeek,
}

impl Provider {
    /// Parse a provider name from the tool argument or the environment.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "duckduckgo" | "ddg" => Some(Self::DuckDuckGo),
            "brave" => Some(Self::Brave),
            "deepseek" => Some(Self::DeepSeek),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Brave => "Brave",
            Self::DeepSeek => "DeepSeek",
        }
    }

    /// Environment variables that may carry this provider's key.
    fn key_env(self) -> &'static [&'static str] {
        match self {
            Self::DuckDuckGo => &[],
            Self::Brave => &brave::API_KEY_ENV,
            Self::DeepSeek => &deepseek::API_KEY_ENV,
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "https://duckduckgo.com",
            Self::Brave => brave::DEFAULT_BASE_URL,
            Self::DeepSeek => deepseek::DEFAULT_BASE_URL,
        }
    }
}

/// Search settings resolved from `config.json` (written by `/search`).
#[derive(Clone, Debug, Default)]
pub struct SearchSettings {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub deepseek_api_key: Option<String>,
    pub brave_api_key: Option<String>,
}

impl SearchSettings {
    /// Take the stored values.
    pub(crate) fn from_stored(stored: &crate::config_file::StoredSearch) -> Self {
        Self {
            provider: stored.provider.clone(),
            base_url: stored.base_url.clone(),
            deepseek_api_key: stored.deepseek_api_key.clone(),
            brave_api_key: stored.brave_api_key.clone(),
        }
    }

    /// Project back into the on-disk form.
    pub fn to_stored(&self) -> crate::config_file::StoredSearch {
        crate::config_file::StoredSearch {
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            deepseek_api_key: self.deepseek_api_key.clone(),
            brave_api_key: self.brave_api_key.clone(),
        }
    }

    /// The key configured for one provider (stored value, no environment).
    fn key(&self, provider: Provider) -> Option<&str> {
        let key = match provider {
            Provider::DuckDuckGo => return None,
            Provider::Brave => self.brave_api_key.as_deref(),
            Provider::DeepSeek => self.deepseek_api_key.as_deref(),
        }?;
        let key = key.trim();
        (!key.is_empty()).then_some(key)
    }
}

/// Environment lookup, injectable so selection is testable without mutating the
/// process environment.
type Env<'a> = &'a (dyn Fn(&str) -> Option<String> + Send + Sync);

/// Settings plus the environment, with the documented precedence: an
/// environment variable wins over the value stored in `config.json`.
struct Resolver<'a> {
    settings: &'a SearchSettings,
    env: Env<'a>,
}

impl Resolver<'_> {
    /// The key of one provider: environment first, then `config.json`.
    fn key(&self, provider: Provider) -> Option<String> {
        provider
            .key_env()
            .iter()
            .find_map(|name| (self.env)(name))
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .or_else(|| self.settings.key(provider).map(str::to_string))
    }

    /// A value from the environment when set, else from the settings.
    fn value(&self, env_name: &str, stored: Option<&String>) -> Option<String> {
        (self.env)(env_name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                stored
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
    }

    /// First provider with a key, in preference order.
    fn auto_provider(&self) -> Provider {
        [Provider::DeepSeek, Provider::Brave]
            .into_iter()
            .find(|provider| self.key(*provider).is_some())
            .unwrap_or(Provider::DuckDuckGo)
    }

    /// Resolve the provider: argument, then environment, then config, then auto.
    fn resolve_provider(&self, requested: Option<&str>) -> Result<Provider, String> {
        if let Some(name) = requested.map(str::trim).filter(|name| !name.is_empty()) {
            if name.eq_ignore_ascii_case("auto") {
                return Ok(self.auto_provider());
            }
            return Provider::parse(name).ok_or_else(|| {
                format!("未知搜索服务：{name}（可选 auto/duckduckgo/brave/deepseek）")
            });
        }
        match self.value("DUCKWEED_SEARCH_PROVIDER", self.settings.provider.as_ref()) {
            None => Ok(self.auto_provider()),
            Some(name) if name.eq_ignore_ascii_case("auto") => Ok(self.auto_provider()),
            Some(name) => Provider::parse(&name).ok_or_else(|| {
                format!(
                    "未知搜索服务：{name}（DUCKWEED_SEARCH_PROVIDER 或 /search provider 可选 auto/duckduckgo/brave/deepseek）"
                )
            }),
        }
    }

    /// Base URL of a provider, overridable for gateways.
    fn base_url(&self, provider: Provider) -> String {
        self.value("DUCKWEED_SEARCH_BASE_URL", self.settings.base_url.as_ref())
            .unwrap_or_else(|| provider.default_base_url().to_string())
    }
}

/// Canonical provider name accepted by `/search provider`.
pub fn canonical_provider(name: &str) -> Option<&'static str> {
    let name = name.trim().to_ascii_lowercase();
    match name.as_str() {
        "auto" => Some("auto"),
        "deepseek" => Some("deepseek"),
        "brave" => Some("brave"),
        "duckduckgo" | "ddg" => Some("duckduckgo"),
        _ => None,
    }
}

/// Print a key without leaking it.
pub(crate) fn mask_key(key: &str) -> String {
    let key = key.trim();
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "已设置".to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{head}…{tail}")
}

/// Where a configured value comes from, for `/search` status.
fn source(env: Env<'_>, env_name: &str, stored: bool) -> &'static str {
    if (env)(env_name).is_some_and(|value| !value.trim().is_empty()) {
        "环境变量"
    } else if stored {
        "config.json"
    } else {
        "未配置"
    }
}

/// Fields shown by the `/search` panel and status.
pub struct SearchView {
    /// Provider that will be used (`DuckDuckGo` when nothing is configured).
    pub resolved: String,
    /// Stored preference (`auto` when unset).
    pub provider: String,
    /// Where the provider preference comes from (`环境变量` / `config.json` / `未配置`).
    pub provider_source: &'static str,
    /// Masked key state, e.g. `sk-a…cdef（config.json）` or `未配置`.
    pub deepseek: String,
    pub brave: String,
    /// `默认端点` or the configured gateway.
    pub base_url: String,
    /// Config file the panel writes to.
    pub config_path: String,
}

/// Build the panel/status view from settings plus the environment.
pub(crate) fn view_with(settings: &SearchSettings, env: Env<'_>) -> SearchView {
    let resolver = Resolver { settings, env };
    let resolved = resolver
        .resolve_provider(None)
        .map(|provider| provider.label().to_string())
        .unwrap_or_else(|error| error);
    let provider = settings
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("auto")
        .to_string();
    let provider_source = source(env, "DUCKWEED_SEARCH_PROVIDER", settings.provider.is_some());
    let options = "（可选 auto/deepseek/brave/duckduckgo，回车切换）";
    let structured = "（回车打开配置面板）";
    let _ = (options, structured);
    let key_state = |provider: Provider, key: Option<&str>| {
        if provider
            .key_env()
            .iter()
            .any(|name| (env)(name).is_some_and(|value| !value.trim().is_empty()))
        {
            return "已设置（环境变量）".to_string();
        }
        match key {
            Some(key) if !key.trim().is_empty() => {
                format!("{}（config.json）", mask_key(key))
            }
            _ => "未配置".to_string(),
        }
    };
    let deepseek = key_state(Provider::DeepSeek, settings.deepseek_api_key.as_deref());
    let brave = key_state(Provider::Brave, settings.brave_api_key.as_deref());
    let base_url = resolver
        .value("DUCKWEED_SEARCH_BASE_URL", settings.base_url.as_ref())
        .map(|url| url.to_string())
        .unwrap_or_else(|| "默认端点".to_string());
    let config_path = crate::config_file::default_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "（无法定位 home 目录）".to_string());
    SearchView {
        resolved,
        provider,
        provider_source,
        deepseek,
        brave,
        base_url,
        config_path,
    }
}

/// View using the process environment.
pub fn view(settings: &SearchSettings) -> SearchView {
    view_with(settings, &|name| std::env::var(name).ok())
}

/// Tool entry point.
pub async fn run(args: &Value, settings: &SearchSettings) -> String {
    run_with(args, settings, &|name| std::env::var(name).ok()).await
}

/// Tool entry point with injectable settings and environment (tests).
async fn run_with(args: &Value, settings: &SearchSettings, env: Env<'_>) -> String {
    let Some(query) = args.get("query").and_then(Value::as_str) else {
        return "参数错误：缺少 query".to_string();
    };
    let query = query.trim();
    if query.is_empty() {
        return "参数错误：query 不能为空".to_string();
    }
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 20) as usize;
    let resolver = Resolver { settings, env };
    let requested = args.get("provider").and_then(Value::as_str);
    let provider = match resolver.resolve_provider(requested) {
        Ok(provider) => provider,
        Err(message) => return message,
    };

    let mut note = None;
    let mut results = match search(provider, query, max_results, &resolver).await {
        Ok(results) => results,
        Err(error) => {
            // A keyed provider that fails should not lose the search entirely.
            if provider == Provider::DuckDuckGo {
                return error;
            }
            note = Some(format!("（{error}；已回退到 DuckDuckGo）"));
            duckduckgo::search(query, max_results).await
        }
    };
    if results.is_empty() && provider != Provider::DuckDuckGo {
        // The API answered but had nothing; one more try on the public index.
        results = duckduckgo::search(query, max_results).await;
    }
    if results.is_empty() {
        let mut message = String::new();
        if let Some(note) = note {
            message.push_str(&note);
            message.push('\n');
        }
        message.push_str("没有找到相关网页结果（搜索接口可能被限流）。");
        return message;
    }
    let mut out = String::new();
    if let Some(note) = note {
        out.push_str(&note);
        out.push('\n');
    }
    out.push_str(&format!("搜索：{query}（{}）\n", provider.label()));
    for (index, result) in results.iter().enumerate() {
        out.push_str(&format!(
            "{}. {} — {}\n   {}\n",
            index + 1,
            result.title,
            result.url,
            result.snippet
        ));
    }
    crate::tools::truncate(&out)
}

/// Run one provider.
async fn search(
    provider: Provider,
    query: &str,
    count: usize,
    resolver: &Resolver<'_>,
) -> Result<Vec<SearchResult>, String> {
    match provider {
        Provider::DuckDuckGo => Ok(duckduckgo::search(query, count).await),
        Provider::Brave => {
            let key = resolver
                .key(provider)
                .ok_or_else(|| missing_key_message(provider))?;
            brave::search(
                &crate::tools::http_client(),
                &resolver.base_url(provider),
                &key,
                query,
                count,
            )
            .await
        }
        Provider::DeepSeek => {
            let key = resolver
                .key(provider)
                .ok_or_else(|| missing_key_message(provider))?;
            deepseek::search(
                &crate::tools::http_client(),
                &resolver.base_url(provider),
                &key,
                query,
                count,
            )
            .await
        }
    }
}

/// Tell the user which variable enables the provider they asked for.
fn missing_key_message(provider: Provider) -> String {
    match provider {
        Provider::DeepSeek => {
            "配置错误：选择 DeepSeek 搜索需要设置环境变量 DEEPSEEK_API_KEY".to_string()
        }
        Provider::Brave => {
            "配置错误：选择 Brave 搜索需要设置环境变量 BRAVE_SEARCH_API_KEY（或 BRAVE_API_KEY）"
                .to_string()
        }
        Provider::DuckDuckGo => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    /// Settings built without touching the environment.
    fn settings(
        provider: Option<&str>,
        base_url: Option<&str>,
        deepseek: Option<&str>,
        brave: Option<&str>,
    ) -> SearchSettings {
        SearchSettings {
            provider: provider.map(str::to_string),
            base_url: base_url.map(str::to_string),
            deepseek_api_key: deepseek.map(str::to_string),
            brave_api_key: brave.map(str::to_string),
        }
    }

    #[test]
    fn auto_prefers_deepseek_then_brave_then_duckduckgo() {
        let both = settings(None, None, Some("d"), Some("b"));
        let env = env_from(&[]);
        assert_eq!(
            Resolver {
                settings: &both,
                env: &env
            }
            .auto_provider(),
            Provider::DeepSeek
        );

        let brave_only = settings(None, None, None, Some("b"));
        assert_eq!(
            Resolver {
                settings: &brave_only,
                env: &env
            }
            .auto_provider(),
            Provider::Brave
        );

        let none = settings(None, None, None, None);
        assert_eq!(
            Resolver {
                settings: &none,
                env: &env
            }
            .auto_provider(),
            Provider::DuckDuckGo
        );
    }

    #[test]
    fn an_environment_key_beats_the_stored_one() {
        let stored = settings(None, None, Some("stored"), Some("stored-brave"));
        let env = env_from(&[("DEEPSEEK_API_KEY", "from-env")]);
        let resolver = Resolver {
            settings: &stored,
            env: &env,
        };
        assert_eq!(
            resolver.key(Provider::DeepSeek).as_deref(),
            Some("from-env")
        );
        assert_eq!(
            resolver.key(Provider::Brave).as_deref(),
            Some("stored-brave"),
            "a provider without an env override falls back to config.json"
        );
    }

    #[test]
    fn an_explicit_provider_wins() {
        let with_keys = settings(None, None, Some("d"), Some("b"));
        let env = env_from(&[]);
        let resolver = Resolver {
            settings: &with_keys,
            env: &env,
        };
        assert_eq!(
            resolver
                .resolve_provider(Some("duckduckgo"))
                .expect("provider"),
            Provider::DuckDuckGo
        );
        assert_eq!(
            resolver.resolve_provider(Some("brave")).expect("provider"),
            Provider::Brave
        );
        assert_eq!(
            resolver.resolve_provider(Some("auto")).expect("provider"),
            Provider::DeepSeek
        );
    }

    #[test]
    fn the_environment_can_pin_a_provider() {
        let stored = settings(Some("duckduckgo"), None, Some("d"), None);
        let env = env_from(&[("DUCKWEED_SEARCH_PROVIDER", "brave")]);
        let resolver = Resolver {
            settings: &stored,
            env: &env,
        };
        assert_eq!(
            resolver.resolve_provider(None).expect("provider"),
            Provider::Brave,
            "the environment wins over config.json"
        );

        let pinned = settings(Some("brave"), None, Some("d"), None);
        let env = env_from(&[]);
        let resolver = Resolver {
            settings: &pinned,
            env: &env,
        };
        assert_eq!(
            resolver.resolve_provider(None).expect("provider"),
            Provider::Brave,
            "/search provider is stored in config.json"
        );
    }

    #[test]
    fn unknown_providers_are_reported() {
        let none = settings(None, None, None, None);
        let env = env_from(&[]);
        let resolver = Resolver {
            settings: &none,
            env: &env,
        };
        let message = resolver
            .resolve_provider(Some("bing"))
            .expect_err("unknown");
        assert!(message.contains("未知搜索服务"), "{message}");

        let bad_env = env_from(&[("DUCKWEED_SEARCH_PROVIDER", "yandex")]);
        let resolver = Resolver {
            settings: &none,
            env: &bad_env,
        };
        assert!(resolver.resolve_provider(None).is_err());
    }

    #[test]
    fn a_custom_base_url_overrides_the_default() {
        let custom = settings(None, Some("http://127.0.0.1:9/"), None, None);
        let env = env_from(&[]);
        let resolver = Resolver {
            settings: &custom,
            env: &env,
        };
        assert_eq!(resolver.base_url(Provider::DeepSeek), "http://127.0.0.1:9/");

        let from_env = env_from(&[("DUCKWEED_SEARCH_BASE_URL", "http://10.0.0.1")]);
        let resolver = Resolver {
            settings: &custom,
            env: &from_env,
        };
        assert_eq!(
            resolver.base_url(Provider::Brave),
            "http://10.0.0.1",
            "an environment override wins"
        );

        let none = settings(None, None, None, None);
        let resolver = Resolver {
            settings: &none,
            env: &env,
        };
        assert_eq!(resolver.base_url(Provider::Brave), brave::DEFAULT_BASE_URL);
    }

    #[tokio::test]
    async fn missing_query_is_reported_before_any_network_use() {
        let none = settings(None, None, None, None);
        let env = env_from(&[]);
        let output = run_with(&serde_json::json!({}), &none, &env).await;
        assert!(output.contains("query"), "{output}");
        let output = run_with(&serde_json::json!({ "query": "  " }), &none, &env).await;
        assert!(output.contains("query"), "{output}");
    }

    #[tokio::test]
    async fn a_keyed_provider_without_a_key_is_reported() {
        // Point at a dead base URL: without a key the request must not happen.
        let config = settings(Some("deepseek"), Some("http://127.0.0.1:9"), None, None);
        let env = env_from(&[]);
        let output = run_with(&serde_json::json!({ "query": "rust" }), &config, &env).await;
        assert!(output.contains("DEEPSEEK_API_KEY"), "{output}");
    }

    /// Start a one-shot HTTP server that records the request and answers with
    /// `body` (status 200).
    fn serve_once(body: &'static str) -> (u16, std::sync::Arc<std::sync::Mutex<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let request = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured = request.clone();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            captured
                .lock()
                .expect("lock")
                .push_str(&String::from_utf8_lossy(&buffer[..read]));
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).expect("write");
            let _ = stream.flush();
        });
        (port, request)
    }

    #[tokio::test]
    async fn deepseek_end_to_end_uses_the_stored_key_and_formats_results() {
        let body = r#"{"results":[{"title":"Doc","url":"https://example.com/doc","snippet":"A snippet","summary":"","date":null}]}"#;
        let (port, request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        // The key comes from config.json, not the environment.
        let config = settings(Some("deepseek"), Some(&base), Some("secret"), None);
        let env = env_from(&[]);
        let output = run_with(&serde_json::json!({ "query": "rust docs" }), &config, &env).await;
        assert!(output.contains("搜索：rust docs（DeepSeek）"), "{output}");
        assert!(
            output.contains("1. Doc — https://example.com/doc"),
            "{output}"
        );
        assert!(output.contains("A snippet"), "{output}");
        let request = request.lock().expect("request").to_ascii_lowercase();
        assert!(request.contains("post /v1/tools/search"), "{request}");
        assert!(
            request.contains("authorization: bearer secret"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn brave_end_to_end_sends_the_stored_subscription_token() {
        let body = r#"{"web":{"results":[{"title":"Brave hit","url":"https://example.com/b","description":"Desc","age":"1 day ago"}]}}"#;
        let (port, request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        let config = settings(Some("brave"), Some(&base), None, Some("token"));
        let env = env_from(&[]);
        let output = run_with(&serde_json::json!({ "query": "rust" }), &config, &env).await;
        assert!(output.contains("搜索：rust（Brave）"), "{output}");
        assert!(output.contains("Brave hit"), "{output}");
        assert!(output.contains("Desc · 1 day ago"), "{output}");
        let request = request.lock().expect("request").to_ascii_lowercase();
        assert!(request.contains("get /res/v1/web/search"), "{request}");
        assert!(request.contains("x-subscription-token: token"), "{request}");
        assert!(request.contains("q=rust"), "{request}");
    }

    #[test]
    fn keys_are_masked() {
        assert_eq!(mask_key("sk-1234567890abcd"), "sk-1…abcd");
        assert_eq!(mask_key("short"), "已设置");
        assert_eq!(mask_key("  12345678  "), "已设置");
    }

    #[test]
    fn the_view_names_the_provider_and_never_prints_a_full_key() {
        let stored = settings(
            Some("brave"),
            None,
            Some("sk-deepseek-secret-1234"),
            Some("brave-secret-abcd"),
        );
        let env = env_from(&[]);
        let view = view_with(&stored, &env);
        assert_eq!(view.resolved, "Brave");
        assert_eq!(view.provider, "brave");
        assert_eq!(view.provider_source, "config.json");
        assert_eq!(view.deepseek, "sk-d…1234（config.json）");
        assert_eq!(view.brave, "brav…abcd（config.json）");
        assert!(!view.deepseek.contains("sk-deepseek-secret-1234"));
        assert!(!view.brave.contains("brave-secret-abcd"));
        assert_eq!(view.base_url, "默认端点");
    }

    #[test]
    fn the_view_prefers_the_environment() {
        let stored = settings(None, None, Some("sk-stored"), None);
        let env = env_from(&[
            ("DEEPSEEK_API_KEY", "sk-from-env"),
            ("DUCKWEED_SEARCH_PROVIDER", "duckduckgo"),
        ]);
        let view = view_with(&stored, &env);
        assert_eq!(view.resolved, "DuckDuckGo");
        assert_eq!(view.provider, "auto");
        assert_eq!(view.provider_source, "环境变量");
        assert_eq!(view.deepseek, "已设置（环境变量）");
        assert!(!view.deepseek.contains("sk-from-env"));
    }

    #[test]
    fn settings_roundtrip_through_the_config_form() {
        let settings = settings(
            Some("brave"),
            Some("https://gateway.example"),
            Some("d"),
            Some("b"),
        );
        let stored = settings.to_stored();
        assert_eq!(stored.provider.as_deref(), Some("brave"));
        assert_eq!(stored.brave_api_key.as_deref(), Some("b"));
        let back = SearchSettings::from_stored(&stored);
        assert_eq!(back.deepseek_api_key.as_deref(), Some("d"));
        assert_eq!(back.base_url.as_deref(), Some("https://gateway.example"));
    }
}
