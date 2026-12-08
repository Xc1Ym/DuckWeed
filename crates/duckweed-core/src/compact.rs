//! Context compaction: window budgeting, size accounting, plan building and
//! the summarization request.
//!
//! The trigger is derived from the model's context window, not from a fixed
//! token count: a 128k model must compact far earlier than a 1M one. The plan
//! keeps the newest messages verbatim and summarizes the older span, so a
//! compaction performed mid-task does not throw away the work in progress.

use std::time::Duration;

use harness_llm::{ClientConfig, Message, Role};

/// Window assumed when neither the configuration nor an overflow error names
/// one. Being generous here is safe: an oversized assumption surfaces as one
/// context-overflow error, which the runtime recovers from.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;

/// Cost ceiling for one summarization request.
const MAX_PROMPT_TOKENS: u64 = 600_000;

/// Smallest window the budget arithmetic supports.
const MIN_CONTEXT_WINDOW: u64 = 16_384;

/// Output tokens assumed when the client does not cap the reply.
const DEFAULT_REPLY_TOKENS: u64 = 8_192;

/// Room for the compactor's output and request framing.
const PROMPT_HEADROOM_TOKENS: u64 = 8_192;

/// Compact once the task has been idle for this long (Claude Code style).
pub const IDLE_COMPACT_AFTER: Duration = Duration::from_secs(300);

/// Do not spend a request compacting an almost empty conversation.
pub(crate) const IDLE_COMPACT_MIN_TOKENS: u64 = 8_000;

/// Tool results dominate old contexts; keep only their head in the prompt.
const TOOL_OUTPUT_LIMIT_CHARS: usize = 4_000;

/// Cap for the one-line "what did this task do" description.
const TASK_LINE_LIMIT_CHARS: usize = 80;

/// The token budget derived from one model's context window.
///
/// `reserve` is room for the next reply, `keep_recent` is the newest span sent
/// verbatim after a compaction, and `prompt_budget` bounds the transcript
/// embedded in the summarization request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextBudget {
    pub window: u64,
    pub reserve: u64,
    pub keep_recent: u64,
    pub prompt_budget: u64,
    threshold: u64,
}

impl ContextBudget {
    pub(crate) fn new(window: u64, max_output: Option<u32>) -> Self {
        let window = window.max(MIN_CONTEXT_WINDOW);
        let reply = u64::from(max_output.unwrap_or(DEFAULT_REPLY_TOKENS as u32));
        let reserve = (window / 10)
            .clamp(4_096, 16_384)
            .max(reply.min(window / 4));
        let usable = window.saturating_sub(reserve);
        let prompt_budget = usable
            .saturating_sub(PROMPT_HEADROOM_TOKENS)
            .clamp(4_096, MAX_PROMPT_TOKENS);
        let keep_recent = (window / 8).clamp(2_048, 20_000).min(prompt_budget);
        // Compacting exactly when the summary span would outgrow the prompt
        // budget keeps every older message inside the summary instead of
        // silently dropping its head.
        let threshold = usable.min(prompt_budget + keep_recent);
        Self {
            window,
            reserve,
            keep_recent,
            prompt_budget,
            threshold,
        }
    }

    /// Context size at which automatic compaction starts.
    pub fn threshold(&self) -> u64 {
        self.threshold
    }

    pub fn should_compact(&self, tokens: u64) -> bool {
        tokens >= self.threshold
    }
}

/// One compaction ready to run.
pub(crate) struct CompactionPlan {
    /// `history[split..]` survives verbatim; `history[..split]` is summarized.
    pub split: usize,
    pub prompt: String,
    /// Budget used for `prompt`, carried so the caller can shrink and retry.
    pub prompt_budget: u64,
    pub before_tokens: u64,
}

impl CompactionPlan {
    fn new(history: &[Message], split: usize, prompt_budget: u64) -> Self {
        Self {
            split,
            prompt: compact_prompt(&history[..split], prompt_budget),
            prompt_budget,
            before_tokens: messages_tokens(history),
        }
    }
}

/// Plan a compaction that keeps `budget.keep_recent` tokens verbatim.
///
/// Returns `None` for an empty history. A plan with `split == 0` means the
/// whole history fits in the kept span; callers that want a summary anyway use
/// [`plan_all`].
pub(crate) fn plan(history: &[Message], budget: &ContextBudget) -> Option<CompactionPlan> {
    plan_with(history, budget.keep_recent, budget.prompt_budget)
}

