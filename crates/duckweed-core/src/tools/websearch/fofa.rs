//! FOFA provider: cyberspace asset search, not a general web index.
//!
//! Official API: `GET https://fofa.info/api/v1/search/all` with the `key`,
//! `qbase64`, `fields`, `size` and `page` query parameters; see
//! <https://fofa.info/api>. FOFA searches its own Internet asset index, so the
//! query must use FOFA syntax (`app="Apache"`, `ip="192.0.2.0/24"`, ...);
//! `qbase64` is the standard base64 of that query in UTF-8. The JSON response
//! carries `error`/`errmsg` on failure and `results` as rows of strings in the
//! order of the requested `fields`. Leave `r_type` unset: `r_type=json` makes
//! FOFA return rows as field-keyed objects (numeric ports, `country_name`
//! nested under `location`), which is not the documented array shape.
//!
//! Only fields that every account may read (the API appendix marks them 「无」)
//! are requested: paid fields such as `lastupdatetime` or `product` would turn
//! every query into an error on a free account.

use serde_json::Value;

use super::SearchResult;

/// Default API host; `DUCKWEED_SEARCH_BASE_URL` can point it at a gateway.
pub(super) const DEFAULT_BASE_URL: &str = "https://fofa.info";
/// Environment variables holding the API key, in priority order.
pub(super) const API_KEY_ENV: [&str; 2] = ["FOFA_API_KEY", "FOFA_KEY"];
/// FOFA accepts up to 10,000 rows per page, but every query consumes account
/// F points, so the tool's own result limit stays far below that.
const MAX_COUNT: usize = 100;
/// Requested fields, in response-column order. See the module docs.
const FIELDS: [&str; 10] = [
    "link",
    "host",
    "ip",
    "port",
    "protocol",
    "title",
    "server",
    "country_name",
    "domain",
    "os",
];

/// One search response: the rows plus the total number of matching assets.
pub(super) struct FofaSearch {
    pub(super) results: Vec<SearchResult>,
    /// `size` from the response: how many assets match, not how many rows.
    pub(super) total: Option<u64>,
}

/// One asset search; `count` is clamped to the API limit.
pub(super) async fn search(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    query: &str,
    count: usize,
) -> Result<FofaSearch, String> {
    let url = format!("{}/api/v1/search/all", base_url.trim_end_matches('/'));
    let size = count.clamp(1, MAX_COUNT).to_string();
    let fields = FIELDS.join(",");
    let qbase64 = base64_encode(query);
    // The key travels as a query parameter, so a reqwest error that keeps the
    // request URL would copy it into the transcript; strip the URL from every
    // transport error and redact the key from any server-provided detail.
    // `r_type` stays unset: `r_type=json` switches `results` from the
    // documented rows-in-`fields`-order arrays to field-keyed objects, which
    // `parse` cannot read (and would silently yield an empty search).
    let response = client
        .get(url)
        .query(&[
            ("key", api_key),
            ("qbase64", qbase64.as_str()),
            ("fields", fields.as_str()),
            ("size", size.as_str()),
            ("page", "1"),
        ])
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("FOFA 搜索请求失败：{}", error.without_url()))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("FOFA 搜索读取响应失败：{}", error.without_url()))?;
    if !status.is_success() {
        return Err(status_error(status.as_u16(), &body, api_key));
    }
    let value: Value =
        serde_json::from_str(&body).map_err(|error| format!("FOFA 响应不是 JSON：{error}"))?;
    // FOFA reports most failures in a 200 response, so the body decides.
    if value.get("error").and_then(Value::as_bool).unwrap_or(false) {
        return Err(application_error(&value, api_key));
    }
    parse(&value)
}

