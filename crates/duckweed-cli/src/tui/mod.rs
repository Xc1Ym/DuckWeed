//! Full-screen interactive TUI: endpoint setup, model picker and chat.
//!
//! This module owns `App`, the top-level event loop, the drawing dispatch and
//! the small helpers shared by every TUI submodule.

use std::collections::BTreeMap;
use std::io;
use std::io::Write as _;
use std::panic;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures_util::{FutureExt, StreamExt};
use harness_llm::{ApiFormat, ClientConfig, LlmClient, Role, ThinkingLevel, TokenUsage, ToolCall};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::input::{wrap_text, InputState};
use crate::markdown;
use crate::{defaults, format_duration, PartialConfig};
use duckweed_core::app::session::{CompactReason, CompactionReport};
use duckweed_core::app::{SessionEvent, SessionRuntime};
use duckweed_core::compact;
#[cfg(not(test))]
use duckweed_core::config_file::StoredConfig;
use duckweed_core::mcp::{McpEvent, McpScope, Status as McpStatus};
use duckweed_core::permissions::{PermissionChoice, PermissionGate, PermissionMode};
use duckweed_core::session::{self, SessionData, SessionSummary, StoredMessage};

mod chat;
mod commands;
mod keys;
mod panels;
mod runtime;
mod session_ui;
mod settings;
mod setup;
mod skills_mcp;
mod status;
mod subagents;
mod trust_prompt;
mod wt_settings;

#[cfg(test)]
mod tests;

// The test module was moved verbatim and only glob-imports `tui`; re-export
// the helpers that moved into submodules so its unqualified calls keep
// resolving without touching the (unchanged) test source.
#[cfg(test)]
use self::chat::{base64_encode, highlight_line, selection_text};
#[cfg(test)]
use self::panels::{duckweed_logo, duckweed_version, red_gradient, RED_RAMP};
#[cfg(test)]
#[cfg(test)]
use self::setup::{companies_for, PRESETS};
#[cfg(test)]
use self::skills_mcp::{parse_mcp_add, parse_mcp_add_json, parse_mcp_add_spec, tokenize};

const PROTOCOLS: [ApiFormat; 3] = [
    ApiFormat::OpenAiChat,
    ApiFormat::OpenAiResponses,
    ApiFormat::Anthropic,
];

/// How long the model name and thinking level stay visible at the right of the
/// status bar after each run starts.
const INFO_TTL: Duration = Duration::from_secs(5);

/// Menu entries for `/think`, weakest first. The levels themselves live in
/// `harness-llm`; this only adds the Chinese labels.
const THINK_LEVELS: [(ThinkingLevel, &str); ThinkingLevel::ALL.len()] = [
    (ThinkingLevel::Off, "关闭"),
    (ThinkingLevel::Low, "低"),
    (ThinkingLevel::Medium, "中"),
    (ThinkingLevel::High, "高"),
    (ThinkingLevel::Xhigh, "极高"),
    (ThinkingLevel::Max, "最高"),
];

fn thinking_label(level: ThinkingLevel) -> &'static str {
    level.label()
}

fn thinking_index(level: ThinkingLevel) -> usize {
    THINK_LEVELS
        .iter()
        .position(|(item, _)| *item == level)
        .unwrap_or(0)
}

fn protocol_index(format: ApiFormat) -> usize {
    PROTOCOLS
        .iter()
        .position(|item| *item == format)
        .unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoleKind {
    User,
    Assistant,
    /// A tool call or tool result line; unlike System notices these belong to
    /// the conversation and are saved with the session.
    Tool,
    System,
    Error,
}

/// One tool execution shown as a collapsible transcript entry.
struct ToolRecord {
    name: String,
    /// Model-assigned call id. Empty for entries restored from a legacy
    /// session; parallel calls are paired with their result through it.
    call_id: String,
    /// Raw JSON arguments as requested by the model.
    arguments: String,
    /// Full tool output, once the call finished.
    output: Option<String>,
    elapsed: Option<Duration>,
    /// Startup instant of a call that is still running. Restored entries and
    /// finished calls leave it empty, which is what stops their timer.
    started: Option<Instant>,
    expanded: bool,
}

impl ToolRecord {
    fn new(name: String, arguments: String, expanded: bool) -> Self {
        Self {
            name,
            call_id: String::new(),
            arguments,
            output: None,
            elapsed: None,
            started: None,
            expanded,
        }
    }

    /// Status text for a call that has not reported a duration yet.
    ///
    /// Like the "· 思考中… 12.3 秒" label on a streaming answer, the timer sits
    /// on the entry itself and keeps counting there, so a long command is
    /// visible where it is listed instead of only in the status bar.
    fn running_label(&self) -> String {
        match self.started {
            Some(started) => format!("执行中… {}", format_duration(started.elapsed())),
            None => "执行中…".to_string(),
        }
    }

    /// One-line argument preview: the interesting field for known tools, the
    /// raw JSON otherwise.
    fn argument_summary(&self) -> String {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&self.arguments) {
            for key in ["command", "path", "pattern", "url", "query"] {
                if let Some(text) = value.get(key).and_then(|value| value.as_str()) {
                    return truncate_chars(text, 48);
                }
            }
        }
        truncate_chars(self.arguments.trim(), 48)
    }

    /// The argument shown in the expanded view, with `$` for shell commands.
    fn argument_detail(&self) -> String {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&self.arguments) {
            if let Some(command) = value.get("command").and_then(|value| value.as_str()) {
                return format!("$ {command}");
            }
        }
        if self.arguments.trim().is_empty() {
            String::new()
        } else {
            format!("参数: {}", self.arguments.trim())
        }
    }
}

