//! Generic plugin API: declarative bundles that extend the harness without
//! recompiling it.
//!
//! A plugin is a directory with a `plugin.json` manifest. It can contribute
//! skills, MCP servers, lifecycle hooks, slash commands and command-backed
//! tools. This is the dependency-free counterpart of Pi's TypeScript extensions
//! and Claude Code's plugin bundles: anything that can be expressed as a
//! process, an MCP server or a prompt template does not need an embedded
//! JavaScript runtime.
//!
//! Locations:
//! - `~/.duckweed/plugins/<name>/plugin.json` — all projects;
//! - `<workspace>/.duckweed/plugins/<name>/plugin.json` — that project only,
//!   and only after the project is trusted (a project must not silently load
//!   executable content).
//!
//! Manifest:
//! ```json
//! {
//!   "name": "recon-kit",
//!   "version": "1.0.0",
//!   "description": "侦察与信息收集",
//!   "skills": ["skills"],
//!   "mcpServers": { "recon": { "url": "https://mcp.example.com/mcp" } },
//!   "hooks": { "PreToolUse": [ { "matcher": "bash", "hooks": [ { "command": "./check.sh" } ] } ] },
//!   "commands": [ { "name": "recon", "description": "开始侦察", "prompt": "对 $ARGUMENTS 做被动侦察" } ],
//!   "tools": [ {
//!       "name": "nmap_scan",
//!       "description": "对目标做 nmap 服务扫描",
//!       "command": "nmap",
//!       "args": ["-sV", "-p", "$ports", "$target"],
//!       "timeout": 120,
//!       "schema": { "type": "object", "properties": {
//!           "target": {"type": "string"}, "ports": {"type": "string"}},
//!           "required": ["target"] }
//!   } ]
//! }
//! ```
//!
//! Disabled plugins are remembered in `~/.duckweed/plugins.json` (only the
//! names of disabled plugins are stored, like the skill registry).

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_llm::ToolDefinition;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use crate::tools::{clip_text, MAX_OUTPUT};

/// Manifest file name inside a plugin directory.
const MANIFEST: &str = "plugin.json";
/// Longest manifest read, so a hostile file cannot exhaust memory.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Default timeout of one command-backed plugin tool.
const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 60;
/// Ceiling for a configured plugin tool timeout.
const MAX_TOOL_TIMEOUT_SECS: u64 = 600;
/// Tool names already taken by the harness.
const RESERVED_TOOLS: &[&str] = &[
    "bash",
    "pwsh",
    "read",
    "write",
    "edit",
    "grep",
    "web_fetch",
    "web_search",
    "skill",
    "skill_install",
    "subagent",
    "task_output",
    "task_stop",
    "task_list",
    "shell_open",
    "shell_send",
    "shell_read",
    "shell_close",
    "shell_list",
    "memory_save",
    "memory_search",
];

/// Where a plugin was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginSource {
    User,
    Project,
}

impl PluginSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "全局",
            Self::Project => "项目",
        }
    }
}

/// A slash command contributed by a plugin.
#[derive(Clone, Debug)]
pub struct PluginCommand {
    pub plugin: String,
    pub name: String,
    pub description: String,
    pub prompt: String,
}

impl PluginCommand {
    /// Expand a command invocation into the message sent to the model.
    pub fn expand(&self, arguments: &str) -> String {
        let arguments = arguments.trim();
        if self.prompt.contains("$ARGUMENTS") {
            self.prompt.replace("$ARGUMENTS", arguments)
        } else if arguments.is_empty() {
            self.prompt.clone()
        } else {
            format!("{}\n\n用户输入：{}", self.prompt, arguments)
        }
    }
}

/// One command-backed tool.
#[derive(Clone, Debug)]
pub struct PluginTool {
    pub plugin: String,
    pub name: String,
    pub description: String,
    /// Directory of the plugin, used as the default working directory.
    pub dir: PathBuf,
    command: String,
    args: Vec<String>,
    stdin: Option<String>,
    schema: Value,
    timeout: Duration,
    cwd: Option<String>,
    /// Environment variables from the manifest.
    env: BTreeMap<String, String>,
}

impl PluginTool {
    /// Definition handed to the model.
    pub(crate) fn definition(&self) -> ToolDefinition {
        let description = if self.description.trim().is_empty() {
            format!("插件 {} 提供的工具 {}", self.plugin, self.name)
        } else {
            format!("[插件 {}] {}", self.plugin, self.description)
        };
        ToolDefinition::new(self.name.clone(), description, self.schema.clone())
    }

