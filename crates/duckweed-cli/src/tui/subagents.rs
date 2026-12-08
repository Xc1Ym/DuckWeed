//! Sub-agent panel and full-screen view, plus replies/interrupts for child
//! agents and their transcript state.

use super::*;

use super::panels::{draw_selection_panel, place_cursor, render_input};

impl App {
    /// Ctrl-G: open the sub-agent panel, or close it when already open.
    pub(super) fn toggle_subagent_panel(&mut self) {
        if self.subagent_panel.is_some() {
            self.close_subagent_panel();
            return;
        }
        if self.subagents.is_empty() {
            self.flash("当前没有子代理（主 Agent 判断可并行时会派发）".to_string());
            return;
        }
        self.subagent_panel = Some(self.subagents.len().saturating_sub(1));
        self.subagent_detail = false;
        self.subagent_scroll = 0;
    }

    pub(super) fn close_subagent_panel(&mut self) {
        self.subagent_panel = None;
        self.subagent_detail = false;
        self.subagent_reply = false;
        self.subagent_scroll = 0;
        self.input.clear();
    }

    /// Soft interrupt for a child: the text is queued for its next round.
    pub(super) fn queue_subagent_reply(&mut self, index: usize) {
        let text = self.input.take().trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(entry) = self.subagents.get_mut(index) else {
            return;
        };
        if !entry.running() {
            self.flash("该子代理已结束，消息未发送".to_string());
            self.input.set_text(&text);
            return;
        }
        let sent = entry.commands.as_ref().is_some_and(|sender| {
            sender
                .send(duckweed_core::subagent::ChildCommand::Reply(text.clone()))
                .is_ok()
        });
        if sent {
            entry.notes.push(format!("我：{text}"));
            self.flash("已排队：子代理下一轮读取".to_string());
        } else {
            self.flash("子代理已结束，消息未发送".to_string());
            self.input.set_text(&text);
        }
    }

    pub(super) fn send_subagent_reply(&mut self) {
        let Some(selected) = self.subagent_panel else {
            return;
        };
        let text = self.input.take().trim().to_string();
        if text.is_empty() {
            self.subagent_reply = false;
            return;
        }
        let sent = self
            .subagents
            .get_mut(selected)
            .filter(|entry| entry.running())
            .and_then(|entry| {
                let sender = entry.commands.clone()?;
                entry.notes.push(format!("我：{text}"));
                sender
                    .send(duckweed_core::subagent::ChildCommand::Reply(text.clone()))
                    .ok()
            })
            .is_some();
        self.subagent_reply = false;
        self.input.clear();
        if sent {
            self.flash("已发送给子代理，下一轮生效".to_string());
        } else {
            self.flash("子代理已结束，消息未发送".to_string());
        }
    }

    pub(super) fn interrupt_subagent(&mut self, index: usize) {
        let Some(entry) = self.subagents.get_mut(index) else {
            return;
        };
        if !entry.running() {
            self.flash("该子代理已结束".to_string());
            return;
        }
        let name = entry.name.clone();
        let sent = entry.commands.as_ref().is_some_and(|sender| {
            sender
                .send(duckweed_core::subagent::ChildCommand::Interrupt)
                .is_ok()
        });
        if sent {
            entry.notes.push("已请求中断".to_string());
            self.flash(format!("已中断子代理 {name}"));
        } else {
            self.flash(format!("子代理 {name} 已结束"));
        }
    }

    /// A cancelled or finished run has no children left: drop the approval
    /// queue and make finished children read-only (they stay visible for
    /// review until the next run starts).
    pub(super) fn clear_subagents(&mut self) {
        self.approval_queue.clear();
        self.pending_approval = None;
        for entry in &mut self.subagents {
            if entry.running() {
                entry.status = "已结束".to_string();
            }
            entry.commands = None;
        }
        self.subagent_reply = false;
    }

    pub(super) fn running_subagents(&self) -> usize {
        self.subagents
            .iter()
            .filter(|entry| entry.running())
            .count()
    }
}

