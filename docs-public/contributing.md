# 贡献指南

Duckweed 欢迎 issue 和 PR。无论你是人还是 AI 助手，动手前请先读完这一页；提交即表示你愿意遵守下面的约定。

## 提交 Issue

- 先搜一下已有 issue，避免重复。
- Bug 报告请写清：`duckweed --version` 的版本、操作系统与终端（例如 macOS 15 + iTerm2）、复现步骤、期望结果、实际结果；有报错时贴最小可复现的日志。
- 功能建议写清使用场景和期望行为即可，不必先写代码。
- 贴日志前删掉 API Key、Cookie、内网地址、个人路径等敏感信息，不要上传完整的 `~/.duckweed/` 目录。
- 涉及安全漏洞时，不要在公开 issue 里贴可利用细节；先开一个不含细节的 issue 说明情况，维护者会联系你。

## 提交 PR

较大的改动（新增工具、协议、公共接口调整）建议先开 issue 对齐方案，再动手。

1. Fork 后新建分支，分支名用 `feat/…`、`fix/…`、`docs/…`、`test/…`、`chore/…`。
2. 一个 PR 只做一件事，不要夹带无关的重构或格式化。
3. 提交前跑通以下检查（与 CI 相同）：

   ```bash
   cargo fmt --all --check
   cargo clippy --all-targets --locked -- -D warnings
   cargo test --all --locked
   bash scripts/check-arch.sh
   ```

4. 行为变更必须带测试；配置、命令、端点或限制有变化时同步更新文档。
5. 提交信息用英文祈使句，并带类型前缀，例如 `feat: add …`、`fix: …`、`docs: …`。
6. PR 描述写清三件事：改了什么、为什么改、怎么验证的，并贴上检查结果。

## 代码约定

- 依赖方向单向：`duckweed-cli` → `duckweed-core` → `harness-llm`；引擎不依赖前端，前端不重复实现业务规则。
- 会话状态、权限判决、持久化都在 `duckweed-core`，终端界面只负责采集输入、渲染和回传选择。
- 工具的名称、风险等级和并发属性只在 `crates/duckweed-core/src/tools/registry.rs` 声明一次；权限限制必须在执行路径上强制，不能只靠提示词。
- 不新增进程级可变状态或隐式全局依赖，需要的服务显式注入。
- 生产代码不用裸 `unwrap()`；错误向上传递并补充上下文。
- 内部标识符与注释用英文，用户可见文案和文档用中文。
- 密钥、Token、私有地址不写进代码、测试、日志和提交信息；测试只用本地 mock 与无害数据。
- 新增依赖前先确认许可证与 AGPL-3.0 兼容（MIT / Apache-2.0 / BSD / ISC，以及 GPLv3 系）；GPL-2.0-only 等与 AGPL 不兼容的协议不能引入。
- 原创实现：参考公开文档和设计思想可以，不要复制其他项目的代码、提示词或文档原文。
- 执行类工具要限制超时与输出大小；删除等破坏性操作必须保留人工审批。

## 给 AI 助手的约定

除上面的规则外，AI 助手还需要遵守：

- 动手前先读本文件和 [docs-public/development.md](development.md)；方案不确定时先开 issue 说明思路。
- 只改与任务相关的内容，不要顺手重构、批量格式化或删除无关代码。
- 提交前真正跑完上面的检查并在 PR 里贴输出；没跑就明确说明没跑。
- 未经维护者明确授权，不要 commit、push、force push，也不要改动他人的分支。
- 不要凭记忆编造端点、字段或参数，按厂商官方文档实现，并在注释或 PR 里给出依据。
- 不要写入密钥、本机路径、内网地址；发现敏感信息应告知维护者，不要复制扩散。
- 涉及删除、重置或覆盖用户数据的操作，先核对目标再执行。

## 发布

发版由 CI 自动完成：`main` 上 CI 通过后，`release-train.yml` 每累计 10 个合并的 PR 就把
`workspace.package.version` 升一个补丁版本、打 `v<版本号>` 形式的 tag，`release.yml` 会构建
三平台二进制并生成 Release；需要立即发版时用
`gh workflow run release-train.yml --ref main -f force=true`。细节见 [docs-public/development.md](development.md)。

## 许可

本项目以 [AGPL-3.0-only](../LICENSE) 发布。提交前请确认你的代码可以按该协议发布。
