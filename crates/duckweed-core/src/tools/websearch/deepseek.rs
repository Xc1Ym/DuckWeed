//! DeepSeek web search provider.
//!
//! Official API: `POST https://api.deepseek.com/v1/tools/search` with a
//! `Bearer` key; see <https://api-docs.deepseek.com/api/search/>. The response
//! carries `results[]` with `title`, `url`, a short `snippet`, a long `summary`,
//! `rerank_score`, `authority` and an optional RFC 3339 `date`. The model reads
//! the summary when the snippet is empty, so short snippets are preferred for
//! the transcript while the summary is used as the fallback text.

use serde_json::{json, Value};

use super::SearchResult;

/// Default API host; `DUCKWEED_SEARCH_BASE_URL` can point it at a gateway.
pub(super) const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
/// Environment variable holding the API key.
pub(super) const API_KEY_ENV: [&str; 1] = ["DEEPSEEK_API_KEY"];
/// DeepSeek accepts at most 50 results per request.
const MAX_COUNT: usize = 50;
/// Longest summary kept when the snippet is missing (keeps the transcript small).
const SUMMARY_LIMIT: usize = 400;

/// One web search; `count` is clamped to the API limit.
pub(super) async fn search(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    query: &str,
    count: usize,
) -> Result<Vec<SearchResult>, String> {
    let url = format!("{}/v1/tools/search", base_url.trim_end_matches('/'));
    let body = json!({
        "query": query,
        "count": count.clamp(1, MAX_COUNT),
        // Page content is fetched by `web_fetch` when the model needs it.
        "need_content": false,
    });
    let response = client
        .post(url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("DeepSeek 搜索请求失败：{error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("DeepSeek 搜索读取响应失败：{error}"))?;
    if !status.is_success() {
        return Err(status_error(status.as_u16(), &text));
    }
    let value: Value =
        serde_json::from_str(&text).map_err(|error| format!("DeepSeek 响应不是 JSON：{error}"))?;
    Ok(parse(&value))
}

/// Turn the API response into results.
pub(super) fn parse(value: &Value) -> Vec<SearchResult> {
    let Some(results) = value.get("results").and_then(Value::as_array) else {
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
        let text = result
            .get("snippet")
            .and_then(Value::as_str)
            .filter(|snippet| !snippet.trim().is_empty())
            .or_else(|| result.get("summary").and_then(Value::as_str))
            .unwrap_or_default()
            .trim();
        let snippet = clip(text, SUMMARY_LIMIT);
        let date = result
            .get("date")
            .and_then(Value::as_str)
            .map(|date| date.chars().take(10).collect::<String>())
            .filter(|date| !date.is_empty());
        let snippet = match date {
            Some(date) if !snippet.is_empty() => format!("{date} · {snippet}"),
            Some(date) => date,
            None => snippet,
        };
        out.push(SearchResult {
            title,
            url: url.to_string(),
            snippet,
        });
    }
    out
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max).collect();
    clipped.push('…');
    clipped
}

/// Explain a non-success status with the API's own error message when present.
fn status_error(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("message"))
                .or_else(|| value.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(200).collect());
    let hint = match status {
        401 | 403 => "（检查 DEEPSEEK_API_KEY 是否有效、账户是否开通搜索接口）",
        402 => "（账户余额不足）",
        429 => "（请求过于频繁，稍后再试）",
        _ => "",
    };
    format!("DeepSeek 搜索失败：HTTP {status}{hint} {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "results": [
            {
                "rerank_score": 2.4,
                "title": "DeepSeek V4 released",
                "url": "https://example.com/deepseek-v4",
                "snippet": "DeepSeek V4 is now available.",
                "summary": "A long summary that is not used when the snippet exists.",
                "content": "",
                "site_name": "Example News",
                "date": "2026-06-01T00:00:00+00:00",
                "authority": 3
            },
            {
                "title": "No snippet page",
                "url": "https://example.com/summary-only",
                "snippet": "",
                "summary": "Only a long summary is available here.",
                "date": null,
                "authority": -1
            }
        ]
    }"#;

    #[test]
    fn parses_results_and_prefers_snippets() {
        let value: Value = serde_json::from_str(FIXTURE).expect("json");
        let results = parse(&value);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "DeepSeek V4 released");
        assert_eq!(results[0].url, "https://example.com/deepseek-v4");
        assert_eq!(
            results[0].snippet,
            "2026-06-01 · DeepSeek V4 is now available."
        );
        assert_eq!(
            results[1].snippet, "Only a long summary is available here.",
            "an empty snippet falls back to the summary"
        );
    }

    #[test]
    fn a_long_summary_is_clipped() {
        let summary = "长".repeat(SUMMARY_LIMIT + 50);
        let value = serde_json::json!({
            "results": [{"title": "t", "url": "https://a", "snippet": "", "summary": summary}]
        });
        let results = parse(&value);
        assert_eq!(results[0].snippet.chars().count(), SUMMARY_LIMIT + 1);
        assert!(results[0].snippet.ends_with('…'));
    }

    #[test]
    fn a_result_without_a_url_is_skipped() {
        let value = serde_json::json!({"results": [{"title": "no url"}]});
        assert!(parse(&value).is_empty());
        assert!(parse(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn errors_explain_the_status() {
        let unauthorized = status_error(401, r#"{"error":{"message":"invalid key"}}"#);
        assert!(unauthorized.contains("HTTP 401"), "{unauthorized}");
        assert!(unauthorized.contains("DEEPSEEK_API_KEY"), "{unauthorized}");
        let empty = status_error(402, "");
        assert!(empty.contains("余额"), "{empty}");
    }
}
