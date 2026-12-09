<p align="center">
  <img src="docs-public/assets/duckweed-mark.svg" width="132" alt="Duckweed 图标">
</p>

<h1 align="center">Duckweed · 浮萍</h1>

<p align="center">
  用 Rust 写的 AI 红队终端 —— 面向授权范围内的挖洞、攻防与 CTF 作业：<br>
  对话、工具调用、权限审批、子代理、技能与 MCP 都收在一个全屏 TUI 里，会话与配置全部留在本地。
</p>

<p align="center">
  <a href="https://github.com/Xc1Ym/DuckWeed/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Xc1Ym/DuckWeed/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="LICENSE"><img alt="License: AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg"></a>
  <img alt="Rust 1.88+" src="https://img.shields.io/badge/rust-1.88%2B-079AB7.svg?logo=rust&logoColor=white">
  <img alt="macOS / Linux / Windows" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-555555.svg">
</p>

> [!WARNING]
> 仅用于已获得明确授权的安全测试。使用者对自身行为负责。

## 特性

- **一个界面完成整场作业** —— 消息流、工具调用、审批面板、计划与子代理视图都在同一个全屏 TUI 里；工具调用可折叠，支持鼠标拖选复制和多行粘贴。
- **多协议、多厂商** —— OpenAI Chat、OpenAI Responses、Anthropic 三种 wire format；内置 DeepSeek、智谱、OpenCode Zen / Go、OpenAI、Anthropic、Kimi 等端点，也能填自定义 Base URL 接任意兼容服务。
- **权限审批在执行路径上强制** —— plan / manual / auto / accept-edits 四档；危险命令执行前弹出完整命令供确认，可单次允许、也可会话内始终允许。
- **可扩展** —— MCP 服务器、Skills、生命周期 Hooks、插件、跨会话记忆、Web 搜索，新能力都按模块接入、经同一权限入口生效。
- **后台与多代理** —— 子代理面板、后台任务与交互式 PTY 会话，`Ctrl-G` 与 `/tasks` 随时查看、中断和回收。
- **本地优先** —— 会话历史、配置与记忆都在 `~/.duckweed/` 和项目的 `.duckweed/` 里，模型请求直连你配置的端点，没有额外后端。
- **三平台原生** —— macOS、Linux、Windows 都有终端界面；Windows 上额外提供 PowerShell 7 的 `pwsh` 工具。

## 快速开始

### 从源码编译

```bash
# 需要 Rust stable 1.88+
cargo build --release          # 产物：target/release/duckweed
./target/release/duckweed
```

也可以从 [Releases](https://github.com/Xc1Ym/DuckWeed/releases) 下载 macOS / Linux / Windows 预编译二进制。

### 首次启动

不传参数时按向导依次选择接入协议、模型公司、API Key 和模型，配置写入 `~/.duckweed/config.json`，下次启动直达对话。也可以跳过向导：

```bash
duckweed --provider openai-chat \
  --base-url https://api.deepseek.com \
  --api-key "$DEEPSEEK_API_KEY"
```

进入界面后输入 `/` 唤起命令面板，`/help` 查看帮助，`/resume` 恢复当前目录的历史会话。

### 没有 API Key 时

仓库自带 mock SSE 服务，可以联调三种协议，适合跑自动化验证：

```bash
python3 scripts/mock_sse_server.py &
./target/debug/duckweed --plain --provider openai-chat \
  --base-url http://127.0.0.1:18765/v1 --api-key test --model mock-model
```

## 协议与模型接入

| 协议 | 适用场景 |
| --- | --- |
| OpenAI Chat Completions | 兼容面最广：DeepSeek、智谱、OpenCode、OpenAI、Kimi 等 |
| OpenAI Responses | OpenAI 新版 Responses API，以及 DeepSeek、智谱、Kimi 的兼容端点 |
| Anthropic Messages | Anthropic 官方，以及 DeepSeek、智谱、OpenCode、Kimi 的 Anthropic 兼容端点 |

- `--provider` 对应 `openai-chat`、`openai-responses`、`anthropic`；不指定时由启动向导选择。
- 内置厂商：DeepSeek、智谱 API、智谱 Coding Plan、OpenCode Zen / Go、OpenAI、Anthropic、Kimi，最后一项是「自定义 Base URL」。
- 模型列表从各厂远端 `models` 接口拉取，不内置模型名。
- Base URL 带不带 `/v1` 都可以，请求失败会自动换另一种形式回退。

端点矩阵、URL 回退顺序、额外请求头与错误码见 [protocols.md](docs-public/protocols.md)。

## 文档

| 文档 | 内容 |
| --- | --- |
| [使用参考](docs-public/usage.md) | 按键、斜杠命令、状态栏、行式模式 |
| [能力与运行机制](docs-public/features.md) | 上下文压缩、技能、MCP、子代理、后台任务、Hooks、插件、记忆、权限 |
| [协议与思考强度](docs-public/protocols.md) | 三种 wire format、端点矩阵、URL 回退、超时与重试 |
| [插件](docs-public/plugins.md) | 插件结构、开发与安装 |
| [已知限制](docs-public/limitations.md) | 当前边界与不支持的场景 |
| [开发与本地验证](docs-public/development.md) | 构建、测试、发版、目录结构 |
| [贡献指南](docs-public/contributing.md) | Issue / PR 约定与检查项 |

> [!NOTE]
> 本文档只保留概览。除维护者专门要求外，功能开发与缺陷修复都不修改 README，变更说明写进上表对应的文档。

## 架构

```mermaid
flowchart LR
    TUI["本地 CLI / TUI"] --> Core["duckweed-core"]
    TUI --> Local[("本地配置与会话文件")]
    Web["Vue Web"] -->|REST + SSE| API["Axum 平台服务"]
    API --> Core
    API --> PG[("PostgreSQL")]
    Core --> LLM["harness-llm"]

    classDef crate fill:#F2FAF1,stroke:#63BD55,stroke-width:1.5px,color:#1f2328
    classDef planned fill:#FFFFFF,stroke:#9AA7B4,stroke-width:1.5px,stroke-dasharray:4 3,color:#59636e
    class TUI,Core,LLM,Local crate
    class Web,API,PG planned
```

本地 CLI / TUI 直接驱动 `duckweed-core`，配置与会话写本地文件；Vue Web 通过 REST + SSE 调用 Axum 平台服务，平台服务复用同一个引擎并把数据存进 PostgreSQL。依赖方向单向：入口层只依赖 `duckweed-core`，`duckweed-core` 只依赖 `harness-llm`，业务规则与状态都在引擎里。虚线框为规划中的 Web 与平台组件。

## 开发与验证

提交前跑通：

```bash
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all --locked
bash scripts/check-arch.sh
```

CI 在 push 到 `main` 与 PR 时跑同一套检查（Linux / macOS / Windows 三平台，格式化与架构护栏只在 Linux 上执行一次）。

## 路线图

P0（当前）：Rust harness + 交互式 CLI。之后依次是平台化（任务、资产图、scope、证据链）、Agent 自动作业闭环、能力补齐，最后是企业版。

## 开源协议

[AGPL-3.0-only](LICENSE)，Copyright (C) 2026 Duckweed contributors。分发本程序或通过网络提供服务时，须按 AGPL 提供完整源码。

v0.1.6 及更早版本按 MIT 发布，该授权不可撤销。
