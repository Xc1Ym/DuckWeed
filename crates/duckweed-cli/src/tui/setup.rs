//! First-run endpoint setup wizard: protocol, provider, base URL, API key and
//! model selection, plus the provider presets and the `/model` re-entry.

use super::*;

use super::panels::{
    draw_selection_panel, place_cursor, render_input_with_placeholder,
    render_secret_input_with_placeholder,
};

/// Built-in endpoint presets shown on first run.
///
/// Only officially documented protocol/base-url combinations are listed.
pub(super) struct Preset {
    pub(super) name: &'static str,
    pub(super) hint: &'static str,
    pub(super) format: ApiFormat,
    pub(super) base_url: &'static str,
    /// Separate base for model listing when it differs from the chat base.
    pub(super) models_url: Option<&'static str>,
    /// Wire format used to list models (defaults to the chat format).
    pub(super) models_format: Option<ApiFormat>,
}

pub(super) const PRESETS: &[Preset] = &[
    Preset {
        name: "DeepSeek（OpenAI Chat）",
        hint: "官方 OpenAI 兼容 · api.deepseek.com",
        format: ApiFormat::OpenAiChat,
        base_url: "https://api.deepseek.com",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "DeepSeek（OpenAI Responses）",
        hint: "官方 Responses · api.deepseek.com",
        format: ApiFormat::OpenAiResponses,
        base_url: "https://api.deepseek.com",
        models_url: Some("https://api.deepseek.com/v1"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "DeepSeek（Anthropic）",
        hint: "官方 Anthropic 兼容 · /anthropic",
        format: ApiFormat::Anthropic,
        base_url: "https://api.deepseek.com/anthropic",
        models_url: Some("https://api.deepseek.com/v1"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "智谱 API（OpenAI Chat）",
        hint: "标准 API · /api/paas/v4",
        format: ApiFormat::OpenAiChat,
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "智谱 API（OpenAI Responses）",
        hint: "标准 API · /api/v1",
        format: ApiFormat::OpenAiResponses,
        base_url: "https://open.bigmodel.cn/api/v1",
        models_url: Some("https://open.bigmodel.cn/api/paas/v4"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "智谱 API（Anthropic）",
        hint: "标准 API · /api/anthropic",
        format: ApiFormat::Anthropic,
        base_url: "https://open.bigmodel.cn/api/anthropic",
        models_url: Some("https://open.bigmodel.cn/api/paas/v4"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "智谱 Coding Plan（OpenAI Chat）",
        hint: "Coding Plan · /api/coding/paas/v4",
        format: ApiFormat::OpenAiChat,
        base_url: "https://open.bigmodel.cn/api/coding/paas/v4",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "智谱 Coding Plan（OpenAI Responses）",
        hint: "Coding Plan · /api/v1",
        format: ApiFormat::OpenAiResponses,
        base_url: "https://open.bigmodel.cn/api/v1",
        models_url: Some("https://open.bigmodel.cn/api/coding/paas/v4"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "智谱 Coding Plan（Anthropic）",
        hint: "Coding Plan · /api/anthropic",
        format: ApiFormat::Anthropic,
        base_url: "https://open.bigmodel.cn/api/anthropic",
        models_url: Some("https://open.bigmodel.cn/api/coding/paas/v4"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "OpenCode Zen（OpenAI Chat）",
        hint: "Zen · /inference/openai/v1",
        format: ApiFormat::OpenAiChat,
        base_url: "https://opencode.ai/inference/openai/v1",
        models_url: Some("https://opencode.ai/inference/v1"),
        models_format: None,
    },
    Preset {
        name: "OpenCode Zen（Anthropic）",
        hint: "Zen · /inference/anthropic",
        format: ApiFormat::Anthropic,
        base_url: "https://opencode.ai/inference/anthropic",
        models_url: Some("https://opencode.ai/inference/v1"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "OpenCode Go（OpenAI Chat）",
        hint: "Go 套餐 · /inference/go/openai/v1",
        format: ApiFormat::OpenAiChat,
        base_url: "https://opencode.ai/inference/go/openai/v1",
        models_url: Some("https://opencode.ai/inference/go/v1"),
        models_format: None,
    },
    Preset {
        name: "OpenCode Go（Anthropic）",
        hint: "Go 套餐 · /inference/go/anthropic",
        format: ApiFormat::Anthropic,
        base_url: "https://opencode.ai/inference/go/anthropic",
        models_url: Some("https://opencode.ai/inference/go/v1"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
    Preset {
        name: "OpenAI（OpenAI Chat）",
        hint: "官方 · api.openai.com/v1",
        format: ApiFormat::OpenAiChat,
        base_url: "https://api.openai.com/v1",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "OpenAI（OpenAI Responses）",
        hint: "官方 · api.openai.com/v1",
        format: ApiFormat::OpenAiResponses,
        base_url: "https://api.openai.com/v1",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "Anthropic",
        hint: "官方 · api.anthropic.com",
        format: ApiFormat::Anthropic,
        base_url: "https://api.anthropic.com",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "Kimi（OpenAI Chat）",
        hint: "月之暗面 · api.moonshot.cn/v1",
        format: ApiFormat::OpenAiChat,
        base_url: "https://api.moonshot.cn/v1",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "Kimi（OpenAI Responses）",
        hint: "月之暗面 · api.moonshot.cn/v1",
        format: ApiFormat::OpenAiResponses,
        base_url: "https://api.moonshot.cn/v1",
        models_url: None,
        models_format: None,
    },
    Preset {
        name: "Kimi（Anthropic）",
        hint: "月之暗面 · api.moonshot.cn/anthropic",
        format: ApiFormat::Anthropic,
        base_url: "https://api.moonshot.cn/anthropic",
        models_url: Some("https://api.moonshot.cn/v1"),
        models_format: Some(ApiFormat::OpenAiChat),
    },
];

pub(super) fn protocol_label(format: ApiFormat) -> &'static str {
    match format {
        ApiFormat::OpenAiChat => "OpenAI Chat Completions",
        ApiFormat::OpenAiResponses => "OpenAI Responses",
        ApiFormat::Anthropic => "Anthropic Messages",
    }
}

pub(super) fn protocol_short(format: ApiFormat) -> &'static str {
    match format {
        ApiFormat::OpenAiChat => "OpenAI Chat",
        ApiFormat::OpenAiResponses => "OpenAI Responses",
        ApiFormat::Anthropic => "Anthropic",
    }
}

pub(super) fn companies_for(format: ApiFormat) -> Vec<usize> {
    PRESETS
        .iter()
        .enumerate()
        .filter(|(_, preset)| preset.format == format)
        .map(|(index, _)| index)
        .collect()
}

impl SetupState {
    /// The text field the current step edits, if this step has one.
    ///
    /// Typing, click-to-place-cursor and paste all resolve the field here, so a
    /// new input step cannot make one of them disagree about which buffer is
    /// behind the cursor. Steps that only pick rows have no field.
    pub(super) fn active_input(&mut self) -> Option<&mut InputState> {
        match self.step {
            SetupStep::BaseUrl => Some(&mut self.base_url),
            SetupStep::ApiKey => Some(&mut self.api_key),
            SetupStep::ManualModel => Some(&mut self.manual_model),
            _ => None,
        }
    }
}

impl App {
    /// Ask for a trust decision once, or explain a remembered one.
    pub(super) fn announce_extension_state(&mut self) {
        let trust = self.services().trust.get();
        if trust.needs_prompt() {
            self.start_trust_prompt();
        } else if !trust.trusted() && trust.needs_trust() {
            self.push_system(format!(
                "项目级配置未加载（{}）— 输入 /trust 查看并启用",
                trust.resources().join("、")
            ));
        }
        let plugins = self.services().plugins.get();
        for warning in plugins.warnings().iter().take(5) {
            self.push_system(format!("插件：{warning}"));
        }
    }

    pub(super) fn activate_values(
        &mut self,
        provider: ApiFormat,
        base_url: String,
        api_key: String,
        model: String,
        keep_chat: bool,
    ) -> Result<()> {
        let saved_base = base_url.clone();
        let saved_key = api_key.clone();
        let saved_model = model.clone();
        let config = ClientConfig {
            api_format: provider,
            base_url,
            api_key,
            model: model.clone(),
            system: Some(self.effective_system()),
            max_tokens: self.max_tokens,
            thinking: self.thinking,
            tools: self.tool_definitions(),
        };
        let client = LlmClient::new(config).context("build LLM client")?;
        self.session.set_client(client);
        self.model = model;
        #[cfg(not(test))]
        let _ = duckweed_core::config_file::save(
            &StoredConfig::new(provider, saved_base, saved_key, saved_model, self.thinking)
                .with_model_windows(self.model_windows.clone())
                .with_search(self.services().search.get().to_stored()),
        );
        #[cfg(test)]
        let _ = (saved_base, saved_key, saved_model);
        if !keep_chat {
            self.messages = Vec::new();
            self.session.clear();
            self.input.clear();
        }
        Ok(())
    }

    pub(super) fn activate_from_setup(&mut self, model: String) -> Result<()> {
        let Some(setup) = self.setup.take() else {
            return Ok(());
        };
        let provider = setup.provider.unwrap_or(ApiFormat::OpenAiChat);
        let keep_chat = setup.from_chat;
        let base_url = setup.base_url.text().trim().to_string();
        let api_key = setup.api_key.text().trim().to_string();
        match self.activate_values(provider, base_url, api_key, model.clone(), keep_chat) {
            Ok(()) => {
                if keep_chat {
                    self.push_system(format!("已切换模型：{model}"));
                }
                Ok(())
            }
            Err(error) => {
                let mut setup = setup;
                setup.step = SetupStep::ModelError;
                setup.error = Some(error.to_string());
                self.setup = Some(setup);
                Ok(())
            }
        }
    }

    pub(super) fn start_fetch(&mut self, tx: &mpsc::Sender<AppMsg>) {
        let system = Some(self.effective_system());
        let max_tokens = self.max_tokens;
        let thinking = self.thinking;
        let Some(setup) = self.setup.as_mut() else {
            return;
        };
        let Some(provider) = setup.provider else {
            return;
        };
        let base_url = setup.base_url.text().trim().to_string();
        let api_key = setup.api_key.text().trim().to_string();
        if base_url.is_empty() || api_key.is_empty() {
            setup.error = Some("Base URL 和 API Key 不能为空".into());
            return;
        }
        let preset = setup.preset_index.and_then(|index| PRESETS.get(index));
        let fetch_base = preset
            .and_then(|preset| preset.models_url)
            .unwrap_or(&base_url)
            .to_string();
        let fetch_format = preset
            .and_then(|preset| preset.models_format)
            .unwrap_or(provider);
        setup.step = SetupStep::Fetching;
        setup.error = None;
        let config = ClientConfig {
            api_format: fetch_format,
            base_url: fetch_base,
            api_key,
            model: String::new(),
            system,
            max_tokens,
            thinking,
            tools: Vec::new(),
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let result = match LlmClient::new(config) {
                Ok(client) => client
                    .list_models()
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = tx.send(AppMsg::Models(result)).await;
        });
    }

    pub(super) fn on_models(&mut self, result: Result<Vec<String>, String>) {
        let Some(setup) = self.setup.as_mut() else {
            return;
        };
        match result {
            Ok(mut models) => {
                models.sort();
                models.dedup();
                if models.is_empty() {
                    setup.step = SetupStep::ModelError;
                    setup.error = Some("端点没有返回可用的模型列表".into());
                } else {
                    setup.models = models;
                    setup.model_index = 0;
                    setup.step = SetupStep::Model;
                    setup.error = None;
                }
            }
            Err(error) => {
                setup.step = SetupStep::ModelError;
                setup.error = Some(error);
            }
        }
    }

    pub(super) fn setup_scroll(&mut self, delta: isize) {
        let Some(setup) = self.setup.as_mut() else {
            return;
        };
        match setup.step {
            SetupStep::Protocol => {
                setup.protocol_index = step_index(setup.protocol_index, delta, PROTOCOLS.len());
            }
            SetupStep::Company => {
                let count = setup
                    .provider
                    .map(companies_for)
                    .map(|companies| companies.len())
                    .unwrap_or(0)
                    + 1;
                setup.company_index = step_index(setup.company_index, delta, count);
            }
            SetupStep::Model => {
                let len = setup.models.len();
                if len > 0 {
                    setup.model_index = step_index(setup.model_index, delta, len);
                }
            }
            _ => {}
        }
    }

    pub(super) fn edit_setup_input(&mut self, key: KeyEvent) {
        let Some(setup) = self.setup.as_mut() else {
            return;
        };
        if let Some(input) = setup.active_input() {
            edit_input(input, key);
        }
    }

    pub(super) fn open_model_picker(&mut self, tx: &mpsc::Sender<AppMsg>) {
        let Some(client) = self.session.client() else {
            return;
        };
        let config = client.config().clone();
        let preset_index = PRESETS
            .iter()
            .position(|preset| preset.base_url == config.base_url);
        let mut base_url = InputState::new();
        base_url.set_text(&config.base_url);
        let mut api_key = InputState::new();
        api_key.set_text(&config.api_key);
        self.setup = Some(SetupState {
            step: SetupStep::Fetching,
            protocol_index: protocol_index(config.api_format),
            provider: Some(config.api_format),
            company_index: 0,
            base_url,
            api_key,
            manual_model: InputState::new(),
            models: Vec::new(),
            model_index: 0,
            error: None,
            from_chat: true,
            preset_index,
        });
        self.start_fetch(tx);
    }

    pub(super) fn draw_setup_palette(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(area);
        let message_area = chunks[0];
        let input_area = chunks[1];

        let guidance = self.render_setup_palette_guidance(message_area.width as usize);
        frame.render_widget(Paragraph::new(guidance), message_area);

        let current = self.setup_current_label().unwrap_or_default();
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("当前：{current}"),
                Style::default().fg(Color::DarkGray),
            )))
            .block(Block::default().borders(Borders::ALL).title(" 选择 ")),
            input_area,
        );

        if let Some((title, items, selected)) = self.setup_palette_items() {
            let len = items.len();
            let title = format!("{title}（↑/↓ 选择 · Enter 确认）");
            if let Some((area, start)) =
                draw_selection_panel(frame, message_area, input_area, &title, &items, selected)
            {
                self.mouse_list = Some(MouseListHit {
                    area,
                    start,
                    len,
                    kind: MouseListKind::Setup,
                });
            }
        }
        frame.render_widget(Paragraph::new(self.render_setup_status()), chunks[2]);
    }

    pub(super) fn setup_palette_items(&self) -> Option<PaletteItems> {
        let setup = self.setup.as_ref()?;
        match setup.step {
            SetupStep::Protocol => {
                let items = PROTOCOLS
                    .iter()
                    .map(|format| {
                        (
                            protocol_short(*format).to_string(),
                            protocol_label(*format).to_string(),
                        )
                    })
                    .collect();
                Some(("选择端点".to_string(), items, setup.protocol_index))
            }
            SetupStep::Company => {
                let format = setup.provider.unwrap_or(ApiFormat::OpenAiChat);
                let mut items: Vec<(String, String)> = companies_for(format)
                    .iter()
                    .map(|index| {
                        let preset = &PRESETS[*index];
                        (preset.name.to_string(), preset.hint.to_string())
                    })
                    .collect();
                items.push((
                    "自定义 Base URL…".to_string(),
                    "手动输入任意兼容端点".to_string(),
                ));
                Some((
                    format!("{} · 大模型公司", protocol_short(format)),
                    items,
                    setup.company_index,
                ))
            }
            SetupStep::Model => {
                let items = setup
                    .models
                    .iter()
                    .map(|model| (model.clone(), String::new()))
                    .collect();
                Some(("选择模型".to_string(), items, setup.model_index))
            }
            _ => None,
        }
    }

    pub(super) fn render_setup_palette_guidance(&self, width: usize) -> Vec<Line<'static>> {
        let Some(setup) = self.setup.as_ref() else {
            return Vec::new();
        };
        let mut lines: Vec<Line<'static>> = Vec::new();
        let title = match setup.step {
            SetupStep::Protocol => "选择端点（API 协议）",
            SetupStep::Company => "选择大模型公司",
            SetupStep::Model => "选择模型",
            _ => "设置",
        };
        lines.push(Line::from(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        let description = match setup.step {
            SetupStep::Protocol => {
                "先选择接入协议，再选择模型公司；选自定义会进入 Base URL 输入。".to_string()
            }
            SetupStep::Company => format!(
                "当前协议：{}",
                protocol_label(setup.provider.unwrap_or(ApiFormat::OpenAiChat))
            ),
            SetupStep::Model => format!(
                "共 {} 个模型，列表来自远端 /models 接口",
                setup.models.len()
            ),
            _ => String::new(),
        };
        for line in wrap_text(&description, width.saturating_sub(2).max(10)) {
            lines.push(Line::from(Span::styled(
                line,
                Style::default().fg(Color::DarkGray),
            )));
        }
        if let Some(error) = &setup.error {
            lines.push(Line::from(""));
            for line in wrap_text(error, width.saturating_sub(2).max(10)) {
                lines.push(Line::from(Span::styled(
                    line,
                    Style::default().fg(Color::Red),
                )));
            }
        }
        lines
    }

    pub(super) fn draw_setup(&mut self, frame: &mut Frame) {
        let Some(setup) = self.setup.as_ref() else {
            return;
        };
        let has_input = matches!(
            setup.step,
            SetupStep::BaseUrl | SetupStep::ApiKey | SetupStep::ManualModel
        );
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(if has_input {
                vec![
                    Constraint::Min(3),
                    Constraint::Length(3),
                    Constraint::Length(1),
                ]
            } else {
                vec![
                    Constraint::Min(3),
                    Constraint::Length(0),
                    Constraint::Length(1),
                ]
            })
            .split(area);

        let content = self.render_setup(area.width as usize);
        frame.render_widget(Paragraph::new(content), chunks[0]);

        if has_input {
            let input_width = chunks[1].width.saturating_sub(4) as usize;
            self.mouse_input = Some(chunks[1]);
            let block = Block::default().borders(Borders::ALL).title(" 输入 ");
            let (line, cursor_offset) = match setup.step {
                SetupStep::BaseUrl => render_input_with_placeholder(
                    &setup.base_url,
                    input_width,
                    defaults(setup.provider.unwrap_or(ApiFormat::OpenAiChat)).0,
                ),
                SetupStep::ApiKey => render_secret_input_with_placeholder(
                    &setup.api_key,
                    input_width,
                    "输入 API Key（显示为 *）",
                ),
                SetupStep::ManualModel => render_input_with_placeholder(
                    &setup.manual_model,
                    input_width,
                    "输入模型 ID，例如 gpt-4o-mini",
                ),
                _ => (Line::from(""), 0),
            };
            frame.render_widget(Paragraph::new(line).block(block), chunks[1]);
            place_cursor(frame, chunks[1], cursor_offset);
        }
        frame.render_widget(Paragraph::new(self.render_setup_status()), chunks[2]);
    }

    pub(super) fn render_setup(&self, width: usize) -> Vec<Line<'static>> {
        let Some(setup) = self.setup.as_ref() else {
            return Vec::new();
        };
        let mut lines: Vec<Line<'static>> = Vec::new();
        let title = match setup.step {
            SetupStep::Protocol => "选择端点",
            SetupStep::Company => "选择大模型公司",
            SetupStep::BaseUrl => "输入 Base URL",
            SetupStep::ApiKey => "输入 API Key",
            SetupStep::Fetching => "正在获取模型列表",
            SetupStep::Model => "选择模型",
            SetupStep::ModelError => "获取模型列表失败",
            SetupStep::ManualModel => "手动输入模型 ID",
        };
        lines.push(Line::from(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));

        match setup.step {
            SetupStep::Protocol | SetupStep::Company => {}
            SetupStep::BaseUrl => {
                let label = protocol_label(setup.provider.unwrap_or(ApiFormat::OpenAiChat));
                lines.push(Line::from(Span::styled(
                    format!("API 格式：{label}（已在上一步选定）"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "灰色文字为默认值：直接 Enter 使用，输入则替换",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            SetupStep::ApiKey => {
                lines.push(Line::from(
                    "输入会以 * 显示。Enter 确认后，会从该端点拉取支持的模型列表。",
                ));
            }
            SetupStep::Fetching => {
                let dot = ".".repeat((self.spin % 3 + 1) as usize);
                lines.push(Line::from(Span::styled(
                    format!("请稍候{dot}"),
                    Style::default().fg(Color::Yellow),
                )));
            }
            SetupStep::Model => {
                let visible = 14usize;
                let len = setup.models.len();
                let start = if len <= visible {
                    0
                } else {
                    setup
                        .model_index
                        .saturating_sub(visible / 2)
                        .min(len - visible)
                };
                for index in start..(start + visible).min(len) {
                    let selected = index == setup.model_index;
                    let style = if selected {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Green)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(Span::styled(
                        format!("  {}  ", setup.models[index]),
                        style,
                    )));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(format!(
                    "共 {} 个模型 · M 手动输入 · R 重新获取",
                    len
                )));
            }
            SetupStep::ModelError => {
                if let Some(error) = &setup.error {
                    for line in wrap_text(error, width.saturating_sub(4).max(10)) {
                        lines.push(Line::from(Span::styled(
                            format!("  {line}"),
                            Style::default().fg(Color::Red),
                        )));
                    }
                }
                lines.push(Line::from(""));
                lines.push(Line::from(
                    "R 重新获取 · M 手动输入模型 ID · 连按两次 Ctrl-D 退出",
                ));
                lines.push(Line::from(
                    "提示：若 400/404，确认 Base URL 是否已带 /v1（例如 https://host/zen/go/v1）",
                ));
            }
            SetupStep::ManualModel => {
                lines.push(Line::from("输入端点支持的模型 ID，例如 deepseek-chat"));
            }
        }

        if !matches!(setup.step, SetupStep::ModelError) {
            if let Some(error) = &setup.error {
                lines.push(Line::from(""));
                for line in wrap_text(error, width.saturating_sub(4).max(10)) {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(Color::Red),
                    )));
                }
            }
        }
        lines
    }

    pub(super) fn render_setup_status(&self) -> Line<'static> {
        let setup = self.setup.as_ref();
        let from_chat = setup.map(|setup| setup.from_chat).unwrap_or(false);
        let step = setup.map(|setup| setup.step).unwrap_or(SetupStep::BaseUrl);
        let hints = match step {
            SetupStep::Protocol => {
                if from_chat {
                    "↑/↓ 选择端点 · Enter 确认 · Esc 取消 · 连按两次 Ctrl-D 退出".to_string()
                } else {
                    "↑/↓ 选择端点 · Enter 确认 · Esc 退出 · 连按两次 Ctrl-D 退出".to_string()
                }
            }
            SetupStep::Company => {
                "↑/↓ 选择公司 · Enter 确认 · Esc 返回上一层 · 连按两次 Ctrl-D 退出".to_string()
            }
            SetupStep::BaseUrl => {
                "Enter 确认（留空用默认值） · Esc 返回 · 连按两次 Ctrl-D 退出".to_string()
            }
            SetupStep::ApiKey => "Enter 确认 · Esc 返回 · 连按两次 Ctrl-D 退出".to_string(),
            SetupStep::Fetching => {
                if from_chat {
                    "正在请求模型列表 · Esc 取消 · 连按两次 Ctrl-D 退出".to_string()
                } else {
                    "正在请求模型列表 · Esc 退出 · 连按两次 Ctrl-D 退出".to_string()
                }
            }
            SetupStep::Model => {
                if from_chat {
                    "↑/↓ 选择 · Enter 确认 · M 手动 · R 重试 · Esc 取消".to_string()
                } else {
                    "↑/↓ 选择 · Enter 确认 · M 手动 · R 重试 · 连按两次 Ctrl-D 退出".to_string()
                }
            }
            SetupStep::ModelError => {
                if from_chat {
                    "R 重试 · M 手动输入 · Esc 取消 · 连按两次 Ctrl-D 退出".to_string()
                } else {
                    "R 重试 · M 手动输入 · 连按两次 Ctrl-D 退出".to_string()
                }
            }
            SetupStep::ManualModel => "Enter 确认 · 连按两次 Ctrl-D 退出".to_string(),
        };
        Line::from(Span::styled(hints, Style::default().fg(Color::DarkGray)))
    }

    /// Leave the setup flow for the chat it was opened from. Returns false
    /// when there is no chat to return to (the first-run wizard, or a flow
    /// that has no client yet).
    fn return_to_chat(&mut self) -> bool {
        let from_chat = self.setup.as_ref().is_some_and(|setup| setup.from_chat);
        if from_chat && self.session.has_client() {
            self.setup = None;
            self.auto_scroll = true;
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_setup(&mut self) {
        let _ = self.return_to_chat();
    }

    /// Esc on a setup page with no previous wizard page: return to the chat
    /// when the flow came from there, otherwise this is the first-run wizard
    /// and the only way to cancel it is to quit startup.
    pub(super) fn leave_setup(&mut self) {
        if !self.return_to_chat() {
            self.quit = true;
        }
    }

    pub(super) fn setup_current_label(&self) -> Option<String> {
        let (_, items, selected) = self.setup_palette_items()?;
        items.get(selected).map(|(name, _)| name.clone())
    }

    pub(super) fn open_provider_setup(&mut self) {
        let protocol = self
            .session
            .client()
            .map(|client| protocol_index(client.config().api_format))
            .unwrap_or(0);
        self.setup = Some(SetupState {
            step: SetupStep::Protocol,
            protocol_index: protocol,
            provider: None,
            company_index: 0,
            preset_index: None,
            base_url: InputState::new(),
            api_key: InputState::new(),
            manual_model: InputState::new(),
            models: Vec::new(),
            model_index: 0,
            error: None,
            from_chat: true,
        });
    }
}
