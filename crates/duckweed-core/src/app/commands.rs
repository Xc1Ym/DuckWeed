//! The slash-command vocabulary of the session.
//!
//! The names, their completions and the help text live here so the TUI only
//! has to route a parsed command to its effect handler. Feature modules keep
//! their own sub-command parsing.

use crate::permissions::PermissionMode;

/// The slash commands listed by the palette, with the one-line hint it shows.
/// The hints stay short on purpose: the palette is narrow, and `/help` carries
/// the detailed reference.
///
/// Hidden aliases such as `/exit` are parsed by [`parse`] but stay out of this
/// table so they do not take a row.
pub const COMMANDS: [(&str, &str); 19] = [
    ("/help", "显示帮助"),
    ("/clear", "新开对话"),
    ("/resume", "恢复历史对话"),
    ("/model", "切换模型"),
    ("/provider", "切换端点/厂商/Key"),
    ("/think", "思考强度"),
    ("/cost", "会话用量"),
    ("/compact", "压缩上下文"),
    ("/copy", "复制最后回答"),
    ("/mode", "权限模式"),
    ("/skill", "技能管理"),
    ("/mcp", "MCP 服务器"),
    ("/tasks", "后台任务"),
    ("/hooks", "生命周期钩子"),
    ("/plugin", "插件管理"),
    ("/memory", "跨会话记忆"),
    ("/trust", "项目信任"),
    ("/search", "网页搜索"),
    ("/quit", "退出"),
];

/// A parsed slash command.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Clear,
    Resume,
    Model,
    Provider,
    Think,
    Cost,
    Compact,
    Copy,
    Quit,
    /// `/mode [name]`
    Mode {
        name: Option<String>,
    },
    /// `/skill <sub> <rest...>`
    Skill {
        sub: Option<String>,
        rest: Vec<String>,
    },
    /// `/hooks [sub]`
    Hooks {
        sub: Option<String>,
    },
    /// `/tasks <parts...>`
    Tasks {
        parts: Vec<String>,
    },
    /// `/plugin <text...>`
    Plugin {
        text: String,
    },
    /// `/trust [sub]`
    Trust {
        sub: Option<String>,
    },
    /// `/search [status|provider|key|base-url|test] …`
    Search {
        sub: Option<String>,
        rest: Vec<String>,
    },
    /// `/memory <sub> <rest...>`
    Memory {
        sub: Option<String>,
        rest: Vec<String>,
    },
    /// `/mcp <text...>`
    Mcp {
        text: String,
    },
    /// `/name` that is not built in: a plugin command or a skill, resolved by
    /// the caller against the registries.
    Fallback {
        name: String,
        args: Vec<String>,
    },
}

/// Parse one input line. A leading slash always yields a command; unknown
/// names become [`Command::Fallback`] because plugins and skills add commands
/// at runtime.
pub fn parse(text: &str) -> Command {
    let mut parts = text.split_whitespace();
    let command = parts.next().unwrap_or("");
    match command {
        "/help" => Command::Help,
        "/clear" => Command::Clear,
        "/resume" => Command::Resume,
        "/model" => Command::Model,
        "/provider" => Command::Provider,
        "/think" => Command::Think,
        "/cost" => Command::Cost,
        "/compact" => Command::Compact,
        "/copy" => Command::Copy,
        "/quit" | "/exit" => Command::Quit,
        "/mode" => Command::Mode {
            name: parts.next().map(str::to_string),
        },
        "/skill" => Command::Skill {
            sub: parts.next().map(str::to_string),
            rest: parts.map(str::to_string).collect(),
        },
        "/hooks" => Command::Hooks {
            sub: parts.next().map(str::to_string),
        },
        "/tasks" => Command::Tasks {
            parts: parts.map(str::to_string).collect(),
        },
        "/plugin" => Command::Plugin {
            text: text.to_string(),
        },
        "/trust" => Command::Trust {
            sub: parts.next().map(str::to_string),
        },
        "/search" => Command::Search {
            sub: parts.next().map(str::to_string),
            rest: parts.map(str::to_string).collect(),
        },
        "/memory" => Command::Memory {
            sub: parts.next().map(str::to_string),
            rest: parts.map(str::to_string).collect(),
        },
        "/mcp" => Command::Mcp {
            text: text.to_string(),
        },
        other => Command::Fallback {
            name: other.trim_start_matches('/').to_string(),
            args: parts.map(str::to_string).collect(),
        },
    }
}

/// Command names that start with `input`, for the completion palette.
pub fn matches(input: &str) -> Vec<usize> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains(char::is_whitespace) {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| name.starts_with(trimmed))
        .map(|(index, _)| index)
        .collect()
}

