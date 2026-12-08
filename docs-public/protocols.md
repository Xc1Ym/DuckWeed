# 协议与思考强度

三种 wire format 的公共约定，面向需要自己接端点或排查协议差异的读者。
日常接入看 [README 的协议章节](../README.md#协议与模型接入) 即可。

## 客户端实现要点

- **统一事件流**：`TextDelta` / `Reasoning` / `ToolCall` / `Usage` / `Done`，上层不需要关心厂商差异；
- **SSE 解析**：增量解析，处理 CRLF、任意分片、多行 `data:` 与注释行；
- **URL 归一化**：裸主机自动补 `/v1`（OpenAI）或 `/v1/messages`（Anthropic），候选地址失败自动回退；
- **请求治理**：429/408/5xx 与网络错误重试、指数退避 + 抖动、`Retry-After`、客户端最小请求间隔，
  以及连接 / 读取 / 请求 / 生成四级超时（细节见 [features 的超时章节](features.md#超时重试与限流)）。

## 端点与 URL 规则

内置端点（只列官方文档明确支持的协议，已逐项核对）：

| 厂家 | OpenAI Chat | OpenAI Responses | Anthropic |
| --- | --- | --- | --- |
| DeepSeek | https://api.deepseek.com | https://api.deepseek.com | https://api.deepseek.com/anthropic |
| 智谱 API | https://open.bigmodel.cn/api/paas/v4 | https://open.bigmodel.cn/api/v1 | https://open.bigmodel.cn/api/anthropic |
| 智谱 Coding Plan | https://open.bigmodel.cn/api/coding/paas/v4 | https://open.bigmodel.cn/api/v1 | https://open.bigmodel.cn/api/anthropic |
| OpenCode Zen | https://opencode.ai/inference/openai/v1 | 不支持（只提供 Chat） | https://opencode.ai/inference/anthropic |
| OpenCode Go | https://opencode.ai/inference/go/openai/v1 | 不支持（只提供 Chat） | https://opencode.ai/inference/go/anthropic |
| OpenAI | https://api.openai.com/v1 | https://api.openai.com/v1 | 不支持 |
| Anthropic | 不支持 | 不支持 | https://api.anthropic.com |
| Kimi（月之暗面） | https://api.moonshot.cn/v1 | https://api.moonshot.cn/v1 | https://api.moonshot.cn/anthropic |

所有端点（包括智谱）都通过远端 models 接口拉取模型列表，不内置模型名；Responses / Anthropic 变体复用同厂 OpenAI Chat 基址的 models 接口列模型（DeepSeek 用 /v1，智谱用 /api/paas/v4 或 /api/coding/paas/v4，OpenCode 用 /inference/v1 或 /inference/go/v1，Kimi 用 /v1）。智谱 Coding Plan 端点按官方文档写入，但套餐额度仅限官方支持的指定工具，第三方客户端可能不可用。

所有 Base URL 都同时支持带 `/v1` 和不带 `/v1`：OpenAI Chat / Responses、Anthropic Messages、模型列表都会先按你填写的地址请求，失败后自动回退到另一种形式（例如 `{base}/v1/chat/completions` 与 `{base}/chat/completions`），所以填 `https://api.deepseek.com` 或 `https://api.deepseek.com/v1` 都可以。错误页会显示尝试过的 URL 和服务端返回的错误信息。

OpenCode Go 网关还要求请求携带稳定的 `x-opencode-session` 头和自有 User-Agent。Base URL 含 `opencode.ai` 时会自动生成并发送该会话头（每进程一个会话 ID），无需手动配置；其它网关可以用环境变量补充额外请求头：

```bash
DUCKWEED_EXTRA_HEADERS="X-Foo: bar; X-Baz: qux" ./target/release/duckweed
```

也可以直接用参数跳过某一步：只传 `--base-url` 和 `--api-key` 时，TUI 会自动识别提供商（域名含 `anthropic` 走 Anthropic，否则 OpenAI 兼容），直接进入模型列表选择；需要 OpenAI Responses 时显式加 `--provider openai-responses`。

## 思考强度

`/think` 的强度映射（按官方最新协议）：

| 档位 | 值 | OpenAI Chat | OpenAI Responses | Anthropic（4.7+/5.x） | Anthropic（≤4.6 老模型） |
| --- | --- | --- | --- | --- | --- |
| 关闭 | `off` | 不发 | 不发 | 不发 | 不发 |
| 低 | `low` | `reasoning_effort` | `reasoning.effort` | `output_config.effort` | `budget_tokens` 1024 |
| 中 | `medium` | 同上 | 同上 | 同上 | 4096 |
| 高 | `high` | 同上 | 同上 | 同上 | 8192 |
| 极高 | `xhigh` | 同上 | 同上 | 同上 | 16384 |
| 最高 | `max` | 同上 | 同上 | 同上 | 32768 |

- Anthropic 默认走 **adaptive thinking**：`thinking: {"type":"adaptive"}` + `output_config.effort`。`budget_tokens` 已被官方标记为 legacy，Claude 4.7 及以后会直接 400，因此只在老模型上作为回退使用。
- 开启思考时 Responses 会附带 `store: false`（无状态模式），靠返回的 `encrypted_content` 续传推理。
- ⚠️ Anthropic 用 `budget_tokens` 时会自动把 `max_tokens` 抬到 `budget + 1024`；但**极高/最高在 adaptive 模式下不会自动抬高 `max_tokens`**，输出被截断时请用 `--max-tokens` 调大。
- **自动降档**：端点拒绝了某个档位（返回 400 且错误信息指向 `reasoning_effort` / `effort` / `thinking` / `budget_tokens` / `adaptive`），会**自动退一档重试**，并在对话里插入一行提示（如「端点不支持「最高」思考强度，本次已自动降到「极高」」）；协议级的拒绝（例如老模型不认 adaptive）则直接跳到兼容写法（`thinking: {"type":"enabled","budget_tokens":…}`），不会逐档浪费请求。降档后会记住这个端点实际接受的档位：后续请求（包括每条消息重建客户端时）直接用它，不重复试错；换了 `/think` 档位、模型或端点才会重新探测。
- 自动降档不会改写你的 `/think` 设置，也不写会话文件；端点支持后改回来即可。兼容端点（OpenRouter 等）多数只认 `low`/`medium`/`high`，拒绝时会看到上面那行提示。

推理模型返回的思考内容不会丢弃：它随助手消息保存在对话与会话文件里，后续请求按协议原样回传（见下文「推理续传」）。

选定厂商和 API Key 之后不允许再退回修改：`/model` 的模型选择页按 `Esc` 只是取消本次切换、回到原对话；要换端点/厂商/Key 请用 `/provider`（会保留当前对话）。

中文输入法的候选/组合框会跟随输入框光标显示（修复了此前显示在终端右下角的问题）。

## 工具调用的 wire format

三种端点格式均支持工具调用：

| 端点 | 工具定义 | 工具调用 | 工具结果 |
| --- | --- | --- | --- |
| OpenAI Chat | `tools[].function` | `assistant.tool_calls` | `role: tool` + `tool_call_id` |
| OpenAI Responses | `tools[].type=function` | `function_call` item | `function_call_output` |
| Anthropic | `tools[].input_schema` | `tool_use` block | `tool_result` block |

## 推理续传

| 端点 | 解析 | 回传 |
| --- | --- | --- |
| OpenAI Chat | `delta.reasoning_content`（兼容 `reasoning` / `reasoning_text` 别名） | assistant 消息的 `reasoning_content` |
| Anthropic | `thinking_delta` + `signature_delta`、`redacted_thinking` | `thinking` block + `signature`；关闭思考时不回传 |
| OpenAI Responses | reasoning summary/text delta 与 reasoning item 的 `encrypted_content` | `reasoning` item（只有拿到 `encrypted_content` 时才回传） |

- 推理块按 wire format 标记：用 `/provider` 切换协议后，旧格式的块不会发给新端点，但仍保留在会话文件里；
- OpenAI Responses 在思考模式下请求 `store: false`（每次发送完整历史）；官方端点会在 reasoning item 里返回 `encrypted_content`，兼容端点不返回时只保留思考文本，无法回传；
- 旧版本保存的会话没有推理块：OpenAI Chat 在思考 + 工具模式下会补空 `reasoning_content` 占位，Anthropic 需要有效签名、无法补造，接 Claude 思考模式时请新建会话。

## 各协议的调用示例

> TUI 模式下 `--model` 可省略（启动时从端点拉取并选择）；`--plain` 或管道模式必须提供 `--model`。

### OpenAI Chat Completions

```bash
./target/release/duckweed \
  --provider openai-chat \
  --base-url https://api.openai.com/v1 \
  --api-key "$OPENAI_API_KEY" \
  --model gpt-4o-mini
```

### OpenAI Responses

```bash
./target/release/duckweed \
  --provider openai-responses \
  --base-url https://api.openai.com/v1 \
  --api-key "$OPENAI_API_KEY" \
  --model gpt-4o-mini
```

### Anthropic Messages

```bash
./target/release/duckweed \
  --provider anthropic \
  --base-url https://api.anthropic.com \
  --api-key "$ANTHROPIC_API_KEY" \
  --model claude-sonnet-4-5
```

### OpenAI 兼容端点（DeepSeek / GLM / Qwen / vLLM 等）

用 `openai-chat`，base URL 填服务商的 OpenAI 兼容地址（裸域名会补 `/v1`）：

```bash
./target/release/duckweed \
  --provider openai-chat \
  --base-url https://api.deepseek.com \
  --api-key "$DEEPSEEK_API_KEY" \
  --model deepseek-chat
```
