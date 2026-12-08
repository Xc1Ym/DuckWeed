//! `/skill` and `/mcp` panels and command handling, including `/mcp add`
//! argument parsing and MCP status/notification plumbing.

use super::*;

/// Split a command line on whitespace, keeping quoted runs together so a
/// header like `"Authorization: Bearer x"` survives as one token.
pub(super) fn tokenize(line: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                started = true;
            }
            None if ch.is_whitespace() => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(ch);
                started = true;
            }
        }
    }
    if started {
        tokens.push(current);
    }
    tokens
}

/// One row of the `/skill` panel: a skill, or an action that is always shown
/// so the panel never hides the way to add one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SkillPanelRow {
    Skill(String),
    Empty,
    Install,
    Rescan,
}

/// One row of the `/mcp` panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum McpPanelRow {
    Server(String),
    Empty,
    Add,
    Reconnect,
}

/// Parse `/mcp add …` into a scope, a name and the JSON entry to store.
pub(super) fn parse_mcp_add(tokens: &[String]) -> Result<(McpScope, String, Value), String> {
    let mut scope = McpScope::User;
    let mut env: Vec<(String, String)> = Vec::new();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut command: Option<Vec<String>> = None;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        match token {
            "--" => {
                command = Some(tokens[index + 1..].to_vec());
                break;
            }
            "--project" | "-p" | "--global" | "-g" => {
                scope =
                    McpScope::parse(token).ok_or_else(|| format!("未知的作用域参数：{token}"))?;
            }
            "--env" | "-e" => {
                let pair = tokens
                    .get(index + 1)
                    .ok_or_else(|| "--env 后面需要 KEY=VALUE".to_string())?;
                let (key, value) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("--env 需要 KEY=VALUE，收到 {pair}"))?;
                env.push((key.trim().to_string(), value.to_string()));
                index += 1;
            }
            "--header" | "-H" => {
                let pair = tokens
                    .get(index + 1)
                    .ok_or_else(|| "--header 后面需要 \"K: V\"".to_string())?;
                let (key, value) = pair
                    .split_once(':')
                    .ok_or_else(|| format!("--header 需要 \"K: V\"，收到 {pair}"))?;
                headers.push((key.trim().to_string(), value.trim().to_string()));
                index += 1;
            }
            other => positional.push(other.to_string()),
        }
        index += 1;
    }

    let name = positional
        .first()
        .cloned()
        .ok_or_else(|| "缺少服务器名".to_string())?;
    let mut entry = serde_json::Map::new();
    match command {
        Some(parts) => {
            let (program, args) = parts
                .split_first()
                .ok_or_else(|| "-- 后面需要命令".to_string())?;
            entry.insert("type".into(), Value::String("stdio".into()));
            entry.insert("command".into(), Value::String(program.clone()));
            entry.insert(
                "args".into(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
            if !env.is_empty() {
                entry.insert("env".into(), pairs_to_object(&env));
            }
        }
        None => {
            let url = positional
                .get(1)
                .cloned()
                .ok_or_else(|| "缺少 url，或用 -- <命令> 指定 stdio 服务器".to_string())?;
            entry.insert("type".into(), Value::String("http".into()));
            entry.insert("url".into(), Value::String(url));
            if !headers.is_empty() {
                entry.insert("headers".into(), pairs_to_object(&headers));
            }
        }
    }
    Ok((scope, name, Value::Object(entry)))
}

/// Parse `/mcp add-json …` into a scope, a name and the JSON entry to store.
pub(super) fn parse_mcp_add_json(tokens: &[String]) -> Result<(McpScope, String, Value), String> {
    let mut scope = McpScope::User;
    let mut positional: Vec<&String> = Vec::new();
    for token in tokens {
        match token.as_str() {
            "--project" | "-p" | "--global" | "-g" => {
                scope =
                    McpScope::parse(token).ok_or_else(|| format!("未知的作用域参数：{token}"))?;
            }
            _ => positional.push(token),
        }
    }
    let (Some(name), Some(raw)) = (positional.first(), positional.get(1)) else {
        return Err("用法：/mcp add-json [--project] <名字> '<JSON>'".to_string());
    };
    Ok((scope, (*name).clone(), mcp_entry(raw)?))
}

/// Parse the `/mcp` panel's add prompt: `<名字> <URL>` or `<名字> <JSON>`.
///
/// A JSON entry arrives by paste as often as by typing, and a pasted object is
/// usually pretty-printed. [`tokenize`] splits on whitespace, so the document is
/// taken from its first `{` to the last `}` instead; only the words before it
/// are tokenized. A snippet copied out of an `mcpServers` block reads
/// `"名字": {`, so the name loses that trailing colon, and a trailing comma
/// after the object is dropped the way extra tokens used to be.
pub(super) fn parse_mcp_add_spec(spec: &str) -> Result<(McpScope, String, Value), String> {
    let Some(start) = spec.find('{') else {
        return parse_mcp_add(&tokenize(spec));
    };
    let mut scope = McpScope::User;
    let mut name: Option<String> = None;
    for token in tokenize(&spec[..start]) {
        match token.as_str() {
            "--project" | "-p" | "--global" | "-g" => {
                scope =
                    McpScope::parse(&token).ok_or_else(|| format!("未知的作用域参数：{token}"))?;
            }
            other if name.is_none() => name = Some(other.trim_end_matches(':').to_string()),
            _ => {}
        }
    }
    let name = name.ok_or_else(|| "缺少服务器名：<名字> <JSON>".to_string())?;
    let document = &spec[start..];
    let end = document.rfind('}').map(|index| index + 1).unwrap_or(0);
    if end == 0 {
        return Err("JSON 不完整：缺少结尾的 }".to_string());
    }
    Ok((scope, name, mcp_entry(&document[..end])?))
}

/// Parse and check one `mcpServers` entry.
fn mcp_entry(raw: &str) -> Result<Value, String> {
    let entry: Value =
        serde_json::from_str(raw).map_err(|error| format!("JSON 解析失败：{error}"))?;
    if !entry.is_object() {
        return Err("JSON 必须是一个对象（mcpServers 里的那一条）".to_string());
    }
    Ok(entry)
}

pub(super) fn pairs_to_object(pairs: &[(String, String)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect(),
    )
}

/// Marks used in the list and the panel.
pub(super) fn mcp_mark(status: McpStatus) -> &'static str {
    match status {
        McpStatus::Connected => "[x]",
        McpStatus::Disabled => "[ ]",
        _ => "[!]",
    }
}

