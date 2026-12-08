# 开发与本地验证

提交 Issue 或 PR 的流程见 [贡献指南](contributing.md)。

## 构建与检查

```bash
cargo build --release          # 产物：target/release/duckweed
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all --locked
bash scripts/check-arch.sh
```

CI 在 push 到 `main` 与 PR 时跑上述检查（`.github/workflows/ci.yml`）；
打 `v<版本号>` 形式的 tag（如 `v0.1.4`）会触发 `release.yml`，生成 GitHub Release 与三平台二进制。

## 图标（仅 Windows）

`crates/duckweed-cli/build.rs` 在编译 Windows 目标时，把 `crates/duckweed-cli/assets/duckweed.ico`
通过 `embed-resource` 写进 PE 资源，同时写入由 `Cargo.toml` 版本生成的文件描述与版本号，
资源管理器里可见；目标是其他平台时构建脚本不做任何事。

图标的设计源是 `docs-public/assets/duckweed-mark.svg`，同目录的 1024px PNG 是它的渲染稿。
改动图标后运行 `python3 scripts/build_icons.py` 重新生成 `.ico`（需要 macOS 的 `sips`），
生成结果随仓库提交，CI 不重新生成。裸 Mach-O/ELF 二进制没有图标槽位，所以 macOS 与
Linux 的 `target/release/duckweed` 不带图标。

## 发版

发版只改 `Cargo.toml` 的 `workspace.package.version`：`duckweed --version` 与启动画面
「浮萍」后面的版本号都读这个值，不需要再改别处。tag 必须写成 `v<该版本>`，`release.yml`
会先核对，不一致直接失败。

## 本地验证（无需真实 API Key）

仓库自带一个 mock SSE 服务，模拟三种端点的流式返回：

```bash
python3 scripts/mock_sse_server.py &
./target/debug/duckweed --plain \
  --provider openai-chat \
  --base-url http://127.0.0.1:18765/v1 \
  --api-key test \
  --model mock-model
```

行式模式便于用管道做自动化验证；去掉 `--plain` 可在真实终端里体验 TUI。

把 `--provider` 换成 `openai-responses` 或 `anthropic`（Anthropic 的 base URL 填 `http://127.0.0.1:18765`）即可验证另外两种格式。

## 测试

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

覆盖：SSE 分片/CRLF/多行 data、请求体结构、URL 归一化（含 `/v1` 回退）、usage 解析、模型列表解析/拉取、输入编辑/Unicode 换行、TUI 启动流程与渲染（TestBackend）、重试/退避/限流/四级超时（本地 TCP mock）、bash 超时与进程组清理、agent 轮次与工具计时、Markdown 各元素渲染与流式边界（半截栅栏、未闭合强调、超窄宽度）、
MCP（配置解析与作用域遮蔽、工具命名与 schema 兜底、结果渲染、HTTP 的 JSON/SSE/会话头/过期、stdio 端到端握手—列工具—调用、项目级与全局配置一致加载、权限分类、资源/提示模板解析、无状态回退路径、项目信任对作用域的隔离）、
后台任务与 PTY（增量输出游标、终止进程组、ANSI 清理、缓冲区上限、会话收发、未知 ID 报错）、
生命周期 Hooks（exit 2/JSON 决策/附加上下文/匹配器/超时/不支持类型告警/配置解析）、
插件（清单解析、路径安全、工具参数模版、保留名冲突、启用状态持久化、项目信任）、
跨会话记忆（解析/去重/检索排序/注入块/删除/权限）、自动记忆（提取提示词与输出解析、触发门槛、本地 mock 端点下的后台写入与回执、失败退避与游标推进）、
技能 URL 安装（GitHub 链接解析、tar.gz 解压与路径穿越拒绝、配套文件落盘）、
MCP OAuth（SHA-256/base64url/PKCE 向量、令牌存储与刷新、发现/动态注册/换码、401 重试、错误脱敏）。

## 目录

```
crates/harness-llm      MIT   三种 wire format 的流式客户端
crates/duckweed-core    MIT   引擎：agent 循环、会话运行时、权限、技能、子代理、后台任务、
                              Hooks、插件、记忆、项目信任、MCP 客户端（配置、JSON-RPC、
                              stdio / Streamable HTTP 传输、OAuth、服务器注册表）
crates/duckweed-cli     MIT   终端前端（二进制 duckweed）：全屏 TUI 与 --plain 行式模式
  └ src/tui                   全屏 TUI
  └ src/markdown              终端 Markdown 渲染
  └ assets                    Windows 可执行文件图标（duckweed.ico）
  └ build.rs                  编译时把图标与版本信息写进 Windows exe
scripts/                       本地 mock 服务与开发辅助
  ├ check-arch.sh              架构护栏脚本（CI 会跑）
  └ build_icons.py             由 PNG 生成 Windows 图标（需要 macOS）
docs-public/                   使用、能力、协议、插件、开发与限制说明
  └ assets                     图标设计源文件（生成物不在这个目录）
```
