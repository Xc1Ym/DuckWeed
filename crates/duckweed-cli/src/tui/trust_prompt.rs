//! First-run workspace trust dialog.
//!
//! Opening an unfamiliar repository must not silently load project-scoped MCP
//! servers, hooks, plugins or skills, so the first session in a directory that
//! carries such configuration asks for an explicit decision. The dialog follows
//! Claude Code's folder-trust gate: it names the directory, lists what would
//! load, and defaults to the safe answer (decline). The answer is remembered per
//! workspace and configuration digest; editing the protected files asks again.

use super::*;

use super::panels::draw_modal_panel;

impl App {
    /// Open the dialog when the workspace has an undecided project scope.
    pub(super) fn start_trust_prompt(&mut self) {
        if self.trust_prompt.is_some() {
            return;
        }
        if self.services().trust.get().needs_prompt() {
            // Default to "don't trust": a stray Enter must not load project
            // code the user has not reviewed.
            self.trust_prompt = Some(TrustPrompt { index: 1 });
        }
    }

    pub(super) fn on_trust_prompt_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) {
        enum Action {
            Move(usize),
            Decide(bool),
            Ignore,
        }
        let Some(index) = self.trust_prompt.as_ref().map(|prompt| prompt.index) else {
            return;
        };
        let action = match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                Action::Move(index.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => Action::Move((index + 1).min(1)),
            KeyCode::Enter => Action::Decide(index == 0),
            KeyCode::Char('y') | KeyCode::Char('Y') => Action::Decide(true),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Action::Decide(false),
            _ => Action::Ignore,
        };
        match action {
            Action::Move(index) => {
                if let Some(prompt) = self.trust_prompt.as_mut() {
                    prompt.index = index;
                }
            }
            Action::Decide(trusted) => self.finish_trust_prompt(trusted, tx),
            Action::Ignore => {}
        }
    }

    fn finish_trust_prompt(&mut self, trusted: bool, tx: &mpsc::Sender<AppMsg>) {
        self.trust_prompt = None;
        if trusted {
            self.trust_project(tx);
        } else {
            self.decline_project();
        }
    }

    /// Trust the workspace and load its project-scoped resources now.
    pub(super) fn trust_project(&mut self, tx: &mpsc::Sender<AppMsg>) {
        match duckweed_core::app::trust::grant(self.services(), &self.workspace_root, &self.home) {
            Ok(()) => {
                let services = self.services().clone();
                let workspace = self.workspace_root.clone();
                let home = self.home.clone();
                self.spawn_extensions(tx, async move {
                    duckweed_core::app::extensions::resync(&services, &workspace, &home).await;
                    Ok("已信任本项目：项目级 MCP / Hooks / 插件 / 技能已加载".to_string())
                });
            }
            Err(error) => self.push_system(format!("保存信任决定失败：{error}")),
        }
    }

    /// Remember that the project scope stays unloaded in this workspace.
    pub(super) fn decline_project(&mut self) {
        match duckweed_core::app::trust::decline(self.services(), &self.workspace_root, &self.home)
        {
            Ok(()) => self.push_system(
                "已选择不加载项目级配置；本次照常对话，之后可随时输入 /trust 启用。".to_string(),
            ),
            Err(error) => self.push_system(format!("保存信任决定失败：{error}")),
        }
    }

    pub(super) fn draw_trust_prompt(
        &mut self,
        frame: &mut Frame,
        message_area: Rect,
        input_area: Rect,
    ) {
        let Some(prompt) = self.trust_prompt.as_ref() else {
            return;
        };
        let trust = self.services().trust.get();
        let width = input_area.width.clamp(50, 110).min(input_area.width);
        let inner = width.saturating_sub(2) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(Span::styled(
            trust.workspace().display().to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        for line in wrap_text(
            "信任后，目录里的项目级配置会被加载，其中可能包含启动进程或运行命令的内容。只有确认该目录可信时才信任。",
            inner,
        ) {
            lines.push(Line::from(line));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "信任后加载：",
            Style::default().fg(Color::Yellow),
        )));
        let shown = trust.resources().len().min(4);
        for resource in trust.resources().iter().take(shown) {
            for line in wrap_text(&format!("  • {resource}"), inner) {
                lines.push(Line::from(line));
            }
        }
        if trust.resources().len() > shown {
            lines.push(Line::from(format!(
                "  …另有 {} 项，见 /trust status",
                trust.resources().len() - shown
            )));
        }
        lines.push(Line::from(""));
        for (index, label) in ["信任并继续", "不信任，继续（不加载）"].iter().enumerate()
        {
            let style = if index == prompt.index {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                format!("  {}. {label}", index + 1),
                style,
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "↑/↓ 选择 · Enter 确认 · y 信任 / n 不信任 · Esc 不信任",
            Style::default().fg(Color::DarkGray),
        )));
        draw_modal_panel(frame, message_area, input_area, " 是否信任此目录？ ", lines);
    }
}
