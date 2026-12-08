//! Duckweed interactive chat CLI.
//!
//! In a terminal the default is a full-screen TUI that asks for the endpoint
//! (provider/base URL/API key), fetches the model list, and lets you pick one
//! with the arrow keys. Use --plain (or pipe input) for a line-based REPL.

mod input;
mod markdown;
mod plain;
mod tui;

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};
use duckweed_core::config_file::StoredConfig;
use harness_llm::{ApiFormat, ClientConfig, ThinkingLevel};

#[derive(Copy, Clone, Debug, ValueEnum)]
enum ProviderArg {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
}

impl From<ProviderArg> for ApiFormat {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::OpenaiChat => ApiFormat::OpenAiChat,
            ProviderArg::OpenaiResponses => ApiFormat::OpenAiResponses,
            ProviderArg::Anthropic => ApiFormat::Anthropic,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "duckweed",
    version,
    about = "Duckweed interactive chat CLI (OpenAI Chat / OpenAI Responses / Anthropic)"
)]
struct Args {
    /// Wire format of the endpoint.
    #[arg(long, value_enum)]
    provider: Option<ProviderArg>,

    /// Base URL, e.g. https://api.openai.com/v1 or https://api.deepseek.com
    #[arg(long)]
    base_url: Option<String>,

    /// API key (fallback: OPENAI_API_KEY / ANTHROPIC_API_KEY).
    #[arg(long)]
    api_key: Option<String>,

    /// Model name. Omit it in the TUI to fetch and pick from the endpoint.
    #[arg(long)]
    model: Option<String>,

    /// Overrides the built-in red-team system prompt.
    #[arg(long)]
    system: Option<String>,

    /// Maximum output tokens (Anthropic requires it; defaults to 4096).
    #[arg(long)]
    max_tokens: Option<u32>,

    /// Use the plain line-based REPL instead of the full-screen TUI.
    #[arg(long)]
    plain: bool,
}

#[derive(Default)]
pub(crate) struct PartialConfig {
    pub api_format: Option<ApiFormat>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
    pub thinking: Option<ThinkingLevel>,
    /// Context window overrides keyed by exact model id.
    pub model_windows: std::collections::BTreeMap<String, u64>,
}

pub(crate) fn defaults(api_format: ApiFormat) -> (&'static str, &'static str) {
    match api_format {
        ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => {
            ("https://api.openai.com/v1", "gpt-4o-mini")
        }
        ApiFormat::Anthropic => ("https://api.anthropic.com", "claude-sonnet-4-5"),
    }
}

/// Render a duration for the UI: milliseconds below a second, seconds below a
/// minute, minutes and seconds above.
pub(crate) fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis} 毫秒")
    } else if millis < 60_000 {
        format!("{:.1} 秒", duration.as_secs_f64())
    } else {
        let seconds = duration.as_secs();
        format!("{} 分 {:02} 秒", seconds / 60, seconds % 60)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    // Read every startup limit once, before any UI starts: a malformed value
    // must fail here instead of silently changing a budget later.
    let limits = duckweed_core::app::services::Limits::from_env().map_err(anyhow::Error::msg)?;
    let stored = duckweed_core::config_file::load();
    let is_terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    if is_terminal && !args.plain {
        tui::run(merge_partial(&args, stored), limits).await
    } else {
        let model_windows = stored
            .as_ref()
            .map(|config| config.model_windows.clone())
            .unwrap_or_default();
        let config = resolve_plain(&args, is_terminal, stored.as_ref(), limits)?;
        plain::run(config, model_windows, limits).await
    }
}

fn stored_to_partial(config: StoredConfig) -> PartialConfig {
    if let Some(warning) = config.thinking_warning() {
        eprintln!("{warning}");
    }
    let thinking = config.thinking_level();
    PartialConfig {
        api_format: config.api_format(),
        base_url: Some(config.base_url),
        api_key: Some(config.api_key),
        model: Some(config.model),
        system: None,
        max_tokens: None,
        thinking: Some(thinking),
        model_windows: config.model_windows,
    }
}

fn merge_partial(args: &Args, stored: Option<StoredConfig>) -> PartialConfig {
    let stored = stored.map(stored_to_partial).unwrap_or_default();
    let stored_format = stored.api_format;
    let api_format = args.provider.map(ApiFormat::from).or(stored_format);
    // Only reuse stored credentials/model when the wire format still matches.
    let stored = if stored_format == api_format {
        stored
    } else {
        PartialConfig::default()
    };
    let base_url = args
        .base_url
        .clone()
        .or_else(|| api_format.and_then(env_base))
        .or(stored.base_url);
    let api_key = args
        .api_key
        .clone()
        .or_else(|| api_format.and_then(env_key))
        .or(stored.api_key);
    let model = args
        .model
        .clone()
        .or_else(|| api_format.and_then(env_model))
        .or(stored.model);
    PartialConfig {
        api_format,
        base_url,
        api_key,
        model,
        system: args.system.clone(),
        max_tokens: args.max_tokens,
        thinking: stored.thinking.or(Some(ThinkingLevel::Off)),
        model_windows: stored.model_windows,
    }
}

