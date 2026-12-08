//! Brave Search provider.
//!
//! Official API: `GET https://api.search.brave.com/res/v1/web/search`, key in
//! the `X-Subscription-Token` header. See
//! <https://api-dashboard.search.brave.com/documentation/services/web-search>.
//! The response carries `web.results[]` with `title`, `url`, `description` and
//! an optional human-readable `age`.

use serde_json::Value;

use super::SearchResult;

/// Default API host; `DUCKWEED_SEARCH_BASE_URL` can point it at a gateway.
pub(super) const DEFAULT_BASE_URL: &str = "https://api.search.brave.com";
/// Environment variables holding the subscription token, in priority order.
pub(super) const API_KEY_ENV: [&str; 2] = ["BRAVE_SEARCH_API_KEY", "BRAVE_API_KEY"];
/// Brave accepts at most 20 results per request.
const MAX_COUNT: usize = 20;

/// One web search; `count` is clamped to the API limit.
pub(super) async fn search(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    query: &str,
    count: usize,
) -> Result<Vec<SearchResult>, String> {
    let count = count.clamp(1, MAX_COUNT).to_string();
    let url = format!("{}/res/v1/web/search", base_url.trim_end_matches('/'));
    let response = client
        .get(url)
        .query(&[
            ("q", query),
            ("count", count.as_str()),
            ("safesearch", "moderate"),
        ])
        .header("Accept", "application/json")
        .header("X-Subscription-Token", api_key)
        .send()
        .await
        .map_err(|error| format!("Brave 搜索请求失败：{error}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("Brave 搜索读取响应失败：{error}"))?;
    if !status.is_success() {
        return Err(status_error(status.as_u16(), &body));
    }
    let value: Value =
        serde_json::from_str(&body).map_err(|error| format!("Brave 响应不是 JSON：{error}"))?;
    Ok(parse(&value))
}

/// Turn the API response into results.
pub(super) fn parse(value: &Value) -> Vec<SearchResult> {
    let Some(results) = value
        .get("web")
        .and_then(|web| web.get("results"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for result in results {
        let Some(url) = result.get("url").and_then(Value::as_str) else {
            continue;
        };
        let title = result
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(url)
            .to_string();
        let mut snippet = result
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(age) = result.get("age").and_then(Value::as_str) {
            if snippet.is_empty() {
                snippet = age.to_string();
            } else {
                snippet.push_str(&format!(" · {age}"));
            }
        }
        out.push(SearchResult {
            title,
            url: url.to_string(),
            snippet,
        });
    }
    out
}

/// Explain a non-success status with the API's own error detail when present.
fn status_error(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("detail"))
                .or_else(|| value.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(200).collect());
    let hint = match status {
        401 | 403 => "（检查 BRAVE_SEARCH_API_KEY 是否有效、订阅是否包含 Web Search）",
        429 => "（请求过于频繁，稍后再试）",
        422 => "（请求参数被拒绝）",
        _ => "",
    };
    format!("Brave 搜索失败：HTTP {status}{hint} {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "type": "search",
        "query": {"original": "rust async"},
        "web": {
            "type": "search",
            "results": [
                {
                    "title": "Rust Async Book",
                    "url": "https://rust-lang.github.io/async-book/",
                    "description": "Asynchronous programming in Rust.",
                    "age": "2 days ago"
                },
                {"title": "Tokio", "url": "https://tokio.rs", "description": "Runtime."}
            ]
        }
    }"#;

    #[test]
    fn parses_search_results() {
        let value: Value = serde_json::from_str(FIXTURE).expect("json");
        let results = parse(&value);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Rust Async Book");
        assert_eq!(results[0].url, "https://rust-lang.github.io/async-book/");
        assert_eq!(
            results[0].snippet,
            "Asynchronous programming in Rust. · 2 days ago"
        );
        assert_eq!(results[1].snippet, "Runtime.");
    }

    #[test]
    fn a_missing_web_block_yields_no_results() {
        assert!(parse(&serde_json::json!({"type": "search"})).is_empty());
        assert!(parse(&serde_json::json!({"web": {"results": []}})).is_empty());
    }

    #[test]
    fn a_result_without_a_url_is_skipped() {
        let value = serde_json::json!({
            "web": {"results": [{"title": "no url"}, {"title": "ok", "url": "https://a"}]}
        });
        let results = parse(&value);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://a");
    }

    #[test]
    fn errors_explain_the_status() {
        let unauthorized = status_error(401, r#"{"error":{"detail":"token invalid"}}"#);
        assert!(unauthorized.contains("HTTP 401"), "{unauthorized}");
        assert!(
            unauthorized.contains("BRAVE_SEARCH_API_KEY"),
            "{unauthorized}"
        );
        let limited = status_error(429, "");
        assert!(limited.contains("频繁"), "{limited}");
    }
}
