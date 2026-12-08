# Duckweed · 浮萍

Duckweed 是一个用 Rust 写的 AI 红队终端：把大模型接进授权范围内的安全作业，对话、工具调用、权限审批、子代理、技能与 MCP 都放在一个全屏 TUI 里，会话和配置全部留在本地 `~/.duckweed/`。

> 仅用于已获得明确授权的安全测试。使用者对自身行为负责。

## 编译

```bash
cargo build --release   # 产物：target/release/duckweed
```

需要 Rust stable 1.88+；也可以在 Releases 下载三平台预编译二进制。

Windows 的 `duckweed.exe` 在编译时由 `build.rs` 内嵌 `crates/duckweed-cli/assets/duckweed.ico`，资源管理器里显示图标与版本信息。macOS 与 Linux 的可执行文件格式没有图标槽位，裸二进制不带图标。图标源文件是 `docs-public/assets/duckweed-mark.svg` 与同名 1024px PNG；改动图标后运行 `python3 scripts/build_icons.py` 重新生成 `.ico`（需要 macOS 的 `sips`）。

## 用法

```bash
./target/release/duckweed
```

首次启动按向导选择协议、厂商、API Key 和模型即可；也可以用 `--provider`、`--base-url`、`--api-key`、`--model` 直接跳过向导。进入界面后输入 `/` 唤起命令面板，`/help` 查看帮助。

更多文档：[用法](docs-public/usage.md) · [能力](docs-public/features.md) · [协议](docs-public/protocols.md) · [插件](docs-public/plugins.md) · [限制](docs-public/limitations.md) · [开发](docs-public/development.md) · [贡献](docs-public/contributing.md)。

## 二次开发

`crates/harness-llm`（模型协议）→ `crates/duckweed-core`（引擎）→ `crates/duckweed-cli`（终端界面）单向依赖，前端只负责采集输入、渲染和回传选择。提交前跑通：

```bash
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all --locked
bash scripts/check-arch.sh
```

没有 API Key 时可以用 `scripts/mock_sse_server.py` 起本地 mock 服务联调。

## 路线图

P0（当前）：Rust harness + 交互式 CLI。之后依次是平台化（任务、资产图、scope、证据链）、Agent 自动作业闭环、能力补齐，最后是企业版。

## 开源协议

MIT，见 [LICENSE-MIT](LICENSE-MIT)。