struct ChatEntry {
    role: RoleKind,
    content: String,
    /// How long the model took to produce this entry, once the round ended.
    elapsed: Option<Duration>,
    /// Markdown layout for one width; `None` until drawn or after the text changed.
    rendered: Option<RenderedCache>,
    /// Set for tool entries: collapsed/expanded state and the raw execution.
    tool: Option<ToolRecord>,
}

impl ChatEntry {
    fn new(role: RoleKind, content: String) -> Self {
        Self {
            role,
            content,
            elapsed: None,
            rendered: None,
            tool: None,
        }
    }

    fn tool(record: ToolRecord) -> Self {
        Self {
            role: RoleKind::Tool,
            content: String::new(),
            elapsed: None,
            rendered: None,
            tool: Some(record),
        }
    }

    /// Drop the cached layout; every change to `content` must call this.
    fn invalidate_render(&mut self) {
        self.rendered = None;
    }
}

/// Cached Markdown layout of one message at one width.
struct RenderedCache {
    width: u16,
    lines: Vec<Line<'static>>,
}

/// Aborts the agent task when dropped.
///
#[derive(Default)]
struct ModelStat {
    requests: u64,
    usage: TokenUsage,
}

/// Which `/tasks` operation a background result belongs to.
#[derive(Clone, Copy)]
enum TaskActionKind {
    Stop,
    Close,
}

enum AppMsg {
    Models(Result<Vec<String>, String>),
    SkillInstalled(Result<String, String>),
    Mcp(McpEvent),
    /// A plugin, trust or extension reload finished; the services are already
    /// consistent, so the UI only rebuilds its client and shows the line.
    Extensions(Result<String, String>),
    /// The UserPromptSubmit hooks answered for one prompt. The text travels
    /// with the result so the receiver commits exactly what was checked.
    PromptHook {
        text: String,
        outcome: duckweed_core::hooks::HookOutcome,
    },
    /// The SessionStart hook finished in the background; its context is applied
    /// before the first prompt is accepted.
    SessionStarted(Option<String>),
    /// `/tasks kill` or `/tasks close` finished in the background.
    TaskAction {
        kind: TaskActionKind,
        result: Result<String, String>,
    },
    PromptReady(Result<String, String>),
    /// Output of `/search test`, ready to show in the transcript.
    SearchTest(String),
    /// One line a panel operation produced.
    Panel(String),
}

/// One sub-agent as shown in the UI: status, progress lines and the channel
/// used to reply to or interrupt it.
struct SubagentEntry {
    id: String,
    name: String,
    goal: String,
    status: String,
    notes: Vec<String>,
    commands: Option<mpsc::UnboundedSender<duckweed_core::subagent::ChildCommand>>,
    started: Instant,
    elapsed: Option<Duration>,
}

impl SubagentEntry {
    fn running(&self) -> bool {
        self.commands.is_some() && self.status == "运行中"
    }

    fn elapsed(&self) -> Duration {
        self.elapsed.unwrap_or_else(|| self.started.elapsed())
    }
}

/// A tool call waiting for the user's approval.
struct PendingApproval {
    call: ToolCall,
    reason: String,
    /// Sub-agent name when the request comes from a child.
    agent: Option<String>,
    reply: Option<oneshot::Sender<PermissionChoice>>,
    index: usize,
}

