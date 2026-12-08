//! Slash-command handlers that are not covered by a dedicated module
//! (`/hooks`, `/tasks`, `/plugin`, `/trust`, `/memory`, dispatch, `/think`).

use super::*;

use super::skills_mcp::tokenize;

impl App {
    /// `/skill` and its subcommands.
    /// `/hooks` and `/hooks reload`.
    pub(super) fn handle_hooks_command(&mut self, sub: Option<&str>) {
        match sub {
            // The bare command opens the visual panel; `list` stays textual for
            // scripts and for copying.
            None => self.open_action_panel(super::settings::PanelKind::Hooks),
            Some("list") => self.push_system(self.services().hooks.get().summary()),
            Some("reload") => {
                self.reload_extension_config();
                self.push_system(format!(
                    "已重新加载 Hooks。\n{}",
                    self.services().hooks.get().summary()
                ));
            }
            Some(other) => {
                self.flash(format!(
                    "未知的 /hooks 子命令：{other}（可用：list / reload）"
                ));
            }
        }
    }

    /// `/tasks`: background commands and interactive PTY sessions.
    pub(super) fn handle_tasks_command(
        &mut self,
        mut parts: std::str::SplitWhitespace<'_>,
        tx: &mpsc::Sender<AppMsg>,
    ) {
        match parts.next() {
            None => self.open_action_panel(super::settings::PanelKind::Tasks),
            Some("list") => {
                let manager = self.services().tasks.clone();
                let (tasks, shells) = duckweed_core::tasks::running_summary(&self.services().tasks);
                let mut text = format!("运行中：{tasks} 个后台任务、{shells} 个交互式会话\n");
                text.push_str(&manager.task_list());
                text.push('\n');
                text.push_str(&manager.shell_list());
                self.push_system(text);
            }
            Some("kill") | Some("stop") => {
                let Some(id) = parts.next().map(str::to_string) else {
                    self.flash("用法：/tasks kill <任务 ID>".to_string());
                    return;
                };
                let manager = self.services().tasks.clone();
                self.spawn_task_action(tx, TaskActionKind::Stop, async move {
                    manager.task_stop(&id).await
                });
            }
            Some("close") => {
                let Some(id) = parts.next().map(str::to_string) else {
                    self.flash("用法：/tasks close <会话 ID>".to_string());
                    return;
                };
                let manager = self.services().tasks.clone();
                self.spawn_task_action(tx, TaskActionKind::Close, async move {
                    manager.shell_close(&id).await
                });
            }
            Some("clear") => {
                let removed = self.services().tasks.clone().clear_finished();
                self.flash(format!("已清理 {removed} 个已结束的后台任务"));
            }
            Some(other) => self.flash(format!(
                "未知的 /tasks 子命令：{other}（可用：list / kill <id> / close <id> / clear）"
            )),
        }
    }

    /// `/plugin`: list, show, enable/disable, reload, install, remove.
    pub(super) fn handle_plugin_command(&mut self, text: &str, tx: &mpsc::Sender<AppMsg>) {
        let tokens = tokenize(text);
        let sub = tokens.get(1).map(String::as_str);
        match sub {
            None => self.open_action_panel(super::settings::PanelKind::Plugins),
            Some("list") => self.push_system(self.services().plugins.get().summary()),
            Some("show") => {
                let Some(name) = tokens.get(2) else {
                    self.flash("用法：/plugin show <名字>".to_string());
                    return;
                };
                match self.services().plugins.get().detail(name) {
                    Some(detail) => self.push_system(detail),
                    None => self.flash(format!("没有名为 {name} 的插件")),
                }
            }
            Some("enable") | Some("disable") => {
                let Some(name) = tokens.get(2).cloned() else {
                    self.flash("用法：/plugin enable|disable <名字>".to_string());
                    return;
                };
                let enabled = sub == Some("enable");
                let services = self.services().clone();
                let workspace = self.workspace_root.clone();
                let home = self.home.clone();
                self.spawn_extensions(tx, async move {
                    duckweed_core::app::extensions::set_plugin_enabled(
                        &services,
                        &workspace,
                        &home,
                        &name,
                        enabled,
                    )
                    .await
                });
            }
            Some("reload") => {
                let services = self.services().clone();
                let workspace = self.workspace_root.clone();
                let home = self.home.clone();
                self.spawn_extensions(tx, async move {
                    duckweed_core::app::extensions::reload_plugins(&services, &workspace, &home).await
                });
            }
            Some("install") => {
                let Some(source) = tokens.get(2).cloned() else {
                    self.flash("用法：/plugin install <本地目录|git 地址> [名字]".to_string());
                    return;
                };
                let name = tokens.get(3).cloned();
                let services = self.services().clone();
                let workspace = self.workspace_root.clone();
                let home = self.home.clone();
                self.spawn_extensions(tx, async move {
                    duckweed_core::app::extensions::install_plugin(
                        &services,
                        &workspace,
                        &home,
                        &source,
                        name.as_deref(),
                    )
                    .await
                });
            }
            Some("remove") => {
                let Some(name) = tokens.get(2).cloned() else {
                    self.flash("用法：/plugin remove <名字>".to_string());
                    return;
                };
                let services = self.services().clone();
                let workspace = self.workspace_root.clone();
                let home = self.home.clone();
                self.spawn_extensions(tx, async move {
                    duckweed_core::app::extensions::remove_plugin(&services, &workspace, &home, &name).await
                });
            }
            Some(other) => self.flash(format!(
                "未知的 /plugin 子命令：{other}（可用：list / show / enable / disable / reload / install / remove）"
            )),
        }
    }