    /// Run the tool with already-validated JSON arguments.
    pub(crate) async fn run(&self, arguments: &Value) -> String {
        let mut argv: Vec<String> = Vec::with_capacity(self.args.len());
        for template in &self.args {
            match expand_template(template, arguments) {
                Ok(value) => argv.push(value),
                Err(error) => return format!("插件工具 {} 参数错误：{error}", self.name),
            }
        }
        let stdin = match self.stdin.as_deref() {
            Some(template) => match expand_template(template, arguments) {
                Ok(value) => Some(value),
                Err(error) => return format!("插件工具 {} 参数错误：{error}", self.name),
            },
            None => None,
        };
        let mut command = tokio::process::Command::new(&self.command);
        command
            .args(&argv)
            .envs(&self.env)
            .env("DUCKWEED_PLUGIN_DIR", &self.dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &self.cwd {
            command.current_dir(resolve_cwd(&self.dir, cwd));
        } else {
            command.current_dir(&self.dir);
        }
        if stdin.is_some() {
            command.stdin(std::process::Stdio::piped());
        } else {
            command.stdin(std::process::Stdio::null());
        }
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return format!("插件工具 {} 启动失败：{error}", self.name),
        };
        let pid = child.id();
        if let (Some(text), Some(mut sink)) = (stdin, child.stdin.take()) {
            let bytes = text.into_bytes();
            if tokio::time::timeout(Duration::from_secs(5), async {
                sink.write_all(&bytes).await?;
                sink.shutdown().await
            })
            .await
            .map(|result| result.is_err())
            .unwrap_or(true)
            {
                return format!("插件工具 {} 写入标准输入失败或超时", self.name);
            }
        }
        let waited = tokio::time::timeout(self.timeout, child.wait_with_output()).await;
        match waited {
            Err(_) => {
                crate::tasks::kill_pid(pid).await;
                format!(
                    "插件工具 {} 超时（{} 秒），进程已终止。",
                    self.name,
                    self.timeout.as_secs()
                )
            }
            Ok(Err(error)) => format!("插件工具 {} 等待失败：{error}", self.name),
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let code = output.status.code().unwrap_or(-1);
                let mut result = format!("exit_code={code}\n");
                if !stdout.trim().is_empty() {
                    result.push_str(&format!("stdout:\n{stdout}\n"));
                }
                if !stderr.trim().is_empty() {
                    result.push_str(&format!("stderr:\n{stderr}\n"));
                }
                if stdout.trim().is_empty() && stderr.trim().is_empty() {
                    result.push_str("(无输出)");
                }
                clip_text(&result, MAX_OUTPUT)
            }
        }
    }
}

/// One loaded plugin.
#[derive(Clone, Debug)]
pub struct Plugin {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub dir: PathBuf,
    pub source: PluginSource,
    pub enabled: bool,
    pub skills_dirs: Vec<PathBuf>,
    pub mcp_servers: BTreeMap<String, Value>,
    pub hooks: Option<Value>,
    pub commands: Vec<PluginCommand>,
    pub tools: Vec<PluginTool>,
}

/// All plugins plus load warnings.
#[derive(Clone, Default)]
pub struct PluginRegistry {
    plugins: Vec<Plugin>,
    warnings: Vec<String>,
    home: PathBuf,
    /// Names persisted as disabled.
    disabled: Vec<String>,
}

impl std::fmt::Debug for PluginRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginRegistry")
            .field("plugins", &self.plugins.len())
            .field("warnings", &self.warnings.len())
            .finish()
    }
}

/// Registry slot of the session; `/plugin` commands replace its value.
pub(crate) type PluginSlot = crate::app::services::Slot<PluginRegistry>;

impl PluginRegistry {
    /// Scan both plugin roots.
    pub fn load(workspace: &Path, home: &Path, project_trusted: bool) -> Self {
        let mut registry = Self {
            home: home.to_path_buf(),
            disabled: read_disabled(&disabled_path(home)),
            ..Self::default()
        };
        registry.scan_root(&home.join(".duckweed").join("plugins"), PluginSource::User);
        if project_trusted {
            registry.scan_root(
                &workspace.join(".duckweed").join("plugins"),
                PluginSource::Project,
            );
        } else if workspace.join(".duckweed").join("plugins").is_dir() {
            registry.warnings.push(
                "项目未受信任，已跳过 .duckweed/plugins（用 /trust 信任项目后重载）".to_string(),
            );
        }
        registry.finish_loading();
        registry
    }