impl PendingApproval {
    const OPTIONS: [&'static str; 3] = ["允许一次", "本会话始终允许该工具", "拒绝"];

    fn choice(&self) -> PermissionChoice {
        match self.index {
            0 => PermissionChoice::AllowOnce,
            1 => PermissionChoice::AllowAlways,
            _ => PermissionChoice::Deny,
        }
    }
}

/// Plan mode produced a plan; ask whether to start implementing it.
struct PlanOffer {
    index: usize,
}

/// The startup workspace-trust dialog: one of two rows is selected.
struct TrustPrompt {
    index: usize,
}

impl PlanOffer {
    const OPTIONS: [&'static str; 3] = ["批准，进入自动模式", "批准，进入接受编辑模式", "继续规划"];
}

/// A short-lived status message rendered in the bottom-right corner.
struct Notice {
    text: String,
    until: Instant,
}

/// How long a transient notice stays on screen.
const NOTICE_TTL: Duration = Duration::from_secs(4);

/// Window in which the second Ctrl-D must follow the first one.
const QUIT_CONFIRM_TTL: Duration = Duration::from_secs(3);

/// One end of a transcript selection: line index and display column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelPos {
    line: usize,
    column: usize,
}

/// A mouse selection in transcript coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: SelPos,
    focus: SelPos,
}

impl Selection {
    /// Ordered (start, end) positions with the end kept inclusive.
    fn normalized(&self) -> (SelPos, SelPos) {
        if (self.anchor.line, self.anchor.column) <= (self.focus.line, self.focus.column) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum SetupStep {
    #[default]
    Protocol,
    Company,
    BaseUrl,
    ApiKey,
    Fetching,
    Model,
    ModelError,
    ManualModel,
}

type PaletteItems = (String, Vec<(String, String)>, usize);

struct SetupState {
    step: SetupStep,
    protocol_index: usize,
    provider: Option<ApiFormat>,
    company_index: usize,
    preset_index: Option<usize>,
    base_url: InputState,
    api_key: InputState,
    manual_model: InputState,
    models: Vec<String>,
    model_index: usize,
    error: Option<String>,
    from_chat: bool,
}

/// Print the one-line banner above the inline viewport so the app visibly
/// continues below the user's previous terminal output instead of clearing it.
pub async fn run(
    partial: PartialConfig,
    limits: duckweed_core::app::services::Limits,
) -> Result<()> {
    let mut app = App::with_limits(partial, limits)?;
    #[cfg(windows)]
    if wt_settings::ensure_taskbar_bell() {
        app.flash("已开启 Windows Terminal 任务栏闪烁（新标签页生效）".to_string());
    }
    let (tx, mut rx) = mpsc::channel(256);

    // A SessionStart hook may inject context for the first prompt. It runs off
    // the event loop; `session_start_pending` holds the first prompt until the
    // answer arrives, so the context still lands ahead of every user turn.
    let hooks = app.services().hooks.get();
    if !hooks.is_empty() {
        app.session_start_pending = true;
        let tx = tx.clone();
        tokio::spawn(async move {
            // A panicking hook must not leave the first prompt gated forever:
            // degrade to "no context" like the old blocking call did.
            let context = panic::AssertUnwindSafe(hooks.session_start("startup"))
                .catch_unwind()
                .await
                .unwrap_or(None);
            let _ = tx.send(AppMsg::SessionStarted(context)).await;
        });
    }

    // MCP servers connect in the background: a slow or broken server must not
    // hold up the first prompt.
    let (mcp_tx, mut mcp_rx) = mpsc::unbounded_channel();
    app.services().mcp.set_notifier(mcp_tx);
    {
        let services = app.services().clone();
        tokio::spawn(async move {
            duckweed_core::app::extensions::reconnect_all_mcp(&services).await;
        });
    }
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some(event) = mcp_rx.recv().await {
                if tx.send(AppMsg::Mcp(event)).await.is_err() {
                    break;
                }
            }
        });
    }

    let _guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    if app
        .setup
        .as_ref()
        .map(|setup| setup.step == SetupStep::Fetching)
        .unwrap_or(false)
    {
        app.start_fetch(&tx);
    }

    let mut events = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(120));
    let mut session_events = app.session.take_events();

    let mut mouse_captured = false;
    loop {
        if app.mouse_capture != mouse_captured {
            if app.mouse_capture {
                let _ = execute!(io::stdout(), EnableMouseCapture);
            } else {
                let _ = execute!(io::stdout(), DisableMouseCapture);
            }
            mouse_captured = app.mouse_capture;
        }
        terminal.draw(|frame| app.draw(frame))?;
        if app.quit {
            app.save_session();
            break;
        }
        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) => app.on_key(key, &tx)?,
                    Some(Ok(Event::Mouse(mouse))) => app.on_mouse(mouse, &tx)?,
                    Some(Ok(Event::Paste(text))) => app.on_paste(text),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error.into()),
                    None => break,
                }
            }
            Some(message) = rx.recv() => app.on_message(message),
            Some(event) = session_events.recv() => {
                // The runtime drops events of a run that was cancelled or
                // replaced, applies compaction results and decides whether an
                // overflow can be recovered; the front-end renders the rest.
                if let Some(event) = app.session.accept(event) {
                    app.on_session_event(event);
                }
            }
            _ = ticker.tick() => {
                app.on_tick();
                app.poll_mcp();
            }
        }
    }

    // Quitting right after a turn must not drop the notes the automatic
    // memory capture was about to store; the wait is bounded. Draw the notice
    // first so the pause is explained instead of looking like a hang.
    if app.session.memory_capture_running() {
        app.flash("正在完成自动记忆…".to_string());
        let _ = terminal.draw(|frame| app.draw(frame));
    }
    let _ = app
        .session
        .finish_memory_capture(
            &mut session_events,
            duckweed_core::auto_memory::SHUTDOWN_WAIT,
        )
        .await;
    app.services().mcp.shutdown().await;
    app.services().subagents.cancel_all();
    app.services().tasks.shutdown_all().await;
    let _ = app
        .services()
        .hooks
        .get()
        .notify(duckweed_core::hooks::HookEvent::SessionEnd, None, None)
        .await;
    app.shutdown();
    Ok(())
}