    /// `/trust`: show, trust (two-step), or revoke the project decision.
    pub(super) fn handle_trust_command(&mut self, sub: Option<&str>, tx: &mpsc::Sender<AppMsg>) {
        let home = self.home.clone();
        match sub {
            Some("status") => self.push_system(self.services().trust.get().status()),
            Some("forget") => {
                self.trust_confirm = false;
                let services = self.services().clone();
                let workspace = self.workspace_root.clone();
                self.spawn_extensions(tx, async move {
                    duckweed_core::app::trust::revoke(&services, &workspace, &home).await
                });
            }
            Some(other) => {
                self.flash(format!(
                    "未知的 /trust 子命令：{other}（可用：status / forget）"
                ));
            }
            None => {
                if self.services().trust.get().trusted() {
                    self.push_system(self.services().trust.get().status());
                    return;
                }
                if !self.services().trust.get().needs_trust() {
                    self.push_system(self.services().trust.get().status());
                    return;
                }
                if !self.trust_confirm {
                    self.trust_confirm = true;
                    self.push_system(self.services().trust.get().status());
                    self.push_system(
                        "再次输入 /trust 确认信任；项目配置（MCP/Hooks/插件）改动后需要重新确认。"
                            .to_string(),
                    );
                    return;
                }
                self.trust_confirm = false;
                self.trust_project(tx);
            }
        }
    }

    /// `/memory`: list, search, add, remove, auto.
    pub(super) fn handle_memory_command(&mut self, sub: Option<&str>, rest: String) {
        let rest = rest.trim().to_string();
        match sub {
            None => self.open_action_panel(super::settings::PanelKind::Memory),
            Some("list") => self.push_system(self.services().memory.get().summary()),
            Some("search") => {
                if rest.is_empty() {
                    self.flash("用法：/memory search <关键词>".to_string());
                    return;
                }
                let args = serde_json::json!({ "query": rest });
                self.push_system(duckweed_core::memory::tool_search(
                    &args,
                    &self.services().memory,
                ));
            }
            Some("add") => {
                if rest.is_empty() {
                    self.flash("用法：/memory add <内容>（第一行作为标题）".to_string());
                    return;
                }
                let message = duckweed_core::app::memory::save_note(self.services(), &rest);
                self.push_system(message);
            }
            Some("remove") | Some("forget") => {
                let Ok(index) = rest.parse::<u64>() else {
                    self.flash("用法：/memory remove <编号>（编号见 /memory）".to_string());
                    return;
                };
                let message = duckweed_core::app::memory::remove_note(self.services(), index);
                self.push_system(message);
            }
            Some("auto") => self.handle_auto_memory(rest.as_str()),
            Some(other) => self.flash(format!(
                "未知的 /memory 子命令：{other}（可用：list / search / add / remove / auto）"
            )),
        }
    }