/// Plan with an explicit kept span and prompt budget.
pub(crate) fn plan_with(
    history: &[Message],
    keep_recent: u64,
    prompt_budget: u64,
) -> Option<CompactionPlan> {
    if history.is_empty() {
        return None;
    }
    let split = summary_split(history, keep_recent);
    Some(CompactionPlan::new(history, split, prompt_budget))
}

/// Plan a compaction that summarizes the whole history.
pub(crate) fn plan_all(history: &[Message], prompt_budget: u64) -> Option<CompactionPlan> {
    if history.is_empty() {
        return None;
    }
    Some(CompactionPlan::new(history, history.len(), prompt_budget))
}

/// Index where the summarized prefix ends and the kept tail begins.
fn summary_split(history: &[Message], keep_recent: u64) -> usize {
    if keep_recent == 0 {
        return history.len();
    }
    let mut used = 0;
    let mut index = history.len();
    while index > 0 {
        let cost = message_tokens(&history[index - 1]);
        if used + cost > keep_recent {
            break;
        }
        used += cost;
        index -= 1;
    }
    // A tool result must stay with the assistant turn that requested it, so a
    // cut inside a tool batch moves back to include the call.
    while index > 0 && index < history.len() && history[index].role == Role::Tool {
        index -= 1;
    }
    index
}

/// Rough token estimate: ASCII averages ~4 characters per token, non-ASCII
/// (CJK) roughly one token per character.
pub(crate) fn estimate_tokens(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut wide = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    ascii.div_ceil(4) + wide
}

/// Token estimate for one protocol message (content, tool calls and framing).
pub(crate) fn message_tokens(message: &Message) -> u64 {
    let mut total = estimate_tokens(&message.content) + 4;
    for call in &message.tool_calls {
        total += estimate_tokens(&call.name) + estimate_tokens(&call.arguments) + 4;
    }
    total
}

/// Token estimate for a protocol conversation.
pub fn messages_tokens(messages: &[Message]) -> u64 {
    messages.iter().map(message_tokens).sum()
}

/// Whether an idle finished task deserves a background compaction.
pub fn should_compact_on_idle(idle: Duration, tokens: u64) -> bool {
    idle >= IDLE_COMPACT_AFTER && tokens >= IDLE_COMPACT_MIN_TOKENS
}

/// Human-readable token count used in notices.
pub fn human_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// The message that replaces the summarized span.
pub(crate) fn summary_message(summary: &str) -> Message {
    Message::user(format!(
        "【此前对话摘要】\n{summary}\n\n（以上是更早对话的压缩摘要，请在此基础上继续；需要细节时先向用户确认。）"
    ))
}

/// The summary plus the user turn that opens the kept span.
///
/// Two user messages in a row are rejected by strict providers (Anthropic),
/// so when the kept span starts with a user turn the summary is folded into
/// it instead of being sent as a separate message.
pub(crate) fn summary_message_with_turn(summary: &str, turn: &Message) -> Message {
    Message::user(format!(
        "【此前对话摘要】\n{summary}\n\n（以上是更早对话的压缩摘要，请在此基础上继续；需要细节时先向用户确认。）\n\n【用户当前消息】\n{}",
        turn.content
    ))
}

/// Instructions used for the compaction request.
pub(crate) const COMPACTOR_SYSTEM_PROMPT: &str = r#"你是 AI 编程助手的上下文压缩器。用户会给你一段此前的对话记录。
请把它压缩成可以替代原文的摘要，必须保留：
- 用户的原始需求与目标；
- 已确认的约束、偏好与决策；
- 已修改/创建的文件、关键代码与命令及其结论；
- 尚未完成的工作与下一步。

规则：
- 不要编造对话中没有的信息，不要输出客套话；
- 输出第一行必须是 `TASK: ` 加一句不超过 40 字的中文任务简述（说明这次任务做了什么）；
- 空一行后输出详细摘要，使用紧凑的 Markdown；
- 摘要要显著短于原文，但足以让另一个助手无缝继续工作。"#;

/// Result of one compaction request.
pub(crate) struct Compaction {
    /// One short line describing what the task did.
    pub task: String,
    /// Detailed summary that replaces the old context.
    pub summary: String,
}

