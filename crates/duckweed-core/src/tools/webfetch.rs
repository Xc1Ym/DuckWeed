//! web_fetch tool: fetch a URL as readable text.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

pub async fn run(args: &Value) -> String {
    let Some(url) = args.get("url").and_then(Value::as_str) else {
        return "参数错误：缺少 url".to_string();
    };
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return "参数错误：只支持 http/https URL".to_string();
    }
    let response = match super::http_client().get(url).send().await {
        Ok(response) => response,
        Err(error) => return format!("请求失败：{error}"),
    };
    let status = response.status();
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let body = match response.text().await {
        Ok(body) => body,
        Err(error) => return format!("读取响应失败：{error}"),
    };
    if !status.is_success() {
        return format!("HTTP {}：{}", status.as_u16(), super::truncate(body.trim()));
    }
    let text = if content_type.contains("html") {
        clean_html(&body)
    } else {
        body
    };
    super::truncate(&format!(
        "HTTP {} {}\n{}",
        status.as_u16(),
        final_url,
        text.trim()
    ))
}

/// Strip scripts/styles/tags and decode basic HTML entities.
pub(crate) fn clean_html(html: &str) -> String {
    static SCRIPT: OnceLock<Regex> = OnceLock::new();
    static STYLE: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    let script = SCRIPT.get_or_init(|| {
        Regex::new(r"(?is)<script\b[^>]*>.*?</script>").expect("valid script regex")
    });
    let style = STYLE
        .get_or_init(|| Regex::new(r"(?is)<style\b[^>]*>.*?</style>").expect("valid style regex"));
    let tag = TAG.get_or_init(|| Regex::new(r"(?s)<[^>]+>").expect("valid tag regex"));
    let text = script.replace_all(html, " ");
    let text = style.replace_all(&text, " ");
    let text = tag.replace_all(&text, " ");
    let text = decode_entities(&text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &tail[end + 1..];
        } else if let Some(code) = entity
            .strip_prefix('#')
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|code| *code <= 0x10ffff)
            .and_then(char::from_u32)
        {
            out.push(code);
            rest = &tail[end + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_html_and_decodes_entities() {
        let html = "<html><head><style>p{color:red}</style></head><body><p>Hello &amp; welcome</p><script>x()</script> tail</body></html>";
        let text = clean_html(html);
        assert!(text.contains("Hello & welcome"), "{text}");
        assert!(text.contains("tail"), "{text}");
        assert!(!text.contains("color"), "{text}");
    }

    #[tokio::test]
    async fn reports_missing_or_invalid_url() {
        let missing = run(&serde_json::json!({})).await;
        assert!(missing.contains("url"), "{missing}");
        let invalid = run(&serde_json::json!({"url": "ftp://x"})).await;
        assert!(invalid.contains("http"), "{invalid}");
    }
}