pub(super) fn mcp_empty_lines() -> Vec<String> {
    vec![
        "没有配置 MCP 服务器。".to_string(),
        "添加：/mcp add <名字> <url>，或 /mcp add <名字> -- <命令> [参数...]".to_string(),
        "配置文件：~/.duckweed/mcp.json（全局）与 .duckweed/mcp.json（项目）".to_string(),
    ]
}

impl App {
    pub(super) fn handle_skill_command(
        &mut self,
        sub: Option<&str>,
        rest: Vec<&str>,
        tx: &mpsc::Sender<AppMsg>,
    ) {
        match sub {
            None | Some("list") => {
                if sub.is_none() {
                    // The panel always opens: an empty list still shows the
                    // install action, so the way to add a skill is discoverable.
                    self.skill_panel = Some(0);
                    return;
                }
                let lines = self
                    .services()
                    .skills
                    .lock()
                    .map(|registry| registry.list_lines())
                    .unwrap_or_default();
                for line in lines {
                    self.push_system(line);
                }
            }
            Some("reload") => {
                let count = duckweed_core::app::skills::rescan(
                    self.services(),
                    &self.workspace_root,
                    &self.home,
                );
                self.refresh_client();
                self.flash(format!("已重新扫描技能：{count} 个"));
            }
            Some("install") => {
                // `--global` writes to ~/.duckweed/skills; the default is the
                // current workspace so the skill travels with the project.
                let mut scope = duckweed_core::skills::SkillScope::Project;
                let mut positional: Vec<&str> = Vec::new();
                for arg in &rest {
                    match *arg {
                        "-g" | "--global" | "--user" => {
                            scope = duckweed_core::skills::SkillScope::Global;
                        }
                        "-p" | "--project" | "--local" => {
                            scope = duckweed_core::skills::SkillScope::Project;
                        }
                        other => positional.push(other),
                    }
                }
                let Some(source) = positional.first() else {
                    self.flash(
                        "用法：/skill install [--global] <SKILL.md 链接 | 本地目录> [名字]"
                            .to_string(),
                    );
                    return;
                };
                self.install_skill_from(source, positional.get(1).copied(), scope, tx);
            }
            Some("show") => {
                let Some(name) = rest.first() else {
                    self.flash("用法：/skill show <名字>".to_string());
                    return;
                };
                let details =
                    self.services().skills.lock().ok().and_then(|registry| {
                        registry.get(name).map(duckweed_core::skills::details)
                    });
                match details {
                    Some(text) => {
                        for line in text.lines() {
                            self.push_system(line.to_string());
                        }
                    }
                    None => self.flash(format!("没有名为 {name} 的技能")),
                }
            }
            Some("uninstall") | Some("remove") => {
                let Some(name) = rest.first() else {
                    self.flash("用法：/skill uninstall <名字>".to_string());
                    return;
                };
                match duckweed_core::app::extensions::uninstall_skill(self.services(), name) {
                    Ok(message) => {
                        self.refresh_client();
                        self.push_system(message);
                    }
                    Err(error) => self.push_system(format!("卸载失败：{error}")),
                }
            }
            Some("env") => {
                let (Some(name), Some(pair)) = (rest.first(), rest.get(1)) else {
                    self.flash("用法：/skill env <名字> KEY=VALUE".to_string());
                    return;
                };
                let Some((key, value)) = pair.split_once('=') else {
                    self.flash("环境配置格式：KEY=VALUE".to_string());
                    return;
                };
                let changed =
                    duckweed_core::app::skills::set_skill_env(self.services(), name, key, value);
                if changed {
                    self.refresh_client();
                    self.flash(format!("已保存 {name} 的环境配置：{key}"));
                } else {
                    self.flash(format!("保存失败：没有技能 {name}"));
                }
            }
            Some("enable") | Some("disable") => {
                let enable = sub == Some("enable");
                let Some(name) = rest.first() else {
                    self.flash("用法：/skill enable|disable <名字>".to_string());
                    return;
                };
                match duckweed_core::app::extensions::set_skill_enabled(
                    self.services(),
                    name,
                    enable,
                ) {
                    Ok(message) => {
                        self.refresh_client();
                        self.flash(message);
                    }
                    Err(error) => self.flash(error),
                }
            }
            Some(name) => self.invoke_skill(name, &rest.join(" "), tx),
        }
    }

