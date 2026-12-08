//! Keyboard, mouse and paste handling: the main `on_key` router and every
//! panel/list key binding (chat, setup, skills, MCP, sub-agents, approval).

use super::*;

use super::chat::selection_text;
use super::setup::{companies_for, PRESETS};
use super::skills_mcp::{McpPanelRow, SkillPanelRow};

pub(super) fn set_input_cursor(input: &mut InputState, target: usize, masked: bool) {
    let index = if masked {
        target.min(input.len())
    } else {
        cursor_index_for_display(&input.text(), target)
    };
    input.set_cursor(index);
}

pub(super) fn cursor_index_for_display(text: &str, target: usize) -> usize {
    let mut width = 0;
    for (index, ch) in text.chars().enumerate() {
        if width >= target {
            return index;
        }
        width += ch.width().unwrap_or(0);
        if width > target {
            return index;
        }
    }
    text.chars().count()
}

impl App {
    pub(super) fn on_mouse(&mut self, mouse: MouseEvent, tx: &mpsc::Sender<AppMsg>) -> Result<()> {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.mouse_scroll(true),
            MouseEventKind::ScrollDown => self.mouse_scroll(false),
            MouseEventKind::Down(MouseButton::Left) => {
                self.mouse_press(mouse.column, mouse.row, tx);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.mouse_drag(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => self.mouse_release(),
            _ => {}
        }
        Ok(())
    }

    /// Left press: panels and the input area act immediately, while a press in
    /// the transcript starts a selection that is resolved on release (a drag
    /// copies, a plain click keeps the old click behavior).
    pub(super) fn mouse_press(&mut self, column: u16, row: u16, tx: &mpsc::Sender<AppMsg>) {
        if self.trust_prompt.is_some() && self.setup.is_none() {
            return;
        }
        self.selection = None;
        if self.panel_detail.is_some() {
            // A detail view owns the panel: clicks must not reach the list
            // behind it nor start a transcript selection under it.
            return;
        }
        if self.cost_open {
            self.cost_open = false;
            return;
        }
        if let Some(hit) = self.mouse_list {
            if inside(hit.area, column, row) {
                let offset = row.saturating_sub(hit.area.y + 1) as usize;
                if offset < hit.len {
                    self.mouse_select(hit.kind, hit.start + offset, tx);
                }
                return;
            }
        }
        if let Some(rect) = self.mouse_input {
            if inside(rect, column, row) {
                self.mouse_focus(column, rect);
                return;
            }
        }
        if let Some(area) = self.messages_area {
            if inside(area, column, row) {
                let position = self.transcript_position(column, row, area);
                self.selection = Some(Selection {
                    anchor: position,
                    focus: position,
                });
            }
        }
    }

    pub(super) fn mouse_drag(&mut self, column: u16, row: u16) {
        let Some(area) = self.messages_area else {
            return;
        };
        let position = self.transcript_position(column, row, area);
        if let Some(selection) = self.selection.as_mut() {
            selection.focus = position;
        }
    }

    pub(super) fn mouse_release(&mut self) {
        let Some(selection) = self.selection.take() else {
            return;
        };
        if selection.is_empty() {
            let line = selection.anchor.line;
            let hit = self
                .tool_hits
                .iter()
                .rev()
                .find(|hit| line >= hit.start && line < hit.end)
                .copied();
            if let Some(hit) = hit {
                self.toggle_tool_entries(hit.entry, hit.run_len);
            }
            return;
        }
        let width = self
            .messages_area
            .map(|area| area.width as usize)
            .unwrap_or(80);
        let lines = self.render_messages(width);
        let text = selection_text(&lines, selection);
        if text.trim().is_empty() {
            return;
        }
        self.copy_and_report(&text);
    }

    /// Map a screen cell inside the transcript to (line, column) coordinates.
    pub(super) fn transcript_position(&self, column: u16, row: u16, area: Rect) -> SelPos {
        let relative_row = row
            .clamp(area.y, area.bottom().saturating_sub(1))
            .saturating_sub(area.y);
        let max_column = area.width.saturating_sub(1);
        SelPos {
            line: self.scroll as usize + relative_row as usize,
            column: column.saturating_sub(area.x).min(max_column) as usize,
        }
    }

    /// Scroll the transcript by `lines` and keep follow-the-bottom honest.
    ///
    /// Scrolling up always detaches the view (streaming output must not drag it
    /// back); scrolling down to the last line re-attaches it, so the user does
    /// not have to find a separate key to resume following.
    pub(super) fn scroll_transcript(&mut self, lines: u16, up: bool) {
        self.selection = None;
        let max = self.scroll_max;
        if max == 0 {
            // Nothing to scroll: keep following (a short transcript has no
            // "above" to look at).
            self.scroll = 0;
            self.auto_scroll = true;
            return;
        }
        if up {
            self.auto_scroll = false;
            self.scroll = self.scroll.saturating_sub(lines).min(max);
        } else {
            let next = self.scroll.saturating_add(lines).min(max);
            self.scroll = next;
            self.auto_scroll = next >= max;
        }
    }

    pub(super) fn mouse_scroll(&mut self, up: bool) {
        self.selection = None;
        if let Some(detail) = self.panel_detail.as_mut() {
            detail.scroll = if up {
                detail.scroll.saturating_sub(3)
            } else {
                detail.scroll.saturating_add(3)
            };
            return;
        }
        if self.cost_open {
            return;
        }
        if let Some(hit) = self.mouse_list {
            let delta: isize = if up { -1 } else { 1 };
            match hit.kind {
                MouseListKind::Actions => {
                    let len = self.action_panel_rows().len();
                    if len > 0 {
                        if let Some(panel) = self.action_panel.as_mut() {
                            panel.selected = step_index(panel.selected, delta, len);
                            self.panel_confirm = None;
                        }
                    }
                }
                MouseListKind::Think => {
                    self.think_index = Some(step_index(
                        self.think_index.unwrap_or(0),
                        delta,
                        THINK_LEVELS.len(),
                    ));
                }
                MouseListKind::Command => {
                    let matches = duckweed_core::app::commands::matches(&self.input.text());
                    if !matches.is_empty() {
                        self.command_index = step_index(self.command_index, delta, matches.len());
                    }
                }
                MouseListKind::Setup => self.setup_scroll(delta),
                MouseListKind::Subagents => {
                    if !self.subagents.is_empty() {
                        self.subagent_panel = Some(step_index(
                            self.subagent_panel.unwrap_or(0),
                            delta,
                            self.subagents.len(),
                        ));
                    }
                }
                MouseListKind::Skills => {
                    let count = self
                        .services()
                        .skills
                        .lock()
                        .map(|registry| registry.list().len())
                        .unwrap_or(0);
                    if count > 0 {
                        self.skill_panel =
                            Some(step_index(self.skill_panel.unwrap_or(0), delta, count));
                    }
                }
                MouseListKind::Mcp => {
                    let count = self.services().mcp.views().len();
                    if count > 0 {
                        self.mcp_panel =
                            Some(step_index(self.mcp_panel.unwrap_or(0), delta, count));
                    }
                }
                MouseListKind::Resume => {
                    if !self.resume_sessions.is_empty() {
                        self.resume_index = Some(step_index(
                            self.resume_index.unwrap_or(0),
                            delta,
                            self.resume_sessions.len(),
                        ));
                    }
                }
            }
            return;
        }
        if self.setup.is_some() {
            return;
        }
        self.scroll_transcript(3, up);
    }

    pub(super) fn mouse_select(
        &mut self,
        kind: MouseListKind,
        index: usize,
        tx: &mpsc::Sender<AppMsg>,
    ) {
        match kind {
            MouseListKind::Actions => {
                if index < self.action_panel_rows().len() {
                    if let Some(panel) = self.action_panel.as_mut() {
                        panel.selected = index;
                        self.panel_confirm = None;
                    }
                }
            }
            MouseListKind::Think => {
                if let Some((level, _)) = THINK_LEVELS.get(index) {
                    self.think_index = None;
                    self.apply_thinking(*level);
                }
            }
            MouseListKind::Command => {
                let matches = duckweed_core::app::commands::matches(&self.input.text());
                if let Some(&command) = matches.get(index) {
                    self.input
                        .set_text(duckweed_core::app::commands::COMMANDS[command].0);
                    self.submit(tx);
                }
            }
            MouseListKind::Resume => {
                let path = self
                    .resume_sessions
                    .get(index)
                    .map(|summary| summary.path.clone());
                self.resume_index = None;
                if let Some(path) = path {
                    match session::load(&path) {
                        Ok(data) => self.apply_session(data),
                        Err(error) => self.push_system(format!("恢复对话失败：{error}")),
                    }
                }
            }
            MouseListKind::Subagents => {
                if index < self.subagents.len() {
                    self.subagent_panel = Some(index);
                    self.subagent_detail = true;
                    self.subagent_scroll = 0;
                }
            }
            MouseListKind::Skills => {
                self.skill_panel = Some(index);
                self.on_skill_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            MouseListKind::Mcp => {
                self.mcp_panel = Some(index);
                self.on_mcp_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), tx);
            }
            MouseListKind::Setup => {
                let step = self.setup.as_ref().map(|setup| setup.step);
                match step {
                    Some(SetupStep::Protocol) => {
                        if index < PROTOCOLS.len() {
                            self.setup.as_mut().expect("setup").protocol_index = index;
                        }
                    }
                    Some(SetupStep::Company) => {
                        self.setup.as_mut().expect("setup").company_index = index;
                    }
                    Some(SetupStep::Model) => {
                        if let Some(setup) = self.setup.as_mut() {
                            if index < setup.models.len() {
                                setup.model_index = index;
                            }
                        }
                    }
                    _ => return,
                }
                self.on_setup_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), tx);
            }
        }
    }

    pub(super) fn mouse_focus(&mut self, column: u16, rect: Rect) {
        if self.session.is_streaming() {
            return;
        }
        let target = column.saturating_sub(rect.x + 3) as usize;
        if let Some(setup) = self.setup.as_mut() {
            // Keys are * shown in the API key field, so the cursor follows the
            // character count there instead of the display width.
            let masked = setup.step == SetupStep::ApiKey;
            if let Some(input) = setup.active_input() {
                set_input_cursor(input, target, masked);
            }
        } else {
            // A secret prompt echoes bullets, so the cursor follows the
            // character count there instead of the display width.
            let masked = self.pending_input_is_secret();
            set_input_cursor(&mut self.input, target, masked);
        }
    }

    /// Bracketed paste: insert the whole block instead of submitting line by
    /// line, so one paste becomes one message.
    ///
    /// The block goes wherever a typed character would go, so a panel that is
    /// asking for a value accepts it while a panel that is waiting for a choice
    /// does not.
    pub(super) fn on_paste(&mut self, text: String) {
        const MAX_PASTE_CHARS: usize = 100_000;
        if text.is_empty() {
            return;
        }
        let clipped: String = text.chars().take(MAX_PASTE_CHARS).collect();
        let truncated = clipped.chars().count() < text.chars().count();
        let Some(hint) = self.accept_paste(&clipped) else {
            self.flash("当前面板不接受粘贴".to_string());
            return;
        };
        if truncated {
            self.flash("已粘贴（超长内容已截断）".to_string());
        } else {
            self.flash(hint.to_string());
        }
    }

    /// Insert a pasted block into the buffer that owns typed text right now.
    ///
    /// The precedence mirrors [`Self::on_key`]: the trust gate, the open view or
    /// panel and then the setup wizard each claim the keyboard before the chat
    /// box does. A list that opened the input box for a value keeps owning it
    /// (that is how a panel collects an API key, a path or an MCP server), so
    /// only a panel waiting for a choice can refuse the block. Returns the
    /// notice to show, or `None` when paste must be refused.
    fn accept_paste(&mut self, text: &str) -> Option<&'static str> {
        if self.trust_prompt.is_some() && self.setup.is_none() {
            return None;
        }
        if self.pending_input.is_some() {
            self.input.insert_paste(text);
            self.command_index = 0;
            return Some("已粘贴（Enter 保存）");
        }
        if self.subagent_view.is_some() {
            self.input.insert_paste(text);
            self.command_index = 0;
            return Some("已粘贴（Enter 排队发送给子代理）");
        }
        if self.subagent_panel.is_some() {
            if !self.subagent_reply {
                return None;
            }
            self.input.insert_paste(text);
            self.command_index = 0;
            return Some("已粘贴（Enter 发送给子代理）");
        }
        if self.pending_approval.is_some()
            || self.plan_offer.is_some()
            || self.action_panel.is_some()
            || self.skill_panel.is_some()
            || self.mcp_panel.is_some()
            || self.cost_open
            || self.resume_index.is_some()
            || self.think_index.is_some()
        {
            return None;
        }
        if let Some(setup) = self.setup.as_mut() {
            let input = setup.active_input()?;
            input.insert_paste(text);
            return Some("已粘贴（Enter 继续）");
        }
        self.input.insert_paste(text);
        self.command_index = 0;
        Some("已粘贴，Enter 发送")
    }

    pub(super) fn on_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) -> Result<()> {
        if key.kind != KeyEventKind::Press {
            return Ok(());
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        // The two Ctrl-D presses must be consecutive: anything else cancels a
        // pending quit.
        if !(control && matches!(key.code, KeyCode::Char('d') | KeyCode::Char('D'))) {
            self.quit_confirm = None;
        }
        if control
            && key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.copy_selection_or_answer();
            return Ok(());
        }
        if control && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            // Ctrl-C is deliberately swallowed: it must behave as if the key
            // was never pressed. Esc stops generation, Ctrl-D (or /quit) exits.
            return Ok(());
        }
        if control && matches!(key.code, KeyCode::Char('d') | KeyCode::Char('D')) {
            self.request_quit();
            return Ok(());
        }
        if control && matches!(key.code, KeyCode::Char('x') | KeyCode::Char('X')) {
            if self.session.is_streaming() || self.session.is_compacting() {
                self.cancel();
                self.flash("已停止当前任务".to_string());
            }
            return Ok(());
        }
        // The trust gate is modal and comes before every other panel: nothing
        // project-scoped has loaded yet, so the answer must come first.
        if self.trust_prompt.is_some() && self.setup.is_none() {
            self.on_trust_prompt_key(key, tx);
            return Ok(());
        }
        // A panel that asked for a value owns the keyboard until Enter or Esc,
        // even while the panel itself is still on screen.
        if self.pending_input.is_some() {
            self.on_chat_key(key, tx);
            return Ok(());
        }
        if self.action_panel.is_some() {
            self.on_action_key(key, tx);
            return Ok(());
        }
        if self.mcp_panel.is_some() {
            self.on_mcp_key(key, tx);
            return Ok(());
        }
        if self.skill_panel.is_some() {
            self.on_skill_key(key);
            return Ok(());
        }
        if self.subagent_view.is_some() {
            self.on_subagent_view_key(key);
            return Ok(());
        }
        if control && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T')) {
            self.mouse_capture = !self.mouse_capture;
            let hint = if self.mouse_capture {
                "鼠标：应用模式（拖选即复制；按住 Option/Shift 拖动可用终端原生选择）"
            } else {
                "鼠标：原生选择模式（拖动选中后用 Cmd+C 或右键复制）"
            };
            self.flash(hint.to_string());
            return Ok(());
        }

        if control && matches!(key.code, KeyCode::Char('g') | KeyCode::Char('G')) {
            if self.setup.is_none() {
                self.toggle_subagent_panel();
            }
            return Ok(());
        }
        if self.subagent_panel.is_some() {
            self.on_subagent_key(key, tx);
            return Ok(());
        }
        if self.pending_approval.is_some() {
            self.on_approval_key(key);
            return Ok(());
        }
        if self.plan_offer.is_some() {
            self.on_plan_offer_key(key, tx);
            return Ok(());
        }
        if key.code == KeyCode::BackTab {
            if self.setup.is_none() {
                self.cycle_permission_mode();
            }
            return Ok(());
        }
        if self.setup.is_some() {
            self.on_setup_key(key, tx);
        } else {
            self.on_chat_key(key, tx);
        }
        Ok(())
    }

    /// Ctrl-D: the first press only arms the quit, the second one within
    /// [`QUIT_CONFIRM_TTL`] exits. `/quit` and `/exit` stay immediate.
    pub(super) fn request_quit(&mut self) {
        if self
            .quit_confirm
            .is_some_and(|until| Instant::now() < until)
        {
            self.quit = true;
            return;
        }
        self.quit_confirm = Some(Instant::now() + QUIT_CONFIRM_TTL);
        self.flash(format!(
            "再按一次 Ctrl-D 退出（{} 秒内有效，/quit 立即退出）",
            QUIT_CONFIRM_TTL.as_secs()
        ));
    }

    /// Panel keys for `/skill`: arrows move, Enter toggles, u uninstalls, r rescans, Esc closes.
    pub(super) fn on_skill_key(&mut self, key: KeyEvent) {
        let Some(selected) = self.skill_panel else {
            return;
        };
        let rows = self.skill_panel_rows();
        if rows.is_empty() {
            self.skill_panel = None;
            return;
        }
        let selected = selected.min(rows.len() - 1);
        match key.code {
            KeyCode::Esc => {
                if self.skill_uninstall_confirm.take().is_some() {
                    return;
                }
                self.skill_panel = None;
            }
            KeyCode::Char('u') => self.uninstall_skill_from_panel(selected),
            KeyCode::Char('i') => {
                self.begin_input(
                    "技能来源（SKILL.md 链接或本地目录）",
                    crate::tui::settings::InputTarget::SkillInstall,
                );
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.skill_panel = Some(selected.saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.skill_panel = Some((selected + 1).min(rows.len() - 1));
            }
            KeyCode::Enter | KeyCode::Char(' ') => match &rows[selected] {
                SkillPanelRow::Skill(name) => {
                    let name = name.clone();
                    let enabled = self
                        .services()
                        .skills
                        .lock()
                        .ok()
                        .and_then(|registry| registry.get(&name).map(|skill| skill.enabled))
                        .unwrap_or(true);
                    match duckweed_core::app::extensions::set_skill_enabled(
                        self.services(),
                        &name,
                        !enabled,
                    ) {
                        Ok(message) => {
                            self.refresh_client();
                            self.flash(message);
                        }
                        Err(error) => self.flash(error),
                    }
                }
                SkillPanelRow::Install => {
                    self.begin_input(
                        "技能来源（SKILL.md 链接或本地目录）",
                        crate::tui::settings::InputTarget::SkillInstall,
                    );
                }
                SkillPanelRow::Rescan => self.rescan_skills(),
                SkillPanelRow::Empty => {}
            },
            KeyCode::Char('r') => self.rescan_skills(),
            _ => {}
        }
    }

    fn rescan_skills(&mut self) {
        duckweed_core::app::skills::rescan(self.services(), &self.workspace_root, &self.home);
        self.refresh_client();
        self.flash("已重新扫描技能".to_string());
    }

    /// Panel keys for `/mcp`: arrows move, Enter enables/disables/approves,
    /// r reconnects, u removes, Esc closes.
    pub(super) fn on_mcp_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) {
        let Some(selected) = self.mcp_panel else {
            return;
        };
        let rows = self.mcp_panel_rows();
        if rows.is_empty() {
            self.mcp_panel = None;
            return;
        }
        let selected = selected.min(rows.len() - 1);
        match key.code {
            KeyCode::Esc => {
                if self.mcp_remove_confirm.take().is_some() {
                    return;
                }
                self.mcp_panel = None;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.mcp_panel = Some(selected.saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.mcp_panel = Some((selected + 1).min(rows.len() - 1));
            }
            KeyCode::Char('u') => self.remove_mcp_from_panel(selected, tx),
            KeyCode::Char('a') => {
                self.begin_input(
                    "MCP 服务器（<名字> <URL> 或 <名字> <JSON>）",
                    crate::tui::settings::InputTarget::McpAdd,
                );
            }
            KeyCode::Char('r') => {
                let services = self.services().clone();
                self.spawn_mcp(tx, async move {
                    duckweed_core::app::extensions::reconnect_all_mcp(&services).await;
                    Ok("已重连全部 MCP 服务器".to_string())
                });
            }
            KeyCode::Enter | KeyCode::Char(' ') => match &rows[selected] {
                McpPanelRow::Server(name) => {
                    let name = name.clone();
                    let view = self.services().mcp.view(&name);
                    let services = self.services().clone();
                    match view {
                        Some(view) if !view.enabled => {
                            self.spawn_mcp(tx, async move {
                                duckweed_core::app::extensions::set_mcp_server_enabled(
                                    &services, &name, true,
                                )
                                .await
                            });
                        }
                        Some(view) if view.status != McpStatus::Connected => {
                            self.spawn_mcp(tx, async move {
                                let tools = duckweed_core::app::extensions::reconnect_mcp_server(
                                    &services, &name,
                                )
                                .await?;
                                Ok(format!("已连接 MCP 服务器 {name}（{tools} 个工具）"))
                            });
                        }
                        Some(_) => {
                            self.spawn_mcp(tx, async move {
                                duckweed_core::app::extensions::set_mcp_server_enabled(
                                    &services, &name, false,
                                )
                                .await
                            });
                        }
                        None => {}
                    }
                }
                McpPanelRow::Add => {
                    self.begin_input(
                        "MCP 服务器（<名字> <URL> 或 <名字> <JSON>）",
                        crate::tui::settings::InputTarget::McpAdd,
                    );
                }
                McpPanelRow::Reconnect => {
                    let services = self.services().clone();
                    self.spawn_mcp(tx, async move {
                        duckweed_core::app::extensions::reconnect_all_mcp(&services).await;
                        Ok("已重连全部 MCP 服务器".to_string())
                    });
                }
                McpPanelRow::Empty => {}
            },
            _ => {}
        }
    }

    /// Keys inside the sub-agent panel: arrows select, Enter opens, `r` replies,
    /// `x` interrupts, Esc backs out one level.
    pub(super) fn on_subagent_key(&mut self, key: KeyEvent, _tx: &mpsc::Sender<AppMsg>) {
        let Some(selected) = self.subagent_panel else {
            return;
        };
        if self.subagent_reply {
            match key.code {
                KeyCode::Esc => {
                    self.subagent_reply = false;
                    self.input.clear();
                }
                KeyCode::Enter => self.send_subagent_reply(),
                _ => edit_input(&mut self.input, key),
            }
            return;
        }
        let len = self.subagents.len();
        match key.code {
            KeyCode::Esc => {
                if self.subagent_detail {
                    self.subagent_detail = false;
                    self.subagent_scroll = 0;
                } else {
                    self.close_subagent_panel();
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.subagent_panel = Some(selected.saturating_sub(1));
                self.subagent_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.subagent_panel = Some((selected + 1).min(len.saturating_sub(1)));
                self.subagent_scroll = 0;
            }
            KeyCode::Enter => {
                self.subagent_view = Some(selected);
                self.subagent_panel = None;
                self.subagent_detail = false;
                self.subagent_scroll = 0;
            }
            KeyCode::PageUp => {
                self.subagent_scroll = self.subagent_scroll.saturating_sub(5);
            }
            KeyCode::PageDown => {
                self.subagent_scroll = self.subagent_scroll.saturating_add(5);
            }
            KeyCode::Char('r') => {
                let running = self
                    .subagents
                    .get(selected)
                    .is_some_and(SubagentEntry::running);
                if running {
                    self.subagent_reply = true;
                    self.subagent_detail = true;
                    self.input.clear();
                } else {
                    self.flash("该子代理已结束，无法回复".to_string());
                }
            }
            KeyCode::Char('x') => self.interrupt_subagent(selected),
            _ => {}
        }
    }

    /// Keys inside the full-screen sub-agent view.
    pub(super) fn on_subagent_view_key(&mut self, key: KeyEvent) {
        let Some(index) = self.subagent_view else {
            return;
        };
        if self.subagents.is_empty() || index >= self.subagents.len() {
            self.subagent_view = None;
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.subagent_view = None;
                self.subagent_scroll = 0;
                self.input.clear();
            }
            KeyCode::Enter => self.queue_subagent_reply(index),
            KeyCode::PageUp => {
                self.subagent_scroll = self.subagent_scroll.saturating_sub(5);
            }
            KeyCode::PageDown => {
                self.subagent_scroll = self.subagent_scroll.saturating_add(5);
            }
            KeyCode::Up => {
                self.subagent_view = Some(index.saturating_sub(1));
                self.subagent_scroll = 0;
            }
            KeyCode::Down => {
                self.subagent_view = Some((index + 1).min(self.subagents.len() - 1));
                self.subagent_scroll = 0;
            }
            _ => edit_input(&mut self.input, key),
        }
    }

    /// Keys for the tool approval panel: arrows/Enter, or y/a/n shortcuts.
    pub(super) fn on_approval_key(&mut self, key: KeyEvent) {
        let Some(pending) = self.pending_approval.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                pending.index = pending.index.saturating_sub(1);
            }
            KeyCode::PageUp => {
                self.approval_scroll = self.approval_scroll.saturating_sub(5);
            }
            KeyCode::PageDown => {
                self.approval_scroll = self.approval_scroll.saturating_add(5);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                pending.index = (pending.index + 1) % PendingApproval::OPTIONS.len();
            }
            KeyCode::Char('y') | KeyCode::Char('1') => {
                pending.index = 0;
                self.finish_approval();
            }
            KeyCode::Char('a') | KeyCode::Char('2') => {
                pending.index = 1;
                self.finish_approval();
            }
            KeyCode::Char('n') | KeyCode::Char('3') | KeyCode::Esc => {
                pending.index = 2;
                self.finish_approval();
            }
            KeyCode::Enter => self.finish_approval(),
            _ => {}
        }
    }

    pub(super) fn finish_approval(&mut self) {
        let Some(mut pending) = self.pending_approval.take() else {
            return;
        };
        // Show the next queued request (if any) after this one is answered.
        self.pending_approval = self.approval_queue.pop_front();
        let choice = pending.choice();
        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(choice);
        }
        match choice {
            PermissionChoice::AllowOnce => {
                self.flash(format!("已允许一次：{}", pending.call.name));
            }
            PermissionChoice::AllowAlways => {
                self.permission_gate.allow_always(&pending.call.name);
                self.flash(format!("本会话始终允许：{}", pending.call.name));
            }
            PermissionChoice::Deny => {
                self.flash(format!("已拒绝：{}", pending.call.name));
            }
        }
    }

    /// Keys for the post-plan approval panel.
    pub(super) fn on_plan_offer_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) {
        // The plan itself lives in the transcript above the panel, so let the
        // user page through it instead of approving blind.
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.scroll_transcript(10, key.code == KeyCode::PageUp);
            return;
        }
        let Some(offer) = self.plan_offer.as_mut() else {
            return;
        };
        let len = PlanOffer::OPTIONS.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                offer.index = offer.index.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                offer.index = (offer.index + 1) % len;
            }
            KeyCode::Char('1') => {
                offer.index = 0;
                self.finish_plan_offer(tx);
            }
            KeyCode::Char('2') => {
                offer.index = 1;
                self.finish_plan_offer(tx);
            }
            KeyCode::Char('3') | KeyCode::Esc => {
                offer.index = 2;
                self.finish_plan_offer(tx);
            }
            KeyCode::Enter => self.finish_plan_offer(tx),
            _ => {}
        }
    }

    pub(super) fn finish_plan_offer(&mut self, tx: &mpsc::Sender<AppMsg>) {
        let Some(offer) = self.plan_offer.take() else {
            return;
        };
        match offer.index {
            0 | 1 => {
                let mode = if offer.index == 0 {
                    PermissionMode::Auto
                } else {
                    PermissionMode::AcceptEdits
                };
                self.permission_gate.set_mode(mode);
                self.flash(format!("已批准计划，进入{}模式", mode.label()));
                self.input.set_text("计划已批准，请按上面的计划开始实现。");
                self.submit(tx);
            }
            _ => {
                self.flash("继续规划（仍为只读模式）".to_string());
            }
        }
    }

    pub(super) fn on_setup_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) {
        let Some(setup) = self.setup.as_ref() else {
            return;
        };
        let step = setup.step;
        match step {
            SetupStep::Protocol => match key.code {
                KeyCode::Esc => self.leave_setup(),
                KeyCode::Up => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.protocol_index = setup.protocol_index.saturating_sub(1);
                }
                KeyCode::Down => {
                    let setup = self.setup.as_mut().expect("setup");
                    if setup.protocol_index + 1 < PROTOCOLS.len() {
                        setup.protocol_index += 1;
                    }
                }
                KeyCode::Enter => {
                    let setup = self.setup.as_mut().expect("setup");
                    let format = PROTOCOLS[setup.protocol_index];
                    setup.provider = Some(format);
                    setup.company_index = 0;
                    setup.error = None;
                    setup.step = SetupStep::Company;
                }
                _ => {}
            },
            SetupStep::Company => match key.code {
                KeyCode::Esc => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.error = None;
                    setup.step = SetupStep::Protocol;
                }
                KeyCode::Up => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.company_index = setup.company_index.saturating_sub(1);
                }
                KeyCode::Down => {
                    let setup = self.setup.as_mut().expect("setup");
                    let count = setup
                        .provider
                        .map(companies_for)
                        .map(|companies| companies.len())
                        .unwrap_or(0)
                        + 1;
                    if setup.company_index + 1 < count {
                        setup.company_index += 1;
                    }
                }
                KeyCode::Enter => {
                    let selected = {
                        let setup = self.setup.as_ref().expect("setup");
                        let companies = setup.provider.map(companies_for).unwrap_or_default();
                        companies.get(setup.company_index).copied()
                    };
                    let setup = self.setup.as_mut().expect("setup");
                    match selected {
                        Some(index) => {
                            let preset = &PRESETS[index];
                            setup.preset_index = Some(index);
                            setup.provider = Some(preset.format);
                            setup.base_url.set_text(preset.base_url);
                            setup.error = None;
                            setup.step = SetupStep::ApiKey;
                        }
                        None => {
                            setup.preset_index = None;
                            setup.base_url.clear();
                            setup.error = None;
                            setup.step = SetupStep::BaseUrl;
                        }
                    }
                }
                _ => {}
            },
            SetupStep::BaseUrl => {
                if key.code == KeyCode::Esc {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.preset_index = None;
                    setup.error = None;
                    setup.step = SetupStep::Company;
                    return;
                }
                self.edit_setup_input(key);
                if key.code == KeyCode::Enter {
                    let setup = self.setup.as_mut().expect("setup");
                    let value = setup.base_url.text().trim().to_string();
                    let format = setup.provider.unwrap_or_else(|| detect_format(&value));
                    setup.provider = Some(format);
                    if value.is_empty() {
                        setup.base_url.set_text(defaults(format).0);
                    } else {
                        setup.base_url.set_text(&value);
                    }
                    setup.error = None;
                    setup.step = SetupStep::ApiKey;
                }
            }
            SetupStep::ApiKey => {
                if key.code == KeyCode::Esc {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.error = None;
                    setup.step = if setup.preset_index.is_some() {
                        SetupStep::Company
                    } else {
                        SetupStep::BaseUrl
                    };
                    return;
                }
                self.edit_setup_input(key);
                if key.code == KeyCode::Enter {
                    let ready = {
                        let setup = self.setup.as_mut().expect("setup");
                        let value = setup.api_key.text().trim().to_string();
                        if value.is_empty() {
                            setup.error = Some("API Key 不能为空".into());
                            false
                        } else {
                            setup.api_key.set_text(&value);
                            setup.error = None;
                            true
                        }
                    };
                    if ready {
                        self.start_fetch(tx);
                    }
                }
            }
            SetupStep::Fetching => {
                // The request may hang; Esc backs out of the flow the same way
                // it does one page earlier.
                if key.code == KeyCode::Esc {
                    self.leave_setup();
                }
            }
            SetupStep::Model => match key.code {
                KeyCode::Up => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.model_index = setup.model_index.saturating_sub(1);
                }
                KeyCode::Down => {
                    let setup = self.setup.as_mut().expect("setup");
                    if setup.model_index + 1 < setup.models.len() {
                        setup.model_index += 1;
                    }
                }
                KeyCode::PageUp => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.model_index = setup.model_index.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.model_index =
                        (setup.model_index + 10).min(setup.models.len().saturating_sub(1));
                }
                KeyCode::Esc => self.cancel_setup(),
                KeyCode::Enter => {
                    let model = self
                        .setup
                        .as_ref()
                        .and_then(|setup| setup.models.get(setup.model_index).cloned());
                    if let Some(model) = model {
                        let _ = self.activate_from_setup(model);
                    }
                }
                KeyCode::Char('r') | KeyCode::Char('R') => self.start_fetch(tx),
                KeyCode::Char('m') | KeyCode::Char('M') => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.manual_model.clear();
                    setup.error = None;
                    setup.step = SetupStep::ManualModel;
                }
                _ => {}
            },
            SetupStep::ModelError => match key.code {
                KeyCode::Esc => self.cancel_setup(),
                KeyCode::Char('r') | KeyCode::Char('R') => self.start_fetch(tx),
                KeyCode::Char('m') | KeyCode::Char('M') => {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.manual_model.clear();
                    setup.error = None;
                    setup.step = SetupStep::ManualModel;
                }
                _ => {}
            },
            SetupStep::ManualModel => {
                if key.code == KeyCode::Esc {
                    let setup = self.setup.as_mut().expect("setup");
                    setup.error = None;
                    setup.step = if setup.models.is_empty() {
                        SetupStep::ApiKey
                    } else {
                        SetupStep::Model
                    };
                    return;
                }
                self.edit_setup_input(key);
                if key.code == KeyCode::Enter {
                    let value = self
                        .setup
                        .as_ref()
                        .map(|setup| setup.manual_model.text().trim().to_string())
                        .unwrap_or_default();
                    if value.is_empty() {
                        if let Some(setup) = self.setup.as_mut() {
                            setup.error = Some("模型 ID 不能为空".into());
                        }
                    } else {
                        let _ = self.activate_from_setup(value);
                    }
                }
            }
        }
    }

    pub(super) fn on_chat_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) {
        if self.pending_input.is_some() {
            match key.code {
                KeyCode::Esc => self.cancel_pending_input(),
                KeyCode::Enter => self.submit(tx),
                _ => edit_input(&mut self.input, key),
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O'))
        {
            self.toggle_all_tools();
            return;
        }
        if self.session.is_compacting() {
            match key.code {
                KeyCode::Esc => self.cancel_compaction(),
                KeyCode::Enter => {
                    self.flash("正在压缩上下文，稍后再发送".to_string());
                }
                _ => edit_input(&mut self.input, key),
            }
            return;
        }
        if self.session.is_streaming() {
            // Send now: unlike Enter (which queues while busy) this stops the
            // running turn and sends the draft immediately.
            if is_send_now(&key) {
                self.send_now(tx);
                return;
            }
            match key.code {
                // Soft interrupt: the text is queued and delivered before the
                // next request instead of aborting the run.
                KeyCode::Enter => self.queue_message(),
                // Esc only takes back the last queued message; it never aborts.
                KeyCode::Esc => {
                    if !self.take_back_queued() {
                        self.auto_scroll = true;
                    }
                }
                KeyCode::PageUp => self.scroll_transcript(10, true),
                KeyCode::PageDown => self.scroll_transcript(10, false),
                _ => edit_input(&mut self.input, key),
            }
            return;
        }
        if self.cost_open {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                self.cost_open = false;
            }
            return;
        }

        if let Some(index) = self.resume_index {
            match key.code {
                KeyCode::Up => {
                    self.resume_index = Some(index.saturating_sub(1));
                }
                KeyCode::Down => {
                    if index + 1 < self.resume_sessions.len() {
                        self.resume_index = Some(index + 1);
                    }
                }
                KeyCode::Enter => {
                    let path = self
                        .resume_sessions
                        .get(index)
                        .map(|summary| summary.path.clone());
                    self.resume_index = None;
                    if let Some(path) = path {
                        match session::load(&path) {
                            Ok(data) => self.apply_session(data),
                            Err(error) => {
                                self.push_system(format!("恢复对话失败：{error}"));
                            }
                        }
                    }
                }
                KeyCode::Esc => self.resume_index = None,
                _ => {}
            }
            return;
        }

        if let Some(index) = self.think_index {
            match key.code {
                KeyCode::Up => {
                    self.think_index = Some(index.saturating_sub(1));
                }
                KeyCode::Down => {
                    if index + 1 < THINK_LEVELS.len() {
                        self.think_index = Some(index + 1);
                    }
                }
                KeyCode::Enter => {
                    let level = THINK_LEVELS[index].0;
                    self.think_index = None;
                    self.apply_thinking(level);
                }
                KeyCode::Esc => self.think_index = None,
                _ => {}
            }
            return;
        }

        let matches = duckweed_core::app::commands::matches(&self.input.text());
        if !matches.is_empty() {
            self.command_index = self.command_index.min(matches.len() - 1);
            match key.code {
                KeyCode::Up => {
                    self.command_index = (self.command_index + matches.len() - 1) % matches.len();
                    return;
                }
                KeyCode::Down => {
                    self.command_index = (self.command_index + 1) % matches.len();
                    return;
                }
                KeyCode::Tab => {
                    let index = matches[self.command_index];
                    self.input
                        .set_text(duckweed_core::app::commands::COMMANDS[index].0);
                    self.command_index = 0;
                    return;
                }
                KeyCode::Enter => {
                    let typed = self.input.text().trim().to_string();
                    let exact = duckweed_core::app::commands::COMMANDS
                        .iter()
                        .any(|(name, _)| *name == typed);
                    if !exact {
                        let index = matches[self.command_index];
                        self.input
                            .set_text(duckweed_core::app::commands::COMMANDS[index].0);
                    }
                    self.submit(tx);
                    return;
                }
                KeyCode::Esc => {
                    self.input.clear();
                    self.command_index = 0;
                    return;
                }
                _ => {}
            }
        }

        if is_send_now(&key) {
            self.send_now(tx);
            return;
        }
        match key.code {
            KeyCode::Enter => self.submit(tx),
            KeyCode::Char('h') | KeyCode::Char('H')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.input.backspace()
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if ch == '\u{8}' || ch == '\u{7f}' {
                    self.input.backspace();
                } else {
                    self.input.insert_char(ch);
                }
                self.command_index = 0;
            }
            KeyCode::Backspace => {
                self.input.backspace();
                self.command_index = 0;
            }
            KeyCode::Delete => {
                self.input.delete();
                self.command_index = 0;
            }
            KeyCode::Left => self.input.move_left(),
            KeyCode::Right => self.input.move_right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => self.history_prev(),
            KeyCode::Down => self.history_next(),
            KeyCode::PageUp => self.scroll_transcript(10, true),
            KeyCode::PageDown => self.scroll_transcript(10, false),
            KeyCode::Esc => self.escape_idle(),
            _ => {}
        }
    }
}
