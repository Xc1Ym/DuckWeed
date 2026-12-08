//! Chat screen: transcript rendering, status bar, prompt submission, queued
//! messages, tool rows, text selection and clipboard support.

use super::*;

use super::panels::{
    draw_approval_panel, draw_command_palette, draw_modal_panel, draw_plan_panel,
    draw_selection_panel, duckweed_logo, place_cursor, render_input,
};

use super::skills_mcp::mcp_mark;
use super::skills_mcp::{McpPanelRow, SkillPanelRow};

/// Interval between the dots of the "思考中…" animation. Slow on purpose: the
/// label should read calmly instead of flickering every frame.
pub(super) const THINKING_DOT_INTERVAL: Duration = Duration::from_millis(600);

pub(super) fn mode_color(mode: PermissionMode) -> Color {
    match mode {
        PermissionMode::Plan => Color::Magenta,
        PermissionMode::Manual => Color::Yellow,
        PermissionMode::Auto => Color::Green,
        PermissionMode::AcceptEdits => Color::Cyan,
    }
}

pub(super) fn relative_time(updated_at: u64) -> String {
    let diff = session::now_secs().saturating_sub(updated_at);
    if diff < 60 {
        "刚刚".to_string()
    } else if diff < 3600 {
        format!("{} 分钟", diff / 60)
    } else if diff < 86_400 {
        format!("{} 小时", diff / 3600)
    } else {
        format!("{} 天", diff / 86_400)
    }
}