    /// `u` in the panel: first press asks for confirmation, second deletes.
    pub(super) fn uninstall_skill_from_panel(&mut self, index: usize) {
        let names: Vec<String> = self
            .services()
            .skills
            .lock()
            .map(|registry| {
                registry
                    .list()
                    .iter()
                    .map(|skill| skill.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let Some(name) = names.get(index).cloned() else {
            return;
        };
        if self.skill_uninstall_confirm.as_deref() != Some(name.as_str()) {
            self.skill_uninstall_confirm = Some(name.clone());
            self.flash(format!("再按一次 u 卸载 {name}（会删除技能目录）"));
            return;
        }
        self.skill_uninstall_confirm = None;
        let result = duckweed_core::app::extensions::uninstall_skill(self.services(), &name);
        match result {
            Ok(message) => {
                self.refresh_client();
                self.push_system(message);
                let count = self
                    .services()
                    .skills
                    .lock()
                    .map(|registry| registry.list().len())
                    .unwrap_or(0);
                if count == 0 {
                    self.skill_panel = None;
                } else if index >= count {
                    self.skill_panel = Some(count - 1);
                }
            }
            Err(error) => self.push_system(format!("卸载失败：{error}")),
        }
    }

    /// Hub events: connection results, changed tool lists and command outcomes.
    pub(super) fn on_mcp_event(&mut self, event: McpEvent) {
        // Tools may have appeared or disappeared with any event.
        self.refresh_client();
        match event {
            McpEvent::Updated {
                connected,
                tools,
                failed,
            } => {
                // The first connection pass is also the moment the extension
                // set is settled, so it doubles as the startup summary: the
                // skills are known before it (they load with the services).
                // One notice, one line per part, so a long skill list never
                // breaks a name inside the MCP sentence.
                let mut lines: Vec<String> = Vec::new();
                if !self.services().mcp.is_empty() {
                    let mut mcp = format!("MCP：{connected} 个服务器已连接，共 {tools} 个工具");
                    if failed > 0 {
                        mcp.push_str(&format!("；{failed} 个连接失败，用 /mcp 查看原因"));
                    }
                    lines.push(mcp);
                }
                if let Some(skills) = self.loaded_skills_line() {
                    lines.push(skills);
                }
                if lines.is_empty() {
                    return;
                }
                // Transient: the counts stay available in `/mcp` and `/skill`,
                // so the transcript is not padded with a status block at boot.
                self.flash(lines.join(" · "));
            }
            McpEvent::ToolsChanged { server } => {
                self.flash(format!("MCP 服务器 {server} 的工具列表已更新"));
            }
            McpEvent::Message(message) => self.push_system(message),
            McpEvent::Failed(error) => self.push_system(format!("MCP：{error}")),
        }
    }

    /// One-line startup summary of the skills the model can load.
    ///
    /// Uses the same filter as `SkillRegistry::prompt_block`: a disabled skill,
    /// or one marked `disable-model-invocation`, is absent from the prompt and
    /// therefore not counted as loaded here.
    fn loaded_skills_line(&self) -> Option<String> {
        let services = self.services();
        let registry = services.skills.lock().ok()?;
        let names: Vec<&str> = registry
            .list()
            .iter()
            .filter(|skill| skill.enabled && skill.model_invocable)
            .map(|skill| skill.name.as_str())
            .collect();
        if names.is_empty() {
            return None;
        }
        Some(format!(
            "技能：{} 个已加载（{}）",
            names.len(),
            names.join("、")
        ))
    }

    /// Run one hub action in the background and report its outcome.
    pub(super) fn spawn_mcp<F>(&self, tx: &mpsc::Sender<AppMsg>, action: F)
    where
        F: std::future::Future<Output = Result<String, String>> + Send + 'static,
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let event = match action.await {
                Ok(message) => McpEvent::Message(message),
                Err(error) => McpEvent::Failed(error),
            };
            let _ = tx.send(AppMsg::Mcp(event)).await;
        });
    }