/// Turn the API response into results.
///
/// `results` rows must be arrays ordered like `fields` (FOFA's default shape).
/// Any other row shape is an error rather than a silent filter: `r_type=json`
/// returns field-keyed objects and would otherwise look like an empty search.
/// Rows that *are* arrays but carry neither `host` nor `ip` are skipped, and an
/// all-filtered response stays a legitimate "no assets" result.
pub(super) fn parse(value: &Value) -> Result<FofaSearch, String> {
    let total = value.get("size").and_then(Value::as_u64);
    let mut results = Vec::new();
    let Some(rows) = value.get("results") else {
        return Ok(FofaSearch { results, total });
    };
    let Some(rows) = rows.as_array() else {
        return Err(unexpected_rows_message());
    };
    for row in rows {
        let Some(row) = row.as_array() else {
            return Err(unexpected_rows_message());
        };
        let field = |name: &str| {
            FIELDS
                .iter()
                .position(|field| *field == name)
                .and_then(|index| row.get(index))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        };
        let host = field("host");
        let ip = field("ip");
        if host.is_empty() && ip.is_empty() {
            continue;
        }
        let port = field("port");
        // A FOFA row may describe a non-HTTP service, so "url" falls back to
        // the address the asset answers on when there is no web link.
        let endpoint = match (ip.is_empty(), port.is_empty()) {
            (false, false) => format!("{ip}:{port}"),
            (false, true) => ip.to_string(),
            _ => String::new(),
        };
        let title = [field("title"), host, ip]
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or("FOFA")
            .to_string();
        let url = [field("link"), host]
            .into_iter()
            .find(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| endpoint.clone());
        let mut pieces: Vec<&str> = Vec::new();
        if !endpoint.is_empty() {
            pieces.push(endpoint.as_str());
        }
        pieces.extend(
            [
                field("protocol"),
                field("server"),
                field("country_name"),
                field("domain"),
                field("os"),
            ]
            .into_iter()
            .filter(|value| !value.is_empty()),
        );
        results.push(SearchResult {
            title,
            url,
            snippet: pieces.join(" · "),
        });
    }
    Ok(FofaSearch { results, total })
}

/// Explain a `results` shape that is not the documented array-of-arrays.
fn unexpected_rows_message() -> String {
    "FOFA 返回了无法识别的结果格式：results 行不是按 fields 顺序的数组（例如接口返回了 r_type=json 的对象行）"
        .to_string()
}

/// Explain a `{"error": true}` response with FOFA's own `errmsg`.
fn application_error(value: &Value, api_key: &str) -> String {
    let message = value
        .get("errmsg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .unwrap_or("接口返回错误但没有说明原因");
    // Classify the failure before redaction: the key itself may be the only
    // word that identifies an authentication error.
    let hint = error_hint(message);
    format!("FOFA 搜索失败：{}{hint}", redact_secret(message, api_key))
}

/// Remove the key from a message that may echo request details.
///
/// FOFA takes the key as a query parameter, so an upstream proxy or a detailed
/// error page can copy it into the body; transcripts must never carry it.
fn redact_secret(message: &str, api_key: &str) -> String {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return message.to_string();
    }
    message.replace(api_key, "***")
}

/// A short reminder for the failure classes users hit most often.
fn error_hint(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    let mentions = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if mentions(&["f点", "f 点", "fpoint", "f-point", "余额", "quota", "积分"]) {
        "（账户 F 点不足，充值后再试）"
    } else if mentions(&["速度过快", "频繁", "rate limit", "too many", "45012"]) {
        "（请求过于频繁，稍后再试）"
    } else if mentions(&["权限", "会员", "vip", "套餐", "level", "permission", "升级"]) {
        "（当前账户套餐不支持该字段或查询）"
    } else if mentions(&[
        "key",
        "账号",
        "认证",
        "授权",
        "unauthorized",
        "auth",
        "email",
    ]) {
        "（检查 FOFA_API_KEY 是否有效）"
    } else {
        ""
    }
}