impl Drop for App {
    fn drop(&mut self) {
        // The tab status is terminal state, not process state: clear it even
        // when the session ends through an error path.
        self.terminal_status.reset();
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            // A pasted block arrives as one event instead of fake keystrokes.
            EnableBracketedPaste,
            SetCursorStyle::SteadyBlock
        )?;
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                LeaveAlternateScreen,
                DisableBracketedPaste,
                DisableMouseCapture
            );
            previous(info);
        }));
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableBracketedPaste,
            DisableMouseCapture,
            SetCursorStyle::DefaultUserShape,
            Show
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MouseListKind {
    Setup,
    Think,
    Command,
    Resume,
    Subagents,
    Skills,
    Mcp,
    Actions,
}

/// Line range of one tool entry inside the rendered transcript.
#[derive(Clone, Copy)]
struct ToolHit {
    start: usize,
    end: usize,
    entry: usize,
    /// Number of consecutive tool entries folded into this hit.
    run_len: usize,
}

#[derive(Clone, Copy)]
struct MouseListHit {
    area: Rect,
    start: usize,
    len: usize,
    kind: MouseListKind,
}

struct App {
    /// Session runtime: the protocol history, the run generation, the abort
    /// handles and the services. Nothing else keeps a second copy.
    session: SessionRuntime,
    /// Session-wide permission state, shared with the running agent task.
    permission_gate: Arc<PermissionGate>,
    pending_approval: Option<PendingApproval>,
    /// Approval requests from sub-agents wait here; only the first is shown.
    approval_queue: std::collections::VecDeque<PendingApproval>,
    /// Scroll offset inside the approval panel (long commands need it).
    approval_scroll: u16,
    /// Terminal tab/title status: the in-terminal "waiting on you" signal.
    terminal_status: status::StatusLine,
    /// Messages typed while a run was busy; delivered before the next request.
    queued: Vec<String>,
    /// A submitted prompt is waiting for its UserPromptSubmit hooks; a second
    /// prompt stays in the input box until the answer arrives.
    hook_pending: bool,
    /// The SessionStart hook is still running; the first prompt waits in the
    /// input box until its context lands.
    session_start_pending: bool,
    /// Transcript entry of the assistant text the current round is streaming.
    /// Cleared once the round is committed to the protocol history; an
    /// interrupt uses it to keep that partial answer in the model context.
    round_assistant: Option<usize>,
    /// Whether the current run already committed an assistant turn. A run
    /// without one may still stream its first answer, so an interrupt falls
    /// back to the last transcript entry instead of discarding that text.
    committed_assistant_this_run: bool,
    /// Selected row in the `/skill` panel; `Some` also means it is open.
    skill_panel: Option<usize>,
    /// Skill waiting for a second `u` press before its directory is deleted.
    skill_uninstall_confirm: Option<String>,