    fn scan_root(&mut self, root: &Path, source: PluginSource) {
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let manifest = dir.join(MANIFEST);
            if !manifest.is_file() {
                continue;
            }
            match load_manifest(&dir, source) {
                Ok(plugin) => {
                    if self.plugins.iter().any(|other| other.name == plugin.name) {
                        self.warnings.push(format!(
                            "插件 {} 在多个位置出现，已保留先加载的那一个（{}）",
                            plugin.name,
                            dir.display()
                        ));
                        continue;
                    }
                    self.plugins.push(plugin);
                }
                Err(error) => self
                    .warnings
                    .push(format!("加载插件 {} 失败：{error}", dir.display())),
            }
        }
    }

    /// Apply enable state and drop tools whose names are reserved or duplicated.
    fn finish_loading(&mut self) {
        self.plugins
            .sort_by(|left, right| left.name.cmp(&right.name));
        for plugin in &mut self.plugins {
            plugin.enabled = !self.disabled.contains(&plugin.name);
        }
        let mut used: Vec<String> = RESERVED_TOOLS.iter().map(|name| name.to_string()).collect();
        for plugin in &mut self.plugins {
            plugin.tools.retain(|tool| {
                if used.contains(&tool.name) {
                    self.warnings.push(format!(
                        "插件 {} 的工具 {} 与内置/其它工具重名，已跳过",
                        plugin.name, tool.name
                    ));
                    return false;
                }
                used.push(tool.name.clone());
                true
            });
            plugin.commands.retain(|command| {
                if crate::skills::is_reserved_command(&command.name) {
                    self.warnings.push(format!(
                        "插件 {} 的命令 /{} 与内置命令重名，已跳过",
                        plugin.name, command.name
                    ));
                    return false;
                }
                true
            });
        }
    }

    pub fn list(&self) -> &[Plugin] {
        &self.plugins
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Plugin> {
        self.plugins.iter().find(|plugin| plugin.name == name)
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Skill directories contributed by enabled plugins, in load order.
    pub(crate) fn skill_roots(&self) -> Vec<PathBuf> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .flat_map(|plugin| plugin.skills_dirs.iter().cloned())
            .collect()
    }

    /// MCP servers contributed by enabled plugins.
    pub fn mcp_servers(&self) -> Vec<(String, Value)> {
        let mut servers = Vec::new();
        for plugin in self.plugins.iter().filter(|plugin| plugin.enabled) {
            for (name, entry) in &plugin.mcp_servers {
                servers.push((name.clone(), entry.clone()));
            }
        }
        servers
    }

    /// Hook documents contributed by enabled plugins.
    pub(crate) fn hook_groups(&self) -> Vec<(String, Value)> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .filter_map(|plugin| {
                plugin
                    .hooks
                    .clone()
                    .map(|hooks| (plugin.name.clone(), hooks))
            })
            .collect()
    }

    /// Every slash command of enabled plugins: `(plugin, command)`.
    pub(crate) fn commands(&self) -> Vec<PluginCommand> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .flat_map(|plugin| plugin.commands.iter().cloned())
            .collect()
    }

    /// Find a command by `/<name>` or `/<plugin>:<name>`.
    pub fn find_command(&self, name: &str) -> Option<PluginCommand> {
        let commands = self.commands();
        let (plugin, command) = match name.split_once(':') {
            Some((plugin, command)) => (Some(plugin), command),
            None => (None, name),
        };
        let matches: Vec<PluginCommand> = commands
            .into_iter()
            .filter(|candidate| candidate.name == command)
            .filter(|candidate| plugin.is_none_or(|plugin| candidate.plugin == plugin))
            .collect();
        match matches.len() {
            1 => matches.into_iter().next(),
            _ => None,
        }
    }

    pub(crate) fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .flat_map(|plugin| plugin.tools.iter())
            .map(PluginTool::definition)
            .collect()
    }

    /// Run one plugin tool, `None` when the name is not a plugin tool.
    pub(crate) async fn execute_tool(&self, name: &str, arguments: &Value) -> Option<String> {
        for plugin in self.plugins.iter().filter(|plugin| plugin.enabled) {
            if let Some(tool) = plugin.tools.iter().find(|tool| tool.name == name) {
                return Some(tool.run(arguments).await);
            }
        }
        None
    }

    /// `(plugin name, tool)` for the tool list of the prompt.
    pub(crate) fn prompt_block(&self) -> Option<String> {
        let enabled: Vec<&Plugin> = self
            .plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .collect();
        if enabled.is_empty() {
            return None;
        }
        let mut block = String::from(
            "\n\n## 插件\n\n以下插件为本次会话扩展了能力。插件提供的工具与内置工具同等对待，\
             调用同样经过权限审批。\n",
        );
        for plugin in enabled {
            block.push_str(&format!("- `{}`（{}）", plugin.name, plugin.source.label()));
            if let Some(description) = &plugin.description {
                block.push_str(&format!("：{description}"));
            }
            let mut parts = Vec::new();
            if !plugin.commands.is_empty() {
                let names: Vec<String> = plugin
                    .commands
                    .iter()
                    .map(|command| format!("/{}", command.name))
                    .collect();
                parts.push(format!("命令 {}", names.join("、")));
            }
            if !plugin.tools.is_empty() {
                let names: Vec<&str> = plugin.tools.iter().map(|tool| tool.name.as_str()).collect();
                parts.push(format!("工具 {}", names.join("、")));
            }
            if !plugin.mcp_servers.is_empty() {
                parts.push(format!("MCP 服务器 {} 个", plugin.mcp_servers.len()));
            }
            if !parts.is_empty() {
                block.push_str(&format!("（{}）", parts.join("；")));
            }
            block.push('\n');
        }
        Some(block)
    }

    /// Full description of one plugin for `/plugin show`.
    pub fn detail(&self, name: &str) -> Option<String> {
        let plugin = self.get(name)?;
        let mut out = format!(
            "插件：{}\n版本：{}\n来源：{}\n状态：{}\n目录：{}",
            plugin.name,
            plugin
                .version
                .clone()
                .unwrap_or_else(|| "（未标注）".into()),
            plugin.source.label(),
            if plugin.enabled { "启用" } else { "禁用" },
            plugin.dir.display()
        );
        if let Some(description) = &plugin.description {
            out.push_str(&format!("\n描述：{description}"));
        }
        if !plugin.skills_dirs.is_empty() {
            out.push_str("\n技能目录：");
            for dir in &plugin.skills_dirs {
                out.push_str(&format!("\n  {}", dir.display()));
            }
        }
        if !plugin.commands.is_empty() {
            out.push_str("\n命令：");
            for command in &plugin.commands {
                out.push_str(&format!(
                    "\n  /{} — {}",
                    command.name,
                    if command.description.is_empty() {
                        "（无描述）"
                    } else {
                        &command.description
                    }
                ));
            }
        }
        if !plugin.tools.is_empty() {
            out.push_str("\n工具：");
            for tool in &plugin.tools {
                out.push_str(&format!(
                    "\n  {} — {}",
                    tool.name,
                    if tool.description.is_empty() {
                        "（无描述）"
                    } else {
                        &tool.description
                    }
                ));
            }
        }
        if !plugin.mcp_servers.is_empty() {
            let names: Vec<&str> = plugin.mcp_servers.keys().map(String::as_str).collect();
            out.push_str(&format!("\nMCP 服务器：{}", names.join("、")));
        }
        if plugin.hooks.is_some() {
            out.push_str("\nHooks：已贡献（/hooks 查看合并后的处理器）");
        }
        Some(out)
    }

    pub fn summary(&self) -> String {
        let mut out = String::new();
        if self.plugins.is_empty() {
            out.push_str("没有安装插件。\n");
        } else {
            out.push_str(&format!("插件 {} 个：\n", self.plugins.len()));
            for plugin in self.list() {
                out.push_str(&format!(
                    "  {} · {} · {} · 技能 {} · 命令 {} · 工具 {} · MCP {} · Hooks {}\n",
                    plugin.name,
                    plugin.source.label(),
                    if plugin.enabled { "启用" } else { "禁用" },
                    plugin.skills_dirs.len(),
                    plugin.commands.len(),
                    plugin.tools.len(),
                    plugin.mcp_servers.len(),
                    if plugin.hooks.is_some() { "有" } else { "无" }
                ));
            }
        }
        out.push_str(
            "\n目录：~/.duckweed/plugins/<名字>/plugin.json（全局）、<工作区>/.duckweed/plugins/<名字>/plugin.json（项目，需信任）。\n\
             命令：/plugin list | show <名字> | enable <名字> | disable <名字> | reload | install <本地目录|git 地址> [名字] | remove <名字>。\n\
             插件命令按 /<命令> 或 /<插件>:<命令> 调用。",
        );
        for warning in self.warnings() {
            out.push_str(&format!("\n⚠️ {warning}"));
        }
        out
    }

    /// Persist the enable state of one plugin.
    pub(crate) fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<(), String> {
        let plugin = self
            .plugins
            .iter_mut()
            .find(|plugin| plugin.name == name)
            .ok_or_else(|| format!("没有名为 {name} 的插件"))?;
        plugin.enabled = enabled;
        if enabled {
            self.disabled.retain(|disabled| disabled != name);
        } else if !self.disabled.iter().any(|disabled| disabled == name) {
            self.disabled.push(name.to_string());
        }
        write_disabled(&disabled_path(&self.home), &self.disabled)
    }

    pub(crate) fn remove(&mut self, name: &str) -> Result<String, String> {
        let plugin = self
            .plugins
            .iter()
            .find(|plugin| plugin.name == name)
            .cloned()
            .ok_or_else(|| format!("没有名为 {name} 的插件"))?;
        if plugin.source != PluginSource::User {
            return Err(format!(
                "插件 {name} 位于项目目录，请直接删除 {}",
                plugin.dir.display()
            ));
        }
        let plugins_root = self.home.join(".duckweed").join("plugins");
        if !plugin.dir.starts_with(&plugins_root) {
            return Err("插件目录不在插件根目录内，拒绝删除".to_string());
        }
        std::fs::remove_dir_all(&plugin.dir)
            .map_err(|error| format!("删除插件目录失败：{error}"))?;
        self.plugins.retain(|other| other.name != name);
        self.disabled.retain(|disabled| disabled != name);
        write_disabled(&disabled_path(&self.home), &self.disabled)?;
        Ok(format!("已删除插件 {name}"))
    }
}

