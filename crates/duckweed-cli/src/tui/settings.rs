//! Action panels for the commands that configure or inspect a subsystem.
//!
//! `/search`, `/plugin`, `/hooks`, `/tasks` and `/memory` used to print their
//! state as a stack of transcript lines. They now open one panel that lists the
//! current state, with the operations on the selected row, the same way `/skill`
//! and `/mcp` already work. Values that need free text (an API key, a plugin
//! path, a memory note) are typed into the input box: the panel asks for them
//! and the input title says so until Enter saves or Esc cancels.

use super::panels::{draw_selection_panel, draw_text_panel};
use super::*;

use duckweed_core::memory::MemoryEntry;
use duckweed_core::tools::websearch;

use super::chat::relative_time;

/// Which action panel is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanelKind {
    Search,
    Plugins,
    Hooks,
    Tasks,
    Memory,
}

/// The open panel and its selected row.
#[derive(Clone, Copy, Debug)]
pub(super) struct ActionPanel {
    pub(super) kind: PanelKind,
    pub(super) selected: usize,
}

/// Free text the panel is waiting for (`Enter` saves, `Esc` cancels).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingInput {
    pub(super) label: String,
    pub(super) target: InputTarget,
}

/// Where a typed value goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InputTarget {
    SearchDeepSeekKey,
    SearchBraveKey,
    SearchFofaKey,
    SearchBaseUrl,
    PluginInstall,
    MemoryAdd,
    SkillInstall,
    McpAdd,
}

/// Read-only text a panel opens when Enter selects one row.
///
/// Lists live on the transcript's bottom rows, so printing the item there
/// would put it behind the panel that was opened to inspect it. The detail
/// replaces the list instead: arrows scroll it, Esc returns to the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PanelDetail {
    pub(super) title: String,
    pub(super) lines: Vec<String>,
    pub(super) scroll: u16,
}

/// Detail view of one memory entry: scope, tags and update time, then the full
/// note. Scope and tags come from the store; the note text itself is data.
fn memory_detail(entry: &MemoryEntry) -> PanelDetail {
    let mut meta = format!("作用域：{}", entry.scope.label());
    if !entry.tags.is_empty() {
        meta.push_str(&format!(" · 标签：{}", entry.tags.join("、")));
    }
    if entry.updated > 0 {
        meta.push_str(&format!(" · 更新：{}", relative_time(entry.updated)));
    }
    let mut lines = vec![meta, String::new()];
    lines.extend(entry.text.lines().map(str::to_string));
    PanelDetail {
        title: format!("记忆 · {}", entry.title),
        lines,
        scroll: 0,
    }
}

/// Detail view of one multi-line result (a search test or another dump).
pub(super) fn text_detail(title: &str, text: &str) -> PanelDetail {
    let lines = if text.trim().is_empty() {
        vec!["（没有输出）".to_string()]
    } else {
        text.lines().map(str::to_string).collect()
    };
    PanelDetail {
        title: title.to_string(),
        lines,
        scroll: 0,
    }
}

impl PanelKind {
    /// Title shown on the panel; keys are listed too.
    fn title(self) -> &'static str {
        match self {
            Self::Search => "网页搜索：Enter 操作 · d 清除 · Esc 关闭",
            Self::Plugins => "插件：Enter 启用/禁用 · u 卸载 · i 安装 · r 重载 · Esc 关闭",
            Self::Hooks => "Hooks：r 重新加载 · Esc 关闭",
            Self::Tasks => "任务与 PTY：Enter 停止/关闭 · Esc 关闭",
            Self::Memory => "记忆：Enter 查看 · d 删除 · a 添加 · Esc 关闭",
        }
    }
}

impl App {
    /// Open one action panel, closing every other floating panel first.
    pub(super) fn open_action_panel(&mut self, kind: PanelKind) {
        self.action_panel = Some(ActionPanel { kind, selected: 0 });
        self.panel_detail = None;
        self.panel_confirm = None;
        self.pending_input = None;
        self.resume_index = None;
        self.think_index = None;
        self.skill_panel = None;
        self.mcp_panel = None;
        self.subagent_panel = None;
        self.cost_open = false;
        self.input.clear();
    }

