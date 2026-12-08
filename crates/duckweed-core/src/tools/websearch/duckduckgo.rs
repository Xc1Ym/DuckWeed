//! DuckDuckGo provider: the HTML endpoint, with the Instant Answer API as a
//! fallback when the HTML page is empty (rate limited or blocked).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use super::SearchResult;

/// Search DuckDuckGo and return readable results.
pub(super) async fn search(query: &str, max_results: usize) -> Vec<SearchResult> {
    let encoded = percent_encode(query);
    let url = format!("https://html.duckduckgo.com/html/?q={encoded}");
    let mut results = Vec::new();
    if let Ok(response) = crate::tools::http_client().get(&url).send().await {
        if let Ok(body) = response.text().await {
            results = parse_ddg_html(&body, max_results);
        }
    }
    if results.is_empty() {
        results = search_instant_answer(query, max_results).await;
    }
    results
}

async fn search_instant_answer(query: &str, max_results: usize) -> Vec<SearchResult> {
    let url = format!(
        "https://api.duckduckgo.com/?q={}&format=json&no_html=1",
        percent_encode(query)
    );
    let response = match crate::tools::http_client().get(&url).send().await {
        Ok(response) => response,
        Err(_) => return Vec::new(),
    };
    let value: Value = match response.json().await {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let mut results = Vec::new();
    if let Some(text) = value.get("AbstractText").and_then(Value::as_str) {
        if !text.is_empty() {
            results.push(SearchResult {
                title: value
                    .get("Heading")
                    .and_then(Value::as_str)
                    .unwrap_or("DuckDuckGo")
                    .to_string(),
                url: value
                    .get("AbstractURL")
                    .and_then(Value::as_str)
                    .unwrap_or("https://duckduckgo.com")
                    .to_string(),
                snippet: text.to_string(),
            });
        }
    }
    if let Some(topics) = value.get("RelatedTopics").and_then(Value::as_array) {
        for topic in topics {
            if results.len() >= max_results {
                break;
            }
            if let (Some(text), Some(url)) = (
                topic.get("Text").and_then(Value::as_str),
                topic.get("FirstURL").and_then(Value::as_str),
            ) {
                results.push(SearchResult {
                    title: text.chars().take(80).collect(),
                    url: url.to_string(),
                    snippet: text.to_string(),
                });
            } else if let Some(children) = topic.get("Topics").and_then(Value::as_array) {
                for child in children {
                    if results.len() >= max_results {
                        break;
                    }
                    if let (Some(text), Some(url)) = (
                        child.get("Text").and_then(Value::as_str),
                        child.get("FirstURL").and_then(Value::as_str),
                    ) {
                        results.push(SearchResult {
                            title: text.chars().take(80).collect(),
                            url: url.to_string(),
                            snippet: text.to_string(),
                        });
                    }
                }
            }
        }
    }
    results
}

fn parse_ddg_html(html: &str, max_results: usize) -> Vec<SearchResult> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    static SNIPPET: OnceLock<Regex> = OnceLock::new();
    let link_re = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*class="result__a"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .expect("valid result link regex")
    });
    let snippet_re = SNIPPET.get_or_init(|| {
        Regex::new(r#"(?s)class="result__snippet"[^>]*>(.*?)</(?:a|div)>"#)
            .expect("valid snippet regex")
    });
    let snippets: Vec<String> = snippet_re
        .captures_iter(html)
        .map(|capture| crate::tools::webfetch::clean_html(&capture[1]))
        .collect();
    let mut results = Vec::new();
    for (index, capture) in link_re.captures_iter(html).enumerate() {
        if results.len() >= max_results {
            break;
        }
        let raw_url = capture[1].to_string();
        let title = crate::tools::webfetch::clean_html(&capture[2]);
        if title.is_empty() {
            continue;
        }
        let url = resolve_ddg_url(&raw_url);
        let snippet = snippets.get(index).cloned().unwrap_or_default();
        results.push(SearchResult {
            title,
            url,
            snippet,
        });
    }
    results
}

fn resolve_ddg_url(raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    if let Some(start) = raw.find("uddg=") {
        let value = &raw[start + 5..];
        let value = value.split('&').next().unwrap_or(value);
        return percent_decode(value);
    }
    format!("https:{}", if raw.starts_with("//") { raw } else { &raw })
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r##"<a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fx%3D1&amp;rut=abc">Example A</a>
<a class="result__snippet" href="#">First snippet &amp; more</a>
<a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fb">Example B</a>
<a class="result__snippet" href="#">Second snippet</a>"##;

    #[test]
    fn parses_duckduckgo_html() {
        let results = parse_ddg_html(FIXTURE, 5);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Example A");
        assert_eq!(results[0].url, "https://example.com/a?x=1");
        assert_eq!(results[0].snippet, "First snippet & more");
        assert_eq!(results[1].url, "https://example.org/b");
    }

    #[test]
    fn resolves_redirect_urls() {
        assert_eq!(
            resolve_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2F"),
            "https://example.com/"
        );
        assert_eq!(
            resolve_ddg_url("https://example.com"),
            "https://example.com"
        );
    }

    #[test]
    fn encodes_and_decodes() {
        let encoded = percent_encode("a b&c");
        assert_eq!(encoded, "a+b%26c");
        assert_eq!(percent_decode("a%20b%26c"), "a b&c");
    }
}