/// Render messages as a transcript that fits `budget`, newest first when the
/// budget is tight, because the latest work matters most.
///
/// Shared with the automatic memory extractor ([`crate::auto_memory`]): both
/// requests feed a long conversation to a small tool-less model call and must
/// clip it the same way. A header notes how many older messages were omitted.
pub(crate) fn transcript(messages: &[Message], budget: u64) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut used = 0u64;
    let mut omitted = 0usize;
    for message in messages.iter().rev() {
        let rendered = render_message(message);
        let cost = estimate_tokens(&rendered) + 2;
        if used + cost > budget {
            omitted += 1;
            continue;
        }
        used += cost;
        parts.push(rendered);
    }
    parts.reverse();

    let mut text = String::new();
    if omitted > 0 {
        text.push_str(&format!("（更早的 {omitted} 条消息因长度限制未包含）\n\n"));
    }
    text.push_str(&parts.join("\n\n"));
    text
}

/// Render the conversation for the compaction request.
pub(crate) fn compact_prompt(messages: &[Message], budget: u64) -> String {
    format!(
        "【对话记录开始】\n{}\n【对话记录结束】\n\n请按系统说明压缩以上对话。",
        transcript(messages, budget)
    )
}

fn render_message(message: &Message) -> String {
    let role = match message.role {
        Role::User => "用户",
        Role::Assistant => "助手",
        Role::Tool => "工具",
        Role::System => "系统",
    };
    let mut out = format!("[{role}]\n{}", message.content.trim());
    for call in &message.tool_calls {
        out.push_str(&format!(
            "\n[调用工具 {}] {}",
            call.name,
            clip_chars(call.arguments.trim(), 300)
        ));
    }
    if message.role == Role::Tool {
        let body = message.content.trim();
        let clipped = clip_chars(body, TOOL_OUTPUT_LIMIT_CHARS);
        out = format!("[工具结果]\n{clipped}");
        if clipped.chars().count() < body.chars().count() {
            out.push_str("\n…（工具输出已截断）");
        }
    }
    out
}

/// Split the model output into the one-line task description and the summary.
pub(crate) fn parse_compaction(raw: &str) -> Compaction {
    let mut task: Option<String> = None;
    let mut summary_lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        if task.is_none() {
            if let Some(rest) = strip_task_prefix(line) {
                if !rest.is_empty() {
                    task = Some(clip_chars(rest, TASK_LINE_LIMIT_CHARS));
                    continue;
                }
            }
        }
        summary_lines.push(line);
    }
    let summary = summary_lines.join("\n").trim().to_string();
    let task = task.unwrap_or_else(|| {
        let first = summary
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("对话已压缩");
        clip_chars(first.trim(), TASK_LINE_LIMIT_CHARS)
    });
    Compaction { task, summary }
}

/// Recognise `TASK: x`, `**TASK:** x`, `任务：x` and return the description.
fn strip_task_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim().trim_start_matches(['*', '#', '-', ' ']);
    for prefix in ["TASK:", "Task:", "task:", "任务:", "任务："] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = rest
                .trim()
                .trim_start_matches(['*', ' '])
                .trim_end_matches(['*', ' ']);
            return Some(rest.trim());
        }
    }
    None
}