    /// `/memory auto [on|off|status]`: switch the background capture.
    ///
    /// The setting lasts for this session; `DUCKWEED_AUTO_MEMORY=off` turns the
    /// feature off for every session started with that environment.
    fn handle_auto_memory(&mut self, value: &str) {
        match value {
            "" | "status" => {
                let state = if self.session.auto_memory() {
                    "开启"
                } else {
                    "关闭"
                };
                self.push_system(format!(
                    "自动记忆：{state}（每轮结束后台提取值得长期保留的信息；\
                     /memory auto on|off 切换，DUCKWEED_AUTO_MEMORY=off 启动时关闭）"
                ));
            }
            "on" | "enable" => {
                self.session.set_auto_memory(true);
                self.flash("已开启自动记忆".to_string());
            }
            "off" | "disable" => {
                self.session.set_auto_memory(false);
                self.flash("已关闭自动记忆".to_string());
            }
            other => self.flash(format!("未知参数：{other}（用法：/memory auto on|off）")),
        }
    }

    /// Force-load a skill: its instructions join the conversation as a user turn.
    pub(super) fn invoke_skill(&mut self, name: &str, args: &str, tx: &mpsc::Sender<AppMsg>) {
        // Read the invocability flag first so the lock is not held while the UI
        // is mutated.
        let user_invocable = self
            .services()
            .skills
            .lock()
            .ok()
            .and_then(|registry| registry.get(name).map(|skill| skill.user_invocable))
            .unwrap_or(true);
        if !user_invocable {
            self.push_system(format!(
                "技能 {name} 设置为 user-invocable: false，只能由模型加载"
            ));
            return;
        }
        let body = match duckweed_core::app::skills::activate(self.services(), name, args) {
            Ok(body) => body,
            Err(message) => {
                self.push_system(message);
                return;
            }
        };
        let mut message = format!("请按技能 `{name}` 的说明完成任务。\n\n{body}");
        if !args.trim().is_empty() {
            message.push_str(&format!("\n\n补充要求：{args}"));
        }
        self.push_system(format!("已加载技能：{name}"));
        if self.session.is_streaming() {
            // Busy: queue it like any other typed message.
            self.queued.push(message.clone());
            let _ = self.session.steer(vec![message]);
            self.flash("技能已排队，当前轮结束后生效".to_string());
        } else {
            self.input.set_text(&message);
            self.submit(tx);
        }
    }