/// Execute a plugin tool through the process-wide registry.
pub(crate) async fn execute_tool(name: &str, arguments: &str, slot: &PluginSlot) -> Option<String> {
    let registry = slot.get();
    let arguments =
        serde_json::from_str(arguments).unwrap_or_else(|_| Value::Object(Default::default()));
    registry.execute_tool(name, &arguments).await
}

/// Install a plugin from a local directory or a git URL into the user scope.
pub(crate) async fn install_from_source(
    source: &str,
    requested_name: Option<&str>,
    home: &Path,
) -> Result<String, String> {
    let source = source.trim();
    if source.is_empty() {
        return Err("安装源不能为空".to_string());
    }
    let root = home.join(".duckweed").join("plugins");
    std::fs::create_dir_all(&root).map_err(|error| format!("创建插件目录失败：{error}"))?;
    let local = Path::new(source);
    let (copy_from, staging) = if local.is_dir() {
        (local.to_path_buf(), None)
    } else if source.starts_with("https://") || source.starts_with("git@") {
        let staging = std::env::temp_dir().join(format!(
            "duckweed-plugin-{}-{}",
            std::process::id(),
            crate::session::now_secs()
        ));
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        let status = tokio::process::Command::new("git")
            .arg("clone")
            .arg("--depth")
            .arg("1")
            .arg(source)
            .arg(&staging)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .status()
            .await
            .map_err(|error| format!("执行 git clone 失败：{error}"))?;
        if !status.success() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("git clone 失败（{status}）：{source}"));
        }
        match locate_manifest_dir(&staging) {
            Ok(dir) => (dir, Some(staging)),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(error);
            }
        }
    } else if source.starts_with("http://") {
        return Err("插件只允许 https 或 git@ 地址".to_string());
    } else {
        return Err(format!("安装源必须是本地目录或 git 地址：{source}"));
    };

    let manifest = match load_manifest(&copy_from, PluginSource::User) {
        Ok(manifest) => manifest,
        Err(error) => {
            if let Some(staging) = &staging {
                let _ = std::fs::remove_dir_all(staging);
            }
            return Err(error);
        }
    };
    let name = requested_name
        .map(sanitize_plugin_name)
        .filter(|name| !name.is_empty())
        .unwrap_or(manifest.name);
    let target = root.join(&name);
    if target.exists() {
        let _ = std::fs::remove_dir_all(&target);
    }
    let copied = copy_plugin_dir(&copy_from, &target);
    if let Some(staging) = &staging {
        let _ = std::fs::remove_dir_all(staging);
    }
    copied.map_err(|error| format!("复制插件失败：{error}"))?;
    Ok(format!(
        "已安装插件 {name} 到 {}（已启用）。用 /plugin show {name} 查看贡献的命令、工具与服务器。",
        target.display()
    ))
}

