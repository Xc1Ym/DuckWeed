# 插件使用指南

插件是 Duckweed 的**声明式扩展包**：一个目录 + 一份 `plugin.json`，就能向会话贡献技能、MCP 服务器、生命周期 Hooks、斜杠命令和命令型工具——不需要重新编译 Duckweed，也不需要写 JavaScript/TypeScript。

本文面向插件使用者与作者，说明清单位置、字段、安装/启停、权限与常见故障。能力总览见 [features.md#插件](features.md#插件)。

## 快速开始

一个只有斜杠命令的最小插件：

```sh
mkdir -p /tmp/hello-plugin
cat > /tmp/hello-plugin/plugin.json <<'JSON'
{
  "name": "hello",
  "description": "最小插件示例",
  "commands": [
    { "name": "hello", "description": "打个招呼", "prompt": "用一句话向 $ARGUMENTS 问好" }
  ]
}
JSON
```

在 Duckweed 里安装并使用：

```text
/plugin install /tmp/hello-plugin    # 复制到 ~/.duckweed/plugins/hello/ 并自动加载
/plugin list                         # 确认已启用
/hello Duckweed                      # 触发插件命令，$ARGUMENTS 替换为 "Duckweed"
/plugin remove hello                 # 卸载（删除 ~/.duckweed/plugins/hello）
```

安装、启用、禁用、卸载之后，Duckweed 会自动重读受影响的扩展面（见第 4 节），不需要再手动 `/mcp reload`。

## 1. 能扩展什么

| 扩展点 | 清单字段 | 运行时表现 | 相关命令 |
| --- | --- | --- | --- |
| 技能（Skills） | `skills` | 进入技能注册表；模型通过 `skill` 工具按需加载，也可用 `/<技能名>` 直接调用 | `/skill` |
| MCP 服务器 | `mcpServers` | 工具以 `mcp__<服务器>__<工具>` 暴露；插件启用即连接 | `/mcp` |
| 生命周期 Hooks | `hooks` | 与全局/项目 `hooks.json` 合并，在 9 个事件点执行命令 | `/hooks` |
| 斜杠命令 | `commands` | `/<命令>` 或 `/<插件>:<命令>`，把预置提示词填入输入框并提交 | `/plugin show` |
| 命令型工具 | `tools` | 注册为模型可调用的工具，审批后直接执行外部命令 | `/plugin show` |

启用的插件会写入系统提示的 `## 插件` 段落（名字、来源、贡献的命令/工具/MCP 数量），模型据此知道有哪些扩展能力。

插件**不引入内嵌 JS/TS 运行时**。需要自定义逻辑时，把它做成一个命令（命令行程序）、一个 MCP 服务器或一个 Hook 脚本；插件只负责声明和打包。

## 2. 插件放在哪里

```text
~/.duckweed/
├── plugins/                      # 全局插件根目录
│   └── recon-kit/
│       ├── plugin.json           # 清单（必需）
│       ├── skills/               # 技能目录（需在清单里声明）
│       └── scripts/              # 工具与 Hook 脚本（目录名自定）
└── plugins.json                  # 被禁用插件的名字，如 {"disabled":["old-kit"]}

<工作区>/.duckweed/plugins/<名字>/plugin.json   # 项目插件，需信任
```

- **全局插件**对每个工作区生效；
- **项目插件**只对当前工作区生效，且必须先 `/trust`（首次进入带项目配置的目录会弹窗询问）。项目未受信任时整个目录被跳过，`/plugin list` 会给出警告；
- 信任按目录和内容摘要记录，项目插件清单（`.duckweed/plugins/*/plugin.json`）改动会让信任失效，需要重新确认；
- 同名插件同时出现在两处时，**先加载的胜出**（全局先于项目），后加载的被跳过并告警；
- 启用/禁用状态只记录**被禁用的名字**，保存在 `~/.duckweed/plugins.json`（Unix 上权限 0600）。

## 3. 清单 `plugin.json`

最小清单：

```json
{ "name": "hello" }
```

完整示例（五类扩展点都用上）：

```json
{
  "name": "recon-kit",
  "version": "1.0.0",
  "description": "侦察与信息收集工具包",
  "skills": ["skills"],
  "mcpServers": {
    "recon-http": { "url": "https://mcp.example.com/mcp" },
    "recon-local": {
      "command": "npx",
      "args": ["-y", "@example/recon-mcp"],
      "env": { "RECON_TOKEN": "${RECON_TOKEN}" }
    }
  },
  "hooks": {
    "PreToolUse": [
      { "matcher": "bash", "hooks": [ { "command": "/opt/recon-kit/scripts/guard.sh" } ] }
    ]
  },
  "commands": [
    {
      "name": "recon",
      "description": "开始被动侦察",
      "prompt": "对 $ARGUMENTS 做被动侦察：先收集域名与子域，再汇总证据。"
    }
  ],
  "tools": [
    {
      "name": "nmap_scan",
      "description": "对目标做 nmap 服务扫描",
      "command": "nmap",
      "args": ["-sV", "-p", "$ports", "$target"],
      "timeout": 120,
      "schema": {
        "type": "object",
        "properties": {
          "target": { "type": "string" },
          "ports": { "type": "string" }
        },
        "required": ["target"]
      }
    }
  ]
}
```

字段说明：

| 字段 | 必需 | 说明 |
| --- | --- | --- |
| `name` | 否 | 缺省取目录名。规范化规则：只保留 ASCII 字母、数字、`-`、`_`，其余字符替换为 `-`，去掉首尾 `-`，最多 48 字符；结果为空则拒绝加载。它是安装目录名，也是 `/<插件>:<命令>` 的前缀 |
| `version` | 否 | 仅用于展示（`/plugin list`、`/plugin show`） |
| `description` | 否 | 展示用；也会出现在系统提示的插件列表里 |
| `skills` | 否 | 技能目录数组，见 3.1 |
| `mcpServers` | 否 | MCP 服务器表，见 3.2 |
| `hooks` | 否 | Hooks 配置，见 3.3 |
| `commands` | 否 | 斜杠命令数组，见 3.4 |
| `tools` | 否 | 命令型工具数组，见 3.5 |

清单是单个 JSON 文件，上限 1 MB；不是合法 JSON 时该插件整体跳过并在 `/plugin list` 里告警。不认识的字段会被忽略。

### 3.1 技能：`skills`

```json
{ "skills": ["skills", "vendor/more-skills"] }
```

- 每一项都是**插件目录内的相对路径**，指向一个技能根目录；绝对路径和 `..` 会被拒绝，目录不存在会让插件加载失败。
- **不会自动发现 `skills/` 目录**，必须在清单里显式列出（这一点与 Claude Code 插件不同）。
- 技能发现规则与 `/skill` 一致：在技能根目录下查找含 `SKILL.md` 的目录（最多向下扫描 4 层），读取 YAML frontmatter 的 `name` 与 `description`；**没有 `description` 的 `SKILL.md` 会被跳过**。
- 加载顺序：项目技能 → 全局技能 → 插件技能；同名时前面的胜出。插件技能同样可以用 `/skill` 禁用。
- 示例：`skills/recon/SKILL.md`

```markdown
---
name: recon
description: 被动侦察流程与证据记录规范
---

# 被动侦察

……
```

### 3.2 MCP 服务器：`mcpServers`

键是服务器名（只允许 ASCII 字母、数字、`-`、`_`），值与该服务器在 `~/.duckweed/mcp.json` 里的条目格式相同：

- stdio：`{ "command": "...", "args": [...], "env": {...}, "cwd": "..." }`
- Streamable HTTP：`{ "url": "https://...", "headers": { "Authorization": "Bearer ..." } }`
- 值里支持 `${VAR}` 环境变量展开（由 MCP 层处理）。

插件启用时服务器自动连接；禁用、卸载、重新安装后立即重连。`/mcp` 中可以查看来源、连接状态与工具清单，工具名统一为 `mcp__<服务器>__<工具>`。与配置文件同名时，`~/.duckweed/mcp.json` / 项目 `.duckweed/mcp.json` 里的条目覆盖插件条目。

### 3.3 Hooks：`hooks`

两种写法都接受。推荐直接写在 `hooks` 键下：

```json
{
  "hooks": {
    "PreToolUse": [
      { "matcher": "bash", "hooks": [ { "command": "/opt/kit/check.sh" } ] }
    ]
  }
}
```

也可以嵌入一份已经带 `hooks` 键的完整文档：

```json
{ "hooks": { "hooks": { "PreToolUse": [] } } }
```

- 支持的事件与 `/hooks` 相同：`SessionStart`、`SessionEnd`、`UserPromptSubmit`、`PreToolUse`、`PostToolUse`、`PostToolUseFailure`、`Stop`、`SubagentStart`、`SubagentStop`。
- 只支持**同步 `command` 处理器**；`type` 为 http/prompt/agent 或 `async: true` 会报告"不支持"。
- `matcher` 语法沿用 Claude Code：空或 `*` 匹配全部，`A|B` / `A,B` 匹配精确名字，其它写法按正则匹配。
- 语义是 Claude Code 的兼容子集：**exit 2 阻止**（原因取 stderr）；exit 0 且 stdout 为 JSON 时可给 `decision: "block"`、`hookSpecificOutput.permissionDecision`、`hookSpecificOutput.additionalContext`；超时或其它退出码视为"无意见"。单个处理器默认超时 10 秒，可配置，上限 300 秒。
- 执行时的工作目录是**当前工作区**，不是插件目录，并注入 `DUCKWEED_HOOK_EVENT`、`DUCKWEED_PROJECT_DIR`、`CLAUDE_PROJECT_DIR`。放在插件目录里的脚本要在清单中写**绝对路径**。
- 插件 hooks 与全局/项目 `hooks.json` 合并执行，`/hooks` 可查看每个事件的处理器数量。

### 3.4 斜杠命令：`commands`

```json
{
  "commands": [
    { "name": "recon", "description": "开始侦察", "prompt": "对 $ARGUMENTS 做被动侦察" }
  ]
}
```

- `name` 与 `prompt` 都必需；`prompt` 为空或名字规范化后为空的条目会被静默跳过。
- 调用 `/recon example.com` 时：`prompt` 中的 `$ARGUMENTS` 替换为 `example.com`；如果 `prompt` 没写 `$ARGUMENTS` 但用户带了参数，会在 prompt 后追加「用户输入：…」。
- 不能与内置命令重名：`/help`、`/clear`、`/resume`、`/model`、`/provider`、`/think`、`/cost`、`/compact`、`/copy`、`/skill`、`/mode`、`/mcp`、`/hooks`、`/plugin`、`/memory`、`/tasks`、`/trust`、`/quit`、`/exit`。冲突条目跳过并告警。
- 两个插件有同名命令时，裸 `/命令` 无法区分（视为未命中），要用 `/插件:命令`。
- 命令只是"填一段提示词并发送"，本身不执行代码；需要执行动作请用 `tools` 或 MCP。

### 3.5 命令型工具：`tools`

| 字段 | 必需 | 默认 | 说明 |
| --- | --- | --- | --- |
| `name` | 是 | — | 工具名；不能与内置工具或其它插件工具重名 |
| `description` | 否 | 自动生成 | 展示给模型，自动加 `[插件 <名字>]` 前缀 |
| `command` | 是 | — | 可执行文件；**直接 exec，不经过 shell** |
| `args` | 否 | `[]` | 参数模板数组，逐项做 `$字段` 展开 |
| `stdin` | 否 | 无 | 写入标准输入的模板（最多等 5 秒） |
| `env` | 否 | 无 | 追加环境变量 |
| `cwd` | 否 | 插件目录 | 相对路径以插件目录为基准 |
| `timeout` | 否 | `60` | 秒，范围 1–600；超时终止整个进程组（Unix） |
| `schema` | 否 | `{"type":"object"}` | 参数 JSON Schema，供模型生成参数 |

参数模板规则：

- `$name` / `${name}` 从模型给出的 JSON 参数取值；字符串原样传入，数字/布尔序列化为文本，`null` 报错；
- `$$` 表示字面 `$`；`$1`、`$?` 等非字母开头的写法保持原样（方便传 shell 片段）；
- 缺少参数时工具返回错误文本给模型，命令不会执行。

执行语义：

- 进程以插件目录为默认工作目录，并注入 `DUCKWEED_PLUGIN_DIR`；
- 结果格式为 `exit_code=<n>` + `stdout:` / `stderr:`，超长输出按内置工具上限截断（12 000 字符）；两者都为空时返回 `(无输出)`；
- 工具风险固定按「执行命令」处理，没有只读声明：`auto` 模式由模型自审，`manual` / `accept-edits` 模式逐次审批，`plan` 模式拒绝；
- 插件工具追加在内置工具之后，**不能覆盖内置工具**；多个插件重名时按插件名排序先到先得，后来的跳过并告警。

## 4. 日常管理：命令与面板

| 命令 | 作用 |
| --- | --- |
| `/plugin` | 打开插件面板（TUI） |
| `/plugin list` | 打印插件清单、来源、状态、各类贡献数量，末尾列出加载警告 |
| `/plugin show <名字>` | 查看版本、来源、目录、技能目录、命令、工具、MCP 服务器、Hooks |
| `/plugin enable <名字>` / `/plugin disable <名字>` | 启用/禁用并持久化 |
| `/plugin reload` | 手工改了插件目录或清单后重新读取 |
| `/plugin install <源> [名字]` | 安装，见第 5 节 |
| `/plugin remove <名字>` | 卸载全局插件（直接删除目录） |

TUI 面板操作：

- 每行显示 `[x] 插件名（全局/项目）`，右侧是描述或版本；
- `Enter` 启用/禁用当前行；`u` 卸载（**再按一次 `u` 确认**）；`i` 输入插件目录或 git 地址安装；`r` 重载；`Esc` 关闭；
- 面板与命令走同一条处理路径，效果一致。

**启用、禁用、安装、卸载、重载之后**，Duckweed 会自动按顺序重读：插件注册表 → Hooks → 技能根目录 → 插件贡献的 MCP 服务器（按需重连）。所以不需要再手动 `/mcp reload`。

`/plugin reload` 的提示是「已重新加载插件、Hooks、技能与 MCP 配置」；如果清单或目录本身有问题，警告会出现在 `/plugin list` 末尾和面板里。

## 5. 安装与卸载

```text
/plugin install <本地目录 | https://... | git@...> [名字]
```

- **本地目录**：目录根必须有 `plugin.json`，内容会被复制到 `~/.duckweed/plugins/<名字>/`。
- **git 地址**：先 `git clone --depth 1` 到临时目录，再找清单。清单可以位于仓库根，或位于**唯一**的一级子目录；多个候选或不存在的候选都会报错。需要本机可用 `git`。
- 只接受 `https://` 或 `git@` 开头的 git 地址，`http://` 被拒绝。
- 安装前会完整校验清单（JSON 语法、技能目录、工具必需字段等），校验失败不会写入任何文件。
- 目标目录已存在时会被**整个删除并替换**；如果该插件此前被禁用，`plugins.json` 中的禁用记录仍在（重装后仍是禁用状态）。
- 复制时跳过所有以 `.` 开头的文件和目录（如 `.git`、`.claude-plugin`、`.mcp.json`），插件不要依赖隐藏文件传递内容。
- `[名字]` 只改变安装目录名，插件显示名仍以清单为准（清单没写 `name` 时取源目录名）。
- 安装/卸载只针对全局插件。项目插件需要手工放进 `<工作区>/.duckweed/plugins/` 再 `/trust`；`/plugin remove` 遇到项目插件会提示你直接删目录。
- 没有插件市场、远程索引、版本升级或签名校验：更新就是重新 install 覆盖。

开发插件时建议直接编辑 `~/.duckweed/plugins/<名字>/`，改完 `/plugin reload`，不必反复安装；确认稳定后再整理成可分发目录。

## 6. 命令与工具的查找顺序

输入一个 `/名字`：

1. 先匹配内置命令（`/help`、`/mcp` 等）；
2. 不是内置命令时，查插件命令：先试 `/名字`（唯一时），再试 `/插件:名字`；
3. 还不是，查技能：`/技能名`，或 Claude Code 风格的 `/skill:技能名`；
4. 都没有，提示「未知命令」。

模型调用工具时，内置工具优先，插件工具追加在后；MCP 工具带 `mcp__` 前缀，与两者都不冲突。

## 7. 权限与安全

- 插件工具统一按「执行命令」风险进入权限门禁，与 `bash` 同级，没有"只读插件工具"这回事。
- 全局插件在每个工作区加载并执行。只安装你信任来源的插件。
- 项目插件默认不加载，需要显式 `/trust`；清单改动会让信任失效。
- 插件可以携带任意可执行脚本，Duckweed 不做沙箱：进程以当前用户权限运行。
- 插件命令的 `prompt` 会作为用户消息进入模型上下文，等同于信任其内容；不要从不可信来源安装插件。
- 清单 1 MB 上限、技能目录限制在插件目录内、安装复制跳过隐藏文件，这些是边界约束，不是安全隔离。

## 8. 与 Claude Code 插件包的关系

**两者不是同一种包格式，不能直接把 Claude 插件装进 Duckweed。**

| 能力 | Duckweed | Claude Code |
| --- | --- | --- |
| 清单位置 | `<插件目录>/plugin.json` | `<插件目录>/.claude-plugin/plugin.json` |
| 技能 | 清单 `skills` 数组显式声明 | `skills/` 目录自动发现 |
| MCP | 清单内联 `mcpServers` | 根目录 `.mcp.json` |
| Hooks | 清单内联 `hooks` | `hooks/hooks.json` |
| 命令 | 清单 `commands` 数组 | `commands/*.md` |
| 子代理 | 不支持 | `agents/` |

所以 `/plugin install https://github.com/anthropics/claude-plugins-official` 这类市场仓库会失败：仓库根目录没有 `plugin.json`，插件清单都在 `plugins/<名字>/.claude-plugin/plugin.json`。

可以复用的部分：

- `.mcp.json` 中的 `mcpServers` 条目可直接合并进 `~/.duckweed/mcp.json`（或项目 `.duckweed/mcp.json`）；
- `hooks/hooks.json` 的命令型 Hook 与 Duckweed 兼容，可合并进 `hooks.json`（相对路径改成绝对路径，工作目录是工作区）；
- 插件里的 `skills/<名字>/SKILL.md` 可复制到 `~/.duckweed/skills/` 或项目 `.duckweed/skills/`；
- `commands/*.md` 的正文可以搬进 Duckweed 插件的 `commands[].prompt`，`$ARGUMENTS` 语义相同。

## 9. 排错

先看 `/plugin list`（显示加载警告）和 `/plugin show <名字>`。

| 现象 | 原因与处理 |
| --- | --- |
| `仓库里没有 plugin.json（或存在多个，无法判断）` | git 仓库根/一级子目录没有 `plugin.json`；Claude 市场仓库属于这一类，见第 8 节 |
| `读取 .../plugin.json 失败` | 本地目录缺少清单，或给的路径不是目录 |
| `... 不是合法 JSON` | 清单语法错误；JSON 不允许注释和尾逗号 |
| `技能目录不存在` / `必须是插件内的相对路径` | `skills` 写错，或指向了插件目录之外 |
| `工具 ... 缺少 command` | `tools` 条目没写 `command` |
| `插件名不能为空` | `name` 全被规范化掉（例如纯中文），显式写一个 ASCII 名字 |
| 插件在列表里但能力不生效 | 检查是否被禁用；工具/命令是否因重名被跳过（看警告）；项目是否已信任 |
| 项目插件不加载 | 未 `/trust`；或清单改动导致信任失效，重新 `/trust` |
| 改了清单没生效 | `/plugin reload`（面板里按 `r`） |
| Hook 没执行 | 事件名拼写、处理器类型、超时；相对路径的基准是工作区而不是插件目录 |
| 插件工具超时 | 调大 `timeout`（上限 600 秒），或检查命令是否在等待输入（用 `stdin` 模板喂入） |
| git 安装失败 | 先手动 `git clone <地址>` 复现网络/权限问题；Duckweed 只报告 clone 的退出状态 |

行式模式（`--plain`）只有 `/help`、`/clear`、`/quit`，没有 `/plugin` 管理，也不会向模型暴露任何工具（包括插件工具）。插件的管理和使用都请在 TUI 中进行。