    /// Rows of the open panel: `(label, hint)`.
    pub(super) fn action_panel_rows(&self) -> Vec<(String, String)> {
        let Some(panel) = self.action_panel else {
            return Vec::new();
        };
        match panel.kind {
            PanelKind::Search => self.search_rows(),
            PanelKind::Plugins => self.plugin_rows(),
            PanelKind::Hooks => self.hook_rows(),
            PanelKind::Tasks => self.task_rows(),
            PanelKind::Memory => self.memory_rows(),
        }
    }

    fn search_rows(&self) -> Vec<(String, String)> {
        let settings = self.services().search.get();
        let view = websearch::view(&settings);
        vec![
            (
                format!("服务：{}（偏好 {}）", view.resolved, view.provider),
                format!("{} · Enter 切换服务", view.provider_source),
            ),
            (
                format!("DeepSeek Key：{}", view.deepseek),
                "Enter 输入新 Key · d 删除".to_string(),
            ),
            (
                format!("Brave Key：{}", view.brave),
                "Enter 输入新 Key · d 删除".to_string(),
            ),
            (
                format!("FOFA Key：{}", view.fofa),
                "Enter 输入新 Key · d 删除".to_string(),
            ),
            (
                format!("API 地址：{}", view.base_url),
                "Enter 输入网关地址 · d 恢复默认".to_string(),
            ),
            (
                "试搜一次".to_string(),
                "Enter 用当前配置试搜一次".to_string(),
            ),
            (
                format!("配置文件：{}", view.config_path),
                "只读".to_string(),
            ),
        ]
    }

    fn plugin_rows(&self) -> Vec<(String, String)> {
        let registry = self.services().plugins.get();
        if registry.list().is_empty() {
            return vec![(
                "没有安装插件".to_string(),
                "按 i 输入插件目录或 git 地址安装".to_string(),
            )];
        }
        registry
            .list()
            .iter()
            .map(|plugin| {
                let hint = plugin
                    .description
                    .clone()
                    .or_else(|| plugin.version.clone())
                    .unwrap_or_else(|| plugin.dir.display().to_string());
                (
                    format!(
                        "{} {}（{}）",
                        if plugin.enabled { "[x]" } else { "[ ]" },
                        plugin.name,
                        plugin.source.label()
                    ),
                    clip_to_width(&hint, 60),
                )
            })
            .collect()
    }

    fn hook_rows(&self) -> Vec<(String, String)> {
        let hooks = self.services().hooks.get();
        let rows = hooks.event_rows();
        if rows.is_empty() {
            return vec![(
                "没有配置生命周期 Hooks".to_string(),
                "配置见 ~/.duckweed/hooks.json".to_string(),
            )];
        }
        let mut out: Vec<(String, String)> = rows
            .into_iter()
            .map(|(event, count)| (event, format!("{count} 个处理器")))
            .collect();
        out.push((
            "重新加载 Hooks".to_string(),
            "Enter 或 r 重新读取配置".to_string(),
        ));
        out
    }

    fn task_rows(&self) -> Vec<(String, String)> {
        let rows = self.services().tasks.panel_rows();
        if rows.is_empty() {
            return vec![(
                "没有后台任务或 PTY 会话".to_string(),
                "bash 的 background=true / shell_open 可创建".to_string(),
            )];
        }
        rows.into_iter()
            .map(|row| {
                let kind = match row.kind {
                    duckweed_core::tasks::TaskPanelKind::Task => "后台任务",
                    duckweed_core::tasks::TaskPanelKind::Shell => "PTY 会话",
                };
                (
                    format!("{kind} · {}", row.label),
                    format!(
                        "{}{}",
                        clip_to_width(&row.hint, 50),
                        if row.running { "" } else { " · 已结束" }
                    ),
                )
            })
            .collect()
    }