/// Find the directory that holds `plugin.json` inside a clone.
fn locate_manifest_dir(root: &Path) -> Result<PathBuf, String> {
    if root.join(MANIFEST).is_file() {
        return Ok(root.to_path_buf());
    }
    let candidates: Vec<PathBuf> = std::fs::read_dir(root)
        .map_err(|error| format!("读取仓库目录失败：{error}"))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join(MANIFEST).is_file())
        .collect();
    match candidates.len() {
        1 => Ok(candidates
            .into_iter()
            .next()
            .unwrap_or_else(|| root.to_path_buf())),
        _ => Err("仓库里没有 plugin.json（或存在多个，无法判断）".to_string()),
    }
}

/// Rebuild the process-wide registry from disk.
pub(crate) fn reload(slot: &PluginSlot, workspace: &Path, home: &Path, project_trusted: bool) {
    slot.set(PluginRegistry::load(workspace, home, project_trusted));
}

/// Toggle one plugin in the session registry.
pub(crate) fn set_enabled_in(
    slot: &PluginSlot,
    name: &str,
    enabled: bool,
) -> Result<Arc<PluginRegistry>, String> {
    slot.update(|registry| {
        registry.set_enabled(name, enabled)?;
        Ok(())
    })
    .map(|()| slot.get())
}

/// Remove one user-scope plugin from the session registry.
pub(crate) fn remove_from(slot: &PluginSlot, name: &str) -> Result<Arc<PluginRegistry>, String> {
    slot.update(|registry| {
        registry.remove(name)?;
        Ok(())
    })
    .map(|()| slot.get())
}

