//! `web_search` tool: query a search provider and return readable results.
//!
//! Four providers are supported:
//!
//! - **DeepSeek** (`POST https://api.deepseek.com/v1/tools/search`): needs
//!   `DEEPSEEK_API_KEY`;
//! - **Brave** (`GET https://api.search.brave.com/res/v1/web/search`): needs
//!   `BRAVE_SEARCH_API_KEY` (or `BRAVE_API_KEY`);
//! - **DuckDuckGo** (public HTML endpoint): no key, may be rate limited;
//! - **FOFA** (`GET https://fofa.info/api/v1/search/all`): needs
//!   `FOFA_API_KEY` (or `FOFA_KEY`); it searches FOFA's cyberspace asset index,
//!   so the query uses FOFA syntax instead of web keywords.
//!
//! Selection: the `provider` tool argument wins; otherwise
//! `DUCKWEED_SEARCH_PROVIDER` (`auto` by default) decides, where `auto` picks
//! the first *web* provider whose key is configured (DeepSeek → Brave) and
//! falls back to DuckDuckGo. FOFA is deliberately never picked by `auto`: a
//! web-style query would be rejected by its grammar.
//! `DUCKWEED_SEARCH_BASE_URL` overrides the API host (self-hosted gateways).
//!
//! A keyed *web* provider that fails (network error, 401, 429) falls back to
//! DuckDuckGo so a search still returns something; the transcript records why.
//! FOFA is excluded from that fallback: replaying a FOFA query on a web index
//! would silently answer a different question.

mod brave;
mod deepseek;
mod duckduckgo;
mod fofa;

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
    Fofa,
}

impl Provider {
    /// Parse a provider name from the tool argument or the environment.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "duckduckgo" | "ddg" => Some(Self::DuckDuckGo),
            "brave" => Some(Self::Brave),
            "deepseek" => Some(Self::DeepSeek),
            "fofa" => Some(Self::Fofa),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Brave => "Brave",
            Self::DeepSeek => "DeepSeek",
            Self::Fofa => "FOFA",
        }
    }

    /// Environment variables that may carry this provider's key.
    fn key_env(self) -> &'static [&'static str] {
        match self {
            Self::DuckDuckGo => &[],
            Self::Brave => &brave::API_KEY_ENV,
            Self::DeepSeek => &deepseek::API_KEY_ENV,
            Self::Fofa => &fofa::API_KEY_ENV,
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "https://duckduckgo.com",
            Self::Brave => brave::DEFAULT_BASE_URL,
            Self::DeepSeek => deepseek::DEFAULT_BASE_URL,
            Self::Fofa => fofa::DEFAULT_BASE_URL,
        }
    }

    /// Whether a failed search should be retried on the public web index.
    ///
    /// FOFA's grammar and asset index are not interchangeable with a web
    /// search, so its errors are reported instead of being replayed elsewhere.
    fn falls_back_to_duckduckgo(self) -> bool {
        matches!(self, Self::Brave | Self::DeepSeek)
    }
}

/// Search settings resolved from `config.json` (written by `/search`).
#[derive(Clone, Debug, Default)]
pub struct SearchSettings {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub deepseek_api_key: Option<String>,
    pub brave_api_key: Option<String>,
    pub fofa_api_key: Option<String>,
}

impl SearchSettings {
    /// Take the stored values.
    pub(crate) fn from_stored(stored: &crate::config_file::StoredSearch) -> Self {
        Self {
            provider: stored.provider.clone(),
            base_url: stored.base_url.clone(),
            deepseek_api_key: stored.deepseek_api_key.clone(),
            brave_api_key: stored.brave_api_key.clone(),
            fofa_api_key: stored.fofa_api_key.clone(),
        }
    }

    /// Project back into the on-disk form.
    pub fn to_stored(&self) -> crate::config_file::StoredSearch {
        crate::config_file::StoredSearch {
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            deepseek_api_key: self.deepseek_api_key.clone(),
            brave_api_key: self.brave_api_key.clone(),
            fofa_api_key: self.fofa_api_key.clone(),
        }
    }