    /// Selected row in the `/mcp` panel; `Some` also means it is open.
    mcp_panel: Option<usize>,
    /// Open action panel (`/search`, `/plugin`, `/hooks`, `/tasks`, `/memory`).
    action_panel: Option<settings::ActionPanel>,
    /// Read-only detail the open panel is showing, if any (one memory note, a
    /// search result); arrows scroll it and Esc returns to the list.
    panel_detail: Option<settings::PanelDetail>,
    /// Row waiting for a second key press before a destructive action.
    panel_confirm: Option<String>,
    /// Free text a panel asked for (a key, a path, a note).
    pending_input: Option<settings::PendingInput>,
    /// Server waiting for a second `u` press before it is removed.
    mcp_remove_confirm: Option<String>,

    /// The first `/trust` shows the status; the second confirms.
    trust_confirm: bool,
    /// Full-screen sub-agent view, by index into `subagents`.
    subagent_view: Option<usize>,
    /// Sub-agents of the current run, newest last.
    subagents: Vec<SubagentEntry>,
    /// Selected sub-agent; `Some` also means the panel is open.
    subagent_panel: Option<usize>,
    /// Whether the detail view (progress lines) is open for the selection.
    subagent_detail: bool,
    /// Scroll offset inside the detail view.
    subagent_scroll: u16,
    /// Whether the input box is composing a reply for the selected child.
    subagent_reply: bool,
    plan_offer: Option<PlanOffer>,
    setup: Option<SetupState>,
    /// System prompt supplied by `--system`; `None` means the built-in one.
    system_override: Option<String>,
    /// Workspace root, also embedded in the rendered system prompt.
    workspace_root: std::path::PathBuf,
    /// Home directory used for trust, skill state and extension config.
    home: std::path::PathBuf,
    /// Startup trust decision; `Some` while the dialog is open.
    trust_prompt: Option<TrustPrompt>,
    max_tokens: Option<u32>,
    /// Context window overrides keyed by exact model id.
    model_windows: std::collections::BTreeMap<String, u64>,
    thinking: ThinkingLevel,
    think_index: Option<usize>,
    cost_open: bool,
    resume_sessions: Vec<SessionSummary>,
    resume_index: Option<usize>,
    mouse_list: Option<MouseListHit>,
    mouse_input: Option<Rect>,
    stats: BTreeMap<String, ModelStat>,
    model: String,
    messages: Vec<ChatEntry>,
    input: InputState,
    history: Vec<String>,
    history_index: Option<usize>,
    command_index: usize,
    scroll: u16,
    /// Bottom-most scroll offset of the last drawn transcript. Scrolling back
    /// to it resumes following the output.
    scroll_max: u16,
    auto_scroll: bool,
    stream_started: Option<Instant>,
    /// Name of the tool currently running, so the status bar can say what is
    /// busy. The elapsed time lives on the tool row itself, not here.
    tool_started: Option<String>,
    /// Whether newly created tool entries start expanded (Ctrl-O toggles it).
    expand_tools: bool,
    /// Prompt tokens reported by the provider for the latest request.
    last_input_tokens: Option<u64>,
    /// When the last task finished, used for idle auto-compaction.
    task_finished_at: Option<Instant>,
    /// Whether the finished task already triggered an idle compaction.
    compacted_this_task: bool,
    /// Whether the app captures mouse events. On by default like Claude Code
    /// and pi's fullscreen mode: dragging selects and copies, clicking works.
    /// `Ctrl-T` releases the mouse to the terminal for native selection.
    mouse_capture: bool,
    /// Transient notice shown at the bottom-right corner in gray (copy result,
    /// session restore, tool folding and similar status chatter).
    notice: Option<Notice>,
    /// Until when the model name and thinking level are shown at the right of
    /// the status bar; refreshed on every run.
    info_until: Option<Instant>,
    /// Mouse text selection inside the transcript, if any.
    selection: Option<Selection>,
    /// Number of transcript lines produced by the last render, used to clamp
    /// selection positions.
    last_transcript_lines: usize,
    /// Clickable tool entries recorded while rendering the transcript.
    tool_hits: Vec<ToolHit>,
    /// The transcript rectangle of the last frame, for mouse hit testing.
    messages_area: Option<Rect>,
    /// Deadline for the confirming Ctrl-D; `None` when no quit is pending.
    quit_confirm: Option<Instant>,
    quit: bool,
    spin: u8,
}

fn detect_format(base_url: &str) -> ApiFormat {
    if base_url.to_lowercase().contains("anthropic") {
        ApiFormat::Anthropic
    } else {
        ApiFormat::OpenAiChat
    }
}