fn resolve_cwd(plugin_dir: &Path, cwd: &str) -> PathBuf {
    let path = Path::new(cwd);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        plugin_dir.join(path)
    }
}

/// Expand `$name` / `${name}` placeholders from a JSON argument object.
fn expand_template(template: &str, arguments: &Value) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(index) = rest.find('$') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        // `$$` is a literal dollar sign; `$1` and other non-identifier suffixes
        // are left alone so shell snippets in `args` keep working.
        if tail.starts_with("$$") {
            out.push('$');
            rest = &rest[index + 2..];
            continue;
        }
        if !tail[1..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_' || ch == '{')
        {
            out.push('$');
            rest = &rest[index + 1..];
            continue;
        }
        let (name, consumed) = if let Some(tail) = tail.strip_prefix("${") {
            match tail.find('}') {
                Some(end) => (&tail[..end], end + 3),
                None => {
                    out.push('$');
                    rest = &rest[index + 1..];
                    continue;
                }
            }
        } else {
            let end = tail[1..]
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .map(|offset| offset + 1)
                .unwrap_or(tail.len());
            (&tail[1..end], end)
        };
        if name.is_empty() {
            out.push('$');
            rest = &rest[index + 1..];
            continue;
        }
        let value = arguments
            .get(name)
            .ok_or_else(|| format!("缺少参数 {name}（工具调用里没有这个字段）"))?;
        match value {
            Value::String(text) => out.push_str(text),
            Value::Null => return Err(format!("参数 {name} 不能为 null")),
            other => out.push_str(&other.to_string()),
        }
        rest = &rest[index + consumed..];
    }
    out.push_str(rest);
    Ok(out)
}

fn load_manifest(dir: &Path, source: PluginSource) -> Result<Plugin, String> {
    let path = dir.join(MANIFEST);
    let metadata = std::fs::metadata(&path)
        .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err(format!("{} 超过 1MB 上限", path.display()));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{} 不是合法 JSON：{error}", path.display()))?;
    let dir_name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let raw_name = value
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&dir_name);
    let name = sanitize_plugin_name(raw_name);
    if name.is_empty() {
        return Err("插件名不能为空".to_string());
    }
    let version = value
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string);
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);

    let skills_dirs = parse_skill_dirs(dir, &value)?;
    let mcp_servers = parse_mcp_servers(&value, &name)?;
    let hooks = parse_hooks(&value);
    let commands = parse_commands(&value, &name);
    let tools = parse_tools(dir, &value, &name)?;

    Ok(Plugin {
        name,
        version,
        description,
        dir: dir.to_path_buf(),
        source,
        enabled: true,
        skills_dirs,
        mcp_servers,
        hooks,
        commands,
        tools,
    })
}

fn parse_skill_dirs(dir: &Path, value: &Value) -> Result<Vec<PathBuf>, String> {
    let Some(items) = value.get("skills").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut dirs = Vec::new();
    for item in items {
        let Some(raw) = item.as_str() else {
            return Err("skills 必须是字符串数组".to_string());
        };
        let relative = Path::new(raw.trim());
        if relative.is_absolute() || !is_safe_relative(relative) {
            return Err(format!("技能目录必须是插件内的相对路径：{raw}"));
        }
        let path = dir.join(relative);
        if path.is_dir() {
            dirs.push(path);
        } else {
            return Err(format!("技能目录不存在：{}", path.display()));
        }
    }
    Ok(dirs)
}

fn parse_mcp_servers(value: &Value, plugin: &str) -> Result<BTreeMap<String, Value>, String> {
    let Some(map) = value.get("mcpServers").and_then(Value::as_object) else {
        return Ok(BTreeMap::new());
    };
    let mut servers = BTreeMap::new();
    for (name, entry) in map {
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
        if !valid {
            return Err(format!("插件 {plugin} 的 MCP 服务器名 {name} 不合法"));
        }
        servers.insert(name.clone(), entry.clone());
    }
    Ok(servers)
}

fn parse_hooks(value: &Value) -> Option<Value> {
    let hooks = value.get("hooks")?;
    // The manifest may either nest under "hooks" (Claude Code style) or embed a
    // document that already has its own "hooks" key.
    if hooks.get("hooks").is_some() {
        Some(hooks.clone())
    } else {
        Some(json!({ "hooks": hooks }))
    }
}

fn parse_commands(value: &Value, plugin: &str) -> Vec<PluginCommand> {
    let Some(items) = value.get("commands").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let name = sanitize_plugin_name(name);
        let prompt = item
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty() || prompt.is_empty() {
            continue;
        }
        commands.push(PluginCommand {
            plugin: plugin.to_string(),
            name,
            description: item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            prompt,
        });
    }
    commands
}

