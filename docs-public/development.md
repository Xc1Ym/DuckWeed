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
架构护栏、发版脚本测试、clippy 与全部测试，macOS 上跑 clippy 与全部测试（格式化、架构检查和
发版脚本测试都与操作系统无关，只在 Linux 上执行一次），Windows 上跑 clippy（Windows 专有模块
只有在该平台才会被编译，而工具测试依赖 bash，不在 Windows 上运行）。
Windows 任务还会构建 release 版 `duckweed.exe`，并在 Windows 上运行
`python scripts/verify_windows_resources.py target/release/duckweed.exe`，
通过系统资源 API 核对图标与版本。
打 `v<版本号>` 形式的 tag（如 `v0.1.6`）会触发 `release.yml`，生成 GitHub Release 与三平台二进制。
日常发版由 `release-train.yml` 自动打 tag：`main` 上的 CI 通过后，距上一个 `v*` tag 每合并
10 个 PR 就升一个补丁版本并发版，见下文「发版」。

## 图标（仅 Windows）

`crates/duckweed-cli/build.rs` 在编译 Windows 目标时，把 `crates/duckweed-cli/assets/duckweed.ico`
通过 `embed-resource` 写进 PE 资源，同时写入文件描述与版本号，内容取自 Cargo 注入的
包版本，资源管理器里可见；目标是其他平台时构建脚本不做任何事。

资源脚本和 `duckweed.ico` 的副本会一起写到 `OUT_DIR`，脚本里只引用 ASCII 文件名。
这样非 Windows 主机交叉编译 MSVC 目标时，`embed-resource` 从 `OUT_DIR` 启动
`llvm-rc` 也能找到图标；原生 `rc.exe` 与 Windows GNU 交叉构建则通过 include 目录
找到同一份副本，含非 ASCII 字符的检出路径也不会进入资源脚本。release 构建要求资源
嵌入成功；debug 构建使用 `manifest_optional()`，只忽略 `NotAttempted`（例如交叉构建
找不到资源编译器），编译器实际报错时仍是 `Failed`。原生 MSVC 构建找不到 `rc.exe`
会返回 `Failed`，所以 debug 构建同样需要可用的资源编译器。

图标的设计源是 `docs-public/assets/duckweed-mark.svg`，同目录的 1024px PNG 是它的渲染稿。
改动图标后运行 `python3 scripts/build_icons.py` 重新生成 `.ico`（需要 macOS 的 `sips`），
生成结果随仓库提交，CI 不重新生成。裸 Mach-O/ELF 二进制没有图标槽位，所以 macOS 与
Linux 的 `target/release/duckweed` 不带图标。

Windows 的资源回归检查由 `scripts/verify_windows_resources.py` 完成，只在 Windows 上
运行，使用系统资源加载 API 与版本 API，不自行解析 PE，也不自行遍历 `VERSIONINFO`
结构；只读取仓库中的 `.ico` 作为期望值，不检查无关资源。它确认 exe 的图标组 1 包含
16、24、32、48、64、128、256 共七种 32 位图标，每个 `RT_ICON` 都与仓库中的 `.ico`
逐字节一致；版本取自
`cargo metadata --no-deps --locked --format-version 1`，并核对数值版本与
`FileVersion`、`ProductVersion` 字符串。也可以在 Windows 上对任意 `duckweed.exe`
单独运行该脚本。

## 发版

日常发版是自动的，由 `.github/workflows/release-train.yml` 驱动：

- `main` 上的 CI 通过后，`scripts/release-train.sh` 统计上一个 `v*` tag 以来合并的 PR 数
  （按 main 主线上的 merge commit 计，即 `--first-parent`）。达到 10 个时，机器人把
  `workspace.package.version` 的补丁位加一，刷新 `Cargo.lock` 与文档里的示例版本号，
  提交 `chore: release v<版本>`，打同名 tag，再把提交和 tag 一起原子推送，最后触发
  `release.yml` 生成 GitHub Release 与三平台二进制。
- 合并数不足 10 时只记录、不发布；如果 CI 运行期间 `main` 又有新提交，本次直接跳过，
  由新提交的 CI 运行接手，不会把版本提交推到旧提交之上。
- 机器人用 `GITHUB_TOKEN` 推送，所以版本提交不会再触发 CI，也不会再次触发本工作流。
- 需要立即发版（例如紧急修复）时用 `gh workflow run release-train.yml --ref main -f force=true`；
  只演练、不改动仓库时加 `-f dry_run=true`。本地也可以直接看当前状态：

  ```bash
  bash scripts/release-train.sh plan
  ```

- 计数口径是 merge commit；如果合并方式改成 squash 或 rebase，计数会停住，需要同步调整
  `scripts/release-train.sh`。
- 计数与守卫逻辑有独立回归测试：`bash scripts/test-release-train.sh`（CI 在 Linux 上会跑）。
- 发版只改 `Cargo.toml` 的 `workspace.package.version`：`duckweed --version` 与启动画面
  「浮萍」后面的版本号都读这个值，不需要再改别处。tag 必须写成 `v<该版本>`，`release.yml`
  会先核对，不一致直接失败；手工打 tag 发版仍然可用。
- `release.yml` 失败时（例如构建机问题）可以按 tag 重跑，不用改版本：
  `gh workflow run release.yml --ref main -f tag=v<版本>`。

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
crates/harness-llm      AGPL  三种 wire format 的流式客户端
crates/duckweed-core    AGPL  引擎：agent 循环、会话运行时、权限、技能、子代理、后台任务、
                              Hooks、插件、记忆、项目信任、MCP 客户端（配置、JSON-RPC、
                              stdio / Streamable HTTP 传输、OAuth、服务器注册表）
crates/duckweed-cli     AGPL  终端前端（二进制 duckweed）：全屏 TUI 与 --plain 行式模式
  └ src/tui                   全屏 TUI
  └ src/markdown              终端 Markdown 渲染
  └ assets                    Windows 可执行文件图标（duckweed.ico）
  └ build.rs                  编译时把图标与版本信息写进 Windows exe
scripts/                       本地 mock 服务与开发辅助
  ├ check-arch.sh              架构护栏脚本（CI 会跑）
  ├ release-train.sh           发版计数与版本号递增（release-train.yml 会跑）
  ├ test-release-train.sh      发版计数与守卫的回归测试（CI 会跑）
  ├ build_icons.py             由 PNG 生成 Windows 图标（需要 macOS）
  └ verify_windows_resources.py 校验 Windows exe 图标组与版本（Windows CI 会跑）
docs-public/                   使用、能力、协议、插件、开发与限制说明
  └ assets                     图标设计源文件（生成物不在这个目录）
```