    /// The key configured for one provider (stored value, no environment).
    fn key(&self, provider: Provider) -> Option<&str> {
        let key = match provider {
            Provider::DuckDuckGo => return None,
            Provider::Brave => self.brave_api_key.as_deref(),
            Provider::DeepSeek => self.deepseek_api_key.as_deref(),
            Provider::Fofa => self.fofa_api_key.as_deref(),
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
    ///
    /// The first non-empty environment variable wins, so an exported but empty
    /// `FOFA_API_KEY` must not hide a valid `FOFA_KEY` (same for Brave's two
    /// aliases).
    fn key(&self, provider: Provider) -> Option<String> {
        provider
            .key_env()
            .iter()
            .filter_map(|name| (self.env)(name))
            .map(|key| key.trim().to_string())
            .find(|key| !key.is_empty())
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
    ///
    /// FOFA is absent on purpose: it only accepts FOFA grammar, so choosing it
    /// automatically would break ordinary keyword searches.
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
                format!("未知搜索服务：{name}（可选 auto/duckduckgo/brave/deepseek/fofa）")
            });
        }
        match self.value("DUCKWEED_SEARCH_PROVIDER", self.settings.provider.as_ref()) {
            None => Ok(self.auto_provider()),
            Some(name) if name.eq_ignore_ascii_case("auto") => Ok(self.auto_provider()),
            Some(name) => Provider::parse(&name).ok_or_else(|| {
                format!(
                    "未知搜索服务：{name}（DUCKWEED_SEARCH_PROVIDER 或 /search provider 可选 auto/duckduckgo/brave/deepseek/fofa）"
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
        "fofa" => Some("fofa"),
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
    pub fofa: String,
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
    let fofa = key_state(Provider::Fofa, settings.fofa_api_key.as_deref());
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
        fofa,
        base_url,
        config_path,
    }
}

/// View using the process environment.
pub fn view(settings: &SearchSettings) -> SearchView {
    view_with(settings, &|name| std::env::var(name).ok())
}

/// Default query for `/search test`, written in the grammar of the provider
/// that will answer it: FOFA rejects ordinary web keywords, so its sample is a
/// FOFA query. The environment override wins over `config.json`, exactly like
/// every real search.
pub fn sample_query(settings: &SearchSettings) -> &'static str {
    sample_query_with(settings, &|name| std::env::var(name).ok())
}

/// [`sample_query`] with an injectable environment (tests).
fn sample_query_with(settings: &SearchSettings, env: Env<'_>) -> &'static str {
    let resolver = Resolver { settings, env };
    match resolver.resolve_provider(None) {
        // The official curl example; actual FOFA accounts return hits for it.
        Ok(Provider::Fofa) => "title=\"bing\"",
        _ => "duckweed 红队",
    }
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
    let mut outcome = match search(provider, query, max_results, &resolver).await {
        Ok(outcome) => outcome,
        Err(error) => {
            // A keyed web provider that fails should not lose the search
            // entirely. FOFA's grammar does not survive the trip to a web
            // index, so its failures are reported instead.
            if !provider.falls_back_to_duckduckgo() {
                return error;
            }
            note = Some(format!("（{error}；已回退到 DuckDuckGo）"));
            SearchOutcome::plain(duckduckgo::search(query, max_results).await)
        }
    };
    if outcome.results.is_empty() && provider.falls_back_to_duckduckgo() {
        // The API answered but had nothing; one more try on the public index.
        outcome = SearchOutcome::plain(duckduckgo::search(query, max_results).await);
    }
    if outcome.results.is_empty() {
        let mut message = String::new();
        if let Some(note) = note {
            message.push_str(&note);
            message.push('\n');
        }
        message.push_str(match provider {
            Provider::Fofa => {
                "没有找到匹配的资产（检查 FOFA 查询语法，或账户是否有该查询的权限）。"
            }
            _ => "没有找到相关网页结果（搜索接口可能被限流）。",
        });
        return message;
    }
    let mut out = String::new();
    if let Some(note) = note {
        out.push_str(&note);
        out.push('\n');
    }
    match &outcome.summary {
        Some(summary) => out.push_str(&format!(
            "搜索：{query}（{}，{summary}）\n",
            provider.label()
        )),
        None => out.push_str(&format!("搜索：{query}（{}）\n", provider.label())),
    }
    for (index, result) in outcome.results.iter().enumerate() {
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

/// What one provider returned: the hits plus anything worth adding to the
/// header line (FOFA reports the total number of matching assets).
struct SearchOutcome {
    results: Vec<SearchResult>,
    summary: Option<String>,
}

impl SearchOutcome {
    fn plain(results: Vec<SearchResult>) -> Self {
        Self {
            results,
            summary: None,
        }
    }
}

/// Run one provider.
async fn search(
    provider: Provider,
    query: &str,
    count: usize,
    resolver: &Resolver<'_>,
) -> Result<SearchOutcome, String> {
    match provider {
        Provider::DuckDuckGo => Ok(SearchOutcome::plain(duckduckgo::search(query, count).await)),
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
            .map(SearchOutcome::plain)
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
            .map(SearchOutcome::plain)
        }
        Provider::Fofa => {
            let key = resolver
                .key(provider)
                .ok_or_else(|| missing_key_message(provider))?;
            let found = fofa::search(
                &crate::tools::http_client(),
                &resolver.base_url(provider),
                &key,
                query,
                count,
            )
            .await?;
            Ok(SearchOutcome {
                results: found.results,
                summary: found.total.map(|total| format!("共 {total} 条资产")),
            })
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
        Provider::Fofa => {
            "配置错误：选择 FOFA 搜索需要设置环境变量 FOFA_API_KEY（或 FOFA_KEY），可在 FOFA 个人中心获取"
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
            fofa_api_key: None,
        }
    }

    /// The same settings with a stored FOFA key.
    fn with_fofa(mut settings: SearchSettings, key: &str) -> SearchSettings {
        settings.fofa_api_key = Some(key.to_string());
        settings
    }

    #[test]
    fn fofa_is_never_selected_automatically() {
        // Even with a key configured, `auto` must keep searching the web:
        // FOFA would reject an ordinary keyword query.
        let fofa_only = with_fofa(settings(None, None, None, None), "fofa-key");
        let env = env_from(&[]);
        assert_eq!(
            Resolver {
                settings: &fofa_only,
                env: &env
            }
            .auto_provider(),
            Provider::DuckDuckGo
        );
        assert_eq!(
            Resolver {
                settings: &fofa_only,
                env: &env
            }
            .resolve_provider(Some("fofa"))
            .expect("provider"),
            Provider::Fofa
        );
        assert_eq!(canonical_provider("FOFA"), Some("fofa"));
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
    fn an_empty_environment_key_does_not_shadow_the_next_alias() {
        let stored = settings(None, None, None, None);
        let env = env_from(&[
            ("BRAVE_SEARCH_API_KEY", "  "),
            ("BRAVE_API_KEY", "brave-fallback"),
            ("FOFA_API_KEY", ""),
            ("FOFA_KEY", "fofa-fallback"),
            ("DEEPSEEK_API_KEY", "deepseek-env"),
        ]);
        let resolver = Resolver {
            settings: &stored,
            env: &env,
        };
        assert_eq!(
            resolver.key(Provider::Brave).as_deref(),
            Some("brave-fallback")
        );
        assert_eq!(
            resolver.key(Provider::Fofa).as_deref(),
            Some("fofa-fallback")
        );
        assert_eq!(
            resolver.key(Provider::DeepSeek).as_deref(),
            Some("deepseek-env")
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

        let fofa = settings(Some("fofa"), Some("http://127.0.0.1:9"), None, None);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"Apache\"" }),
            &fofa,
            &env,
        )
        .await;
        assert!(output.contains("FOFA_API_KEY"), "{output}");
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

    #[tokio::test]
    async fn fofa_end_to_end_encodes_the_query_and_reports_the_total() {
        let body = r#"{"error":false,"size":8555,"page":1,"results":[["https://example.com","example.com","203.0.113.10","443","https","Example Site","nginx","United States","example.com","Ubuntu"]]}"#;
        let (port, request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        let config = with_fofa(
            settings(Some("fofa"), Some(&base), None, None),
            "fofa-secret",
        );
        let env = env_from(&[]);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"Apache\"" }),
            &config,
            &env,
        )
        .await;
        assert!(
            output.contains("搜索：app=\"Apache\"（FOFA，共 8555 条资产）"),
            "{output}"
        );
        assert!(
            output.contains("1. Example Site — https://example.com"),
            "{output}"
        );
        assert!(output.contains("203.0.113.10:443"), "{output}");
        let raw = request.lock().expect("request").clone();
        assert!(raw.contains("GET /api/v1/search/all"), "{raw}");
        assert!(raw.contains("key=fofa-secret"), "{raw}");
        assert!(
            raw.contains("qbase64=YXBwPSJBcGFjaGUi"),
            "the query must be base64-encoded: {raw}"
        );
        assert!(raw.contains("fields=link"), "{raw}");
        assert!(raw.contains("size=8"), "{raw}");
        assert!(
            !raw.contains("r_type"),
            "r_type=json changes results to field-keyed objects; keep the default array rows: {raw}"
        );
    }

    #[tokio::test]
    async fn object_rows_are_reported_instead_of_looking_empty() {
        // Regression for the `r_type=json` shape: rows are field-keyed objects
        // (numeric port, nested location), so nothing is parseable. That must
        // be an error, not a silent "no assets found".
        let body = r#"{"error":false,"size":1,"results":[{"domain":"example.com","host":"example.com","ip":"203.0.113.10","link":"https://example.com","location":{"country_name":"United States"},"os":[],"port":443,"protocol":"https","server":"nginx","title":"Example Site"}]}"#;
        let (port, _request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        let config = with_fofa(
            settings(Some("fofa"), Some(&base), None, None),
            "fofa-secret",
        );
        let env = env_from(&[]);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"Apache\"" }),
            &config,
            &env,
        )
        .await;
        assert!(output.contains("无法识别的结果格式"), "{output}");
        assert!(
            !output.contains("没有找到匹配的资产"),
            "an unparseable response must not be reported as zero assets: {output}"
        );
    }

    #[tokio::test]
    async fn array_rows_without_addresses_are_a_normal_empty_result() {
        // Legitimate array rows that carry no host/ip are filtered by the
        // existing rule; that must read as "no assets", not a format error.
        let body = r#"{"error":false,"size":1,"results":[["","","","","","","","","",""]]}"#;
        let (port, _request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        let config = with_fofa(
            settings(Some("fofa"), Some(&base), None, None),
            "fofa-secret",
        );
        let env = env_from(&[]);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"Apache\"" }),
            &config,
            &env,
        )
        .await;
        assert!(output.contains("没有找到匹配的资产"), "{output}");
        assert!(!output.contains("无法识别的结果格式"), "{output}");
    }

    #[tokio::test]
    async fn fofa_errors_are_reported_instead_of_replayed_on_duckduckgo() {
        // A connection error has no FOFA grammar to translate, so no web
        // fallback may run (that would hit the real network in a unit test).
        let config = with_fofa(
            settings(Some("fofa"), Some("http://127.0.0.1:9"), None, None),
            "fofa-secret",
        );
        let env = env_from(&[]);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"Apache\"" }),
            &config,
            &env,
        )
        .await;
        assert!(output.contains("FOFA 搜索请求失败"), "{output}");
        assert!(!output.contains("DuckDuckGo"), "{output}");
        assert!(
            !output.contains("fofa-secret"),
            "the key must not leak through the request URL: {output}"
        );
    }

    #[tokio::test]
    async fn a_fofa_application_error_surfaces_errmsg() {
        // The server echoes the key; the transcript must show a redacted copy.
        let body = r#"{"error":true,"errmsg":"[-401] bad-key is invalid"}"#;
        let (port, _request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        let config = with_fofa(settings(Some("fofa"), Some(&base), None, None), "bad-key");
        let env = env_from(&[]);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"Apache\"" }),
            &config,
            &env,
        )
        .await;
        assert!(output.contains("invalid"), "{output}");
        assert!(output.contains("FOFA_API_KEY"), "{output}");
        assert!(
            !output.contains("bad-key"),
            "the key must be redacted from server error details: {output}"
        );
        assert!(!output.contains("DuckDuckGo"), "{output}");
    }

    #[tokio::test]
    async fn an_empty_fofa_result_set_is_not_retried_on_duckduckgo() {
        let body = r#"{"error":false,"size":0,"results":[]}"#;
        let (port, _request) = serve_once(body);
        let base = format!("http://127.0.0.1:{port}");
        let config = with_fofa(
            settings(Some("fofa"), Some(&base), None, None),
            "fofa-secret",
        );
        let env = env_from(&[]);
        let output = run_with(
            &serde_json::json!({ "query": "app=\"NoSuchProduct\"" }),
            &config,
            &env,
        )
        .await;
        assert!(output.contains("没有找到匹配的资产"), "{output}");
        assert!(!output.contains("DuckDuckGo"), "{output}");
    }

    #[test]
    fn keys_are_masked() {
        assert_eq!(mask_key("sk-1234567890abcd"), "sk-1…abcd");
        assert_eq!(mask_key("short"), "已设置");
        assert_eq!(mask_key("  12345678  "), "已设置");
    }

    #[test]
    fn the_view_names_the_provider_and_never_prints_a_full_key() {
        let stored = with_fofa(
            settings(
                Some("brave"),
                None,
                Some("sk-deepseek-secret-1234"),
                Some("brave-secret-abcd"),
            ),
            "fofa-secret-wxyz",
        );
        let env = env_from(&[]);
        let view = view_with(&stored, &env);
        assert_eq!(view.resolved, "Brave");
        assert_eq!(view.provider, "brave");
        assert_eq!(view.provider_source, "config.json");
        assert_eq!(view.deepseek, "sk-d…1234（config.json）");
        assert_eq!(view.brave, "brav…abcd（config.json）");
        assert_eq!(view.fofa, "fofa…wxyz（config.json）");
        assert!(!view.deepseek.contains("sk-deepseek-secret-1234"));
        assert!(!view.brave.contains("brave-secret-abcd"));
        assert!(!view.fofa.contains("fofa-secret-wxyz"));
        assert_eq!(view.base_url, "默认端点");
    }

    #[test]
    fn the_test_query_follows_the_resolved_provider() {
        let env = env_from(&[]);
        assert_eq!(
            sample_query_with(&settings(Some("fofa"), None, None, None), &env),
            "title=\"bing\""
        );
        assert_eq!(
            sample_query_with(&settings(Some("brave"), None, None, None), &env),
            "duckweed 红队"
        );
        assert_eq!(
            sample_query_with(&settings(None, None, None, None), &env),
            "duckweed 红队"
        );

        // The environment override wins, so `/search test` keeps FOFA grammar
        // even when config.json does not name the provider.
        let fofa_by_env = env_from(&[("DUCKWEED_SEARCH_PROVIDER", "fofa")]);
        assert_eq!(
            sample_query_with(&settings(None, None, None, None), &fofa_by_env),
            "title=\"bing\""
        );
        let brave_by_env = env_from(&[("DUCKWEED_SEARCH_PROVIDER", "brave")]);
        assert_eq!(
            sample_query_with(&settings(Some("fofa"), None, None, None), &brave_by_env),
            "duckweed 红队"
        );
    }

    #[test]
    fn the_view_prefers_the_environment() {
        let stored = settings(None, None, Some("sk-stored"), None);
        let env = env_from(&[
            ("DEEPSEEK_API_KEY", "sk-from-env"),
            ("FOFA_KEY", "fofa-from-env"),
            ("DUCKWEED_SEARCH_PROVIDER", "duckduckgo"),
        ]);
        let view = view_with(&stored, &env);
        assert_eq!(view.resolved, "DuckDuckGo");
        assert_eq!(view.provider, "auto");
        assert_eq!(view.provider_source, "环境变量");
        assert_eq!(view.deepseek, "已设置（环境变量）");
        assert_eq!(view.fofa, "已设置（环境变量）");
        assert!(!view.deepseek.contains("sk-from-env"));
        assert!(!view.fofa.contains("fofa-from-env"));
    }

    #[test]
    fn settings_roundtrip_through_the_config_form() {
        let settings = with_fofa(
            settings(
                Some("brave"),
                Some("https://gateway.example"),
                Some("d"),
                Some("b"),
            ),
            "f",
        );
        let stored = settings.to_stored();
        assert_eq!(stored.provider.as_deref(), Some("brave"));
        assert_eq!(stored.brave_api_key.as_deref(), Some("b"));
        assert_eq!(stored.fofa_api_key.as_deref(), Some("f"));
        let back = SearchSettings::from_stored(&stored);
        assert_eq!(back.deepseek_api_key.as_deref(), Some("d"));
        assert_eq!(back.fofa_api_key.as_deref(), Some("f"));
        assert_eq!(back.base_url.as_deref(), Some("https://gateway.example"));
    }
}
