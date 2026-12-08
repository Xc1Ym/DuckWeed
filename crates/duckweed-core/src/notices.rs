//! User-facing notices shared by the TUI and the line-based front-end.

use harness_llm::{ThinkingFallback, ThinkingFallbackKind};

/// What to tell the user when an endpoint refused the requested thinking
/// configuration and the request was retried with a weaker one.
pub fn thinking_fallback(fallback: ThinkingFallback) -> String {
    let requested = fallback.requested.label();
    let effective = fallback.effective.label();
    if !fallback.effective.is_on() {
        return format!("端点拒绝了思考参数（{requested}），本次已按「关闭」重试。");
    }
    match fallback.kind {
        ThinkingFallbackKind::Level => format!(
            "端点不支持「{requested}」思考强度，本次已自动降到「{effective}」（可用 /think 调整）。"
        ),
        ThinkingFallbackKind::Protocol => {
            format!("端点不支持当前的思考协议，已改用兼容模式（强度：「{effective}」）。")
        }
    }
}