fn resolve_plain(
    args: &Args,
    interactive: bool,
    stored: Option<&StoredConfig>,
    limits: duckweed_core::app::services::Limits,
) -> Result<ClientConfig> {
    let stored_format = stored.and_then(StoredConfig::api_format);
    let api_format = match args.provider {
        Some(provider) => ApiFormat::from(provider),
        None if stored_format.is_some() => stored_format.expect("checked"),
        None if interactive => prompt_provider()?,
        None => bail!(
            "缺少 --provider。可选值：openai-chat、openai-responses、anthropic（非交互模式下必须显式传入）"
        ),
    };
    let (default_base, default_model) = defaults(api_format);
    let stored = stored.filter(|config| config.api_format() == Some(api_format));

    let base_url = match args
        .base_url
        .clone()
        .or_else(|| env_base(api_format))
        .or_else(|| stored.map(|config| config.base_url.clone()))
    {
        Some(base_url) => base_url,
        None if interactive => prompt_with_default("Base URL", default_base)?,
        None => bail!("缺少 --base-url（例如 https://api.openai.com/v1）"),
    };

    let model = match args
        .model
        .clone()
        .or_else(|| env_model(api_format))
        .or_else(|| stored.map(|config| config.model.clone()))
    {
        Some(model) => model,
        None if interactive => prompt_with_default("Model", default_model)?,
        None => bail!("缺少 --model（非交互模式下必须显式传入）"),
    };

    let api_key = match args
        .api_key
        .clone()
        .or_else(|| env_key(api_format))
        .or_else(|| stored.map(|config| config.api_key.clone()))
    {
        Some(key) if !key.trim().is_empty() => key,
        _ if interactive => prompt_api_key()?,
        _ => bail!("缺少 --api-key（或设置 OPENAI_API_KEY / ANTHROPIC_API_KEY）"),
    };
    if api_key.trim().is_empty() {
        bail!("API key 不能为空");
    }

    // Plain chat has no tools, so the prompt is rendered in chat-only form; the
    // TUI renders its own mode-aware version.
    let system = args.system.clone().or_else(|| {
        let workspace = std::env::current_dir().ok()?;
        Some(duckweed_core::prompt::system_prompt(
            &duckweed_core::prompt::PromptContext {
                workspace: &workspace,
                mode: duckweed_core::permissions::PermissionMode::Manual,
                tools: false,
                windows: cfg!(windows),
                max_subagents: limits.max_subagents,
            },
        ))
    });
    Ok(ClientConfig {
        api_format,
        base_url,
        api_key,
        model,
        system,
        max_tokens: args.max_tokens,
        thinking: stored
            .map(|config| config.thinking_level())
            .unwrap_or_default(),
        tools: Vec::new(),
    })
}

fn env_base(api_format: ApiFormat) -> Option<String> {
    env_value(match api_format {
        ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => "OPENAI_BASE_URL",
        ApiFormat::Anthropic => "ANTHROPIC_BASE_URL",
    })
}

fn env_model(api_format: ApiFormat) -> Option<String> {
    env_value(match api_format {
        ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => "OPENAI_MODEL",
        ApiFormat::Anthropic => "ANTHROPIC_MODEL",
    })
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn env_key(api_format: ApiFormat) -> Option<String> {
    match api_format {
        ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => std::env::var("OPENAI_API_KEY").ok(),
        ApiFormat::Anthropic => std::env::var("ANTHROPIC_API_KEY").ok(),
    }
}

fn prompt_provider() -> Result<ApiFormat> {
    println!("选择 API 端点格式：");
    println!("  1) OpenAI Chat Completions");
    println!("  2) OpenAI Responses");
    println!("  3) Anthropic Messages");
    loop {
        let input = read_line("请输入 1/2/3 [1]: ")?;
        match input.as_str() {
            "" | "1" => return Ok(ApiFormat::OpenAiChat),
            "2" => return Ok(ApiFormat::OpenAiResponses),
            "3" => return Ok(ApiFormat::Anthropic),
            _ => println!("无效输入，请重试。"),
        }
    }
}

fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let input = line.trim();
    Ok(if input.is_empty() {
        default.to_string()
    } else {
        input.to_string()
    })
}

fn prompt_api_key() -> Result<String> {
    println!("提示：API Key 输入会显示在终端。更安全的方式是用 --api-key 或环境变量。");
    let key = read_line("API Key: ")?;
    Ok(key.trim().to_string())
}

fn read_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        bail!("输入已关闭");
    }
    Ok(line.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_in_chinese_units() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0 毫秒");
        assert_eq!(format_duration(Duration::from_millis(850)), "850 毫秒");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.5 秒");
        assert_eq!(format_duration(Duration::from_secs(59)), "59.0 秒");
        assert_eq!(format_duration(Duration::from_secs(65)), "1 分 05 秒");
        assert_eq!(format_duration(Duration::from_secs(600)), "10 分 00 秒");
    }
}