/// Text covered by a selection: display columns are clipped per line and
/// trailing blanks are dropped, so copying never drags in padding.
pub(super) fn selection_text(lines: &[Line<'static>], selection: Selection) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let (start, end) = selection.normalized();
    let first_line = start.line.min(lines.len() - 1);
    let last_line = end.line.min(lines.len() - 1);
    let mut rows: Vec<String> = Vec::new();
    for (offset, line) in lines[first_line..=last_line].iter().enumerate() {
        let index = first_line + offset;
        let from = if index == first_line { start.column } else { 0 };
        let to = if index == last_line {
            end.column
        } else {
            usize::MAX
        };
        let mut text = String::new();
        let mut column = 0usize;
        for span in &line.spans {
            for ch in span.content.chars() {
                let width = ch.width().unwrap_or(0);
                let char_start = column;
                let char_end = column + width;
                column = char_end;
                if char_end > from && char_start <= to {
                    text.push(ch);
                }
            }
        }
        rows.push(text.trim_end().to_string());
    }
    while rows.len() > 1 && rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows.join("\n")
}

/// Paint the selection by reversing the style of every covered cell.
pub(super) fn apply_selection(lines: &mut [Line<'static>], selection: Selection) {
    if lines.is_empty() || selection.is_empty() {
        return;
    }
    let (start, end) = selection.normalized();
    let first_line = start.line.min(lines.len() - 1);
    let last_line = end.line.min(lines.len() - 1);
    for (offset, line) in lines[first_line..=last_line].iter_mut().enumerate() {
        let index = first_line + offset;
        let from = if index == first_line { start.column } else { 0 };
        let to = if index == last_line {
            end.column
        } else {
            usize::MAX
        };
        *line = highlight_line(std::mem::take(line), from, to);
    }
}

pub(super) fn highlight_line(line: Line<'static>, from: usize, to: usize) -> Line<'static> {
    let width: usize = line
        .spans
        .iter()
        .flat_map(|span| span.content.chars())
        .map(|ch| ch.width().unwrap_or(0))
        .sum();
    if from > to || from >= width {
        return line;
    }
    let last = to.min(width.saturating_sub(1));
    let marked_style = Style::default().add_modifier(Modifier::REVERSED);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut column = 0usize;
    for span in line.spans {
        let style = span.style;
        let mut before = String::new();
        let mut marked = String::new();
        let mut after = String::new();
        for ch in span.content.chars() {
            let char_width = ch.width().unwrap_or(0);
            if char_width == 0 {
                // Combining marks follow the region of the previous char.
                if !after.is_empty() {
                    after.push(ch);
                } else if !marked.is_empty() {
                    marked.push(ch);
                } else {
                    before.push(ch);
                }
                continue;
            }
            let char_start = column;
            let char_end = column + char_width;
            column = char_end;
            if char_end - 1 < from || char_start > last {
                if char_start > last {
                    after.push(ch);
                } else {
                    before.push(ch);
                }
            } else {
                marked.push(ch);
            }
        }
        if !before.is_empty() {
            spans.push(Span::styled(before, style));
        }
        if !marked.is_empty() {
            spans.push(Span::styled(marked, style.patch(marked_style)));
        }
        if !after.is_empty() {
            spans.push(Span::styled(after, style));
        }
    }
    Line::from(spans)
}

/// Where a copy ended up, so the UI can tell the user how to paste it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyTarget {
    /// A native clipboard tool accepted the text.
    Clipboard,
    /// tmux's paste buffer holds the text (paste with prefix + ]).
    TmuxBuffer,
    /// Text was sent with OSC 52 for the terminal to copy.
    Osc52,
}

/// Copy text through the platform clipboard, falling back to the tmux buffer
/// and then OSC 52 (the same ladder Claude Code uses).
pub(super) fn copy_to_clipboard(text: &str) -> Result<CopyTarget, String> {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    let mut last_error = "未找到可用的剪贴板工具".to_string();
    for entry in candidates {
        let (program, args) = *entry;
        match spawn_with_input(program, args, text) {
            Ok(()) => return Ok(CopyTarget::Clipboard),
            Err(error) => last_error = format!("{program}: {error}"),
        }
    }
    if std::env::var_os("TMUX").is_some() {
        match spawn_with_input("tmux", &["load-buffer", "-"], text) {
            Ok(()) => return Ok(CopyTarget::TmuxBuffer),
            Err(error) => last_error = format!("{last_error}; tmux: {error}"),
        }
    }
    if send_osc52(text).is_ok() {
        return Ok(CopyTarget::Osc52);
    }
    Err(last_error)
}

/// Send the selection to the terminal itself (works over SSH without a local
/// clipboard binary). tmux needs the passthrough wrapper.
pub(super) fn send_osc52(text: &str) -> Result<(), String> {
    use std::io::IsTerminal as _;
    if !io::stdout().is_terminal() {
        return Err("非终端环境".to_string());
    }
    let payload = base64_encode(text.as_bytes());
    let sequence = if std::env::var_os("TMUX").is_some() {
        format!("\x1bPtmux;\x1b\x1b]52;c;{payload}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{payload}\x07")
    };
    let mut out = io::stdout().lock();
    out.write_all(sequence.as_bytes())
        .map_err(|error| error.to_string())?;
    out.flush().map_err(|error| error.to_string())
}

pub(super) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0] as u32;
        let second = chunk.get(1).copied().unwrap_or(0) as u32;
        let third = chunk.get(2).copied().unwrap_or(0) as u32;
        let combined = (first << 16) | (second << 8) | third;
        out.push(TABLE[(combined >> 18) as usize & 63] as char);
        out.push(TABLE[(combined >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(combined >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[combined as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(super) fn spawn_with_input(program: &str, args: &[&str], text: &str) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|error| error.to_string())?;
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("退出码 {:?}", status.code()))
    }
}

/// Lines of one tool output shown when expanded; longer outputs are clipped.
pub(super) const MAX_TOOL_DISPLAY_LINES: usize = 200;

/// Collapsed tool call: one summary line. Expanded: the full command and the
/// full (already output-capped) result, wrapped to the transcript width.
pub(super) fn render_tool_entry(tool: &ToolRecord, width: usize) -> Vec<Line<'static>> {
    let width = width.max(8);
    let marker = if tool.expanded { "▾" } else { "▸" };
    let mut header = vec![
        Span::styled(marker, Style::default().fg(Color::Cyan)),
        Span::raw(" "),
        Span::styled(
            tool.name.clone(),
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    let summary = tool.argument_summary();
    if !summary.is_empty() {
        header.push(Span::raw("  "));
        header.push(Span::styled(summary, Style::default().fg(Color::Gray)));
    }
    if let Some(elapsed) = tool.elapsed {
        header.push(Span::raw(" · "));
        header.push(Span::styled(
            format_duration(elapsed),
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        header.push(Span::raw(" · "));
        header.push(Span::styled(
            tool.running_label(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    let mut lines = vec![Line::from(header)];
    if !tool.expanded {
        return lines;
    }

    let detail = tool.argument_detail();
    if !detail.is_empty() {
        for wrapped in wrap_text(&detail, width.saturating_sub(2)) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(Color::Gray),
            )));
        }
    }
    if let Some(output) = &tool.output {
        let total = output.lines().count();
        for raw in output.lines().take(MAX_TOOL_DISPLAY_LINES) {
            for wrapped in wrap_text(raw, width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
        if total > MAX_TOOL_DISPLAY_LINES {
            lines.push(Line::from(Span::styled(
                format!("  …（还有 {} 行未显示）", total - MAX_TOOL_DISPLAY_LINES),
                Style::default().fg(Color::DarkGray),
            )));
        }
        if output.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (无输出)",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    lines
}

/// Total time spent in a run of tool calls.
///
/// Finished calls add their exact duration; the one still running adds the time
/// it has been going, so the number keeps climbing instead of restarting when
/// the call ends.
pub(super) fn tool_run_elapsed(entries: &[ChatEntry]) -> Option<Duration> {
    let mut total = Duration::ZERO;
    let mut any = false;
    for entry in entries {
        let Some(tool) = entry.tool.as_ref() else {
            continue;
        };
        match (tool.elapsed, tool.started) {
            (Some(elapsed), _) => {
                total += elapsed;
                any = true;
            }
            (None, Some(started)) => {
                total += started.elapsed();
                any = true;
            }
            (None, None) => {}
        }
    }
    any.then_some(total)
}

pub(super) fn tool_run_running(entries: &[ChatEntry]) -> bool {
    entries.iter().any(|entry| {
        entry
            .tool
            .as_ref()
            .is_some_and(|tool| tool.output.is_none())
    })
}

/// One-line summary of several consecutive tool calls.
pub(super) fn tool_run_names(entries: &[ChatEntry]) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for entry in entries {
        let Some(tool) = entry.tool.as_ref() else {
            continue;
        };
        match counts.iter_mut().find(|(name, _)| *name == tool.name) {
            Some((_, count)) => *count += 1,
            None => counts.push((tool.name.clone(), 1)),
        }
    }
    counts
        .into_iter()
        .map(|(name, count)| {
            if count > 1 {
                format!("{name}×{count}")
            } else {
                name
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn tool_run_status(entries: &[ChatEntry]) -> String {
    let elapsed = tool_run_elapsed(entries);
    if tool_run_running(entries) {
        return match elapsed {
            Some(elapsed) => format!("执行中… {}", format_duration(elapsed)),
            None => "执行中…".to_string(),
        };
    }
    elapsed.map(format_duration).unwrap_or_default()
}

/// Collapsed run of tool calls: a single line, however many calls it holds.
pub(super) fn render_tool_run_collapsed(entries: &[ChatEntry], width: usize) -> Line<'static> {
    let names = tool_run_names(entries);
    let status = tool_run_status(entries);
    let text = format!("▸ {} 个工具调用  {names} · {status}", entries.len());
    Line::from(Span::styled(
        truncate_chars(&text, width.max(8)),
        Style::default().fg(Color::Gray),
    ))
}

/// Expanded run: a header line plus each call with its full command/output.
pub(super) fn render_tool_run_expanded(entries: &[ChatEntry], width: usize) -> Vec<Line<'static>> {
    let width = width.max(8);
    let mut lines = vec![Line::from(vec![
        Span::styled("▾ ", Style::default().fg(Color::Cyan)),
        Span::styled(
            format!("{} 个工具调用", entries.len()),
            Style::default().fg(Color::LightBlue),
        ),
        Span::raw(" · "),
        Span::styled(
            tool_run_status(entries),
            Style::default().fg(Color::DarkGray),
        ),
    ])];
    for entry in entries {
        let Some(tool) = entry.tool.as_ref() else {
            continue;
        };
        let mut header = vec![
            Span::styled("  • ", Style::default().fg(Color::Cyan)),
            Span::styled(
                tool.name.clone(),
                Style::default()
                    .fg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        let summary = tool.argument_summary();
        if !summary.is_empty() {
            header.push(Span::raw("  "));
            header.push(Span::styled(summary, Style::default().fg(Color::Gray)));
        }
        header.push(Span::raw(" · "));
        header.push(Span::styled(
            tool.elapsed
                .map(format_duration)
                .unwrap_or_else(|| tool.running_label()),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::from(header));

        let detail = tool.argument_detail();
        if !detail.is_empty() {
            for wrapped in wrap_text(&detail, width.saturating_sub(6)) {
                lines.push(Line::from(Span::styled(
                    format!("      {wrapped}"),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
        if let Some(output) = &tool.output {
            let total = output.lines().count();
            for raw in output.lines().take(MAX_TOOL_DISPLAY_LINES) {
                for wrapped in wrap_text(raw, width.saturating_sub(6)) {
                    lines.push(Line::from(Span::styled(
                        format!("      {wrapped}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            if total > MAX_TOOL_DISPLAY_LINES {
                lines.push(Line::from(Span::styled(
                    format!(
                        "      …（还有 {} 行未显示）",
                        total - MAX_TOOL_DISPLAY_LINES
                    ),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }
    lines
}

/// Prefix one rendered Markdown line with the transcript indent; blank lines
/// stay empty so no trailing spaces are written.
pub(super) fn indent_line(mut line: Line<'static>, indent: &'static str) -> Line<'static> {
    if line.spans.is_empty() {
        return line;
    }
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::raw(indent));
    spans.append(&mut line.spans);
    Line::from(spans)
}

impl App {
    /// Copy text and report where it went (clipboard, tmux buffer or OSC 52).
    pub(super) fn copy_and_report(&mut self, text: &str) {
        let count = text.chars().count();
        match copy_to_clipboard(text) {
            Ok(CopyTarget::Clipboard) => self.flash(format!("已复制 {count} 个字符到剪贴板")),
            Ok(CopyTarget::TmuxBuffer) => {
                self.flash(format!(
                    "已复制 {count} 个字符到 tmux 缓冲区（prefix + ] 粘贴）"
                ));
            }
            Ok(CopyTarget::Osc52) => self.flash(format!(
                "已通过 OSC 52 发送 {count} 个字符（粘贴失败时改用终端原生选择）"
            )),
            Err(error) => self.flash(format!("复制失败：{error}")),
        }
    }

    /// Plain text of the latest assistant answer, used by `/copy` and the
    /// copy shortcut when nothing is selected.
    pub(super) fn last_assistant_text(&self) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find(|entry| entry.role == RoleKind::Assistant && !entry.content.trim().is_empty())
            .map(|entry| entry.content.as_str())
    }

    pub(super) fn copy_last_answer(&mut self) {
        match self.last_assistant_text() {
            Some(text) => {
                let text = text.to_string();
                self.copy_and_report(&text);
            }
            None => self.flash("没有可复制的回答".to_string()),
        }
    }

    /// Copy the active selection, else the last assistant answer.
    pub(super) fn copy_selection_or_answer(&mut self) {
        if let Some(selection) = self.selection.take() {
            let width = self
                .messages_area
                .map(|area| area.width as usize)
                .unwrap_or(80);
            let lines = self.render_messages(width);
            let text = selection_text(&lines, selection);
            if !text.trim().is_empty() {
                self.copy_and_report(&text);
                return;
            }
        }
        self.copy_last_answer();
    }

    /// Queue a message for the running agent instead of interrupting it.
    pub(super) fn queue_message(&mut self) {
        let text = self.input.take().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.queued.push(text.clone());
        if self.session.steer(vec![text.clone()]) {
            self.flash("已排队：下一请求前送达（Ctrl-S 立即发送）".to_string());
            return;
        }
        // No running loop to steer (race with the end of a run): send it as the
        // next user message instead of losing it.
        self.queued.pop();
        self.input.set_text(&text);
        self.flash("这一轮已结束，按 Enter 发送".to_string());
    }

    /// `Ctrl-S`: stop the running turn now and send the draft instead of
    /// waiting for the round to finish.
    ///
    /// Queued messages were already handed to the agent for its next request.
    /// Interrupting drops that channel, so they are taken back here and sent
    /// ahead of the draft, in the order the user wrote them.
    pub(super) fn send_now(&mut self, tx: &mpsc::Sender<AppMsg>) {
        if self.session.is_compacting() {
            self.flash("正在压缩上下文，稍后再发送".to_string());
            return;
        }
        let draft = self.input.take().trim().to_string();
        let mut texts = std::mem::take(&mut self.queued);
        if !draft.is_empty() {
            texts.push(draft);
        }
        if !self.session.is_streaming() {
            // Idle: the chord is just Enter (a queued backlog is sent too).
            if !texts.is_empty() {
                self.submit_text(texts.join("\n\n"), tx);
            }
            return;
        }
        if texts.is_empty() {
            self.flash("没有要发送的内容（Ctrl-X 强制停止）".to_string());
            return;
        }
        // Stop the run first: the next prompt must not race the old generation.
        // This keeps what was streamed so far in the protocol history, marked
        // as interrupted, so the model knows where the turn was cut.
        self.stop_run("用户打断", "已打断");
        self.flash("已打断当前轮，立即发送".to_string());
        self.submit_text(texts.join("\n\n"), tx);
    }

    /// Esc while idle/busy: take the last queued message back into the input.
    pub(super) fn take_back_queued(&mut self) -> bool {
        let Some(text) = self.queued.pop() else {
            return false;
        };
        self.input.set_text(&text);
        self.flash("已取回排队消息".to_string());
        true
    }

    pub(super) fn finish_steering(&mut self) {
        if !self.queued.is_empty() {
            // Never drop what the user typed: leave it in the queue and put the
            // newest one back into the input box.
            let count = self.queued.len();
            let last = self.queued.pop().unwrap_or_default();
            self.input.set_text(&last);
            self.flash(format!(
                "还有 {count} 条未送达，已放回输入框（Esc 可取回其余）"
            ));
        }
    }

    /// Esc in the idle chat: drop a pending selection, otherwise jump to the
    /// bottom of the transcript.
    pub(super) fn escape_idle(&mut self) {
        if self.selection.take().is_some() {
            return;
        }
        if self.take_back_queued() {
            return;
        }
        self.auto_scroll = true;
    }

    pub(super) fn submit(&mut self, tx: &mpsc::Sender<AppMsg>) {
        // A panel may be waiting for a value (an API key, a path, a note): the
        // input box belongs to it until Enter saves or Esc cancels.
        if self.pending_input.is_some() {
            let value = self.input.take().trim().to_string();
            self.apply_pending_input(&value, tx);
            return;
        }
        if self.session.is_busy() {
            return;
        }
        let text = self.input.take().trim().to_string();
        self.submit_text(text, tx);
    }

    /// Commit `text` as the user turn and start a run.
    ///
    /// Shared by Enter, the idle send-now chord and the send-now path that
    /// follows an interrupt; the caller decides where the text came from.
    pub(super) fn submit_text(&mut self, text: String, tx: &mpsc::Sender<AppMsg>) {
        if text.is_empty() {
            return;
        }
        if text.starts_with('/') {
            self.handle_command(&text, tx);
            return;
        }
        // The SessionStart hook supplies context for the first prompt. It runs
        // in the background, so hold the prompt until the context lands.
        if self.session_start_pending {
            // The input box already gave this text up: put it back instead of
            // losing it, and let the startup hook finish first.
            self.input.set_text(&text);
            self.flash("正在加载会话启动上下文，稍后再发送".to_string());
            return;
        }
        // UserPromptSubmit hooks may block the prompt or add context for it.
        // They run off the UI thread; the answer comes back as `PromptHook`.
        if self.hook_pending {
            // The input box already gave this text up: put it back instead of
            // losing it, and let the pending prompt finish first.
            self.input.set_text(&text);
            self.flash("正在检查上一条提示词，稍后再发送".to_string());
            return;
        }
        let hooks = self.services().hooks.get();
        if !hooks.is_empty() {
            self.hook_pending = true;
            self.flash("正在检查提示词…".to_string());
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let tx = tx.clone();
                handle.spawn(async move {
                    let outcome = hooks.user_prompt_submit(&text).await;
                    let _ = tx.send(AppMsg::PromptHook { text, outcome }).await;
                });
                return;
            }
            // No runtime (a synchronous caller): behave like the old "hook
            // runtime unavailable" path and continue without context.
            self.hook_pending = false;
        }
        self.commit_prompt(text, None);
    }

    /// Commit a prompt whose hooks have already answered.
    ///
    /// Split from [`Self::submit_text`] so the hook result can arrive from a
    /// background task without the commit order changing.
    pub(super) fn commit_prompt(&mut self, text: String, hook_context: Option<String>) {
        if !self.rebuild_client_for_prompt(&text, hook_context.as_deref()) {
            return;
        }
        self.history.push(text.clone());
        self.history_index = None;
        // `disallowed-tools`/`allowed-tools` apply to the skill's turn only.
        let _ = duckweed_core::app::skills::clear_active(self.services());
        // The runtime commits the user turn and starts the agent.
        if !self.session.submit(&text) {
            self.push_system("无法开始本轮对话（模型未连接或上一轮仍在运行）".to_string());
            return;
        }
        self.messages
            .push(ChatEntry::new(RoleKind::User, text.clone()));
        self.messages
            .push(ChatEntry::new(RoleKind::Assistant, String::new()));
        self.selection = None;
        self.refresh_info();
        self.stream_started = Some(Instant::now());
        self.tool_started = None;
        self.task_finished_at = None;
        self.compacted_this_task = false;
        self.auto_scroll = true;
        self.stats.entry(self.model.clone()).or_default().requests += 1;
        self.save_session();
    }

    /// Handle the UserPromptSubmit answer that arrived from the background.
    pub(super) fn on_prompt_hook(
        &mut self,
        text: String,
        outcome: duckweed_core::hooks::HookOutcome,
    ) {
        self.hook_pending = false;
        match outcome {
            duckweed_core::hooks::HookOutcome::Block { reason } => {
                self.push_system(format!("提示词被 Hooks 拒绝：{reason}"));
            }
            duckweed_core::hooks::HookOutcome::Continue { context } => {
                self.commit_prompt(text, context)
            }
        }
    }

    pub(super) fn toggle_all_tools(&mut self) {
        self.expand_tools = !self.expand_tools;
        let expanded = self.expand_tools;
        let mut count = 0usize;
        for entry in &mut self.messages {
            if let Some(tool) = entry.tool.as_mut() {
                tool.expanded = expanded;
                count += 1;
            }
        }
        if count > 0 {
            let hint = if expanded {
                format!("已展开 {count} 条工具调用（Ctrl-O 收起，也可点击单条）")
            } else {
                format!("已折叠 {count} 条工具调用（Ctrl-O 展开，也可点击单条）")
            };
            self.flash(hint);
        }
    }

    /// Toggle a run of consecutive tool entries, used by mouse clicks.
    pub(super) fn toggle_tool_entries(&mut self, index: usize, run_len: usize) {
        let expanded = !self.messages[index]
            .tool
            .as_ref()
            .is_some_and(|tool| tool.expanded);
        for entry in self.messages.iter_mut().skip(index).take(run_len) {
            if let Some(tool) = entry.tool.as_mut() {
                tool.expanded = expanded;
            }
        }
    }

    pub(super) fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_index {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.history_index = Some(next);
        self.input.set_text(&self.history[next]);
    }

    pub(super) fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_index = Some(index + 1);
            self.input.set_text(&self.history[index + 1]);
        } else {
            self.history_index = None;
            self.input.clear();
        }
    }

    pub(super) fn draw_chat(&mut self, frame: &mut Frame) {
        if self.subagent_view.is_some() {
            self.draw_subagent_view(frame);
            return;
        }
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(area);

        let message_area = chunks[0];
        self.messages_area = Some(message_area);
        let width = message_area.width.max(10) as usize;
        let lines = self.render_messages(width);
        let total = lines.len() as u16;
        let max_scroll = total.saturating_sub(message_area.height);
        self.scroll_max = max_scroll;
        if self.auto_scroll {
            self.scroll = max_scroll;
        }
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        frame.render_widget(Paragraph::new(lines).scroll((self.scroll, 0)), message_area);

        let input_area = chunks[1];
        let input_width = input_area.width.saturating_sub(4) as usize;
        let reply_target = if self.subagent_reply {
            self.subagent_panel
                .and_then(|index| self.subagents.get(index))
                .map(|entry| entry.name.clone())
        } else {
            None
        };
        // The input box stays visible and editable while the agent works; the
        // state hint lives in the block title instead of replacing the text.
        let state_hint = if let Some(pending) = self.pending_input.as_ref() {
            // A panel is waiting for a value: say which one and how to stop.
            Some(Box::leak(
                format!("输入 {}（Enter 保存 · Esc 取消）", pending.label).into_boxed_str(),
            ) as &'static str)
        } else if self.trust_prompt.is_some() {
            Some("请先确认目录信任 · ↑/↓ 选择 · Enter 确认")
        } else if self.pending_approval.is_some() {
            Some("等待审批 · ↑/↓ 选择 · y 允许 / a 始终允许 / n 拒绝")
        } else if self.plan_offer.is_some() {
            Some("计划待批准 · Enter 批准 · 1 自动 / 2 接受编辑 / 3 继续规划")
        } else if self.session.is_compacting() {
            Some("压缩上下文 · Esc 取消")
        } else if self.session.is_streaming() && self.running_subagents() > 0 {
            Some("生成中 · 子代理运行中（Ctrl-G 查看）· Ctrl-S 立即发送 · Ctrl-X 停止")
        } else if self.session.is_streaming() {
            Some("生成中 · Enter 排队 · Ctrl-S 立即发送 · Ctrl-X 停止")
        } else {
            None
        };
        let input_title = match (&reply_target, state_hint) {
            (Some(name), _) => format!(" 回复子代理 {name}（Enter 发送 · Esc 取消） "),
            (None, Some(hint)) => format!(" 输入 · {hint} "),
            (None, None) => " 输入 ".to_string(),
        };
        let input_block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" {} ", clip_title(&input_title, input_area.width)));
        self.mouse_input = Some(input_area);
        let (line, cursor_offset) = if self.pending_input_is_secret() {
            // Never echo an API key: the panel's prompt says what is typed.
            let mut masked = self.input.clone();
            let bullets: String = self.input.text().chars().map(|_| '•').collect();
            let cursor = self.input.cursor();
            masked.set_text(&bullets);
            masked.set_cursor(cursor);
            render_input(&masked, input_width)
        } else {
            render_input(&self.input, input_width)
        };
        frame.render_widget(Paragraph::new(line).block(input_block), input_area);
        // The cursor stays on the input line in every state, so queuing a
        // message while the agent is busy is discoverable.
        if self.pending_approval.is_none()
            && self.plan_offer.is_none()
            && self.trust_prompt.is_none()
        {
            place_cursor(frame, input_area, cursor_offset);
        }

        if let Some(index) = self.resume_index {
            let items: Vec<(String, String)> = self
                .resume_sessions
                .iter()
                .map(|summary| {
                    (
                        format!(
                            "{}前 · {} 条",
                            relative_time(summary.updated_at),
                            summary.message_count
                        ),
                        summary.preview.clone(),
                    )
                })
                .collect();
            let len = items.len();
            if let Some((area, start)) = draw_selection_panel(
                frame,
                message_area,
                input_area,
                "恢复对话（↑/↓ 选择 · Enter 恢复 · Esc 取消）",
                &items,
                index.min(len.saturating_sub(1)),
            ) {
                self.mouse_list = Some(MouseListHit {
                    area,
                    start,
                    len,
                    kind: MouseListKind::Resume,
                });
            }
        }

        if let Some(index) = self.think_index {
            let items: Vec<(String, String)> = THINK_LEVELS
                .iter()
                .map(|(_, label)| (format!("思考强度：{label}"), String::new()))
                .collect();
            let len = items.len();
            if let Some((area, start)) = draw_selection_panel(
                frame,
                message_area,
                input_area,
                "思考强度（↑/↓ 选择 · Enter 确认 · Esc 取消）",
                &items,
                index,
            ) {
                self.mouse_list = Some(MouseListHit {
                    area,
                    start,
                    len,
                    kind: MouseListKind::Think,
                });
            }
        }

        if !self.session.is_streaming() {
            let matches = duckweed_core::app::commands::matches(&self.input.text());
            if !matches.is_empty() {
                let selected = self.command_index.min(matches.len() - 1);
                let len = matches.len();
                if let Some((area, start)) =
                    draw_command_palette(frame, message_area, input_area, &matches, selected)
                {
                    self.mouse_list = Some(MouseListHit {
                        area,
                        start,
                        len,
                        kind: MouseListKind::Command,
                    });
                }
            }
        }
        if let Some(selected) = self.skill_panel {
            let rows: Vec<(String, String)> = self
                .skill_panel_rows()
                .into_iter()
                .map(|row| match row {
                    SkillPanelRow::Skill(name) => {
                        let registry = self.services().skills.lock();
                        let skill = registry
                            .as_ref()
                            .ok()
                            .and_then(|registry| registry.get(&name));
                        match skill {
                            Some(skill) => {
                                let hint = format!(
                                    "{} · 加载 {} 次{}",
                                    skill.description,
                                    skill.usage,
                                    if skill.argument_hint.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" · 参数：{}", skill.argument_hint)
                                    }
                                );
                                (
                                    format!(
                                        "{} {}（{}）",
                                        if skill.enabled { "[x]" } else { "[ ]" },
                                        skill.name,
                                        skill.source.label()
                                    ),
                                    clip_to_width(&hint, 60),
                                )
                            }
                            None => (name, String::new()),
                        }
                    }
                    SkillPanelRow::Empty => (
                        "（尚未安装技能）".to_string(),
                        "按 i 安装，或把技能放到 .duckweed/skills/".to_string(),
                    ),
                    SkillPanelRow::Install => (
                        "安装技能…".to_string(),
                        "按 i 输入 SKILL.md 链接或本地目录".to_string(),
                    ),
                    SkillPanelRow::Rescan => {
                        ("重新扫描…".to_string(), "按 r 重新扫描技能目录".to_string())
                    }
                })
                .collect();
            let len = rows.len();
            let title = match &self.skill_uninstall_confirm {
                Some(name) => format!("再按 u 确认卸载 {name}"),
                None => "技能：Enter 启用/禁用 · i 安装 · u 卸载 · r 重扫 · Esc 关闭".to_string(),
            };
            if let Some((area, start)) = draw_selection_panel(
                frame,
                message_area,
                input_area,
                &title,
                &rows,
                selected.min(len - 1),
            ) {
                self.mouse_list = Some(MouseListHit {
                    area,
                    start,
                    len,
                    kind: MouseListKind::Skills,
                });
            }
        }
        if let Some(selected) = self.mcp_panel {
            let views = self.services().mcp.views();
            let rows: Vec<(String, String)> = self
                .mcp_panel_rows()
                .into_iter()
                .map(|row| match row {
                    McpPanelRow::Server(name) => {
                        let view = views.iter().find(|view| view.name == name);
                        match view {
                            Some(view) => {
                                let hint = match (&view.error, &view.description) {
                                    (Some(error), _) => {
                                        format!("{} · {error}", view.status.label())
                                    }
                                    (None, Some(description)) => {
                                        format!("{} · {description}", view.status.label())
                                    }
                                    (None, None) => view.target.clone(),
                                };
                                (
                                    format!(
                                        "{} {}（{}）",
                                        mcp_mark(view.status),
                                        view.name,
                                        view.scope.label()
                                    ),
                                    clip_to_width(&hint, 60),
                                )
                            }
                            None => (name, String::new()),
                        }
                    }
                    McpPanelRow::Empty => (
                        "（尚未配置 MCP 服务器）".to_string(),
                        "按 a 添加".to_string(),
                    ),
                    McpPanelRow::Add => (
                        "添加服务器…".to_string(),
                        "按 a 输入 <名字> <URL> 或 <名字> <JSON>".to_string(),
                    ),
                    McpPanelRow::Reconnect => (
                        "重连全部…".to_string(),
                        "按 r 重连所有已启用服务器".to_string(),
                    ),
                })
                .collect();
            let len = rows.len();
            let title = match &self.mcp_remove_confirm {
                Some(name) => format!("再按 u 确认删除 {name}"),
                None => {
                    "MCP：Enter 启用/连接/禁用 · a 添加 · r 重连 · u 删除 · Esc 关闭".to_string()
                }
            };
            if let Some((area, start)) = draw_selection_panel(
                frame,
                message_area,
                input_area,
                &title,
                &rows,
                selected.min(len - 1),
            ) {
                self.mouse_list = Some(MouseListHit {
                    area,
                    start,
                    len,
                    kind: MouseListKind::Mcp,
                });
            }
        }
        self.draw_action_panel(frame, message_area, input_area);
        if !self.queued.is_empty() {
            let mut lines: Vec<Line<'static>> = vec![Line::from(Span::styled(
                format!(
                    "待发送 {} 条（下一请求前送达 · Ctrl-S 立即发送）",
                    self.queued.len()
                ),
                Style::default().add_modifier(Modifier::BOLD),
            ))];
            for text in self.queued.iter().take(4) {
                lines.push(Line::from(Span::styled(
                    format!(" · {}", clip_to_width(text, input_area.width as usize - 6)),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(Span::styled(
                "Esc 取回上一条 · Ctrl-S 立即发送",
                Style::default().fg(Color::DarkGray),
            )));
            draw_modal_panel(frame, message_area, input_area, " 排队中 ", lines);
        }
        if let Some(pending) = self.pending_approval.as_ref() {
            self.approval_scroll = draw_approval_panel(
                frame,
                message_area,
                input_area,
                pending,
                self.mode(),
                self.approval_scroll,
            );
        }
        if let Some(offer) = self.plan_offer.as_ref() {
            draw_plan_panel(frame, message_area, input_area, offer);
        }
        if self.subagent_panel.is_some() {
            self.draw_subagent_panel(frame, message_area, input_area);
        }
        if self.cost_open {
            let lines = self.cost_lines();
            let available = input_area.y.saturating_sub(message_area.y).max(3);
            let height = (lines.len() as u16 + 2).min(available);
            let width = input_area.width.clamp(50, 96);
            let area = Rect {
                x: input_area.x,
                y: input_area.y.saturating_sub(height),
                width,
                height,
            };
            clear_panel_band(frame, area);
            let inner = width.saturating_sub(2) as usize;
            let lines: Vec<Line<'static>> = lines
                .into_iter()
                .map(|line| clip_line(line, inner))
                .collect();
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .style(Style::default().bg(Color::Black))
                .title(format!(
                    " {} ",
                    clip_title("本次会话用量（Esc 关闭）", width)
                ));
            frame.render_widget(Paragraph::new(lines).block(block), area);
        }
        if self.trust_prompt.is_some() {
            self.draw_trust_prompt(frame, message_area, input_area);
        }
        frame.render_widget(
            Paragraph::new(self.render_chat_status(chunks[2].width)),
            chunks[2],
        );
    }

    /// Status bar: permission mode on the far left, whatever is running next to
    /// it, and on the right the transient notice (or, for a few seconds after
    /// each run starts, the model name and thinking level).
    ///
    /// Idle shows nothing extra, and both timers live on the entries they
    /// belong to in the transcript ("思考中…" and "执行中…") instead of here.
    pub(super) fn render_chat_status(&self, width: u16) -> Line<'static> {
        let mode = self.mode();
        let mut spans = vec![Span::styled(
            format!("模式：{}", mode.label()),
            Style::default().fg(mode_color(mode)),
        )];
        let running = self.running_subagents();
        let state: Option<(String, Color)> = if running > 0 {
            let names: Vec<&str> = self
                .subagents
                .iter()
                .filter(|entry| entry.running())
                .map(|entry| entry.name.as_str())
                .collect();
            Some((
                format!(
                    "子代理 {running}/{} 运行中：{}（Ctrl-G 查看）",
                    self.services().limits.max_subagents,
                    names.join("、")
                ),
                Color::Magenta,
            ))
        } else if self.pending_approval.is_some() {
            Some(("等待审批".to_string(), Color::Yellow))
        } else if self.plan_offer.is_some() {
            Some(("计划待批准".to_string(), Color::Cyan))
        } else if self.session.is_compacting() {
            let elapsed = self
                .session
                .compact_started()
                .map(|started| format_duration(started.elapsed()))
                .unwrap_or_default();
            Some((format!("压缩上下文… {elapsed}"), Color::Yellow))
        } else {
            self.tool_started
                .as_ref()
                .map(|name| (format!("执行 {name}…"), Color::Yellow))
        };
        if let Some((text, color)) = state {
            spans.push(Span::raw("   "));
            spans.push(Span::styled(text, Style::default().fg(color)));
        }

        let used: usize = spans.iter().map(|span| span.content.as_ref().width()).sum();
        let available = (width as usize).saturating_sub(used + 2);
        if available < 6 {
            return Line::from(spans);
        }
        if let Some(notice) = &self.notice {
            let text = clip_to_width(&notice.text, available);
            let pad = (width as usize).saturating_sub(used + text.width());
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(text, Style::default().fg(Color::DarkGray)));
        } else if !self.auto_scroll {
            // Reading back through the transcript: new output keeps arriving
            // below, but the view stays put until the user returns to the end.
            let hint = Span::styled(
                "已上翻 · Esc 回到底部",
                Style::default().fg(Color::DarkGray),
            );
            let pad = (width as usize).saturating_sub(used + hint.content.width());
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(hint);
        } else if self.info_visible() {
            let model = Span::styled(self.model.clone(), Style::default().fg(Color::White));
            let thinking = Span::styled(
                format!("思考：{}", thinking_label(self.thinking)),
                Style::default().fg(Color::DarkGray),
            );
            let gap = 3usize;
            let right_width = model.content.width() + gap + thinking.content.width();
            if right_width <= available {
                let pad = (width as usize).saturating_sub(used + right_width);
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(model);
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(thinking);
            }
        }
        Line::from(spans)
    }

    pub(super) fn render_messages(&mut self, width: usize) -> Vec<Line<'static>> {
        // The logo is the first thing in the transcript: new turns are appended
        // below it instead of clearing the welcome screen, and it naturally
        // scrolls out of view once the conversation gets long.
        let mut lines: Vec<Line<'static>> = duckweed_logo(width);
        let streaming_label = self.session.is_streaming().then(|| self.streaming_label());
        let last_index = self.messages.len().saturating_sub(1);
        let title_width = width.saturating_sub(2).max(1);
        let mut index = 0;
        while index < self.messages.len() {
            let role = self.messages[index].role;

            // Consecutive tool calls fold into one line (or one expanded block)
            // and the whole block is clickable.
            if role == RoleKind::Tool {
                let mut end = index + 1;
                while end < self.messages.len() && self.messages[end].role == RoleKind::Tool {
                    end += 1;
                }
                let start = lines.len();
                let expanded = self.messages[index]
                    .tool
                    .as_ref()
                    .is_some_and(|tool| tool.expanded);
                if end - index == 1 {
                    let rendered = {
                        let entry = &mut self.messages[index];
                        match entry.tool.as_mut() {
                            Some(tool) => render_tool_entry(tool, title_width),
                            None => wrap_text(&entry.content, title_width)
                                .into_iter()
                                .map(|line| Line::from(Span::raw(format!("  {line}"))))
                                .collect(),
                        }
                    };
                    lines.extend(rendered);
                } else if expanded {
                    lines.extend(render_tool_run_expanded(&self.messages[index..end], width));
                } else {
                    lines.push(render_tool_run_collapsed(
                        &self.messages[index..end],
                        title_width,
                    ));
                }
                self.tool_hits.push(ToolHit {
                    start,
                    end: lines.len(),
                    entry: index,
                    run_len: end - index,
                });
                index = end;
                continue;
            }

            // A blank line marks a new user turn and nothing else, which keeps
            // the transcript compact while turns stay readable.
            if role == RoleKind::User && index > 0 {
                lines.push(Line::from(""));
            }

            let (label, color) = match role {
                RoleKind::User => ("你", Color::Cyan),
                RoleKind::Assistant => ("Duckweed", Color::Green),
                RoleKind::Tool => ("工具", Color::LightBlue),
                RoleKind::System => ("系统", Color::DarkGray),
                RoleKind::Error => ("错误", Color::Red),
            };
            let elapsed = self.messages[index].elapsed;
            let mut spans = vec![Span::styled(
                label,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )];
            if role == RoleKind::Assistant && index == last_index {
                if let Some(streaming_label) = &streaming_label {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        streaming_label.clone(),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            }
            if role == RoleKind::Assistant {
                if let Some(elapsed) = elapsed {
                    spans.push(Span::styled(
                        format!("  · 生成用时 {}", format_duration(elapsed)),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }
            lines.push(Line::from(spans));

            let entry = &mut self.messages[index];
            match role {
                // Markdown is only trusted for conversation text; system and
                // error entries are fixed wording and stay plain.
                RoleKind::User | RoleKind::Assistant => {
                    let cache_width = title_width.min(u16::MAX as usize) as u16;
                    let cached = entry
                        .rendered
                        .as_ref()
                        .is_some_and(|cache| cache.width == cache_width);
                    if !cached {
                        let rendered = markdown::render(&entry.content, title_width);
                        entry.rendered = Some(RenderedCache {
                            width: cache_width,
                            lines: rendered
                                .into_iter()
                                .map(|line| indent_line(line, "  "))
                                .collect(),
                        });
                    }
                    if let Some(cache) = &entry.rendered {
                        lines.extend(cache.lines.iter().cloned());
                    }
                }
                RoleKind::Tool => {}
                RoleKind::System | RoleKind::Error => {
                    for line in wrap_text(&entry.content, title_width) {
                        lines.push(Line::from(Span::raw(format!("  {line}"))));
                    }
                }
            }
            index += 1;
        }
        self.last_transcript_lines = lines.len();
        if let Some(selection) = self.selection {
            apply_selection(&mut lines, selection);
        }
        lines
    }

    /// Label next to the streaming answer: "· 思考中… 12.3 秒".
    ///
    /// The dots advance once per [`THINKING_DOT_INTERVAL`] so the animation is
    /// slow, and the elapsed time sits right behind it.
    pub(super) fn streaming_label(&self) -> String {
        let elapsed = self
            .stream_started
            .map(|started| started.elapsed())
            .unwrap_or_default();
        let steps = elapsed.as_nanos() / THINKING_DOT_INTERVAL.as_nanos();
        let dots = (steps % 3) as usize + 1;
        format!("· 思考中{} {}", ".".repeat(dots), format_duration(elapsed))
    }
}
