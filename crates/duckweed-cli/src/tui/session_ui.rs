//! Session persistence from the UI side (`/resume` data, saving/restoring
//! sessions), the usage/cost panel and token accounting.

use super::*;

impl App {
    /// Current context size in tokens: the provider's report when available,
    /// otherwise an estimate over the protocol history.
    pub(super) fn context_tokens(&self) -> u64 {
        self.last_input_tokens
            .unwrap_or_else(|| self.session.estimated_tokens())
    }

    pub(super) fn cost_lines(&self) -> Vec<Line<'static>> {
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(
                " {:<30} {:>6} {:>14} {:>14}",
                "模型", "请求", "输入 tokens", "输出 tokens"
            ),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        let mut total_requests = 0u64;
        let mut total_input = 0u64;
        let mut total_output = 0u64;
        for (model, stat) in &self.stats {
            let input = stat.usage.input_tokens.unwrap_or(0);
            let output = stat.usage.output_tokens.unwrap_or(0);
            total_requests += stat.requests;
            total_input += input;
            total_output += output;
            let shown: String = model.chars().take(30).collect();
            lines.push(Line::from(format!(
                " {:<30} {:>6} {:>14} {:>14}",
                shown, stat.requests, input, output
            )));
        }
        lines.push(Line::from(""));
        let tokens = self.context_tokens();
        let budget = self.session.context_budget();
        lines.push(Line::from(Span::styled(
            format!(
                " 上下文：约 {} / {} tokens{}",
                compact::human_tokens(tokens),
                compact::human_tokens(budget.window),
                if self.session.is_compacting() {
                    "（压缩中）".to_string()
                } else {
                    format!(
                        "（自动压缩阈值 {}）",
                        compact::human_tokens(budget.threshold())
                    )
                }
            ),
            Style::default().fg(Color::DarkGray),
        )));
        if self.stats.is_empty() {
            lines.push(Line::from(" 暂无请求"));
        } else {
            lines.push(Line::from(format!(
                " {:<30} {:>6} {:>14} {:>14}",
                "合计", total_requests, total_input, total_output
            )));
        }
        lines
    }

    pub(super) fn has_conversation(&self) -> bool {
        self.messages
            .iter()
            .any(|entry| matches!(entry.role, RoleKind::User | RoleKind::Assistant))
    }

    /// Persist the conversation; a failure is reported in the transcript
    /// instead of being dropped, and the previous archive stays intact.
    pub(super) fn save_session(&mut self) {
        if cfg!(test) {
            return;
        }
        let Some(data) = self.session_data() else {
            return;
        };
        if let Err(error) = session::save(&data) {
            self.flash(format!("保存会话失败：{error}"));
        }
    }

    /// Snapshot of what `/resume` restores.
    ///
    /// The runtime supplies the protocol history, session identity, provider
    /// config, usage and context window. The transcript rows are filled in on
    /// top because they are the TUI's own rendering: system notices (hints,
    /// unknown-command replies) are skipped, while tool calls/results are kept
    /// with the details the collapsed lines need. Empty assistant placeholders
    /// left behind by tool-only rounds are dropped as well.
    pub(super) fn session_data(&self) -> Option<SessionData> {
        if !self.has_conversation() {
            return None;
        }
        let mut data = self.session.snapshot()?;
        data.messages = self.transcript_messages();
        Some(data)
    }

    /// The transcript rows the archive keeps for `/resume` rendering.
    fn transcript_messages(&self) -> Vec<StoredMessage> {
        self.messages
            .iter()
            .filter(|entry| match entry.role {
                RoleKind::User | RoleKind::Error | RoleKind::Tool => true,
                RoleKind::Assistant => !entry.content.trim().is_empty(),
                RoleKind::System => false,
            })
            .map(|entry| {
                let mut stored = StoredMessage {
                    role: match entry.role {
                        RoleKind::User => "user",
                        RoleKind::Assistant => "assistant",
                        RoleKind::Tool => "tool",
                        RoleKind::Error => "error",
                        RoleKind::System => "system",
                    }
                    .to_string(),
                    content: entry.content.clone(),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    tool: None,
                    reasoning: Vec::new(),
                };
                if let Some(tool) = &entry.tool {
                    stored.content.clear();
                    stored.tool = Some(session::StoredToolInfo {
                        name: tool.name.clone(),
                        arguments: tool.arguments.clone(),
                        output: tool.output.clone(),
                        elapsed_ms: tool
                            .elapsed
                            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
                    });
                }
                stored
            })
            .collect()
    }

    pub(super) fn apply_session(&mut self, data: SessionData) {
        self.messages = Vec::new();
        for stored in &data.messages {
            let role = match stored.role.as_str() {
                "user" => RoleKind::User,
                "assistant" => RoleKind::Assistant,
                "tool" => RoleKind::Tool,
                "error" => RoleKind::Error,
                _ => RoleKind::System,
            };
            let entry = if role == RoleKind::Tool {
                match stored.tool.clone() {
                    Some(info) => {
                        let mut record =
                            ToolRecord::new(info.name, info.arguments, self.expand_tools);
                        record.output = info.output;
                        record.elapsed = info.elapsed_ms.map(Duration::from_millis);
                        ChatEntry::tool(record)
                    }
                    // Sessions written before tool details were stored only
                    // have the rendered line.
                    None => ChatEntry::new(RoleKind::Tool, stored.content.clone()),
                }
            } else {
                ChatEntry::new(role, stored.content.clone())
            };
            self.messages.push(entry);
        }
        self.session.restore_archive(&data);
        self.clear_approvals();
        self.last_input_tokens = None;
        self.task_finished_at = None;
        self.compacted_this_task = false;
        self.session.reset_compaction();
        self.auto_scroll = true;
        self.scroll = 0;
        self.flash(format!("已恢复对话（{} 条消息）", data.messages.len()));
    }
}