    /// `/mcp` and its subcommands. The whole line is parsed here because the
    /// stdio form needs everything after `--` verbatim.
    pub(super) fn handle_mcp_command(&mut self, text: &str, tx: &mpsc::Sender<AppMsg>) {
        let tokens = tokenize(text);
        let sub = tokens.get(1).map(String::as_str);
        match sub {
            None => {
                // The panel always opens: an empty hub still shows the add row,
                // so `/mcp` is where a server gets added.
                self.mcp_panel = Some(0);
            }
            Some("list") => {
                for line in self.mcp_list_lines() {
                    self.push_system(line);
                }
            }
            Some("show") => {
                let Some(name) = tokens.get(2) else {
                    self.flash("用法：/mcp show <名字>".to_string());
                    return;
                };
                match self.services().mcp.show(name) {
                    Some(details) => {
                        for line in details.lines() {
                            self.push_system(line.to_string());
                        }
                    }
                    None => self.flash(format!("没有名为 {name} 的 MCP 服务器")),
                }
            }
            Some("prompts") => self.push_system(self.services().mcp.prompts_text()),
            Some("prompt") => {
                let Some(server) = tokens.get(2).cloned() else {
                    self.flash("用法：/mcp prompt <服务器> <模板名> [键=值 ...]".to_string());
                    return;
                };
                let Some(name) = tokens.get(3).cloned() else {
                    self.flash("用法：/mcp prompt <服务器> <模板名> [键=值 ...]".to_string());
                    return;
                };
                let mut arguments = std::collections::BTreeMap::new();
                for token in tokens.iter().skip(4) {
                    match token.split_once('=') {
                        Some((key, value)) => {
                            arguments.insert(key.to_string(), value.to_string());
                        }
                        None => {
                            self.flash(format!("参数需要写成 键=值：{token}"));
                            return;
                        }
                    }
                }
                let hub = self.services().mcp.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let result = hub.render_prompt(&server, &name, arguments).await;
                    let _ = tx.send(AppMsg::PromptReady(result)).await;
                });
            }
            Some("reload") => {
                self.flash("正在重新读取 MCP 配置并重连…".to_string());
                let services = self.services().clone();
                self.spawn_mcp(tx, async move {
                    duckweed_core::app::extensions::sync_servers(&services).await;
                    Ok("已重新读取 MCP 配置并重连".to_string())
                });
            }
            Some("reconnect") => {
                let services = self.services().clone();
                match tokens.get(2).cloned() {
                    Some(name) => self.spawn_mcp(tx, async move {
                        let tools =
                            duckweed_core::app::extensions::reconnect_mcp_server(&services, &name)
                                .await?;
                        Ok(format!("已重连 MCP 服务器 {name}（{tools} 个工具）"))
                    }),
                    None => self.spawn_mcp(tx, async move {
                        duckweed_core::app::extensions::reconnect_all_mcp(&services).await;
                        Ok("已重连全部 MCP 服务器".to_string())
                    }),
                }
            }
            Some("add") => match parse_mcp_add(&tokens[2..]) {
                Ok((scope, name, entry)) => {
                    let services = self.services().clone();
                    self.spawn_mcp(tx, async move {
                        duckweed_core::app::extensions::add_mcp_server(
                            &services, scope, &name, entry,
                        )
                        .await
                    });
                }
                Err(error) => self.push_system(format!("用法错误：{error}")),
            },
            Some("add-json") => match parse_mcp_add_json(&tokens[2..]) {
                Ok((scope, name, entry)) => {
                    let services = self.services().clone();
                    self.spawn_mcp(tx, async move {
                        duckweed_core::app::extensions::add_mcp_server(
                            &services, scope, &name, entry,
                        )
                        .await
                    });
                }
                Err(error) => self.push_system(format!("用法错误：{error}")),
            },
            Some("remove") | Some("uninstall") => {
                let Some(name) = tokens.get(2).cloned() else {
                    self.flash("用法：/mcp remove <名字>".to_string());
                    return;
                };
                let services = self.services().clone();
                self.spawn_mcp(tx, async move {
                    duckweed_core::app::extensions::remove_mcp_server(&services, &name).await
                });
            }
            Some("enable") | Some("disable") => {
                let Some(name) = tokens.get(2).cloned() else {
                    self.flash("用法：/mcp enable|disable <名字>".to_string());
                    return;
                };
                let enabled = sub == Some("enable");
                let services = self.services().clone();
                self.spawn_mcp(tx, async move {
                    duckweed_core::app::extensions::set_mcp_server_enabled(
                        &services, &name, enabled,
                    )
                    .await
                });
            }
            Some(other) => {
                self.flash(format!(
                    "未知的 /mcp 子命令：{other}（输入 /help 查看用法）"
                ));
            }
        }
    }

    pub(super) fn mcp_list_lines(&self) -> Vec<String> {
        let views = self.services().mcp.views();
        if views.is_empty() {
            return mcp_empty_lines();
        }
        views
            .iter()
            .map(|view| {
                let mut line = format!(
                    "{} {}（{}，{}，{} 个工具）",
                    mcp_mark(view.status),
                    view.name,
                    view.scope.label(),
                    view.status.label(),
                    view.tools.len()
                );
                if !view.resources.is_empty() {
                    line.push_str(&format!(" · {} 资源", view.resources.len()));
                }
                if !view.prompts.is_empty() {
                    line.push_str(&format!(" · {} 提示模板", view.prompts.len()));
                }
                if let Some(error) = &view.error {
                    line.push_str(&format!(" · {error}"));
                }
                line
            })
            .collect()
    }

    /// `u` in the panel: first press asks for confirmation, second removes.
    pub(super) fn remove_mcp_from_panel(&mut self, index: usize, tx: &mpsc::Sender<AppMsg>) {
        let names: Vec<String> = self
            .services()
            .mcp
            .views()
            .into_iter()
            .map(|view| view.name)
            .collect();
        let Some(name) = names.get(index).cloned() else {
            return;
        };
        if self.mcp_remove_confirm.as_deref() != Some(name.as_str()) {
            self.mcp_remove_confirm = Some(name.clone());
            self.flash(format!("再按一次 u 从配置中删除 {name}"));
            return;
        }
        self.mcp_remove_confirm = None;
        let services = self.services().clone();
        self.spawn_mcp(tx, async move {
            duckweed_core::app::extensions::remove_mcp_server(&services, &name).await
        });
        // The add row keeps the panel usable after the last server is gone.
        let count = self.mcp_panel_rows().len();
        self.mcp_panel = Some(index.min(count.saturating_sub(1)));
    }

    /// Rows the `/skill` panel shows, including the install/rescan actions.
    pub(super) fn skill_panel_rows(&self) -> Vec<SkillPanelRow> {
        let mut rows = Vec::new();
        if let Ok(registry) = self.services().skills.lock() {
            for skill in registry.list() {
                rows.push(SkillPanelRow::Skill(skill.name.clone()));
            }
        }
        if rows.is_empty() {
            rows.push(SkillPanelRow::Empty);
        }
        rows.push(SkillPanelRow::Install);
        rows.push(SkillPanelRow::Rescan);
        rows
    }

    /// Rows the `/mcp` panel shows, including the add/reconnect actions.
    pub(super) fn mcp_panel_rows(&self) -> Vec<McpPanelRow> {
        let mut rows: Vec<McpPanelRow> = self
            .services()
            .mcp
            .views()
            .iter()
            .map(|view| McpPanelRow::Server(view.name.clone()))
            .collect();
        if rows.is_empty() {
            rows.push(McpPanelRow::Empty);
        }
        rows.push(McpPanelRow::Add);
        rows.push(McpPanelRow::Reconnect);
        rows
    }

    /// Install a skill into the project scope (the panel's `i` action).
    pub(super) fn install_skill_from(
        &mut self,
        source: &str,
        name: Option<&str>,
        scope: duckweed_core::skills::SkillScope,
        tx: &mpsc::Sender<AppMsg>,
    ) {
        let source = source.trim().to_string();
        if source.is_empty() {
            self.flash("请输入 SKILL.md 链接或本地目录".to_string());
            return;
        }
        let name = name.map(str::to_string);
        let services = self.services().clone();
        let tx = tx.clone();
        if source.starts_with("http://") || source.starts_with("https://") {
            self.flash("正在下载技能…".to_string());
        }
        tokio::spawn(async move {
            let result =
                duckweed_core::app::skills::install(&services, &source, name.as_deref(), scope)
                    .await;
            let _ = tx.send(AppMsg::SkillInstalled(result)).await;
        });
    }

    /// Add an MCP server from one entered value: `<名字> <JSON 对象>` or
    /// `<名字> <URL>`; `--project` selects the project scope. The value is
    /// usually pasted, so a formatted JSON block is accepted as-is.
    pub(super) fn add_mcp_server_from(&mut self, spec: &str, tx: &mpsc::Sender<AppMsg>) {
        match parse_mcp_add_spec(spec) {
            Ok((scope, name, entry)) => {
                let services = self.services().clone();
                self.spawn_mcp(tx, async move {
                    duckweed_core::app::extensions::add_mcp_server(&services, scope, &name, entry)
                        .await
                });
            }
            Err(error) => self.push_system(format!("添加 MCP 服务器失败：{error}")),
        }
    }
}
