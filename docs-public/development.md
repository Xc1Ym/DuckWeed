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

CI 在 push 到 `main` 与 PR 时跑上述检查（`.github/workflows/ci.yml`）：Linux 上跑格式化、
架构护栏、clippy 与全部测试，macOS 上跑 clippy 与全部测试（格式化与架构检查与操作系统无关，
只在 Linux 上执行一次），Windows 上只跑 clippy（Windows 专有模块只有在该平台才会被编译，
而工具测试依赖 bash，不在 Windows 上运行）。
打 `v<版本号>` 形式的 tag（如 `v0.1.4`）会触发 `release.yml`，生成 GitHub Release 与三平台二进制。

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
scripts/                       本地 mock 服务与开发辅助
  └ check-arch.sh              架构护栏脚本（CI 会跑）
docs-public/                   使用、能力、协议、插件、开发与限制说明
```