impl App {
    /// List or detail view for sub-agents; rows are clickable when listing.
    pub(super) fn draw_subagent_panel(
        &mut self,
        frame: &mut Frame,
        message_area: Rect,
        input_area: Rect,
    ) {
        let Some(selected) = self.subagent_panel else {
            return;
        };
        if self.subagents.is_empty() {
            self.subagent_panel = None;
            return;
        }
        let selected = selected.min(self.subagents.len() - 1);
        self.subagent_panel = Some(selected);
        if !self.subagent_detail {
            let items: Vec<(String, String)> = self
                .subagents
                .iter()
                .map(|entry| {
                    let status = if entry.running() {
                        format!("运行中 {}", format_duration(entry.elapsed()))
                    } else {
                        format!("{} {}", entry.status, format_duration(entry.elapsed()))
                    };
                    let goal: String = entry.goal.chars().take(40).collect();
                    (format!("{} · {}", entry.name, status), goal)
                })
                .collect();
            let len = items.len();
            if let Some((area, start)) = draw_selection_panel(
                frame,
                message_area,
                input_area,
                "子代理（Enter 查看 · r 回复 · x 中断 · Esc 关闭）",
                &items,
                selected,
            ) {
                self.mouse_list = Some(MouseListHit {
                    area,
                    start,
                    len,
                    kind: MouseListKind::Subagents,
                });
            }
            return;
        }

        // Detail: recent progress lines of the selected child.
        let entry = &self.subagents[selected];
        let width = input_area.width.saturating_sub(4) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} · {} · ", entry.name, entry.status),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format_duration(entry.elapsed()),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            format!("目标：{}", clip_to_width(&entry.goal, width)),
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(""));
        for note in entry.notes.iter().rev().take(12).rev() {
            lines.push(Line::from(Span::raw(format!(
                " {}",
                clip_to_width(note, width)
            ))));
        }
        if entry.notes.is_empty() {
            lines.push(Line::from(Span::styled(
                " （还没有进展）",
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "↑/↓ 切换 · r 回复 · x 中断 · Esc 返回 · PageUp/PageDown 滚动",
            Style::default().fg(Color::DarkGray),
        )));
        let available = input_area.y.saturating_sub(message_area.y).max(3);
        let height = (lines.len() as u16 + 2).min(available);
        let width_area = input_area.width.clamp(50, 110).min(input_area.width);
        let area = Rect {
            x: input_area.x + input_area.width.saturating_sub(width_area) / 2,
            y: input_area.y.saturating_sub(height),
            width: width_area,
            height,
        };
        clear_panel_band(frame, area);
        let inner = width_area.saturating_sub(2) as usize;
        let lines: Vec<Line<'static>> = lines
            .into_iter()
            .map(|line| clip_line(line, inner))
            .collect();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .style(Style::default().bg(Color::Black))
            .title(format!(" {} ", clip_title("子代理详情", width_area)));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .scroll((self.subagent_scroll, 0)),
            area,
        );
        self.mouse_list = None;
    }
}

impl App {
    /// Full-screen view of one sub-agent: header, its progress transcript, a
    /// queued-message list and an input box for soft interrupts.
    pub(super) fn draw_subagent_view(&mut self, frame: &mut Frame) {
        let Some(index) = self.subagent_view else {
            return;
        };
        if self.subagents.is_empty() || index >= self.subagents.len() {
            self.subagent_view = None;
            return;
        }
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(area);

        let entry = &self.subagents[index];
        let width = chunks[1].width.saturating_sub(4) as usize;
        let header = vec![
            Line::from(vec![
                Span::styled(
                    format!("子代理 {} ", entry.name),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("· {} · {}", entry.status, format_duration(entry.elapsed())),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Line::from(Span::styled(
                format!("目标：{}", clip_to_width(&entry.goal, width)),
                Style::default().fg(Color::White),
            )),
            Line::from(Span::styled(
                "↑/↓ 切换子代理 · PageUp/PageDown 滚动 · Enter 排队发送 · Esc 返回主对话",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        let header_inner = chunks[0].width.saturating_sub(2) as usize;
        let header: Vec<Line<'static>> = header
            .into_iter()
            .map(|line| clip_line(line, header_inner))
            .collect();
        frame.render_widget(
            Paragraph::new(header).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} ", clip_title("子代理", chunks[0].width))),
            ),
            chunks[0],
        );

        let mut lines: Vec<Line<'static>> = Vec::new();
        for note in &entry.notes {
            for wrapped in wrap_text(note, width) {
                let style = if wrapped.starts_with("用户") || wrapped.starts_with("我：") {
                    Style::default().fg(Color::Yellow)
                } else if wrapped.starts_with("工具") {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(wrapped, style)));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                "（子代理还没有输出）",
                Style::default().fg(Color::DarkGray),
            )));
        }
        let total = lines.len() as u16;
        let max_scroll = total.saturating_sub(chunks[1].height.saturating_sub(2));
        if self.subagent_scroll > max_scroll {
            self.subagent_scroll = max_scroll;
        }
        frame.render_widget(
            Paragraph::new(lines)
                .block(Block::default().borders(Borders::ALL).title(" 进展 "))
                .scroll((self.subagent_scroll, 0)),
            chunks[1],
        );

        let input_block = Block::default().borders(Borders::ALL).title(format!(
            " {} ",
            clip_title(
                &format!("回复 {}（Enter 排队，下一轮读取）", entry.name),
                chunks[2].width
            )
        ));
        let input_width = chunks[2].width.saturating_sub(4) as usize;
        let (line, cursor_offset) = render_input(&self.input, input_width);
        frame.render_widget(Paragraph::new(line).block(input_block), chunks[2]);
        place_cursor(frame, chunks[2], cursor_offset);

        // A transient notice (copy result, interrupt answer) is otherwise
        // invisible here: the chat status bar is not drawn in this view.
        let (status, color) = match &self.notice {
            Some(notice) => (notice.text.clone(), Color::Yellow),
            None if entry.running() => (
                "运行中：输入内容按 Enter 排队，不会打断它".to_string(),
                Color::DarkGray,
            ),
            None => ("已结束：可回看进展，Esc 返回".to_string(), Color::DarkGray),
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(status, Style::default().fg(color)))),
            chunks[3],
        );
        self.messages_area = Some(chunks[1]);
        self.mouse_input = Some(chunks[2]);
    }
}