fn parse_tools(dir: &Path, value: &Value, plugin: &str) -> Result<Vec<PluginTool>, String> {
    let Some(items) = value.get("tools").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut tools = Vec::new();
    for item in items {
        let raw_name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        let name = sanitize_plugin_name(raw_name);
        if name.is_empty() {
            return Err("工具的 name 不能为空".to_string());
        }
        let command = item
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("工具 {name} 缺少 command"))?;
        let args = item
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|value| match value {
                        Value::String(text) => Ok(text.clone()),
                        other => Ok(other.to_string()),
                    })
                    .collect::<Result<Vec<String>, String>>()
            })
            .transpose()?
            .unwrap_or_default();
        let stdin = item
            .get("stdin")
            .and_then(Value::as_str)
            .map(str::to_string);
        let timeout = item
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS)
            .clamp(1, MAX_TOOL_TIMEOUT_SECS);
        let schema = normalize_schema(item.get("schema"));
        let cwd = item.get("cwd").and_then(Value::as_str).map(str::to_string);
        let env = item
            .get("env")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| {
                        let value = value.as_str()?;
                        Some((key.clone(), value.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        tools.push(PluginTool {
            plugin: plugin.to_string(),
            name,
            description: item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            dir: dir.to_path_buf(),
            command: command.to_string(),
            args,
            stdin,
            schema,
            timeout: Duration::from_secs(timeout),
            cwd,
            env,
        });
    }
    Ok(tools)
}

fn normalize_schema(schema: Option<&Value>) -> Value {
    let mut object = match schema {
        Some(Value::Object(map)) => map.clone(),
        _ => serde_json::Map::new(),
    };
    if object.get("type").and_then(Value::as_str) != Some("object") {
        object.insert("type".to_string(), Value::String("object".to_string()));
    }
    if !object.get("properties").is_some_and(Value::is_object) {
        object.insert(
            "properties".to_string(),
            Value::Object(serde_json::Map::new()),
        );
    }
    Value::Object(object)
}

/// Plugin names become directory names and command prefixes.
fn sanitize_plugin_name(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect()
}

fn is_safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn copy_plugin_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let destination = target.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_plugin_dir(&path, &destination)?;
        } else {
            std::fs::copy(&path, &destination)?;
        }
    }
    Ok(())
}

fn disabled_path(home: &Path) -> PathBuf {
    home.join(".duckweed").join("plugins.json")
}