/// Whether the key means "send now" instead of "queue behind the next request".
///
/// Ctrl-S is a plain control character, so every terminal can send it and no
/// keyboard-protocol negotiation is needed. Enter (including the variants some
/// terminals report for it) keeps its queueing behaviour.
fn is_send_now(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn edit_input(input: &mut InputState, key: KeyEvent) {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        // Some terminals send Ctrl-H (0x08) for Backspace instead of DEL.
        if matches!(key.code, KeyCode::Char('h') | KeyCode::Char('H')) {
            input.backspace();
        }
        return;
    }
    match key.code {
        KeyCode::Char(ch) => {
            if ch == '\u{8}' || ch == '\u{7f}' {
                input.backspace();
            } else {
                input.insert_char(ch);
            }
        }
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete(),
        KeyCode::Left => input.move_left(),
        KeyCode::Right => input.move_right(),
        KeyCode::Home => input.home(),
        KeyCode::End => input.end(),
        _ => {}
    }
}

fn step_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let next = current as isize + delta;
    next.clamp(0, (len - 1) as isize) as usize
}

/// Blank the full width of the rows a floating panel occupies.
///
/// Clearing only the panel rect leaves transcript text visible to its left and
/// right on the same rows, which reads as "the box doesn't contain its content".
fn clear_panel_band(frame: &mut Frame, area: Rect) {
    let band = Rect {
        x: 0,
        y: area.y,
        width: frame.area().width,
        height: area.height,
    };
    frame.render_widget(Clear, band);
}