/// Shorten `text` to `max` characters, marking the cut with an ellipsis.
pub(crate) fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Client configuration for the compaction request: no tools, small output,
/// dedicated system prompt.
pub(crate) fn compactor_config(config: &ClientConfig) -> ClientConfig {
    let mut compact = config.clone();
    compact.tools.clear();
    compact.max_tokens = Some(4096);
    // Compaction should be cheap and predictable, so do not spend reasoning.
    compact.thinking = harness_llm::ThinkingLevel::Off;
    compact.system = Some(COMPACTOR_SYSTEM_PROMPT.to_string());
    compact
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_llm::ToolCall;

    fn sentence(text: &str) -> Message {
        Message::user(text)
    }

    #[test]
    fn estimates_ascii_and_cjk_tokens() {
        assert_eq!(estimate_tokens(""), 0);
        // 40 ASCII chars ~ 10 tokens.
        assert_eq!(estimate_tokens(&"a".repeat(40)), 10);
        // CJK is roughly one token per character.
        assert_eq!(estimate_tokens("你好世界"), 4);
        // Mixed text keeps both fractions: 你好 (2 wide) + 5 ASCII chars -> 2.
        assert_eq!(estimate_tokens("你好 abcd"), 2 + 2);
    }

    #[test]
    fn adds_framing_and_tool_call_overhead() {
        let mut message = Message::assistant_with_tool_calls(
            "ok",
            vec![ToolCall::new("c1", "bash", "{\"command\":\"ls\"}")],
        );
        message.tool_call_id = None;
        let tokens = messages_tokens(&[message]);
        assert!(tokens > estimate_tokens("ok"), "{tokens}");
    }

    #[test]
    fn scales_the_budget_with_the_window() {
        let million = ContextBudget::new(1_000_000, None);
        let small = ContextBudget::new(128_000, None);
        let tiny = ContextBudget::new(32_000, None);

        assert_eq!(million.window, 1_000_000);
        assert_eq!(small.window, 128_000);
        assert_eq!(tiny.window, 32_000);

        // The threshold and the prompt both have to fit inside the window,
        // with headroom for the reply.
        for budget in [million, small, tiny] {
            assert!(
                budget.threshold() + budget.reserve <= budget.window,
                "threshold must leave room for the reply: {budget:?}"
            );
            assert!(
                budget.prompt_budget + budget.reserve <= budget.window,
                "the summary request must fit: {budget:?}"
            );
            assert!(
                budget.keep_recent <= budget.prompt_budget,
                "kept span must fit the request: {budget:?}"
            );
            // A bigger window never compacts earlier than a smaller one.
            assert!(budget.threshold() > budget.window / 2, "{budget:?}");
        }
        assert!(million.threshold() > small.threshold());
        assert!(small.threshold() > tiny.threshold());
    }

    #[test]
    fn compacts_at_the_threshold_and_not_before() {
        let budget = ContextBudget::new(128_000, None);
        assert!(!budget.should_compact(budget.threshold() - 1));
        assert!(budget.should_compact(budget.threshold()));
    }

    #[test]
    fn a_large_output_reservation_shrinks_the_prompt() {
        let with_reply = ContextBudget::new(128_000, Some(32_000));
        let plain = ContextBudget::new(128_000, None);
        assert!(with_reply.reserve > plain.reserve);
        assert!(with_reply.prompt_budget < plain.prompt_budget);
    }

    #[test]
    fn keeps_the_newest_messages_verbatim() {
        let big = "a".repeat(4 * 20_000); // ~20k tokens, larger than the kept span
        let history = vec![
            sentence("旧任务"),
            Message::assistant(&big),
            sentence("新任务"),
            Message::assistant("新结论"),
        ];
        let budget = ContextBudget::new(128_000, None);
        let plan = plan(&history, &budget).expect("plan");
        assert_eq!(
            plan.split,
            history.len() - 2,
            "only the newest exchange stays"
        );
        assert!(plan.prompt.contains("旧任务"), "{}", plan.prompt);
        assert!(!plan.prompt.contains("新结论"), "{}", plan.prompt);
    }

    #[test]
    fn never_starts_the_kept_tail_with_a_tool_result() {
        let mut call = Message::assistant_with_tool_calls(
            "",
            vec![ToolCall::new("c1", "read", "{\"path\":\"a.txt\"}")],
        );
        call.tool_call_id = None;
        let history = vec![
            sentence("旧任务"),
            call,
            Message::tool_result("c1", "文件内容"),
            Message::assistant("读完了"),
        ];
        // A budget that fits the last two messages but also swallows the tool
        // result: the cut must move back to include the assistant call.
        let keep = messages_tokens(&history[2..]) + 1;
        let plan = plan_with(&history, keep, 10_000).expect("plan");
        assert_eq!(plan.split, 1, "the call and its result stay together");
        assert!(plan.prompt.contains("旧任务"), "{}", plan.prompt);
    }

    #[test]
    fn plan_all_summarizes_everything() {
        let history = vec![sentence("只有一条")];
        let plan = plan_all(&history, 1_000).expect("plan");
        assert_eq!(plan.split, 1);
        assert!(plan.prompt.contains("只有一条"));
    }

    #[test]
    fn an_empty_history_has_no_plan() {
        assert!(plan(&[], &ContextBudget::new(128_000, None)).is_none());
        assert!(plan_all(&[], 1_000).is_none());
    }

    #[test]
    fn compacts_on_idle_only_with_enough_context() {
        assert!(!should_compact_on_idle(
            IDLE_COMPACT_AFTER - Duration::from_secs(1),
            IDLE_COMPACT_MIN_TOKENS,
        ));
        assert!(!should_compact_on_idle(
            IDLE_COMPACT_AFTER,
            IDLE_COMPACT_MIN_TOKENS - 1,
        ));
        assert!(should_compact_on_idle(
            IDLE_COMPACT_AFTER,
            IDLE_COMPACT_MIN_TOKENS,
        ));
    }

    #[test]
    fn formats_token_counts() {
        assert_eq!(human_tokens(999), "999");
        assert_eq!(human_tokens(1_500), "1.5k");
        assert_eq!(human_tokens(750_000), "750.0k");
        assert_eq!(human_tokens(1_200_000), "1.2M");
    }

    #[test]
    fn prompt_contains_roles_and_ends_with_instruction() {
        let prompt = compact_prompt(
            &[sentence("做一个功能"), Message::assistant("好的")],
            10_000,
        );
        assert!(prompt.starts_with("【对话记录开始】"), "{prompt}");
        assert!(prompt.contains("[用户]"), "{prompt}");
        assert!(prompt.contains("[助手]"), "{prompt}");
        assert!(prompt.contains("请按系统说明压缩以上对话。"), "{prompt}");
    }

    #[test]
    fn prompt_clips_long_tool_output() {
        let long = "x".repeat(TOOL_OUTPUT_LIMIT_CHARS + 100);
        let mut tool = Message::tool_result("call_1", long);
        tool.tool_call_id = Some("call_1".into());
        let prompt = compact_prompt(&[sentence("跑命令"), tool], 10_000);
        assert!(prompt.contains("工具输出已截断"), "{prompt}");
        assert!(prompt.chars().count() < TOOL_OUTPUT_LIMIT_CHARS + 500);
    }

    #[test]
    fn prompt_keeps_newest_messages_when_over_budget() {
        let filler = "a".repeat(4 * 20_000); // ~20k tokens each
        let messages = vec![
            sentence(&filler),
            sentence(&filler),
            sentence(&filler),
            sentence("最新的问题"),
        ];
        let prompt = compact_prompt(&messages, 50_000);
        assert!(prompt.contains("最新的问题"), "newest message kept");
        assert!(prompt.contains("未包含"), "older messages noted as omitted");
    }

    #[test]
    fn parses_task_line_variants() {
        for raw in [
            "TASK: 实现压缩功能\n\n详细摘要",
            "**TASK:** 实现压缩功能\n\n详细摘要",
            "任务：实现压缩功能\n\n详细摘要",
        ] {
            let compaction = parse_compaction(raw);
            assert_eq!(compaction.task, "实现压缩功能", "{raw}");
            assert_eq!(compaction.summary, "详细摘要", "{raw}");
        }
    }

    #[test]
    fn falls_back_to_first_line_without_task() {
        let compaction = parse_compaction("## 摘要\n- 完成了压缩功能");
        assert_eq!(compaction.task, "## 摘要");
        assert!(compaction.summary.contains("完成了压缩功能"));
    }

    #[test]
    fn summary_message_explains_the_replacement() {
        let message = summary_message("摘要内容");
        assert_eq!(message.role, Role::User);
        assert!(message.content.contains("此前对话摘要"));
        assert!(message.content.contains("摘要内容"));
    }

    #[test]
    fn compactor_config_removes_tools_and_adds_system_prompt() {
        let config = ClientConfig {
            api_format: harness_llm::ApiFormat::OpenAiChat,
            base_url: "https://example.com".into(),
            api_key: "k".into(),
            model: "m".into(),
            system: Some("old".into()),
            max_tokens: None,
            thinking: harness_llm::ThinkingLevel::Off,
            tools: vec![harness_llm::ToolDefinition::new(
                "bash",
                "run",
                serde_json::json!({"type": "object"}),
            )],
        };
        let compact = compactor_config(&config);
        assert!(compact.tools.is_empty());
        assert_eq!(compact.max_tokens, Some(4096));
        assert!(compact
            .system
            .as_deref()
            .is_some_and(|system| system.contains("上下文压缩器")));
        assert_eq!(compact.thinking, harness_llm::ThinkingLevel::Off);
        // The source config is untouched.
        assert_eq!(config.tools.len(), 1);
        assert_eq!(config.max_tokens, None);
    }
}