    fn memory_rows(&self) -> Vec<(String, String)> {
        let store = self.services().memory.get();
        let entries = store.entries();
        if entries.is_empty() {
            return vec![(
                "没有记忆".to_string(),
                "按 a 添加一条（Enter 保存）".to_string(),
            )];
        }
        entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                (
                    format!("[{}] {}", entry.scope.label(), entry.title),
                    format!("第 {} 条 · d 删除", index + 1),
                )
            })
            .collect()
    }

    /// Draw the open panel: the selected item's detail when one is open, the
    /// list otherwise.
    pub(super) fn draw_action_panel(
        &mut self,
        frame: &mut Frame,
        message_area: Rect,
        input_area: Rect,
    ) {
        let Some(panel) = self.action_panel else {
            self.panel_detail = None;
            return;
        };
        if let Some(detail) = self.panel_detail.as_mut() {
            detail.scroll = draw_text_panel(
                frame,
                message_area,
                input_area,
                &detail.title,
                &detail.lines,
                detail.scroll,
            );
            // The list is not drawn under the detail, so it must not keep
            // clickable rows alive.
            self.mouse_list = None;
            return;
        }
        let rows = self.action_panel_rows();
        let len = rows.len();
        if len == 0 {
            self.action_panel = None;
            return;
        }
        let selected = panel.selected.min(len - 1);
        // Keep the highlighted row in sync when the list shrank.
        if let Some(panel) = self.action_panel.as_mut() {
            panel.selected = selected;
        }
        let title = match (&self.panel_confirm, panel.kind) {
            (Some(name), PanelKind::Plugins) => format!("再按 u 确认卸载插件 {name}"),
            (Some(name), PanelKind::Memory) => format!("再按 d 确认删除记忆 {name}"),
            _ => panel.kind.title().to_string(),
        };
        if let Some((area, start)) =
            draw_selection_panel(frame, message_area, input_area, &title, &rows, selected)
        {
            self.mouse_list = Some(MouseListHit {
                area,
                start,
                len,
                kind: MouseListKind::Actions,
            });
        }
    }

    /// Handle keys while an action panel is open.
    pub(super) fn on_action_key(&mut self, key: KeyEvent, tx: &mpsc::Sender<AppMsg>) {
        if self.panel_detail.is_some() {
            self.on_panel_detail_key(key);
            return;
        }
        let Some(panel) = self.action_panel else {
            return;
        };
        let len = self.action_panel_rows().len();
        if len == 0 {
            self.action_panel = None;
            return;
        }
        let selected = panel.selected.min(len - 1);
        match key.code {
            KeyCode::Esc => {
                if self.panel_confirm.take().is_some() {
                    return;
                }
                self.action_panel = None;
                self.panel_detail = None;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(panel) = self.action_panel.as_mut() {
                    panel.selected = selected.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(panel) = self.action_panel.as_mut() {
                    panel.selected = (selected + 1).min(len - 1);
                }
            }
            KeyCode::Enter => self.activate_panel_row(selected, tx),
            KeyCode::Char('d') => self.clear_panel_row(selected),
            KeyCode::Char('u') => self.remove_panel_row(selected, tx),
            KeyCode::Char('a') => self.add_panel_entry(),
            KeyCode::Char('i') => self.install_plugin_prompt(),
            KeyCode::Char('r') => self.reload_panel(tx),
            _ => {}
        }
    }

    /// Keys while a detail view is open: arrows/Page keys scroll, Home/End jump,
    /// Esc returns to the list. The list's own keys stay inert so a stray `d`
    /// cannot delete the entry that is being read.
    fn on_panel_detail_key(&mut self, key: KeyEvent) {
        enum Action {
            Close,
            Scroll(isize),
            Top,
            Bottom,
        }
        let action = match key.code {
            KeyCode::Esc => Action::Close,
            KeyCode::Up | KeyCode::Char('k') => Action::Scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => Action::Scroll(1),
            KeyCode::PageUp => Action::Scroll(-10),
            KeyCode::PageDown => Action::Scroll(10),
            KeyCode::Home => Action::Top,
            KeyCode::End => Action::Bottom,
            _ => return,
        };
        match action {
            Action::Close => self.panel_detail = None,
            Action::Top => {
                if let Some(detail) = self.panel_detail.as_mut() {
                    detail.scroll = 0;
                }
            }
            // The draw step clamps this to the content, so parking it past the
            // end lands on the last page on the next frame.
            Action::Bottom => {
                if let Some(detail) = self.panel_detail.as_mut() {
                    detail.scroll = u16::MAX;
                }
            }
            Action::Scroll(delta) => {
                if let Some(detail) = self.panel_detail.as_mut() {
                    detail.scroll = if delta.is_negative() {
                        detail.scroll.saturating_sub(delta.unsigned_abs() as u16)
                    } else {
                        detail.scroll.saturating_add(delta as u16)
                    };
                }
            }
        }
    }

    /// Enter on the selected row.
    fn activate_panel_row(&mut self, selected: usize, tx: &mpsc::Sender<AppMsg>) {
        let Some(panel) = self.action_panel else {
            return;
        };
        match panel.kind {
            PanelKind::Search => match selected {
                0 => self.cycle_search_provider(),
                1 => self.begin_input("DeepSeek API Key", InputTarget::SearchDeepSeekKey),
                2 => self.begin_input("Brave API Key", InputTarget::SearchBraveKey),
                3 => self.begin_input("FOFA API Key", InputTarget::SearchFofaKey),
                4 => self.begin_input("搜索 API 网关地址", InputTarget::SearchBaseUrl),
                5 => self.test_search(tx),
                _ => self.flash("配置文件为只读信息".to_string()),
            },
            PanelKind::Plugins => self.toggle_selected_plugin(selected, tx),
            PanelKind::Hooks => {
                if selected + 1 == self.hook_rows().len() {
                    self.reload_hooks();
                }
            }
            PanelKind::Tasks => self.finish_selected_task(selected, tx),
            PanelKind::Memory => self.show_selected_memory(selected),
        }
    }

    /// `d` on the selected row: reset a search value or delete a memory entry.
    fn clear_panel_row(&mut self, selected: usize) {
        let Some(panel) = self.action_panel else {
            return;
        };
        match panel.kind {
            PanelKind::Search => match selected {
                1 => self.set_search_key("deepseek", None),
                2 => self.set_search_key("brave", None),
                3 => self.set_search_key("fofa", None),
                4 => {
                    if let Err(error) =
                        self.apply_search_settings(|settings| settings.base_url = None)
                    {
                        self.push_system(error);
                    }
                }
                _ => {}
            },
            PanelKind::Memory => {
                let name = self.memory_title(selected);
                let confirmed = self.panel_confirm.as_deref() == Some(name.as_str());
                if !confirmed {
                    if !name.is_empty() {
                        self.panel_confirm = Some(name);
                    }
                    return;
                }
                self.panel_confirm = None;
                let result = match duckweed_core::app::memory::remove_at(self.services(), selected)
                {
                    Ok(title) => format!("已删除记忆：{title}"),
                    Err(error) => error,
                };
                self.push_system(result);
                self.clamp_action_selection();
            }
            _ => {}
        }
    }

    /// `u` on the selected row: uninstall a plugin.
    fn remove_panel_row(&mut self, selected: usize, tx: &mpsc::Sender<AppMsg>) {
        let Some(panel) = self.action_panel else {
            return;
        };
        if panel.kind != PanelKind::Plugins {
            return;
        }
        let Some(name) = self
            .services()
            .plugins
            .get()
            .list()
            .get(selected)
            .map(|plugin| plugin.name.clone())
        else {
            return;
        };
        let confirmed = self.panel_confirm.as_deref() == Some(name.as_str());
        if !confirmed {
            self.panel_confirm = Some(name);
            return;
        }
        self.panel_confirm = None;
        let services = self.services().clone();
        let workspace = self.workspace_root.clone();
        let home = self.home.clone();
        self.spawn_extensions(tx, async move {
            duckweed_core::app::extensions::remove_plugin(&services, &workspace, &home, &name).await
        });
        self.clamp_action_selection();
    }

    pub(super) fn begin_input(&mut self, label: &str, target: InputTarget) {
        self.pending_input = Some(PendingInput {
            label: label.to_string(),
            target,
        });
        self.input.clear();
        self.flash(format!("输入 {label} 后按 Enter 保存，Esc 取消"));
    }

    /// Whether the panel is asking for a secret (keys are echoed as bullets).
    pub(super) fn pending_input_is_secret(&self) -> bool {
        matches!(
            self.pending_input.as_ref().map(|pending| pending.target),
            Some(
                InputTarget::SearchDeepSeekKey
                    | InputTarget::SearchBraveKey
                    | InputTarget::SearchFofaKey
            )
        )
    }

    /// Cancel a pending input without saving.
    pub(super) fn cancel_pending_input(&mut self) {
        if let Some(pending) = self.pending_input.take() {
            self.input.clear();
            self.flash(format!("已取消：{}", pending.label));
        }
    }

    /// Save the text the panel asked for.
    pub(super) fn apply_pending_input(&mut self, value: &str, tx: &mpsc::Sender<AppMsg>) {
        let Some(pending) = self.pending_input.take() else {
            return;
        };
        let value = value.trim().to_string();
        if value.is_empty() {
            self.flash(format!("{} 不能为空，已取消", pending.label));
            return;
        }
        match pending.target {
            InputTarget::SearchDeepSeekKey => self.set_search_key("deepseek", Some(value)),
            InputTarget::SearchBraveKey => self.set_search_key("brave", Some(value)),
            InputTarget::SearchFofaKey => self.set_search_key("fofa", Some(value)),
            InputTarget::SearchBaseUrl => {
                if !(value.starts_with("http://") || value.starts_with("https://")) {
                    self.flash("地址需要以 http:// 或 https:// 开头".to_string());
                    return;
                }
                let value = value.trim_end_matches('/').to_string();
                let result = self.apply_search_settings(|settings| settings.base_url = Some(value));
                match result {
                    Ok(()) => self.flash("已保存搜索 API 地址".to_string()),
                    Err(error) => self.push_system(error),
                }
            }
            InputTarget::PluginInstall => self.install_plugin(&value, tx),
            InputTarget::SkillInstall => self.install_skill_from(
                &value,
                None,
                duckweed_core::skills::SkillScope::Project,
                tx,
            ),
            InputTarget::McpAdd => self.add_mcp_server_from(&value, tx),
            InputTarget::MemoryAdd => {
                let message = duckweed_core::app::memory::save_note(self.services(), &value);
                self.push_system(message);
            }
        }
    }

    fn clamp_action_selection(&mut self) {
        if self.action_panel.is_none() {
            return;
        }
        let len = self.action_panel_rows().len();
        if len == 0 {
            self.action_panel = None;
            return;
        }
        if let Some(panel) = self.action_panel.as_mut() {
            panel.selected = panel.selected.min(len - 1);
        }
    }

    // ---- search -----------------------------------------------------------

    fn cycle_search_provider(&mut self) {
        const ORDER: [&str; 5] = ["auto", "deepseek", "brave", "duckduckgo", "fofa"];
        let current = self
            .services()
            .search
            .get()
            .provider
            .clone()
            .unwrap_or_else(|| "auto".to_string());
        let current = if current.eq_ignore_ascii_case("ddg") {
            "duckduckgo".to_string()
        } else {
            current
        };
        let index = ORDER.iter().position(|name| *name == current).unwrap_or(0);
        let next = ORDER[(index + 1) % ORDER.len()];
        let result =
            self.apply_search_settings(|settings| settings.provider = Some(next.to_string()));
        match result {
            Ok(()) => self.flash(format!("搜索服务：{next}")),
            Err(error) => self.push_system(error),
        }
    }

    fn set_search_key(&mut self, service: &str, key: Option<String>) {
        let service = service.to_string();
        let result = self.apply_search_settings(|settings| match service.as_str() {
            "deepseek" => settings.deepseek_api_key = key.clone(),
            "brave" => settings.brave_api_key = key.clone(),
            "fofa" => settings.fofa_api_key = key.clone(),
            _ => {}
        });
        if let Err(error) = result {
            self.push_system(error);
            return;
        }
        match key {
            Some(_) => self.flash(format!("已保存 {service} 搜索 Key")),
            None => self.flash(format!("已删除 {service} 搜索 Key")),
        }
    }

    fn test_search(&mut self, tx: &mpsc::Sender<AppMsg>) {
        let settings = self.services().search.get();
        let tx = tx.clone();
        self.flash("正在试搜…".to_string());
        tokio::spawn(async move {
            let args = serde_json::json!({
                "query": websearch::sample_query(&settings),
                "max_results": 5
            });
            let output = websearch::run(&args, &settings).await;
            let _ = tx.send(AppMsg::SearchTest(output)).await;
        });
    }

    // ---- plugins ----------------------------------------------------------

    /// Enter on a plugin row: the same use case as `/plugin enable|disable`.
    fn toggle_selected_plugin(&mut self, selected: usize, tx: &mpsc::Sender<AppMsg>) {
        let Some((name, enabled)) = self
            .services()
            .plugins
            .get()
            .list()
            .get(selected)
            .map(|plugin| (plugin.name.clone(), plugin.enabled))
        else {
            return;
        };
        let services = self.services().clone();
        let workspace = self.workspace_root.clone();
        let home = self.home.clone();
        self.spawn_extensions(tx, async move {
            duckweed_core::app::extensions::set_plugin_enabled(
                &services, &workspace, &home, &name, !enabled,
            )
            .await
        });
    }

    fn install_plugin_prompt(&mut self) {
        if self.action_panel.map(|panel| panel.kind) != Some(PanelKind::Plugins) {
            return;
        }
        self.begin_input("插件目录或 git 地址", InputTarget::PluginInstall);
    }

    fn install_plugin(&mut self, source: &str, tx: &mpsc::Sender<AppMsg>) {
        let source = source.to_string();
        let services = self.services().clone();
        let workspace = self.workspace_root.clone();
        let home = self.home.clone();
        self.spawn_extensions(tx, async move {
            duckweed_core::app::extensions::install_plugin(
                &services, &workspace, &home, &source, None,
            )
            .await
        });
    }

    fn reload_panel(&mut self, tx: &mpsc::Sender<AppMsg>) {
        match self.action_panel.map(|panel| panel.kind) {
            Some(PanelKind::Hooks) => self.reload_hooks(),
            Some(PanelKind::Plugins) => self.reload_plugins(tx),
            _ => {}
        }
    }

    fn reload_hooks(&mut self) {
        self.reload_extension_config();
        self.flash("已重新加载 Hooks".to_string());
    }

    fn reload_plugins(&mut self, tx: &mpsc::Sender<AppMsg>) {
        let services = self.services().clone();
        let workspace = self.workspace_root.clone();
        let home = self.home.clone();
        self.spawn_extensions(tx, async move {
            duckweed_core::app::extensions::reload_plugins(&services, &workspace, &home).await
        });
    }

    // ---- tasks ------------------------------------------------------------

    fn finish_selected_task(&mut self, selected: usize, tx: &mpsc::Sender<AppMsg>) {
        let rows = self.services().tasks.panel_rows();
        let Some(row) = rows.get(selected) else {
            return;
        };
        let manager = self.services().tasks.clone();
        let id = row.id.clone();
        let tx = tx.clone();
        let kind = row.kind;
        if !row.running {
            self.flash(format!("{} 已经结束", row.id));
            return;
        }
        tokio::spawn(async move {
            let message = match kind {
                duckweed_core::tasks::TaskPanelKind::Task => manager.task_stop(&id).await,
                duckweed_core::tasks::TaskPanelKind::Shell => manager.shell_close(&id).await,
            };
            let message = match message {
                Ok(message) => message,
                Err(error) => error,
            };
            let _ = tx.send(AppMsg::Panel(message)).await;
        });
    }

    // ---- memory -----------------------------------------------------------

    fn add_panel_entry(&mut self) {
        if self.action_panel.map(|panel| panel.kind) != Some(PanelKind::Memory) {
            return;
        }
        self.begin_input("记忆内容", InputTarget::MemoryAdd);
    }

    /// Enter on a memory row: open the full note in the detail view. Printing
    /// it to the transcript would hide it behind this very panel.
    fn show_selected_memory(&mut self, selected: usize) {
        let store = self.services().memory.get();
        let Some(entry) = store.entries().get(selected) else {
            return;
        };
        self.show_memory_entry(entry);
    }

    /// Show one memory entry in the detail view (also the test seam: the store
    /// cannot be seeded from this crate's tests).
    pub(super) fn show_memory_entry(&mut self, entry: &MemoryEntry) {
        // Reading a note between the two `d` presses must not leave the delete
        // confirmation armed for the next key.
        self.panel_confirm = None;
        self.panel_detail = Some(memory_detail(entry));
    }

    fn memory_title(&self, selected: usize) -> String {
        self.services()
            .memory
            .get()
            .entries()
            .get(selected)
            .map(|entry| entry.title.clone())
            .unwrap_or_default()
    }
}