/// Clip a styled line to a maximum display width, preserving span styles and
/// marking the cut with an ellipsis. Panels use this so text can never spill
/// past the border and mix with the transcript behind them.
fn clip_line(line: Line<'static>, max: usize) -> Line<'static> {
    let width: usize = line.spans.iter().map(|span| span.content.width()).sum();
    if width <= max {
        return line;
    }
    let budget = max.saturating_sub(1);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in line.spans {
        let mut text = String::new();
        for ch in span.content.chars() {
            let ch_width = ch.width().unwrap_or(0);
            if used + ch_width > budget {
                break;
            }
            text.push(ch);
            used += ch_width;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
        if used >= budget {
            break;
        }
    }
    spans.push(Span::styled(
        "…",
        spans.last().map(|span| span.style).unwrap_or_default(),
    ));
    Line::from(spans)
}

/// Clip a block title to the space inside its borders.
fn clip_title(title: &str, width: u16) -> String {
    let inner = width.saturating_sub(2) as usize;
    if title.width() <= inner {
        return title.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in title.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > inner.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}

/// Cut a string to `max` characters, marking the cut with an ellipsis.
fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// Clip text to a maximum display width, marking the cut with an ellipsis.
fn clip_to_width(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let width = ch.width().unwrap_or(0);
        if used + width > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push('…');
    out
}

fn inside(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x
        && column < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

impl App {
    /// Test constructor: the startup limits take their defaults.
    #[cfg(test)]
    fn new(partial: PartialConfig) -> Result<Self> {
        Self::with_limits(partial, duckweed_core::app::services::Limits::defaults())
    }

    fn with_limits(
        partial: PartialConfig,
        limits: duckweed_core::app::services::Limits,
    ) -> Result<Self> {
        let provider = partial
            .api_format
            .or_else(|| partial.base_url.as_deref().map(detect_format));
        let mut setup = SetupState {
            step: SetupStep::BaseUrl,
            protocol_index: provider.map(protocol_index).unwrap_or(0),
            provider,
            company_index: 0,
            preset_index: None,
            base_url: InputState::new(),
            api_key: InputState::new(),
            manual_model: InputState::new(),
            models: Vec::new(),
            model_index: 0,
            error: None,
            from_chat: false,
        };
        if let Some(base_url) = &partial.base_url {
            setup.base_url.set_text(base_url);
        }
        if let Some(api_key) = &partial.api_key {
            setup.api_key.set_text(api_key);
        }

        let workspace_root = std::env::current_dir().context("无法获取当前工作目录")?;
        // One composition root: tests start from empty services so a
        // developer's own hooks, plugins, skills and MCP servers never leak
        // into assertions; the real binary loads them from disk.
        let services = Arc::new(if cfg!(test) {
            duckweed_core::app::Services::empty()
        } else {
            duckweed_core::bootstrap::load(&workspace_root, limits)
        });
        let permission_gate = Arc::new(
            PermissionGate::new(workspace_root.clone(), PermissionMode::Auto)
                .map_err(|error| anyhow!(error))?,
        );
        let mut session = SessionRuntime::new(permission_gate.clone(), services.clone(), true);
        session.set_model_windows(partial.model_windows.clone());
        let mut app = App {
            session,
            permission_gate,
            pending_approval: None,
            hook_pending: false,
            session_start_pending: false,
            approval_queue: std::collections::VecDeque::new(),
            approval_scroll: 0,
            terminal_status: status::StatusLine::new("Duckweed"),
            queued: Vec::new(),
            round_assistant: None,
            committed_assistant_this_run: false,
            skill_panel: None,
            skill_uninstall_confirm: None,
            mcp_panel: None,
            action_panel: None,
            panel_detail: None,
            panel_confirm: None,
            pending_input: None,
            mcp_remove_confirm: None,
            trust_confirm: false,
            subagent_view: None,
            subagents: Vec::new(),
            subagent_panel: None,
            subagent_detail: false,
            subagent_scroll: 0,
            subagent_reply: false,
            plan_offer: None,
            setup: None,
            system_override: partial.system.clone(),
            workspace_root: workspace_root.clone(),
            home: duckweed_core::mcp::home_dir(),
            trust_prompt: None,
            max_tokens: partial.max_tokens,
            model_windows: partial.model_windows,
            thinking: partial.thinking.unwrap_or_default(),
            think_index: None,
            cost_open: false,
            resume_sessions: Vec::new(),
            resume_index: None,
            mouse_list: None,
            mouse_input: None,
            stats: BTreeMap::new(),
            model: partial.model.clone().unwrap_or_default(),
            messages: Vec::new(),
            input: InputState::new(),
            history: Vec::new(),
            history_index: None,
            command_index: 0,
            scroll: 0,
            scroll_max: 0,
            auto_scroll: true,
            stream_started: None,
            tool_started: None,
            expand_tools: false,
            last_input_tokens: None,
            task_finished_at: None,
            compacted_this_task: false,
            mouse_capture: true,
            notice: None,
            info_until: Some(Instant::now() + INFO_TTL),
            selection: None,
            last_transcript_lines: 0,
            tool_hits: Vec::new(),
            messages_area: None,
            quit_confirm: None,
            quit: false,
            spin: 0,
        };

        let step = if partial.base_url.is_none() {
            SetupStep::Protocol
        } else if partial.api_key.is_none() {
            SetupStep::ApiKey
        } else if partial.model.is_none() {
            SetupStep::Fetching
        } else {
            let base = partial.base_url.clone().unwrap_or_default();
            let key = partial.api_key.clone().unwrap_or_default();
            let model = partial.model.clone().unwrap_or_default();
            app.activate_values(
                provider.unwrap_or(ApiFormat::OpenAiChat),
                base,
                key,
                model,
                false,
            )?;
            app.announce_extension_state();
            return Ok(app);
        };

        setup.step = step;
        app.setup = Some(setup);
        app.announce_extension_state();
        Ok(app)
    }

    fn on_message(&mut self, message: AppMsg) {
        match message {
            AppMsg::Models(result) => self.on_models(result),
            AppMsg::SkillInstalled(result) => match result {
                Ok(message) => {
                    self.refresh_client();
                    self.push_system(message);
                }
                Err(error) => self.push_system(format!("安装技能失败：{error}")),
            },
            AppMsg::PromptHook { text, outcome } => self.on_prompt_hook(text, outcome),
            AppMsg::SessionStarted(context) => {
                self.session.set_session_start_context(context);
                self.session_start_pending = false;
            }
            AppMsg::TaskAction { kind, result } => match result {
                Ok(message) => self.push_system(message),
                Err(error) => self.push_system(match kind {
                    TaskActionKind::Stop => format!("终止后台任务失败：{error}"),
                    TaskActionKind::Close => format!("关闭会话失败：{error}"),
                }),
            },
            AppMsg::Mcp(event) => self.on_mcp_event(event),
            AppMsg::Extensions(result) => match result {
                // The plugin/hook/skill/MCP services were already re-read by
                // the use case; only the prompt-dependent client is left.
                Ok(message) => {
                    self.refresh_client();
                    self.push_system(message);
                }
                Err(error) => self.push_system(format!("扩展配置更新失败：{error}")),
            },
            AppMsg::Panel(message) => self.push_system(message),
            AppMsg::SearchTest(output) => {
                let search_panel =
                    self.action_panel.map(|panel| panel.kind) == Some(settings::PanelKind::Search);
                if search_panel {
                    // The list would cover the result: open it in the detail
                    // view (the input prompt keeps priority). The transcript
                    // keeps the record for after the panel closes.
                    if self.pending_input.is_none() {
                        self.panel_detail = Some(settings::text_detail("网页搜索结果", &output));
                    }
                    self.push_system(output);
                } else {
                    for line in output.lines() {
                        self.push_system(line.to_string());
                    }
                }
            }
            AppMsg::PromptReady(result) => match result {
                Ok(text) => {
                    self.input.set_text(&text);
                    self.flash("已插入 MCP 提示模板，Enter 发送".to_string());
                }
                Err(error) => self.push_system(format!("获取 MCP 提示模板失败：{error}")),
            },
        }
    }

    fn mode(&self) -> PermissionMode {
        self.permission_gate.mode()
    }

    /// Show the model name and thinking level at the right for a few seconds.
    fn refresh_info(&mut self) {
        self.info_until = Some(Instant::now() + INFO_TTL);
    }

    fn info_visible(&self) -> bool {
        self.info_until.is_some_and(|until| Instant::now() < until)
    }

    /// Show a short status message in the corner instead of appending it to the
    /// transcript. These are UI feedback, not conversation history.
    fn flash(&mut self, text: String) {
        self.notice = Some(Notice {
            text,
            until: Instant::now() + NOTICE_TTL,
        });
    }

    /// Whether a floating panel or full-screen view hides the transcript's end.
    ///
    /// Every overlay listed here owns the rows above the input box (or the whole
    /// screen), so a line appended to the transcript would only become visible
    /// after it closes. `push_system` uses this to mirror new lines to the
    /// status-bar notice, which no overlay covers.
    fn overlay_covers_transcript(&self) -> bool {
        self.action_panel.is_some()
            || self.skill_panel.is_some()
            || self.mcp_panel.is_some()
            || self.subagent_panel.is_some()
            || self.subagent_view.is_some()
            || self.resume_index.is_some()
            || self.think_index.is_some()
            || self.cost_open
            || self.pending_approval.is_some()
            || self.plan_offer.is_some()
            || self.trust_prompt.is_some()
            || !self.queued.is_empty()
            || (!self.session.is_streaming()
                && !duckweed_core::app::commands::matches(&self.input.text()).is_empty())
    }

    fn push_system(&mut self, content: String) {
        if self.overlay_covers_transcript() {
            // The transcript keeps the full line; the notice repeats it now, so
            // an overlay cannot hide a subsystem answer or a background receipt.
            let line = content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !line.is_empty() {
                self.flash(line);
            }
        }
        self.messages
            .push(ChatEntry::new(RoleKind::System, content));
        self.auto_scroll = true;
    }

    /// What the terminal should show for the current session.
    ///
    /// A pending decision outranks work that is still running: the tab must say
    /// "waiting on you" even when a sub-agent or compaction is active.
    pub(super) fn session_status(&self) -> status::SessionStatus {
        if self.pending_approval.is_some()
            || !self.approval_queue.is_empty()
            || self.plan_offer.is_some()
            || self.trust_prompt.is_some()
        {
            status::SessionStatus::Waiting
        } else if self.session.is_streaming()
            || self.session.is_compacting()
            || self.tool_started.is_some()
            || self.running_subagents() > 0
        {
            status::SessionStatus::Busy
        } else {
            status::SessionStatus::Idle
        }
    }

    fn on_tick(&mut self) {
        let fetching = self
            .setup
            .as_ref()
            .map(|setup| setup.step == SetupStep::Fetching)
            .unwrap_or(false);
        if self.session.is_streaming() || fetching || self.session.is_compacting() {
            self.spin = self.spin.wrapping_add(1);
        }
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| Instant::now() >= notice.until)
        {
            self.notice = None;
        }
        if self
            .quit_confirm
            .is_some_and(|until| Instant::now() >= until)
        {
            self.quit_confirm = None;
        }
        if let Some(reason) = self.auto_compact_reason() {
            self.start_compact(reason);
        }
        // The terminal tab/title is the notification channel: publish the
        // state only when it changes.
        self.terminal_status.update(self.session_status());
    }

    /// Pick up `notifications/tools/list_changed` from any connected server.
    ///
    /// Called from the event loop rather than from a reader task, so the
    /// transports only have to raise a flag.
    fn poll_mcp(&self) {
        if !self.services().mcp.has_connections() {
            return;
        }
        let hub = self.services().mcp.clone();
        tokio::spawn(async move { hub.poll_changes().await });
    }

    fn shutdown(&mut self) {
        self.session.shutdown();
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.mouse_list = None;
        self.mouse_input = None;
        self.tool_hits.clear();
        self.messages_area = None;
        match self.setup.as_ref().map(|setup| setup.step) {
            Some(SetupStep::Protocol | SetupStep::Company | SetupStep::Model) => {
                self.draw_setup_palette(frame)
            }
            Some(_) => self.draw_setup(frame),
            None => self.draw_chat(frame),
        }
    }
}