/// Explain a non-success status with the API's own error detail when present.
fn status_error(status: u16, body: &str, api_key: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("errmsg")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string());
    // Redact before truncating: a cut through the key would leave its prefix
    // in the transcript.
    let detail: String = redact_secret(&detail, api_key).chars().take(200).collect();
    let hint = match status {
        401 | 403 => "（检查 FOFA_API_KEY 是否有效）",
        429 => "（请求过于频繁或超出配额，稍后再试）",
        _ => "",
    };
    format!("FOFA 搜索失败：HTTP {status}{hint} {detail}")
}

/// Encode the query as standard base64 (RFC 4648 with `=` padding), which is
/// what FOFA expects in `qbase64`.
fn base64_encode(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let bits = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(bits >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(bits >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(bits >> 6) as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[bits as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "error": false,
        "consumed_fpoint": 0,
        "size": 8555,
        "page": 1,
        "mode": "extended",
        "query": "app=\"Apache\"",
        "results": [
            [
                "https://example.com",
                "example.com",
                "203.0.113.10",
                "443",
                "https",
                "Example Site",
                "nginx",
                "United States",
                "example.com",
                "Ubuntu"
            ],
            [
                "",
                "203.0.113.11:8080",
                "203.0.113.11",
                "8080",
                "http",
                "",
                "Apache",
                "China",
                "",
                "CentOS"
            ]
        ]
    }"#;

    #[test]
    fn parses_rows_in_requested_field_order() {
        let value: Value = serde_json::from_str(FIXTURE).expect("json");
        let found = parse(&value).expect("parse");
        assert_eq!(found.total, Some(8555));
        assert_eq!(found.results.len(), 2);
        assert_eq!(found.results[0].title, "Example Site");
        assert_eq!(found.results[0].url, "https://example.com");
        assert_eq!(
            found.results[0].snippet,
            "203.0.113.10:443 · https · nginx · United States · example.com · Ubuntu"
        );
        assert_eq!(found.results[1].title, "203.0.113.11:8080");
        assert_eq!(found.results[1].url, "203.0.113.11:8080");
        assert_eq!(
            found.results[1].snippet,
            "203.0.113.11:8080 · http · Apache · China · CentOS"
        );
    }

    #[test]
    fn an_empty_result_set_still_reports_the_total() {
        let value = serde_json::json!({"error": false, "size": 0, "results": []});
        let found = parse(&value).expect("parse");
        assert!(found.results.is_empty());
        assert_eq!(found.total, Some(0));
        assert!(parse(&serde_json::json!({"error": false}))
            .expect("parse")
            .results
            .is_empty());
    }

    #[test]
    fn array_rows_without_a_host_are_skipped() {
        // Legitimate array rows that carry no address are dropped, but the
        // response is still a normal "no assets" result, not a format error.
        let value = serde_json::json!({
            "error": false,
            "size": 1,
            "results": [["", "", "", "", "", "", "", "", "", ""]]
        });
        let found = parse(&value).expect("parse");
        assert!(found.results.is_empty());
        assert_eq!(found.total, Some(1));
    }

    #[test]
    fn object_rows_are_a_format_error() {
        // `r_type=json` returns field-keyed objects; reporting them as an
        // empty search is what hid the original bug.
        let value = serde_json::json!({
            "error": false,
            "size": 1,
            "results": [{"host": "example.com", "port": 443}]
        });
        let error = parse(&value).err().expect("object rows");
        assert!(error.contains("无法识别的结果格式"), "{error}");

        // A mixed response must not silently drop the object rows either.
        let mixed = serde_json::json!({
            "error": false,
            "size": 2,
            "results": [
                ["https://example.com", "example.com", "203.0.113.10"],
                {"host": "example.org", "port": 80}
            ]
        });
        assert!(parse(&mixed).is_err());
    }

    #[test]
    fn application_errors_surface_errmsg_and_a_hint() {
        let error = application_error(
            &serde_json::json!({
                "error": true,
                "errmsg": "[-401] key is invalid"
            }),
            "secret-key",
        );
        assert!(error.contains("搜索失败"), "{error}");
        assert!(error.contains("key is invalid"), "{error}");
        assert!(error.contains("FOFA_API_KEY"), "{error}");

        let quota = application_error(
            &serde_json::json!({
                "error": true,
                "errmsg": "F点余额不足"
            }),
            "secret-key",
        );
        assert!(quota.contains("F 点"), "{quota}");

        // The real endpoint reports throttling as HTTP 200 + errmsg 45012.
        let throttled = application_error(
            &serde_json::json!({
                "error": true,
                "errmsg": "[45012] 请求速度过快"
            }),
            "secret-key",
        );
        assert!(throttled.contains("过于频繁"), "{throttled}");

        // The real endpoint answers an unknown key this way (HTTP 200).
        let invalid = application_error(
            &serde_json::json!({
                "error": true,
                "errmsg": "[-700] 账号无效"
            }),
            "secret-key",
        );
        assert!(invalid.contains("账号无效"), "{invalid}");
        assert!(invalid.contains("FOFA_API_KEY"), "{invalid}");

        let bare = application_error(&serde_json::json!({"error": true}), "secret-key");
        assert!(bare.contains("没有说明原因"), "{bare}");
    }

    #[test]
    fn error_details_never_echo_the_key() {
        // A proxy or error page may copy the whole request into its message;
        // the key must be replaced before it reaches the transcript.
        let echoed = application_error(
            &serde_json::json!({
                "error": true,
                "errmsg": "bad request: /api/v1/search/all?key=fofa-secret&qbase64=x"
            }),
            "fofa-secret",
        );
        assert!(!echoed.contains("fofa-secret"), "{echoed}");
        assert!(echoed.contains("***"), "{echoed}");

        let status = status_error(
            400,
            r#"{"error":true,"errmsg":"key fofa-secret rejected"}"#,
            "fofa-secret",
        );
        assert!(!status.contains("fofa-secret"), "{status}");
        assert!(status.contains("***"), "{status}");

        // A short/empty key must not mangle an unrelated message.
        assert_eq!(redact_secret("nothing to hide", ""), "nothing to hide");
    }

    #[test]
    fn a_truncated_error_detail_cannot_leak_a_key_prefix() {
        // Put the key across the 200-character cut: redaction must run first,
        // otherwise the retained prefix would survive.
        let body = format!("{}fofa-secret", "x".repeat(195));
        let status = status_error(500, &body, "fofa-secret");
        assert!(!status.contains("fofa-"), "{status}");
        assert!(!status.contains("fofa-secret"), "{status}");
        assert!(status.contains("***"), "{status}");
    }

    #[test]
    fn errors_explain_the_status() {
        let unauthorized = status_error(
            401,
            r#"{"error":true,"errmsg":"Unauthorized"}"#,
            "secret-key",
        );
        assert!(unauthorized.contains("HTTP 401"), "{unauthorized}");
        assert!(unauthorized.contains("FOFA_API_KEY"), "{unauthorized}");
        assert!(unauthorized.contains("Unauthorized"), "{unauthorized}");
        let limited = status_error(429, "", "secret-key");
        assert!(limited.contains("频繁"), "{limited}");
    }

    #[test]
    fn encodes_queries_as_standard_base64() {
        assert_eq!(base64_encode(""), "");
        assert_eq!(base64_encode("a"), "YQ==");
        assert_eq!(base64_encode("ab"), "YWI=");
        assert_eq!(base64_encode("abc"), "YWJj");
        assert_eq!(base64_encode(r#"app="Apache""#), "YXBwPSJBcGFjaGUi");
        assert_eq!(
            base64_encode(r#"title="管理""#),
            "dGl0bGU9IueuoeeQhiI=",
            "UTF-8 queries must be encoded byte-for-byte"
        );
    }
}