fn read_disabled(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .get("disabled")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn write_disabled(path: &Path, disabled: &[String]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
    }
    let document = json!({ "disabled": disabled });
    let text = serde_json::to_string_pretty(&document)
        .map_err(|error| format!("序列化插件状态失败：{error}"))?;
    std::fs::write(path, text).map_err(|error| format!("写入插件状态失败：{error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "duckweed-plugin-test-{}-{name}-{}",
            std::process::id(),
            crate::session::now_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn workspace_for(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "duckweed-plugin-ws-{}-{name}-{}",
            std::process::id(),
            crate::session::now_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("workspace");
        dir
    }

    fn write_plugin(home: &Path, name: &str, manifest: Value) -> PathBuf {
        let dir = home.join(".duckweed").join("plugins").join(name);
        std::fs::create_dir_all(&dir).expect("create plugin");
        std::fs::write(
            dir.join(MANIFEST),
            serde_json::to_string_pretty(&manifest).expect("json"),
        )
        .expect("write manifest");
        dir
    }

    #[test]
    fn loads_a_manifest_and_its_parts() {
        let home = temp_dir("load");
        let dir = write_plugin(
            &home,
            "kit",
            json!({
                "name": "kit",
                "version": "1.0.0",
                "description": "测试插件",
                "commands": [{ "name": "scan", "description": "扫描", "prompt": "扫描 $ARGUMENTS" }],
                "tools": [{
                    "name": "say", "description": "回显", "command": "echo",
                    "args": ["$text"], "schema": { "properties": { "text": { "type": "string" } } }
                }],
                "mcpServers": { "demo": { "url": "https://example.com/mcp" } },
                "hooks": { "PreToolUse": [] }
            }),
        );
        std::fs::create_dir_all(dir.join("skills").join("one")).expect("skills dir");
        let registry = PluginRegistry::load(&workspace_for("ws"), &home, true);
        assert_eq!(registry.list().len(), 1, "{:?}", registry.warnings());
        let plugin = &registry.list()[0];
        assert_eq!(plugin.name, "kit");
        assert!(plugin.enabled);
        assert_eq!(plugin.commands[0].expand("目标"), "扫描 目标");
        assert_eq!(registry.mcp_servers().len(), 1);
        assert_eq!(registry.hook_groups().len(), 1);
        assert_eq!(registry.tool_definitions().len(), 1);
        assert!(
            plugin.skills_dirs.is_empty(),
            "declared skills must be listed in the manifest"
        );
        assert_eq!(plugin.dir, dir);
        assert!(registry.prompt_block().expect("block").contains("kit"));
        assert!(registry.summary().contains("插件 1 个"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn skills_directories_must_stay_inside_the_plugin() {
        let home = temp_dir("skills");
        write_plugin(
            &home,
            "bad",
            json!({ "name": "bad", "skills": ["../outside"] }),
        );
        let registry = PluginRegistry::load(&workspace_for("ws"), &home, true);
        assert!(registry.is_empty());
        assert!(
            registry.warnings()[0].contains("相对路径"),
            "{:?}",
            registry.warnings()
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn project_plugins_require_trust() {
        let workspace = temp_dir("trust-ws");
        let home = temp_dir("trust-home");
        write_plugin(&workspace, "local", json!({ "name": "local" }));
        let skipped = PluginRegistry::load(&workspace, &home, false);
        assert!(skipped.is_empty());
        assert!(skipped.warnings()[0].contains("未受信任"));
        let loaded = PluginRegistry::load(&workspace, &home, true);
        assert_eq!(loaded.list().len(), 1);
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn reserved_and_duplicate_tool_names_are_skipped() {
        let home = temp_dir("reserved");
        write_plugin(
            &home,
            "a",
            json!({ "name": "a", "tools": [
                { "name": "bash", "command": "echo" },
                { "name": "unique", "command": "echo" }
            ] }),
        );
        write_plugin(
            &home,
            "b",
            json!({ "name": "b", "tools": [ { "name": "unique", "command": "echo" } ] }),
        );
        let registry = PluginRegistry::load(&workspace_for("ws"), &home, true);
        let names: Vec<String> = registry
            .tool_definitions()
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        assert_eq!(names, vec!["unique".to_string()]);
        assert!(registry.warnings().len() >= 2, "{:?}", registry.warnings());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn enable_state_is_persisted() {
        let home = temp_dir("enable");
        write_plugin(&home, "kit", json!({ "name": "kit" }));
        let mut registry = PluginRegistry::load(&workspace_for("ws"), &home, true);
        registry.set_enabled("kit", false).expect("disable");
        assert!(!registry.list()[0].enabled);
        let reloaded = PluginRegistry::load(&workspace_for("ws"), &home, true);
        assert!(
            !reloaded.list()[0].enabled,
            "disabled state must survive a reload"
        );
        let mut registry = reloaded;
        registry.set_enabled("kit", true).expect("enable");
        assert!(registry.list()[0].enabled);
        assert!(registry.set_enabled("missing", true).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn command_tools_run_and_expand_arguments() {
        let home = temp_dir("run");
        write_plugin(
            &home,
            "kit",
            json!({ "name": "kit", "tools": [{
                "name": "say", "command": "sh", "args": ["-c", "printf '%s' \"$1\"", "sh", "$text"],
                "schema": { "properties": { "text": { "type": "string" } }, "required": ["text"] }
            }] }),
        );
        let registry = PluginRegistry::load(&workspace_for("ws"), &home, true);
        let output = registry
            .execute_tool("say", &json!({ "text": "hello-plugin" }))
            .await
            .expect("tool");
        assert!(output.contains("hello-plugin"), "{output}");
        let missing = registry
            .execute_tool("say", &json!({}))
            .await
            .expect("tool");
        assert!(missing.contains("缺少参数 text"), "{missing}");
        let unknown = registry.execute_tool("nope", &json!({})).await;
        assert!(unknown.is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn template_expansion_handles_braces_and_numbers() {
        let args = json!({ "target": "10.0.0.1", "ports": 443, "flag": true });
        assert_eq!(expand_template("$target", &args).expect("t"), "10.0.0.1");
        assert_eq!(
            expand_template("${target}:$ports", &args).expect("t"),
            "10.0.0.1:443"
        );
        assert_eq!(expand_template("x-$flag", &args).expect("t"), "x-true");
        assert_eq!(expand_template("a$", &args).expect("t"), "a$");
        assert_eq!(
            expand_template("$1 $$ $flag", &args).expect("t"),
            "$1 $ true"
        );
    }

    #[test]
    fn commands_are_checked_for_reserved_names() {
        let home = temp_dir("commands");
        write_plugin(
            &home,
            "kit",
            json!({ "name": "kit", "commands": [
                { "name": "help", "prompt": "x" },
                { "name": "recon", "prompt": "y" }
            ] }),
        );
        let registry = PluginRegistry::load(&workspace_for("ws"), &home, true);
        let names: Vec<&str> = registry.list()[0]
            .commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, vec!["recon"]);
        assert!(registry.find_command("recon").is_some());
        assert!(registry.find_command("kit:recon").is_some());
        assert!(registry.find_command("help").is_none());
        let _ = std::fs::remove_dir_all(&home);
    }
}