    pub(super) fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission_gate.set_mode(mode);
        self.refresh_client();
        self.refresh_info();
        if mode != PermissionMode::Plan {
            self.plan_offer = None;
        }
        self.flash(format!(
            "权限模式：{}（{}）",
            mode.label(),
            mode.description()
        ));
    }

    pub(super) fn cycle_permission_mode(&mut self) {
        let mode = self.mode().cycle();
        self.set_permission_mode(mode);
    }

    pub(super) fn handle_command(&mut self, text: &str, tx: &mpsc::Sender<AppMsg>) {
        use duckweed_core::app::commands::{self, Command};
        match commands::parse(text) {
            Command::Quit => self.quit = true,
            Command::Help => {
                let limit = self.services().limits.max_subagents;
                self.push_system(commands::help_text(limit));
            }
            Command::Clear => {
                self.save_session();
                self.selection = None;
                self.messages = Vec::new();
                self.session.clear();
                self.last_input_tokens = None;
                self.task_finished_at = None;
                self.compacted_this_task = false;
                self.permission_gate.clear_always();
                self.trust_confirm = false;
                self.pending_approval = None;
                self.plan_offer = None;
                self.input.clear();
                self.auto_scroll = true;
                self.scroll = 0;
            }
            Command::Resume => {
                let cwd = std::env::current_dir().unwrap_or_default();
                let sessions = session::list(&cwd);
                if sessions.is_empty() {
                    self.push_system("当前目录没有历史对话。".to_string());
                } else {
                    self.resume_sessions = sessions;
                    self.resume_index = Some(0);
                }
            }
            Command::Model => self.open_model_picker(tx),
            Command::Provider => self.open_provider_setup(),
            Command::Think => self.think_index = Some(thinking_index(self.thinking)),
            Command::Cost => self.cost_open = true,
            Command::Compact => self.start_compact(CompactReason::Manual),
            Command::Copy => self.copy_last_answer(),
            Command::Mode { name } => match name {
                Some(name) => match commands::parse_mode(&name) {
                    Ok(mode) => self.set_permission_mode(mode),
                    Err(message) => self.flash(message),
                },
                None => {
                    let summary = commands::mode_summary(self.mode());
                    self.flash(summary)
                }
            },
            Command::Skill { sub, rest } => self.handle_skill_command(
                sub.as_deref(),
                rest.iter().map(String::as_str).collect(),
                tx,
            ),
            Command::Hooks { sub } => self.handle_hooks_command(sub.as_deref()),
            Command::Tasks { parts } => {
                let joined = parts.join(" ");
                let tokens = joined.split_whitespace();
                self.handle_tasks_command(tokens, tx)
            }
            Command::Plugin { text } => self.handle_plugin_command(&text, tx),
            Command::Trust { sub } => self.handle_trust_command(sub.as_deref(), tx),
            Command::Memory { sub, rest } => {
                self.handle_memory_command(sub.as_deref(), rest.join(" "))
            }
            Command::Mcp { text } => self.handle_mcp_command(&text, tx),
            Command::Search { sub, rest } => self.handle_search_command(sub.as_deref(), &rest, tx),
            Command::Fallback { name, args } => self.handle_runtime_command(&name, &args, tx),
        }
    }

    /// `/name` that is not built in: plugin commands first, then skills.
    pub(super) fn handle_runtime_command(
        &mut self,
        name: &str,
        args: &[String],
        tx: &mpsc::Sender<AppMsg>,
    ) {
        if let Some(plugin_command) = self.services().plugins.get().find_command(name) {
            let arguments = args.join(" ");
            let message = plugin_command.expand(&arguments);
            self.input.set_text(&message);
            self.submit(tx);
            return;
        }
        // Claude Code style: `/skill:name` is the explicit spelling.
        let skill_name = match name.strip_prefix("skill:") {
            Some(explicit) => Some(explicit.to_string()),
            None => {
                let exists = self
                    .services()
                    .skills
                    .lock()
                    .ok()
                    .and_then(|registry| registry.get(name).map(|_| ()))
                    .is_some();
                exists.then(|| name.to_string())
            }
        };
        match skill_name {
            Some(skill) => self.invoke_skill(&skill, &args.join(" "), tx),
            None => self.push_system(format!("未知命令：/{name}，输入 /help 查看可用命令。")),
        }
    }

    pub(super) fn apply_thinking(&mut self, level: ThinkingLevel) {
        self.thinking = level;
        self.refresh_info();
        let config = self.session.client().map(|client| client.config().clone());
        if let Some(mut config) = config {
            config.thinking = level;
            if let Ok(client) = LlmClient::new(config.clone()) {
                self.session.set_client(client);
            }
            #[cfg(not(test))]
            let _ = duckweed_core::config_file::save(
                &StoredConfig::new(
                    config.api_format,
                    config.base_url,
                    config.api_key,
                    config.model,
                    level,
                )
                .with_model_windows(self.model_windows.clone())
                .with_search(self.services().search.get().to_stored()),
            );
        }
        self.flash(format!("思考强度：{}", thinking_label(level)));
    }
    /// `/search`: show or change the web search backend stored in
    /// `~/.duckweed/config.json`.
    ///
    /// The file is written only when a real session has a model config to merge
    /// with; the in-memory settings are updated either way.
    pub(super) fn handle_search_command(
        &mut self,
        sub: Option<&str>,
        rest: &[String],
        tx: &mpsc::Sender<AppMsg>,
    ) {
        use duckweed_core::tools::websearch;
        match sub {
            None | Some("status") => {
                self.open_action_panel(super::settings::PanelKind::Search);
            }
            Some("provider") => {
                let Some(name) = rest.first() else {
                    self.flash(
                        "用法：/search provider <auto|deepseek|brave|duckduckgo|fofa>".to_string(),
                    );
                    return;
                };
                let Some(canonical) = websearch::canonical_provider(name) else {
                    self.flash(format!(
                        "未知搜索服务：{name}（可选 auto/deepseek/brave/duckduckgo/fofa）"
                    ));
                    return;
                };
                self.update_search(|settings| {
                    settings.provider = Some(canonical.to_string());
                });
            }
            Some("key") => {
                let Some(target) = rest.first() else {
                    self.flash(
                        "用法：/search key <deepseek|brave|fofa> <API Key>  或  /search key remove <服务>"
                            .to_string(),
                    );
                    return;
                };
                if target == "remove" {
                    let Some(name) = rest.get(1) else {
                        self.flash("用法：/search key remove <deepseek|brave|fofa>".to_string());
                        return;
                    };
                    let service = name.to_ascii_lowercase();
                    self.update_search(|settings| match service.as_str() {
                        "deepseek" => settings.deepseek_api_key = None,
                        "brave" => settings.brave_api_key = None,
                        "fofa" => settings.fofa_api_key = None,
                        _ => {}
                    });
                    self.push_system(format!("已从配置中删除 {service} 的搜索 Key"));
                    return;
                }
                let service = target.to_ascii_lowercase();
                let Some(key) = rest
                    .get(1)
                    .map(|key| key.trim())
                    .filter(|key| !key.is_empty())
                else {
                    self.flash(
                        "用法：/search key <deepseek|brave|fofa> <API Key>（Key 会写入 config.json）"
                            .to_string(),
                    );
                    return;
                };
                let key = key.to_string();
                match service.as_str() {
                    "deepseek" => {
                        self.update_search(|settings| {
                            settings.deepseek_api_key = Some(key);
                        });
                    }
                    "brave" => {
                        self.update_search(|settings| {
                            settings.brave_api_key = Some(key);
                        });
                    }
                    "fofa" => {
                        self.update_search(|settings| {
                            settings.fofa_api_key = Some(key);
                        });
                    }
                    other => {
                        self.flash(format!(
                            "未知搜索服务：{other}（可用 deepseek / brave / fofa）"
                        ));
                    }
                }
            }
            Some("base-url") => {
                let Some(value) = rest.first() else {
                    self.flash("用法：/search base-url <URL|reset>".to_string());
                    return;
                };
                if value == "reset" {
                    self.update_search(|settings| settings.base_url = None);
                    self.push_system("已恢复默认搜索 API 地址".to_string());
                    return;
                }
                if !(value.starts_with("http://") || value.starts_with("https://")) {
                    self.flash("API 地址需要以 http:// 或 https:// 开头".to_string());
                    return;
                }
                let value = value.trim_end_matches('/').to_string();
                self.update_search(|settings| settings.base_url = Some(value));
            }
            Some("test") => {
                let query = rest.join(" ");
                let settings = self.services().search.get();
                let query = if query.trim().is_empty() {
                    websearch::sample_query(&settings).to_string()
                } else {
                    query
                };
                let tx = tx.clone();
                self.flash("正在试搜…".to_string());
                tokio::spawn(async move {
                    let args = serde_json::json!({ "query": query, "max_results": 5 });
                    let output = websearch::run(&args, &settings).await;
                    let _ = tx.send(AppMsg::SearchTest(output)).await;
                });
            }
            Some(other) => {
                self.flash(format!(
                    "未知的 /search 子命令：{other}（可用：status / provider / key / base-url / test）"
                ));
            }
        }
    }

    /// Persist a new search configuration and publish it to the running tools.
    /// Apply a search-settings change in memory and write it to `config.json`.
    ///
    /// Shared by the `/search` subcommands and the panel; the caller decides
    /// what to show afterwards (the panel redraws itself, the command line
    /// prints one compact confirmation).
    pub(super) fn apply_search_settings(
        &mut self,
        change: impl FnOnce(&mut duckweed_core::tools::websearch::SearchSettings),
    ) -> Result<(), String> {
        // The session's model config is what the persisted file merges with;
        // only the front-end holds it, so it is passed into the use case.
        let base = self.session.client().map(|client| {
            let config = client.config();
            duckweed_core::config_file::StoredConfig::new(
                config.api_format,
                config.base_url.clone(),
                config.api_key.clone(),
                config.model.clone(),
                self.thinking,
            )
            .with_model_windows(self.model_windows.clone())
        });
        duckweed_core::app::extensions::update_search_settings(
            self.services(),
            base,
            change,
            |stored| {
                // Tests must not write the developer's own home directory.
                if cfg!(test) {
                    return Ok(());
                }
                duckweed_core::config_file::save(stored)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
        )
    }

    fn update_search(
        &mut self,
        change: impl FnOnce(&mut duckweed_core::tools::websearch::SearchSettings),
    ) {
        match self.apply_search_settings(change) {
            Ok(()) => {
                let settings = self.services().search.get();
                let view = duckweed_core::tools::websearch::view(&settings);
                self.flash(format!(
                    "搜索：{} · DeepSeek {} · Brave {} · FOFA {}",
                    view.resolved, view.deepseek, view.brave, view.fofa
                ));
            }
            Err(error) => self.push_system(error),
        }
    }
}