/// Format the mode summary shown by `/mode` without arguments.
pub fn mode_summary(mode: PermissionMode) -> String {
    let all: Vec<&str> = PermissionMode::all().iter().map(|m| m.label()).collect();
    format!(
        "权限模式：{}（{}）· 可选 {} · Shift+Tab 切换",
        mode.label(),
        mode.description(),
        all.join("/")
    )
}

/// Parse the `/mode` argument.
pub fn parse_mode(name: &str) -> Result<PermissionMode, String> {
    PermissionMode::parse(name)
        .ok_or_else(|| format!("未知权限模式：{name}（可选 auto/manual/accept-edits/plan）"))
}

pub fn help_text(max_subagents: usize) -> String {
    format!(
        r#"可用命令：
  /help   显示帮助
  /clear  新开一个对话（历史自动保存）
  /resume 恢复当前目录的历史对话
  /model  重新拉取并切换模型
  /provider 重新选择端点/厂商/API Key
  /think  选择思考强度（关闭/低/中/高/极高/最高）
  /cost   查看本次会话请求数/token/模型
  /compact 压缩当前上下文（自动：按模型窗口计算阈值、任务结束空闲 5 分钟，或超窗时自动压缩重试）
  /copy   复制最后一条回答（Ctrl+Shift+C 同；应用鼠标模式下拖选自动复制）
  /skill  技能管理：不带参数打开面板（Enter 启用/禁用 · u 卸载 · r 重扫）
          /skill list | show <名字> | reload
          /skill install [--global] <链接|本地目录> [名字]
                                                安装（默认装到当前工作区，--global 装到 ~/.duckweed/skills；同名覆盖）
          /skill uninstall <名字>                卸载（删除技能目录）
          /skill enable|disable <名字>           启用/禁用（写 ~/.duckweed/skills.json）
          /skill env <名字> KEY=VALUE            保存环境配置
          /skill <名字> [要求]                   强制加载（也可直接 /<名字>）
  /mcp    MCP 服务器管理：不带参数打开面板（Enter 启用/禁用 · r 重连 · u 移除 · Esc 关闭）
          /mcp list | show <名字> | reload | reconnect [名字]
          /mcp add [--project] [--header "K: V"]... <名字> <url>
          /mcp add [--project] [--env K=V]... <名字> -- <命令> [参数...]
          /mcp add-json [--project] <名字> '<JSON>'
                                                写入 ~/.duckweed/mcp.json（--project 写入 .duckweed/mcp.json）
          /mcp remove <名字>                     从配置中删除并断开
          /mcp enable|disable <名字>            启用/禁用
          /mcp prompts                           列出服务器提供的提示模板
          /mcp prompt <服务器> <模板> [键=值 ...]  取回提示模板并插入输入框
          工具名形如 mcp__<服务器>__<工具>；资源用 list_mcp_resources / read_mcp_resource 读取；
          OAuth 服务器可在配置里写 "oauth": {{}}（或设 DUCKWEED_MCP_OAUTH=off 关闭自动授权）；
          项目级配置需要信任项目（首次进入时弹窗询问）；也可连按两次 /trust 启用
  /tasks  后台任务与交互式会话：/tasks list | kill <id> | close <id> | clear
  /hooks  生命周期 Hooks：/hooks list | reload（配置见 ~/.duckweed/hooks.json）
  /plugin 插件：/plugin list | show | enable | disable | reload | install | remove
  /memory 跨会话记忆：/memory list | search <词> | add <内容> | remove <编号> | auto [on|off]
          每轮结束后台提取值得长期保留的信息（默认开启；DUCKWEED_AUTO_MEMORY=off 启动时关闭）
  /trust  项目信任：查看项目级 MCP/Hooks/插件/技能；启动时弹窗确认；连按两次 /trust 立即信任；/trust forget 撤销
  /search 网页搜索：/search 查看状态；/search provider <auto|deepseek|brave|duckduckgo|fofa>；
          /search key <deepseek|brave|fofa> <API Key>；/search key remove <deepseek|brave|fofa>；
          /search base-url <URL|reset>；/search test <关键词> 试搜一次
          （Key 写入 ~/.duckweed/config.json；环境变量优先于配置；FOFA 用 FOFA 查询语法）
  /mode   切换权限模式：auto（模型自审）/ manual（每次审批）/
          accept-edits（工作区内自动，命令与工作区外审批）/ plan（只读出计划）
  Shift+Tab 循环切换权限模式；工作区为启动目录，上级目录禁止操作
  Ctrl-O  展开/折叠全部工具调用（也可点击单条工具行）
  Ctrl-T  切换鼠标模式：默认应用鼠标（拖选即复制、点击/滚轮可用）；
          切到原生模式后由终端负责选择，用 Cmd+C/右键复制
  鼠标    应用模式：拖选即自动复制；按住 Option/Shift 拖动 = 终端原生选择
  Esc     生成/工具执行中：取回上一条排队消息；空闲：跳回底部
  Ctrl-C  无操作（该键已被完全屏蔽）
  Ctrl-D  连按两次退出（防误触）
  /quit   立即退出（/exit 同；Ctrl-D 需连按两次）

内置工具：bash（Windows 另有 pwsh）/ read / write / edit / grep / web_fetch / web_search / subagent
  / task_output / task_stop / task_list / shell_open / shell_send / shell_read / shell_close / shell_list
  / memory_save / memory_search / memory_remove / subagent_status / subagent_result / subagent_cancel
  / list_mcp_resources / read_mcp_resource
  bash 的 background=true 转入后台任务（长期扫描/监听），交互式程序用 shell_open 开 PTY 会话
  subagent：主 Agent 判断可并行时派发子代理（同时最多 {limit} 个，需给每个子代理写结束条件）；
            wait=false 时不阻塞整批，用 subagent_status/subagent_result 逐个取结果
  Ctrl-G  打开子代理面板：↑/↓ 选择 · Enter 进入完整视图 · r 回复 · x 中断 · Esc 返回
  软打断  生成/工具执行中可直接输入：Enter 排队，下一请求前送达；Esc 取回排队内容
  立即发送 Ctrl-S：中止当前生成/工具，把排队消息和输入框内容立刻作为新一轮发出
  Ctrl-X  硬停止：中止当前输出并终止正在运行的命令（含全部子代理），不发送任何内容

  /mcp    MCP 管理：见上方 /mcp 说明
  /skill  技能管理：见上方 /skill 说明
"#,
        limit = max_subagents
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_built_in_command() {
        for (name, _) in COMMANDS {
            let parsed = parse(name);
            assert!(
                !matches!(parsed, Command::Fallback { .. }),
                "{name} must be a built-in command"
            );
        }
    }

    #[test]
    fn parses_arguments() {
        assert_eq!(
            parse("/skill install --global https://x/y.md demo"),
            Command::Skill {
                sub: Some("install".into()),
                rest: vec!["--global".into(), "https://x/y.md".into(), "demo".into()],
            }
        );
        assert_eq!(
            parse("/mode plan"),
            Command::Mode {
                name: Some("plan".into())
            }
        );
        assert_eq!(parse("/mode"), Command::Mode { name: None });
        assert_eq!(parse("/hooks"), Command::Hooks { sub: None });
        assert_eq!(parse("/quit"), Command::Quit);
    }

    #[test]
    fn parses_search_subcommands() {
        assert_eq!(
            parse("/search"),
            Command::Search {
                sub: None,
                rest: vec![]
            }
        );
        assert_eq!(
            parse("/search key brave abc123"),
            Command::Search {
                sub: Some("key".into()),
                rest: vec!["brave".into(), "abc123".into()],
            }
        );
        assert_eq!(
            parse("/search provider duckduckgo"),
            Command::Search {
                sub: Some("provider".into()),
                rest: vec!["duckduckgo".into()],
            }
        );
        assert_eq!(
            parse("/search test rust 异步"),
            Command::Search {
                sub: Some("test".into()),
                rest: vec!["rust".into(), "异步".into()],
            }
        );
    }

    #[test]
    fn unknown_commands_become_fallbacks() {
        assert_eq!(
            parse("/my-skill do it"),
            Command::Fallback {
                name: "my-skill".into(),
                args: vec!["do".into(), "it".into()],
            }
        );
    }

    #[test]
    fn completions_match_prefixes() {
        assert_eq!(matches("/mc").len(), 1, "only /mcp starts with /mc");
        assert_eq!(matches("/skill").len(), 1, "an exact name matches itself");
        assert!(matches("/zzz").is_empty());
        assert!(matches("hello").is_empty(), "only slash input completes");
        assert!(
            matches("/skill now").is_empty(),
            "arguments end the completion"
        );
    }

    #[test]
    fn the_exit_alias_quits_without_taking_a_row() {
        // `/exit` stays for muscle memory, but `/quit` is the only row the
        // palette shows.
        assert_eq!(parse("/exit"), Command::Quit);
        assert!(matches("/exit").is_empty());
        assert!(matches("/ex").is_empty());
    }

    #[test]
    fn command_names_are_unique() {
        let mut names = std::collections::HashSet::new();
        for (name, _) in COMMANDS {
            assert!(names.insert(name), "duplicate command {name}");
        }
    }

    #[test]
    fn the_help_text_lists_every_command() {
        let help = help_text(3);
        for (name, _) in COMMANDS {
            assert!(help.contains(name), "help is missing {name}");
        }
    }

    #[test]
    fn the_mode_summary_lists_the_modes() {
        let summary = mode_summary(PermissionMode::Auto);
        assert!(summary.contains(PermissionMode::Auto.label()), "{summary}");
        for mode in PermissionMode::all() {
            assert!(
                summary.contains(mode.label()),
                "missing {mode:?}: {summary}"
            );
        }
    }
}
